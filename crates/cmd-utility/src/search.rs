//! Select-String.

use crate::{add, files};
use rsh_core::as_any;
use rsh_core::error::throw;
use rsh_core::format::{register_views, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::text::{self, Wildcard, RX_IGNORECASE};
use rsh_core::value::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;
use std::rc::Rc;

#[derive(Clone, Default)]
struct Around {
    pre: Vec<Rc<str>>,
    post: Vec<Rc<str>>,
    /// The same without lines that belong to a neighbouring match.
    show_pre: Vec<Rc<str>>,
    show_post: Vec<Rc<str>>,
}

#[derive(Clone)]
struct Hit {
    line: Rc<str>,
    number: usize,
    /// Full path; none for pipeline input.
    path: Option<Rc<str>>,
    pattern: Rc<str>,
    opts: u32,
    ignore_case: bool,
    /// Whether matches exist (not for `-NotMatch`), and whether all count.
    regex: bool,
    all: bool,
    literal: bool,
    emphasize: bool,
    around: RefCell<Option<Around>>,
}

fn texts(v: &[Rc<str>]) -> Value {
    Value::typed_array(rsh_core::types::Ty::String, v.iter().cloned().map(Value::Str).collect())
}

impl Hit {
    fn matches(&self) -> R<Vec<Value>> {
        if !self.regex {
            return Ok(vec![]);
        }
        let mut v = rsh_core::dotnet::regex::all_matches(&self.pattern, self.opts, &self.line)?;
        if !self.all {
            v.truncate(1);
        }
        Ok(v)
    }
    fn filename(&self) -> Rc<str> {
        match &self.path {
            Some(p) => p.rsplit(['\\', '/']).next().unwrap_or(p).into(),
            None => "InputStream".into(),
        }
    }
    /// The path below a folder, if it is there.
    fn relative(&self, dir: &str) -> Rc<str> {
        let Some(p) = &self.path else { return "InputStream".into() };
        let d = dir.trim_end_matches(['\\', '/']);
        match (p.get(..d.len()), p.get(d.len()..)) {
            (Some(a), Some(b)) if !d.is_empty() && a.eq_ignore_ascii_case(d) && b.starts_with(['\\', '/']) => b[1..].into(),
            _ => p.clone(),
        }
    }
    fn render(&self, dir: Option<&str>, line: &str) -> String {
        let shown: Option<Rc<str>> = self.path.as_ref().map(|p| dir.map_or_else(|| p.clone(), |d| self.relative(d)));
        let one = |mark: &str, n: usize, l: &str| match &shown {
            Some(p) => format!("{mark}{p}:{n}:{l}"),
            None => format!("{mark}{l}"),
        };
        let a = self.around.borrow();
        let Some(a) = &*a else { return one("", self.number, line) };
        let mut n = self.number.saturating_sub(a.show_pre.len());
        let mut o = Vec::with_capacity(a.show_pre.len() + a.show_post.len() + 1);
        for (mark, l) in a.show_pre.iter().map(|l| ("  ", &**l)).chain([("> ", line)]).chain(a.show_post.iter().map(|l| ("  ", &**l))) {
            o.push(one(mark, n, l));
            n += 1;
        }
        o.join("\r\n")
    }
    /// The line with its matches in reverse colours.
    fn marked(&self) -> String {
        let mut spans: Vec<(usize, usize)> = vec![];
        if self.regex || self.literal {
            let p = if self.literal { rsh_core::dotnet::regex::escape(&self.pattern) } else { self.pattern.to_string() };
            if let Ok(r) = text::regex_for(&p, self.opts, &self.line) {
                for m in r.find_iter(&self.line).flatten() {
                    spans.push((m.start(), m.end()));
                    if !self.all {
                        break;
                    }
                }
            }
        }
        let mut o = String::with_capacity(self.line.len() + spans.len() * 8);
        let mut at = 0;
        for (a, b) in spans {
            o.push_str(&self.line[at..a]);
            o.push_str("\x1b[7m");
            o.push_str(&self.line[a..b]);
            o.push_str("\x1b[0m");
            at = b;
        }
        o.push_str(&self.line[at..]);
        o
    }
}

impl NativeObj for Hit {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.PowerShell.Commands.MatchInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        rsh_core::dotnet::names(&["IgnoreCase", "LineNumber", "Line", "Filename", "Path", "Pattern", "Context", "Matches"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["RelativePath", "ToEmphasizedString"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "ignorecase" => Value::Bool(self.ignore_case),
            "linenumber" => Value::ULong(self.number as u64),
            "line" => Value::Str(self.line.clone()),
            "filename" => Value::Str(self.filename()),
            "path" => Value::Str(self.path.clone().unwrap_or_else(|| "InputStream".into())),
            "pattern" => Value::Str(self.pattern.clone()),
            "context" => match &*self.around.borrow() {
                Some(a) => obj("Microsoft.PowerShell.Commands.MatchInfoContext", [("PreContext", texts(&a.pre)), ("PostContext", texts(&a.post)), ("DisplayPreContext", texts(&a.show_pre)), ("DisplayPostContext", texts(&a.show_post))]),
                None => Value::Null,
            },
            "matches" => Value::typed_array(rsh_core::types::Ty::Named("System.Text.RegularExpressions.Match".into()), self.matches().unwrap_or_default()),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let dir = a.first().filter(|d| !d.is_null()).map(|d| d.to_str());
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("tostring", 0) => Value::string(self.to_str()),
            ("tostring", 1) => Value::string(self.render(dir.as_deref(), &self.line)),
            ("toemphasizedstring", 1) => Value::string(self.render(dir.as_deref(), &if self.emphasize { self.marked() } else { self.line.to_string() })),
            ("relativepath", 1) => Value::Str(self.relative(dir.as_deref().unwrap_or(""))),
            _ => return None,
        }))
    }
    fn to_str(&self) -> String {
        self.render(None, &self.line)
    }
    as_any!();
}

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["Microsoft.PowerShell.Commands.MatchInfo"],
    group: None,
    kind: ViewKind::Text(|sh, v| {
        let dir = sh.resolve_fs_path(".");
        let Some(h) = v.as_native::<Hit>() else { return sh.to_str(v).map(|t| t.to_string()) };
        Ok(h.render(Some(&dir), &if h.emphasize { h.marked() } else { h.line.to_string() }).replace("\r\n", "\n"))
    }),
}];

struct Pat {
    text: Rc<str>,
    rx: Rc<fancy_regex::Regex>,
    /// Plain text to look for in whole files, when the pattern is nothing else.
    plain: Option<Vec<u8>>,
}

#[derive(Default)]
struct Search {
    pats: Vec<Pat>,
    opts: u32,
    not: bool,
    all: bool,
    quiet: bool,
    list: bool,
    raw: bool,
    simple: bool,
    emphasize: bool,
    pre: usize,
    post: usize,
    include: Vec<Wildcard>,
    exclude: Vec<Wildcard>,
    /// State for pipeline input.
    tracker: Tracker,
    record: usize,
    done: bool,
}

/// Collects the lines around matches.
#[derive(Default)]
struct Tracker {
    recent: VecDeque<Rc<str>>,
    waiting: VecDeque<(usize, Hit)>,
    ready: Vec<Hit>,
    at: usize,
    /// Number of the last line that a match already shows.
    shown: usize,
}

impl Tracker {
    fn line(&mut self, l: Rc<str>, hit: Option<Hit>, pre: usize, post: usize) {
        self.at += 1;
        if pre + post == 0 {
            self.ready.extend(hit);
            return;
        }
        let last = self.waiting.len().wrapping_sub(1);
        for (i, (_, h)) in self.waiting.iter_mut().enumerate() {
            if let Some(a) = &mut *h.around.borrow_mut() {
                a.post.push(l.clone());
                if hit.is_none() && i == last && a.show_post.len() + 1 == a.post.len() {
                    a.show_post.push(l.clone());
                    self.shown = self.at;
                }
            }
        }
        if let Some(h) = hit {
            let first = self.at - self.recent.len();
            let show = self.recent.iter().enumerate().filter(|(i, _)| first + i > self.shown).map(|x| x.1.clone()).collect();
            *h.around.borrow_mut() = Some(Around { pre: self.recent.iter().cloned().collect(), show_pre: show, ..Default::default() });
            self.shown = self.at;
            self.waiting.push_back((self.at, h));
        }
        while self.waiting.front().is_some_and(|w| self.at - w.0 >= post) {
            self.ready.push(self.waiting.pop_front().unwrap().1);
        }
        if pre > 0 {
            if self.recent.len() == pre {
                self.recent.pop_front();
            }
            self.recent.push_back(l);
        }
    }
    fn finish(&mut self) {
        self.ready.extend(self.waiting.drain(..).map(|w| w.1));
    }
}

impl Search {
    /// The pattern a line fulfils.
    fn test(&self, l: &str) -> R<Option<usize>> {
        let mut found = None;
        for (i, p) in self.pats.iter().enumerate() {
            match p.rx.is_match(l) {
                Ok(true) => {
                    found = Some(i);
                    break;
                }
                Ok(false) => {}
                Err(e) => return throw("System.Text.RegularExpressions.RegexMatchTimeoutException", e.to_string(), "RegexMatchTimeoutException", "OperationTimeout", Value::Null),
            }
        }
        Ok(if self.not { found.is_none().then_some(0) } else { found })
    }

    fn hit(&self, l: Rc<str>, pat: usize, number: usize, path: Option<Rc<str>>) -> Hit {
        Hit {
            line: l,
            number,
            path,
            pattern: self.pats[pat].text.clone(),
            opts: self.opts,
            ignore_case: self.opts & RX_IGNORECASE != 0,
            regex: !self.not && !self.simple,
            all: self.all,
            literal: self.simple && !self.not,
            emphasize: self.emphasize,
            around: RefCell::new((self.pre + self.post > 0).then(Around::default)),
        }
    }

    /// Passes finished matches on; true if there were any.
    fn flush(&self, cx: &mut Cx, ready: &mut Vec<Hit>) -> R<bool> {
        if ready.is_empty() {
            return Ok(false);
        }
        if self.raw {
            for h in ready.drain(..) {
                cx.write(Value::Str(h.line))?;
            }
        } else if self.quiet && !self.list {
            ready.clear();
            cx.write(Value::Bool(true))?;
        } else if self.list {
            let h = ready.swap_remove(0);
            ready.clear();
            cx.write(Value::native(h))?;
        } else {
            for h in ready.drain(..) {
                cx.write(Value::native(h))?;
            }
        }
        Ok(true)
    }

    fn file(&self, cx: &mut Cx, f: &str) -> R<bool> {
        // Patterns apply to the full path.
        let fits = |w: &Wildcard| w.is_match(f);
        if !self.include.is_empty() && !self.include.iter().any(fits) || self.exclude.iter().any(fits) {
            return Ok(false);
        }
        let enc = files::encoding(cx);
        let t = match std::fs::read(f) {
            Ok(b) => match (rsh_core::encoding::detect_bom(&b), enc) {
                (None, Some(e)) => e.decode(&b),
                _ => rsh_core::encoding::decode_auto(&b),
            },
            Err(e) => {
                let r: R<()> = rsh_core::error::io(Err(e), f);
                let m = match r {
                    Err(Flow::Throw(e)) => e.exception.to_string_lossy(),
                    _ => String::new(),
                };
                cx.err("System.ArgumentException", format!("The file {f} cannot be read: {m}"), "ProcessingFile", "InvalidArgument", Value::Null)?;
                return Ok(false);
            }
        };
        let path: Rc<str> = f.into();
        let mut found = false;
        let first_only = self.quiet || self.list;
        let b = t.as_bytes();
        let (mut at, mut no) = (0usize, 0usize);
        let context = self.pre + self.post > 0;
        let jump = match &self.pats[..] {
            [p] if !context && !self.not => p.plain.as_deref().map(memchr::memmem::Finder::new),
            _ => None,
        };
        let mut k = Tracker::default();
        while at < b.len() {
            if let Some(j) = &jump {
                // Straight to the line with the next occurrence.
                let Some(n) = j.find(&b[at..]) else { break };
                let head = &b[at..at + n];
                if let Some(e) = memchr::memrchr2(b'\n', b'\r', head) {
                    no += ends(&head[..=e]);
                    at += e + 1;
                }
            }
            let end = memchr::memchr2(b'\r', b'\n', &b[at..]).map_or(b.len(), |n| at + n);
            let line = &t[at..end];
            at = end + if b[end..].starts_with(b"\r\n") { 2 } else { 1 };
            no += 1;
            let m = self.test(line)?;
            if context {
                let l: Rc<str> = line.into();
                let h = m.map(|p| self.hit(l.clone(), p, no, Some(path.clone())));
                k.line(l, h, self.pre, self.post);
            } else if let Some(p) = m {
                k.ready.push(self.hit(line.into(), p, no, Some(path.clone())));
            }
            if !k.ready.is_empty() {
                found = true;
                if first_only {
                    break;
                }
                self.flush(cx, &mut k.ready)?;
            }
            if no % 4096 == 0 {
                cx.sh.check_interrupt()?;
            }
        }
        k.finish();
        Ok(self.flush(cx, &mut k.ready)? || found)
    }
}

/// Line ends in a piece of text that stops after one.
fn ends(b: &[u8]) -> usize {
    let n = memchr::memchr_iter(b'\n', b).count();
    let r = memchr::memchr_iter(b'\r', b).filter(|i| b.get(i + 1) != Some(&b'\n')).count();
    n + r
}

impl Cmdlet for Search {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.simple = cx.switch("SimpleMatch");
        self.not = cx.switch("NotMatch");
        self.all = cx.switch("AllMatches") && !self.not;
        self.quiet = cx.switch("Quiet");
        self.list = cx.switch("List");
        self.raw = cx.switch("Raw");
        self.emphasize = !cx.switch("NoEmphasis");
        self.opts = if cx.switch("CaseSensitive") { 0 } else { RX_IGNORECASE };
        if cx.args.has("Culture") && !self.simple {
            return throw("System.InvalidOperationException", "The -Culture parameter is only supported together with -SimpleMatch.", "CannotSpecifyCultureWithoutSimpleMatch", "InvalidData", Value::Null);
        }
        for p in cx.args.strs("Pattern") {
            let source = if self.simple { rsh_core::dotnet::regex::escape(&p) } else { p.to_string() };
            let rx = match text::regex(&source, self.opts) {
                Ok(r) => r,
                Err(m) => {
                    return throw("System.ArgumentException", format!("The string {p} is not a valid regular expression: {m}"), "InvalidRegex", "InvalidArgument", Value::Null);
                }
            };
            let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-' | ':' | '/' | '"' | '\'' | ',' | ';' | '=' | '<' | '>' | '@' | '%' | '&' | '!' | '~') || !c.is_ascii();
            let exact = self.opts & RX_IGNORECASE == 0 || !p.chars().any(|c| c.is_alphabetic());
            let plain = (!p.is_empty() && exact && !p.contains(['\r', '\n']) && (self.simple || p.chars().all(word))).then(|| p.as_bytes().to_vec());
            self.pats.push(Pat { text: p, rx, plain });
        }
        let c = cx.args.vec("Context");
        if c.len() > 2 {
            return throw(
                "System.Management.Automation.ParameterBindingValidationException",
                format!("Cannot validate argument on parameter 'Context'. The parameter requires at least 1 value(s) and no more than 2 value(s) - {} value(s) were provided.", c.len()),
                "ParameterArgumentValidationError",
                "InvalidData",
                Value::Null,
            );
        }
        let n = |i: usize| c.get(i).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
        self.pre = n(0);
        self.post = if c.len() > 1 { n(1) } else { n(0) };
        self.include = cx.args.strs("Include").iter().map(|p| Wildcard::new(p, true)).collect();
        self.exclude = cx.args.strs("Exclude").iter().map(|p| Wildcard::new(p, true)).collect();
        Ok(())
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if self.done {
            return Ok(());
        }
        let named = cx.args.has("Path") || cx.args.has("LiteralPath");
        let input = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
        let info = input.unwrap_base().as_native::<rsh_core::dotnet::io::FsItem>().map(|f| f.path.borrow().to_string_lossy().into_owned());
        if named || info.is_some() {
            let list = match info {
                Some(f) => vec![f],
                // One missing name ends the search before it starts.
                None => {
                    let (p, literal) = cx.paths();
                    let mut v = vec![];
                    for x in p {
                        if literal {
                            v.push(cx.sh.resolve_fs_path(&x));
                        } else {
                            v.extend(cx.sh.expand_files(&[x], false)?);
                        }
                    }
                    v
                }
            };
            let missing = named && list.is_empty();
            for f in list {
                if named && Path::new(&f).is_dir() {
                    continue;
                }
                if self.file(cx, &f)? && self.quiet {
                    return Ok(());
                }
            }
            if self.quiet && !missing {
                return cx.write(if self.list { Value::Null } else { Value::Bool(false) });
            }
            return Ok(());
        }
        if input.is_null() {
            return Ok(());
        }
        self.record += 1;
        // A match from another search keeps its place.
        if let Some(h) = input.as_native::<Hit>() {
            if self.pre + self.post > 0 {
                self.pre = 0;
                self.post = 0;
                cx.sh.warn("The -Context parameter is ignored when the input comes from Select-String.")?;
            }
            if self.test(&h.line)?.is_none() {
                return Ok(());
            }
            let v = if h.around.borrow().is_some() {
                let c = h.clone();
                if let Some(a) = &mut *c.around.borrow_mut() {
                    a.show_pre.clear();
                    a.show_post.clear();
                }
                Value::native(c)
            } else {
                input.clone()
            };
            if self.quiet && !self.list {
                self.done = true;
                return cx.write(Value::Bool(true));
            }
            return cx.write(if self.raw { Value::Str(h.line.clone()) } else { v });
        }
        let l = cx.sh.to_str(&input)?;
        let h = self.test(&l)?.map(|p| self.hit(l.clone(), p, self.record, None));
        self.tracker.line(l, h, self.pre, self.post);
        let mut ready = std::mem::take(&mut self.tracker.ready);
        if self.flush(cx, &mut ready)? && self.quiet {
            self.done = true;
        }
        Ok(())
    }

    fn end(&mut self, cx: &mut Cx) -> R<()> {
        self.tracker.finish();
        let mut ready = std::mem::take(&mut self.tracker.ready);
        if !self.done {
            self.flush(cx, &mut ready)?;
        }
        Ok(())
    }
}

pub fn register(sh: &mut Shell) {
    add(sh, &[("select-string", CmdletEntry::New(|| Box::<Search>::default()))]);
    register_views(VIEWS);
}
