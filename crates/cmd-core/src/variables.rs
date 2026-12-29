//! Variables, aliases, `Get-Host` and the call stack.

use crate::add;
use rsh_core::ast::Source;
use rsh_core::error::{invocation_info, ErrorRecord, Position};
use rsh_core::interp::{Alias, Frame, ScopeKind, ScopeRef, Shell, VarOpts};
use rsh_core::pipeline::{Cmdlet, CmdletEntry::*, Cx};
use rsh_core::provider::VarObj;
use rsh_core::sym;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("get-variable", Proc(get_variable)),
        ("set-variable", New(|| Box::<SetVariable>::default())),
        ("new-variable", Proc(new_variable)),
        ("remove-variable", Proc(remove_variable)),
        ("clear-variable", Proc(clear_variable)),
        ("get-alias", Proc(get_alias)),
        ("set-alias", Proc(|cx| put_alias(cx, true))),
        ("new-alias", Proc(|cx| put_alias(cx, false))),
        ("remove-alias", Proc(remove_alias)),
        ("export-alias", Proc(export_alias)),
        ("import-alias", Proc(import_alias)),
        ("get-host", Proc(|cx| {
            let h = cx.sh.get_var("Host").unwrap_or(Value::Null);
            cx.write(h)
        })),
        ("get-pscallstack", Proc(get_call_stack)),
    ]);
}

pub const READ_ONLY: &str = "System.Management.Automation.SessionStateUnauthorizedAccessException";
const EXISTS: &str = "System.Management.Automation.SessionStateException";
pub const NOT_FOUND: &str = "System.Management.Automation.ItemNotFoundException";

/// Variables that are computed when read and so are in no scope table.
const COMPUTED: [&str; 18] = ["?", "args", "ExecutionContext", "false", "Host", "input", "MyInvocation", "null", "PSBoundParameters", "PSCommandPath", "PSCulture", "PSScriptRoot", "PSStyle", "PSUICulture", "PSVersionTable", "PWD", "true", "this"];

// ---- variables ----------------------------------------------------------------------

/// `-Include`/`-Exclude` lists.
pub struct Filter(Vec<Wildcard>, Vec<Wildcard>);
impl Filter {
    pub fn new(cx: &Cx) -> Filter {
        let l = |n: &str| cx.args.strs(n).iter().map(|p| Wildcard::new(p, true)).collect();
        Filter(l("Include"), l("Exclude"))
    }
    pub fn pass(&self, n: &str) -> bool {
        (self.0.is_empty() || self.0.iter().any(|w| w.is_match(n))) && !self.1.iter().any(|w| w.is_match(n))
    }
}

pub fn scope_of(cx: &mut Cx) -> R<Option<ScopeRef>> {
    match cx.str("Scope").filter(|s| !s.is_empty()) {
        Some(s) => match cx.sh.scope_arg(&s) {
            Ok(s) => Ok(Some(s)),
            Err(_) if s.parse::<u32>().is_ok() => rsh_core::error::throw(
                "System.Management.Automation.PSArgumentOutOfRangeException",
                format!("The scope number '{s}' exceeds the number of active scopes. (Parameter 'Scope')\nActual value was {s}."),
                "ScopeIDExceedsAvailableScopes",
                "InvalidArgument",
                Value::Str(s),
            ),
            Err(e) => Err(e),
        },
        None => Ok(None),
    }
}

fn no_variable(cx: &mut Cx, n: &Rc<str>) -> R<()> {
    cx.err(NOT_FOUND, format!("Cannot find a variable with the name '{n}'."), "VariableNotFound", "ObjectNotFound", Value::Str(n.clone()))
}

/// Variables of one scope that match a name; unknown plain names are reported.
fn matching(cx: &mut Cx, n: &Rc<str>, scope: &ScopeRef, f: &Filter) -> R<Vec<u32>> {
    if !Wildcard::has_wildcards(n) {
        let s = sym::intern(n);
        if scope.vars.borrow().slot(s).is_none() {
            no_variable(cx, n)?;
            return Ok(vec![]);
        }
        return Ok(if f.pass(n) { vec![s] } else { vec![] });
    }
    let w = Wildcard::new(n, true);
    Ok(cx
        .sh
        .visible_vars(Some(scope))
        .into_iter()
        .map(|v| v.1)
        .filter(|s| {
            let n = sym::name(*s);
            w.is_match(&n) && f.pass(&n)
        })
        .collect())
}

fn get_variable(cx: &mut Cx) -> R<()> {
    let scope = scope_of(cx)?;
    let mut names = cx.args.strs("Name");
    if names.is_empty() {
        names.push("*".into());
    }
    let f = Filter::new(cx);
    let only = cx.switch("ValueOnly");
    let all = scope.is_none() || scope.as_ref().is_some_and(|s| s.kind == ScopeKind::Global);
    for n in names {
        let mut found: Vec<(Rc<str>, Value)> = Vec::new();
        if Wildcard::has_wildcards(&n) {
            let w = Wildcard::new(&n, true);
            for (s, y) in cx.sh.visible_vars(scope.as_ref()) {
                let k = sym::name(y);
                if w.is_match(&k) && f.pass(&k) {
                    found.push((k, Value::native(VarObj { scope: s, sym: y })));
                }
            }
            if all {
                for k in COMPUTED {
                    if w.is_match(k) && f.pass(k) && !found.iter().any(|x| x.0.eq_ignore_ascii_case(k)) {
                        if let Some(v) = cx.sh.var_object(k) {
                            found.push((k.into(), v));
                        }
                    }
                }
            }
            found.sort_by(|a, b| rsh_core::text::compare(&a.0, &b.0, true));
        } else {
            let y = sym::intern(&n);
            let v = match &scope {
                Some(s) if s.vars.borrow().slot(y).is_some() => Some(Value::native(VarObj { scope: s.clone(), sym: y })),
                Some(_) if !all => None,
                _ => cx.sh.var_object(&n),
            };
            match v {
                Some(v) if f.pass(&n) => found.push((n.clone(), v)),
                Some(_) => {}
                None => no_variable(cx, &n)?,
            }
        }
        for (_, v) in found {
            let v = if only { value_of(&v) } else { v };
            cx.write(v)?;
        }
    }
    Ok(())
}

fn value_of(v: &Value) -> Value {
    match v {
        Value::Native(n) => n.downcast::<VarObj>().and_then(|o| o.get("Value")).unwrap_or(Value::Null),
        Value::Obj(o) => o.note("Value").unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

/// Parsed `-Option` flags.
#[derive(Default, Clone, Copy)]
pub struct Options {
    pub readonly: bool,
    pub constant: bool,
    pub private: bool,
    pub all_scope: bool,
}
impl Options {
    pub fn of(cx: &Cx) -> Option<Options> {
        let t = cx.str("Option")?.to_ascii_lowercase();
        let has = |n: &str| t.split(',').any(|x| x.trim() == n);
        Some(Options { readonly: has("readonly"), constant: has("constant"), private: has("private"), all_scope: has("allscope") })
    }
    fn apply(&self, o: &mut VarOpts) {
        o.readonly = self.readonly;
        o.constant = self.constant;
        o.private = self.private;
        o.all_scope = self.all_scope;
    }
}

/// Changes the options record of an existing variable.
fn tune(s: &ScopeRef, y: u32, opt: Option<Options>, desc: Option<Rc<str>>) {
    if opt.is_none() && desc.is_none() {
        return;
    }
    let mut t = s.vars.borrow_mut();
    if let Some(i) = t.slot(y) {
        let o = t.vars[i].opts.get_or_insert_with(Default::default);
        if let Some(x) = opt {
            x.apply(o);
        }
        if let Some(d) = desc {
            o.description = d;
        }
    }
}

/// Read-only and constant flags.
fn locks(s: &ScopeRef, y: u32) -> (bool, bool) {
    let t = s.vars.borrow();
    t.slot(y).and_then(|i| t.vars[i].opts.as_ref().map(|o| (o.readonly, o.constant))).unwrap_or_default()
}

fn locked(cx: &mut Cx, n: &str) -> R<()> {
    cx.err(READ_ONLY, format!("Cannot overwrite variable {n} because it is read-only or constant."), "VariableNotWritable", "WriteError", Value::str(n))
}

/// Where an assignment without `-Scope` lands: all-scope variables stay put.
fn home_of(sh: &Shell, y: u32, scope: Option<&ScopeRef>) -> ScopeRef {
    let s = scope.cloned().unwrap_or_else(|| sh.scope.clone());
    if scope.is_none() && s.vars.borrow().slot(y).is_none() {
        if let Some(o) = sh.var_scope(y) {
            let t = o.vars.borrow();
            if t.slot(y).is_some_and(|i| t.vars[i].opts.as_ref().is_some_and(|x| x.all_scope)) {
                drop(t);
                return o;
            }
        }
    }
    s
}

#[derive(Default)]
struct SetVariable {
    names: Option<Vec<Rc<str>>>,
    values: Vec<Value>,
    given: bool,
}

impl Cmdlet for SetVariable {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("Name") {
            self.names = Some(cx.args.strs("Name"));
        }
        self.given = cx.args.has("Value");
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        match &self.names {
            Some(_) if cx.piped && !self.given => {
                let v = cx.args.val("Value");
                self.values.push(v);
                Ok(())
            }
            Some(_) => Ok(()),
            None => {
                let n = cx.args.strs("Name");
                let v = cx.args.val("Value");
                set_all(cx, &n, v)
            }
        }
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let Some(n) = self.names.take() else { return Ok(()) };
        let v = if self.given || !cx.piped { cx.args.val("Value") } else { Value::from_output(std::mem::take(&mut self.values)) };
        let v = if matches!(v, Value::Empty) { Value::Null } else { v };
        set_all(cx, &n, v)
    }
}

fn set_all(cx: &mut Cx, names: &[Rc<str>], v: Value) -> R<()> {
    let scope = scope_of(cx)?;
    let f = Filter::new(cx);
    let has_value = cx.args.has("Value") || cx.piped;
    for n in names {
        let targets: Vec<(ScopeRef, u32)> = if Wildcard::has_wildcards(n) && &**n != "?" {
            let s = scope.clone().unwrap_or_else(|| cx.sh.scope.clone());
            matching(cx, n, &s, &f)?.into_iter().map(|y| (s.clone(), y)).collect()
        } else if f.pass(n) {
            let y = sym::intern(n);
            vec![(home_of(cx.sh, y, scope.as_ref()), y)]
        } else {
            vec![]
        };
        for (s, y) in targets {
            let n = sym::name(y);
            if !cx.should_process(&format!("Name: {n} Value: {}", v.to_string_lossy()), "Set variable")? {
                continue;
            }
            let exists = s.vars.borrow().slot(y).is_some();
            let (ro, constant) = locks(&s, y);
            if constant || ro && !cx.switch("Force") {
                locked(cx, &n)?;
                continue;
            }
            let opt = Options::of(cx);
            if exists && opt.is_some_and(|o| o.constant) {
                cx.err(READ_ONLY, format!("Existing variable {n} cannot be made constant. Variables can be made constant only at creation time."), "VariableCannotBeMadeConstant", "WriteError", Value::Str(n))?;
                continue;
            }
            let mut v = v.clone();
            if cx.switch("Append") {
                let mut all = s.get(y).map(|x| if x.is_null() { vec![] } else { x.to_vec() }).unwrap_or_default();
                all.extend(v.to_vec());
                v = Value::array(all);
            }
            if has_value || !exists {
                if ro {
                    s.put(y, v);
                } else {
                    let r = cx.sh.assign(&s, y, v, &n);
                    if cx.soften(r)?.is_none() {
                        continue;
                    }
                }
            }
            tune(&s, y, opt, cx.str("Description"));
            if cx.switch("PassThru") {
                cx.write(Value::native(VarObj { scope: s.clone(), sym: y }))?;
            }
        }
    }
    Ok(())
}

fn new_variable(cx: &mut Cx) -> R<()> {
    let n = cx.str("Name").unwrap_or_else(|| "".into());
    let v = cx.args.val("Value");
    let y = sym::intern(&n);
    let scope = scope_of(cx)?.unwrap_or_else(|| cx.sh.scope.clone());
    if !cx.should_process(&format!("Name: {n} Value: {}", v.to_string_lossy()), "New variable")? {
        return Ok(());
    }
    if scope.vars.borrow().slot(y).is_some() {
        if !cx.switch("Force") {
            return cx.err(EXISTS, format!("A variable with name '{n}' already exists."), "VariableAlreadyExists", "ResourceExists", Value::Str(n));
        }
        if locks(&scope, y).1 {
            return locked(cx, &n);
        }
        scope.vars.borrow_mut().remove(y);
    } else if home_of(cx.sh, y, None).vars.borrow().slot(y).is_some() && cx.sh.var_scope(y).is_some_and(|s| locks(&s, y).1) {
        return locked(cx, &n);
    }
    scope.vars.borrow_mut().push(y, v);
    tune(&scope, y, Options::of(cx), cx.str("Description"));
    if cx.switch("PassThru") {
        cx.write(Value::native(VarObj { scope, sym: y }))?;
    }
    Ok(())
}

fn remove_variable(cx: &mut Cx) -> R<()> {
    let scope = scope_of(cx)?.unwrap_or_else(|| cx.sh.scope.clone());
    let f = Filter::new(cx);
    for n in cx.args.strs("Name") {
        let y = sym::intern(&n);
        // Computed variables such as $PID and $true cannot go away.
        let l = if home_of(cx.sh, y, None).vars.borrow().slot(y).is_some() && scope.vars.borrow().slot(y).is_none() {
            let s = home_of(cx.sh, y, None);
            vec![(s, y)]
        } else {
            matching(cx, &n, &scope, &f)?.into_iter().map(|y| (scope.clone(), y)).collect()
        };
        for (s, y) in l {
            let n = sym::name(y);
            if !cx.should_process(&format!("Name: {n}"), "Remove variable")? {
                continue;
            }
            let (ro, constant) = locks(&s, y);
            if constant || ro && !cx.switch("Force") {
                cx.err(
                    READ_ONLY,
                    format!("Cannot remove variable {n} because it is constant or read-only. If the variable is read-only, try the operation again specifying the Force option."),
                    "VariableNotRemovable",
                    "WriteError",
                    Value::Str(n),
                )?;
                continue;
            }
            s.vars.borrow_mut().remove(y);
        }
    }
    Ok(())
}

fn clear_variable(cx: &mut Cx) -> R<()> {
    let scope = scope_of(cx)?;
    let f = Filter::new(cx);
    for n in cx.args.strs("Name") {
        let y = sym::intern(&n);
        let local = scope.clone().unwrap_or_else(|| cx.sh.scope.clone());
        let mut l = Vec::new();
        if Wildcard::has_wildcards(&n) {
            l = cx.sh.visible_vars(scope.as_ref()).into_iter().filter(|v| Wildcard::new(&n, true).is_match(&sym::name(v.1)) && f.pass(&sym::name(v.1))).collect();
        } else {
            let hit = if scope.is_some() { local.vars.borrow().slot(y).map(|_| local.clone()) } else { cx.sh.var_scope(y) };
            match hit {
                Some(s) if f.pass(&n) => l.push((s, y)),
                Some(_) => {}
                None => no_variable(cx, &n)?,
            }
        }
        for (s, y) in l {
            let n = sym::name(y);
            if !cx.should_process(&format!("Name: {n}"), "Clear variable")? {
                continue;
            }
            let (ro, constant) = locks(&s, y);
            if constant || ro && !cx.switch("Force") {
                locked(cx, &n)?;
                continue;
            }
            // An outer variable is hidden by an empty one, not changed.
            let to = if scope.is_none() { local.clone() } else { s };
            to.put(y, Value::Null);
            if cx.switch("PassThru") {
                cx.write(Value::native(VarObj { scope: to, sym: y }))?;
            }
        }
    }
    Ok(())
}

// ---- aliases ----------------------------------------------------------------------------

fn alias_in(s: &ScopeRef, n: &str) -> Option<Alias> {
    s.aliases.borrow().as_ref().and_then(|a| a.get(&*n.to_lowercase()).cloned())
}

/// Aliases of one scope or of all visible ones, sorted by name.
pub fn aliases(sh: &Shell, scope: Option<&ScopeRef>) -> Vec<Alias> {
    match scope {
        Some(s) => {
            let mut v: Vec<Alias> = s.aliases.borrow().as_ref().map(|a| a.values().cloned().collect()).unwrap_or_default();
            v.sort_by(|a, b| rsh_core::text::compare(&a.name, &b.name, true));
            v
        }
        None => sh.all_aliases(),
    }
}

fn get_alias(cx: &mut Cx) -> R<()> {
    let scope = scope_of(cx)?;
    let all = aliases(cx.sh, scope.as_ref());
    let ex: Vec<Wildcard> = cx.args.strs("Exclude").iter().map(|p| Wildcard::new(p, true)).collect();
    let by_def = cx.args.has("Definition");
    let mut pats = cx.args.strs(if by_def { "Definition" } else { "Name" });
    if pats.is_empty() {
        pats.push("*".into());
    }
    for p in pats {
        let w = Wildcard::new(&p, true);
        let l: Vec<&Alias> = all.iter().filter(|a| if by_def { w.is_match(&a.target) } else { w.is_match(&a.name) || a.name.eq_ignore_ascii_case(&p) } && !ex.iter().any(|x| x.is_match(&a.name))).collect();
        if l.is_empty() && !Wildcard::has_wildcards(&p) {
            no_alias(cx, &p, if by_def { "definition" } else { "name" })?;
        }
        for a in l {
            let v = cx.sh.alias_value(a);
            cx.write(v)?;
        }
    }
    Ok(())
}

fn no_alias(cx: &mut Cx, n: &Rc<str>, what: &str) -> R<()> {
    cx.err(NOT_FOUND, format!("This command cannot find a matching alias because an alias with the {what} '{n}' does not exist."), "ItemNotFoundException", "ObjectNotFound", Value::Str(n.clone()))
}

fn put_alias(cx: &mut Cx, set: bool) -> R<()> {
    let n = cx.str("Name").unwrap_or_else(|| "".into());
    let t = cx.str("Value").unwrap_or_else(|| "".into());
    let opt = Options::of(cx).unwrap_or_default();
    let a = Alias { name: n.clone(), target: t.clone(), readonly: opt.readonly, constant: opt.constant, description: cx.str("Description").unwrap_or_else(|| "".into()), module: "".into() };
    let scope = scope_of(cx)?;
    if !cx.should_process(&format!("Name: {n} Value: {t}"), if set { "Set Alias" } else { "New Alias" })? {
        return Ok(());
    }
    store_alias(cx, a, scope, set)
}

fn store_alias(cx: &mut Cx, a: Alias, scope: Option<ScopeRef>, set: bool) -> R<()> {
    let n = a.name.clone();
    let old = match &scope {
        Some(s) => alias_in(s, &n),
        None => cx.sh.find_alias(&n),
    };
    let force = cx.switch("Force");
    if let Some(o) = &old {
        if !set && !force {
            return cx.err(EXISTS, format!("The alias is not allowed, because an alias with the name '{n}' already exists."), "AliasAlreadyExists", "ResourceExists", Value::Str(n));
        }
        if o.constant || o.readonly && !force {
            return cx.err(READ_ONLY, format!("Alias is not writeable because alias {n} is read-only or constant and cannot be written to."), "AliasNotWritable", "WriteError", Value::Str(n));
        }
        if a.constant {
            return cx.err(READ_ONLY, format!("Existing alias {n} cannot be made constant. Aliases can be made constant only at creation time."), "AliasCannotBeMadeConstant", "WriteError", Value::Str(n));
        }
    }
    let to = scope.unwrap_or_else(|| cx.sh.scope.clone());
    cx.sh.set_alias_in(&to, a.clone());
    if cx.switch("PassThru") {
        let v = cx.sh.alias_value(&a);
        cx.write(v)?;
    }
    Ok(())
}

fn remove_alias(cx: &mut Cx) -> R<()> {
    let scope = scope_of(cx)?;
    for n in cx.args.strs("Name") {
        let a = match &scope {
            Some(s) => alias_in(s, &n),
            None => cx.sh.find_alias(&n),
        };
        let Some(a) = a else {
            no_alias(cx, &n, "name")?;
            continue;
        };
        if a.constant || a.readonly && !cx.switch("Force") {
            cx.err(READ_ONLY, format!("Alias was not removed because alias {n} is constant or read-only."), "AliasNotRemovable", "WriteError", Value::Str(n))?;
            continue;
        }
        match &scope {
            Some(s) => {
                if let Some(t) = &mut *s.aliases.borrow_mut() {
                    t.remove(&*n.to_lowercase());
                }
                cx.sh.state.command_epoch += 1;
            }
            None => {
                cx.sh.remove_alias(&n);
            }
        }
    }
    Ok(())
}

pub fn alias_options(sh: &mut Shell, a: &Alias) -> String {
    let v = sh.alias_value(a);
    sh.get_member(&v, "Options").map(|o| o.to_string_lossy()).unwrap_or_else(|_| "None".into())
}

fn export_alias(cx: &mut Cx) -> R<()> {
    let (paths, literal) = cx.paths();
    let Some(p) = paths.first().cloned() else { return Ok(()) };
    let path = output_path(cx, &p, literal)?;
    let scope = scope_of(cx)?;
    let mut pats = cx.args.strs("Name");
    if pats.is_empty() {
        pats.push("*".into());
    }
    let w: Vec<Wildcard> = pats.iter().map(|p| Wildcard::new(p, true)).collect();
    let l: Vec<Alias> = aliases(cx.sh, scope.as_ref()).into_iter().filter(|a| w.iter().any(|w| w.is_match(&a.name)) || pats.iter().any(|p| **p == *a.name)).collect();
    let script = cx.str("As").is_some_and(|s| s.eq_ignore_ascii_case("Script"));
    if !cx.should_process(&path, "Export Alias")? {
        return Ok(());
    }
    let file = std::path::Path::new(&path);
    if file.exists() && !cx.switch("Append") && cx.switch("NoClobber") {
        return cx.err("System.IO.IOException", format!("The file '{path}' already exists."), "NoClobber", "ResourceExists", Value::str(&path));
    }
    let now = rsh_core::datetime::DateTime::now();
    let mut o = String::new();
    let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default();
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default();
    let date = rsh_core::fmtstr::format_value(&Value::Date(now), "F", &rsh_core::culture::current()).and_then(Result::ok).unwrap_or_default();
    for l in ["Alias File".to_string(), format!("Exported by : {user}"), format!("Date/Time : {date}"), format!("Computer : {host}")] {
        o += &format!("# {l}\r\n");
    }
    if let Some(d) = cx.str("Description") {
        for l in d.lines() {
            o += &format!("# {l}\r\n");
        }
    }
    for a in &l {
        let opt = alias_options(cx.sh, a);
        let q = |s: &str| s.replace('"', if script { "`\"" } else { "\"\"" });
        o += &if script {
            format!("set-alias -Name:\"{}\" -Value:\"{}\" -Description:\"{}\" -Option:\"{opt}\"\r\n", q(&a.name), q(&a.target), q(&a.description))
        } else {
            format!("\"{}\",\"{}\",\"{}\",\"{opt}\"\r\n", q(&a.name), q(&a.target), q(&a.description))
        };
    }
    let r = write_file(&path, o.as_bytes(), cx.switch("Append"), cx.switch("Force"));
    if cx.soften(r)?.is_none() {
        return Ok(());
    }
    if cx.switch("PassThru") {
        for a in &l {
            let v = cx.sh.alias_value(a);
            cx.write(v)?;
        }
    }
    Ok(())
}

/// Resolves an output file; wildcards must match exactly one file.
pub fn output_path(cx: &mut Cx, p: &str, literal: bool) -> R<String> {
    if !literal && Wildcard::has_wildcards(p) {
        if let Some(l) = cx.sh.expand_path(p, false, true)?.first() {
            return Ok(l.path.to_string());
        }
    }
    Ok(cx.sh.resolve_fs_path(p))
}

/// Writes or appends a file; `force` also overwrites read-only ones.
pub fn write_file(path: &str, data: &[u8], append: bool, force: bool) -> R<()> {
    use std::io::Write;
    if force {
        if let Ok(m) = std::fs::metadata(path) {
            let mut p = m.permissions();
            if p.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = std::fs::set_permissions(path, p);
            }
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(true);
    }
    rsh_core::error::io(o.open(path).and_then(|mut f| f.write_all(data)), path)
}

/// Fields of one line of comma separated values.
pub fn csv_fields(l: &str) -> Vec<String> {
    let mut o = Vec::new();
    let mut cur = String::new();
    let mut c = l.chars().peekable();
    let mut quoted = false;
    while let Some(x) = c.next() {
        match x {
            '"' if quoted && c.peek() == Some(&'"') => {
                cur.push('"');
                c.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => o.push(std::mem::take(&mut cur)),
            x => cur.push(x),
        }
    }
    o.push(cur);
    o
}

fn import_alias(cx: &mut Cx) -> R<()> {
    let (paths, literal) = cx.paths();
    let scope = scope_of(cx)?;
    for p in paths {
        let files = cx.sh.expand_path(&p, literal, true);
        let Some(files) = cx.soften(files)? else { continue };
        for f in files {
            let text = rsh_core::error::io(rsh_core::pipeline::read_script(&f.path), &f.path)?;
            for (i, l) in text.lines().enumerate() {
                if l.trim().is_empty() || l.starts_with('#') {
                    continue;
                }
                let v = csv_fields(l);
                if v.len() != 4 {
                    return rsh_core::error::throw(
                        "System.IO.FileFormatException",
                        format!("Cannot import alias because line number '{}' in the file '{}' is not a properly-formatted, comma-separated values (CSV) line for aliases. Change the line to contain four values separated by commas. If the value text itself contains a comma, then the value must be contained in quotation marks. The first value is the alias name, the second value is the alias definition, the third value is the alias description, and the fourth value contains the alias options. If option values are not required, leave the fourth value empty.", i + 1, f.path),
                        "ImportAliasFileFormatError",
                        "ReadError",
                        Value::str(&f.path),
                    );
                }
                let o = v[3].to_ascii_lowercase();
                let a = Alias { name: v[0].as_str().into(), target: v[1].as_str().into(), description: v[2].as_str().into(), readonly: o.contains("readonly"), constant: o.contains("constant"), module: "".into() };
                if !cx.should_process(&format!("Name: {} Value: {}", a.name, a.target), "Import Alias")? {
                    continue;
                }
                store_alias(cx, a, scope.clone(), false)?;
            }
        }
    }
    Ok(())
}

// ---- call stack ---------------------------------------------------------------------------

/// One line of `Get-PSCallStack`.
fn stack_frame(f: Option<&Rc<Frame>>, src: &Rc<Source>, span: (u32, u32)) -> Value {
    let end = (span.1 as usize).min(src.text.len()) as u32;
    let span = (span.0.min(end), end);
    let line = src.line_col(span.0).0;
    let file = src.file.clone();
    let short = |p: &str| p.rsplit(['\\', '/']).next().unwrap_or(p).to_string();
    let func: Rc<str> = f.map_or_else(|| "<ScriptBlock>".into(), |f| f.label().into());
    let command = match (f, &file) {
        (Some(f), _) if f.is_script => short(&f.name),
        (Some(f), _) if &*f.name != "<ScriptBlock>" && !f.name.is_empty() => f.name.to_string(),
        (None, Some(p)) => short(p),
        _ => "<ScriptBlock>".into(),
    };
    let location = match &file {
        Some(p) => format!("{}: line {line}", short(p)),
        None => "<No file>".into(),
    };
    let full = match &file {
        Some(p) => format!("{p}: line {line}"),
        None => "<No file>".into(),
    };
    let mut args = Vec::new();
    if let Some(f) = f {
        if let Some(b) = &*f.bound.borrow() {
            for (p, v) in b.meta.params.iter().zip(&b.vals) {
                if let Some(v) = v {
                    args.push(format!("{}={}", p.name, v.to_string_lossy()));
                }
            }
        }
        if let Some(v) = f.scope.get(sym::intern("args")) {
            args.extend(v.to_vec().iter().map(|v| v.to_string_lossy()));
        }
    }
    let pos = Position { src: src.clone(), span };
    obj("System.Management.Automation.CallStackFrame", [
        ("Command", Value::string(command)),
        ("Location", Value::string(location)),
        ("Arguments", Value::string(format!("{{{}}}", args.join(", ")))),
        ("ScriptName", Value::opt_str(file)),
        ("ScriptLineNumber", Value::Int(line as i32)),
        ("InvocationInfo", invocation_info(&pos, f.map(|f| f.name.clone()))),
        ("Position", Value::str(src.slice(span))),
        ("FunctionName", Value::Str(func.clone())),
        ("ToString", Value::string(format!("at {func}, {full}"))),
    ])
}

/// Frames of the session, innermost first.
pub fn call_stack(sh: &Shell, span: (u32, u32)) -> Vec<Value> {
    let mut o = Vec::new();
    let mut src = sh.src.clone();
    let mut sp = span;
    for f in sh.frames.iter().rev() {
        o.push(stack_frame(Some(f), &src, sp));
        sp = f.call_span;
        src = f.src.clone();
    }
    // A script started from the command line is the last frame.
    if !sh.frames.first().is_some_and(|f| f.is_script) || src.file.is_some() {
        o.push(stack_frame(None, &src, sp));
    }
    o
}

fn get_call_stack(cx: &mut Cx) -> R<()> {
    let span = cx.sh.cmd.span;
    let v = call_stack(cx.sh, span);
    cx.write_all(v)
}

/// Shorthand for commands that only report why they cannot work here.
pub fn unsupported(cx: &mut Cx, why: &str) -> R<()> {
    let n = cx.sh.cmd.name.clone();
    cx.error(ErrorRecord::new("System.PlatformNotSupportedException", format!("{n} is not available in this shell: {why}"), "FeatureNotSupported", "NotImplemented", Value::Str(n)))
}
