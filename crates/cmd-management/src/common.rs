//! Helpers shared by the item commands.

use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::Cx;
use rsh_core::provider::{not_found_error, Loc};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::io::IsTerminal;
use std::rc::Rc;

/// `-Filter` of the file system: only `*` and `?` are special and `*.*`
/// also matches names without a dot.
pub struct NameFilter(Vec<Wildcard>);

impl NameFilter {
    pub fn new(p: &str) -> Self {
        let esc = p.replace('`', "``").replace('[', "`[");
        let mut v = vec![Wildcard::new(if p == "*.*" { "*" } else { &esc }, true)];
        if let Some(b) = esc.strip_suffix(".*").filter(|b| !b.is_empty() && *b != "*") {
            v.push(Wildcard::new(b, true));
        }
        NameFilter(v)
    }
    pub fn ok(&self, n: &str) -> bool {
        self.0.iter().any(|w| w.is_match(n))
    }
}

/// `-Filter`, `-Include` and `-Exclude` of a command.
pub struct Pick {
    pub filter: Option<NameFilter>,
    pub include: Vec<Wildcard>,
    pub exclude: Vec<Wildcard>,
}

pub fn wildcards(v: Vec<Rc<str>>) -> Vec<Wildcard> {
    v.iter().filter(|s| !s.is_empty()).map(|s| Wildcard::new(s, true)).collect()
}

impl Pick {
    pub fn from(cx: &Cx) -> Self {
        Pick {
            filter: cx.str("Filter").filter(|f| !f.is_empty()).map(|f| NameFilter::new(&f)),
            include: wildcards(cx.args.strs("Include")),
            exclude: wildcards(cx.args.strs("Exclude")),
        }
    }
    pub fn active(&self) -> bool {
        self.filter.is_some() || self.named()
    }
    /// `-Include` or `-Exclude` is set.
    pub fn named(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }
    pub fn name_ok(&self, n: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|w| w.is_match(n))) && !self.exclude.iter().any(|w| w.is_match(n))
    }
    pub fn filter_ok(&self, n: &str) -> bool {
        self.filter.as_ref().is_none_or(|f| f.ok(n))
    }
}

/// Resolves one path argument. A missing path is reported and gives nothing.
pub fn resolve(cx: &mut Cx, p: &str, literal: bool, hidden: bool, pick: &Pick) -> R<Vec<Loc>> {
    let glob = !literal && Wildcard::has_wildcards(p);
    let r = cx.sh.expand_path(p, literal, hidden);
    let mut v = cx.soften(r)?.unwrap_or_default();
    if pick.active() {
        v.retain(|l| {
            let n = l.name();
            pick.name_ok(&n) && (!glob || pick.filter_ok(&n))
        });
    }
    Ok(v)
}

/// Runs `f` for every item the path parameters select. Failures of one item
/// do not stop the others.
pub fn each(cx: &mut Cx, hidden: bool, mut f: impl FnMut(&mut Cx, Loc) -> R<()>) -> R<()> {
    let pick = Pick::from(cx);
    let (paths, lit) = cx.paths();
    for p in paths {
        for l in resolve(cx, &p, lit, hidden, &pick)? {
            cx.sh.check_interrupt()?;
            let r = f(cx, l);
            cx.soften(r)?;
        }
    }
    Ok(())
}

/// A path that need not exist yet. Wildcards may select one existing item.
pub fn destination(cx: &mut Cx, p: &str) -> R<Loc> {
    if Wildcard::has_wildcards(p) {
        let mut v = cx.sh.expand_path(p, false, true)?;
        return match v.len() {
            1 => Ok(v.remove(0)),
            0 => cx.sh.locate_path(p),
            _ => throw("System.Management.Automation.PSArgumentException", format!("Cannot perform operation because the path resolved to more than one item: '{p}'."), "Argument", "InvalidArgument", Value::str(p)),
        };
    }
    cx.sh.locate_path(&p.replace('`', ""))
}

pub fn missing(p: &str) -> ErrorRecord {
    not_found_error(p)
}

/// Yes/no question outside of `-Confirm`. Without a user to ask it fails,
/// so nothing is deleted by accident.
pub fn should_continue(cx: &mut Cx, msg: &str, all: &mut Option<bool>) -> R<bool> {
    if let Some(a) = all {
        return Ok(*a);
    }
    if cx.sh.host.noninteractive || !std::io::stdin().is_terminal() {
        return throw(
            "System.Management.Automation.PSInvalidOperationException",
            "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.",
            "InvalidOperation",
            "InvalidOperation",
            Value::Null,
        );
    }
    let r = cx.sh.host.choice("Confirm", msg, &["&Yes", "Yes to &All", "&No", "No to A&ll"], 0);
    if r == 1 || r == 3 {
        *all = Some(r == 1);
    }
    Ok(r < 2)
}
