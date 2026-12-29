//! `Get-Command`.

use crate::add;
use rsh_core::binder::{self, CmdMeta};
use rsh_core::format::{col, register_list_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, CommandRef, Cx};
use rsh_core::provider::CmdInfo;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[("get-command", Proc(get_command))]);
    register_list_views(LISTS);
}

macro_rules! list {
    ($t:literal, $($p:literal)*) => {
        ViewDef { types: &[$t], group: None, kind: ViewKind::List(&[$(col($p, 0, Get::P($p))),*]) }
    };
}

static LISTS: &[ViewDef] = &[
    list!("System.Management.Automation.AliasInfo", "DisplayName" "CommandType" "Definition" "ReferencedCommand" "ResolvedCommand"),
    list!("System.Management.Automation.ApplicationInfo", "Name" "CommandType" "Definition" "Extension" "Path" "FileVersionInfo"),
    list!("System.Management.Automation.CmdletInfo", "Name" "CommandType" "Definition" "Path" "AssemblyInfo" "DLL" "HelpUri" "ParameterSets" "ImplementingType" "Verb" "Noun"),
    list!("System.Management.Automation.FunctionInfo", "Name" "CommandType" "Definition"),
];

/// Kinds of commands, in the order `Get-Command` lists them.
const KINDS: [&str; 6] = ["Alias", "Function", "Filter", "Cmdlet", "ExternalScript", "Application"];

pub fn kind_rank(k: &str) -> usize {
    KINDS.iter().position(|x| *x == k).unwrap_or(9)
}

fn info(cmd: CommandRef) -> CmdInfo {
    CmdInfo { cmd, alias: None }
}

/// What a listing is limited to.
struct Want {
    kinds: Option<Vec<String>>,
    /// `-Verb`, `-Noun` or `-Module` without a name: no programs or aliases.
    cmdlets_only: bool,
    modules: Vec<Wildcard>,
    not_modules: Vec<Wildcard>,
    verbs: Vec<Wildcard>,
    nouns: Vec<Wildcard>,
    params: Vec<Rc<str>>,
    types: Vec<String>,
    imported: bool,
}

impl Want {
    fn new(cx: &mut Cx) -> Want {
        let w = |cx: &Cx, n: &str| -> Vec<Wildcard> { cx.args.strs(n).iter().map(|p| Wildcard::new(p, true)).collect() };
        let mut modules = w(cx, "Module");
        for m in cx.args.vec("FullyQualifiedModule") {
            let n = match &m {
                Value::Hash(h) => h.get_str("ModuleName").unwrap_or(Value::Null).to_str(),
                m => m.to_str(),
            };
            modules.push(Wildcard::new(&n, true));
        }
        let kinds = cx.str("CommandType").map(|t| t.split(',').map(|x| x.trim().to_ascii_lowercase()).collect::<Vec<_>>()).filter(|k| !k.iter().any(|x| x == "all"));
        Want {
            kinds,
            cmdlets_only: cx.args.has("Verb") || cx.args.has("Noun"),
            modules,
            not_modules: w(cx, "ExcludeModule"),
            verbs: w(cx, "Verb"),
            nouns: w(cx, "Noun"),
            params: cx.args.strs("ParameterName"),
            types: cx.args.strs("ParameterType").iter().map(|t| t.to_ascii_lowercase()).collect(),
            imported: cx.switch("ListImported"),
        }
    }

    fn kind(&self, k: &str) -> bool {
        match &self.kinds {
            Some(l) => l.iter().any(|x| x.eq_ignore_ascii_case(k) || x == "function" && k == "Filter" || x == "script" && k == "ExternalScript"),
            None => !self.cmdlets_only || matches!(k, "Cmdlet" | "Function" | "Filter"),
        }
    }

    fn pass(&self, sh: &mut Shell, c: &CmdInfo) -> R<bool> {
        let any = |l: &[Wildcard], s: &str| l.is_empty() || l.iter().any(|w| w.is_match(s));
        if !self.kind(c.kind()) {
            return Ok(false);
        }
        let name = c.name();
        if !self.verbs.is_empty() || !self.nouns.is_empty() {
            let (v, n) = name.split_once('-').unwrap_or(("", ""));
            if v.is_empty() || !any(&self.verbs, v) || !any(&self.nouns, n) {
                return Ok(false);
            }
        }
        let m = c.module();
        if !any(&self.modules, &m) || !self.not_modules.is_empty() && any(&self.not_modules, &m) {
            return Ok(false);
        }
        if self.params.is_empty() && self.types.is_empty() {
            return Ok(true);
        }
        Ok(match c.meta(sh) {
            Ok(Some(m)) => has_param(&m, &self.params, &self.types),
            _ => false,
        })
    }
}

fn has_param(m: &CmdMeta, names: &[Rc<str>], types: &[String]) -> bool {
    let common = |w: &Wildcard| (m.advanced || m.is_cmdlet) && binder::COMMON_PARAMS.iter().any(|(n, a)| (m.should_process || !matches!(*n, "WhatIf" | "Confirm")) && (w.is_match(n) || w.is_match(a)));
    (names.is_empty()
        || names.iter().any(|n| {
            let w = Wildcard::new(n, true);
            m.params.iter().any(|p| w.is_match(&p.name) || p.aliases.iter().any(|a| w.is_match(a))) || common(&w)
        }))
        && (types.is_empty()
            || m.params.iter().any(|p| {
                let full = p.ty.full_name().to_ascii_lowercase();
                types.iter().any(|t| full == *t || full.rsplit('.').next() == Some(t) || binder::type_label(m, p).eq_ignore_ascii_case(t))
            }))
}

/// Commands from modules on disk that are not loaded yet.
fn unloaded(sh: &mut Shell, w: &Wildcard, o: &mut Vec<CmdInfo>) {
    for f in crate::modules::offered(sh, |n| w.is_match(n)) {
        o.push(info(CommandRef::Function(f)));
    }
}

/// Every command whose name matches a pattern.
fn matching(sh: &mut Shell, p: &str, want: &Want) -> Vec<CmdInfo> {
    let w = Wildcard::new(p, true);
    let mut o = Vec::new();
    if want.kind("Alias") {
        for a in sh.all_aliases().iter().filter(|a| w.is_match(&a.name)) {
            let cmd = sh.try_resolve(&a.target).ok().flatten().unwrap_or_else(|| CommandRef::App(a.target.clone()));
            o.push(CmdInfo { cmd, alias: Some(a.clone()) });
        }
    }
    if want.kind("Function") || want.kind("Filter") {
        o.extend(sh.all_functions().into_iter().filter(|f| w.is_match(&f.name)).map(|f| info(CommandRef::Function(f))));
    }
    if want.kind("Cmdlet") || want.kind("Function") {
        for (n, _, _) in binder::all_cmdlet_names() {
            if w.is_match(n) {
                if let Some(c) = sh.builtin(&n.to_ascii_lowercase()) {
                    o.push(info(c));
                }
            }
        }
        if !want.imported {
            unloaded(sh, &w, &mut o);
        }
    }
    // Programs only when a name was given: the full list is long and slow.
    if p != "*" || want.kinds.is_some() {
        if want.kind("Application") || want.kind("ExternalScript") {
            o.extend(programs(&w));
        }
    }
    let mut seen = std::collections::HashSet::new();
    o.retain(|c| kind_rank(c.kind()) >= 4 || seen.insert((c.name().to_ascii_lowercase(), c.kind() == "Alias")));
    o.sort_by(|a, b| kind_rank(a.kind()).cmp(&kind_rank(b.kind())).then_with(|| rsh_core::text::compare(&a.name(), &b.name(), true)));
    o
}

/// Programs and scripts on `PATH` that match a pattern.
fn programs(w: &Wildcard) -> Vec<CmdInfo> {
    let exts: Vec<String> = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').map(|e| e.trim_start_matches('.').to_ascii_lowercase()).collect();
    let mut o = Vec::new();
    for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let x = n.rsplit_once('.').map_or(String::new(), |x| x.1.to_ascii_lowercase());
            let stem = n.rsplit_once('.').map_or(&*n, |x| x.0);
            if !w.is_match(&n) && !w.is_match(stem) {
                continue;
            }
            let p: Rc<str> = e.path().to_string_lossy().into();
            if x == "ps1" {
                o.push(info(CommandRef::Script(p)));
            } else if !cfg!(windows) || exts.contains(&x) {
                o.push(info(CommandRef::App(p)));
            }
        }
    }
    o
}

/// Commands with exactly this name, in the order in which they win.
fn named(sh: &mut Shell, n: &str, want: &Want, all: bool) -> R<Vec<CmdInfo>> {
    let mut o = Vec::new();
    if want.kind("Alias") {
        if let Some(a) = sh.find_alias(n) {
            let cmd = sh.try_resolve(&a.target).ok().flatten().unwrap_or_else(|| CommandRef::App(a.target.clone()));
            o.push(CmdInfo { cmd, alias: Some(a) });
        }
    }
    if want.kind("Function") || want.kind("Filter") {
        if let Some(f) = sh.find_function(n) {
            o.push(info(CommandRef::Function(f)));
        }
    }
    if let Some(c) = sh.builtin(&n.to_ascii_lowercase()) {
        o.push(info(c));
    }
    if (o.is_empty() || all) && (want.kind("Application") || want.kind("ExternalScript")) {
        if n.contains(['\\', '/']) || n.as_bytes().get(1) == Some(&b':') {
            o.extend(sh.find_external(n).map(info));
        } else {
            o.extend(sh.find_in_path(n, false).into_iter().map(|p| {
                let s: Rc<str> = p.to_string_lossy().into();
                info(if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ps1")) { CommandRef::Script(s) } else { CommandRef::App(s) })
            }));
        }
    }
    if o.is_empty() {
        // Module-qualified names and commands of modules not loaded yet.
        if let Some(c) = sh.try_resolve(n)? {
            // `date` also runs Get-Date, but is not the name of a command.
            let i = info(c);
            if n.contains('\\') || i.name().eq_ignore_ascii_case(n) {
                o.push(i);
            }
        }
    }
    Ok(o)
}

/// `gps` for `Get-ProcessSnapshot`, `i-psdf` for `Import-PowerShellDataFile`.
fn abbreviates(pat: &str, name: &str) -> bool {
    let short: String = match name.split_once('-') {
        Some((v, n)) if pat.contains('-') => {
            let caps: String = n.chars().filter(|c| c.is_uppercase()).collect();
            format!("{}-{}", v.chars().next().unwrap_or(' '), caps)
        }
        _ => name.chars().filter(|c| c.is_uppercase()).collect(),
    };
    if short.eq_ignore_ascii_case(pat) {
        return true;
    }
    // Parts may also be written out further: `g-da` finds Get-Date.
    match (pat.split_once('-'), name.split_once('-')) {
        (Some((a, b)), Some((v, n))) => !a.is_empty() && !b.is_empty() && v.to_lowercase().starts_with(&a.to_lowercase()) && n.to_lowercase().starts_with(&b.to_lowercase()),
        _ => false,
    }
}

/// Edit distance with adjacent swaps.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, r) in d.iter_mut().enumerate() {
        r[0] = i;
    }
    for (j, c) in d[0].iter_mut().enumerate() {
        *c = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

fn get_command(cx: &mut Cx) -> R<()> {
    let want = Want::new(cx);
    let names = cx.args.strs("Name");
    let all = cx.switch("All");
    let limit = cx.int("TotalCount").filter(|n| *n >= 0).map_or(usize::MAX, |n| n as usize);
    let mut left = limit;
    let fuzzy = cx.switch("UseFuzzyMatching");
    let abbr = cx.switch("UseAbbreviationExpansion");
    if names.is_empty() {
        let mut l = matching(cx.sh, "*", &want);
        if want.kinds.is_none() && !want.modules.is_empty() {
            l.retain(|c| c.kind() != "Alias" || !c.module().is_empty());
        }
        let k = emit(cx, l, &want, &mut left)?;
        if k == 0 && !want.params.is_empty() {
            let p = want.params.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
            return cx.err(
                "System.ArgumentException",
                format!("No matching commands include a parameter named '{p}'.  Check the spelling of the parameter name, and then try again. (Parameter 'ParameterName')"),
                "CommandParameterNotFound",
                "ObjectNotFound",
                Value::string(p),
            );
        }
        return Ok(());
    }
    for n in names {
        if left == 0 {
            break;
        }
        if fuzzy {
            let max = cx.int("FuzzyMinimumDistance").unwrap_or(5) as usize;
            let mut l: Vec<(usize, CmdInfo)> = matching(cx.sh, "*", &want).into_iter().chain(programs(&Wildcard::new("*", true))).map(|c| (distance(&n, &c.name()), c)).filter(|x| x.0 <= max).collect();
            l.sort_by_key(|x| x.0);
            emit(cx, l.into_iter().map(|x| x.1).collect(), &want, &mut left)?;
            continue;
        }
        let wild = Wildcard::has_wildcards(&n);
        let mut l = if wild { matching(cx.sh, &n, &want) } else { named(cx.sh, &n, &want, all)? };
        if abbr && !wild {
            l.extend(matching(cx.sh, "*", &want).into_iter().filter(|c| c.kind() != "Alias" && abbreviates(&n, &c.name())));
        }
        if !wild && !all && !abbr {
            // Only the command that would run.
            let mut first = Vec::new();
            for c in l {
                if want.pass(cx.sh, &c)? {
                    first.push(c);
                    break;
                }
            }
            l = first;
        }
        if emit(cx, l, &want, &mut left)? == 0 && !wild && !abbr {
            cx.err(
                "System.Management.Automation.CommandNotFoundException",
                format!("The term '{n}' is not recognized as a name of a cmdlet, function, script file, or executable program.\nCheck the spelling of the name, or if a path was included, verify that the path is correct and try again."),
                "CommandNotFoundException",
                "ObjectNotFound",
                Value::Str(n),
            )?;
        }
    }
    Ok(())
}

/// Writes the commands that pass the filters and counts them.
fn emit(cx: &mut Cx, l: Vec<CmdInfo>, want: &Want, left: &mut usize) -> R<usize> {
    let mut k = 0;
    for c in l {
        if *left == 0 {
            break;
        }
        if !want.pass(cx.sh, &c)? {
            continue;
        }
        k += 1;
        *left -= 1;
        let v = if cx.switch("Syntax") {
            match syntax_text(cx, &c)? {
                Some(s) => Value::string(s),
                None => continue,
            }
        } else if cx.switch("ShowCommandInfo") {
            show_info(cx, c)?
        } else {
            Value::native(c)
        };
        cx.write(v)?;
    }
    Ok(k)
}

fn syntax_text(cx: &mut Cx, c: &CmdInfo) -> R<Option<String>> {
    let mut head = String::new();
    let mut name = c.name();
    let typed = cx.args.strs("Name");
    match (&c.alias, &c.cmd) {
        (Some(a), CommandRef::App(p)) if !p.contains(['\\', '/']) => {
            // The alias points nowhere.
            let t = a.target.clone();
            cx.err(
                "System.Management.Automation.CommandNotFoundException",
                format!("The term '{t}' is not recognized as a name of a cmdlet, function, script file, or executable program.\nCheck the spelling of the name, or if a path was included, verify that the path is correct and try again."),
                "CommandNotFoundException",
                "ObjectNotFound",
                Value::Str(t),
            )?;
            return Ok(None);
        }
        (Some(a), _) => head = format!("{} (alias) -> {}\r\n", a.name, a.target),
        (None, CommandRef::Script(p)) => {
            // Scripts are shown under the name that was typed.
            if let Some(t) = typed.iter().find(|t| t.contains(['\\', '/'])) {
                name = t.clone();
            }
            head = format!("{name} (alias) -> {p}\r\n");
        }
        (None, CommandRef::App(p)) => return Ok(Some(p.to_string())),
        _ => {}
    }
    Ok(Some(match c.meta(cx.sh)? {
        Some(m) => format!("{head}\r\n{}\r\n", binder::syntax_with(&m, &name, |p| format!("<{}>", binder::type_label(&m, p))).join("\r\n\r\n")),
        None => format!("{head}{name}"),
    }))
}

/// The plain object for `-ShowCommandInfo`.
fn show_info(cx: &mut Cx, c: CmdInfo) -> R<Value> {
    let v = Value::native(c);
    let o = PsObject::custom();
    let name = cx.sh.get_member(&v, "ModuleName")?;
    for n in ["Name", "ModuleName", "Module", "CommandType", "Definition", "ParameterSets"] {
        let x = match n {
            "Module" => {
                let m = PsObject::custom();
                m.add("Name", name.clone());
                Value::Obj(Rc::new(m))
            }
            "ParameterSets" => {
                let mut l = Vec::new();
                for s in cx.sh.get_member(&v, n)?.to_vec() {
                    let q = PsObject::custom();
                    for k in ["Name", "IsDefault", "Parameters"] {
                        q.add(k, cx.sh.get_member(&s, k)?);
                    }
                    l.push(Value::Obj(Rc::new(q)));
                }
                Value::array(l)
            }
            n => cx.sh.get_member(&v, n)?,
        };
        o.add(n, x);
    }
    Ok(Value::Obj(Rc::new(o)))
}
