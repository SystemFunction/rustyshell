//! Locations, drives and providers.

use crate::paths::bad_argument;
use rsh_core::as_any;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{emit, Cx};
use rsh_core::provider::*;
use rsh_core::shellobj::{path_info, path_object};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

/// `PathInfoStack`: written as one object, listed as its paths.
struct Stack {
    name: Rc<str>,
    paths: Vec<Value>,
}
impl NativeObj for Stack {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PathInfoStack".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Name".into(), "Count".into()]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "name" => Some(Value::Str(self.name.clone())),
            "count" => Some(Value::Int(self.paths.len() as i32)),
            _ => None,
        }
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Peek", "ToArray"]
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "peek" => Some(Ok(self.paths.first().cloned().unwrap_or(Value::Null))),
            "toarray" => Some(Ok(Value::array(self.paths.clone()))),
            _ => None,
        }
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.paths.clone())
    }
    as_any!();
}

/// Name of the stack used when none is given.
#[derive(Default)]
struct CurrentStack(std::cell::RefCell<String>);

fn stack_name(cx: &mut Cx) -> String {
    match cx.str("StackName") {
        Some(n) if !n.is_empty() && !eq_ci(&n, "default") => n.to_lowercase(),
        Some(_) => String::new(),
        None => cx.sh.ext.get::<CurrentStack>("location-stack").0.borrow().clone(),
    }
}

fn info_of(sh: &mut Shell, p: &str) -> Value {
    match sh.locate_path(p) {
        Ok(l) => path_object(&l),
        Err(_) => Value::str(p),
    }
}

pub fn get_location(cx: &mut Cx) -> R<()> {
    if cx.switch("Stack") || cx.args.has("StackName") {
        let given = cx.args.strs("StackName");
        let names: Vec<Rc<str>> = if given.is_empty() { vec![cx.sh.ext.get::<CurrentStack>("location-stack").0.borrow().as_str().into()] } else { given };
        for n in names {
            let key = if eq_ci(&n, "default") { String::new() } else { n.to_lowercase() };
            let paths = match cx.sh.state.location_stacks.get(&key) {
                Some(s) => s.clone(),
                None if key.is_empty() => vec![],
                None => {
                    cx.error(bad_argument("stackName", Value::Str(n)))?;
                    continue;
                }
            };
            let paths: Vec<Value> = paths.iter().rev().map(|p| info_of(cx.sh, p)).collect();
            cx.write(Value::native(Stack { name: if key.is_empty() { "default".into() } else { n }, paths }))?;
        }
        return Ok(());
    }
    if cx.args.has("PSDrive") {
        for d in cx.args.strs("PSDrive") {
            let Some(x) = cx.sh.find_drive(&d) else {
                cx.err("System.Management.Automation.DriveNotFoundException", format!("Cannot find drive. A drive with the name '{d}' does not exist."), "GetLocationNoMatchingDrive", "ObjectNotFound", Value::Str(d))?;
                continue;
            };
            let v = drive_place(cx.sh, &x);
            cx.write(v)?;
        }
        return Ok(());
    }
    if cx.args.has("PSProvider") {
        for p in cx.args.strs("PSProvider") {
            let Some(prov) = cx.sh.provider(&p) else {
                cx.err("System.Management.Automation.ProviderNotFoundException", format!("Cannot find a provider with the name '{p}'."), "ProviderNotFound", "ObjectNotFound", Value::Str(p))?;
                continue;
            };
            let here = cx.sh.current_loc()?;
            let v = if here.prov.name() == prov.name() {
                path_info(cx.sh)
            } else {
                // `HKLM:` is the first registry drive.
                let first = |d: &&Drive| d.provider == prov.name() && (d.provider != "Registry" || &*d.name == "HKLM");
                match cx.sh.state.drives.iter().find(first).cloned() {
                    Some(d) => drive_place(cx.sh, &d),
                    None => continue,
                }
            };
            cx.write(v)?;
        }
        return Ok(());
    }
    let v = path_info(cx.sh);
    cx.write(v)
}

fn drive_place(sh: &mut Shell, d: &Drive) -> Value {
    let p = sh.state.drive_locations.get(&d.name.to_lowercase()).cloned();
    let cur = sh.state.location.clone();
    let p = if split_drive(&cur).is_some_and(|c| eq_ci(c.0, &d.name)) { Some(cur) } else { p };
    info_of(sh, &p.unwrap_or_else(|| format!("{}:\\", d.name).into()))
}

/// Resolves the argument of `Set-Location` to one container.
fn container(cx: &mut Cx, p: &str, lit: bool) -> R<Loc> {
    let glob = !lit && Wildcard::has_wildcards(p);
    let v: Vec<Loc> = cx.sh.expand_path(p, lit, true)?;
    let n = v.len();
    let mut dirs: Vec<Loc> = v.into_iter().filter(|l| l.prov.clone().is_container(cx.sh, &l.path)).collect();
    match dirs.len() {
        1 => Ok(real_case(dirs.remove(0))),
        0 => throw("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{p}' because it does not exist."), "PathNotFound", "ObjectNotFound", Value::str(p)),
        _ if glob && n > 0 => throw("System.Management.Automation.PSArgumentException", format!("Cannot set the location because path '{p}' resolved to multiple containers. You can only set the location to a single container at a time."), "Argument", "InvalidArgument", Value::Null),
        _ => Ok(dirs.remove(0)),
    }
}

/// Spells a directory the way the file system does.
#[cfg(windows)]
fn real_case(mut l: Loc) -> Loc {
    use windows_sys::Win32::Storage::FileSystem::*;
    if !l.is_fs() || l.path.starts_with("\\\\") {
        return l;
    }
    let mut out = l.path[..3.min(l.path.len())].to_string();
    if let Some(c) = out.get(..1).map(|c| c.to_ascii_uppercase()) {
        out.replace_range(..1, &c);
    }
    for s in l.path.get(3..).unwrap_or("").split('\\').filter(|s| !s.is_empty()) {
        let at = filesystem::join(&out, s);
        let mut d: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let h = unsafe { FindFirstFileW(wide(&at).as_ptr(), &mut d) };
        if h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            out = at;
            continue;
        }
        unsafe { FindClose(h) };
        out = filesystem::join(&out, &from_wide(&d.cFileName));
    }
    l.path = out;
    l
}
#[cfg(not(windows))]
fn real_case(l: Loc) -> Loc {
    l
}

/// Changes the location and remembers the old one for `cd -`.
fn go(sh: &mut Shell, l: &Loc) {
    let old = sh.state.location.clone();
    sh.set_location(l);
    if !eq_ci(&old, &sh.state.location) {
        sh.state.previous_locations.push(old);
        sh.state.next_locations.clear();
        if sh.state.previous_locations.len() > 20 {
            sh.state.previous_locations.remove(0);
        }
    }
}

pub fn set_location(cx: &mut Cx) -> R<()> {
    if let Some(n) = cx.str("StackName") {
        let key = if eq_ci(&n, "default") { String::new() } else { n.to_lowercase() };
        if !key.is_empty() && !cx.sh.state.location_stacks.contains_key(&key) {
            return cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{n}' because it does not exist."), "StackNotFound", "ObjectNotFound", Value::Str(n));
        }
        *cx.sh.ext.get::<CurrentStack>("location-stack").0.borrow_mut() = key;
        return Ok(());
    }
    let (paths, lit) = cx.paths();
    let p = paths.first().cloned().unwrap_or_else(|| "~".into());
    if !lit && (&*p == "-" || &*p == "+") {
        let back = &*p == "-";
        let s = &mut cx.sh.state;
        let (from, to) = if back { (&mut s.previous_locations, &mut s.next_locations) } else { (&mut s.next_locations, &mut s.previous_locations) };
        let Some(x) = from.pop() else {
            let way = if back { "backwards" } else { "forwards" };
            return cx.err("System.InvalidOperationException", format!("There is no location history left to navigate {way}."), "System.InvalidOperationException", "InvalidOperation", Value::Null);
        };
        to.push(s.location.clone());
        let l = cx.sh.locate_path(&x)?;
        cx.sh.set_location(&l);
    } else {
        let r = container(cx, &p, lit);
        let Some(l) = cx.soften(r)? else { return Ok(()) };
        go(cx.sh, &l);
    }
    if cx.switch("PassThru") {
        let v = path_info(cx.sh);
        cx.write(v)?;
    }
    Ok(())
}

pub fn push_location(cx: &mut Cx) -> R<()> {
    let key = stack_name(cx);
    let old = cx.sh.state.location.clone();
    let (paths, lit) = cx.paths();
    if let Some(p) = paths.first() {
        let r = container(cx, p, lit);
        let Some(l) = cx.soften(r)? else { return Ok(()) };
        go(cx.sh, &l);
    }
    cx.sh.state.location_stacks.entry(key).or_default().push(old);
    if cx.switch("PassThru") {
        let v = path_info(cx.sh);
        cx.write(v)?;
    }
    Ok(())
}

pub fn pop_location(cx: &mut Cx) -> R<()> {
    let key = stack_name(cx);
    let s = &mut cx.sh.state.location_stacks;
    let Some(p) = s.get_mut(&key).and_then(|s| s.pop()) else {
        if key.is_empty() {
            return Ok(());
        }
        let n = cx.str("StackName").unwrap_or_else(|| key.as_str().into());
        return cx.err("System.Management.Automation.PSArgumentException", format!("Cannot find location stack '{n}'. It does not exist or it is not a container."), "Argument", "InvalidArgument", Value::Null);
    };
    if s.get(&key).is_some_and(|s| s.is_empty()) {
        s.remove(&key);
    }
    let l = cx.sh.locate_path(&p)?;
    go(cx.sh, &l);
    if cx.switch("PassThru") {
        let v = path_info(cx.sh);
        cx.write(v)?;
    }
    Ok(())
}

// ---- drives ------------------------------------------------------------------------------

/// Drive object with its current location, relative to the root.
pub fn drive_object(sh: &Shell, d: &Drive) -> Value {
    let cur = &sh.state.location;
    let at = if split_drive(cur).is_some_and(|c| eq_ci(c.0, &d.name)) { Some(cur.clone()) } else { sh.state.drive_locations.get(&d.name.to_lowercase()).cloned() };
    let rest: Rc<str> = at.as_deref().and_then(split_drive).map_or("", |x| x.1).trim_matches('\\').into();
    Value::native(DriveObj(d.clone(), rest))
}

pub fn get_psdrive(cx: &mut Cx) -> R<()> {
    // Volumes that were connected after the start.
    for r in logical_drives() {
        let n = r.trim_end_matches(":\\");
        if !cx.sh.state.drives.iter().any(|d| eq_ci(&d.name, n)) {
            cx.sh.state.drives.push(Drive::new(n, "FileSystem", &r));
        }
    }
    let lit = cx.args.has("LiteralName");
    let names = cx.args.strs(if lit { "LiteralName" } else { "Name" });
    let provs = cx.args.strs("PSProvider");
    cx.sh.state.drives.retain(|d| d.alive());
    let mut all: Vec<Drive> = cx.sh.state.drives.clone();
    all.sort_by(|a, b| rsh_core::text::compare(&a.name, &b.name, true));
    if !provs.is_empty() {
        for p in &provs {
            if cx.sh.provider(p).is_none() && !Wildcard::has_wildcards(p) {
                cx.err("System.Management.Automation.ProviderNotFoundException", format!("Cannot find a provider with the name '{p}'."), "ProviderNotFound", "ObjectNotFound", Value::Str(p.clone()))?;
            }
        }
        all.retain(|d| provs.iter().any(|p| Wildcard::new(p.rsplit('\\').next().unwrap_or(p), true).is_match(d.provider)));
    }
    if names.is_empty() {
        for d in &all {
            let v = drive_object(cx.sh, d);
            cx.write(v)?;
        }
        return Ok(());
    }
    for n in names {
        let w = Wildcard::new(&n, true);
        let hits: Vec<&Drive> = all.iter().filter(|d| if lit { eq_ci(&d.name, &n) } else { w.is_match(&d.name) }).collect();
        if hits.is_empty() && (lit || !Wildcard::has_wildcards(&n)) {
            cx.err("System.Management.Automation.DriveNotFoundException", format!("Cannot find drive. A drive with the name '{n}' does not exist."), "GetLocationNoMatchingDrive", "ObjectNotFound", Value::Str(n))?;
            continue;
        }
        for d in hits {
            let v = drive_object(cx.sh, d);
            cx.write(v)?;
        }
    }
    Ok(())
}

pub fn new_psdrive(cx: &mut Cx) -> R<()> {
    let (Some(name), Some(pr), Some(root)) = (cx.str("Name"), cx.str("PSProvider"), cx.args.get("Root").map(|v| v.to_str())) else { return Ok(()) };
    let Some(prov) = cx.sh.provider(&pr) else {
        return cx.err("System.Management.Automation.ProviderNotFoundException", format!("Cannot find a provider with the name '{pr}'."), "ProviderNotFound", "ObjectNotFound", Value::Str(pr));
    };
    if name.is_empty() || name.contains([':', '\\', '/', '.', '~']) {
        return cx.err("System.Management.Automation.PSArgumentException", "Cannot process the drive name because the drive name contains one or more of the following characters that are not valid: ; ~ / \\ . :", "Argument", "InvalidArgument", Value::Null);
    }
    let persist = cx.switch("Persist");
    if !cx.should_process(&format!("Name: {name} Provider: {}\\{} Root: {root}", prov.module(), prov.name()), "New drive")? {
        return Ok(());
    }
    let scope = match cx.str("Scope") {
        Some(s) => cx.sh.scope_arg(&s)?,
        None => cx.sh.scope.clone(),
    };
    let scope = (!Rc::ptr_eq(&scope, &cx.sh.global)).then(|| Rc::downgrade(&scope));
    cx.sh.state.drives.retain(|d| d.alive());
    if cx.sh.state.drives.iter().any(|d| eq_ci(&d.name, &name) && d.scope.as_ref().map(|s| s.as_ptr()) == scope.as_ref().map(|s| s.as_ptr())) {
        return cx.err("System.Management.Automation.SessionStateException", format!("A drive with the name '{name}' already exists."), "DriveAlreadyExists", "ResourceExists", Value::Str(name));
    }
    let mut d = Drive::new(&name, prov.name(), &root);
    d.scope = scope;
    d.description = cx.str("Description").unwrap_or_else(|| "".into());
    if prov.name() == "FileSystem" {
        let mut p = cx.sh.resolve_fs_path(&root);
        if persist {
            if !p.starts_with("\\\\") {
                return cx.err("System.NotSupportedException", "When you use the Persist parameter, the root must be a file system location on a remote computer.", "DriveRootNotNetworkPath", "InvalidArgument", Value::Str(root));
            }
            if name.len() != 1 || !name.as_bytes()[0].is_ascii_alphabetic() {
                return cx.err("System.InvalidOperationException", "To use the Persist switch parameter, the drive name must be supported by the operating system (for example, drive letters A-Z).", "DriveNameNotSupportedForPersistence", "InvalidOperation", Value::Str(name));
            }
            if let Err(e) = map_drive(&name, &p) {
                return cx.err("System.ComponentModel.Win32Exception", filesystem::os_text(&e), "CouldNotMapNetworkDrive", "InvalidOperation", Value::Str(name));
            }
            d.display_root = Some(p.as_str().into());
            p = format!("{}:\\", name.to_ascii_uppercase());
        }
        if !std::path::Path::new(&p).is_dir() {
            return cx.err("System.IO.IOException", format!("The specified drive root \"{root}\" either does not exist, or it is not a folder."), "DriveRootError", "ReadError", Value::Str(name));
        }
        d.root = p.into();
    } else if prov.nested() {
        let l = cx.sh.locate_path(&if root.contains(':') { root.to_string() } else { format!("{}::{root}", prov.name()) })?;
        d.root = l.path.into();
    }
    cx.sh.state.drives.push(d.clone());
    let v = drive_object(cx.sh, &d);
    cx.write(v)
}

#[cfg(windows)]
fn map_drive(name: &str, share: &str) -> std::io::Result<()> {
    use windows_sys::Win32::NetworkManagement::WNet::*;
    let (mut l, mut r) = (wide(&format!("{name}:")), wide(share));
    let mut n: NETRESOURCEW = unsafe { std::mem::zeroed() };
    n.dwType = RESOURCETYPE_DISK;
    n.lpLocalName = l.as_mut_ptr();
    n.lpRemoteName = r.as_mut_ptr();
    match unsafe { WNetAddConnection2W(&n, std::ptr::null(), std::ptr::null(), CONNECT_UPDATE_PROFILE) } {
        0 => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e as i32)),
    }
}
#[cfg(windows)]
fn unmap_drive(name: &str, force: bool) -> std::io::Result<()> {
    use windows_sys::Win32::NetworkManagement::WNet::*;
    match unsafe { WNetCancelConnection2W(wide(&format!("{name}:")).as_ptr(), CONNECT_UPDATE_PROFILE, force as i32) } {
        0 => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e as i32)),
    }
}
#[cfg(not(windows))]
fn map_drive(_: &str, _: &str) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}
#[cfg(not(windows))]
fn unmap_drive(_: &str, _: bool) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

pub fn remove_psdrive(cx: &mut Cx) -> R<()> {
    let lit = cx.args.has("LiteralName");
    let force = cx.switch("Force");
    let provs = cx.args.strs("PSProvider");
    for n in cx.args.strs(if lit { "LiteralName" } else { "Name" }) {
        let w = Wildcard::new(&n, true);
        let hits: Vec<Drive> = cx
            .sh
            .state
            .drives
            .iter()
            .filter(|d| if lit { eq_ci(&d.name, &n) } else { w.is_match(&d.name) })
            .filter(|d| provs.is_empty() || provs.iter().any(|p| eq_ci(p, d.provider)))
            .cloned()
            .collect();
        if hits.is_empty() && (lit || !Wildcard::has_wildcards(&n)) {
            cx.err("System.Management.Automation.DriveNotFoundException", format!("Cannot find drive. A drive with the name '{n}' does not exist."), "DriveNotFound", "ObjectNotFound", Value::Str(n.clone()))?;
        }
        for d in hits {
            if !cx.should_process(&format!("Name: {} Provider: Microsoft.PowerShell.Core\\{} Root: {}", d.name, d.provider, d.root), "Remove Drive")? {
                continue;
            }
            if !force && split_drive(&cx.sh.state.location).is_some_and(|c| eq_ci(c.0, &d.name)) {
                cx.err("System.Management.Automation.PSInvalidOperationException", format!("Cannot remove drive '{}' because it is in use.", d.name), "InvalidOperation", "InvalidOperation", Value::Str(d.name.clone()))?;
                continue;
            }
            if d.display_root.is_some() {
                if let Err(e) = unmap_drive(&d.name, force) {
                    cx.err("System.ComponentModel.Win32Exception", filesystem::os_text(&e), "CouldRemoveNetworkDrive", "InvalidOperation", Value::Str(d.name.clone()))?;
                    continue;
                }
            }
            cx.sh.state.drives.retain(|x| !eq_ci(&x.name, &d.name));
            cx.sh.state.drive_locations.remove(&d.name.to_lowercase());
        }
    }
    Ok(())
}

pub fn get_psprovider(cx: &mut Cx) -> R<()> {
    let all: Vec<&'static str> = cx.sh.ext.providers.iter().map(|p| p.name()).collect();
    let names = cx.args.strs("PSProvider");
    if names.is_empty() {
        // Registry comes first, the rest by name.
        let mut all = all.clone();
        all.sort_by_key(|n| (*n != "Registry", *n));
        for n in &all {
            cx.write(provider_value(n))?;
        }
        return Ok(());
    }
    for n in names {
        let w = Wildcard::new(n.rsplit('\\').next().unwrap_or(&n), true);
        let hits: Vec<&&str> = all.iter().filter(|p| w.is_match(p)).collect();
        if hits.is_empty() && !Wildcard::has_wildcards(&n) {
            cx.err("System.Management.Automation.ProviderNotFoundException", format!("Cannot find a provider with the name '{n}'."), "ProviderNotFound", "ObjectNotFound", Value::Str(n))?;
            continue;
        }
        for h in hits {
            let v = provider_value(h);
            emit(cx.sh, v, cx.out)?;
        }
    }
    Ok(())
}
