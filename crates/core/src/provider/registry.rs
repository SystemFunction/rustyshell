//! Windows registry: a small safe wrapper and the `Registry` provider.

use super::*;
use crate::dotnet::{bytes, names, s};
use crate::error::io;
use crate::members::net_err;
use crate::types::{enum_value, Ty};
use std::io::{Error, Result as IoResult};
use windows_sys::Win32::System::Registry::*;

#[derive(Clone, Debug, PartialEq)]
pub enum RegData {
    None(Vec<u8>),
    Str(String),
    Expand(String),
    Multi(Vec<String>),
    Dword(u32),
    Qword(u64),
    Binary(Vec<u8>),
}

impl RegData {
    pub fn kind(&self) -> &'static str {
        match self {
            RegData::None(_) => "None",
            RegData::Str(_) => "String",
            RegData::Expand(_) => "ExpandString",
            RegData::Multi(_) => "MultiString",
            RegData::Dword(_) => "DWord",
            RegData::Qword(_) => "QWord",
            RegData::Binary(_) => "Binary",
        }
    }
    pub fn value(&self, expand: bool) -> Value {
        match self {
            RegData::Str(s) => Value::str(s),
            RegData::Expand(s) => Value::string(if expand { expand_env(s) } else { s.clone() }),
            RegData::Multi(v) => Value::strings(v),
            RegData::Dword(n) => Value::Int(*n as i32),
            RegData::Qword(n) => Value::Long(*n as i64),
            RegData::Binary(b) | RegData::None(b) => Value::bytes(b),
        }
    }
    /// Converts a value for storage. Without a type the value decides.
    pub fn from_value(sh: &mut Shell, v: &Value, kind: Option<&str>) -> R<RegData> {
        let k = kind.map(|k| k.to_ascii_lowercase());
        let int = |sh: &mut Shell, t: Ty| -> R<i64> {
            // DWORDs accept both signed and unsigned input.
            match v {
                Value::Str(s) if s.starts_with("0x") => Ok(i64::from_str_radix(&s[2..], 16).unwrap_or(0)),
                _ => Ok(sh.convert(v, &t)?.as_i64().unwrap_or(0)),
            }
        };
        Ok(match k.as_deref() {
            Some("dword") => RegData::Dword(int(sh, Ty::Long)? as u32),
            Some("qword") => RegData::Qword(int(sh, Ty::Long)? as u64),
            Some("binary") => RegData::Binary(bytes(sh, v)?),
            Some("none") => RegData::None(bytes(sh, v)?),
            Some("multistring") => RegData::Multi(v.to_vec().iter().map(|x| x.to_string_lossy()).collect()),
            Some("expandstring") => RegData::Expand(sh.to_str(v)?.to_string()),
            Some("string") => RegData::Str(sh.to_str(v)?.to_string()),
            _ => match v {
                Value::Int(n) => RegData::Dword(*n as u32),
                Value::UInt(n) => RegData::Dword(*n),
                Value::Long(n) => RegData::Qword(*n as u64),
                Value::Array(a) if matches!(a.elem, Ty::Byte) => RegData::Binary(bytes(sh, v)?),
                Value::Array(_) => RegData::Multi(v.to_vec().iter().map(|x| x.to_string_lossy()).collect()),
                _ => RegData::Str(sh.to_str(v)?.to_string()),
            },
        })
    }
}

const HIVES: [(&str, &str, HKEY); 6] = [
    ("HKEY_LOCAL_MACHINE", "HKLM", HKEY_LOCAL_MACHINE),
    ("HKEY_CURRENT_USER", "HKCU", HKEY_CURRENT_USER),
    ("HKEY_CLASSES_ROOT", "HKCR", HKEY_CLASSES_ROOT),
    ("HKEY_USERS", "HKU", HKEY_USERS),
    ("HKEY_CURRENT_CONFIG", "HKCC", HKEY_CURRENT_CONFIG),
    ("HKEY_PERFORMANCE_DATA", "HKPD", HKEY_PERFORMANCE_DATA),
];

/// `HKLM\x` to `HKEY_LOCAL_MACHINE\x`.
pub fn long_hive(p: &str) -> String {
    let (h, rest) = p.split_once('\\').unwrap_or((p, ""));
    match HIVES.iter().find(|x| x.0.eq_ignore_ascii_case(h) || x.1.eq_ignore_ascii_case(h)) {
        Some(x) if rest.is_empty() => x.0.to_string(),
        Some(x) => format!("{}\\{rest}", x.0),
        None => p.to_string(),
    }
}

fn split_hive(p: &str) -> Option<(HKEY, &str)> {
    let (h, rest) = p.split_once('\\').unwrap_or((p, ""));
    HIVES.iter().find(|x| x.0.eq_ignore_ascii_case(h) || x.1.eq_ignore_ascii_case(h)).map(|x| (x.2, rest))
}

pub struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}

fn check(e: u32) -> IoResult<()> {
    if e == 0 { Ok(()) } else { Err(Error::from_raw_os_error(e as i32)) }
}

impl Key {
    pub fn open(path: &str, write: bool) -> IoResult<Key> {
        let (h, sub) = split_hive(path).ok_or_else(|| Error::from_raw_os_error(2))?;
        let mut k = std::ptr::null_mut();
        let w = wide(sub);
        check(unsafe { RegOpenKeyExW(h, w.as_ptr(), 0, if write { KEY_READ | KEY_WRITE } else { KEY_READ }, &mut k) })?;
        Ok(Key(k))
    }
    pub fn create(path: &str) -> IoResult<Key> {
        let (h, sub) = split_hive(path).ok_or_else(|| Error::from_raw_os_error(2))?;
        let mut k = std::ptr::null_mut();
        let w = wide(sub);
        check(unsafe { RegCreateKeyExW(h, w.as_ptr(), 0, std::ptr::null(), 0, KEY_READ | KEY_WRITE, std::ptr::null(), &mut k, std::ptr::null_mut()) })?;
        Ok(Key(k))
    }
    pub fn delete_tree(path: &str) -> IoResult<()> {
        let (h, sub) = split_hive(path).ok_or_else(|| Error::from_raw_os_error(2))?;
        if sub.is_empty() {
            // Never wipe a whole hive.
            return Err(Error::from_raw_os_error(5));
        }
        check(unsafe { RegDeleteTreeW(h, wide(sub).as_ptr()) })
    }
    pub fn counts(&self) -> (u32, u32) {
        let (mut k, mut v) = (0, 0);
        use std::ptr::{null, null_mut};
        unsafe { RegQueryInfoKeyW(self.0, null_mut(), null_mut(), null(), &mut k, null_mut(), null_mut(), &mut v, null_mut(), null_mut(), null_mut(), null_mut()) };
        (k, v)
    }
    pub fn subkeys(&self) -> Vec<String> {
        let mut o = Vec::new();
        for i in 0.. {
            let mut b = [0u16; 256];
            let mut n = 256;
            use std::ptr::{null, null_mut};
            if unsafe { RegEnumKeyExW(self.0, i, b.as_mut_ptr(), &mut n, null(), null_mut(), null_mut(), null_mut()) } != 0 {
                break;
            }
            o.push(String::from_utf16_lossy(&b[..n as usize]));
        }
        o
    }
    pub fn value_names(&self) -> Vec<String> {
        let mut o = Vec::new();
        let mut b = vec![0u16; 16384];
        for i in 0.. {
            let mut n = b.len() as u32;
            use std::ptr::{null, null_mut};
            if unsafe { RegEnumValueW(self.0, i, b.as_mut_ptr(), &mut n, null(), null_mut(), null_mut(), null_mut()) } != 0 {
                break;
            }
            o.push(String::from_utf16_lossy(&b[..n as usize]));
        }
        o
    }
    pub fn values(&self) -> Vec<(String, RegData)> {
        self.value_names().into_iter().filter_map(|n| self.get(&n).map(|d| (n, d))).collect()
    }
    pub fn get(&self, name: &str) -> Option<RegData> {
        let w = wide(name);
        let (mut t, mut n) = (0u32, 0u32);
        unsafe {
            if RegQueryValueExW(self.0, w.as_ptr(), std::ptr::null(), &mut t, std::ptr::null_mut(), &mut n) != 0 {
                return None;
            }
            let mut b = vec![0u8; n as usize + 2];
            if RegQueryValueExW(self.0, w.as_ptr(), std::ptr::null(), &mut t, b.as_mut_ptr(), &mut n) != 0 {
                return None;
            }
            b.truncate(n as usize);
            let units = || b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<u16>>();
            Some(match t {
                REG_SZ => RegData::Str(from_wide(&units())),
                REG_EXPAND_SZ => RegData::Expand(from_wide(&units())),
                REG_MULTI_SZ => {
                    let u = units();
                    let mut v: Vec<String> = u.split(|c| *c == 0).map(String::from_utf16_lossy).collect();
                    while v.last().is_some_and(|s| s.is_empty()) {
                        v.pop();
                    }
                    RegData::Multi(v)
                }
                REG_DWORD if b.len() >= 4 => RegData::Dword(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                REG_QWORD if b.len() >= 8 => RegData::Qword(u64::from_le_bytes(b[..8].try_into().unwrap())),
                REG_NONE => RegData::None(b),
                _ => RegData::Binary(b),
            })
        }
    }
    pub fn set(&self, name: &str, d: &RegData) -> IoResult<()> {
        let text = |s: &str| wide(s).iter().flat_map(|c| c.to_le_bytes()).collect::<Vec<u8>>();
        let (t, b) = match d {
            RegData::None(b) => (REG_NONE, b.clone()),
            RegData::Str(s) => (REG_SZ, text(s)),
            RegData::Expand(s) => (REG_EXPAND_SZ, text(s)),
            RegData::Multi(v) => {
                let mut b: Vec<u8> = v.iter().flat_map(|s| text(s)).collect();
                b.extend([0, 0]);
                (REG_MULTI_SZ, b)
            }
            RegData::Dword(n) => (REG_DWORD, n.to_le_bytes().to_vec()),
            RegData::Qword(n) => (REG_QWORD, n.to_le_bytes().to_vec()),
            RegData::Binary(b) => (REG_BINARY, b.clone()),
        };
        check(unsafe { RegSetValueExW(self.0, wide(name).as_ptr(), 0, t, b.as_ptr(), b.len() as u32) })
    }
    pub fn delete_value(&self, name: &str) -> IoResult<()> {
        check(unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) })
    }
}

/// String value below `HKEY_LOCAL_MACHINE`.
pub fn reg_string(path: &str, name: &str) -> Option<String> {
    match Key::open(&format!("HKEY_LOCAL_MACHINE\\{path}"), false).ok()?.get(name)? {
        RegData::Str(s) | RegData::Expand(s) => Some(s),
        RegData::Dword(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Default values are called `(default)` by the shell.
fn show(n: &str) -> &str {
    if n.is_empty() { "(default)" } else { n }
}
fn raw(n: &str) -> &str {
    if n.eq_ignore_ascii_case("(default)") { "" } else { n }
}

/// `Microsoft.Win32.RegistryKey`
pub struct RegKeyObj {
    pub path: String,
    pub writable: bool,
}

impl NativeObj for RegKeyObj {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Win32.RegistryKey".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["SubKeyCount", "View", "Handle", "ValueCount", "Name"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetValue", "GetValueNames", "GetValueKind", "GetSubKeyNames", "OpenSubKey", "CreateSubKey", "SetValue", "DeleteValue", "DeleteSubKey", "DeleteSubKeyTree", "Close", "Dispose", "Flush"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let k = || Key::open(&self.path, false).ok();
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(&self.path),
            "property" => Value::strings(k().map(|k| k.value_names()).unwrap_or_default().iter().map(|n| show(n))),
            "subkeycount" => Value::Int(k().map_or(0, |k| k.counts().0) as i32),
            "valuecount" => Value::Int(k().map_or(0, |k| k.counts().1) as i32),
            "view" => enum_value("Microsoft.Win32.RegistryView", "Default"),
            "handle" => crate::value::obj("Microsoft.Win32.SafeHandles.SafeRegistryHandle", [("IsInvalid", Value::Bool(false)), ("IsClosed", Value::Bool(false))]),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) {
            return None;
        }
        let name = s(a, 0);
        let sub = |n: &str| if n.is_empty() { self.path.clone() } else { format!("{}\\{}", self.path, n.trim_matches('\\')) };
        let open = |w: bool| io(Key::open(&self.path, w), &self.path);
        if !self.writable && matches!(n.to_ascii_lowercase().as_str(), "setvalue" | "deletevalue" | "createsubkey" | "deletesubkey" | "deletesubkeytree") {
            return Some(net_err("System.UnauthorizedAccessException", "Cannot write to the registry key."));
        }
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("getvalue", 1..=3) => match open(false)?.get(&name) {
                    Some(d) => d.value(!s(a, 2).contains("DoNotExpand")),
                    None => a.get(1).cloned().unwrap_or(Value::Null),
                },
                ("getvaluenames", 0) => Value::strings(open(false)?.value_names()),
                ("getsubkeynames", 0) => Value::strings(open(false)?.subkeys()),
                ("getvaluekind", 1) => match open(false)?.get(&name) {
                    Some(d) => enum_value("Microsoft.Win32.RegistryValueKind", d.kind()),
                    None => return net_err("System.IO.IOException", "The specified registry key does not exist."),
                },
                ("opensubkey", 1..) => match Key::open(&sub(&name), false) {
                    Ok(_) => Value::native(RegKeyObj { path: sub(&name), writable: a.get(1).is_some_and(|v| v.truthy()) }),
                    Err(_) => Value::Null,
                },
                ("createsubkey", 1..) => {
                    io(Key::create(&sub(&name)), &name)?;
                    Value::native(RegKeyObj { path: sub(&name), writable: true })
                }
                ("setvalue", 2 | 3) => {
                    let d = RegData::from_value(sh, &a[1], a.get(2).map(|v| v.to_str()).as_deref())?;
                    io(open(true)?.set(&name, &d), &self.path)?;
                    Value::Empty
                }
                ("deletevalue", 1 | 2) => {
                    let r = open(true)?.delete_value(&name);
                    if a.get(1).is_none_or(|v| v.truthy()) {
                        r.or_else(|_| net_err("System.ArgumentException", "No value exists with that name."))?;
                    }
                    Value::Empty
                }
                ("deletesubkey" | "deletesubkeytree", 1 | 2) => {
                    io(Key::delete_tree(&sub(&name)), &name)?;
                    Value::Empty
                }
                ("close" | "dispose" | "flush", 0) => Value::Empty,
                _ => return crate::members::no_overload(n, a.len()),
            })
        })())
    }
    fn to_str(&self) -> String {
        self.path.clone()
    }
    as_any!();
}

/// `[Microsoft.Win32.Registry]`
pub fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    if ty == "Microsoft.Win32.RegistryKey" && m.eq_ignore_ascii_case("OpenBaseKey") {
        let h = s(a?, 0).to_ascii_lowercase();
        let p = HIVES.iter().find(|x| x.0.replace('_', "").to_ascii_lowercase()[4..] == h)?;
        return Some(Ok(Value::native(RegKeyObj { path: p.0.into(), writable: true })));
    }
    if ty != "Microsoft.Win32.Registry" {
        return None;
    }
    let Some(a) = a else {
        let p = HIVES.iter().find(|x| x.0.replace('_', "")[4..].eq_ignore_ascii_case(m))?;
        return Some(Ok(Value::native(RegKeyObj { path: p.0.into(), writable: true })));
    };
    let p = s(a, 0);
    match (m.to_ascii_lowercase().as_str(), a.len()) {
        ("getvalue", 3) => Some(Ok(match Key::open(&p, false) {
            Ok(k) => k.get(&s(a, 1)).map_or(a[2].clone(), |d| d.value(true)),
            Err(_) => Value::Null,
        })),
        ("setvalue", 3 | 4) => Some((|| {
            let d = RegData::from_value(sh, &a[2], a.get(3).map(|v| v.to_str()).as_deref())?;
            let k = io(Key::create(&p), &p)?;
            io(k.set(&s(a, 1), &d), &p)?;
            Ok(Value::Empty)
        })()),
        _ => None,
    }
}

pub struct Registry;

fn access<T>(r: IoResult<T>, p: &str) -> R<T> {
    match r {
        Err(e) if e.raw_os_error() == Some(5) => throw("System.Security.SecurityException", "Requested registry access is not allowed.", "System.Security.SecurityException", "PermissionDenied", Value::str(p)),
        Err(e) if e.raw_os_error() == Some(2) => Err(Flow::Throw(Rc::new(not_found_error(p)))),
        r => io(r, p),
    }
}

impl Provider for Registry {
    fn name(&self) -> &'static str {
        "Registry"
    }
    fn nested(&self) -> bool {
        true
    }
    fn exists(&self, _: &mut Shell, p: &str) -> bool {
        // A key without read access still exists.
        p.is_empty() || !matches!(Key::open(p, false), Err(e) if e.raw_os_error() != Some(5))
    }
    fn is_container(&self, _: &mut Shell, _: &str) -> bool {
        true
    }
    fn names(&self, _: &mut Shell, p: &str) -> R<Vec<(String, bool)>> {
        if p.is_empty() {
            return Ok(HIVES.iter().map(|h| (h.0.to_string(), true)).collect());
        }
        Ok(access(Key::open(p, false), p)?.subkeys().into_iter().map(|n| (n, true)).collect())
    }
    fn item(&self, _: &mut Shell, l: &Loc) -> R<Value> {
        let v = Value::native(RegKeyObj { path: l.path.clone(), writable: false });
        if let Value::Native(n) = &v {
            n.set_extra("Property", crate::value::Member::Note(n.get("Property").unwrap_or(Value::Null)));
        }
        decorate(&v, l, true);
        Ok(v)
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, kind: Option<&str>, v: Option<&Value>, force: bool) -> R<Value> {
        if self.exists(sh, &l.path) {
            if !force {
                return throw("System.IO.IOException", "A key in this path already exists.", "System.IO.IOException", "ResourceExists", Value::str(l.display()));
            }
            // -Force recreates the key.
            access(Key::delete_tree(&l.path), &l.path)?;
        }
        if !force && !l.parent().is_none_or(|p| self.exists(sh, &p.path)) {
            return throw("System.ArgumentException", "The registry key at the specified path does not exist.", "System.ArgumentException", "InvalidArgument", Value::str(l.display()));
        }
        let k = access(Key::create(&l.path), &l.path)?;
        if let Some(v) = v {
            let d = RegData::from_value(sh, v, kind)?;
            access(k.set("", &d), &l.path)?;
        }
        self.item(sh, l)
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        self.set_prop(sh, l, "", v, None)
    }
    fn remove(&self, _: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        access(Key::delete_tree(&l.path), &l.path)
    }
    fn rename(&self, sh: &mut Shell, l: &Loc, new: &str) -> R<()> {
        let Some(p) = l.parent() else { return unsupported() };
        let to = p.child(new);
        self.copy(sh, l, &to, true)?;
        self.remove(sh, l, true, true)
    }
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, recurse: bool) -> R<()> {
        let src = access(Key::open(&from.path, false), &from.path)?;
        // Read first, so that copying a key below itself ends.
        let subs = src.subkeys();
        let dst = access(Key::create(&to.path), &to.path)?;
        for (n, d) in src.values() {
            access(dst.set(&n, &d), &to.path)?;
        }
        if recurse {
            for n in subs {
                self.copy(sh, &from.child(&n), &to.child(&n), true)?;
            }
        }
        Ok(())
    }
    fn props(&self, _: &mut Shell, l: &Loc) -> R<Vec<(String, Value)>> {
        Ok(access(Key::open(&l.path, false), &l.path)?.values().into_iter().map(|(n, d)| (show(&n).to_string(), d.value(true))).collect())
    }
    fn set_prop(&self, sh: &mut Shell, l: &Loc, name: &str, v: &Value, kind: Option<&str>) -> R<()> {
        let k = access(Key::open(&l.path, true), &l.path)?;
        // An existing value keeps its type.
        let old = if kind.is_none() { k.get(raw(name)).map(|d| d.kind()) } else { None };
        let d = RegData::from_value(sh, v, kind.or(old))?;
        access(k.set(raw(name), &d), &l.path)
    }
    fn remove_prop(&self, _: &mut Shell, l: &Loc, name: &str) -> R<()> {
        let k = access(Key::open(&l.path, true), &l.path)?;
        match k.delete_value(raw(name)) {
            Err(e) if e.raw_os_error() == Some(2) => throw("System.Management.Automation.PSArgumentException", format!("Property {name} does not exist at path {}.", l.path), "System.Management.Automation.PSArgumentException", "InvalidArgument", Value::str(name)),
            r => access(r, &l.path),
        }
    }
}
