//! The file system provider and the operations behind the item commands.

use super::*;
use crate::dotnet::*;
use crate::error::{io, ErrorRecord};
use crate::pipeline::Sink;
use std::cell::Cell;
use std::fs;
use std::io::{Error as IoError, Result as IoResult};
use std::path::{Path, PathBuf};

// ---- error texts ------------------------------------------------------------------

/// Text of a system error without Rust's `(os error N)` suffix.
pub fn os_text(e: &IoError) -> String {
    let t = e.to_string();
    match t.rfind(" (os error ") {
        Some(i) => t[..i].to_string(),
        None => t,
    }
}

/// Exception type and message .NET uses for a failed file operation.
pub fn fs_exception(e: &IoError, path: &str) -> (&'static str, String) {
    use std::io::ErrorKind::*;
    match (e.raw_os_error(), e.kind()) {
        (Some(3), _) => ("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{path}'.")),
        (_, NotFound) => ("System.IO.FileNotFoundException", format!("Could not find file '{path}'.")),
        (_, PermissionDenied) => ("System.UnauthorizedAccessException", format!("Access to the path '{path}' is denied.")),
        (Some(32 | 33), _) => ("System.IO.IOException", format!("The process cannot access the file '{path}' because it is being used by another process.")),
        (Some(80), _) => ("System.IO.IOException", format!("The file '{path}' already exists.")),
        (Some(183), _) => ("System.IO.IOException", format!("Cannot create '{path}' because a file or directory with the same name already exists.")),
        (Some(206), _) => ("System.IO.PathTooLongException", format!("The specified file name or path is too long, or a component of the specified path is too long. (Path: '{path}')")),
        _ => ("System.IO.IOException", format!("{} : '{path}'.", os_text(e))),
    }
}

/// Record with the ids of the provider: `<op>IOError`, `<op>UnauthorizedAccessError`.
pub fn fs_record(e: &IoError, path: &str, op: &str, cat: &str, target: Value) -> ErrorRecord {
    let (ty, msg) = fs_exception(e, path);
    if ty == "System.UnauthorizedAccessException" {
        ErrorRecord::new(ty, msg, &format!("{op}UnauthorizedAccessError"), "PermissionDenied", target)
    } else {
        ErrorRecord::new(ty, msg, &format!("{op}IOError"), cat, target)
    }
}

fn report(sh: &mut Shell, e: ErrorRecord) -> R<()> {
    sh.write_error(Rc::new(e))
}
fn fail(sh: &mut Shell, ty: &str, msg: String, id: &str, cat: &str, target: &str) -> R<()> {
    report(sh, ErrorRecord::new(ty, msg, id, cat, Value::str(target)))
}

// ---- directory listing --------------------------------------------------------------

/// One directory entry with everything the listing already delivered.
pub struct Entry {
    pub name: String,
    pub info: Info,
    /// Reparse tag, 0 for ordinary files.
    pub tag: u32,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.info.attrs & ATTR_DIRECTORY != 0
    }
    pub fn is_hidden(&self) -> bool {
        self.info.attrs & ATTR_HIDDEN != 0
    }
    /// Symbolic links and junctions; other reparse points (cloud files) are
    /// ordinary items.
    pub fn is_link(&self) -> bool {
        self.info.attrs & ATTR_REPARSE != 0 && self.tag & 0x2000_0000 != 0
    }
}

pub fn join(dir: &str, name: &str) -> String {
    let mut p = String::with_capacity(dir.len() + name.len() + 1);
    p.push_str(dir);
    if !p.ends_with(['\\', '/']) {
        p.push(std::path::MAIN_SEPARATOR);
    }
    p.push_str(name);
    p
}

/// Lists a directory in the order of the file system.
#[cfg(windows)]
pub fn scan_dir(dir: &str) -> IoResult<Vec<Entry>> {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut p = join(dir, "*");
    if p.len() > 240 && !p.starts_with(r"\\") {
        p.insert_str(0, r"\\?\");
    }
    let w = wide(&p);
    let mut out = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(w.as_ptr(), FindExInfoBasic, &mut d as *mut _ as _, FindExSearchNameMatch, std::ptr::null(), FIND_FIRST_EX_LARGE_FETCH);
        if h == INVALID_HANDLE_VALUE {
            let e = IoError::last_os_error();
            // An empty drive root has no entries at all.
            return if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) && Path::new(dir).is_dir() { Ok(out) } else { Err(e) };
        }
        loop {
            let n = &d.cFileName;
            let dots = n[0] == 46 && (n[1] == 0 || n[1] == 46 && n[2] == 0);
            if !dots {
                let t = |f: FILETIME| ((f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64) + crate::datetime::FILETIME_EPOCH;
                out.push(Entry {
                    name: from_wide(n),
                    info: Info {
                        attrs: d.dwFileAttributes,
                        len: (d.nFileSizeHigh as u64) << 32 | d.nFileSizeLow as u64,
                        created: t(d.ftCreationTime),
                        accessed: t(d.ftLastAccessTime),
                        written: t(d.ftLastWriteTime),
                    },
                    tag: if d.dwFileAttributes & ATTR_REPARSE != 0 { d.dwReserved0 } else { 0 },
                });
            }
            if FindNextFileW(h, &mut d) == 0 {
                let e = IoError::last_os_error();
                FindClose(h);
                return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(out) } else { Err(e) };
            }
        }
    }
}
#[cfg(not(windows))]
pub fn scan_dir(dir: &str) -> IoResult<Vec<Entry>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let m = e.metadata()?;
        let name = e.file_name().to_string_lossy().into_owned();
        let mut info = Info::from_meta(&m);
        if name.starts_with('.') {
            info.attrs |= ATTR_HIDDEN;
        }
        let link = m.file_type().is_symlink();
        if link {
            info.attrs |= ATTR_REPARSE;
            if e.path().is_dir() {
                info.attrs |= ATTR_DIRECTORY;
            }
        }
        out.push(Entry { name, info, tag: if link { 0xA000_000C } else { 0 } });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Directory entries in alphabetical order.
pub fn list_dir(dir: &str) -> IoResult<Vec<Entry>> {
    let mut l = scan_dir(dir)?;
    l.sort_by(|a, b| crate::text::compare(&a.name, &b.name, true));
    Ok(l)
}

/// Item object from a listing entry.
pub fn entry_value(dir: &str, e: &Entry) -> Value {
    Value::native(FsItem { path: PathBuf::from(join(dir, &e.name)).into(), dir: e.is_dir(), info: Cell::new(Some(e.info)) })
}

// ---- operations -----------------------------------------------------------------------

/// `Some(is_dir)` when something exists. Links count as what they are.
pub fn kind_of(p: &str) -> Option<bool> {
    let m = fs::symlink_metadata(p).ok()?;
    if m.file_type().is_symlink() {
        return Some(attrs_of(&m) & ATTR_DIRECTORY != 0 || Path::new(p).is_dir());
    }
    Some(m.is_dir())
}
fn attrs_of(m: &fs::Metadata) -> u32 {
    Info::from_meta(m).attrs
}
fn is_link(p: &str) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| attrs_of(&m) & ATTR_REPARSE != 0 && fs::read_link(p).is_ok())
}

/// Names Windows reserves for devices, with or without an extension.
pub fn is_device_name(p: &str) -> bool {
    let n = p.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("");
    let n = n.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    matches!(n.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$") || n.len() == 4 && (n.starts_with("COM") || n.starts_with("LPT")) && n.as_bytes()[3].is_ascii_digit() && n.as_bytes()[3] != b'0'
}

/// True when `inner` is `outer` or lies below it.
pub fn is_inside(inner: &str, outer: &str) -> bool {
    let o = outer.trim_end_matches('\\');
    let i = inner.trim_end_matches('\\');
    i.len() >= o.len() && i.is_char_boundary(o.len()) && eq_ci(&i[..o.len()], o) && (i.len() == o.len() || i.as_bytes()[o.len()] == b'\\')
}

fn clear_protection(p: &str) {
    if let Ok(m) = fs::symlink_metadata(p) {
        let a = attrs_of(&m);
        if a & (ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM) != 0 {
            let _ = set_attrs(Path::new(p), a & !(ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM));
        }
    }
}

/// Settings of a copy, move or delete run.
pub struct FsOp<'a> {
    pub recurse: bool,
    pub force: bool,
    pub filter: &'a dyn Fn(&str) -> bool,
    /// Files whose name matches are left out at every level.
    pub exclude: &'a dyn Fn(&str) -> bool,
    /// Receives the new items (`-PassThru`).
    pub out: Option<&'a mut dyn Sink>,
}

impl FsOp<'_> {
    fn emit(&mut self, sh: &mut Shell, p: &str) -> R<()> {
        match &mut self.out {
            Some(o) => o.write(sh, FsItem::value(p, None)),
            None => Ok(()),
        }
    }
}

const NO_ACCESS: &str = "You do not have sufficient access rights to perform this operation or the item is hidden, system, or read only.";

/// Deletes a file, link or directory tree.
pub fn remove_path(sh: &mut Shell, p: &str, recurse: bool, force: bool) -> R<()> {
    let Ok(m) = fs::symlink_metadata(p) else {
        return report(sh, not_found_error(p));
    };
    remove_node(sh, p, attrs_of(&m), is_link(p), recurse, force, true).map(|_| ())
}

/// The attributes come from the listing: opening every file costs far more
/// than deleting it.
fn remove_node(sh: &mut Shell, p: &str, a: u32, link: bool, recurse: bool, force: bool, root: bool) -> R<bool> {
    let dir = a & ATTR_DIRECTORY != 0;
    if (root || recurse) && !sh.should_process(p, if dir { "Remove Directory" } else { "Remove File" })? {
        return Ok(false);
    }
    if dir && !link {
        let list = match scan_dir(p) {
            Ok(l) => l,
            Err(e) => {
                report(sh, fs_record(&e, p, "RemoveItem", "WriteError", Value::str(p)))?;
                return Ok(false);
            }
        };
        if !list.is_empty() && !recurse {
            fail(sh, "System.IO.IOException", format!("Directory {p} cannot be removed because it is not empty."), "DirectoryNotEmpty", "WriteError", p)?;
            return Ok(false);
        }
        let mut all = true;
        for e in list {
            sh.check_interrupt()?;
            all &= remove_node(sh, &join(p, &e.name), e.info.attrs, e.is_link(), recurse, force, false)?;
        }
        if !all {
            return Ok(false);
        }
    }
    delete_node(sh, p, a, dir, force)
}

fn delete_node(sh: &mut Shell, p: &str, a: u32, dir: bool, force: bool) -> R<bool> {
    let locked = a & (ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM) != 0;
    if locked && !force {
        fail(sh, "System.IO.IOException", NO_ACCESS.into(), "RemoveFileSystemItemUnAuthorizedAccess", "PermissionDenied", p)?;
        return Ok(false);
    }
    if locked {
        clear_protection(p);
    }
    let r = if dir { fs::remove_dir(p) } else { fs::remove_file(p) };
    match r {
        Ok(()) => Ok(true),
        Err(e) => {
            if locked {
                let _ = set_attrs(Path::new(p), a);
            }
            let (ty, msg) = fs_exception(&e, p);
            let denied = ty == "System.UnauthorizedAccessException";
            fail(sh, ty, msg, if denied { "RemoveFileSystemItemUnAuthorizedAccess" } else { "RemoveFileSystemItemIOError" }, if denied { "PermissionDenied" } else { "WriteError" }, p)?;
            Ok(false)
        }
    }
}

/// Destination of an item copied or moved to `to`: below an existing
/// directory, otherwise `to` itself.
fn landing(from: &str, to: &str) -> String {
    if !Path::new(to).is_dir() {
        return to.to_string();
    }
    let n = Path::new(from).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    join(to, &n)
}

pub fn copy_path(sh: &mut Shell, from: &str, to: &str, op: &mut FsOp) -> R<()> {
    if is_device_name(to) {
        return fail(sh, "System.IO.IOException", format!("Cannot process path '{to}' because the target represents a reserved device name."), "CopyError", "WriteError", to);
    }
    if kind_of(from) == Some(true) {
        if op.recurse && is_inside(to, from) {
            return fail(sh, "System.IO.IOException", format!("Destination path cannot be a subdirectory of the source or the source itself: {to}."), "CopyError", "WriteError", to);
        }
        copy_dir(sh, from, &landing(from, to), op)
    } else {
        copy_file(sh, from, to, op)
    }
}

fn copy_dir(sh: &mut Shell, from: &str, to: &str, op: &mut FsOp) -> R<()> {
    if !sh.should_process(&format!("Item: {from} Destination: {to}"), "Copy Directory")? {
        return Ok(());
    }
    match kind_of(to) {
        Some(false) => return fail(sh, "System.IO.IOException", format!("An item with the specified name {to} already exists."), "DirectoryExist", "ResourceExists", to),
        Some(true) if op.force => {}
        // The content is copied all the same.
        Some(true) => fail(sh, "System.IO.IOException", format!("An item with the specified name {to} already exists."), "DirectoryExist", "ResourceExists", to)?,
        None => {
            if let Err(e) = fs::create_dir_all(to) {
                return report(sh, fs_record(&e, to, "CreateDirectory", "WriteError", Value::str(to)));
            }
            op.emit(sh, to)?;
        }
    }
    if !op.recurse {
        return Ok(());
    }
    let list = match scan_dir(from) {
        Ok(l) => l,
        Err(e) => return report(sh, fs_record(&e, from, "CopyDirectoryInfoItem", "WriteError", Value::str(from))),
    };
    for e in list.iter().filter(|e| !e.is_dir() && (op.filter)(&e.name)) {
        sh.check_interrupt()?;
        copy_file(sh, &join(from, &e.name), &join(to, &e.name), op)?;
    }
    for e in list.iter().filter(|e| e.is_dir()) {
        copy_dir(sh, &join(from, &e.name), &join(to, &e.name), op)?;
    }
    Ok(())
}

fn copy_file(sh: &mut Shell, from: &str, to: &str, op: &mut FsOp) -> R<()> {
    let name = Path::new(from).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if (op.exclude)(&name) {
        return Ok(());
    }
    let to = landing(from, to);
    if !sh.should_process(&format!("Item: {from} Destination: {to}"), "Copy File")? {
        return Ok(());
    }
    if same_file(from, &to) {
        return fail(sh, "System.IO.IOException", format!("Cannot overwrite the item {from} with itself."), "CopyError", "WriteError", &to);
    }
    let mut r = fs::copy(from, &to);
    if op.force && r.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
        clear_protection(&to);
        r = fs::copy(from, &to);
    }
    match r {
        Ok(_) => op.emit(sh, &to),
        Err(e) => {
            // CopyFile reports either side; name the one that is missing.
            let p = if Path::new(from).exists() { to.as_str() } else { from };
            let e = if e.raw_os_error() == Some(2) { IoError::from_raw_os_error(3) } else { e };
            report(sh, fs_record(&e, p, "CopyFileInfoItem", "WriteError", Value::str(from)))
        }
    }
}

/// Copies every file and directory of a tree into one directory
/// (`-Container:$false`).
pub fn copy_flat(sh: &mut Shell, from: &str, to: &str, op: &mut FsOp) -> R<()> {
    let list = match scan_dir(from) {
        Ok(l) => l,
        Err(e) => return report(sh, fs_record(&e, from, "CopyDirectoryInfoItem", "WriteError", Value::str(from))),
    };
    for e in list {
        let p = join(from, &e.name);
        if e.is_dir() {
            let deep = std::mem::replace(&mut op.recurse, false);
            let r = copy_dir(sh, &p, &landing(&p, to), op);
            op.recurse = deep;
            r?;
            copy_flat(sh, &p, to, op)?;
        } else if (op.filter)(&e.name) {
            copy_file(sh, &p, to, op)?;
        }
    }
    Ok(())
}

fn same_file(a: &str, b: &str) -> bool {
    eq_ci(a, b) || Path::new(b).exists() && matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

pub fn move_path(sh: &mut Shell, from: &str, to: &str, op: &mut FsOp) -> R<()> {
    let dir = kind_of(from) == Some(true);
    let dest = landing(from, to);
    let what = format!("Item: {from} Destination: {dest}");
    if dir {
        if is_inside(&dest, from) {
            return fail(sh, "System.IO.IOException", format!("Destination path cannot be a subdirectory of the source or the source itself: {dest}."), "MoveItemArgumentError", "InvalidArgument", &dest);
        }
        if !sh.should_process(&what, "Move Directory")? {
            return Ok(());
        }
        let r = match kind_of(&dest) {
            Some(_) => Err(IoError::from_raw_os_error(183)),
            None => fs::rename(from, &dest),
        };
        return match r {
            Ok(()) => op.emit(sh, &dest),
            Err(e) if e.raw_os_error() == Some(17) => move_across(sh, from, &dest, true, op),
            Err(e) => report(sh, move_record(&e, from, "MoveDirectoryItem")),
        };
    }
    if !sh.should_process(&what, "Move File")? {
        return Ok(());
    }
    let exists = kind_of(&dest).is_some() && !eq_ci(from, &dest);
    if exists && op.force && kind_of(&dest) == Some(false) {
        clear_protection(&dest);
        if let Err(e) = fs::remove_file(&dest) {
            return report(sh, move_record(&e, &dest, "MoveFileInfoItem"));
        }
    } else if exists {
        // `rename` would silently replace the file.
        return report(sh, move_record(&IoError::from_raw_os_error(183), from, "MoveFileInfoItem"));
    }
    match fs::rename(from, &dest) {
        Ok(()) => op.emit(sh, &dest),
        Err(e) if e.raw_os_error() == Some(17) => move_across(sh, from, &dest, false, op),
        Err(e) => report(sh, move_record(&e, from, "MoveFileInfoItem")),
    }
}

/// .NET names no path when a move fails.
fn move_record(e: &IoError, target: &str, op: &str) -> ErrorRecord {
    let (ty, msg) = match e.raw_os_error() {
        Some(3) => ("System.IO.DirectoryNotFoundException", "Could not find a part of the path.".to_string()),
        Some(5) => ("System.UnauthorizedAccessException", "Access to the path is denied.".into()),
        Some(32) => ("System.IO.IOException", "The process cannot access the file because it is being used by another process.".into()),
        _ => ("System.IO.IOException", os_text(e)),
    };
    let denied = ty == "System.UnauthorizedAccessException";
    ErrorRecord::new(ty, msg, &format!("{op}{}", if denied { "UnauthorizedAccessError" } else { "IOError" }), if denied { "PermissionDenied" } else { "WriteError" }, Value::str(target))
}

/// Move to another volume: copy, then delete the source.
fn move_across(sh: &mut Shell, from: &str, to: &str, dir: bool, op: &mut FsOp) -> R<()> {
    let r = if dir { copy_tree(sh, from, to)? } else { fs::copy(from, to).map(|_| ()) };
    let r = r.and_then(|_| if dir { fs::remove_dir_all(from) } else { fs::remove_file(from) });
    match r {
        Ok(()) => op.emit(sh, to),
        Err(e) => report(sh, fs_record(&e, from, if dir { "MoveDirectoryItem" } else { "MoveFileInfoItem" }, "WriteError", Value::str(from))),
    }
}
fn copy_tree(sh: &mut Shell, from: &str, to: &str) -> R<IoResult<()>> {
    let list = match fs::create_dir_all(to).and_then(|_| scan_dir(from)) {
        Ok(l) => l,
        Err(e) => return Ok(Err(e)),
    };
    for e in list {
        sh.check_interrupt()?;
        let (a, b) = (join(from, &e.name), join(to, &e.name));
        let r = if e.is_dir() && !e.is_link() { copy_tree(sh, &a, &b)? } else { fs::copy(&a, &b).map(|_| ()) };
        if r.is_err() {
            return Ok(r);
        }
    }
    Ok(Ok(()))
}

pub fn rename_path(sh: &mut Shell, p: &str, new: &str, force: bool, out: Option<&mut dyn Sink>) -> R<()> {
    let new = new.strip_prefix(".\\").or(new.strip_prefix("./")).unwrap_or(new);
    let parent = Path::new(p).parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
    let mut name = new;
    if let Some(i) = new.rfind(['\\', '/']) {
        // A full path is fine as long as it stays in the same directory.
        if eq_ci(&full_path(&new[..i], &parent), &parent) && new[..i].contains(':') {
            name = &new[i + 1..];
        } else {
            name = "";
        }
    }
    if name.is_empty() || name.contains(':') {
        return fail(sh, "System.Management.Automation.PSArgumentException", "Cannot rename the specified target, because it represents a path or device name.".into(), "Argument", "InvalidArgument", p);
    }
    let dest = join(&parent, name);
    let dir = kind_of(p) == Some(true);
    if !sh.should_process(&format!("Item: {p} Destination: {dest}"), if dir { "Rename Directory" } else { "Rename File" })? {
        return Ok(());
    }
    let r = if !dir && p == dest {
        Ok(())
    } else if kind_of(&dest).is_some() && !(eq_ci(p, &dest) && p != dest) {
        Err(IoError::from_raw_os_error(183))
    } else {
        let hidden = fs::symlink_metadata(p).map_or(0, |m| attrs_of(&m)) & (ATTR_HIDDEN | ATTR_SYSTEM) != 0;
        if hidden && !force { Err(IoError::from_raw_os_error(5)) } else { fs::rename(p, &dest) }
    };
    match r {
        Ok(()) => match out {
            Some(o) => o.write(sh, FsItem::value(&dest, None)),
            None => Ok(()),
        },
        Err(e) if dir && e.raw_os_error() == Some(183) => report(sh, fs_record(&e, &dest, "RenameItem", "WriteError", Value::str(p))),
        Err(e) => report(sh, move_record(&e, p, "RenameItem")),
    }
}

/// `New-Item` below the file system. Returns the item, or nothing after an
/// error or `-WhatIf`.
pub fn create_path(sh: &mut Shell, p: &str, shown: &str, kind: Option<&str>, value: Option<&Value>, force: bool) -> R<Option<Value>> {
    let k = kind.unwrap_or("file").to_ascii_lowercase();
    // Any prefix selects a type, as the wildcard match of PowerShell does.
    let is = |names: &[&str]| !k.is_empty() && names.iter().any(|n| crate::text::wild_match(&format!("{k}*"), n));
    let dest = format!("Destination: {p}");
    if k.is_empty() || is(&["file", "leaf"]) {
        return create_file(sh, p, &dest, value, force);
    }
    if is(&["directory", "container"]) {
        return create_directory(sh, p, &dest, force);
    }
    let link = if is(&["symboliclink"]) {
        "Symbolic Link"
    } else if is(&["junction"]) {
        "Junction"
    } else if is(&["hardlink"]) {
        "Hard Link"
    } else {
        return throw(
            "System.Management.Automation.PSArgumentException",
            "The type is not a known type for the file system. Only \"file\",\"directory\" or \"symboliclink\" can be specified.",
            "Argument",
            "InvalidArgument",
            Value::Null,
        );
    };
    let target = value.map(|v| v.to_str()).filter(|v| !v.is_empty());
    let Some(target) = target else {
        let n = shown.trim_end_matches(['\\', '/']);
        return throw("System.Management.Automation.PSArgumentNullException", format!("Link '{n}' cannot be created because the target Value was not specified."), "ArgumentNull", "InvalidArgument", Value::Null);
    };
    create_link(sh, p, &dest, link, &target, force)
}

fn create_file(sh: &mut Shell, p: &str, dest: &str, value: Option<&Value>, force: bool) -> R<Option<Value>> {
    if !sh.should_process(dest, "Create File")? {
        return Ok(None);
    }
    if force {
        if let Some(d) = Path::new(p).parent() {
            let _ = fs::create_dir_all(d);
        }
    }
    let text = match value {
        // `Object.ToString()`: collections give their type name.
        Some(v @ (Value::Array(_) | Value::Hash(_))) => v.type_name(),
        Some(v) => sh.to_str(v)?,
        None => "".into(),
    };
    let r = (|| {
        use std::io::Write;
        let mut o = fs::OpenOptions::new();
        o.write(true);
        if force { o.create(true).truncate(true) } else { o.create_new(true) };
        o.open(p)?.write_all(text.as_bytes())
    })();
    match r {
        Ok(()) => Ok(Some(FsItem::value(p, Some(false)))),
        Err(e) => {
            report(sh, fs_record(&e, p, "NewItem", "WriteError", Value::str(p)))?;
            Ok(None)
        }
    }
}

fn create_directory(sh: &mut Shell, p: &str, dest: &str, force: bool) -> R<Option<Value>> {
    match kind_of(p) {
        Some(true) if force => return Ok(Some(FsItem::value(p, Some(true)))),
        Some(_) => {
            fail(sh, "System.IO.IOException", format!("An item with the specified name {p} already exists."), "DirectoryExist", "ResourceExists", p)?;
            return Ok(None);
        }
        None => {}
    }
    if !sh.should_process(dest, "Create Directory")? {
        return Ok(None);
    }
    match fs::create_dir_all(p) {
        Ok(()) => Ok(Some(FsItem::value(p, Some(true)))),
        Err(e) => {
            // Name the file that is in the way.
            let at = Path::new(p).ancestors().find(|a| a.is_file()).map_or(p.into(), |a| a.to_string_lossy());
            let mut r = fs_record(&e, &at, "CreateDirectory", "WriteError", Value::str(p));
            if Path::new(p).components().any(|c| c.as_os_str().len() > 255) {
                (r.id, r.category) = ("System.IO.IOException".into(), "NotSpecified".into());
            }
            report(sh, r)?;
            Ok(None)
        }
    }
}

fn create_link(sh: &mut Shell, p: &str, dest: &str, kind: &str, target: &str, force: bool) -> R<Option<Value>> {
    if !sh.should_process(dest, &format!("Create {kind}"))? {
        return Ok(None);
    }
    let full = full_path(target, &sh.fs_location());
    let bad = |sh: &mut Shell, ty: &str, msg: String, id: &str, cat: &str, t: &str| fail(sh, ty, msg, id, cat, t).map(|_| None);
    match kind {
        "Junction" => {
            if !Path::new(target).is_absolute() {
                return bad(sh, "System.ArgumentException", "Creating a junction requires an absolute path for the target.".into(), "NotAbsolutePath", "InvalidArgument", target);
            }
            match kind_of(&full) {
                None => return bad(sh, "System.Management.Automation.ItemNotFoundException", format!("Could not find item {full}."), "ItemNotFound", "ObjectNotFound", &full),
                Some(false) => return bad(sh, "System.InvalidOperationException", format!("A directory is required for the operation. The item '{full}' is not a directory."), "ItemNotDirectory", "InvalidOperation", &full),
                _ => {}
            }
        }
        "Hard Link" => match kind_of(&full) {
            None => return bad(sh, "System.Management.Automation.ItemNotFoundException", format!("Could not find item {full}."), "ItemNotFound", "ObjectNotFound", &full),
            Some(true) => return bad(sh, "System.InvalidOperationException", format!("A file is required for the operation. The item '{full}' is not a file."), "ItemNotFile", "InvalidOperation", &full),
            _ => {}
        },
        _ => {}
    }
    if let Some(dir) = kind_of(p) {
        if eq_ci(p, &full) && force {
            return bad(sh, "System.InvalidOperationException", "The target and path cannot be the same.".into(), "TargetIsSameAsLink", "InvalidOperation", p);
        }
        // Without -Force only an empty directory may become a junction.
        let empty = kind == "Junction" && dir && !is_link(p) && scan_dir(p).is_ok_and(|l| l.is_empty());
        if !force && !empty {
            return bad(sh, "System.IO.IOException", format!("Cannot create link because the path already exists: {p}."), "SymLinkExists", "ResourceExists", p);
        }
        if dir && !is_link(p) && !empty {
            return bad(sh, "System.IO.IOException", format!("Directory {p} cannot be removed because it is not empty."), "DirectoryNotEmpty", "WriteError", p);
        }
        let r = if dir { fs::remove_dir(p) } else { fs::remove_file(p) };
        if let Err(e) = r {
            report(sh, ErrorRecord { id: "NewItemDeleteIOError".into(), ..fs_record(&e, p, "NewItem", "WriteError", Value::str(p)) })?;
            return Ok(None);
        }
    }
    if force {
        if let Some(d) = Path::new(p).parent() {
            let _ = fs::create_dir_all(d);
        }
    }
    let r = match kind {
        "Junction" => make_junction(&full, p),
        "Hard Link" => fs::hard_link(&full, p),
        _ => {
            // The text of the target is kept as written.
            let base = Path::new(p).parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            symlink(target, p, Path::new(&full_path(target, &base)).is_dir())?;
            Ok(())
        }
    };
    match r {
        Ok(()) => Ok(Some(FsItem::value(p, None))),
        Err(e) => {
            fail(sh, "System.InvalidOperationException", os_text(&e), "NewItemInvalidOperation", "InvalidOperation", target)?;
            Ok(None)
        }
    }
}

/// A junction is a directory with a mount point reparse buffer.
#[cfg(windows)]
fn make_junction(target: &str, link: &str) -> IoResult<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    fs::create_dir(link)?;
    let sub: Vec<u16> = format!(r"\??\{target}").encode_utf16().collect();
    let print: Vec<u16> = target.encode_utf16().collect();
    let (sl, pl) = (sub.len() as u16 * 2, print.len() as u16 * 2);
    let mut b: Vec<u8> = Vec::new();
    b.extend(0xA000_0003u32.to_le_bytes());
    // Four offsets and lengths, both names with their terminators.
    for v in [8 + sl + 2 + pl + 2, 0, 0, sl, sl + 2, pl] {
        b.extend(v.to_le_bytes());
    }
    for s in [&sub, &print] {
        b.extend(s.iter().flat_map(|c| c.to_le_bytes()));
        b.extend([0, 0]);
    }
    let r = fs::OpenOptions::new().write(true).custom_flags(0x0220_0000).open(link).and_then(|f| unsafe {
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
        let mut n = 0;
        if windows_sys::Win32::System::IO::DeviceIoControl(f.as_raw_handle() as _, FSCTL_SET_REPARSE_POINT, b.as_ptr() as _, b.len() as u32, std::ptr::null_mut(), 0, &mut n, std::ptr::null_mut()) == 0 {
            return Err(IoError::last_os_error());
        }
        Ok(())
    });
    if r.is_err() {
        let _ = fs::remove_dir(link);
    }
    r
}
#[cfg(not(windows))]
fn make_junction(target: &str, link: &str) -> IoResult<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Number of names a file has.
#[cfg(windows)]
pub fn link_count(p: &Path) -> u32 {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let Ok(f) = fs::OpenOptions::new().access_mode(0x80).custom_flags(0x0220_0000).open(p) else { return 1 };
    unsafe {
        let mut i: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(f.as_raw_handle() as _, &mut i) == 0 { 1 } else { i.nNumberOfLinks }
    }
}
#[cfg(not(windows))]
pub fn link_count(p: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(p).map_or(1, |m| m.nlink() as u32)
}

/// Alternate data streams: name (`:$DATA` for the main one) and size.
#[cfg(windows)]
pub fn streams(p: &str) -> IoResult<Vec<(String, i64)>> {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    let w = wide(p);
    let mut o = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_STREAM_DATA = std::mem::zeroed();
        let h = FindFirstStreamW(w.as_ptr(), FindStreamInfoStandard, &mut d as *mut _ as _, 0);
        if h == INVALID_HANDLE_VALUE {
            let e = IoError::last_os_error();
            return if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) { Ok(o) } else { Err(e) };
        }
        loop {
            let n = from_wide(&d.cStreamName);
            let n = if n == "::$DATA" { ":$DATA".to_string() } else { n.trim_start_matches(':').trim_end_matches(":$DATA").to_string() };
            o.push((n, d.StreamSize));
            if FindNextStreamW(h, &mut d as *mut _ as _) == 0 {
                break;
            }
        }
        FindClose(h);
    }
    Ok(o)
}
#[cfg(not(windows))]
pub fn streams(p: &str) -> IoResult<Vec<(String, i64)>> {
    Ok(vec![(":$DATA".into(), fs::metadata(p)?.len() as i64)])
}

// ---- provider ----------------------------------------------------------------------------

pub struct FileSystem;
impl Provider for FileSystem {
    fn name(&self) -> &'static str {
        "FileSystem"
    }
    fn caps(&self) -> &'static str {
        "Filter, ShouldProcess, Credentials"
    }
    fn nested(&self) -> bool {
        true
    }
    fn exists(&self, _: &mut Shell, p: &str) -> bool {
        fs::symlink_metadata(p).is_ok()
    }
    fn is_container(&self, _: &mut Shell, p: &str) -> bool {
        Path::new(p).is_dir()
    }
    /// Directories first, each group in the order of the file system.
    fn names(&self, _: &mut Shell, p: &str) -> R<Vec<(String, bool)>> {
        let (mut d, f): (Vec<_>, Vec<_>) = io(list_dir(p), p)?.into_iter().map(|e| (e.is_dir(), e.name)).map(|(d, n)| (n, d)).partition(|e| e.1);
        d.extend(f);
        Ok(d)
    }
    fn item(&self, _: &mut Shell, l: &Loc) -> R<Value> {
        Ok(FsItem::value(&l.path, None))
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, kind: Option<&str>, value: Option<&Value>, force: bool) -> R<Value> {
        Ok(create_path(sh, &l.path, &l.path, kind, value, force)?.unwrap_or(Value::Empty))
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, recurse: bool, force: bool) -> R<()> {
        remove_path(sh, &l.path, recurse, force)
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        rename_path(sh, &l.path, new, false, None)
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, recurse: bool) -> R<()> {
        copy_path(sh, &from.path, &to.path, &mut FsOp { recurse, force: false, filter: &|_| true, exclude: &|_| false, out: None })
    }
    fn get_content(&self, _: &mut Shell, l: &Loc) -> R<Value> {
        let b = io(fs::read(&l.path), &l.path)?;
        Ok(Value::from_output(crate::encoding::decode_auto(&b).lines().map(Value::str).collect()))
    }
    fn set_content(&self, _: &mut Shell, l: &Loc, v: Vec<Value>) -> R<()> {
        let mut t = String::new();
        for x in v {
            t.push_str(&x.to_str());
            t.push_str("\r\n");
        }
        io(fs::write(&l.path, t), &l.path)
    }
}
