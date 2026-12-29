//! Modules: a scope plus the list of what it exports.

use crate::error::{io, throw};
use crate::interp::*;
use crate::binder::Arg;
use crate::pipeline::{read_script, NullSink, Sink};
use crate::script::ScriptBlock;
use crate::text::Wildcard;
use crate::value::*;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub struct Module {
    pub name: Rc<str>,
    pub path: Rc<str>,
    pub version: RefCell<Rc<str>>,
    /// "Script", "Manifest", "Binary" (built in) or "Dynamic".
    pub kind: &'static str,
    pub scope: ScopeRef,
    pub functions: RefCell<Vec<(Rc<str>, Rc<Function>)>>,
    pub aliases: RefCell<Vec<(Rc<str>, Rc<str>)>>,
    pub variables: RefCell<Vec<Rc<str>>>,
    pub cmdlets: RefCell<Vec<Rc<str>>>,
    pub manifest: RefCell<Value>,
    pub on_remove: RefCell<Value>,
    pub private_data: RefCell<Value>,
    /// Set by Export-ModuleMember; without it every function is exported.
    pub explicit_export: RefCell<Option<Exports>>,
}

#[derive(Clone, Default)]
pub struct Exports {
    pub functions: Vec<Rc<str>>,
    pub aliases: Vec<Rc<str>>,
    pub variables: Vec<Rc<str>>,
    pub cmdlets: Vec<Rc<str>>,
}

/// Options of `Import-Module`.
#[derive(Default, Clone)]
pub struct ImportOpts {
    pub force: bool,
    pub global: bool,
    pub prefix: Option<Rc<str>>,
    pub functions: Option<Vec<Rc<str>>>,
    pub aliases: Option<Vec<Rc<str>>>,
    pub variables: Option<Vec<Rc<str>>>,
    pub cmdlets: Option<Vec<Rc<str>>>,
    pub no_clobber: bool,
    pub args: Vec<Value>,
    pub min_version: Option<Rc<str>>,
    pub required_version: Option<Rc<str>>,
}

impl Module {
    pub fn new(name: &str, path: &str, kind: &'static str, scope: ScopeRef) -> Module {
        Module {
            name: name.into(),
            path: path.into(),
            version: RefCell::new("0.0".into()),
            kind,
            scope,
            functions: RefCell::default(),
            aliases: RefCell::default(),
            variables: RefCell::default(),
            cmdlets: RefCell::default(),
            manifest: RefCell::new(Value::Null),
            on_remove: RefCell::new(Value::Null),
            private_data: RefCell::new(Value::Null),
            explicit_export: RefCell::new(None),
        }
    }
}

fn matches(list: &[Rc<str>], n: &str) -> bool {
    list.iter().any(|p| Wildcard::new(p, true).is_match(n))
}

/// Version shown for a module that is part of this program.
pub fn builtin_version(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "microsoft.powershell.core" => "7.7.0.500",
        "microsoft.powershell.archive" => "1.2.7",
        "microsoft.powershell.psresourceget" => "1.3.1",
        "microsoft.powershell.threadjob" => "2.2.0",
        "packagemanagement" => "1.4.8.1",
        "powershellget" => "2.2.6",
        "psreadline" => "2.4.5",
        _ => "7.0.0.0",
    }
}

/// Folders searched for modules, from `PSModulePath` plus our own.
pub fn module_paths() -> Vec<String> {
    let mut v: Vec<String> = std::env::var("PSModulePath").unwrap_or_default().split(';').filter(|s| !s.is_empty()).map(|s| s.replace('/', "\\")).collect();
    // Our own folders come first, or an old module of Windows PowerShell wins.
    let mut own = Vec::new();
    if let Some(d) = crate::provider::special_folder("MyDocuments") {
        own.push(format!("{d}\\RustyShell\\Modules"));
        own.push(format!("{d}\\PowerShell\\Modules"));
    }
    if let Ok(d) = std::env::var("ProgramFiles") {
        own.push(format!("{d}\\PowerShell\\Modules"));
    }
    own.retain(|p| !v.iter().any(|y| y.trim_end_matches('\\').eq_ignore_ascii_case(p)));
    own.append(&mut v);
    own
}

/// Version folders below a module folder, newest first.
fn versions(dir: &Path) -> Vec<(Vec<u64>, PathBuf)> {
    let mut v: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let p: Option<Vec<u64>> = n.split('.').map(|x| x.parse().ok()).collect();
            Some((p.filter(|p| p.len() > 1)?, e.path()))
        })
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v
}

fn module_file(dir: &Path, name: &str) -> Option<PathBuf> {
    ["psd1", "psm1"].iter().map(|e| dir.join(format!("{name}.{e}"))).find(|p| p.is_file())
}

/// All modules on the search path: name, file.
pub fn available_modules() -> Vec<(String, PathBuf)> {
    let mut o = Vec::new();
    for base in module_paths() {
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let d = e.path();
            if !d.is_dir() {
                continue;
            }
            let n = e.file_name().to_string_lossy().into_owned();
            let vs = versions(&d);
            let mut any = false;
            for (_, p) in &vs {
                if let Some(f) = module_file(p, &n) {
                    o.push((n.clone(), f));
                    any = true;
                }
            }
            if !any {
                if let Some(f) = module_file(&d, &n) {
                    o.push((n, f));
                }
            }
        }
    }
    o
}

impl Shell {
    pub fn import_module_value(&mut self, v: &Value) -> R<()> {
        for x in v.to_vec() {
            match &x {
                Value::Hash(h) => {
                    let n = h.get_str("ModuleName").unwrap_or(Value::Null).to_str();
                    let s = |k: &str| h.get_str(k).map(|v| v.to_str());
                    let o = ImportOpts { min_version: s("ModuleVersion"), required_version: s("RequiredVersion"), ..Default::default() };
                    self.import_module(&n, &o)?;
                }
                x => {
                    self.import_module(&x.to_str(), &ImportOpts::default())?;
                }
            }
        }
        Ok(())
    }

    /// Finds the file behind a module name or path.
    pub fn find_module_file(&self, name: &str, o: &ImportOpts) -> Option<PathBuf> {
        if name.contains(['\\', '/']) || name.to_ascii_lowercase().ends_with(".psm1") || name.to_ascii_lowercase().ends_with(".psd1") || name.to_ascii_lowercase().ends_with(".ps1") {
            let p = PathBuf::from(self.resolve_fs_path(name));
            if p.is_file() {
                return Some(p);
            }
            if p.is_dir() {
                let n = p.file_name()?.to_string_lossy().into_owned();
                if let Some(f) = module_file(&p, &n) {
                    return Some(f);
                }
                // A version folder is named after the version, not the module.
                if let Some(up) = p.parent().and_then(|d| d.file_name()) {
                    if let Some(f) = module_file(&p, &up.to_string_lossy()) {
                        return Some(f);
                    }
                }
                return versions(&p).into_iter().find_map(|(_, d)| module_file(&d, &n));
            }
            return ["psd1", "psm1", "ps1"].iter().map(|e| PathBuf::from(format!("{}.{e}", p.display()))).find(|p| p.is_file());
        }
        let num = |s: &str| s.split('.').map(|x| x.parse().unwrap_or(0)).collect::<Vec<u64>>();
        for base in module_paths() {
            let d = Path::new(&base).join(name);
            for (v, p) in versions(&d) {
                if o.min_version.as_ref().is_some_and(|m| v < num(m)) || o.required_version.as_ref().is_some_and(|m| v != num(m)) {
                    continue;
                }
                if let Some(f) = module_file(&p, name) {
                    return Some(f);
                }
            }
            if let Some(f) = module_file(&d, name) {
                return Some(f);
            }
        }
        None
    }

    pub fn is_builtin_module(name: &str) -> bool {
        crate::binder::all_cmdlet_names().iter().any(|(_, m, _)| m.eq_ignore_ascii_case(name))
    }

    pub fn import_module(&mut self, name: &str, o: &ImportOpts) -> R<Option<Rc<Module>>> {
        // Our own command families are always loaded.
        if Shell::is_builtin_module(name) || crate::binder::builtin_module_file(name) {
            return Ok(None);
        }
        let Some(file) = self.find_module_file(name, o) else {
            let v = o.required_version.as_ref().or(o.min_version.as_ref()).map_or(String::new(), |v| format!(" with version '{v}'"));
            return throw(
                "System.IO.FileNotFoundException",
                format!("The specified module '{name}'{v} was not loaded because no valid module file was found in any module directory."),
                "Modules_ModuleNotFound",
                "ResourceUnavailable",
                Value::str(name),
            );
        };
        let path = file.to_string_lossy().into_owned();
        if !o.force {
            if let Some(m) = self.modules.iter().find(|m| m.path.eq_ignore_ascii_case(&path)).cloned() {
                self.expose(&m, o)?;
                return Ok(Some(m));
            }
        } else if let Some(m) = self.modules.iter().find(|m| m.path.eq_ignore_ascii_case(&path)).cloned() {
            self.remove_module(&m)?;
        }
        let m = self.load_module_file(&file, o)?;
        self.register_module(m.clone(), o)?;
        Ok(Some(m))
    }

    pub fn register_module(&mut self, m: Rc<Module>, o: &ImportOpts) -> R<()> {
        self.modules.push(m.clone());
        self.state.modules_active += 1;
        self.expose(&m, o)
    }

    /// The nameless module behind `GetNewClosure()`: it owns a copy of the
    /// variables of the current scope.
    pub fn closure_module(&mut self) -> Rc<Module> {
        self.state.modules_active = self.state.modules_active.max(1);
        let scope = Scope::new(ScopeKind::Module, Some(self.global.clone()));
        {
            let from = self.scope.vars.borrow();
            let mut to = scope.vars.borrow_mut();
            // `$_` stays the one of the call.
            let it = crate::sym::intern("_");
            for v in from.iter().filter(|v| v.sym != it).filter(|v| v.opts.as_ref().is_none_or(|o| !(o.readonly || o.constant || o.private || o.all_scope))) {
                let i = to.push(v.sym, v.value.clone());
                to.vars[i].opts = v.opts.clone();
            }
        }
        let name = format!("__DynamicModule_{}", Value::Guid(crate::dotnet::new_guid()).to_string_lossy());
        let m = Rc::new(Module::new(&name, "", "Script", scope));
        m.scope.set_owner(Rc::downgrade(&m));
        m
    }

    /// Runs a module body in its own scope below the global one.
    pub fn run_module_body(&mut self, name: &str, path: &str, kind: &'static str, sb: Rc<ScriptBlock>, args: Vec<Value>) -> R<Rc<Module>> {
        self.run_module_body_to(name, path, kind, sb, args, &mut NullSink)
    }

    /// The same with the output of the body sent to `out`.
    pub fn run_module_body_to(&mut self, name: &str, path: &str, kind: &'static str, sb: Rc<ScriptBlock>, args: Vec<Value>, out: &mut dyn Sink) -> R<Rc<Module>> {
        self.state.modules_active += 1;
        let scope = Scope::new(ScopeKind::Module, Some(self.global.clone()));
        let m = Rc::new(Module::new(name, path, kind, scope.clone()));
        scope.set_owner(Rc::downgrade(&m));
        let sb = Rc::new(ScriptBlock { ast: sb.ast.clone(), bound: RefCell::new(Some(scope.clone())), module: RefCell::new(Some(m.clone())), free: std::cell::Cell::new(false), filter: false, this: RefCell::new(None), delegate: None });
        let old = std::mem::replace(&mut self.scope, scope.clone());
        let r = self.invoke_block_ex(&sb, args.into_iter().map(Arg::Pos).collect(), None, true, out);
        self.scope = old;
        r?;
        self.collect_exports(&m);
        Ok(m)
    }

    fn collect_exports(&mut self, m: &Rc<Module>) {
        let ex = m.explicit_export.borrow().clone();
        // Functions keep running inside the module scope.
        let mut funcs: Vec<(Rc<str>, Rc<Function>)> = Vec::new();
        if let Some(f) = &mut *m.scope.funcs.borrow_mut() {
            for v in f.values_mut() {
                let sb = Rc::new(ScriptBlock { ast: v.block.ast.clone(), bound: RefCell::new(Some(m.scope.clone())), module: RefCell::new(Some(m.clone())), free: std::cell::Cell::new(false), filter: v.block.filter, this: RefCell::new(None), delegate: None });
                let n = Rc::new(Function { name: v.name.clone(), block: sb, help: v.help.clone(), module: Some(m.clone()), readonly: std::cell::Cell::new(false), description: RefCell::new("".into()) });
                *v = n.clone();
                if ex.as_ref().is_none_or(|e| matches(&e.functions, &n.name)) {
                    funcs.push((n.name.clone(), n));
                }
            }
        }
        funcs.sort_by(|a, b| crate::text::compare(&a.0, &b.0, true));
        m.functions.borrow_mut().extend(funcs);
        if let (Some(e), Some(a)) = (&ex, &*m.scope.aliases.borrow()) {
            m.aliases.borrow_mut().extend(a.values().filter(|x| matches(&e.aliases, &x.name)).map(|x| (x.name.clone(), x.target.clone())));
        }
        if let Some(e) = &ex {
            let v: Vec<Rc<str>> = m.scope.vars.borrow().iter().map(|v| crate::sym::name(v.sym)).filter(|n| matches(&e.variables, n)).collect();
            m.variables.borrow_mut().extend(v);
        }
    }

    fn load_module_file(&mut self, file: &Path, o: &ImportOpts) -> R<Rc<Module>> {
        self.enter()?;
        let r = self.load_module_inner(file, o);
        self.depth -= 1;
        r
    }

    fn load_module_inner(&mut self, file: &Path, o: &ImportOpts) -> R<Rc<Module>> {
        let path = file.to_string_lossy().into_owned();
        let name = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let ext = file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        match ext.as_str() {
            "psd1" => self.load_manifest(file, &name, &path, o),
            "psm1" | "ps1" => {
                let t = self.load_script(&path)?;
                let b = self.parse(&t, Some(path.as_str().into()))?;
                self.run_module_body(&name, &path, "Script", ScriptBlock::new(b), o.args.clone())
            }
            _ => throw(
                "System.IO.FileLoadException",
                format!("The module '{path}' is a .NET assembly. This shell has no .NET runtime and cannot load binary modules."),
                "Modules_BinaryModuleNotSupported",
                "NotImplemented",
                Value::str(&path),
            ),
        }
    }

    /// Reads a `.psd1` file as data.
    pub fn read_data_file(&mut self, path: &str) -> R<Value> {
        let t = io(read_script(path), path)?;
        let b = self.parse(&t, Some(path.into()))?;
        // Only literals and a few safe constructs are meaningful here.
        if let Some(n) = crate::parser::unsafe_data(&b) {
            return throw("System.InvalidOperationException", format!("The file '{path}' contains '{n}', which is not allowed in a data file."), "InvalidDataFile", "InvalidOperation", Value::str(path));
        }
        self.call_block(&ScriptBlock::new(b), &[])
    }

    fn load_manifest(&mut self, file: &Path, name: &str, path: &str, o: &ImportOpts) -> R<Rc<Module>> {
        let v = self.read_data_file(path)?;
        let Value::Hash(h) = &v else {
            return throw("System.IO.InvalidDataException", format!("The module manifest '{path}' could not be processed because it does not contain a hashtable."), "Modules_InvalidManifest", "ResourceUnavailable", Value::str(path));
        };
        let dir = file.parent().unwrap_or(Path::new("."));
        let list = |k: &str| -> Option<Vec<Rc<str>>> { h.get_str(k).filter(|v| !v.is_null()).map(|v| v.to_vec().iter().map(|x| x.to_str()).filter(|s| !s.is_empty()).collect()) };
        for m in h.get_str("RequiredModules").map(|v| v.to_vec()).unwrap_or_default() {
            self.import_module_value(&m)?;
        }
        for s in list("ScriptsToProcess").unwrap_or_default() {
            let p = dir.join(&*s).to_string_lossy().into_owned();
            self.run_file(&p, vec![], true, &mut NullSink)?;
        }
        if let Some(f) = self.ext.load_ps1xml.clone() {
            for (k, format) in [("TypesToProcess", false), ("FormatsToProcess", true)] {
                for s in list(k).unwrap_or_default() {
                    f(self, &dir.join(&*s).to_string_lossy(), format)?;
                }
            }
        }
        let sub = ImportOpts { args: o.args.clone(), ..Default::default() };
        let mut parts: Vec<Rc<Module>> = Vec::new();
        for n in h.get_str("NestedModules").map(|v| v.to_vec()).unwrap_or_default() {
            let n = match &n {
                Value::Hash(h) => h.get_str("ModuleName").unwrap_or(Value::Null).to_str(),
                n => n.to_str(),
            };
            if let Some(f) = self.part_file(dir, &n) {
                parts.push(self.load_module_file(&f, &sub)?);
            } else {
                self.import_module(&n, &sub)?;
            }
        }
        let root = h.get_str("RootModule").or_else(|| h.get_str("ModuleToProcess")).map(|v| v.to_str()).filter(|s| !s.is_empty());
        let main = match &root {
            Some(r) => match self.part_file(dir, r) {
                Some(f) => {
                    let t = self.load_script(&f.to_string_lossy())?;
                    if f.extension().is_some_and(|e| e.eq_ignore_ascii_case("psd1") || e.eq_ignore_ascii_case("dll")) {
                        self.load_module_file(&f, &sub)?
                    } else {
                        let b = self.parse(&t, Some(f.to_string_lossy().into()))?;
                        self.run_module_body(name, path, "Script", ScriptBlock::new(b), o.args.clone())?
                    }
                }
                None => {
                    return throw("System.IO.FileNotFoundException", format!("The module '{name}' could not be loaded because its root module '{r}' was not found."), "Modules_ModuleFileNotFound", "ResourceUnavailable", Value::str(path));
                }
            },
            None => {
                let scope = Scope::new(ScopeKind::Module, Some(self.global.clone()));
                Rc::new(Module::new(name, path, "Manifest", scope))
            }
        };
        for p in parts {
            main.functions.borrow_mut().extend(p.functions.borrow().iter().cloned());
            main.aliases.borrow_mut().extend(p.aliases.borrow().iter().cloned());
            main.variables.borrow_mut().extend(p.variables.borrow().iter().cloned());
        }
        // The manifest narrows down what the parts export.
        if let Some(f) = list("FunctionsToExport") {
            main.functions.borrow_mut().retain(|x| matches(&f, &x.0));
        }
        if let Some(f) = list("AliasesToExport") {
            if main.explicit_export.borrow().is_none() {
                if let Some(a) = &*main.scope.aliases.borrow() {
                    *main.aliases.borrow_mut() = a.values().map(|x| (x.name.clone(), x.target.clone())).collect();
                }
            }
            main.aliases.borrow_mut().retain(|x| matches(&f, &x.0));
        }
        if let Some(f) = list("VariablesToExport") {
            main.variables.borrow_mut().retain(|x| matches(&f, x));
        }
        *main.version.borrow_mut() = h.get_str("ModuleVersion").map_or_else(|| "0.0".into(), |v| v.to_str());
        *main.private_data.borrow_mut() = h.get_str("PrivateData").unwrap_or(Value::Null);
        *main.manifest.borrow_mut() = v.clone();
        Ok(main)
    }

    fn part_file(&self, dir: &Path, n: &str) -> Option<PathBuf> {
        let p = dir.join(n);
        if p.is_file() {
            return Some(p);
        }
        ["psd1", "psm1", "ps1", "dll"].iter().map(|e| dir.join(format!("{n}.{e}"))).find(|p| p.is_file()).or_else(|| {
            let n = Path::new(n).file_name()?.to_string_lossy().into_owned();
            module_file(&p, &n)
        })
    }

    /// Makes exported members visible to the caller.
    pub fn expose(&mut self, m: &Rc<Module>, o: &ImportOpts) -> R<()> {
        let to = if o.global { self.global.clone() } else { self.current_module().map_or_else(|| self.global.clone(), |m| m.scope.clone()) };
        let named = |n: &str| match &o.prefix {
            Some(p) => match n.split_once('-') {
                Some((v, r)) => format!("{v}-{p}{r}"),
                None => format!("{p}{n}"),
            },
            None => n.to_string(),
        };
        let want = |l: &Option<Vec<Rc<str>>>, n: &str| l.as_ref().is_none_or(|l| matches(l, n));
        for (n, f) in m.functions.borrow().iter() {
            if want(&o.functions, n) && !(o.no_clobber && self.find_function(n).is_some()) {
                to.def_func(if o.prefix.is_some() {
                    Rc::new(Function { name: named(n).into(), block: f.block.clone(), help: f.help.clone(), module: f.module.clone(), readonly: std::cell::Cell::new(false), description: RefCell::new("".into()) })
                } else {
                    f.clone()
                });
            }
        }
        for (n, t) in m.aliases.borrow().iter() {
            if want(&o.aliases, n) {
                self.set_alias_in(&to, Alias { name: named(n).into(), target: t.clone(), readonly: false, constant: false, description: "".into(), module: m.name.clone() });
            }
        }
        for n in m.variables.borrow().iter() {
            if want(&o.variables, n) {
                let s = crate::sym::intern(n);
                if let Some(v) = m.scope.get(s) {
                    to.put(s, v);
                }
            }
        }
        self.state.command_epoch += 1;
        Ok(())
    }

    pub fn remove_module(&mut self, m: &Rc<Module>) -> R<()> {
        let on = m.on_remove.borrow().clone();
        if let Value::Block(b) = on {
            self.call_block(&b, &[])?;
        }
        let mut s = Some(self.scope.clone());
        while let Some(x) = s {
            if let Some(f) = &mut *x.funcs.borrow_mut() {
                f.retain(|_, f| !f.module.as_ref().is_some_and(|y| Rc::ptr_eq(y, m)));
            }
            if let Some(a) = &mut *x.aliases.borrow_mut() {
                a.retain(|_, a| a.module.is_empty() || a.module != m.name);
            }
            s = x.parent.clone();
        }
        for n in m.variables.borrow().iter() {
            self.global.vars.borrow_mut().remove(crate::sym::intern(n));
        }
        let n = self.modules.len();
        self.modules.retain(|x| !Rc::ptr_eq(x, m));
        self.state.modules_active -= (n - self.modules.len()) as u32;
        self.state.command_epoch += 1;
        // Break the cycle between the module and its scope.
        *m.scope.funcs.borrow_mut() = None;
        m.scope.set_owner(std::rc::Weak::new());
        Ok(())
    }
}
