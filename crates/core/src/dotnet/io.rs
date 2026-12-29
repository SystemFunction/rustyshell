//! `System.IO`: file system items, readers, writers and streams.

use super::*;
use crate::datetime::{DateTime, Kind};
use crate::encoding::{decode_auto, Enc};
use crate::error::{io, io_error};
use crate::members::net_err;
use std::cell::{Cell, RefCell};
use std::fs::{self, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const ATTR_READONLY: u32 = 1;
pub const ATTR_HIDDEN: u32 = 2;
pub const ATTR_SYSTEM: u32 = 4;
pub const ATTR_DIRECTORY: u32 = 16;
pub const ATTR_ARCHIVE: u32 = 32;
pub const ATTR_NORMAL: u32 = 128;
pub const ATTR_REPARSE: u32 = 1024;

#[derive(Clone, Copy)]
pub struct Info {
    pub attrs: u32,
    pub len: u64,
    /// UTC ticks
    pub created: i64,
    pub accessed: i64,
    pub written: i64,
}

impl Info {
    #[cfg(windows)]
    pub fn from_meta(m: &Metadata) -> Info {
        use std::os::windows::fs::MetadataExt;
        let t = |f: u64| f as i64 + crate::datetime::FILETIME_EPOCH;
        Info { attrs: m.file_attributes(), len: m.file_size(), created: t(m.creation_time()), accessed: t(m.last_access_time()), written: t(m.last_write_time()) }
    }
    #[cfg(not(windows))]
    pub fn from_meta(m: &Metadata) -> Info {
        let t = |r: std::io::Result<std::time::SystemTime>| r.map_or(crate::datetime::UNIX_EPOCH, |t| DateTime::from_system(t).to_utc().ticks);
        let a = if m.is_dir() { ATTR_DIRECTORY } else { ATTR_NORMAL } | if m.permissions().readonly() { ATTR_READONLY } else { 0 };
        Info { attrs: a, len: m.len(), created: t(m.created()), accessed: t(m.accessed()), written: t(m.modified()) }
    }
}

/// `FileInfo` or `DirectoryInfo`.
pub struct FsItem {
    /// Changes with `MoveTo`.
    pub path: RefCell<PathBuf>,
    pub dir: bool,
    pub info: Cell<Option<Info>>,
}

impl FsItem {
    /// `kind` forces a file or directory object even if nothing exists.
    pub fn value(p: &str, kind: Option<bool>) -> Value {
        let path = PathBuf::from(p);
        let info = fs::symlink_metadata(&path).ok().map(|m| Info::from_meta(&m));
        let dir = kind.unwrap_or_else(|| info.is_some_and(|i| i.attrs & ATTR_DIRECTORY != 0));
        Value::native(FsItem { path: path.into(), dir, info: Cell::new(info) })
    }
    pub fn from_meta(path: PathBuf, m: &Metadata) -> Value {
        let i = Info::from_meta(m);
        Value::native(FsItem { path: path.into(), dir: i.attrs & ATTR_DIRECTORY != 0, info: Cell::new(Some(i)) })
    }
    pub fn name(&self) -> String {
        self.path.borrow().file_name().map_or_else(|| self.path.borrow().to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
    }
    pub fn full(&self) -> String {
        self.path.borrow().to_string_lossy().into_owned()
    }
    pub fn refresh(&self) {
        self.info.set(fs::symlink_metadata(&*self.path.borrow()).ok().map(|m| Info::from_meta(&m)));
    }
    pub fn link_target(&self) -> Option<String> {
        if self.info.get()?.attrs & ATTR_REPARSE == 0 && cfg!(windows) {
            return None;
        }
        let t = fs::read_link(&*self.path.borrow()).ok()?;
        let t = t.to_string_lossy();
        Some(t.strip_prefix(r"\\?\").or(t.strip_prefix(r"\??\")).unwrap_or(&t).to_string())
    }
    /// The file has more than one name.
    fn hard_linked(&self) -> bool {
        !self.dir && self.info.get().is_some_and(|i| i.attrs & ATTR_REPARSE == 0) && crate::provider::filesystem::link_count(&*self.path.borrow()) > 1
    }
    fn is_junction(&self) -> bool {
        // Junctions are reparse points that are not symbolic links.
        self.dir && !fs::symlink_metadata(&*self.path.borrow()).is_ok_and(|m| m.file_type().is_symlink() && is_symlink_tag(&*self.path.borrow()))
    }
    pub fn mode(&self) -> String {
        let a = self.info.get().map_or(0, |i| i.attrs);
        let f = |b: u32, c: char| if a & b != 0 { c } else { '-' };
        let first = if a & ATTR_REPARSE != 0 && self.link_target().is_some() { 'l' } else { f(ATTR_DIRECTORY, 'd') };
        [first, f(ATTR_ARCHIVE, 'a'), f(ATTR_READONLY, 'r'), f(ATTR_HIDDEN, 'h'), f(ATTR_SYSTEM, 's')].iter().collect()
    }
}

#[cfg(windows)]
fn is_symlink_tag(p: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileW(w.as_ptr(), &mut d);
        if h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return false;
        }
        FindClose(h);
        d.dwReserved0 == 0xA000_000C
    }
}
#[cfg(not(windows))]
fn is_symlink_tag(_: &Path) -> bool {
    true
}

/// Drive letter and root of an absolute path.
pub fn root_of(p: &str) -> String {
    let b = p.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        return format!("{}\\", &p[..2]);
    }
    if p.starts_with("\\\\") {
        let mut it = p[2..].splitn(3, ['\\', '/']);
        return format!("\\\\{}\\{}", it.next().unwrap_or(""), it.next().unwrap_or(""));
    }
    if p.starts_with(['/', '\\']) { p[..1].to_string() } else { String::new() }
}

fn time(t: i64, local: bool) -> Value {
    let d = DateTime::new(t, Kind::Utc);
    Value::Date(if local { d.to_local() } else { d })
}

#[cfg(windows)]
pub fn set_attrs(p: &Path, a: u32) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let a = a & !(ATTR_DIRECTORY | ATTR_REPARSE);
    if unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), if a == 0 { ATTR_NORMAL } else { a }) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn set_attrs(p: &Path, a: u32) -> std::io::Result<()> {
    let mut m = fs::metadata(p)?.permissions();
    m.set_readonly(a & ATTR_READONLY != 0);
    fs::set_permissions(p, m)
}

/// `which`: 0 created, 1 accessed, 2 written. Ticks in UTC.
#[cfg(windows)]
pub fn set_time(p: &Path, which: usize, ticks: i64) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    // FILE_WRITE_ATTRIBUTES and FILE_FLAG_BACKUP_SEMANTICS also cover directories.
    let f = fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(p)?;
    let ft = (ticks - crate::datetime::FILETIME_EPOCH) as u64;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let mut a = [std::ptr::null(); 3];
    a[which] = &ft as *const FILETIME;
    if unsafe { windows_sys::Win32::Storage::FileSystem::SetFileTime(f.as_raw_handle() as _, a[0], a[1], a[2]) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn set_time(p: &Path, which: usize, ticks: i64) -> std::io::Result<()> {
    let t = DateTime::new(ticks, Kind::Utc).to_system();
    let f = fs::File::options().write(true).open(p)?;
    f.set_times(if which == 1 { fs::FileTimes::new().set_accessed(t) } else { fs::FileTimes::new().set_modified(t) })
}

impl NativeObj for FsItem {
    fn type_name(&self) -> Rc<str> {
        if self.dir { "System.IO.DirectoryInfo" } else { "System.IO.FileInfo" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.FileSystemInfo".into(), "System.MarshalByRefObject".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        if self.dir {
            names(&[
                "PSPath", "PSParentPath", "PSChildName", "PSDrive", "PSProvider", "PSIsContainer", "Name", "Parent", "Root", "Exists", "FullName", "Extension", "CreationTime", "CreationTimeUtc", "LastAccessTime",
                "LastAccessTimeUtc", "LastWriteTime", "LastWriteTimeUtc", "LinkTarget", "UnixFileMode", "Attributes", "Mode", "ModeWithoutHardLink", "BaseName", "ResolvedTarget", "Target", "LinkType",
            ])
        } else {
            names(&[
                "PSPath", "PSParentPath", "PSChildName", "PSDrive", "PSProvider", "PSIsContainer", "Length", "DirectoryName", "Directory", "IsReadOnly", "FullName", "Extension", "Name", "Exists", "CreationTime",
                "CreationTimeUtc", "LastAccessTime", "LastAccessTimeUtc", "LastWriteTime", "LastWriteTimeUtc", "LinkTarget", "UnixFileMode", "Attributes", "Mode", "ModeWithoutHardLink", "VersionInfo", "BaseName", "ResolvedTarget",
                "Target", "LinkType",
            ])
        }
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.dir {
            &["Create", "CreateSubdirectory", "Delete", "EnumerateDirectories", "EnumerateFiles", "EnumerateFileSystemInfos", "GetDirectories", "GetFiles", "GetFileSystemInfos", "MoveTo", "Refresh"]
        } else {
            &["AppendText", "CopyTo", "Create", "CreateText", "Decrypt", "Delete", "Encrypt", "MoveTo", "Open", "OpenRead", "OpenText", "OpenWrite", "Refresh", "Replace"]
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let l = n.to_ascii_lowercase();
        let t = |f: fn(&Info) -> i64, local: bool| time(self.info.get().map_or(crate::datetime::FILETIME_EPOCH, |i| f(&i)), local);
        let parent = || self.path.borrow().parent().map(|p| p.to_string_lossy().into_owned());
        let ext = || {
            let n = self.name();
            n.rfind('.').map_or(String::new(), |i| n[i..].to_string())
        };
        Some(match l.as_str() {
            "name" | "pschildname" => Value::string(self.name()),
            "fullname" => Value::string(self.full()),
            "length" if !self.dir => match self.info.get() {
                Some(i) => Value::Long(i.len as i64),
                None => Value::Null,
            },
            "exists" => Value::Bool(self.info.get().is_some_and(|i| (i.attrs & ATTR_DIRECTORY != 0) == self.dir)),
            "psiscontainer" => Value::Bool(self.dir),
            "extension" => Value::string(ext()),
            "basename" => {
                let n = self.name();
                Value::str(if self.dir { &n } else { n.strip_suffix(&ext()).unwrap_or(&n) })
            }
            "directoryname" if !self.dir => Value::opt_str(parent()),
            "directory" if !self.dir => parent().map_or(Value::Null, |p| FsItem::value(&p, Some(true))),
            "parent" if self.dir => parent().map_or(Value::Null, |p| FsItem::value(&p, Some(true))),
            "root" if self.dir => FsItem::value(&root_of(&self.full()), Some(true)),
            "creationtime" => t(|i| i.created, true),
            "creationtimeutc" => t(|i| i.created, false),
            "lastaccesstime" => t(|i| i.accessed, true),
            "lastaccesstimeutc" => t(|i| i.accessed, false),
            "lastwritetime" => t(|i| i.written, true),
            "lastwritetimeutc" => t(|i| i.written, false),
            "attributes" => crate::types::enum_int("System.IO.FileAttributes", self.info.get().map_or(-1, |i| i.attrs as i64)),
            "isreadonly" if !self.dir => Value::Bool(self.info.get().is_some_and(|i| i.attrs & ATTR_READONLY != 0)),
            "modewithouthardlink" => Value::string(self.mode()),
            "mode" => {
                let m = self.mode();
                Value::string(if self.hard_linked() { format!("l{}", &m[1..]) } else { m })
            }
            "linktarget" => Value::opt_str(self.link_target()),
            "target" => Value::opt_str(self.link_target()),
            "resolvedtarget" => Value::string(self.link_target().unwrap_or_else(|| self.full())),
            "linktype" => match self.link_target() {
                Some(_) => Value::str(if self.is_junction() { "Junction" } else { "SymbolicLink" }),
                None if self.hard_linked() => Value::str("HardLink"),
                None => Value::Null,
            },
            "unixfilemode" => crate::types::enum_int("System.IO.UnixFileMode", -1),
            "versioninfo" if !self.dir => version_info(&*self.path.borrow()),
            "pspath" => Value::string(format!("Microsoft.PowerShell.Core\\FileSystem::{}", self.full())),
            "psparentpath" => Value::string(parent().map_or(String::new(), |p| format!("Microsoft.PowerShell.Core\\FileSystem::{p}"))),
            "psdrive" => {
                let r = root_of(&self.full());
                if r.as_bytes().get(1) == Some(&b':') { crate::provider::drive_value(&r[..1], "FileSystem", &r) } else { Value::Null }
            }
            "psprovider" => crate::provider::provider_value("FileSystem"),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let l = n.to_ascii_lowercase();
        let p = self.full();
        let which = match l.trim_end_matches("utc") {
            "creationtime" => 0,
            "lastaccesstime" => 1,
            "lastwritetime" => 2,
            _ => 3,
        };
        if which < 3 {
            let d = match v {
                Value::Date(d) => *d,
                v => crate::datetime::parse(&v.to_str(), &crate::culture::invariant())?,
            };
            let t = if l.ends_with("utc") { d.ticks } else { d.to_utc().ticks };
            let r = io(set_time(&*self.path.borrow(), which, t), &p);
            self.refresh();
            return Some(r);
        }
        match l.as_str() {
            "isreadonly" => {
                let a = self.info.get()?.attrs;
                let a = if v.truthy() { a | ATTR_READONLY } else { a & !ATTR_READONLY };
                let r = io(set_attrs(&*self.path.borrow(), a), &p);
                self.refresh();
                Some(r)
            }
            "attributes" => {
                let a = match v {
                    Value::Str(s) => crate::types::enum_def("System.IO.FileAttributes")?.parse(s)?,
                    v => v.as_i64()?,
                };
                let r = io(set_attrs(&*self.path.borrow(), a as u32), &p);
                self.refresh();
                Some(r)
            }
            _ => None,
        }
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let p = self.full();
        let l = n.to_ascii_lowercase();
        Some(match (l.as_str(), a.len()) {
            ("refresh", 0) => {
                self.refresh();
                Ok(Value::Empty)
            }
            ("delete", 0) => io(if self.dir { fs::remove_dir(&*self.path.borrow()) } else { fs::remove_file(&*self.path.borrow()) }, &p).map(|_| Value::Empty),
            ("delete", 1) if self.dir => io(if a[0].truthy() { fs::remove_dir_all(&*self.path.borrow()) } else { fs::remove_dir(&*self.path.borrow()) }, &p).map(|_| Value::Empty),
            ("create", 0) if self.dir => {
                let r = io(fs::create_dir_all(&*self.path.borrow()), &p).map(|_| Value::Empty);
                self.refresh();
                r
            }
            ("createsubdirectory", 1) => {
                let q = self.path.borrow().join(&*s(a, 0));
                io(fs::create_dir_all(&q), &p).map(|_| FsItem::value(&q.to_string_lossy(), Some(true)))
            }
            ("getfiles" | "getdirectories" | "getfilesysteminfos" | "enumeratefiles" | "enumeratedirectories" | "enumeratefilesysteminfos", _) if self.dir => {
                let kind = if l.ends_with("files") { Some(false) } else if l.ends_with("directories") { Some(true) } else { None };
                list_dir(&p, a.first().map(|v| v.to_str()).as_deref(), a.get(1), kind).map(|v| Value::array(v.into_iter().map(|p| FsItem::value(&p, None)).collect()))
            }
            ("moveto", 1 | 2) => {
                let d = sh.resolve_fs_path(&s(a, 0));
                let r = io(fs::rename(&*self.path.borrow(), &d), &p);
                if r.is_ok() {
                    self.path.replace(PathBuf::from(d));
                    self.refresh();
                }
                r.map(|_| Value::Empty)
            }
            ("copyto", 1 | 2) if !self.dir => {
                let d = sh.resolve_fs_path(&s(a, 0));
                if Path::new(&d).exists() && !a.get(1).is_some_and(|v| v.truthy()) {
                    return Some(net_err("System.IO.IOException", format!("The file '{d}' already exists.")));
                }
                io(fs::copy(&*self.path.borrow(), &d), &p).map(|_| FsItem::value(&d, Some(false)))
            }
            ("openread", 0) => Stream::open(&p, "open", "read"),
            ("openwrite", 0) => Stream::open(&p, "openorcreate", "write"),
            ("open", _) => Stream::open(&p, &s(a, 0), &s(a, 1)),
            ("create", 0) => Stream::open(&p, "create", "readwrite"),
            ("opentext", 0) => Reader::open(&p, None),
            ("createtext", 0) => Writer::open(&p, false, Enc::Utf8),
            ("appendtext", 0) => Writer::open(&p, true, Enc::Utf8),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.full()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<FsItem>().is_some_and(|o| eq_ci(&o.full(), &self.full()))
    }
    fn hash_code(&self) -> Option<u64> {
        None
    }
    as_any!();
}

/// Paths below `dir`; `opt` is a `SearchOption`.
pub fn list_dir(dir: &str, pat: Option<&str>, opt: Option<&Value>, dirs: Option<bool>) -> R<Vec<String>> {
    let deep = opt.is_some_and(|o| o.as_i64() == Some(1) || o.to_str().eq_ignore_ascii_case("AllDirectories"));
    let w = crate::text::Wildcard::new(match pat {
        None | Some("" | "*.*") => "*",
        Some(p) => p,
    }, true);
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(dir)];
    while let Some(d) = stack.pop() {
        let rd = match fs::read_dir(&d) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return net_err("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{}'.", d.display())),
            Err(e) => return Err(Flow::Throw(Rc::new(io_error(&e, &d.to_string_lossy())))),
        };
        let mut subs = Vec::new();
        for e in rd.flatten() {
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if w.is_match(&e.file_name().to_string_lossy()) && dirs.is_none_or(|k| k == is_dir) {
                out.push(e.path().to_string_lossy().into_owned());
            }
            if deep && is_dir {
                subs.push(e.path());
            }
        }
        stack.extend(subs.into_iter().rev());
    }
    Ok(out)
}

// ---- version resources -----------------------------------------------------------

#[cfg(windows)]
pub fn version_info(p: &Path) -> Value {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::*;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut strs: Vec<(&str, String)> = Vec::new();
    let mut fixed = [0i32; 8];
    let mut flags = 0;
    let mut lang = String::new();
    unsafe {
        let n = GetFileVersionInfoSizeW(w.as_ptr(), std::ptr::null_mut());
        let mut b = vec![0u8; n as usize];
        if n > 0 && GetFileVersionInfoW(w.as_ptr(), 0, n, b.as_mut_ptr() as _) != 0 {
            let query = |path: &str| -> Option<(*const u8, u32)> {
                let q: Vec<u16> = path.encode_utf16().chain([0]).collect();
                let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
                (VerQueryValueW(b.as_ptr() as _, q.as_ptr(), &mut ptr, &mut len) != 0 && len > 0).then_some((ptr as *const u8, len))
            };
            if let Some((f, _)) = query("\\") {
                let f = &*(f as *const VS_FIXEDFILEINFO);
                let hi = |x: u32| (x >> 16) as i32;
                let lo = |x: u32| (x & 0xffff) as i32;
                fixed = [hi(f.dwFileVersionMS), lo(f.dwFileVersionMS), hi(f.dwFileVersionLS), lo(f.dwFileVersionLS), hi(f.dwProductVersionMS), lo(f.dwProductVersionMS), hi(f.dwProductVersionLS), lo(f.dwProductVersionLS)];
                flags = f.dwFileFlags & f.dwFileFlagsMask;
            }
            let tr = query("\\VarFileInfo\\Translation").map(|(t, _)| {
                let t = t as *const u16;
                (*t, *t.add(1))
            });
            let mut langs: Vec<(u16, u16)> = tr.into_iter().collect();
            langs.extend([(0x409, 0x4b0), (0x409, 0x4e4)]);
            if let Some((l, _)) = tr {
                let mut buf = [0u16; 128];
                let k = VerLanguageNameW(l as u32, buf.as_mut_ptr(), 128);
                lang = String::from_utf16_lossy(&buf[..k as usize]);
            }
            for k in ["FileVersion", "FileDescription", "InternalName", "OriginalFilename", "ProductName", "ProductVersion", "CompanyName", "LegalCopyright", "LegalTrademarks", "Comments"] {
                for (l, c) in &langs {
                    if let Some((v, len)) = query(&format!("\\StringFileInfo\\{l:04x}{c:04x}\\{k}")) {
                        let s = String::from_utf16_lossy(std::slice::from_raw_parts(v as *const u16, len as usize));
                        strs.push((k, s.trim_end_matches('\0').to_string()));
                        break;
                    }
                }
            }
        }
    }
    let g = |k: &str| Value::opt_str(strs.iter().find(|x| x.0 == k).map(|x| &x.1));
    let ver = |i: usize| if fixed[i..i + 4] == [0; 4] { Value::Null } else { Value::native(VersionObj([fixed[i], fixed[i + 1], fixed[i + 2], fixed[i + 3]])) };
    let v = obj(
        "System.Diagnostics.FileVersionInfo",
        [
            ("FileVersionRaw", ver(0)),
            ("ProductVersionRaw", ver(4)),
            ("Comments", g("Comments")),
            ("CompanyName", g("CompanyName")),
            ("FileBuildPart", Value::Int(fixed[2])),
            ("FileDescription", g("FileDescription")),
            ("FileMajorPart", Value::Int(fixed[0])),
            ("FileMinorPart", Value::Int(fixed[1])),
            ("FileName", Value::string(p.to_string_lossy().into_owned())),
            ("FilePrivatePart", Value::Int(fixed[3])),
            ("FileVersion", g("FileVersion")),
            ("InternalName", g("InternalName")),
            ("IsDebug", Value::Bool(flags & 1 != 0)),
            ("IsPatched", Value::Bool(flags & 4 != 0)),
            ("IsPrivateBuild", Value::Bool(flags & 8 != 0)),
            ("IsPreRelease", Value::Bool(flags & 2 != 0)),
            ("IsSpecialBuild", Value::Bool(flags & 32 != 0)),
            ("Language", Value::str(&lang)),
            ("LegalCopyright", g("LegalCopyright")),
            ("LegalTrademarks", g("LegalTrademarks")),
            ("OriginalFilename", g("OriginalFilename")),
            ("ProductBuildPart", Value::Int(fixed[6])),
            ("ProductMajorPart", Value::Int(fixed[4])),
            ("ProductMinorPart", Value::Int(fixed[5])),
            ("ProductName", g("ProductName")),
            ("ProductPrivatePart", Value::Int(fixed[7])),
            ("ProductVersion", g("ProductVersion")),
        ],
    );
    let t = |k: &str| g(k).to_string_lossy();
    let b = |f: u32| if flags & f != 0 { "True" } else { "False" };
    let text = format!(
        "File:             {}\r\nInternalName:     {}\r\nOriginalFilename: {}\r\nFileVersion:      {}\r\nFileDescription:  {}\r\nProduct:          {}\r\nProductVersion:   {}\r\nDebug:            {}\r\nPatched:          {}\r\nPreRelease:       {}\r\nPrivateBuild:     {}\r\nSpecialBuild:     {}\r\nLanguage:         {lang}\r\n",
        p.display(), t("InternalName"), t("OriginalFilename"), t("FileVersion"), t("FileDescription"), t("ProductName"), t("ProductVersion"), b(1), b(4), b(2), b(8), b(32)
    );
    if let Value::Obj(o) = &v {
        o.set("ToString", Value::string(text));
    }
    v
}
#[cfg(not(windows))]
pub fn version_info(_: &Path) -> Value {
    Value::Null
}

// ---- streams ------------------------------------------------------------------------

enum Backing {
    File(fs::File),
    Mem(std::io::Cursor<Vec<u8>>),
    Closed,
}

/// `FileStream` and `MemoryStream`.
pub struct Stream {
    name: Rc<str>,
    b: RefCell<Backing>,
}

impl Stream {
    pub fn memory(v: Vec<u8>) -> Self {
        Stream { name: "".into(), b: RefCell::new(Backing::Mem(std::io::Cursor::new(v))) }
    }
    pub fn open(p: &str, mode: &str, access: &str) -> R<Value> {
        let mode = mode.to_ascii_lowercase();
        let acc = access.to_ascii_lowercase();
        let mut o = fs::OpenOptions::new();
        let write = acc != "read";
        o.read(acc != "write" && mode != "append").write(write);
        match mode.as_str() {
            "create" | "2" => o.create(true).truncate(true).write(true),
            "createnew" | "1" => o.create_new(true).write(true),
            "openorcreate" | "4" => o.create(true),
            "truncate" | "5" => o.truncate(true).write(true),
            "append" | "6" => o.append(true).create(true),
            _ => &mut o,
        };
        let f = io(o.open(p), p)?;
        Ok(Value::native(Stream { name: p.into(), b: RefCell::new(Backing::File(f)) }))
    }
    fn closed<T>() -> std::io::Result<T> {
        Err(std::io::Error::other("Cannot access a closed Stream."))
    }
    fn read(&self, n: Option<usize>) -> std::io::Result<Vec<u8>> {
        let mut v = Vec::new();
        let mut b = self.b.borrow_mut();
        let r: &mut dyn Read = match &mut *b {
            Backing::File(f) => f,
            Backing::Mem(m) => m,
            Backing::Closed => return Self::closed(),
        };
        match n {
            Some(n) => r.take(n as u64).read_to_end(&mut v)?,
            None => r.read_to_end(&mut v)?,
        };
        Ok(v)
    }
    pub fn write_bytes(&self, b: &[u8]) -> std::io::Result<()> {
        match &mut *self.b.borrow_mut() {
            Backing::File(f) => f.write_all(b),
            Backing::Mem(m) => m.write_all(b),
            Backing::Closed => Self::closed(),
        }
    }
    fn seek(&self, p: SeekFrom) -> std::io::Result<u64> {
        match &mut *self.b.borrow_mut() {
            Backing::File(f) => f.seek(p),
            Backing::Mem(m) => m.seek(p),
            Backing::Closed => Self::closed(),
        }
    }
    fn len(&self) -> u64 {
        match &*self.b.borrow() {
            Backing::File(f) => f.metadata().map_or(0, |m| m.len()),
            Backing::Mem(m) => m.get_ref().len() as u64,
            Backing::Closed => 0,
        }
    }
    /// Everything from the current position on.
    pub fn read_all(&self) -> std::io::Result<Vec<u8>> {
        self.read(None)
    }
}

impl NativeObj for Stream {
    fn type_name(&self) -> Rc<str> {
        if self.name.is_empty() { "System.IO.MemoryStream" } else { "System.IO.FileStream" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.Stream".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["CanRead", "CanWrite", "CanSeek", "Name", "Length", "Position"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "CopyTo", "Dispose", "Flush", "Read", "ReadByte", "Seek", "SetLength", "ToArray", "Write", "WriteByte"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let open = !matches!(*self.b.borrow(), Backing::Closed);
        Some(match n.to_ascii_lowercase().as_str() {
            "canread" | "canwrite" | "canseek" => Value::Bool(open),
            "name" => Value::Str(self.name.clone()),
            "length" => Value::Long(self.len() as i64),
            "position" => Value::Long(self.seek(SeekFrom::Current(0)).unwrap_or(0) as i64),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        n.eq_ignore_ascii_case("Position").then(|| io(self.seek(SeekFrom::Start(v.as_i64().unwrap_or(0) as u64)), &self.name).map(|_| ()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("close" | "dispose", 0) => {
                    // Memory streams stay readable through ToArray().
                    if matches!(*self.b.borrow(), Backing::File(_)) {
                        *self.b.borrow_mut() = Backing::Closed;
                    }
                    Value::Empty
                }
                ("flush", _) => Value::Empty,
                ("readbyte", 0) => Value::Int(io(self.read(Some(1)), &self.name)?.first().map_or(-1, |b| *b as i32)),
                ("read", 3) => {
                    let (off, cnt) = (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize);
                    let d = io(self.read(Some(cnt)), &self.name)?;
                    if let Value::Array(x) = &a[0] {
                        let mut it = x.items.borrow_mut();
                        for (i, b) in d.iter().enumerate() {
                            if let Some(s) = it.get_mut(off + i) {
                                *s = Value::Byte(*b);
                            }
                        }
                    }
                    Value::Int(d.len() as i32)
                }
                ("write", 1 | 3) => {
                    let b = bytes(sh, &a[0])?;
                    let (off, cnt) = if a.len() == 3 { (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize) } else { (0, b.len()) };
                    match b.get(off..off + cnt) {
                        Some(b) => io(self.write_bytes(b), &self.name)?,
                        None => return net_err("System.ArgumentException", "Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection."),
                    }
                    Value::Empty
                }
                ("writebyte", 1) => {
                    io(self.write_bytes(&[int(sh, a, 0)? as u8]), &self.name)?;
                    Value::Empty
                }
                ("seek", 2) => {
                    let o = int(sh, a, 0)?;
                    let p = match s(a, 1).to_ascii_lowercase().as_str() {
                        "begin" | "0" => SeekFrom::Start(o as u64),
                        "current" | "1" => SeekFrom::Current(o),
                        _ => SeekFrom::End(o),
                    };
                    Value::Long(io(self.seek(p), &self.name)? as i64)
                }
                ("setlength", 1) => {
                    let n = int(sh, a, 0)? as u64;
                    match &mut *self.b.borrow_mut() {
                        Backing::File(f) => io(f.set_len(n), &self.name)?,
                        Backing::Mem(m) => m.get_mut().resize(n as usize, 0),
                        _ => {}
                    }
                    Value::Empty
                }
                ("toarray" | "getbuffer", 0) => match &*self.b.borrow() {
                    Backing::Mem(m) => Value::bytes(m.get_ref()),
                    _ => Value::Null,
                },
                ("copyto", 1 | 2) => {
                    let d = io(self.read(None), &self.name)?;
                    if let Some(t) = a[0].as_native::<Stream>() {
                        io(t.write_bytes(&d), &t.name)?;
                    } else {
                        sh.call_member(&a[0], "Write", &[Value::bytes(&d), Value::Int(0), Value::Int(d.len() as i32)])?;
                    }
                    Value::Empty
                }
                _ => return crate::members::no_overload(n, a.len()),
            })
        })())
        .filter(|_| self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) || n.eq_ignore_ascii_case("getbuffer"))
    }
    as_any!();
}

/// `StreamReader` and `StringReader`.
pub struct Reader {
    text: String,
    pos: Cell<usize>,
    ty: &'static str,
}
impl Reader {
    pub fn text(t: String, ty: &'static str) -> Value {
        Value::native(Reader { text: t, pos: Cell::new(0), ty })
    }
    pub fn open(p: &str, e: Option<Enc>) -> R<Value> {
        let b = io(fs::read(p), p)?;
        let t = match (crate::encoding::detect_bom(&b), e) {
            (None, Some(e)) => e.decode(&b),
            _ => decode_auto(&b),
        };
        Ok(Self::text(t, "System.IO.StreamReader"))
    }
    fn line(&self) -> Option<&str> {
        let r = &self.text[self.pos.get()..];
        if r.is_empty() {
            return None;
        }
        let i = r.find(['\n', '\r']).unwrap_or(r.len());
        let mut end = i;
        if r[i..].starts_with("\r\n") {
            end += 2;
        } else if i < r.len() {
            end += 1;
        }
        self.pos.set(self.pos.get() + end);
        Some(&r[..i])
    }
}
impl NativeObj for Reader {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.ty.into(), "System.IO.TextReader".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["EndOfStream"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Peek", "Read", "ReadLine", "ReadToEnd"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("EndOfStream").then(|| Value::Bool(self.pos.get() >= self.text.len()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("readline", 0) => Value::opt_str(self.line()),
            ("readtoend", 0) => {
                let t = &self.text[self.pos.get()..];
                self.pos.set(self.text.len());
                Value::str(t)
            }
            ("read" | "peek", 0) => match self.text[self.pos.get()..].chars().next() {
                Some(c) => {
                    if n.len() == 4 && n.eq_ignore_ascii_case("read") {
                        self.pos.set(self.pos.get() + c.len_utf8());
                    }
                    Value::Int(c as i32)
                }
                None => Value::Int(-1),
            },
            ("close" | "dispose", 0) => Value::Empty,
            _ => return None,
        }))
    }
    as_any!();
}

/// `StreamWriter` and `StringWriter`.
pub struct Writer {
    out: RefCell<Option<std::io::BufWriter<fs::File>>>,
    text: RefCell<String>,
    stream: Option<Value>,
    enc: Enc,
    nl: RefCell<Rc<str>>,
    path: Rc<str>,
}
impl Writer {
    pub fn open(p: &str, append: bool, enc: Enc) -> R<Value> {
        let mut o = fs::OpenOptions::new();
        o.create(true).write(true);
        if append {
            o.append(true)
        } else {
            o.truncate(true)
        };
        let f = io(o.open(p), p)?;
        let fresh = f.metadata().map_or(true, |m| m.len() == 0);
        let mut w = std::io::BufWriter::new(f);
        if fresh {
            io(w.write_all(enc.bom()), p)?;
        }
        Ok(Value::native(Writer { out: RefCell::new(Some(w)), text: Default::default(), stream: None, enc, nl: RefCell::new("\r\n".into()), path: p.into() }))
    }
    pub fn string() -> Value {
        Value::native(Writer { out: RefCell::new(None), text: Default::default(), stream: None, enc: Enc::Utf8, nl: RefCell::new("\r\n".into()), path: "".into() })
    }
    pub fn on_stream(s: Value, enc: Enc) -> Value {
        Value::native(Writer { out: RefCell::new(None), text: Default::default(), stream: Some(s), enc, nl: RefCell::new("\r\n".into()), path: "stream".into() })
    }
    fn put(&self, t: &str) -> R<()> {
        if let Some(w) = &mut *self.out.borrow_mut() {
            return io(w.write_all(&self.enc.encode(t)), &self.path);
        }
        if let Some(s) = self.stream.as_ref().and_then(|s| s.as_native::<Stream>()) {
            return io(s.write_bytes(&self.enc.encode(t)), &self.path);
        }
        if !self.path.is_empty() {
            return net_err("System.ObjectDisposedException", "Cannot write to a closed TextWriter.");
        }
        self.text.borrow_mut().push_str(t);
        Ok(())
    }
}
impl NativeObj for Writer {
    fn type_name(&self) -> Rc<str> {
        if self.path.is_empty() { "System.IO.StringWriter" } else { "System.IO.StreamWriter" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.TextWriter".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["AutoFlush", "Encoding", "NewLine"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Flush", "Write", "WriteLine"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "autoflush" => Value::Bool(false),
            "encoding" => Value::native(EncodingObj(self.enc)),
            "newline" => Value::Str(self.nl.borrow().clone()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("NewLine") {
            *self.nl.borrow_mut() = v.to_str();
            return Some(Ok(()));
        }
        n.eq_ignore_ascii_case("AutoFlush").then_some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        Some((|| {
            match (l.as_str(), a.len()) {
                ("write" | "writeline", _) => {
                    let mut t = match a.len() {
                        0 => String::new(),
                        1 => sh.to_str(&a[0])?.to_string(),
                        _ => crate::fmtstr::composite(&s(a, 0), &a[1..], &mut |v| v.to_string_lossy()).or_else(|e| net_err("System.FormatException", e))?,
                    };
                    if l == "writeline" {
                        t.push_str(&self.nl.borrow());
                    }
                    self.put(&t)?;
                }
                ("flush", 0) => {
                    if let Some(w) = &mut *self.out.borrow_mut() {
                        io(w.flush(), &self.path)?;
                    }
                }
                ("tostring", 0) => return Ok(Value::str(&*self.text.borrow())),
                _ => {
                    if let Some(mut w) = self.out.borrow_mut().take() {
                        io(w.flush(), &self.path)?;
                    }
                }
            }
            Ok(Value::Empty)
        })())
        .filter(|_| matches!(l.as_str(), "write" | "writeline" | "flush" | "close" | "dispose") || l == "tostring" && self.path.is_empty())
    }
    fn to_str(&self) -> String {
        if self.path.is_empty() { self.text.borrow().clone() } else { self.type_name().to_string() }
    }
    as_any!();
}
