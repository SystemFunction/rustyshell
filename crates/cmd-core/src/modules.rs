//! Module commands, manifests and loading modules on demand.

use crate::add;
use crate::variables::unsupported;
use rsh_core::binder;
use rsh_core::error::{throw, Position};
use rsh_core::format::{col, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::{Alias, Function, Scope, ScopeKind, Shell};
use rsh_core::members::ModuleObj;
use rsh_core::module::{available_modules, builtin_version, module_paths, Exports, ImportOpts, Module};
use rsh_core::pipeline::{CmdletEntry::*, Collect, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("get-module", Proc(get_module)),
        ("import-module", Proc(import_module)),
        ("remove-module", All(remove_module)),
        ("new-module", Proc(new_module)),
        ("export-modulemember", Proc(export_member)),
        ("new-modulemanifest", Proc(new_manifest)),
        ("test-modulemanifest", Proc(test_manifest)),
    ]);
    register_views(VIEWS);
    sh.ext.autoload = Some(Rc::new(autoload));
}

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["ModuleInfoGrouping"],
    group: Some(("    Directory: ", Get::F(|sh, v| {
        let p = sh.get_member(v, "ModuleBase")?.to_str();
        Ok(group_dir(&p))
    }))),
    kind: ViewKind::Table { autosize: false, cols: &[
        col("ModuleType", 10, Get::P("ModuleType")),
        col("Version", 10, Get::P("Version")),
        col("PreRelease", 10, Get::P("Prerelease")),
        col("Name", 35, Get::P("Name")),
        col("PSEdition", 9, Get::F(|sh, v| {
            let l = sh.get_member(v, "CompatiblePSEditions")?.to_vec();
            let has = |n: &str| l.iter().any(|x| x.to_str().eq_ignore_ascii_case(n));
            Ok(match (has("Core"), has("Desktop")) { (true, true) => "Core,Desk", (true, false) => "Core", _ => "Desk" }.into())
        })),
        col("ExportedCommands", 0, Get::F(|sh, v| {
            let c = sh.get_member(v, "ExportedCommands")?;
            let k = if let Value::Hash(h) = &c { h.keys() } else { vec![] };
            let l = k.iter().take(4).map(|k| k.to_string_lossy()).collect::<Vec<_>>().join(", ");
            Ok(match k.len() {
                1 => l,
                n => format!("{{{l}{}}}", if n > 4 { "…" } else { "" }),
            })
        })),
    ] },
}];

/// Folder that holds the module folder, skipping a version folder.
fn group_dir(base: &str) -> String {
    let p = std::path::Path::new(base);
    let ver = p.file_name().is_some_and(|n| n.to_string_lossy().split('.').all(|x| x.parse::<u32>().is_ok()));
    let p = if ver { p.parent().unwrap_or(p) } else { p };
    p.parent().unwrap_or(p).to_string_lossy().into_owned()
}

// ---- commands offered by modules on disk ----------------------------------------------

struct Offer {
    name: String,
    file: PathBuf,
    functions: Vec<String>,
    aliases: Vec<String>,
}

#[derive(Default)]
struct Index {
    found: RefCell<Option<(String, Instant, Rc<Vec<Offer>>)>>,
}

/// Words in quotes assigned to a key of a manifest, read without running it.
/// `None` when the key is missing or not a plain list.
fn quoted_list(text: &str, key: &str) -> Option<Vec<String>> {
    let mut at = None;
    let mut pos = 0;
    for l in text.split_inclusive('\n') {
        let t = l.trim_start();
        if t.len() > key.len() && t.is_char_boundary(key.len()) && t[..key.len()].eq_ignore_ascii_case(key) {
            if let Some(r) = t[key.len()..].trim_start().strip_prefix('=') {
                at = Some(pos + l.len() - r.len());
                break;
            }
        }
        pos += l.len();
    }
    let mut c = text[at?..].char_indices().peekable();
    let s = &text[at?..];
    let mut o = Vec::new();
    let mut comma = true;
    while let Some((i, x)) = c.next() {
        match x {
            '\'' | '"' => {
                let e = s[i + 1..].find(x)?;
                o.push(s[i + 1..i + 1 + e].to_string());
                while c.peek().is_some_and(|p| p.0 <= i + 1 + e) {
                    c.next();
                }
                comma = false;
            }
            '#' => {
                while c.peek().is_some_and(|p| p.1 != '\n') {
                    c.next();
                }
            }
            ',' | '@' | '(' | '`' => comma = true,
            ')' => break,
            '\n' if !comma => {
                // A list goes on after a line break only inside parentheses.
                if !s[..i].contains('(') {
                    break;
                }
            }
            x if x.is_whitespace() => {}
            _ => break,
        }
    }
    Some(o)
}

/// Names of functions defined at the start of a line.
fn defined_functions(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim_start_matches('\u{feff}');
            let r = l.get(..9).filter(|k| k.eq_ignore_ascii_case("function ")).map(|_| &l[9..])?;
            let n: String = r.trim_start().trim_start_matches("global:").chars().take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_')).collect();
            n.contains('-').then_some(n)
        })
        .collect()
}

fn offers(sh: &mut Shell) -> Rc<Vec<Offer>> {
    let ix = sh.ext.get::<Index>("module-index");
    let key = module_paths().join(";");
    if let Some((k, t, v)) = &*ix.found.borrow() {
        if *k == key && t.elapsed() < Duration::from_secs(5) {
            return v.clone();
        }
    }
    let mut o: Vec<Offer> = Vec::new();
    for (name, file) in available_modules() {
        // Our own version of a module wins, and only its newest version counts.
        if Shell::is_builtin_module(&name) || binder::builtin_module_file(&name) || o.iter().any(|x| x.name.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let Ok(text) = rsh_core::pipeline::read_script(&file.to_string_lossy()) else { continue };
        let script = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("psm1"));
        let (functions, aliases) = if script {
            (defined_functions(&text), vec![])
        } else {
            let mut parts = quoted_list(&text, "RootModule").or_else(|| quoted_list(&text, "ModuleToProcess")).unwrap_or_default();
            parts.extend(quoted_list(&text, "NestedModules").unwrap_or_default());
            // Assemblies and CIM definitions cannot be loaded here.
            if !parts.iter().any(|p| !p.to_ascii_lowercase().ends_with(".dll") && !p.to_ascii_lowercase().ends_with(".cdxml") && p.contains('.')) {
                continue;
            }
            let mut f = quoted_list(&text, "FunctionsToExport").unwrap_or_else(|| vec!["*".into()]);
            if f.iter().any(|x| x.contains('*')) {
                f.clear();
                for p in &parts {
                    if let Ok(t) = rsh_core::pipeline::read_script(&file.with_file_name(p).to_string_lossy()) {
                        f.extend(defined_functions(&t));
                    }
                }
            }
            (f, quoted_list(&text, "AliasesToExport").unwrap_or_default())
        };
        o.push(Offer { name, file, functions, aliases });
    }
    let o = Rc::new(o);
    *ix.found.borrow_mut() = Some((key, Instant::now(), o.clone()));
    o
}

fn empty_block(sh: &mut Shell) -> Rc<ScriptBlock> {
    match sh.parse("{}", None) {
        Ok(b) => ScriptBlock::new(b),
        Err(_) => unreachable!("an empty block parses"),
    }
}

fn stub(name: &str, b: &Rc<ScriptBlock>, m: &Rc<Module>) -> Rc<Function> {
    Rc::new(Function { name: name.into(), block: b.clone(), help: None, module: Some(m.clone()), readonly: Cell::new(false), description: RefCell::new("".into()) })
}

/// Functions of modules that are not loaded, as listed in their manifests.
pub fn offered(sh: &mut Shell, f: impl Fn(&str) -> bool) -> Vec<Rc<Function>> {
    let mut o = Vec::new();
    let b = empty_block(sh);
    for x in offers(sh).iter() {
        if sh.modules.iter().any(|m| m.name.eq_ignore_ascii_case(&x.name)) || !x.functions.iter().any(|n| f(n)) {
            continue;
        }
        let m = Rc::new(Module::new(&x.name, &x.file.to_string_lossy(), "Script", sh.global.clone()));
        if let Ok(t) = rsh_core::pipeline::read_script(&x.file.to_string_lossy()) {
            if let Some(v) = quoted_list(&t, "ModuleVersion").and_then(|v| v.into_iter().next()) {
                *m.version.borrow_mut() = v.into();
            }
        }
        o.extend(x.functions.iter().filter(|n| f(n)).map(|n| stub(n, &b, &m)));
    }
    o
}

/// Loads the module that offers a command. Called for unknown names.
fn autoload(sh: &mut Shell, name: &str) -> R<bool> {
    // `Module\Command`
    if let Some((m, c)) = name.split_once('\\') {
        if !m.trim_matches('.').is_empty() && !m.contains(['/', ':', '*', '?']) && !c.contains(['\\', '/']) && !sh.modules.iter().any(|x| x.name.eq_ignore_ascii_case(m)) {
            if let Some(x) = offers(sh).iter().find(|x| x.name.eq_ignore_ascii_case(m) && x.functions.iter().any(|n| n.eq_ignore_ascii_case(c))) {
                sh.import_module(&x.file.to_string_lossy(), &ImportOpts { global: true, ..Default::default() })?;
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // Paths and known commands never come from a module on disk.
    if name.contains(['\\', '/', ':', '*', '?']) || binder::cmdlet_meta(&name.to_ascii_lowercase()).is_some() {
        return Ok(false);
    }
    let pref = sh.get_var("PSModuleAutoLoadingPreference").map(|v| v.to_string_lossy()).unwrap_or_default();
    if pref.eq_ignore_ascii_case("None") {
        return Ok(false);
    }
    let all = offers(sh);
    let is = |l: &[String]| l.iter().any(|n| n.eq_ignore_ascii_case(name));
    let Some(x) = all.iter().find(|x| is(&x.functions) || is(&x.aliases)) else { return Ok(false) };
    if sh.modules.iter().any(|m| m.name.eq_ignore_ascii_case(&x.name)) {
        return Ok(false);
    }
    let o = ImportOpts { global: true, ..Default::default() };
    match sh.import_module(&x.file.to_string_lossy(), &o) {
        Ok(_) => Ok(true),
        Err(Flow::Throw(e)) => throw(
            "System.Management.Automation.CommandNotFoundException",
            format!("The '{name}' command was found in the module '{}', but the module could not be loaded due to the following error: [{}]\nFor more information, run 'Import-Module {}'.", x.name, e.message(), x.name),
            "CouldNotAutoloadMatchingModule",
            "ObjectNotFound",
            Value::str(name),
        ),
        Err(e) => Err(e),
    }
}

// ---- modules that are part of this program -----------------------------------------------

#[derive(Default)]
struct Builtins {
    made: RefCell<HashMap<String, Rc<Module>>>,
    /// Built-in modules a script has imported.
    loaded: RefCell<Vec<String>>,
}

fn builtin_names() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = binder::all_cmdlet_names().iter().map(|x| x.1).filter(|m| *m != "Microsoft.PowerShell.Core").collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn builtin(sh: &mut Shell, name: &str) -> Option<Rc<Module>> {
    let n = *builtin_names().iter().find(|x| x.eq_ignore_ascii_case(name) || name.eq_ignore_ascii_case("ThreadJob") && **x == "Microsoft.PowerShell.ThreadJob")?;
    let t = sh.ext.get::<Builtins>("builtin-modules");
    if let Some(m) = t.made.borrow().get(n) {
        return Some(m.clone());
    }
    let home = sh.get_var("PSHOME").map(|v| v.to_string_lossy()).unwrap_or_default();
    let kind = match n {
        "Microsoft.PowerShell.PSResourceGet" | "Microsoft.PowerShell.ThreadJob" => "Binary",
        "PackageManagement" | "PowerShellGet" | "PSReadLine" | "PSDiagnostics" => "Script",
        _ => "Manifest",
    };
    let m = Rc::new(Module::new(n, &format!("{home}\\Modules\\{n}\\{n}.psd1"), kind, Scope::new(ScopeKind::Module, Some(sh.global.clone()))));
    *m.version.borrow_mut() = builtin_version(n).into();
    let b = empty_block(sh);
    for (c, md, is_func) in binder::all_cmdlet_names() {
        if md == n && sh.cmdlets.contains_key(c.to_ascii_lowercase().as_str()) {
            if is_func {
                m.functions.borrow_mut().push((c.into(), stub(c, &b, &m)));
            } else {
                m.cmdlets.borrow_mut().push(c.into());
            }
        }
    }
    let h = PsHash::table();
    h.set_str("CompatiblePSEditions", Value::array(vec![Value::str("Core")]));
    h.set_str("Author", Value::str("RustyShell"));
    *m.manifest.borrow_mut() = Value::hash(h);
    t.made.borrow_mut().insert(n.into(), m.clone());
    Some(m)
}

fn loaded_builtins(sh: &mut Shell) -> Vec<Rc<Module>> {
    let l = sh.ext.get::<Builtins>("builtin-modules").loaded.borrow().clone();
    let mut v = vec!["Microsoft.PowerShell.Management".to_string(), "Microsoft.PowerShell.Utility".to_string()];
    v.extend(l.into_iter().filter(|n| !n.starts_with("Microsoft.PowerShell.Management") && n != "Microsoft.PowerShell.Utility"));
    v.iter().filter_map(|n| builtin(sh, n)).collect()
}

/// The module object, tagged so that listings show it with its folder.
fn listed(m: Rc<Module>) -> Value {
    let v = NativeRef::new(ModuleObj(m));
    v.0.tags.borrow_mut().push("ModuleInfoGrouping".into());
    Value::Native(v)
}

// ---- Get-Module --------------------------------------------------------------------------------

/// Name and version limits of a module specification.
#[derive(Default, Clone)]
struct Spec {
    name: String,
    min: Option<Rc<str>>,
    max: Option<Rc<str>>,
    exact: Option<Rc<str>>,
}

impl Spec {
    fn of(v: &Value) -> Spec {
        match v {
            Value::Hash(h) => {
                let s = |k: &str| h.get_str(k).filter(|v| !v.is_null()).map(|v| v.to_str());
                Spec { name: s("ModuleName").map(|n| n.to_string()).unwrap_or_default(), min: s("ModuleVersion"), max: s("MaximumVersion"), exact: s("RequiredVersion") }
            }
            v => Spec { name: v.to_str().to_string(), ..Default::default() },
        }
    }
    fn fits(&self, version: &str) -> bool {
        let num = |s: &str| {
            let mut v: Vec<u64> = s.split('.').map(|x| if x == "*" { u64::MAX } else { x.parse().unwrap_or(0) }).collect();
            v.resize(4, 0);
            v
        };
        let v = num(version);
        self.min.as_ref().is_none_or(|m| v >= num(m)) && self.max.as_ref().is_none_or(|m| v <= num(m)) && self.exact.as_ref().is_none_or(|m| v == num(m))
    }
}

fn specs(cx: &Cx, plain: &str) -> Vec<Spec> {
    let mut v: Vec<Spec> = cx.args.vec(plain).iter().map(Spec::of).collect();
    v.extend(cx.args.vec("FullyQualifiedName").iter().map(Spec::of));
    v
}

/// A module on disk described without loading it.
fn describe(sh: &mut Shell, name: &str, file: &std::path::Path) -> Rc<Module> {
    let path = file.to_string_lossy().into_owned();
    let script = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("psm1"));
    let mut kind = "Script";
    let mut man = Value::Null;
    if !script {
        man = sh.read_data_file(&path).unwrap_or(Value::Null);
        kind = "Manifest";
        if let Value::Hash(h) = &man {
            let r = h.get_str("RootModule").or_else(|| h.get_str("ModuleToProcess")).map(|v| v.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if r.ends_with(".dll") {
                kind = "Binary";
            } else if r.ends_with(".cdxml") {
                kind = "Cim";
            } else if !r.is_empty() {
                kind = "Script";
            }
        }
    }
    let m = Rc::new(Module::new(name, &path, kind, sh.global.clone()));
    let b = empty_block(sh);
    if let Value::Hash(h) = &man {
        let list = |k: &str| -> Vec<Rc<str>> { h.get_str(k).map(|v| v.to_vec().iter().map(|x| x.to_str()).filter(|x| !x.is_empty() && !x.contains('*')).collect()).unwrap_or_default() };
        *m.version.borrow_mut() = h.get_str("ModuleVersion").map_or_else(|| "0.0".into(), |v| v.to_str());
        *m.functions.borrow_mut() = list("FunctionsToExport").into_iter().map(|n| (n.clone(), stub(&n, &b, &m))).collect();
        *m.cmdlets.borrow_mut() = list("CmdletsToExport");
        *m.aliases.borrow_mut() = list("AliasesToExport").into_iter().map(|n| (n.clone(), n)).collect();
        *m.private_data.borrow_mut() = h.get_str("PrivateData").unwrap_or(Value::Null);
    }
    if m.functions.borrow().is_empty() {
        let all = offers(sh);
        if let Some(o) = all.iter().find(|o| o.file == file) {
            *m.functions.borrow_mut() = o.functions.iter().map(|n| (n.as_str().into(), stub(n, &b, &m))).collect();
        }
    }
    *m.manifest.borrow_mut() = man;
    m
}

fn get_module(cx: &mut Cx) -> R<()> {
    if cx.args.has("PSSession") || cx.args.has("CimSession") {
        return unsupported(cx, "modules of remote computers cannot be listed.");
    }
    let want = specs(cx, "Name");
    let hit = |n: &str| want.is_empty() || want.iter().any(|w| Wildcard::new(&w.name, true).is_match(n));
    let fits = |m: &Module| want.is_empty() || want.iter().any(|w| Wildcard::new(&w.name, true).is_match(&m.name) && w.fits(&m.version.borrow()));
    if !cx.switch("ListAvailable") {
        let mut l: Vec<Rc<Module>> = loaded_builtins(cx.sh);
        l.extend(cx.sh.modules.iter().cloned());
        // Modules imported by a module are seen only from inside it.
        l.retain(|m| hit(&m.name) && fits(m));
        for m in l {
            cx.write(Value::native(ModuleObj(m)))?;
        }
        return Ok(());
    }
    // A path lists the modules found there.
    if let Some(p) = want.iter().find(|w| w.name.contains(['\\', '/'])) {
        if let Some(f) = cx.sh.find_module_file(&p.name, &ImportOpts::default()) {
            let n = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let m = describe(cx.sh, &n, &f);
            return cx.write(listed(m));
        }
        return Ok(());
    }
    for (n, f) in available_modules() {
        cx.sh.check_interrupt()?;
        if !hit(&n) {
            continue;
        }
        let m = describe(cx.sh, &n, &f);
        if fits(&m) {
            cx.write(listed(m))?;
        }
    }
    for n in builtin_names() {
        if hit(n) {
            if let Some(m) = builtin(cx.sh, n).filter(|m| fits(m)) {
                cx.write(listed(m))?;
            }
        }
    }
    Ok(())
}

// ---- Import-Module --------------------------------------------------------------------------------

const VERBS: &str = " add approve assert backup block build checkpoint clear close compare complete compress confirm connect convert convertfrom convertto copy debug deny deploy disable disconnect dismount edit enable enter exit expand export find foreach format get grant group hide import initialize install invoke join limit lock measure merge mount move new open optimize out ping pop protect publish push read receive redo register remove rename repair request reset resize resolve restart restore resume revoke save search select send set show skip sort split start step stop submit suspend switch sync tee test trace unblock undo uninstall unlock unprotect unpublish unregister update use wait watch where write ";

fn import_module(cx: &mut Cx) -> R<()> {
    if cx.args.has("Assembly") {
        return unsupported(cx, "there is no .NET runtime, so assemblies cannot be loaded.");
    }
    if cx.args.has("PSSession") || cx.args.has("CimSession") {
        return unsupported(cx, "modules of remote computers cannot be imported. Use Invoke-Command with a session instead.");
    }
    let list = |n: &str| cx.args.has(n).then(|| cx.args.strs(n));
    let mut o = ImportOpts {
        force: cx.switch("Force"),
        global: cx.switch("Global") || cx.str("Scope").is_some_and(|s| s.eq_ignore_ascii_case("Global")),
        prefix: cx.str("Prefix"),
        functions: list("Function"),
        aliases: list("Alias"),
        variables: list("Variable"),
        cmdlets: list("Cmdlet"),
        no_clobber: cx.switch("NoClobber"),
        args: cx.args.vec("ArgumentList"),
        min_version: cx.str("MinimumVersion"),
        required_version: cx.str("RequiredVersion"),
    };
    for v in cx.args.vec("ModuleInfo") {
        let Some(m) = v.as_native::<ModuleObj>().map(|m| m.0.clone()) else { continue };
        if builtin(cx.sh, &m.name).is_some_and(|b| Rc::ptr_eq(&b, &m)) {
            done(cx, m)?;
        } else if cx.sh.modules.iter().any(|x| Rc::ptr_eq(x, &m)) || m.path.is_empty() {
            if !cx.sh.modules.iter().any(|x| Rc::ptr_eq(x, &m)) {
                cx.sh.modules.push(m.clone());
                cx.sh.state.modules_active += 1;
            }
            cx.sh.expose(&m, &o)?;
            done(cx, m)?;
        } else {
            let p = m.path.clone();
            load(cx, &p, &o)?;
        }
    }
    for s in specs(cx, "Name") {
        if s.min.is_some() {
            o.min_version = s.min.clone();
        }
        if s.exact.is_some() {
            o.required_version = s.exact.clone();
        }
        load(cx, &s.name, &o)?;
    }
    Ok(())
}

fn load(cx: &mut Cx, name: &str, o: &ImportOpts) -> R<()> {
    let names: Vec<String> = if Wildcard::has_wildcards(name) && !name.contains(['\\', '/']) {
        let w = Wildcard::new(name, true);
        let mut v: Vec<String> = available_modules().into_iter().map(|m| m.0).chain(builtin_names().into_iter().map(String::from)).filter(|n| w.is_match(n)).collect();
        v.sort();
        v.dedup();
        v
    } else {
        vec![name.to_string()]
    };
    for n in names {
        if let Some(f) = cx.sh.find_module_file(&n, o).filter(|_| !Shell::is_builtin_module(&n)) {
            cx.sh.verbose(&format!("Loading module from path '{}'.", f.display()))?;
        }
        let here = Some(Position { src: cx.sh.src.clone(), span: cx.sh.cmd.span });
        let r = cx.sh.import_module(&n, o).map_err(|e| match e {
            // `throw` inside the module ends the import, not the caller.
            Flow::Throw(e) if e.fatal.get() && !e.parse => {
                e.fatal.set(false);
                // Titled by its kind, but shown at the call of Import-Module.
                *e.pos.borrow_mut() = here.clone();
                *e.command.borrow_mut() = Some("".into());
                Flow::Throw(e)
            }
            e => e,
        });
        let Some(m) = cx.soften(r)? else { continue };
        match m {
            Some(m) => {
                check_names(cx, &m)?;
                done(cx, m)?;
            }
            None => {
                if let Some(m) = builtin(cx.sh, &n) {
                    let t = cx.sh.ext.get::<Builtins>("builtin-modules");
                    if !t.loaded.borrow().iter().any(|x| **x == *m.name) {
                        t.loaded.borrow_mut().push(m.name.to_string());
                    }
                    done(cx, m)?;
                }
            }
        }
    }
    Ok(())
}

fn check_names(cx: &mut Cx, m: &Rc<Module>) -> R<()> {
    if cx.switch("DisableNameChecking") {
        return Ok(());
    }
    let odd: Vec<Rc<str>> = m.functions.borrow().iter().map(|f| f.0.clone()).filter(|n| n.split_once('-').is_some_and(|(v, r)| !r.is_empty() && !VERBS.contains(&format!(" {} ", v.to_ascii_lowercase())))).collect();
    if odd.is_empty() {
        return Ok(());
    }
    cx.sh.warn(&format!("The names of some imported commands from the module '{}' include unapproved verbs that might make them less discoverable. To find the commands with unapproved verbs, run the Import-Module command again with the Verbose parameter. For a list of approved verbs, type Get-Verb.", m.name))?;
    for n in odd {
        cx.sh.verbose(&format!("The '{n}' command in the {}' module was imported, but because its name does not include an approved verb, it might be difficult to find. For a list of approved verbs, type Get-Verb.", m.name))?;
    }
    Ok(())
}

fn done(cx: &mut Cx, m: Rc<Module>) -> R<()> {
    if cx.switch("AsCustomObject") {
        let v = custom_object(cx.sh, &m)?;
        return cx.write(v);
    }
    if cx.switch("PassThru") {
        cx.write(Value::native(ModuleObj(m)))?;
    }
    Ok(())
}

/// Exported functions as methods and variables as live properties.
fn custom_object(sh: &mut Shell, m: &Rc<Module>) -> R<Value> {
    let o = PsObject::custom();
    for n in m.variables.borrow().iter() {
        let bind = |sh: &mut Shell, t: &str| -> R<Rc<ScriptBlock>> {
            let ast = sh.parse(t, None)?;
            Ok(Rc::new(ScriptBlock { ast, bound: RefCell::new(Some(m.scope.clone())), module: RefCell::new(Some(m.clone())), free: std::cell::Cell::new(false), filter: false, this: RefCell::new(None), delegate: None }))
        };
        let get = bind(sh, &format!("${{script:{n}}}"))?;
        let set = bind(sh, &format!("$script:{{{n}}} = $args[0]").replace("$script:{", "${script:"))?;
        o.members.borrow_mut().set(n.clone(), Member::Script { get: Some(get), set: Some(set) });
    }
    for (n, f) in m.functions.borrow().iter() {
        o.members.borrow_mut().set(n.clone(), Member::Method(f.block.clone()));
    }
    Ok(Value::Obj(Rc::new(o)))
}

fn remove_module(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let mut l: Vec<Rc<Module>> = Vec::new();
    let mut known = false;
    let mut want = specs(cx, "Name");
    for v in items.into_iter().chain(cx.args.vec("ModuleInfo")) {
        match v.as_native::<ModuleObj>() {
            Some(m) => {
                if !l.iter().any(|x| Rc::ptr_eq(x, &m.0)) {
                    l.push(m.0.clone());
                }
            }
            None if cx.piped => want.push(Spec::of(&v)),
            None => {}
        }
    }
    for s in &want {
        let w = Wildcard::new(&s.name, true);
        let t = cx.sh.ext.get::<Builtins>("builtin-modules");
        let n = t.loaded.borrow().len();
        t.loaded.borrow_mut().retain(|x| !w.is_match(x));
        known |= t.loaded.borrow().len() != n || Shell::is_builtin_module(&s.name);
        let path = s.name.contains(['\\', '/']).then(|| cx.sh.resolve_fs_path(&s.name));
        for m in cx.sh.modules.iter() {
            if (w.is_match(&m.name) || path.as_ref().is_some_and(|p| p.eq_ignore_ascii_case(&m.path))) && s.fits(&m.version.borrow()) && !l.iter().any(|x| Rc::ptr_eq(x, m)) {
                l.push(m.clone());
            }
        }
    }
    let mut any = known;
    for m in l {
        if !cx.sh.modules.iter().any(|x| Rc::ptr_eq(x, &m)) {
            continue;
        }
        any = true;
        if cx.should_process(&format!("{} (Path: '{}')", m.name, m.path), "Remove-Module")? {
            cx.sh.remove_module(&m)?;
        }
    }
    if !any && !want.iter().any(|w| Wildcard::has_wildcards(&w.name)) {
        cx.err(
            "System.InvalidOperationException",
            "No modules were removed. Verify that the specification of modules to remove is correct and those modules exist in the runspace.",
            "Modules_NoModulesRemoved",
            "ResourceUnavailable",
            Value::Null,
        )?;
    }
    Ok(())
}

fn new_module(cx: &mut Cx) -> R<()> {
    let Some(Value::Block(b)) = cx.args.get("ScriptBlock").cloned() else { return Ok(()) };
    let name = cx.str("Name").map_or_else(|| format!("__DynamicModule_{}", Value::Guid(rsh_core::dotnet::new_guid()).to_string_lossy()), |n| n.to_string());
    let args = cx.args.vec("ArgumentList");
    let mut c = Collect::default();
    let m = cx.sh.run_module_body_to(&name, "", "Script", b, args, &mut c)?;
    if cx.switch("AsCustomObject") {
        let v = custom_object(cx.sh, &m)?;
        return cx.write(v);
    }
    let f = cx.args.has("Function").then(|| cx.args.strs("Function"));
    let o = ImportOpts { functions: f, ..Default::default() };
    cx.sh.state.modules_active += 1;
    cx.sh.expose(&m, &o)?;
    if cx.switch("ReturnResult") {
        return cx.write_all(c.0);
    }
    cx.write(Value::native(ModuleObj(m)))
}

fn export_member(cx: &mut Cx) -> R<()> {
    let Some(m) = cx.sh.current_module() else {
        return throw("System.InvalidOperationException", "The Export-ModuleMember cmdlet can only be called from inside a module.", "Modules_CanOnlyExecuteExportModuleMemberInsideAModule", "PermissionDenied", Value::Null);
    };
    let mut e = m.explicit_export.borrow_mut();
    let e = e.get_or_insert_with(Exports::default);
    e.functions.extend(cx.args.strs("Function"));
    e.aliases.extend(cx.args.strs("Alias"));
    e.variables.extend(cx.args.strs("Variable"));
    e.cmdlets.extend(cx.args.strs("Cmdlet"));
    // Aliases may be defined with a scope of their own; keep them resolvable.
    if let Some(a) = &mut *m.scope.aliases.borrow_mut() {
        for x in a.values_mut() {
            let x: &mut Alias = x;
            x.module = m.name.clone();
        }
    }
    Ok(())
}

// ---- manifests ------------------------------------------------------------------------------------------

/// Text of a value in a manifest.
pub fn literal(v: &Value) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    match v {
        Value::Hash(h) => format!("@{{{}}}", h.entries().iter().map(|(k, v)| format!("{} = {}", q(&k.to_str()), literal(v))).collect::<Vec<_>>().join("; ")),
        Value::Bool(b) => if *b { "$true" } else { "$false" }.into(),
        v if v.is_number() => v.to_string_lossy(),
        v => q(&v.to_string_lossy()),
    }
}

pub fn literal_list(v: &[Value]) -> String {
    match v.len() {
        0 => "@()".into(),
        _ => {
            // Wrap long lists.
            let mut o = String::new();
            let mut w = 0;
            for (i, x) in v.iter().enumerate() {
                let t = literal(x);
                if i > 0 {
                    o += ", ";
                    if w + t.len() > 60 {
                        o += "\r\n               ";
                        w = 0;
                    }
                }
                w += t.len() + 2;
                o += &t;
            }
            o
        }
    }
}

fn new_manifest(cx: &mut Cx) -> R<()> {
    let p = cx.str("Path").unwrap_or_else(|| "".into());
    if !p.to_ascii_lowercase().ends_with(".psd1") {
        return throw("System.ArgumentException", format!("The module manifest path '{p}' is not valid. The value of the Path argument must resolve to a single file that has a '.psd1' extension. Change the value of the Path argument to point to a valid psd1 file, and then try again."), "Modules_InvalidModuleManifestPath", "InvalidArgument", Value::Str(p));
    }
    let path = cx.sh.resolve_fs_path(&p);
    let author = cx.str("Author").unwrap_or_else(|| std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default().into());
    let company = cx.str("CompanyName").unwrap_or_else(|| "Unknown".into());
    let now = rsh_core::datetime::DateTime::now();
    let c = rsh_core::culture::current();
    let year = rsh_core::datetime::format(&now, "yyyy", &c);
    let date = rsh_core::datetime::format(&now, "d", &c);
    let name = std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let guid = cx.args.get("Guid").cloned().unwrap_or_else(|| Value::Guid(rsh_core::dotnet::new_guid()));
    let mut o = format!("#\r\n# Module manifest for module '{name}'\r\n#\r\n# Generated by: {author}\r\n#\r\n# Generated on: {date}\r\n#\r\n\r\n@{{\r\n\r\n");
    let one = |n: &str| cx.args.get(n).filter(|v| !v.is_null()).map(literal);
    let many = |n: &str| cx.args.has(n).then(|| literal_list(&cx.args.vec(n)));
    let star = |n: &str| Some(many(n).unwrap_or_else(|| "'*'".into()));
    let quote = |s: &str| Some(format!("'{}'", s.replace('\'', "''")));
    // Description, key, value, placeholder for a key that is left out.
    let keys: Vec<(&str, &str, Option<String>, &str)> = vec![
        ("Script or binary module file of this manifest.", "RootModule", one("RootModule"), "''"),
        ("Version number of this module.", "ModuleVersion", one("ModuleVersion").or(Some("'0.0.1'".into())), ""),
        ("Editions of PowerShell that can use it.", "CompatiblePSEditions", many("CompatiblePSEditions"), "@()"),
        ("Unique ID of this module.", "GUID", quote(&guid.to_string_lossy()), ""),
        ("Author of this module.", "Author", quote(&author), ""),
        ("Company or vendor of this module.", "CompanyName", quote(&company), ""),
        ("Copyright statement.", "Copyright", one("Copyright").or_else(|| quote(&format!("(c) {year} {author}. All rights reserved."))), ""),
        ("What the module does.", "Description", one("Description"), "''"),
        ("Lowest version of the PowerShell engine it needs.", "PowerShellVersion", one("PowerShellVersion"), "''"),
        ("Name of the PowerShell host it needs.", "PowerShellHostName", one("PowerShellHostName"), "''"),
        ("Lowest version of the PowerShell host it needs.", "PowerShellHostVersion", one("PowerShellHostVersion"), "''"),
        ("Lowest version of the .NET Framework it needs (Desktop edition only).", "DotNetFrameworkVersion", one("DotNetFrameworkVersion"), "''"),
        ("Lowest version of the common language runtime it needs (Desktop edition only).", "ClrVersion", one("ClrVersion"), "''"),
        ("Processor architecture (None, X86, Amd64) it needs.", "ProcessorArchitecture", one("ProcessorArchitecture"), "''"),
        ("Modules that are imported before this one.", "RequiredModules", many("RequiredModules"), "@()"),
        ("Assemblies that are loaded before this module.", "RequiredAssemblies", many("RequiredAssemblies"), "@()"),
        ("Scripts (.ps1) that run in the caller's scope before the import.", "ScriptsToProcess", many("ScriptsToProcess"), "@()"),
        ("Type files (.ps1xml) to load with the module.", "TypesToProcess", many("TypesToProcess"), "@()"),
        ("Format files (.ps1xml) to load with the module.", "FormatsToProcess", many("FormatsToProcess"), "@()"),
        ("Modules to load as parts of the root module.", "NestedModules", many("NestedModules"), "@()"),
        ("Functions to export. A plain list without wildcards loads fastest.", "FunctionsToExport", star("FunctionsToExport"), ""),
        ("Cmdlets to export.", "CmdletsToExport", star("CmdletsToExport"), ""),
        ("Variables to export.", "VariablesToExport", star("VariablesToExport"), ""),
        ("Aliases to export.", "AliasesToExport", star("AliasesToExport"), ""),
        ("DSC resources to export.", "DscResourcesToExport", many("DscResourcesToExport"), "@()"),
        ("All modules packed with this module.", "ModuleList", many("ModuleList"), "@()"),
        ("All files packed with this module.", "FileList", many("FileList"), "@()"),
    ];
    for (doc, k, v, blank) in keys {
        o += &format!("# {doc}\r\n");
        o += &match v {
            Some(v) => format!("{k} = {v}\r\n\r\n"),
            None => format!("# {k} = {blank}\r\n\r\n"),
        };
    }
    o += "# Private data passed to the root module, with metadata for galleries in PSData.\r\nPrivateData = @{\r\n\r\n";
    if let Some(Value::Hash(h)) = cx.args.get("PrivateData") {
        for (k, v) in h.entries() {
            if !k.to_str().eq_ignore_ascii_case("PSData") {
                let v = match &v {
                    Value::Array(_) => literal_list(&v.to_vec()),
                    v => literal(v),
                };
                o += &format!("    {} = {v}\r\n\r\n", k.to_str());
            }
        }
    }
    o += "    PSData = @{\r\n\r\n";
    let flag = cx.args.has("RequireLicenseAcceptance").then(|| if cx.switch("RequireLicenseAcceptance") { "$true".to_string() } else { "$false".into() });
    let extra: [(&str, &str, Option<String>, &str); 8] = [
        ("Tags that help to find the module in galleries.", "Tags", many("Tags"), "@()"),
        ("URL of the license.", "LicenseUri", one("LicenseUri"), "''"),
        ("URL of the project's main page.", "ProjectUri", one("ProjectUri"), "''"),
        ("URL of an icon.", "IconUri", one("IconUri"), "''"),
        ("Release notes.", "ReleaseNotes", one("ReleaseNotes"), "''"),
        ("Prerelease label.", "Prerelease", one("Prerelease"), "''"),
        ("Whether users must accept the license on install or update.", "RequireLicenseAcceptance", flag, "$false"),
        ("Modules outside the gallery that this module needs.", "ExternalModuleDependencies", many("ExternalModuleDependencies"), "@()"),
    ];
    for (doc, k, v, blank) in extra {
        o += &format!("        # {doc}\r\n");
        o += &match v {
            Some(v) => format!("        {k} = {v}\r\n\r\n"),
            None => format!("        # {k} = {blank}\r\n\r\n"),
        };
    }
    o += "    } # End of PSData\r\n\r\n} # End of PrivateData\r\n\r\n";
    for (doc, k, v) in [("URL of updatable help.", "HelpInfoURI", one("HelpInfoUri")), ("Default prefix for commands of this module.", "DefaultCommandPrefix", one("DefaultCommandPrefix"))] {
        o += &format!("# {doc}\r\n");
        o += &match v {
            Some(v) => format!("{k} = {v}\r\n\r\n"),
            None => format!("# {k} = ''\r\n\r\n"),
        };
    }
    o += "}\r\n";
    if !cx.should_process(&path, "Creating the module manifest file")? {
        return Ok(());
    }
    if cx.args.has("PassThru") && cx.switch("PassThru") {
        cx.write(Value::str(&o))?;
    }
    crate::variables::write_file(&path, o.as_bytes(), false, false)
}

fn test_manifest(cx: &mut Cx) -> R<()> {
    let p = cx.str("Path").unwrap_or_else(|| "".into());
    let path = match cx.sh.expand_path(&p, false, true) {
        Ok(l) if !l.is_empty() && std::path::Path::new(&*l[0].path).is_file() => l[0].path.to_string(),
        _ => {
            return cx.err("System.IO.FileNotFoundException", format!("The specified module '{p}' was not loaded because no valid module file was found in any module directory."), "Modules_ModuleNotFound", "ResourceUnavailable", Value::Str(p));
        }
    };
    if !path.to_ascii_lowercase().ends_with(".psd1") {
        return cx.err("System.InvalidOperationException", format!("Cannot process the module manifest '{path}' because it is not a valid manifest file. Specify a file with the extension '.psd1'."), "Modules_InvalidModuleManifestPath", "InvalidArgument", Value::Str(p));
    }
    let r = cx.sh.read_data_file(&path);
    let Some(v) = cx.soften(r)? else { return Ok(()) };
    let Value::Hash(h) = &v else {
        return cx.err("System.ArgumentException", format!("The module manifest '{path}' could not be processed because it is not a valid PowerShell restricted language file."), "Modules_InvalidManifest", "ResourceUnavailable", Value::str(&path));
    };
    let dir = std::path::Path::new(&path).parent().unwrap_or(std::path::Path::new(".")).to_path_buf();
    if h.get_str("ModuleVersion").is_none_or(|v| v.to_str().is_empty()) {
        cx.err("System.IO.InvalidDataException", format!("The module manifest '{path}' could not be processed because it does not have the required member 'ModuleVersion'."), "Modules_InvalidManifestMember", "ResourceUnavailable", Value::str(&path))?;
        return Ok(());
    }
    let mut ok = true;
    for k in ["RootModule", "ModuleToProcess", "NestedModules", "FileList", "ScriptsToProcess", "TypesToProcess", "FormatsToProcess", "RequiredAssemblies"] {
        for x in h.get_str(k).map(|v| v.to_vec()).unwrap_or_default() {
            let n = match &x {
                Value::Hash(m) => m.get_str("ModuleName").unwrap_or(Value::Null).to_str(),
                x => x.to_str(),
            };
            if n.is_empty() {
                continue;
            }
            let module = matches!(k, "RootModule" | "ModuleToProcess" | "NestedModules");
            let there = dir.join(&*n).exists() || module && (["psd1", "psm1", "ps1", "dll"].iter().any(|e| dir.join(format!("{n}.{e}")).exists()) || !n.contains(['.', '\\', '/']) && cx.sh.find_module_file(&n, &ImportOpts::default()).is_some()) || k == "RequiredAssemblies" && !n.contains(['\\', '/']);
            if !there {
                ok = false;
                cx.err("System.IO.FileNotFoundException", format!("The specified {k} entry '{n}' in the module manifest '{path}' is invalid. Try again after updating this entry with valid values."), "Modules_InvalidModuleManifestMember", "ObjectNotFound", Value::Str(n))?;
            }
        }
    }
    if ok {
        let n = std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let m = describe(cx.sh, &n, std::path::Path::new(&path));
        cx.write(Value::native(ModuleObj(m)))?;
    }
    Ok(())
}
