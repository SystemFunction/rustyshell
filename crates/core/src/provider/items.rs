//! Built-in providers and the objects they hand out.

use super::*;
use crate::ast::BlockAst;
use crate::dotnet::names;

use crate::interp::{Alias, Function, ScopeKind, ScopeRef, VarOpts};
use crate::pipeline::CommandRef;
use crate::script::ScriptBlock;
use crate::sym;
use crate::types::{enum_value, Ty};
use crate::binder;
use std::cell::{Cell, RefCell};
use std::path::Path;

/// `PSDriveInfo`
pub struct DriveObj(pub Drive, pub Rc<str>);

impl NativeObj for DriveObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSDriveInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Used", "Free", "CurrentLocation", "Name", "Provider", "Root", "Description", "MaximumSize", "Credential", "DisplayRoot"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let d = &self.0;
        let space = || (d.provider == "FileSystem").then(|| volume_space(&d.root)).flatten();
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(d.name.clone()),
            "provider" => provider_value(d.provider),
            "providername" => Value::str(d.provider),
            "root" if d.provider == "Certificate" => Value::str("\\"),
            "root" => Value::Str(d.root.clone()),
            "displayroot" => Value::opt_str(d.display_root.clone()),
            "displayrootorroot" => Value::Str(d.display_root.clone().unwrap_or_else(|| d.root.clone())),
            "description" => Value::Str(d.description.clone()),
            "currentlocation" => Value::Str(self.1.clone()),
            "maximumsize" => Value::Null,
            "credential" => Value::Null,
            "used" => space().map_or(Value::Null, |s| Value::Long((s.0 - s.1) as i64)),
            "free" => space().map_or(Value::Null, |s| Value::Long(s.1 as i64)),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.0.name.to_string()
    }
    as_any!();
}

pub fn drive_value(name: &str, provider: &'static str, root: &str) -> Value {
    Value::native(DriveObj(Drive::new(&name.to_ascii_uppercase(), provider, root), "".into()))
}

/// `ProviderInfo`
struct ProviderObj(&'static str);
impl NativeObj for ProviderObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.ProviderInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["ImplementingType", "HelpFile", "Name", "PSSnapIn", "ModuleName", "Module", "Description", "Capabilities", "Home", "Drives", "VolumeSeparatedByColon", "ItemSeparator", "AltItemSeparator"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let module = if self.0 == "Certificate" { "Microsoft.PowerShell.Security" } else { "Microsoft.PowerShell.Core" };
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(self.0),
            "modulename" => Value::str(module),
            "capabilities" => Value::str(match self.0 {
                "FileSystem" => "Filter, ShouldProcess, Credentials",
                "Registry" => "ShouldProcess",
                _ => "ShouldProcess",
            }),
            "home" => Value::string(if self.0 == "FileSystem" { crate::state::home() } else { String::new() }),
            "implementingtype" => Value::string(format!("Microsoft.PowerShell.Commands.{}Provider", self.0)),
            "description" => Value::str(""),
            "helpfile" => Value::string(format!("{}.dll-Help.xml", if self.0 == "Certificate" { module } else { "System.Management.Automation" })),
            "pssnapin" => Value::str(module),
            "module" => Value::Null,
            "volumeseparatedbycolon" => Value::Bool(cfg!(windows)),
            "itemseparator" => Value::Char(std::path::MAIN_SEPARATOR),
            "altitemseparator" => Value::Char('/'),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("get_Drives").then(|| Ok(Value::array(sh.state.drives.iter().filter(|d| d.provider == self.0).map(|d| drive_value(&d.name, d.provider, &d.root)).collect())))
    }
    fn to_str(&self) -> String {
        format!("{}\\{}", if self.0 == "Certificate" { "Microsoft.PowerShell.Security" } else { "Microsoft.PowerShell.Core" }, self.0)
    }
    as_any!();
}
pub fn provider_value(name: &'static str) -> Value {
    Value::native(ProviderObj(name))
}

/// File name of functions that belong to the shell.
pub const BUILTIN: &str = "<builtin>";

/// Adds `PSPath` and friends to an object from a provider.
pub fn decorate(v: &Value, l: &Loc, container: bool) {
    let mut add: Vec<(&str, Value)> = vec![("PSPath", Value::string(l.ps_path()))];
    // Flat stores such as `Alias:` have no parents.
    if l.prov.nested() {
        if let Some(p) = l.parent() {
            add.push(("PSParentPath", Value::string(p.ps_path())));
        }
        add.push(("PSChildName", Value::string(l.name())));
    }
    if !l.drive.is_empty() {
        add.push(("PSDrive", Value::native(DriveObj(Drive::new(&l.drive, l.prov.name(), &l.root), "".into()))));
    }
    add.push(("PSProvider", provider_value(l.prov.name())));
    add.push(("PSIsContainer", Value::Bool(container)));
    for (k, x) in add {
        match v {
            Value::Obj(o) => o.set(k, x),
            Value::Native(n) => n.set_extra(k, Member::Note(x)),
            _ => {}
        }
    }
}

// ---- environment ------------------------------------------------------------------

pub struct Environment;
impl Provider for Environment {
    fn name(&self) -> &'static str {
        "Environment"
    }
    fn exists(&self, _: &mut Shell, p: &str) -> bool {
        p.is_empty() || std::env::var_os(p).is_some()
    }
    fn names(&self, _: &mut Shell, _: &str) -> R<Vec<(String, bool)>> {
        // `=C:` entries are bookkeeping of cmd.
        let mut v: Vec<_> = std::env::vars_os().map(|(k, _)| (k.to_string_lossy().into_owned(), false)).filter(|(k, _)| !k.starts_with('=')).collect();
        v.sort_by(|a, b| crate::text::compare(&a.0, &b.0, true));
        Ok(v)
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        if l.path.is_empty() {
            return Ok(Value::array(self.children(sh, l)?));
        }
        let (k, v) = std::env::vars().find(|(k, _)| k.eq_ignore_ascii_case(&l.path)).unwrap_or((l.path.clone(), String::new()));
        let o = obj("System.Collections.DictionaryEntry", [("Name", Value::str(&k)), ("Key", Value::string(k)), ("Value", Value::string(v))]);
        decorate(&o, l, false);
        Ok(o)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, _: Option<&str>, v: Option<&Value>, _: bool) -> R<Value> {
        self.set_item(sh, l, v.unwrap_or(&Value::Null))?;
        self.item(sh, l)
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        let s = sh.to_str(v)?;
        set_env(sh, &l.path, &s);
        Ok(())
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        set_env(sh, &l.path, "");
        Ok(())
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        let v = std::env::var(&l.path).unwrap_or_default();
        set_env(sh, &l.path, "");
        set_env(sh, new, &v);
        Ok(())
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, _: bool) -> R<()> {
        set_env(sh, &to.path, &std::env::var(&from.path).unwrap_or_default());
        Ok(())
    }
    fn get_content(&self, _: &mut Shell, l: &Loc) -> R<Value> {
        Ok(Value::opt_str(std::env::var(&l.path).ok()))
    }
    fn set_content(&self, sh: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        self.set_item(sh, l, &Value::string(v.iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join("\n")))
    }
}
pub fn set_env(sh: &mut Shell, k: &str, v: &str) {
    if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
        return;
    }
    if v.is_empty() {
        std::env::remove_var(k);
    } else {
        std::env::set_var(k, v);
    }
    sh.state.command_epoch += 1;
}

// ---- variables ----------------------------------------------------------------------

/// Live view of a variable, as returned by `Get-Variable`.
pub struct VarObj {
    pub scope: ScopeRef,
    pub sym: u32,
}

impl VarObj {
    fn with<T>(&self, f: impl FnOnce(&crate::interp::Var) -> T) -> Option<T> {
        let t = self.scope.vars.borrow();
        t.slot(self.sym).map(|i| f(&t.vars[i]))
    }
}

pub fn var_options(o: &VarOpts) -> String {
    let mut v = Vec::new();
    for (on, n) in [(o.readonly, "ReadOnly"), (o.constant, "Constant"), (o.private, "Private"), (o.all_scope, "AllScope")] {
        if on {
            v.push(n);
        }
    }
    if v.is_empty() { "None".into() } else { v.join(", ") }
}

impl NativeObj for VarObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSVariable".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Name", "Description", "Value", "Visibility", "Module", "ModuleName", "Options", "Attributes"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(sym::name(self.sym)),
            "value" => self.with(|v| v.value.clone()).unwrap_or(Value::Null),
            "description" => self.with(|v| v.opts.as_ref().map(|o| Value::Str(o.description.clone()))).flatten().unwrap_or_else(|| Value::str("")),
            "options" => {
                let o = self.with(|v| v.opts.as_ref().map(|o| var_options(o))).flatten().unwrap_or_else(|| "None".into());
                enum_value("System.Management.Automation.ScopedItemOptions", &o)
            }
            "visibility" => enum_value("System.Management.Automation.SessionStateEntryVisibility", "Public"),
            "module" => Value::Null,
            "modulename" => Value::str(""),
            "attributes" => Value::array(vec![]),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let ro = self.with(|x| x.opts.as_ref().is_some_and(|o| o.readonly || o.constant)).unwrap_or(false);
        match n.to_ascii_lowercase().as_str() {
            "value" if ro => Some(throw(
                "System.Management.Automation.SessionStateUnauthorizedAccessException",
                format!("Cannot overwrite variable {} because it is read-only or constant.", sym::name(self.sym)),
                "VariableNotWritable",
                "WriteError",
                Value::Str(sym::name(self.sym)),
            )),
            "value" => {
                self.scope.put(self.sym, v.clone());
                Some(Ok(()))
            }
            "description" => {
                let mut t = self.scope.vars.borrow_mut();
                if let Some(i) = t.slot(self.sym) {
                    t.vars[i].opts.get_or_insert_with(Default::default).description = v.to_str();
                }
                Some(Ok(()))
            }
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        "System.Management.Automation.PSVariable".into()
    }
    as_any!();
}

impl Shell {
    /// Finds the scope that holds a visible variable.
    pub fn var_scope(&self, sym: u32) -> Option<ScopeRef> {
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if x.vars.borrow().slot(sym).is_some() {
                return Some(x);
            }
            s = x.parent.clone();
        }
        None
    }
    pub fn var_object(&mut self, name: &str) -> Option<Value> {
        let sym = sym::intern(name);
        match self.var_scope(sym) {
            Some(scope) => Some(Value::native(VarObj { scope, sym })),
            None => {
                let v = self.auto_var(sym, name)?;
                // Some values are stored when they are first read.
                if let Some(scope) = self.var_scope(sym) {
                    return Some(Value::native(VarObj { scope, sym }));
                }
                let opt = match name.to_ascii_lowercase().as_str() {
                    "true" | "false" | "null" | "host" | "executioncontext" => "Constant, AllScope",
                    "?" => "ReadOnly, AllScope",
                    _ => "None",
                };
                Some(obj("System.Management.Automation.PSVariable", [("Name", Value::str(name)), ("Description", Value::str("")), ("Value", v), ("Visibility", Value::str("Public")), ("Module", Value::Null), ("ModuleName", Value::str("")), ("Options", enum_value("System.Management.Automation.ScopedItemOptions", opt)), ("Attributes", Value::array(vec![]))]))
            }
        }
    }
    /// All variables visible from here; `one` limits it to a single scope.
    pub fn visible_vars(&self, one: Option<&ScopeRef>) -> Vec<(ScopeRef, u32)> {
        let mut seen = rustc_hash::FxHashSet::default();
        let mut o = Vec::new();
        let mut s = Some(one.cloned().unwrap_or_else(|| self.scope.clone()));
        while let Some(x) = s {
            for v in x.vars.borrow().iter() {
                if seen.insert(v.sym) {
                    o.push((x.clone(), v.sym));
                }
            }
            s = if one.is_some() { None } else { x.parent.clone() };
        }
        o.sort_by(|a, b| crate::text::compare(&sym::name(a.1), &sym::name(b.1), true));
        o
    }
    /// `-Scope` argument: a name or a number of levels up.
    pub fn scope_arg(&self, s: &str) -> R<ScopeRef> {
        match s.to_ascii_lowercase().as_str() {
            "" | "local" | "0" => Ok(self.scope.clone()),
            "global" => Ok(self.global.clone()),
            "script" => Ok(self.script_scope()),
            n => match n.parse::<usize>() {
                Ok(n) => {
                    let mut s = self.scope.clone();
                    for _ in 0..n {
                        // Lexical helper scopes do not count as a level.
                        let mut p = s.parent.clone();
                        while let Some(x) = p.clone().filter(|x| x.kind == ScopeKind::Module) {
                            p = x.parent.clone();
                        }
                        match p {
                            Some(p) => s = p,
                            None => return throw("System.Management.Automation.PSArgumentOutOfRangeException", format!("The scope number '{n}' exceeds the number of active scopes. (Parameter 'scopeID')"), "ScopeIDExceedsAvailableScopes", "InvalidArgument", Value::Int(n as i32)),
                        }
                    }
                    Ok(s)
                }
                Err(_) => throw("System.Management.Automation.PSArgumentException", format!("The scope '{s}' is not valid."), "InvalidScope", "InvalidArgument", Value::str(s)),
            },
        }
    }
}

pub struct Variable;
impl Provider for Variable {
    fn name(&self) -> &'static str {
        "Variable"
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool {
        p.is_empty() || sh.at_scope(p, |sh, n| sh.get_var(n)).is_some()
    }
    fn names(&self, sh: &mut Shell, _: &str) -> R<Vec<(String, bool)>> {
        Ok(sh.visible_vars(None).into_iter().map(|v| (sym::name(v.1).to_string(), false)).collect())
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        if l.path.is_empty() {
            return Ok(Value::array(self.children(sh, l)?));
        }
        let v = sh.at_scope(&l.path, |sh, n| sh.var_object(n)).unwrap_or(Value::Null);
        decorate(&v, l, false);
        Ok(v)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, _: Option<&str>, v: Option<&Value>, _: bool) -> R<Value> {
        sh.at_scope(&l.path, |sh, n| sh.set_var(n, v.cloned().unwrap_or(Value::Null)))?;
        self.item(sh, l)
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.set_var(n, v.clone()))
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        sh.at_scope(&l.path, |sh, n| {
            let s = sym::intern(n);
            if let Some(sc) = sh.var_scope(s) {
                sc.vars.borrow_mut().remove(s);
            }
        });
        Ok(())
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        let v = sh.at_scope(&l.path, |sh, n| sh.get_var(n)).unwrap_or(Value::Null);
        self.remove(sh, l, false, false)?;
        sh.at_scope(new, |sh, n| sh.set_var(n, v))
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, _: bool) -> R<()> {
        let v = sh.at_scope(&from.path, |sh, n| sh.get_var(n)).unwrap_or(Value::Null);
        sh.at_scope(&to.path, |sh, n| sh.set_var(n, v))
    }
    fn get_content(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        Ok(sh.at_scope(&l.path, |sh, n| sh.get_var(n)).unwrap_or(Value::Null))
    }
    fn set_content(&self, sh: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.set_var(n, Value::from_output(v)))
    }
}

// ---- functions and aliases ---------------------------------------------------------------

/// Predefined aliases that every scope shares.
const ALL_SCOPE_ALIASES: [&str; 15] = ["?", "%", "foreach", "where", "select", "cd", "copy", "cp", "del", "dir", "echo", "md", "move", "popd", "pushd"];

/// `CommandInfo` and its variants.
pub struct CmdInfo {
    pub cmd: CommandRef,
    /// Set for aliases: name and target.
    pub alias: Option<Alias>,
}

impl CmdInfo {
    pub fn new(cmd: CommandRef) -> Value {
        Value::native(CmdInfo { cmd, alias: None })
    }
    pub fn name(&self) -> Rc<str> {
        if let Some(a) = &self.alias {
            return a.name.clone();
        }
        match &self.cmd {
            CommandRef::Cmdlet(m, _) => m.name.clone(),
            CommandRef::Function(f) => f.name.clone(),
            CommandRef::Script(p) | CommandRef::App(p) => p.rsplit(['\\', '/']).next().unwrap_or(p).into(),
        }
    }
    pub fn kind(&self) -> &'static str {
        if self.alias.is_some() {
            return "Alias";
        }
        match &self.cmd {
            CommandRef::Cmdlet(m, _) if binder::is_listed_function(&m.name) => "Function",
            CommandRef::Cmdlet(..) => "Cmdlet",
            CommandRef::Function(f) if f.block.filter => "Filter",
            CommandRef::Function(_) => "Function",
            CommandRef::Script(_) => "ExternalScript",
            CommandRef::App(_) => "Application",
        }
    }
    fn block(&self) -> Option<Rc<ScriptBlock>> {
        match &self.cmd {
            CommandRef::Function(f) => Some(f.block.clone()),
            CommandRef::Script(p) => {
                let t = crate::pipeline::read_script(p).ok()?;
                crate::parser::parse(&t, Some(p.clone())).ok().map(ScriptBlock::new)
            }
            _ => None,
        }
    }
    pub fn module(&self) -> Rc<str> {
        if let Some(a) = &self.alias {
            return a.module.clone();
        }
        match &self.cmd {
            CommandRef::Cmdlet(m, _) => m.module.clone(),
            CommandRef::Function(f) => f.module.as_ref().map_or_else(|| "".into(), |m| m.name.clone()),
            _ => "".into(),
        }
    }
}

impl NativeObj for CmdInfo {
    fn type_name(&self) -> Rc<str> {
        format!("System.Management.Automation.{}Info", self.kind()).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = vec![self.type_name()];
        if self.kind() == "Filter" {
            v.push("System.Management.Automation.FunctionInfo".into());
        }
        v.extend(names(&["System.Management.Automation.CommandInfo", "System.Object"]));
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = match self.kind() {
            "Alias" => vec!["ReferencedCommand", "ResolvedCommand", "Definition", "Options", "Description", "OutputType"],
            "Cmdlet" => vec!["DLL", "Verb", "Noun", "HelpFile", "Definition", "DefaultParameterSet", "OutputType", "Options"],
            "Application" => vec!["Path", "Extension", "Definition", "Source"],
            "ExternalScript" => vec!["Path", "Definition", "Source", "ScriptBlock", "OutputType", "ScriptContents"],
            _ => vec!["ScriptBlock", "CmdletBinding", "DefaultParameterSet", "Definition", "Options", "Description", "Verb", "Noun", "HelpFile", "OutputType"],
        };
        for x in ["Name", "CommandType", "Source", "Version", "Visibility", "ModuleName", "Module", "RemotingCapability", "Parameters", "ParameterSets"] {
            if !v.contains(&x) {
                v.push(x);
            }
        }
        match self.kind() {
            "Alias" => v.extend(["HelpUri", "ResolvedCommandName", "DisplayName"]),
            "Application" => {}
            _ => v.push("HelpUri"),
        }
        names(&v)
    }
    fn get(&self, n: &str) -> Option<Value> {
        let l = n.to_ascii_lowercase();
        let name = self.name();
        let verb_noun = |i: usize| Value::str(name.split_once('-').map_or("", |x| if i == 0 { x.0 } else { x.1 }));
        let path = match &self.cmd {
            CommandRef::Script(p) | CommandRef::App(p) => Some(p.clone()),
            _ => None,
        };
        Some(match l.as_str() {
            "name" => Value::Str(name),
            "commandtype" => enum_value("System.Management.Automation.CommandTypes", self.kind()),
            "module" | "source" | "modulename" => match (&path, l.as_str(), &self.alias) {
                (Some(p), "source", None) => Value::Str(p.clone()),
                (_, "module", _) => Value::Null,
                _ => Value::Str(self.module()),
            },
            "version" => match &self.cmd {
                _ if self.alias.is_some() => Value::Null,
                CommandRef::Cmdlet(m, _) => crate::dotnet::parse_native("System.Version", crate::module::builtin_version(&m.module)).unwrap_or(Value::Null),
                CommandRef::App(p) => match crate::dotnet::version_info(Path::new(&**p)) {
                    Value::Obj(o) => {
                        let g = |k: &str| o.note(k).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        Value::native(crate::dotnet::VersionObj([g("FileMajorPart"), g("FileMinorPart"), g("FileBuildPart"), g("FilePrivatePart")]))
                    }
                    _ => Value::Null,
                },
                CommandRef::Function(f) => f.module.as_ref().and_then(|m| crate::dotnet::parse_native("System.Version", &m.version.borrow())).unwrap_or(Value::Null),
                _ => Value::Null,
            },
            "path" => Value::opt_str(path),
            "extension" => Value::opt_str(path.and_then(|p| p.rfind('.').map(|i| p[i..].to_string()))),
            "definition" => match (&self.alias, &self.cmd) {
                (Some(a), _) => Value::Str(a.target.clone()),
                (_, CommandRef::Cmdlet(m, _)) => Value::string(format!("\r\n{}\r\n", binder::syntax(m).join("\r\n\r\n"))),
                (_, CommandRef::Function(f)) => Value::str(f.block.text()),
                (_, CommandRef::Script(p) | CommandRef::App(p)) => Value::Str(p.clone()),
            },
            "scriptblock" => self.block().map_or(Value::Null, Value::Block),
            "scriptcontents" => match &self.cmd {
                CommandRef::Script(p) => Value::opt_str(crate::pipeline::read_script(p).ok()),
                _ => return None,
            },
            "displayname" => match &self.alias {
                Some(a) => Value::string(format!("{} -> {}", a.name, a.target)),
                None => return None,
            },
            "implementingtype" if matches!(self.cmd, CommandRef::Cmdlet(..)) && self.alias.is_none() => crate::binder::class_name(&name).map_or(Value::Null, |c| Value::Type(Rc::new(Ty::Named(c.into())))),
            "resolvedcommand" | "referencedcommand" if self.alias.is_some() => match &self.cmd {
                // The target does not exist.
                CommandRef::App(p) if !p.contains(['\\', '/']) => Value::Null,
                c => CmdInfo::new(c.clone()),
            },
            "resolvedcommandname" if self.alias.is_some() => Value::Str(CmdInfo { cmd: self.cmd.clone(), alias: None }.name()),
            "fileversioninfo" => match &self.cmd {
                CommandRef::App(p) => crate::dotnet::version_info(Path::new(&**p)),
                _ => return None,
            },
            "options" => enum_value("System.Management.Automation.ScopedItemOptions", match (&self.alias, &self.cmd) {
                (Some(a), _) => match (a.constant, a.readonly, ALL_SCOPE_ALIASES.contains(&&*a.name)) {
                    (true, ..) => "Constant",
                    (_, true, true) => "ReadOnly, AllScope",
                    (_, true, _) => "ReadOnly",
                    (_, _, true) => "AllScope",
                    _ => "None",
                },
                (None, CommandRef::Function(f)) if f.readonly.get() => "ReadOnly",
                (None, CommandRef::Cmdlet(..)) => "ReadOnly",
                _ => "None",
            }),
            "description" => match (&self.alias, &self.cmd) {
                (Some(a), _) => Value::Str(a.description.clone()),
                (_, CommandRef::Function(f)) => Value::Str(f.description.borrow().clone()),
                _ => return None,
            },
            "verb" => verb_noun(0),
            "noun" => verb_noun(1),
            "visibility" => enum_value("System.Management.Automation.SessionStateEntryVisibility", "Public"),
            "helpuri" => match &self.cmd {
                CommandRef::Cmdlet(m, _) => Value::string(crate::proxy::help_uri(&m.name)),
                _ => Value::str(""),
            },
            "helpfile" | "dll" => Value::str(""),
            "remotingcapability" => enum_value("System.Management.Automation.RemotingCapability", crate::proxy::remoting(&name)),
            "cmdletbinding" => Value::Bool(matches!(&self.cmd, CommandRef::Function(f) if f.block.ast.is_advanced())),
            "outputtype" => match &self.cmd {
                CommandRef::Cmdlet(m, _) => Value::array(m.output.iter().map(|t| obj("System.Management.Automation.PSTypeName", [("Name", Value::Str(t.clone())), ("ToString", Value::Str(t.clone()))])).collect()),
                _ => Value::array(vec![]),
            },
            "defaultparameterset" => match &self.cmd {
                CommandRef::Cmdlet(m, _) => {
                    let i = m.default_set.trailing_zeros() as usize;
                    Value::opt_str(m.set_names.get(i).cloned())
                }
                _ => Value::Null,
            },
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            // Need the interpreter to evaluate attributes.
            "get_parameters" => Some(self.meta(sh).map(|m| m.map_or(Value::Null, |m| param_table(&m)))),
            "get_parametersets" if self.alias.is_some() => Some(Ok(Value::Null)),
            "get_parametersets" => Some(self.meta(sh).map(|m| m.map_or(Value::array(vec![]), |m| param_sets(&m)))),
            "resolveparameter" => Some(self.meta(sh).map(|m| match m.and_then(|m| binder::find_param(&m, &a.first().map_or_else(|| "".into(), |v| v.to_str())).ok().map(|_| m.clone())) {
                Some(m) => {
                    let t = param_table(&m);
                    let k = a[0].to_str();
                    if let Value::Hash(h) = &t { h.get_str(&k).unwrap_or(Value::Null) } else { Value::Null }
                }
                None => Value::Null,
            })),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        match &self.cmd {
            CommandRef::Script(p) | CommandRef::App(p) if self.alias.is_none() => p.rsplit(['\\', '/']).next().unwrap_or(p).to_string(),
            _ => self.name().to_string(),
        }
    }
    as_any!();
}

impl CmdInfo {
    pub fn meta(&self, sh: &mut Shell) -> R<Option<Rc<binder::CmdMeta>>> {
        match &self.cmd {
            CommandRef::Cmdlet(m, _) => Ok(Some(m.clone())),
            CommandRef::App(_) => Ok(None),
            _ => match self.block() {
                Some(b) => sh.block_meta(&self.name(), &b.ast).map(Some),
                None => Ok(None),
            },
        }
    }
}

fn param_value(m: &binder::CmdMeta, p: &binder::ParamMeta) -> Value {
    let sets = PsHash::new(HashKind::Dictionary);
    for (i, n) in m.set_names.iter().enumerate() {
        if let Some(s) = p.sets.iter().find(|s| s.mask != binder::ALL_SETS && s.mask & (1 << i) != 0) {
            sets.set_str(n, set_value(s, p));
        }
    }
    if let Some(s) = p.sets.iter().find(|s| s.mask == binder::ALL_SETS) {
        sets.set_str("__AllParameterSets", set_value(s, p));
    }
    let dynamic = Value::Bool(p.dynamic);
    let attrs: Vec<Value> = p
        .sets
        .iter()
        .map(|s| {
            obj("System.Management.Automation.ParameterAttribute", [
                ("Position", Value::Int(s.pos.unwrap_or(i32::MIN))),
                ("ParameterSetName", Value::str(if s.mask == binder::ALL_SETS { "__AllParameterSets" } else { m.set_names.get(s.mask.trailing_zeros() as usize).map_or("", |n| n) })),
                ("Mandatory", Value::Bool(s.mandatory)),
                ("ValueFromPipeline", Value::Bool(s.by_value)),
                ("ValueFromPipelineByPropertyName", Value::Bool(s.by_name)),
                ("ValueFromRemainingArguments", Value::Bool(s.remaining)),
                ("HelpMessage", Value::opt_str(p.help.clone())),
                ("DontShow", Value::Bool(p.hidden)),
            ])
        })
        .chain((!p.completions.is_empty()).then(|| obj("System.Management.Automation.ValidateSetAttribute", [("ValidValues", Value::strings(p.completions.iter())), ("IgnoreCase", Value::Bool(true))])))
        .chain((!p.aliases.is_empty()).then(|| obj("System.Management.Automation.AliasAttribute", [("AliasNames", Value::strings(p.aliases.iter()))])))
        .collect();
    obj("System.Management.Automation.ParameterMetadata", [
        ("Name", Value::Str(p.name.clone())),
        ("ParameterType", Value::Type(Rc::new(p.ty.clone()))),
        ("ParameterSets", Value::hash(sets)),
        ("IsDynamic", dynamic),
        ("Aliases", Value::strings(p.aliases.iter())),
        ("Attributes", Value::array(attrs)),
        ("SwitchParameter", Value::Bool(p.is_switch)),
    ])
}
fn set_value(s: &binder::SetInfo, p: &binder::ParamMeta) -> Value {
    obj("System.Management.Automation.ParameterSetMetadata", [
        ("IsMandatory", Value::Bool(s.mandatory)),
        ("Position", Value::Int(s.pos.unwrap_or(i32::MIN))),
        ("ValueFromPipeline", Value::Bool(s.by_value)),
        ("ValueFromPipelineByPropertyName", Value::Bool(s.by_name)),
        ("ValueFromRemainingArguments", Value::Bool(s.remaining)),
        ("HelpMessage", Value::opt_str(p.help.clone())),
    ])
}
pub fn param_table(m: &binder::CmdMeta) -> Value {
    let h = PsHash::new(HashKind::Dictionary);
    for p in &m.params {
        h.set_str(&p.name, param_value(m, p));
    }
    if m.advanced || m.is_cmdlet {
        for (n, a) in binder::COMMON_PARAMS {
            if (n == "WhatIf" || n == "Confirm") && !m.should_process || n == "UseTransaction" {
                continue;
            }
            let sw = matches!(n, "Verbose" | "Debug" | "WhatIf" | "Confirm");
            h.set_str(n, obj("System.Management.Automation.ParameterMetadata", [
                ("Name", Value::str(n)),
                ("ParameterType", Value::Type(Rc::new(if sw { Ty::Switch } else { Ty::String }))),
                ("ParameterSets", Value::hash(PsHash::new(HashKind::Dictionary))),
                ("IsDynamic", Value::Bool(false)),
                ("Aliases", Value::strings([a])),
                ("Attributes", Value::array(vec![])),
                ("SwitchParameter", Value::Bool(sw)),
            ]));
        }
    }
    Value::hash(h)
}
/// A parameter as listed in one parameter set.
fn set_param(p: &binder::ParamMeta, s: Option<&binder::SetInfo>) -> Value {
    let on = |f: fn(&binder::SetInfo) -> bool| Value::Bool(s.is_some_and(f));
    obj("System.Management.Automation.CommandParameterInfo", [
        ("Name", Value::Str(p.name.clone())),
        ("ParameterType", Value::Type(Rc::new(p.ty.clone()))),
        ("IsMandatory", on(|s| s.mandatory)),
        ("IsDynamic", Value::Bool(p.dynamic)),
        ("Position", Value::Int(s.and_then(|s| s.pos).unwrap_or(i32::MIN))),
        ("ValueFromPipeline", on(|s| s.by_value)),
        ("ValueFromPipelineByPropertyName", on(|s| s.by_name)),
        ("ValueFromRemainingArguments", on(|s| s.remaining)),
        ("HelpMessage", Value::str(p.help.as_deref().unwrap_or(""))),
        ("Aliases", Value::strings(p.aliases.iter())),
        ("ToString", Value::Str(p.name.clone())),
    ])
}
pub fn param_sets(m: &binder::CmdMeta) -> Value {
    let names: Vec<Rc<str>> = if m.set_names.is_empty() { vec!["__AllParameterSets".into()] } else { m.set_names.clone() };
    let syntax = binder::syntax(m);
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_key(|i| m.default_set & (1 << i) == 0);
    let mut line = syntax.iter();
    Value::array(
        order
            .into_iter()
            .map(|i| {
                let n = &names[i];
                let ps = m.params.iter().filter(|p| p.sets.iter().any(|s| s.mask & (1 << i) != 0)).map(|p| set_param(p, p.sets.iter().find(|s| s.mask & (1 << i) != 0))).collect();
                obj("System.Management.Automation.CommandParameterSetInfo", [
                    ("Name", Value::Str(n.clone())),
                    ("IsDefault", Value::Bool(m.default_set & (1 << i) != 0)),
                    ("Parameters", Value::array(ps)),
                    ("ToString", Value::string(line.next().map_or(String::new(), |s| s.split_once(' ').map_or(String::new(), |x| x.1.to_string())))),
                ])
            })
            .collect(),
    )
}

/// `is_advanced` lives here because only command objects ask for it.
trait Advanced {
    fn is_advanced(&self) -> bool;
}
impl Advanced for BlockAst {
    fn is_advanced(&self) -> bool {
        self.params.as_ref().is_some_and(|p| p.attrs.iter().any(|a| a.name.eq_ignore_ascii_case("CmdletBinding")))
    }
}

impl Shell {
    pub fn all_functions(&self) -> Vec<Rc<Function>> {
        let mut o: Vec<Rc<Function>> = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if let Some(f) = &*x.funcs.borrow() {
                for (k, v) in f.iter() {
                    if seen.insert(k.clone()) {
                        o.push(v.clone());
                    }
                }
            }
            s = x.parent.clone();
        }
        o.sort_by(|a, b| crate::text::compare(&a.name, &b.name, true));
        o
    }
    pub fn all_aliases(&self) -> Vec<Alias> {
        let mut o: Vec<Alias> = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if let Some(f) = &*x.aliases.borrow() {
                for (k, v) in f.iter() {
                    if seen.insert(k.clone()) {
                        o.push(v.clone());
                    }
                }
            }
            s = x.parent.clone();
        }
        o.sort_by(|a, b| crate::text::compare(&a.name, &b.name, true));
        o
    }
    pub fn alias_value(&mut self, a: &Alias) -> Value {
        let cmd = self.try_resolve(&a.target).ok().flatten().unwrap_or_else(|| CommandRef::App(a.target.clone()));
        Value::native(CmdInfo { cmd, alias: Some(a.clone()) })
    }
    /// `script:name` in a path of the function, alias or variable drive:
    /// runs `f` in that scope with the bare name.
    pub fn at_scope<T>(&mut self, path: &str, f: impl FnOnce(&mut Shell, &str) -> T) -> T {
        let Some((s, name)) = path.split_once(':').filter(|p| !p.1.is_empty()) else { return f(self, path) };
        let to = match s.to_ascii_lowercase().as_str() {
            "global" => self.global.clone(),
            "script" => self.script_scope(),
            "local" | "private" => self.scope.clone(),
            _ => return f(self, path),
        };
        let old = std::mem::replace(&mut self.scope, to);
        let r = f(self, name);
        self.scope = old;
        r
    }
    pub fn remove_function(&mut self, name: &str) -> bool {
        let k = name.to_lowercase();
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if x.funcs.borrow_mut().as_mut().is_some_and(|f| f.remove(&*k).is_some()) {
                self.state.command_epoch += 1;
                return true;
            }
            s = x.parent.clone();
        }
        false
    }
    pub fn remove_alias(&mut self, name: &str) -> bool {
        let k = name.to_lowercase();
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if x.aliases.borrow_mut().as_mut().is_some_and(|f| f.remove(&*k).is_some()) {
                self.state.command_epoch += 1;
                return true;
            }
            s = x.parent.clone();
        }
        false
    }
    /// A function that belongs to the shell. Its errors point at the caller.
    pub fn define_builtin(&mut self, name: &str, text: &str) -> R<()> {
        let b = crate::script::ScriptBlock::new(self.parse(text, Some(BUILTIN.into()))?);
        self.define_function(name, &Value::Block(b))
    }
    pub fn define_function(&mut self, name: &str, v: &Value) -> R<()> {
        let b = match v {
            Value::Block(b) => b.clone(),
            Value::Str(s) => crate::script::ScriptBlock::new(self.parse_snippet(s)?),
            Value::Null | Value::Empty => {
                self.remove_function(name);
                return Ok(());
            }
            _ => return throw("System.Management.Automation.PSArgumentException", "Cannot process argument because the value of argument \"value\" is not valid. Change the value of the \"value\" argument and run the operation again.", "Argument", "InvalidArgument", Value::Null),
        };
        self.scope.def_func(Rc::new(Function { name: name.into(), block: b, help: None, module: None, readonly: Cell::new(false), description: RefCell::new("".into()) }));
        self.state.command_epoch += 1;
        Ok(())
    }
}

pub struct FunctionProvider;
impl Provider for FunctionProvider {
    fn name(&self) -> &'static str {
        "Function"
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool {
        p.is_empty() || sh.at_scope(p, |sh, n| sh.find_function(n)).is_some()
    }
    fn names(&self, sh: &mut Shell, _: &str) -> R<Vec<(String, bool)>> {
        Ok(sh.all_functions().into_iter().map(|f| (f.name.to_string(), false)).collect())
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        if l.path.is_empty() {
            return Ok(Value::array(self.children(sh, l)?));
        }
        let Some(f) = sh.at_scope(&l.path, |sh, n| sh.find_function(n)) else { return Ok(Value::Null) };
        let v = CmdInfo::new(CommandRef::Function(f));
        decorate(&v, l, false);
        Ok(v)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, _: Option<&str>, v: Option<&Value>, _: bool) -> R<Value> {
        sh.at_scope(&l.path, |sh, n| sh.define_function(n, v.unwrap_or(&Value::str(""))))?;
        self.item(sh, l)
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.define_function(n, v))
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.remove_function(n));
        Ok(())
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        if let Some(f) = sh.at_scope(&l.path, |sh, n| sh.find_function(n)) {
            sh.at_scope(&l.path, |sh, n| sh.remove_function(n));
            sh.at_scope(new, |sh, n| sh.define_function(n, &Value::Block(f.block.clone())))?;
        }
        Ok(())
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, _: bool) -> R<()> {
        match sh.at_scope(&from.path, |sh, n| sh.find_function(n)) {
            Some(f) => sh.at_scope(&to.path, |sh, n| sh.define_function(n, &Value::Block(f.block.clone()))),
            None => Ok(()),
        }
    }
    fn get_content(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        Ok(sh.at_scope(&l.path, |sh, n| sh.find_function(n)).map_or(Value::Null, |f| Value::Block(f.block.clone())))
    }
    fn set_content(&self, sh: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.define_function(n, &Value::from_output(v)))
    }
}

pub struct AliasProvider;
impl Provider for AliasProvider {
    fn name(&self) -> &'static str {
        "Alias"
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool {
        p.is_empty() || sh.at_scope(p, |sh, n| sh.find_alias(n)).is_some()
    }
    fn names(&self, sh: &mut Shell, _: &str) -> R<Vec<(String, bool)>> {
        Ok(sh.all_aliases().into_iter().map(|f| (f.name.to_string(), false)).collect())
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        if l.path.is_empty() {
            return Ok(Value::array(self.children(sh, l)?));
        }
        let Some(a) = sh.at_scope(&l.path, |sh, n| sh.find_alias(n)) else { return Ok(Value::Null) };
        let v = sh.alias_value(&a);
        decorate(&v, l, false);
        Ok(v)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, _: Option<&str>, v: Option<&Value>, _: bool) -> R<Value> {
        sh.at_scope(&l.path, |sh, n| sh.set_alias(n, &v.map_or_else(|| "".into(), |v| v.to_str())));
        self.item(sh, l)
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.set_alias(n, &v.to_str()));
        Ok(())
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        sh.at_scope(&l.path, |sh, n| sh.remove_alias(n));
        Ok(())
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        if let Some(a) = sh.at_scope(&l.path, |sh, n| sh.find_alias(n)) {
            sh.at_scope(&l.path, |sh, n| sh.remove_alias(n));
            sh.at_scope(new, |sh, n| sh.set_alias(n, &a.target));
        }
        Ok(())
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, _: bool) -> R<()> {
        if let Some(a) = sh.at_scope(&from.path, |sh, n| sh.find_alias(n)) {
            sh.at_scope(&to.path, |sh, n| sh.set_alias(n, &a.target));
        }
        Ok(())
    }
    fn get_content(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        Ok(sh.at_scope(&l.path, |sh, n| sh.find_alias(n)).map_or(Value::Null, |a| Value::Str(a.target)))
    }
    fn set_content(&self, sh: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        self.set_item(sh, l, &Value::from_output(v))
    }
}
