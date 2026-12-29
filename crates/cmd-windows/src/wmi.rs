//! Windows Management Instrumentation over its COM interfaces: connections,
//! class schemas and the conversion between CIM and shell values.

use crate::com::{self, from_oa};
use rsh_core::datetime::{DateTime, Kind, TICKS_DAY, TICKS_HOUR, TICKS_MIN, TICKS_SEC};
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::types::{enum_int, enum_value, Ty};
use rsh_core::value::*;
use rustc_hash::FxHashMap;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use windows::core::{Interface, BSTR, HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::*;
use windows::Win32::System::Wmi::*;

pub const CIM: &str = "Microsoft.Management.Infrastructure.";
pub const WBEM_S_TIMEDOUT: i32 = 0x4_0004;
const ARRAY: i32 = 0x2000;

// ---- types ---------------------------------------------------------------------

/// `Microsoft.Management.Infrastructure.CimType`: arrays add 16.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CimTy(pub u8);

impl CimTy {
    pub const BOOL: CimTy = CimTy(1);
    pub const DATETIME: CimTy = CimTy(13);
    pub const STRING: CimTy = CimTy(14);
    pub const REFERENCE: CimTy = CimTy(15);
    pub const INSTANCE: CimTy = CimTy(16);

    pub fn from_wbem(t: i32) -> CimTy {
        let b = match t & 0xfff {
            11 => 1,
            17 => 2,
            16 => 3,
            18 => 4,
            2 => 5,
            19 => 6,
            3 => 7,
            21 => 8,
            20 => 9,
            4 => 10,
            5 => 11,
            103 => 12,
            101 => 13,
            8 => 14,
            102 => 15,
            13 => 16,
            _ => 0,
        };
        CimTy(if b != 0 && t & ARRAY != 0 { b + 16 } else { b })
    }
    pub fn wbem(self) -> i32 {
        let base = [0, 11, 17, 16, 18, 2, 19, 3, 21, 20, 4, 5, 103, 101, 8, 102, 13][self.elem().0 as usize];
        base | if self.is_array() { ARRAY } else { 0 }
    }
    pub fn is_array(self) -> bool {
        self.0 > 16
    }
    pub fn elem(self) -> CimTy {
        CimTy(if self.0 > 16 { self.0 - 16 } else { self.0 })
    }
    pub fn array(self) -> CimTy {
        CimTy(if self.0 == 0 || self.0 > 16 { self.0 } else { self.0 + 16 })
    }
    pub fn value(self) -> Value {
        enum_int("Microsoft.Management.Infrastructure.CimType", self.0 as i64)
    }
    /// The shell type that holds one element.
    pub fn ty(self) -> Ty {
        match self.elem().0 {
            1 => Ty::Bool,
            2 => Ty::Byte,
            3 => Ty::SByte,
            4 => Ty::UShort,
            5 => Ty::Short,
            6 => Ty::UInt,
            7 => Ty::Int,
            8 => Ty::ULong,
            9 => Ty::Long,
            10 => Ty::Single,
            11 => Ty::Double,
            12 => Ty::Char,
            13 => Ty::DateTime,
            14 => Ty::String,
            15 | 16 => Ty::Named(format!("{CIM}CimInstance").into()),
            _ => Ty::Object,
        }
    }
    /// Type name used in `Get-Member` definitions.
    pub fn name(self) -> String {
        let n = match self.elem().0 {
            13 => "CimInstance#DateTime".to_string(),
            15 | 16 => "CimInstance".to_string(),
            0 => "Object".to_string(),
            _ => self.ty().display_name(),
        };
        if self.is_array() {
            n + "[]"
        } else {
            n
        }
    }
    /// The type a script value would have in a class.
    pub fn of(v: &Value) -> CimTy {
        CimTy(match v {
            Value::Bool(_) => 1,
            Value::Byte(_) => 2,
            Value::SByte(_) => 3,
            Value::UShort(_) => 4,
            Value::Short(_) => 5,
            Value::UInt(_) => 6,
            Value::Int(_) => 7,
            Value::ULong(_) => 8,
            Value::Long(_) => 9,
            Value::Single(_) => 10,
            Value::Double(_) | Value::Decimal(_) => 11,
            Value::Char(_) => 12,
            Value::Date(_) | Value::Span(_) => 13,
            Value::Array(a) => {
                let items = a.items.borrow();
                let first = items.first().map_or(14, |x| CimTy::of(x).0);
                let same = items.iter().all(|x| CimTy::of(x).0 == first);
                return CimTy(if same { first } else { 14 }).array();
            }
            Value::Native(n) if n.downcast::<CimInstance>().is_some() => 16,
            _ => 14,
        })
    }
}

/// `CimFlags` values.
pub mod flag {
    pub const PROPERTY: i64 = 4;
    pub const KEY: i64 = 4096;
    pub const READ_ONLY: i64 = 2_097_152;
    pub const NOT_MODIFIED: i64 = 33_554_432;
    pub const NULL_VALUE: i64 = 536_870_912;
}

pub fn flags(f: i64) -> Value {
    enum_int("Microsoft.Management.Infrastructure.CimFlags", f)
}

/// `yyyymmddHHMMSS.ffffff+zzz` or an interval ending in `:000`.
pub fn parse_dmtf(s: &str) -> Option<Value> {
    let b = s.as_bytes();
    if b.len() != 25 || b[14] != b'.' {
        return None;
    }
    let num = |r: std::ops::Range<usize>, star: i64| -> Option<i64> {
        let t = s.get(r)?;
        if t.contains('*') {
            return Some(star);
        }
        t.parse().ok()
    };
    let frac = num(15..21, 0)? * 10;
    if b[21] == b':' {
        return Some(Value::Span(num(0..8, 0)? * TICKS_DAY + num(8..10, 0)? * TICKS_HOUR + num(10..12, 0)? * TICKS_MIN + num(12..14, 0)? * TICKS_SEC + frac));
    }
    let d = DateTime::ymd_hms(num(0..4, 1)?, num(4..6, 1)?, num(6..8, 1)?, num(8..10, 0)?, num(10..12, 0)?, num(12..14, 0)?)?;
    let ticks = d.ticks + frac;
    if s.get(22..25)?.contains('*') {
        return Some(Value::Date(DateTime::new(ticks, Kind::Local)));
    }
    let off = num(22..25, 0)? * if b[21] == b'-' { -1 } else { 1 };
    Some(Value::Date(DateTime::new(ticks - off * TICKS_MIN, Kind::Utc).to_local()))
}

pub fn to_dmtf(v: &Value) -> String {
    match v {
        Value::Span(t) => {
            let t = t.unsigned_abs() as i64;
            format!("{:08}{:02}{:02}{:02}.{:06}:000", t / TICKS_DAY, t / TICKS_HOUR % 24, t / TICKS_MIN % 60, t / TICKS_SEC % 60, t % TICKS_SEC / 10)
        }
        Value::Date(d) => {
            // Dates without a kind are local time.
            let l = if d.kind == Kind::Utc { d.to_local() } else { DateTime::new(d.ticks, Kind::Local) };
            let off = (l.ticks - l.to_utc().ticks) / TICKS_MIN;
            let (y, m, day) = l.date();
            format!(
                "{y:04}{m:02}{day:02}{:02}{:02}{:02}.{:06}{}{:03}",
                l.hour(),
                l.minute(),
                l.second(),
                l.ticks % TICKS_SEC / 10,
                if off < 0 { '-' } else { '+' },
                off.abs()
            )
        }
        v => v.to_string_lossy(),
    }
}

/// Fits a script value to a CIM type, the way a cast would.
pub fn coerce(v: &Value, t: CimTy) -> Option<Value> {
    if v.is_null() || t.0 == 0 {
        return Some(v.clone());
    }
    let v = &v.unwrap_base();
    if t.is_array() {
        let items: Option<Vec<Value>> = v.to_vec().iter().map(|x| coerce(x, t.elem())).collect();
        return Some(Value::typed_array(t.ty(), items?));
    }
    let int = || -> Option<i128> {
        Some(match v {
            Value::ULong(n) => *n as i128,
            Value::Double(d) => d.round_ties_even() as i128,
            Value::Single(d) => d.round_ties_even() as i128,
            Value::Str(s) => {
                let s = s.trim();
                match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                    Some(h) => i128::from_str_radix(h, 16).ok()?,
                    None => s.parse().ok()?,
                }
            }
            v => v.as_i64()? as i128,
        })
    };
    let float = || -> Option<f64> {
        match v {
            Value::Double(d) => Some(*d),
            Value::Single(d) => Some(*d as f64),
            v => v.to_str().trim().parse().ok(),
        }
    };
    Some(match t.0 {
        1 => match v {
            Value::Str(s) if s.eq_ignore_ascii_case("true") => Value::Bool(true),
            Value::Str(s) if s.eq_ignore_ascii_case("false") => Value::Bool(false),
            v => Value::Bool(v.truthy()),
        },
        2 => Value::Byte(int()?.try_into().ok()?),
        3 => Value::SByte(int()?.try_into().ok()?),
        4 => Value::UShort(int()?.try_into().ok()?),
        5 => Value::Short(int()?.try_into().ok()?),
        6 => Value::UInt(int()?.try_into().ok()?),
        7 => Value::Int(int()?.try_into().ok()?),
        8 => Value::ULong(int()?.try_into().ok()?),
        9 => Value::Long(int()?.try_into().ok()?),
        10 => Value::Single(float()? as f32),
        11 => Value::Double(float()?),
        12 => match v {
            Value::Char(_) => v.clone(),
            Value::Str(s) => Value::Char(s.chars().next()?),
            _ => Value::Char(char::from_u32(int()? as u32)?),
        },
        13 => match v {
            Value::Date(_) | Value::Span(_) => v.clone(),
            v => {
                let s = v.to_str();
                parse_dmtf(&s).or_else(|| rsh_core::datetime::parse(&s, &rsh_core::culture::invariant()).map(Value::Date))?
            }
        },
        14 => Value::Str(v.to_str()),
        15 | 16 => {
            if v.as_native::<CimInstance>().is_none() && t.0 == 16 {
                return None;
            }
            v.clone()
        }
        _ => v.clone(),
    })
}

/// A value in the form `IWbemClassObject::Put` expects.
fn to_wbem(conn: &Conn, v: &Value, t: CimTy) -> R<VARIANT> {
    if v.is_null() {
        let mut o = VARIANT::default();
        unsafe { (*o.Anonymous.Anonymous).vt = VT_NULL };
        return Ok(o);
    }
    let Some(v) = coerce(v, t) else {
        return throw("System.InvalidCastException", format!("Cannot convert value \"{}\" to the CIM type \"{}\".", v.to_str(), t.value().to_str()), "InvalidCastFromAnyToCimType", "InvalidType", v.clone());
    };
    let one = |v: &Value| -> R<Value> {
        Ok(match (t.elem().0, v) {
            // Unsigned and 8-bit types travel in the next automation type.
            (3, Value::SByte(n)) => Value::Short(*n as i16),
            (4, Value::UShort(n)) => Value::Int(*n as i32),
            (6, Value::UInt(n)) => Value::Int(*n as i32),
            (12, Value::Char(c)) => Value::Short(*c as u32 as i16),
            (8 | 9, v) => Value::Str(v.to_str()),
            (13, v) => Value::string(to_dmtf(v)),
            (15, v) => Value::string(match v.as_native::<CimInstance>() {
                Some(i) => i.path().unwrap_or_default(),
                None => v.to_string_lossy(),
            }),
            (16, v) => match v.as_native::<CimInstance>() {
                Some(i) => com::ComObj::wrap_unknown(com::check(build(conn, i, &Value::Null)?.cast())?),
                None => Value::Null,
            },
            (_, v) => v.clone(),
        })
    };
    if !t.is_array() {
        return com::to_variant(&one(&v)?);
    }
    let items = v.to_vec().iter().map(one).collect::<R<Vec<_>>>()?;
    let vt = match t.elem().0 {
        1 => VT_BOOL,
        2 => VT_UI1,
        3 | 5 | 12 => VT_I2,
        4 | 6 | 7 => VT_I4,
        10 => VT_R4,
        11 => VT_R8,
        16 => VT_UNKNOWN,
        _ => VT_BSTR,
    };
    com::vector(vt, &items)
}

// ---- errors --------------------------------------------------------------------

/// Result codes of the CIM client by WBEM error.
fn native_code(hr: i32) -> i64 {
    match hr as u32 {
        0x8004_1003 | 0x8007_0005 => 2,
        0x8004_100E => 3,
        0x8004_1008 | 0x8007_0057 => 4,
        0x8004_1010 => 5,
        0x8004_1002 => 6,
        0x8004_100C | 0x8004_1024 | 0x8000_4001 => 7,
        0x8004_1025 => 8,
        0x8004_1026 => 9,
        0x8004_100D => 10,
        0x8004_1019 => 11,
        0x8004_1031 => 12,
        0x8004_1005 => 13,
        0x8004_1018 => 14,
        0x8004_1017 | 0x8004_1058 => 15,
        0x8004_1055 | 0x8004_1056 => 16,
        0x8004_102E => 17,
        0x8004_1033 => 28,
        _ => 1,
    }
}

fn category(code: i64) -> &'static str {
    match code {
        2 => "PermissionDenied",
        3 | 5 | 8 | 9 | 10 | 12 | 16 | 17 | 20 | 21 => "MetadataError",
        4 | 15 | 22 => "InvalidArgument",
        6 => "ObjectNotFound",
        7 | 14 | 25 | 26 => "NotImplemented",
        11 => "ResourceExists",
        13 => "InvalidType",
        23 => "OperationStopped",
        24 => "CloseError",
        27 => "ResourceBusy",
        28 => "ResourceUnavailable",
        _ => "NotSpecified",
    }
}

/// Localized text from the string table of a system library.
fn resource(dll: &str, id: u32) -> Option<String> {
    use windows::Win32::System::LibraryLoader::*;
    use windows::Win32::UI::WindowsAndMessaging::LoadStringW;
    unsafe {
        let m = LoadLibraryExW(&HSTRING::from(dll), None, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE).ok()?;
        let mut b = [0u16; 1024];
        let n = LoadStringW(Some(m.into()), id, PWSTR(b.as_mut_ptr()), b.len() as i32);
        let _ = windows::Win32::Foundation::FreeLibrary(m);
        (n > 0).then(|| String::from_utf16_lossy(&b[..n as usize]))
    }
}

/// Text WMI itself has for a status code.
pub fn status_text(hr: i32) -> Option<String> {
    com::init();
    unsafe {
        let s: IWbemStatusCodeText = CoCreateInstance(&WbemStatusCodeText, None, CLSCTX_INPROC_SERVER).ok()?;
        let t = s.GetErrorCodeText(windows::core::HRESULT(hr), 0, 0).ok()?;
        (!t.is_empty()).then(|| t.to_string().replace("\r\n", " "))
    }
}

pub struct CimError {
    pub code: i64,
    pub id: String,
    pub message: String,
    pub category: &'static str,
}

impl CimError {
    pub fn new(hr: i32) -> CimError {
        let code = native_code(hr);
        let message = match hr {
            WBEM_S_TIMEDOUT => status_text(hr),
            // Codes without a CIM counterpart keep the text of WMI or Windows.
            _ if code == 1 && hr as u32 != 0x8004_102F => status_text(hr).or_else(|| Some(com::message(hr))),
            _ => resource("wmitomi.dll", code as u32),
        };
        let cat = match hr as u32 {
            // The server cannot be reached.
            0x8007_06BA | 0x8007_06BF | 0x8001_0108 => "ConnectionError",
            _ => category(code),
        };
        CimError { code, id: format!("HRESULT 0x{hr:08x}"), message: message.unwrap_or_else(|| com::message(hr)), category: cat }
    }
    /// The error with a text of the CIM client's own string table.
    pub fn text(mut self, id: u32, arg: &str) -> CimError {
        if let Some(t) = resource("miutils.dll", id) {
            self.message = t.replace("%1", arg);
        }
        self
    }
    pub fn record(self, target: Value) -> ErrorRecord {
        let mut e = Exception::new("Microsoft.Management.Infrastructure.CimException", &self.message);
        e.props = vec![
            ("NativeErrorCode".into(), enum_int("Microsoft.Management.Infrastructure.NativeErrorCode", self.code)),
            ("ErrorData".into(), Value::Null),
            ("MessageId".into(), Value::str(&self.id)),
            ("ErrorSource".into(), if target.is_null() { Value::Null } else { Value::Str(target.to_str()) }),
            ("ErrorType".into(), Value::UShort(0)),
            ("StatusCode".into(), Value::UInt(1)),
        ];
        ErrorRecord::from_exception(Value::native(e), &self.id, self.category, target)
    }
}

pub fn cim_fail<T>(hr: i32, target: Value) -> R<T> {
    Err(Flow::Throw(Rc::new(CimError::new(hr).record(target))))
}

/// Attaches the CIM error to a failed WMI call.
pub fn ok<T>(r: windows::core::Result<T>, target: impl FnOnce() -> Value) -> R<T> {
    r.or_else(|e| cim_fail(e.code().0, target()))
}

/// Like `ok`, for calls about one instance: these carry the text of WMI.
pub fn ok_at<T>(r: windows::core::Result<T>, target: impl FnOnce() -> Value) -> R<T> {
    r.or_else(|e| {
        let hr = e.code().0;
        let mut c = CimError::new(hr);
        if let Some(t) = status_text(hr) {
            c.message = t;
        }
        Err(Flow::Throw(Rc::new(c.record(target()))))
    })
}

// ---- connections ---------------------------------------------------------------

/// A computer with the account and security settings to reach it.
pub struct Target {
    /// `None` is this computer.
    pub host: Option<Rc<str>>,
    pub cred: Option<Auth>,
    pub auth_level: u32,
    pub imp_level: u32,
}

/// User, domain and password; the buffers back the pointers in `id`.
pub struct Auth {
    pub user: Vec<u16>,
    pub domain: Vec<u16>,
    pub pass: Vec<u16>,
    id: Box<COAUTHIDENTITY>,
}

impl Drop for Auth {
    fn drop(&mut self) {
        self.pass.fill(0);
        std::hint::black_box(&self.pass);
    }
}

impl Auth {
    pub fn new(user: &str, pass: &str) -> Auth {
        let (d, u) = user.split_once('\\').unwrap_or(("", user));
        let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (mut user, mut domain, mut pass) = (w(u), w(d), w(pass));
        let id = Box::new(COAUTHIDENTITY {
            User: user.as_mut_ptr(),
            UserLength: user.len() as u32 - 1,
            Domain: domain.as_mut_ptr(),
            DomainLength: domain.len() as u32 - 1,
            Password: pass.as_mut_ptr(),
            PasswordLength: pass.len() as u32 - 1,
            // SEC_WINNT_AUTH_IDENTITY_UNICODE
            Flags: 2,
        });
        Auth { user, domain, pass, id }
    }
    fn account(&self) -> String {
        let s = |v: &[u16]| String::from_utf16_lossy(&v[..v.len() - 1]);
        if self.domain.len() > 1 {
            format!("{}\\{}", s(&self.domain), s(&self.user))
        } else {
            s(&self.user)
        }
    }
}

impl Target {
    pub fn local() -> Rc<Target> {
        thread_local!(static LOCAL: Rc<Target> = Rc::new(Target { host: None, cred: None, auth_level: RPC_C_AUTHN_LEVEL_PKT_PRIVACY.0, imp_level: RPC_C_IMP_LEVEL_IMPERSONATE.0 }));
        LOCAL.with(|l| l.clone())
    }
    /// Names of this computer connect without the network.
    pub fn host(name: &str, cred: Option<Auth>) -> Rc<Target> {
        if cred.is_none() && is_local(name) {
            return Self::local();
        }
        Rc::new(Target { host: Some(name.into()), cred, auth_level: RPC_C_AUTHN_LEVEL_PKT_PRIVACY.0, imp_level: RPC_C_IMP_LEVEL_IMPERSONATE.0 })
    }
    /// Sets the security of a proxy; every interface from WMI needs it, and
    /// it holds for that one interface only.
    pub fn secure<P: windows::core::Param<windows::core::IUnknown>>(&self, p: P) -> windows::core::Result<()> {
        unsafe {
            CoSetProxyBlanket(
                p,
                u32::MAX,
                u32::MAX,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL(self.auth_level),
                RPC_C_IMP_LEVEL(self.imp_level),
                self.cred.as_ref().map(|c| &*c.id as *const COAUTHIDENTITY as *const std::ffi::c_void),
                if self.cred.is_some() { EOAC_NONE } else { EOAC_DYNAMIC_CLOAKING },
            )
        }
    }
}

pub fn is_local(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "" | "." | "localhost" | "127.0.0.1" | "::1") || std::env::var("COMPUTERNAME").is_ok_and(|c| c.eq_ignore_ascii_case(name))
}

/// One namespace on one computer.
pub struct Conn {
    pub target: Rc<Target>,
    pub ns: Rc<str>,
    pub svc: IWbemServices,
    classes: RefCell<FxHashMap<String, Rc<Schema>>>,
}

pub fn norm_ns(ns: &str) -> String {
    ns.replace('\\', "/")
}

impl Conn {
    pub fn open(target: &Rc<Target>, ns: &str) -> windows::core::Result<Rc<Conn>> {
        thread_local!(static OPEN: RefCell<Vec<(String, Rc<Conn>)>> = const { RefCell::new(Vec::new()) });
        let key = ns.to_ascii_lowercase();
        if let Some(c) = OPEN.with(|o| o.borrow().iter().find(|c| c.0 == key && Rc::ptr_eq(&c.1.target, target)).map(|c| c.1.clone())) {
            return Ok(c);
        }
        com::init();
        let path = ns.replace('/', "\\");
        let path = match &target.host {
            Some(h) => format!("\\\\{h}\\{}", path.trim_start_matches('\\')),
            None => format!("\\\\.\\{}", path.trim_start_matches('\\')),
        };
        let (user, pass) = match &target.cred {
            Some(c) => (BSTR::from(c.account()), BSTR::from_wide(&c.pass[..c.pass.len() - 1])),
            None => Default::default(),
        };
        let svc = unsafe {
            let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
            loc.ConnectServer(&BSTR::from(path), &user, &pass, &BSTR::new(), WBEM_FLAG_CONNECT_USE_MAX_WAIT.0, &BSTR::new(), None)?
        };
        target.secure(&svc)?;
        let c = Rc::new(Conn { target: target.clone(), ns: ns.into(), svc, classes: RefCell::default() });
        OPEN.with(|o| {
            let mut o = o.borrow_mut();
            if o.len() >= 32 {
                o.remove(0);
            }
            o.push((key, c.clone()));
        });
        Ok(c)
    }

    pub fn object(&self, path: &str) -> windows::core::Result<IWbemClassObject> {
        let mut o = None;
        unsafe { self.svc.GetObject(&BSTR::from(path), WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut o), None)? };
        o.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(0x8004_1002_u32 as i32)))
    }

    /// Saves an instance and returns the path the server gave it.
    pub fn put(&self, o: &IWbemClassObject, flags: i32) -> windows::core::Result<Option<String>> {
        let mut r = None;
        unsafe {
            self.svc.PutInstance(o, WBEM_GENERIC_FLAG_TYPE(flags | WBEM_FLAG_RETURN_IMMEDIATELY.0), None, Some(&mut r))?;
            let Some(c) = r else { return Ok(None) };
            self.target.secure(&c)?;
            windows::core::HRESULT(c.GetCallStatus(-1)?).ok()?;
            Ok(c.GetResultString(-1).ok().map(|b| b.to_string()).filter(|p| !p.is_empty()))
        }
    }

    /// Class description, kept for the life of the connection.
    pub fn schema(self: &Rc<Self>, class: &str) -> Option<Rc<Schema>> {
        let k = class.to_ascii_lowercase();
        if let Some(s) = self.classes.borrow().get(&k) {
            return Some(s.clone());
        }
        let s = Rc::new(Schema::new(self.object(class).ok()?));
        self.classes.borrow_mut().insert(k, s.clone());
        Some(s)
    }

    /// Runs `f` for each result. The inner result is the failure of WMI; the
    /// outer one belongs to `f` and to the shell.
    pub fn each(
        self: &Rc<Self>,
        sh: &mut Shell,
        e: windows::core::Result<IEnumWbemClassObject>,
        timeout: Option<u64>,
        target: &dyn Fn() -> Value,
        mut f: impl FnMut(&mut Shell, IWbemClassObject) -> R<()>,
    ) -> R<Result<(), ErrorRecord>> {
        let bad = |hr: i32| Ok(Err(CimError::new(hr).record(target())));
        let e = match e.and_then(|e| self.target.secure(&e).map(|_| e)) {
            Ok(e) => e,
            Err(e) => return bad(e.code().0),
        };
        let start = std::time::Instant::now();
        loop {
            sh.check_interrupt()?;
            let mut batch: [Option<IWbemClassObject>; 16] = Default::default();
            let mut n = 0u32;
            let hr = unsafe { e.Next(100, &mut batch, &mut n) };
            for o in batch.into_iter().take(n as usize).flatten() {
                f(sh, o)?;
            }
            if hr.is_err() {
                return bad(hr.0);
            }
            if hr.0 == WBEM_S_TIMEDOUT {
                if timeout.is_some_and(|t| start.elapsed().as_secs() >= t) {
                    return bad(WBEM_S_TIMEDOUT);
                }
            } else if hr.0 != 0 {
                return Ok(Ok(()));
            }
        }
    }

    pub fn query(&self, lang: &str, q: &str, extra: i32) -> windows::core::Result<IEnumWbemClassObject> {
        unsafe { self.svc.ExecQuery(&BSTR::from(lang), &BSTR::from(q), WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0 | extra), None) }
    }
}

// ---- classes -------------------------------------------------------------------

pub fn prop(o: &IWbemClassObject, name: &str) -> Option<(VARIANT, i32, i32)> {
    prop_w(o, &HSTRING::from(name))
}

fn prop_w(o: &IWbemClassObject, name: &HSTRING) -> Option<(VARIANT, i32, i32)> {
    let mut v = VARIANT::default();
    let (mut t, mut f) = (0, 0);
    unsafe { o.Get(name, 0, &mut v, Some(&mut t), Some(&mut f)).ok()? };
    Some((v, t, f))
}

pub fn text(o: &IWbemClassObject, name: &str) -> Option<String> {
    let (v, ..) = prop(o, name)?;
    match com::from_variant(&v) {
        Value::Str(s) => Some(s.to_string()),
        _ => None,
    }
}

pub fn names(o: &IWbemClassObject, system: bool) -> Vec<String> {
    unsafe {
        let f = if system { WBEM_FLAG_SYSTEM_ONLY } else { WBEM_FLAG_NONSYSTEM_ONLY };
        let Ok(a) = o.GetNames(PCWSTR::null(), f, std::ptr::null()) else { return vec![] };
        let v = com::from_safearray(a);
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(a);
        v.to_vec().iter().map(|x| x.to_string_lossy()).collect()
    }
}

pub struct PropSchema {
    pub name: Rc<str>,
    wide: HSTRING,
    pub ty: CimTy,
    pub key: bool,
    pub read_only: bool,
}

pub struct Schema {
    pub obj: IWbemClassObject,
    pub name: Rc<str>,
    /// Namespace as the server spells it.
    pub ns: Rc<str>,
    pub server: Rc<str>,
    /// Direct base class first.
    pub bases: Vec<Rc<str>>,
    props: OnceCell<Vec<PropSchema>>,
}

pub fn qualifier(q: &IWbemQualifierSet, name: &str) -> Option<Value> {
    let mut v = VARIANT::default();
    let mut f = 0;
    unsafe { q.Get(&HSTRING::from(name), 0, &mut v, &mut f).ok()? };
    Some(com::from_variant(&v))
}

impl Schema {
    pub fn new(obj: IWbemClassObject) -> Schema {
        let t = |n: &str| -> Rc<str> { text(&obj, n).unwrap_or_default().into() };
        let bases: Vec<Rc<str>> = prop(&obj, "__DERIVATION").map(|p| com::from_variant(&p.0).to_vec().iter().map(|v| v.to_str()).collect()).unwrap_or_default();
        Schema { ns: norm_ns(&t("__NAMESPACE")).into(), server: t("__SERVER"), name: t("__CLASS"), bases, props: OnceCell::new(), obj }
    }
    pub fn props(&self) -> &[PropSchema] {
        self.props.get_or_init(|| self.read_props())
    }
    fn read_props(&self) -> Vec<PropSchema> {
        let (obj, bases) = (&self.obj, &self.bases);
        // Properties of base classes come first, each group sorted by name.
        let mut list: Vec<(usize, String, PropSchema)> = names(obj, false)
            .into_iter()
            .map(|n| {
                let wide = HSTRING::from(&*n);
                let origin = unsafe { obj.GetPropertyOrigin(&wide) }.map(|b| b.to_string()).unwrap_or_default();
                let depth = bases.iter().rev().position(|b| b.eq_ignore_ascii_case(&origin)).unwrap_or(bases.len());
                let ty = prop_w(obj, &wide).map_or(CimTy(0), |p| CimTy::from_wbem(p.1));
                let q = unsafe { obj.GetPropertyQualifierSet(&wide) }.ok();
                let has = |k: &str| q.as_ref().and_then(|q| qualifier(q, k)).is_some_and(|v| v.truthy());
                let p = PropSchema { name: n.as_str().into(), ty, key: has("key"), read_only: has("read") && !has("write"), wide };
                (depth, n.to_ascii_lowercase(), p)
            })
            .collect();
        list.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        list.into_iter().map(|p| p.2).collect()
    }
    pub fn prop(&self, n: &str) -> Option<&PropSchema> {
        self.props().iter().find(|p| p.name.eq_ignore_ascii_case(n))
    }
}

// ---- instances -----------------------------------------------------------------

pub struct Prop {
    pub name: Rc<str>,
    pub ty: CimTy,
    pub value: Value,
    pub key: bool,
    pub read_only: bool,
    pub modified: bool,
}

/// Session details shown by `GetCimSessionInstanceId()`.
#[derive(Clone, Default)]
pub struct Origin {
    /// `PSComputerName`: set when the command named a computer.
    pub computer: Option<Rc<str>>,
    pub session: Option<([u8; 16], Option<Rc<str>>)>,
}

pub struct Data {
    pub class: Rc<str>,
    pub ns: Rc<str>,
    pub server: Rc<str>,
    pub props: RefCell<Vec<Prop>>,
    pub schema: Option<Rc<Schema>>,
    pub conn: Option<Rc<Conn>>,
    pub path: Option<Rc<str>>,
    pub origin: Origin,
    /// Made by a script: properties show the flags of the declaration only.
    pub local: Cell<bool>,
}

/// Shared by the CIM objects and the classic `[wmi]` objects.
#[derive(Clone)]
pub struct CimInstance(pub Rc<Data>);

/// Turns the raw value of a property into a shell value.
pub fn from_wbem(conn: &Rc<Conn>, v: &VARIANT, t: CimTy) -> Value {
    if t.is_array() {
        return match com::from_variant(v) {
            Value::Array(a) => {
                let items = a.items.borrow().iter().map(|x| element(conn, x.clone(), t.elem())).collect();
                Value::typed_array(t.ty(), items)
            }
            _ => Value::Null,
        };
    }
    if t == CimTy::INSTANCE {
        return unsafe {
            let h = &v.Anonymous.Anonymous;
            if h.vt != VT_UNKNOWN {
                return Value::Null;
            }
            match h.Anonymous.punkVal.as_ref().and_then(|u| u.cast::<IWbemClassObject>().ok()) {
                Some(o) => decode(conn, &conn.ns, o, &Origin::default()),
                None => Value::Null,
            }
        };
    }
    match com::from_variant(v) {
        Value::Obj(_) => Value::Null,
        x => element(conn, x, t),
    }
}

fn element(conn: &Rc<Conn>, v: Value, t: CimTy) -> Value {
    match (t.0, v) {
        (_, Value::Null) => Value::Null,
        (3, Value::Short(n)) => Value::SByte(n as i8),
        (4, Value::Int(n)) => Value::UShort(n as u16),
        (6, Value::Int(n)) => Value::UInt(n as u32),
        (8, Value::Str(s)) => s.parse().map_or(Value::Null, Value::ULong),
        (9, Value::Str(s)) => s.parse().map_or(Value::Null, Value::Long),
        (12, Value::Short(n)) => Value::Char(char::from_u32(n as u16 as u32).unwrap_or('\u{fffd}')),
        (13, Value::Str(s)) => parse_dmtf(&s).unwrap_or(Value::Str(s)),
        (13, Value::Double(d)) => Value::Date(from_oa(d)),
        (15, Value::Str(s)) => reference(conn, &s).unwrap_or(Value::Str(s)),
        (16, v) => match v.as_native::<com::ComObj>().and_then(|c| c.unknown()).and_then(|u| u.cast::<IWbemClassObject>().ok()) {
            Some(o) => decode(conn, &conn.ns, o, &Origin::default()),
            None => Value::Null,
        },
        (_, v) => v,
    }
}

/// `\\server\ns:Class.Key="x",Other=1` split into namespace, class and keys.
pub fn split_path(p: &str) -> Option<(Option<String>, String, Vec<(String, String)>)> {
    let (ns, rest) = match p.find([':', '=', '"']) {
        Some(i) if p.as_bytes()[i] == b':' => (Some(&p[..i]), &p[i + 1..]),
        _ => (None, p),
    };
    let ns = ns.map(|n| match n.strip_prefix("\\\\") {
        Some(r) => r.split_once('\\').map_or("", |x| x.1).to_string(),
        None => n.trim_start_matches('\\').to_string(),
    });
    let end = rest.find(['.', '=']).unwrap_or(rest.len());
    let class = rest[..end].to_string();
    let mut keys = Vec::new();
    let mut s = &rest[end..];
    if s.starts_with('=') {
        // `Class='x'`: the only key has no name; `Class=@` is a singleton.
        keys.push((String::new(), unquote(&s[1..]).0));
        return Some((ns, class, keys));
    }
    s = s.strip_prefix('.').unwrap_or("");
    while let Some(i) = s.find('=') {
        let (v, used) = unquote(&s[i + 1..]);
        keys.push((s[..i].trim().to_string(), v));
        s = s[i + 1 + used..].trim_start_matches(',');
    }
    Some((ns, class, keys))
}

fn unquote(s: &str) -> (String, usize) {
    let q = match s.chars().next() {
        Some(c @ ('"' | '\'')) => c,
        _ => {
            let e = s.find(',').unwrap_or(s.len());
            return (s[..e].to_string(), e);
        }
    };
    let mut o = String::new();
    let mut it = s.char_indices().skip(1);
    while let Some((i, c)) = it.next() {
        if c == '\\' {
            if let Some((_, n)) = it.next() {
                o.push(n);
            }
        } else if c == q {
            return (o, i + c.len_utf8());
        } else {
            o.push(c);
        }
    }
    (o, s.len())
}

/// An instance that only knows its keys, for reference properties.
fn reference(conn: &Rc<Conn>, path: &str) -> Option<Value> {
    let (ns, class, keys) = split_path(path)?;
    let conn = match &ns {
        Some(n) if !norm_ns(n).eq_ignore_ascii_case(&norm_ns(&conn.ns)) => Conn::open(&conn.target, &norm_ns(n)).ok()?,
        _ => conn.clone(),
    };
    let schema = conn.schema(&class)?;
    let props = schema
        .props()
        .iter()
        .map(|p| {
            let raw = keys.iter().find(|k| k.0.eq_ignore_ascii_case(&p.name) || (k.0.is_empty() && p.key));
            let value = match raw {
                Some(k) if p.ty == CimTy::REFERENCE => reference(&conn, &k.1).unwrap_or(Value::Null),
                Some(k) => coerce(&Value::str(&k.1), p.ty).unwrap_or(Value::Null),
                None => Value::Null,
            };
            Prop { name: p.name.clone(), ty: p.ty, value, key: p.key, read_only: p.read_only, modified: false }
        })
        .collect();
    Some(Value::native(CimInstance(Rc::new(Data {
        class: schema.name.clone(),
        ns: schema.ns.clone(),
        server: schema.server.clone(),
        props: RefCell::new(props),
        schema: Some(schema),
        conn: Some(conn),
        path: Some(path.into()),
        origin: Origin::default(),
        local: Cell::new(false),
    }))))
}

/// Reads a WMI object. `ns` is the namespace as the caller wrote it.
pub fn decode_data(conn: &Rc<Conn>, ns: &Rc<str>, o: &IWbemClassObject, origin: &Origin) -> Rc<Data> {
    let class = text(o, "__CLASS").unwrap_or_default();
    // Queries can return classes of other namespaces, such as references.
    let own = text(o, "__NAMESPACE").map(|n| norm_ns(&n)).filter(|n| !n.eq_ignore_ascii_case(&norm_ns(ns)));
    let conn = match &own {
        Some(n) => Conn::open(&conn.target, n).unwrap_or_else(|_| conn.clone()),
        None => conn.clone(),
    };
    let schema = conn.schema(&class);
    let read = |n: &HSTRING, t: Option<CimTy>| match prop_w(o, n) {
        Some((v, wt, _)) => {
            let t = t.unwrap_or(CimTy::from_wbem(wt));
            (from_wbem(&conn, &v, t), t)
        }
        None => (Value::Null, t.unwrap_or(CimTy(0))),
    };
    let path = text(o, "__PATH").filter(|p| !p.is_empty());
    let props = match &schema {
        Some(s) => {
            let mut v: Vec<Prop> = s.props().iter().map(|p| Prop { name: p.name.clone(), ty: p.ty, value: read(&p.wide, Some(p.ty)).0, key: p.key, read_only: p.read_only, modified: false }).collect();
            // Queries for some properties still name the instance in its path.
            if v.iter().any(|p| p.key && p.value.is_null()) {
                let keys = path.as_deref().and_then(split_path).map(|p| p.2).unwrap_or_default();
                for p in v.iter_mut().filter(|p| p.key && p.value.is_null() && p.ty != CimTy::REFERENCE) {
                    if let Some(k) = keys.iter().find(|k| k.0.is_empty() || k.0.eq_ignore_ascii_case(&p.name)) {
                        p.value = coerce(&Value::str(&k.1), p.ty).unwrap_or(Value::Null);
                    }
                }
            }
            v
        }
        None => names(o, false)
            .into_iter()
            .map(|n| {
                let (value, ty) = read(&HSTRING::from(&*n), None);
                Prop { name: n.into(), ty, value, key: false, read_only: false, modified: false }
            })
            .collect(),
    };
    Rc::new(Data {
        class: class.into(),
        ns: own.map_or_else(|| ns.clone(), Rc::from),
        server: text(o, "__SERVER").unwrap_or_default().into(),
        props: RefCell::new(props),
        path: path.map(Rc::from),
        schema,
        conn: Some(conn),
        origin: origin.clone(),
        local: Cell::new(false),
    })
}

pub fn decode(conn: &Rc<Conn>, ns: &Rc<str>, o: IWbemClassObject, origin: &Origin) -> Value {
    if prop(&o, "__GENUS").map(|p| com::from_variant(&p.0)).and_then(|v| v.as_i64()) == Some(1) {
        return Value::native(CimClass::new(Rc::new(Schema::new(o)), conn.clone(), origin.clone()));
    }
    Value::native(CimInstance(decode_data(conn, ns, &o, origin)))
}

/// Builds the WMI form of an instance, for embedded objects and new instances.
pub fn build(conn: &Conn, i: &CimInstance, target: &Value) -> R<IWbemClassObject> {
    let class = conn.object(&i.0.class).or_else(|e| cim_fail(crate::cim::missing_class(e.code().0), target.clone()))?;
    let o = ok(unsafe { class.SpawnInstance(0) }, || target.clone())?;
    for p in i.0.props.borrow().iter().filter(|p| !p.value.is_null()) {
        put(conn, &o, &p.name, &p.value, None).map_err(|f| aim(f, target))?;
    }
    Ok(o)
}

/// Writes one property with the type the class declares.
pub fn put(conn: &Conn, o: &IWbemClassObject, name: &str, v: &Value, hint: Option<CimTy>) -> R<()> {
    let Some((_, t, _)) = prop(o, name) else {
        return Err(Flow::Throw(Rc::new(CimError::new(0x8004_1002_u32 as i32).text(1004, name).record(Value::Null))));
    };
    let v = to_wbem(conn, v, hint.unwrap_or(CimTy::from_wbem(t)))?;
    ok(unsafe { o.Put(&HSTRING::from(name), 0, &v, 0) }, || Value::Null)
}

/// Names the object an error is about.
pub fn aim(f: Flow, target: &Value) -> Flow {
    match f {
        Flow::Throw(e) if e.target.is_null() => Flow::Throw(Rc::new(ErrorRecord::from_exception(e.exception.clone(), &e.id, &e.category, target.clone()))),
        f => f,
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl CimInstance {
    /// Path for calls that act on this instance.
    pub fn path(&self) -> Option<String> {
        if let Some(p) = &self.0.path {
            return Some(p.to_string());
        }
        let props = self.0.props.borrow();
        let keys: Vec<String> = props
            .iter()
            .filter(|p| p.key && !p.value.is_null())
            .map(|p| {
                let v = match (&p.value, p.ty) {
                    (Value::Native(n), CimTy::REFERENCE) => quote(&n.downcast::<CimInstance>().and_then(|i| i.path()).unwrap_or_default()),
                    (v, CimTy::STRING) => quote(&v.to_str()),
                    (v, CimTy::DATETIME) => quote(&to_dmtf(v)),
                    (v, _) => v.to_string_lossy(),
                };
                format!("{}={v}", p.name)
            })
            .collect();
        if keys.is_empty() {
            return None;
        }
        Some(format!("{}.{}", self.0.class, keys.join(",")))
    }
    pub fn value(&self, n: &str) -> Option<Value> {
        self.0.props.borrow().iter().find(|p| p.name.eq_ignore_ascii_case(n)).map(|p| p.value.clone())
    }
    fn class_value(&self) -> Value {
        match (&self.0.schema, &self.0.conn) {
            (Some(s), Some(c)) => Value::native(CimClass { ns: self.0.ns.clone(), ..CimClass::new(s.clone(), c.clone(), self.0.origin.clone()) }),
            _ if self.0.local.get() => Value::native(LocalClass { ns: self.0.ns.clone(), name: self.0.class.clone() }),
            _ => Value::Null,
        }
    }
    /// Stores a value; the class decides its type.
    pub fn assign(&self, n: &str, v: &Value, force: bool) -> Option<R<()>> {
        let mut props = self.0.props.borrow_mut();
        let p = props.iter_mut().find(|p| p.name.eq_ignore_ascii_case(n))?;
        if p.read_only && !force {
            return Some(throw("System.Management.Automation.SetValueException", format!("\"{}\" is a ReadOnly property.", p.name), "ReadOnlyCIMProperty", "NotSpecified", Value::Null));
        }
        Some(match coerce(v, p.ty) {
            Some(v) => {
                p.value = v;
                p.modified = true;
                Ok(())
            }
            None => throw(
                "System.Management.Automation.SetValueInvocationException",
                format!("Exception setting \"{}\": \"Cannot convert value \"{}\" to type \"{}\".\"", p.name, v.to_str(), p.ty.name()),
                "CatchFromBaseAdapterSetValueTI",
                "NotSpecified",
                Value::Null,
            ),
        })
    }
}

fn system_props(ns: &str, server: &str, class: &str) -> Value {
    obj(
        "Microsoft.Management.Infrastructure.CimSystemProperties",
        [("Namespace", Value::str(ns)), ("ServerName", if server.is_empty() { Value::Null } else { Value::str(server) }), ("ClassName", Value::str(class)), ("Path", Value::Null)],
    )
}

impl NativeObj for CimInstance {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.CimInstance".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let d = &self.0;
        let mut v: Vec<Rc<str>> = Vec::new();
        if !d.ns.is_empty() {
            v.push(format!("{CIM}CimInstance#{}/{}", d.ns, d.class).into());
        }
        let bases: &[Rc<str>] = d.schema.as_ref().map_or(&[], |s| &s.bases);
        if let Some(s) = &d.schema {
            v.extend(bases.iter().map(|b| Rc::from(format!("{CIM}CimInstance#{}/{b}", s.ns))));
        }
        v.push(format!("{CIM}CimInstance#{}", d.class).into());
        v.extend(bases.iter().map(|b| Rc::from(format!("{CIM}CimInstance#{b}"))));
        v.push(self.type_name());
        v.push("System.Object".into());
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = self.0.props.borrow().iter().map(|p| p.name.clone()).collect();
        v.extend(["PSComputerName", "CimClass", "CimInstanceProperties", "CimSystemProperties"].map(Rc::from));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "GetCimSessionComputerName", "GetCimSessionInstanceId"]
    }
    fn shown(&self) -> Option<Vec<Rc<str>>> {
        let mut v: Vec<Rc<str>> = self.0.props.borrow().iter().map(|p| p.name.clone()).collect();
        v.push("PSComputerName".into());
        Some(v)
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let mut o: Vec<(String, &'static str, String)> = self
            .0
            .props
            .borrow()
            .iter()
            .map(|p| (p.name.to_string(), "Property", format!("{} {} {{get;{}}}", p.ty.name(), p.name, if p.read_only { "" } else { "set;" })))
            .collect();
        o.push(("PSComputerName".into(), "Property", "string PSComputerName {get;}".into()));
        o.push(("Dispose".into(), "Method", "void Dispose(), void IDisposable.Dispose()".into()));
        o.push(("GetCimSessionComputerName".into(), "Method", "string GetCimSessionComputerName()".into()));
        o.push(("GetCimSessionInstanceId".into(), "Method", "guid GetCimSessionInstanceId()".into()));
        Some(o)
    }
    fn get(&self, n: &str) -> Option<Value> {
        let d = &self.0;
        if let Some(v) = self.value(n) {
            // Windows gives this date as text in the US order.
            if let ("Win32_QuickFixEngineering", Value::Str(s), true) = (&*d.class, &v, n.eq_ignore_ascii_case("InstalledOn")) {
                return Some(rsh_core::datetime::parse(s, &rsh_core::culture::invariant()).map_or(Value::Null, Value::Date));
            }
            return Some(v);
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "pscomputername" => Value::opt_str(d.origin.computer.as_ref()),
            "cimclass" => self.class_value(),
            "ciminstanceproperties" => Value::native(CimProps(self.clone())),
            "cimsystemproperties" => system_props(&d.ns, &d.server, &d.class),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        Some(self.assign(n, v, false).unwrap_or_else(|| {
            throw(
                "System.Management.Automation.SetValueInvocationException",
                format!("Exception setting \"{n}\": \"The property '{n}' cannot be found on this object. Verify that the property exists and can be set.\""),
                "ExceptionWhenSetting",
                "NotSpecified",
                Value::Null,
            )
        }))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !a.is_empty() {
            return None;
        }
        match n.to_ascii_lowercase().as_str() {
            "dispose" => Some(Ok(Value::Empty)),
            "getcimsessioncomputername" => Some(Ok(Value::opt_str(self.0.origin.session.as_ref().and_then(|s| s.1.as_ref())))),
            "getcimsessioninstanceid" => Some(Ok(Value::Guid(self.0.origin.session.as_ref().map_or([0; 16], |s| s.0)))),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        let props = self.0.props.borrow();
        let keys: Vec<String> = props
            .iter()
            .filter(|p| p.key && !p.value.is_null())
            .map(|p| {
                let v = match &p.value {
                    Value::Str(s) => format!("\"{s}\""),
                    Value::Native(_) | Value::Array(_) => "...".into(),
                    v => v.to_string_lossy(),
                };
                format!("{} = {v}", p.name)
            })
            .collect();
        let mut s = self.0.class.to_string();
        if let Some(c) = props.iter().find(|p| p.name.eq_ignore_ascii_case("Caption") && !p.value.is_null()) {
            s.push_str(": ");
            s.push_str(&c.value.to_str());
        }
        if !keys.is_empty() {
            s.push_str(&format!(" ({})", keys.join(", ")));
        }
        s
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `CimInstanceProperties`
struct CimProps(CimInstance);

impl CimProps {
    fn at(&self, i: usize) -> Value {
        Value::native(CimProp { of: self.0.clone(), i })
    }
}

impl NativeObj for CimProps {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.Internal.Data.CimPropertiesCollection".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Count".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Count").then(|| Value::Int(self.0 .0.props.borrow().len() as i32))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !n.eq_ignore_ascii_case("Add") {
            return None;
        }
        let p = a.first()?.as_native::<CimProp>()?;
        let src = p.of.0.props.borrow();
        let s = src.get(p.i)?;
        let new = Prop { name: s.name.clone(), ty: s.ty, value: s.value.clone(), key: s.key, read_only: false, modified: true };
        drop(src);
        self.0 .0.props.borrow_mut().push(new);
        Some(Ok(Value::Empty))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let n = i.to_str();
        let at = self.0 .0.props.borrow().iter().position(|p| p.name.eq_ignore_ascii_case(&n));
        Some(at.map_or(Value::Null, |i| self.at(i)))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some((0..self.0 .0.props.borrow().len()).map(|i| self.at(i)).collect())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// One entry of `CimInstanceProperties`.
struct CimProp {
    of: CimInstance,
    i: usize,
}

impl NativeObj for CimProp {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.CimProperty".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Name", "Value", "CimType", "Flags", "IsValueModified"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let t = self.of.0.props.borrow();
        let p = t.get(self.i)?;
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(p.name.clone()),
            "value" => p.value.clone(),
            "cimtype" => p.ty.value(),
            "isvaluemodified" => Value::Bool(p.modified),
            "flags" => {
                let mut f = if p.key { flag::KEY } else { 0 };
                if self.of.0.schema.is_some() {
                    f |= flag::PROPERTY;
                }
                if p.read_only {
                    f |= flag::READ_ONLY;
                }
                if !p.modified && self.of.0.schema.is_some() {
                    f |= flag::NOT_MODIFIED;
                }
                if p.value.is_null() {
                    f |= flag::NULL_VALUE;
                }
                flags(f)
            }
            _ => return None,
        })
    }
    fn cell_text(&self) -> Option<String> {
        self.of.0.props.borrow().get(self.i).map(|p| p.name.to_string())
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let name = self.of.0.props.borrow().get(self.i)?.name.clone();
        if n.eq_ignore_ascii_case("Value") {
            return self.of.assign(&name, v, true);
        }
        None
    }
    fn to_str(&self) -> String {
        let t = self.of.0.props.borrow();
        t.get(self.i).map_or(String::new(), |p| match &p.value {
            Value::Str(s) => format!("{} = \"{s}\"", p.name),
            Value::Null => p.name.to_string(),
            v => format!("{} = {}", p.name, v.to_string_lossy()),
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- class objects ----------------------------------------------------------------

const CLASS_PROPS: [&str; 7] = ["CimClassName", "CimSuperClassName", "CimSuperClass", "CimClassProperties", "CimClassQualifiers", "CimClassMethods", "CimSystemProperties"];

pub struct CimClass {
    pub schema: Rc<Schema>,
    /// Namespace shown to the user.
    pub ns: Rc<str>,
    pub conn: Rc<Conn>,
    pub origin: Origin,
    methods: OnceCell<Value>,
}

/// A keyed, read-only collection such as `CimClassProperties`.
pub struct Keyed {
    ty: &'static str,
    items: Vec<Value>,
}

impl Keyed {
    fn new(ty: &'static str, items: Vec<Value>) -> Value {
        Value::native(Keyed { ty, items })
    }
}

fn item_name(v: &Value) -> Rc<str> {
    if let Value::Obj(o) = v {
        return o.note("Name").map(|v| v.to_str()).unwrap_or_default();
    }
    "".into()
}

impl NativeObj for Keyed {
    fn type_name(&self) -> Rc<str> {
        format!("{CIM}Internal.Data.{}", self.ty).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Count".into()]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Count").then(|| Value::Int(self.items.len() as i32))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let n = i.to_str();
        Some(self.items.iter().find(|x| item_name(x).eq_ignore_ascii_case(&n)).cloned().unwrap_or(Value::Null))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A record that prints as its name inside other views.
fn named<const N: usize>(ty: &str, name: &str, props: [(&str, Value); N]) -> Value {
    let v = obj(&format!("{CIM}{ty}"), props);
    if let Value::Obj(o) = &v {
        o.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(name)));
    }
    v
}

/// Names, values and flavors of a set of qualifiers.
pub fn qualifier_list(q: &IWbemQualifierSet) -> Vec<(String, Value, i32)> {
    let mut items = Vec::new();
    unsafe {
        if q.BeginEnumeration(0).is_ok() {
            loop {
                let (mut n, mut v, mut f) = (BSTR::new(), VARIANT::default(), 0);
                let r = (windows::core::Interface::vtable(q).Next)(q.as_raw(), 0, &mut n as *mut _ as *mut _, &mut v as *mut _ as *mut _, &mut f);
                if r.0 != 0 {
                    break;
                }
                let val = match com::from_variant(&v) {
                    Value::Array(a) if matches!(a.elem, Ty::Object | Ty::String) => Value::typed_array(Ty::String, a.items.borrow().iter().map(|x| Value::Str(x.to_str())).collect()),
                    v => v,
                };
                items.push((n.to_string(), val, f));
            }
            let _ = q.EndEnumeration();
        }
    }
    items
}

fn qualifiers(q: windows::core::Result<IWbemQualifierSet>) -> Value {
    let list = q.map(|q| qualifier_list(&q)).unwrap_or_default();
    // `CIMTYPE` describes the property and is not a qualifier here.
    let items = list
        .into_iter()
        .filter(|q| q.0 != "CIMTYPE")
        .map(|(name, val, f)| {
            let low = name.to_ascii_lowercase();
            // Qualifiers of the CIM standard have fixed flavors.
            let fixed = matches!(&*low, "in" | "out" | "static");
            let text = matches!(&*low, "description" | "displayname" | "values" | "bitvalues");
            let mut x = if fixed || f & 0x10 != 0 { 256 } else { 128 };
            x |= if fixed || text || f & 3 != 0 || matches!(&*low, "mappingstrings" | "valuemap" | "bitmap") { 1024 } else { 512 };
            if text || f & 0x80 != 0 {
                x |= 2048;
            }
            let ty = CimTy::of(&val);
            named("CimQualifier", &name, [("Name", Value::str(&name)), ("Value", val), ("CimType", ty.value()), ("Flags", flags(x))])
        })
        .collect();
    Keyed::new("CimReadOnlyQualifierCollection", items)
}

/// Methods of a class with their input and output parameters.
pub fn methods(o: &IWbemClassObject) -> Vec<(String, Option<IWbemClassObject>, Option<IWbemClassObject>)> {
    let mut items = Vec::new();
    unsafe {
        if o.BeginMethodEnumeration(0).is_ok() {
            loop {
                let (mut n, mut i, mut u) = (BSTR::new(), None, None);
                let r = (windows::core::Interface::vtable(o).NextMethod)(o.as_raw(), 0, &mut n as *mut _ as *mut _, &mut i as *mut _ as *mut _, &mut u as *mut _ as *mut _);
                if r.0 != 0 {
                    break;
                }
                items.push((n.to_string(), i, u));
            }
            let _ = o.EndMethodEnumeration();
        }
    }
    items
}

/// Referenced class of a `ref:Class` property.
fn referenced(q: &windows::core::Result<IWbemQualifierSet>) -> Value {
    let t = q.as_ref().ok().and_then(|q| qualifier(q, "CIMTYPE")).map(|v| v.to_string_lossy());
    Value::opt_str(t.as_deref().and_then(|t| t.strip_prefix("ref:")))
}

impl CimClass {
    pub fn new(schema: Rc<Schema>, conn: Rc<Conn>, origin: Origin) -> CimClass {
        CimClass { ns: schema.ns.clone(), schema, conn, origin, methods: OnceCell::new() }
    }

    fn properties(&self) -> Value {
        let o = &self.schema.obj;
        let items = self
            .schema
            .props()
            .iter()
            .map(|p| {
                let q = unsafe { o.GetPropertyQualifierSet(&p.wide) };
                let value = prop_w(o, &p.wide).map_or(Value::Null, |v| from_wbem(&self.conn, &v.0, p.ty));
                let mut f = flag::PROPERTY;
                if p.key {
                    f |= flag::KEY;
                }
                if p.read_only {
                    f |= flag::READ_ONLY;
                }
                if value.is_null() {
                    f |= flag::NULL_VALUE;
                }
                let rc = referenced(&q);
                named(
                    "CimPropertyDeclaration",
                    &p.name,
                    [("Name", Value::Str(p.name.clone())), ("Value", value), ("CimType", p.ty.value()), ("Flags", flags(f)), ("Qualifiers", qualifiers(q)), ("ReferenceClassName", rc)],
                )
            })
            .collect();
        Keyed::new("CimClassPropertiesCollection", items)
    }

    /// Input parameters of a method by name, then the output parameters.
    fn parameters(&self, sigs: [Option<IWbemClassObject>; 2]) -> (Value, CimTy) {
        let mut list: Vec<Value> = Vec::new();
        let mut ret = CimTy(0);
        for o in sigs.into_iter().flatten() {
            let mut all = names(&o, false);
            all.sort_by_key(|n| n.to_ascii_lowercase());
            for n in all {
                let ty = prop(&o, &n).map_or(CimTy(0), |p| CimTy::from_wbem(p.1));
                if n.eq_ignore_ascii_case("ReturnValue") {
                    ret = ty;
                    continue;
                }
                let h = HSTRING::from(&*n);
                let q = unsafe { o.GetPropertyQualifierSet(&h) };
                if list.iter().any(|x| item_name(x).eq_ignore_ascii_case(&n)) {
                    continue;
                }
                let rc = referenced(&q);
                list.push(named("CimMethodParameterDeclaration", &n, [("Name", Value::str(&n)), ("CimType", ty.value()), ("Qualifiers", qualifiers(q)), ("ReferenceClassName", rc)]));
            }
        }
        (Keyed::new("CimMethodParameterDeclarationCollection", list), ret)
    }

    pub fn method_list(&self) -> Value {
        self.methods
            .get_or_init(|| {
                let o = &self.schema.obj;
                let items = methods(o)
                    .into_iter()
                    .map(|(n, i, u)| {
                        let (params, ret) = self.parameters([i, u]);
                        let q = qualifiers(unsafe { o.GetMethodQualifierSet(&HSTRING::from(&*n)) });
                        named("CimMethodDeclaration", &n, [("Name", Value::str(&n)), ("ReturnType", ret.value()), ("Parameters", params), ("Qualifiers", q)])
                    })
                    .collect();
                Keyed::new("CimMethodDeclarationCollection", items)
            })
            .clone()
    }
}

impl NativeObj for CimClass {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.CimClass".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        CLASS_PROPS.map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let s = &self.schema;
        Some(match n.to_ascii_lowercase().as_str() {
            "cimclassname" => Value::Str(s.name.clone()),
            "cimsuperclassname" => Value::opt_str(s.bases.first()),
            "cimsuperclass" => match s.bases.first().and_then(|b| self.conn.schema(b)) {
                Some(b) => Value::native(CimClass::new(b, self.conn.clone(), self.origin.clone())),
                None => Value::Null,
            },
            "cimclassproperties" => self.properties(),
            "cimclassqualifiers" => qualifiers(unsafe { s.obj.GetQualifierSet() }),
            "cimclassmethods" => self.method_list(),
            "cimsystemproperties" => system_props(&self.ns, &s.server, &s.name),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        (n.eq_ignore_ascii_case("Dispose") && a.is_empty()).then_some(Ok(Value::Empty))
    }
    fn to_str(&self) -> String {
        format!("{}:{}", self.ns, self.schema.name)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Class of an instance that was made without one.
struct LocalClass {
    ns: Rc<str>,
    name: Rc<str>,
}

impl NativeObj for LocalClass {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.CimClass".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        CLASS_PROPS.map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "cimclassname" => Value::Str(self.name.clone()),
            "cimsuperclassname" | "cimsuperclass" => Value::Null,
            "cimclassproperties" | "cimclassqualifiers" | "cimclassmethods" => Keyed::new("CimClassPropertiesCollection", vec![]),
            "cimsystemproperties" => system_props(&self.ns, "", &self.name),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        if self.ns.is_empty() {
            self.name.to_string()
        } else {
            format!("{}:{}", self.ns, self.name)
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `[ciminstance]::new(...)` and the other constructors.
pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    match (ty, a) {
        ("Microsoft.Management.Infrastructure.CimInstance", [Value::Native(c)]) if c.downcast::<CimClass>().is_some() => {
            let c = c.downcast::<CimClass>().unwrap();
            Some(Ok(blank(c)))
        }
        ("Microsoft.Management.Infrastructure.Options.DComSessionOptions", []) => Some(sh.call_command("New-CimSessionOption", &[("Protocol", Value::str("Dcom"))], None).map(|v| v.into_iter().next().unwrap_or(Value::Null))),
        ("Microsoft.Management.Infrastructure.CimInstance", [c, rest @ ..]) if rest.len() < 2 => Some(Ok(local(&c.to_str(), &rest.first().map(|n| n.to_str()).unwrap_or_default(), vec![]))),
        _ => None,
    }
}

/// An instance that exists only in the script.
pub fn local(class: &str, ns: &str, props: Vec<Prop>) -> Value {
    Value::native(CimInstance(Rc::new(Data {
        class: class.into(),
        ns: ns.into(),
        server: "".into(),
        props: RefCell::new(props),
        schema: None,
        conn: None,
        path: None,
        origin: Origin::default(),
        local: Cell::new(true),
    })))
}

/// A client-side instance with the properties of a class.
pub fn blank(c: &CimClass) -> Value {
    let props = c.schema.props().iter().map(|p| Prop { name: p.name.clone(), ty: p.ty, value: Value::Null, key: p.key, read_only: p.read_only, modified: false }).collect();
    Value::native(CimInstance(Rc::new(Data {
        class: c.schema.name.clone(),
        ns: c.schema.ns.clone(),
        server: c.schema.server.clone(),
        props: RefCell::new(props),
        schema: Some(c.schema.clone()),
        conn: Some(c.conn.clone()),
        path: None,
        origin: Origin::default(),
        local: Cell::new(true),
    })))
}

pub fn statics(_: &mut Shell, ty: &str, name: &str, args: Option<&[Value]>) -> Option<R<Value>> {
    match (ty, name.to_ascii_lowercase().as_str(), args) {
        ("Microsoft.Management.Infrastructure.CimType", _, None) => Some(Ok(enum_value(ty, name))),
        ("Microsoft.Management.Infrastructure.CimProperty", "create", Some([n, v, rest @ ..])) => {
            let mut ty = CimTy::of(v);
            let mut key = false;
            for r in rest {
                match r {
                    Value::Enum(d, x) if d.name.ends_with("CimType") => ty = CimTy(*x as u8),
                    r => key |= r.as_i64().is_some_and(|f| f & flag::KEY != 0) || r.to_str().split(',').any(|w| w.trim().eq_ignore_ascii_case("Key")),
                }
            }
            let holder = local("", "", vec![Prop { name: n.to_str(), ty, value: coerce(v, ty).unwrap_or(Value::Null), key, read_only: false, modified: true }]);
            let of = holder.as_native::<CimInstance>().unwrap().clone();
            Some(Ok(Value::native(CimProp { of, i: 0 })))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let s = "20240102030405.678901+000";
        let Some(Value::Date(d)) = parse_dmtf(s) else { panic!() };
        assert_eq!(d.to_utc().ticks % TICKS_SEC, 6_789_010);
        assert_eq!(parse_dmtf(&to_dmtf(&Value::Date(d))).map(|v| v.to_string_lossy()), Some(Value::Date(d).to_string_lossy()));
        assert!(matches!(parse_dmtf("00000001020304.000005:000"), Some(Value::Span(937_840_000_050))));
        assert_eq!(to_dmtf(&Value::Span(937_840_000_050)), "00000001020304.000005:000");
        let day = DateTime::ymd_hms(2020, 1, 2, 3, 4, 5).unwrap();
        assert!(to_dmtf(&Value::Date(day)).starts_with("20200102030405.000000"));
        assert!(parse_dmtf("x").is_none());
    }

    #[test]
    fn paths() {
        let (ns, c, k) = split_path(r#"\\PC\root\cimv2:Win32_X.A="a\\b\"c",B=5"#).unwrap();
        assert_eq!((ns.as_deref(), &*c), (Some("root\\cimv2"), "Win32_X"));
        assert_eq!(k, [("A".to_string(), "a\\b\"c".to_string()), ("B".into(), "5".into())]);
        assert_eq!(split_path("Win32_LogicalDisk='C:'").unwrap().2, [(String::new(), "C:".to_string())]);
    }

    #[test]
    fn conversions() {
        assert!(coerce(&Value::Int(5), CimTy(6)).unwrap().same(&Value::UInt(5)));
        assert!(coerce(&Value::Int(-5), CimTy(6)).is_none());
        assert_eq!(coerce(&Value::array(vec![Value::Int(1), Value::str("2")]), CimTy(4).array()).unwrap().type_name().as_ref(), "System.UInt16[]");
        for t in 1..=32 {
            assert_eq!(CimTy::from_wbem(CimTy(t).wbem()), CimTy(t));
        }
    }
}
