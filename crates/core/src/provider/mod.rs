//! Drives, locations and path resolution, plus the small built-in providers.

pub mod filesystem;
mod items;
#[cfg(windows)]
pub mod registry;
mod system;

pub use filesystem::FileSystem;
pub use items::*;
#[cfg(windows)]
pub use registry::{reg_string, RegData, RegKeyObj};
pub use system::*;

use crate::dotnet::{root_of, statics::full_path};
use crate::error::throw;
use crate::interp::Shell;
use crate::text::Wildcard;
use crate::value::*;
use std::rc::Rc;

/// A drive of the session (`C:`, `Env:`, `HKLM:`, ...).
#[derive(Clone)]
pub struct Drive {
    pub name: Rc<str>,
    pub provider: &'static str,
    /// Root in provider terms: `C:\`, `HKEY_LOCAL_MACHINE`, empty for flat ones.
    pub root: Rc<str>,
    pub description: Rc<str>,
    pub display_root: Option<Rc<str>>,
    /// The scope that made the drive; it goes away together with it.
    pub scope: Option<std::rc::Weak<crate::interp::Scope>>,
}

impl Drive {
    pub fn new(name: &str, provider: &'static str, root: &str) -> Self {
        Drive { name: name.into(), provider, root: root.into(), description: "".into(), display_root: None, scope: None }
    }
    pub fn alive(&self) -> bool {
        self.scope.as_ref().is_none_or(|s| s.strong_count() > 0)
    }
}

/// A fully resolved path.
#[derive(Clone)]
pub struct Loc {
    pub prov: Rc<dyn Provider>,
    /// Empty for UNC and provider-qualified paths.
    pub drive: Rc<str>,
    pub root: Rc<str>,
    /// `C:\x`, `HKEY_LOCAL_MACHINE\Software`, `PATH`.
    pub path: String,
}

impl Loc {
    pub fn is_fs(&self) -> bool {
        self.prov.name() == "FileSystem"
    }
    /// The path as the user sees it.
    pub fn display(&self) -> String {
        if self.drive.is_empty() {
            return if self.is_fs() { self.path.clone() } else { self.ps_path() };
        }
        if self.is_fs() && self.root.len() == 3 && self.root.starts_with(&*self.drive) {
            return self.path.clone();
        }
        let rest = self.path.get(self.root.len()..).unwrap_or("").trim_start_matches('\\');
        format!("{}:\\{rest}", self.drive)
    }
    /// `Microsoft.PowerShell.Core\FileSystem::C:\x`
    pub fn ps_path(&self) -> String {
        format!("{}\\{}::{}", self.prov.module(), self.prov.name(), self.path)
    }
    pub fn name(&self) -> String {
        if self.is_fs() && self.path.trim_end_matches('\\').len() < self.root.trim_end_matches('\\').len() + 1 {
            return self.path.clone();
        }
        self.path.trim_end_matches('\\').rsplit('\\').next().unwrap_or("").to_string()
    }
    pub fn child(&self, name: &str) -> Loc {
        let mut p = self.path.clone();
        if !p.is_empty() && !p.ends_with('\\') {
            p.push('\\');
        }
        p.push_str(name);
        Loc { path: p, ..self.clone() }
    }
    pub fn parent(&self) -> Option<Loc> {
        let t = self.path.trim_end_matches('\\');
        if t.len() <= self.root.trim_end_matches('\\').len() {
            return None;
        }
        let p = match t.rfind('\\') {
            Some(i) => &t[..i],
            None => "",
        };
        let p = if p.len() < self.root.len() { self.root.to_string() } else { p.to_string() };
        Some(Loc { path: p, ..self.clone() })
    }
    pub fn at_root(&self) -> bool {
        self.path.trim_end_matches('\\').len() <= self.root.trim_end_matches('\\').len()
    }
}

/// Access to one kind of hierarchical or flat data store.
#[allow(unused_variables)]
pub trait Provider {
    fn name(&self) -> &'static str;
    fn module(&self) -> &'static str {
        "Microsoft.PowerShell.Core"
    }
    fn caps(&self) -> &'static str {
        "ShouldProcess"
    }
    /// Items can contain other items.
    fn nested(&self) -> bool {
        false
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool;
    fn is_container(&self, sh: &mut Shell, p: &str) -> bool {
        p.is_empty()
    }
    /// Names below a container and whether they are containers themselves.
    fn names(&self, sh: &mut Shell, p: &str) -> R<Vec<(String, bool)>>;
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value>;
    fn children(&self, sh: &mut Shell, l: &Loc) -> R<Vec<Value>> {
        let mut o = Vec::new();
        for (n, _) in self.names(sh, &l.path)? {
            o.push(self.item(sh, &l.child(&n))?);
        }
        Ok(o)
    }
    /// Looks at an operation (`New`, `Remove`, `Copy`, `Move`, `Rename`, `Set`)
    /// before it is confirmed: a provider can refuse it here and give the
    /// action and the target in its own words.
    fn plan(&self, sh: &mut Shell, op: &str, l: &Loc, to: Option<&Loc>) -> R<Option<(String, String)>> {
        Ok(None)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, kind: Option<&str>, value: Option<&Value>, force: bool) -> R<Value> {
        unsupported()
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        unsupported()
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, recurse: bool, force: bool) -> R<()> {
        unsupported()
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        unsupported()
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, recurse: bool) -> R<()> {
        unsupported()
    }
    fn get_content(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        no_content()
    }
    fn set_content(&self, sh: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        no_content()
    }
    /// Item properties (registry values): name and value.
    fn props(&self, sh: &mut Shell, l: &Loc) -> R<Vec<(String, Value)>> {
        unsupported()
    }
    fn set_prop(&self, sh: &mut Shell, l: &Loc, name: &str, v: &Value, kind: Option<&str>) -> R<()> {
        unsupported()
    }
    fn remove_prop(&self, sh: &mut Shell, l: &Loc, name: &str) -> R<()> {
        unsupported()
    }
}

fn no_content<T>() -> R<T> {
    throw(
        "System.Management.Automation.PSNotSupportedException",
        "Cannot use interface. The IContentCmdletProvider interface is not implemented by this provider.",
        "NotSupported",
        "NotImplemented",
        Value::Null,
    )
}
pub fn unsupported<T>() -> R<T> {
    throw(
        "System.Management.Automation.PSNotSupportedException",
        "Provider operation stopped because the provider does not support this operation.",
        "NotSupported",
        "NotImplemented",
        Value::Null,
    )
}

pub fn not_found_error(path: &str) -> crate::error::ErrorRecord {
    crate::error::ErrorRecord::new(
        "System.Management.Automation.ItemNotFoundException",
        format!("Cannot find path '{path}' because it does not exist."),
        "PathNotFound",
        "ObjectNotFound",
        Value::str(path),
    )
}

fn drive_not_found<T>(n: &str) -> R<T> {
    throw(
        "System.Management.Automation.DriveNotFoundException",
        format!("Cannot find drive. A drive with the name '{n}' does not exist."),
        "DriveNotFound",
        "ObjectNotFound",
        Value::str(n),
    )
}

/// Splits `Drive:rest`. Single letters and longer names are both allowed.
pub fn split_drive(p: &str) -> Option<(&str, &str)> {
    let i = p.find(':')?;
    let n = &p[..i];
    (!n.is_empty() && !p[i..].starts_with("::") && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.' || b >= 128)).then(|| (n, &p[i + 1..]))
}

/// Resolves `.` and `..` in a provider path that is not a file path.
fn normalize(p: &str, root: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let r = root.split('\\').filter(|s| !s.is_empty()).count();
    for s in p.split(['\\', '/']) {
        match s {
            "" | "." => {}
            ".." => {
                if parts.len() > r {
                    parts.pop();
                }
            }
            s => parts.push(s),
        }
    }
    parts.join("\\")
}

impl Shell {
    pub fn provider(&self, name: &str) -> Option<Rc<dyn Provider>> {
        let n = name.rsplit('\\').next().unwrap_or(name);
        self.ext.providers.iter().find(|p| p.name().eq_ignore_ascii_case(n)).cloned()
    }

    pub fn find_drive(&self, name: &str) -> Option<Drive> {
        if let Some(d) = self.state.drives.iter().rev().find(|d| eq_ci(&d.name, name) && d.alive()) {
            return Some(d.clone());
        }
        // Volumes mounted after start.
        if name.len() == 1 && cfg!(windows) {
            let root = format!("{}:\\", name.to_ascii_uppercase());
            if logical_drives().contains(&root) {
                return Some(Drive::new(&name.to_ascii_uppercase(), "FileSystem", &root));
            }
        }
        None
    }

    /// Turns any path the user can type into a provider location.
    pub fn locate_path(&self, p: &str) -> R<Loc> {
        self.locate_from(p, &self.state.location.clone())
    }

    fn locate_from(&self, p: &str, cur: &str) -> R<Loc> {
        let p = p.trim_end_matches('\0');
        if let Some((pr, rest)) = p.split_once("::") {
            if !pr.is_empty() && pr.bytes().all(|b| b.is_ascii_alphanumeric() || b".\\_".contains(&b)) {
                let Some(prov) = self.provider(pr) else {
                    return throw("System.Management.Automation.ProviderNotFoundException", format!("Cannot find a provider with the name '{pr}'."), "ProviderNotFound", "ObjectNotFound", Value::str(pr));
                };
                if prov.name() == "FileSystem" {
                    let path = full_path(rest, &self.fs_location());
                    return Ok(self.fs_loc(prov, path));
                }
                let path = normalize(rest, "");
                #[cfg(windows)]
                let path = registry::long_hive(&path);
                return Ok(Loc { prov, drive: "".into(), root: "".into(), path });
            }
        }
        if p.starts_with("\\\\") || p.starts_with("//") {
            let prov = self.provider("FileSystem").unwrap();
            let path = full_path(p, "C:\\");
            return Ok(self.fs_loc(prov, path));
        }
        if let Some((d, rest)) = split_drive(p) {
            let Some(drive) = self.find_drive(d) else { return drive_not_found(d) };
            // `C:name` is relative to the last location on that drive.
            if !rest.starts_with(['\\', '/']) && !rest.is_empty() || rest.is_empty() && drive.provider == "FileSystem" {
                let last = if split_drive(cur).is_some_and(|c| eq_ci(c.0, d)) { Some(Rc::from(cur)) } else { self.state.drive_locations.get(&d.to_lowercase()).cloned() };
                if let Some(l) = last {
                    if rest.is_empty() {
                        return self.locate_from(&l, &l);
                    }
                    let b: &str = &l;
                    return self.on_drive(&drive, &format!("{}\\{rest}", split_drive(b).map_or("", |x| x.1).trim_end_matches('\\')));
                }
            }
            return self.on_drive(&drive, rest);
        }
        if p == "~" || p.starts_with("~\\") || p.starts_with("~/") {
            let prov = self.provider("FileSystem").unwrap();
            let rest = p[1..].trim_start_matches(['\\', '/']);
            let home = crate::state::home();
            let path = if rest.is_empty() { home } else { full_path(rest, &home) };
            return Ok(self.fs_loc(prov, path));
        }
        // Relative to the current location.
        if let Some((d, base)) = split_drive(cur) {
            let Some(drive) = self.find_drive(d) else { return drive_not_found(d) };
            return if p.starts_with(['\\', '/']) { self.on_drive(&drive, p) } else { self.on_drive(&drive, &format!("{base}\\{p}")) };
        }
        if cur.contains("::") {
            return self.locate_from(&if p.starts_with(['\\', '/']) { format!("{}::{p}", cur.split("::").next().unwrap()) } else { format!("{cur}\\{p}") }, cur);
        }
        let prov = self.provider("FileSystem").unwrap();
        let path = full_path(p, cur);
        Ok(self.fs_loc(prov, path))
    }

    fn fs_loc(&self, prov: Rc<dyn Provider>, path: String) -> Loc {
        let root = root_of(&path);
        let drive: Rc<str> = if path.as_bytes().get(1) == Some(&b':') { path[..1].into() } else { "".into() };
        Loc { prov, drive, root: root.into(), path }
    }

    fn on_drive(&self, d: &Drive, rest: &str) -> R<Loc> {
        let Some(prov) = self.provider(d.provider) else { return drive_not_found(&d.name) };
        let rest = rest.trim_start_matches(['\\', '/']);
        let path = if d.provider == "FileSystem" {
            // `..` must not leave a mapped root.
            let sub = full_path(rest, "X:\\");
            let sub = &sub[3..];
            if sub.is_empty() { d.root.to_string() } else { format!("{}\\{sub}", d.root.trim_end_matches('\\')) }
        } else if prov.nested() {
            let n = normalize(rest, "");
            match (d.root.is_empty(), n.is_empty()) {
                (true, _) => n,
                (_, true) => d.root.to_string(),
                _ => format!("{}\\{n}", d.root),
            }
        } else {
            // Flat stores: the rest is the item name.
            rest.trim_end_matches('\\').to_string()
        };
        Ok(Loc { prov, drive: d.name.clone(), root: d.root.clone(), path })
    }

    /// File system path for programs and file APIs.
    pub fn resolve_fs_path(&self, p: &str) -> String {
        let b = p.as_bytes();
        if b.len() > 2 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/') && !p.contains("..") && !p.contains("\\.\\") && b[0].is_ascii_alphabetic() && !self.state.drives.iter().any(|d| d.name.len() == 1 && d.root.len() > 3 && eq_ci(&d.name, &p[..1])) {
            return if p.contains('/') { p.replace('/', "\\") } else { p.to_string() };
        }
        match self.locate_path(p) {
            Ok(l) if l.is_fs() => l.path,
            _ => full_path(p, &self.fs_location()),
        }
    }

    /// Current directory as far as programs are concerned.
    pub fn fs_location(&self) -> String {
        self.state.fs_location.to_string()
    }

    pub fn current_loc(&self) -> R<Loc> {
        self.locate_path(".")
    }

    pub fn set_location(&mut self, l: &Loc) {
        let mut d = l.display();
        if d.len() > 3 {
            d.truncate(d.trim_end_matches('\\').len());
        }
        if d.ends_with(':') {
            d.push('\\');
        }
        let d: Rc<str> = d.into();
        let old = std::mem::replace(&mut self.state.location, d.clone());
        if let Some((n, _)) = split_drive(&old) {
            self.state.drive_locations.insert(n.to_lowercase(), old.clone());
        }
        if !l.drive.is_empty() {
            self.state.drive_locations.insert(l.drive.to_lowercase(), d);
        }
        if l.is_fs() {
            self.state.fs_location = l.path.as_str().into();
        }
    }

    /// Expands wildcards. A literal path is returned if it exists; an error
    /// names a missing one. Patterns without a match give an empty list.
    pub fn expand_path(&mut self, p: &str, literal: bool, hidden: bool) -> R<Vec<Loc>> {
        if literal || !Wildcard::has_wildcards(p) {
            let q = if literal || !p.contains('`') { p.to_string() } else { p.replace('`', "") };
            let l = self.locate_path(&q)?;
            if !l.prov.clone().exists(self, &l.path) {
                return Err(Flow::Throw(Rc::new(not_found_error(&l.display()))));
            }
            return Ok(vec![l]);
        }
        let l = self.locate_path(p)?;
        if !l.prov.nested() {
            let w = Wildcard::new(&l.path, true);
            let names = l.prov.clone().names(self, "")?;
            return Ok(names.into_iter().filter(|n| w.is_match(&n.0)).map(|n| Loc { path: n.0, ..l.clone() }).collect());
        }
        // Walk from the last directory without wildcards.
        let base = l.root.trim_end_matches('\\').len();
        let rest = l.path.get(base..).unwrap_or("").trim_matches('\\').to_string();
        let mut cur = vec![Loc { path: l.root.to_string(), ..l.clone() }];
        let segs: Vec<&str> = rest.split('\\').filter(|s| !s.is_empty()).collect();
        for (i, s) in segs.iter().enumerate() {
            let last = i + 1 == segs.len();
            let mut next = Vec::new();
            if !Wildcard::has_wildcards(s) {
                let s = s.replace('`', "");
                for c in cur {
                    let n = c.child(&s);
                    if !last || n.prov.clone().exists(self, &n.path) {
                        next.push(n);
                    }
                }
            } else {
                let w = Wildcard::new(s, true);
                for c in cur {
                    let names = match c.prov.clone().names(self, &c.path) {
                        Ok(n) => n,
                        Err(e @ (Flow::Exit(_) | Flow::StopPipeline(_))) => return Err(e),
                        Err(_) => continue,
                    };
                    for (n, dir) in names {
                        if !w.is_match(&n) || !last && !dir {
                            continue;
                        }
                        let k = c.child(&n);
                        if !hidden && c.is_fs() && is_hidden(&k.path) {
                            continue;
                        }
                        next.push(k);
                    }
                }
            }
            cur = next;
        }
        Ok(cur)
    }

    /// File paths for commands that read files: wildcards are expanded and
    /// anything that is not a file system path is an error.
    pub fn expand_files(&mut self, paths: &[Rc<str>], literal: bool) -> R<Vec<String>> {
        let mut o = Vec::new();
        for p in paths {
            for l in self.expand_path(p, literal, true)? {
                if !l.is_fs() {
                    return throw(
                        "System.Management.Automation.PSNotSupportedException",
                        format!("The path '{p}' does not refer to a file system item."),
                        "FileSystemPathRequired",
                        "InvalidArgument",
                        Value::Str(p.clone()),
                    );
                }
                o.push(l.path);
            }
        }
        Ok(o)
    }
}

fn is_hidden(p: &str) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        std::fs::symlink_metadata(p).is_ok_and(|m| m.file_attributes() & crate::dotnet::ATTR_HIDDEN != 0)
    }
    #[cfg(not(windows))]
    p.rsplit('/').next().is_some_and(|n| n.starts_with('.'))
}
