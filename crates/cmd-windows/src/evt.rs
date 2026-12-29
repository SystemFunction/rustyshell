//! The Windows event log: sessions, records, channels and providers.
#![allow(non_upper_case_globals)]

use crate::sid::Sid;
use rsh_core::datetime::{DateTime, Kind, TICKS_SEC};
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::no_overload;
use rsh_core::types::{enum_int, enum_value, Ty};
use rsh_core::value::*;
use rustc_hash::FxHashMap;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use windows::core::{Error, HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::EventLog::*;

pub const READER: &str = "System.Diagnostics.Eventing.Reader.";
const ALL: u32 = u32::MAX;

/// Win32 code inside an error.
pub fn code(e: &Error) -> u32 {
    let c = e.code().0 as u32;
    if c >> 16 == 0x8007 { c & 0xffff } else { c }
}

/// The exception .NET raises for a failure of the event log functions.
pub fn exception(e: &Error) -> Value {
    let ty = match code(e) {
        2 | 15002 | 15007 | 15027 | 15028 | 15033 => "EventLogNotFoundException",
        13 | 15005 => "EventLogInvalidDataException",
        15011 | 15012 => "EventLogReadingException",
        15037 => "EventLogProviderDisabledException",
        5 => return Value::native(Exception::new("System.UnauthorizedAccessException", "Attempted to perform an unauthorized operation.")),
        1223 | 1818 => return Value::native(Exception::new("System.OperationCanceledException", "The operation was canceled.")),
        _ => "EventLogException",
    };
    Value::native(Exception::new(&format!("{READER}{ty}"), &message(e)))
}

pub fn message(e: &Error) -> String {
    e.message().replace("\r\n", " ").trim_end().to_string()
}

/// Ends a command the way an unhandled exception of .NET does.
pub fn ended<T>(e: Error) -> R<T> {
    let x = exception(&e);
    let id = x.type_name();
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(x, &id, "NotSpecified", Value::Null))))
}

/// An open handle of the event log API.
pub struct H(pub EVT_HANDLE);
impl Drop for H {
    fn drop(&mut self) {
        let _ = unsafe { EvtClose(self.0) };
    }
}

// ---- variants --------------------------------------------------------------------

/// Buffer with one or more variants and the data they point to.
struct Buf(Vec<u64>);

impl Buf {
    /// Calls a function that reports the size it needs.
    fn fill(f: impl Fn(u32, Option<*mut EVT_VARIANT>, *mut u32) -> windows::core::Result<()>) -> windows::core::Result<Buf> {
        let mut b = Buf(vec![0; 64]);
        loop {
            let mut used = 0;
            match f((b.0.len() * 8) as u32, Some(b.0.as_mut_ptr() as *mut _), &mut used) {
                Ok(()) => return Ok(b),
                Err(e) if code(&e) == 122 && used as usize > b.0.len() * 8 => b.0.resize(used as usize / 8 + 1, 0),
                Err(e) => return Err(e),
            }
        }
    }
    fn at(&self, i: usize) -> &EVT_VARIANT {
        // SAFETY: the callers know the number of variants from the API.
        unsafe { &*(self.0.as_ptr() as *const EVT_VARIANT).add(i) }
    }
    fn value(&self) -> Value {
        unsafe { decode(self.at(0)) }
    }
}

unsafe fn list<T: Copy>(p: *const T, n: u32, elem: Ty, f: impl Fn(T) -> Value) -> Value {
    let v = if p.is_null() { vec![] } else { std::slice::from_raw_parts(p, n as usize).iter().map(|x| f(*x)).collect() };
    Value::typed_array(elem, v)
}

fn wide(p: PCWSTR) -> Value {
    if p.is_null() { Value::Null } else { Value::string(String::from_utf16_lossy(unsafe { p.as_wide() })) }
}

fn guid(g: &windows::core::GUID) -> Value {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&g.data1.to_be_bytes());
    b[4..6].copy_from_slice(&g.data2.to_be_bytes());
    b[6..8].copy_from_slice(&g.data3.to_be_bytes());
    b[8..].copy_from_slice(&g.data4);
    Value::Guid(b)
}

fn time(t: u64) -> Value {
    Value::Date(DateTime::from_filetime(t as i64).to_local())
}

unsafe fn system_time(t: *const windows::Win32::Foundation::SYSTEMTIME) -> Value {
    if t.is_null() {
        return Value::Null;
    }
    let t = *t;
    match DateTime::ymd_hms(t.wYear as i64, t.wMonth as i64, t.wDay as i64, t.wHour as i64, t.wMinute as i64, t.wSecond as i64) {
        Some(d) => Value::Date(DateTime::new(d.ticks + t.wMilliseconds as i64 * (TICKS_SEC / 1000), Kind::Unspecified)),
        None => Value::Null,
    }
}

unsafe fn decode(v: &EVT_VARIANT) -> Value {
    let (a, n) = (&v.Anonymous, v.Count);
    if v.Type & EVT_VARIANT_TYPE_ARRAY != 0 {
        return match EVT_VARIANT_TYPE((v.Type & 0x7f) as i32) {
            EvtVarTypeString => list(a.StringArr as *const PWSTR, n, Ty::String, |s| wide(PCWSTR(s.0))),
            EvtVarTypeAnsiString => list(a.AnsiStringArr as *const windows::core::PSTR, n, Ty::String, |s| s.to_string().map_or(Value::Null, Value::string)),
            EvtVarTypeBoolean => list(a.BooleanArr as *const windows::core::BOOL, n, Ty::Bool, |b| Value::Bool(b.as_bool())),
            EvtVarTypeSByte => list(a.SByteArr as *const i8, n, Ty::SByte, Value::SByte),
            EvtVarTypeByte => list(a.ByteArr as *const u8, n, Ty::Byte, Value::Byte),
            EvtVarTypeInt16 => list(a.Int16Arr as *const i16, n, Ty::Short, Value::Short),
            EvtVarTypeUInt16 => list(a.UInt16Arr as *const u16, n, Ty::UShort, Value::UShort),
            EvtVarTypeInt32 | EvtVarTypeHexInt32 => list(a.Int32Arr as *const i32, n, Ty::Int, Value::Int),
            EvtVarTypeUInt32 => list(a.UInt32Arr as *const u32, n, Ty::UInt, Value::UInt),
            EvtVarTypeInt64 => list(a.Int64Arr as *const i64, n, Ty::Long, Value::Long),
            EvtVarTypeUInt64 | EvtVarTypeHexInt64 => list(a.UInt64Arr as *const u64, n, Ty::ULong, Value::ULong),
            EvtVarTypeSingle => list(a.SingleArr as *const f32, n, Ty::Single, Value::Single),
            EvtVarTypeDouble => list(a.DoubleArr as *const f64, n, Ty::Double, Value::Double),
            EvtVarTypeGuid => list(a.GuidArr as *const windows::core::GUID, n, Ty::Guid, |g| guid(&g)),
            EvtVarTypeFileTime => list(a.FileTimeArr as *const [u32; 2], n, Ty::DateTime, |t| time(t[0] as u64 | (t[1] as u64) << 32)),
            EvtVarTypeSysTime => list(a.SysTimeArr as *const windows::Win32::Foundation::SYSTEMTIME, n, Ty::DateTime, |t| system_time(&t)),
            EvtVarTypeSid => list(a.SidArr as *const windows::Win32::Security::PSID, n, Ty::Object, |s| Sid::from_ptr(s).map_or(Value::Null, Value::native)),
            _ => Value::Null,
        };
    }
    match EVT_VARIANT_TYPE(v.Type as i32) {
        EvtVarTypeString | EvtVarTypeEvtXml => wide(a.StringVal),
        EvtVarTypeAnsiString if !a.AnsiStringVal.is_null() => Value::string(String::from_utf8_lossy(a.AnsiStringVal.as_bytes()).into_owned()),
        EvtVarTypeSByte => Value::SByte(a.SByteVal),
        EvtVarTypeByte => Value::Byte(a.ByteVal),
        EvtVarTypeInt16 => Value::Short(a.Int16Val),
        EvtVarTypeUInt16 => Value::UShort(a.UInt16Val),
        EvtVarTypeInt32 | EvtVarTypeHexInt32 => Value::Int(a.Int32Val),
        EvtVarTypeUInt32 => Value::UInt(a.UInt32Val),
        EvtVarTypeInt64 => Value::Long(a.Int64Val),
        EvtVarTypeUInt64 | EvtVarTypeHexInt64 => Value::ULong(a.UInt64Val),
        EvtVarTypeSingle => Value::Single(a.SingleVal),
        EvtVarTypeDouble => Value::Double(a.DoubleVal),
        EvtVarTypeBoolean => Value::Bool(a.BooleanVal.as_bool()),
        EvtVarTypeBinary => list(a.BinaryVal as *const u8, n, Ty::Byte, Value::Byte),
        EvtVarTypeGuid => a.GuidVal.as_ref().map_or(Value::Guid([0; 16]), guid),
        EvtVarTypeSizeT => Value::Long(a.SizeTVal as i64),
        EvtVarTypeFileTime => time(a.FileTimeVal),
        EvtVarTypeSysTime => system_time(a.SysTimeVal),
        EvtVarTypeSid => Sid::from_ptr(a.SidVal).map_or(Value::Null, Value::native),
        EvtVarTypeEvtHandle => Value::Long(a.EvtHandleVal.0 as i64),
        _ => Value::Null,
    }
}

// ---- session ---------------------------------------------------------------------

/// Connection to the event log of a computer.
pub struct Session {
    h: Option<H>,
    pubs: RefCell<FxHashMap<Rc<str>, Option<Rc<H>>>>,
    /// Texts every provider shares.
    base: OnceCell<Option<H>>,
}

impl Session {
    pub fn open(computer: Option<&str>, login: Option<(&str, &str)>) -> windows::core::Result<Rc<Session>> {
        let mut h = None;
        if computer.is_some() || login.is_some() {
            let (domain, user) = match login {
                Some((u, _)) => match u.split_once('\\') {
                    Some((d, u)) => (Some(HSTRING::from(d)), Some(HSTRING::from(u))),
                    None => (None, Some(HSTRING::from(u))),
                },
                None => (None, None),
            };
            let (server, pass) = (HSTRING::from(computer.unwrap_or("localhost")), login.map(|l| HSTRING::from(l.1)));
            let p = |s: &Option<HSTRING>| PWSTR(s.as_ref().map_or(std::ptr::null_mut(), |s| s.as_ptr() as *mut u16));
            let l = EVT_RPC_LOGIN { Server: PWSTR(server.as_ptr() as *mut u16), User: p(&user), Domain: p(&domain), Password: p(&pass), Flags: 0 };
            h = Some(H(unsafe { EvtOpenSession(EvtRpcLogin, &l as *const _ as *const _, None, None)? }));
        }
        Ok(Rc::new(Session { h, pubs: Default::default(), base: OnceCell::new() }))
    }
    fn raw(&self) -> Option<EVT_HANDLE> {
        self.h.as_ref().map(|h| h.0)
    }
    /// Names from an enumeration of channels or providers.
    fn names(e: windows::core::Result<EVT_HANDLE>, next: impl Fn(EVT_HANDLE, Option<&mut [u16]>, *mut u32) -> windows::core::Result<()>) -> windows::core::Result<Vec<String>> {
        let e = H(e?);
        let (mut o, mut b) = (Vec::new(), vec![0u16; 512]);
        loop {
            let mut used = 0;
            match next(e.0, Some(&mut b), &mut used) {
                Ok(()) => o.push(String::from_utf16_lossy(&b[..(used as usize).saturating_sub(1)])),
                Err(x) if code(&x) == 122 => b.resize(used as usize + 1, 0),
                Err(x) if code(&x) == 259 => return Ok(o),
                Err(x) => return Err(x),
            }
        }
    }
    pub fn logs(&self) -> windows::core::Result<Vec<String>> {
        unsafe { Self::names(EvtOpenChannelEnum(self.raw(), 0), |h, b, u| EvtNextChannelPath(h, b, u)) }
    }
    pub fn providers(&self) -> windows::core::Result<Vec<String>> {
        unsafe { Self::names(EvtOpenPublisherEnum(self.raw(), 0), |h, b, u| EvtNextPublisherId(h, b, u)) }
    }
    pub fn provider(self: &Rc<Self>, name: &str) -> windows::core::Result<Provider> {
        let h = unsafe { EvtOpenPublisherMetadata(self.raw(), &HSTRING::from(name), PCWSTR::null(), 0, 0)? };
        Ok(Provider { name: name.into(), h: Rc::new(H(h)), sess: self.clone(), parts: Default::default(), links: OnceCell::new(), events: OnceCell::new() })
    }
    /// Metadata that formats the records of a provider.
    fn publisher(&self, name: &Rc<str>) -> Option<Rc<H>> {
        if let Some(p) = self.pubs.borrow().get(name) {
            return p.clone();
        }
        let h = unsafe { EvtOpenPublisherMetadata(self.raw(), &HSTRING::from(&**name), PCWSTR::null(), 0, 0) }.ok().map(|h| Rc::new(H(h)));
        self.pubs.borrow_mut().insert(name.clone(), h.clone());
        h
    }
    fn base(&self) -> Option<&H> {
        self.base.get_or_init(|| unsafe { EvtOpenPublisherMetadata(None, PCWSTR::null(), PCWSTR::null(), 0, 0) }.ok().map(H)).as_ref()
    }
    /// Runs a query. `path` is missing for a structured query.
    pub fn query(self: &Rc<Self>, path: Option<&str>, q: &str, flags: u32) -> windows::core::Result<Reader> {
        let (p, q) = (path.map(HSTRING::from), HSTRING::from(q));
        let p = p.as_ref().map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
        let h = H(unsafe { EvtQuery(self.raw(), p, &q, flags)? });
        let ctx = H(unsafe { EvtCreateRenderContext(None, EvtRenderContextSystem.0)? });
        Ok(Reader { h, ctx, sess: self.clone(), next: Vec::new(), buf: vec![0; 256] })
    }
}

/// Text of a message; `None` when the provider has none.
fn format(p: Option<EVT_HANDLE>, ev: Option<EVT_HANDLE>, id: u32, flags: EVT_FORMAT_MESSAGE_FLAGS) -> Option<Vec<u16>> {
    let mut b = vec![0u16; 512];
    loop {
        let mut used = 0;
        let r = unsafe { EvtFormatMessage(p, ev, id, None, flags.0, Some(&mut b), &mut used) };
        match r.as_ref().map_err(code) {
            // Unresolved inserts still give a text.
            Ok(()) | Err(15029..=15031) => {
                b.truncate((used as usize).min(b.len()));
                while b.last() == Some(&0) {
                    b.pop();
                }
                return Some(b);
            }
            Err(122) => b.resize(used as usize + 1, 0),
            Err(_) => return None,
        }
    }
}

fn message_text(p: &H, id: u32) -> Value {
    if id == ALL {
        return Value::Null;
    }
    format(Some(p.0), None, id, EvtFormatMessageId).map_or(Value::Null, |t| Value::string(String::from_utf16_lossy(&t)))
}

// ---- records ---------------------------------------------------------------------

/// Results of a query.
pub struct Reader {
    h: H,
    ctx: H,
    sess: Rc<Session>,
    next: Vec<H>,
    buf: Vec<u64>,
}

impl Reader {
    /// The next record, or `None` at the end. `want` limits what is read ahead.
    pub fn read(&mut self, want: usize) -> windows::core::Result<Option<Record>> {
        if self.next.is_empty() {
            let mut b = [0isize; 64];
            let mut n = 0;
            match unsafe { EvtNext(self.h.0, &mut b[..want.clamp(1, 64)], ALL, 0, &mut n) } {
                Ok(()) => self.next = b[..n as usize].iter().rev().map(|h| H(EVT_HANDLE(*h))).collect(),
                Err(e) if code(&e) == 259 => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let Some(h) = self.next.pop() else { return Ok(None) };
        loop {
            let (mut used, mut n) = (0, 0);
            match unsafe { EvtRender(Some(self.ctx.0), h.0, EvtRenderEventValues.0, (self.buf.len() * 8) as u32, Some(self.buf.as_mut_ptr() as *mut _), &mut used, &mut n) } {
                Ok(()) => break,
                Err(e) if code(&e) == 122 => self.buf.resize(used as usize / 8 + 1, 0),
                Err(e) => return Err(e),
            }
        }
        let v = |i: EVT_SYSTEM_PROPERTY_ID| unsafe { decode(&*(self.buf.as_ptr() as *const EVT_VARIANT).add(i.0 as usize)) };
        let int = |i| v(i).as_i64();
        let nint = |i| int(i).map_or(Value::Null, |n| Value::Int(n as i32));
        let name = v(EvtSystemProviderName);
        let sys = [
            Value::Int(int(EvtSystemEventID).unwrap_or(0) as i32),
            v(EvtSystemVersion),
            nint(EvtSystemQualifiers),
            v(EvtSystemLevel),
            nint(EvtSystemTask),
            int(EvtSystemOpcode).map_or(Value::Null, |n| Value::Short(n as i16)),
            match v(EvtSystemKeywords) {
                Value::ULong(k) => Value::Long(k as i64),
                v => v,
            },
            match v(EvtSystemEventRecordId) {
                Value::ULong(k) => Value::Long(k as i64),
                v => v,
            },
            name.clone(),
            v(EvtSystemProviderGuid),
            v(EvtSystemChannel),
            nint(EvtSystemProcessID),
            nint(EvtSystemThreadID),
            v(EvtSystemComputer),
            v(EvtSystemUserID),
            v(EvtSystemTimeCreated),
            v(EvtSystemActivityID),
            v(EvtSystemRelatedActivityID),
        ];
        let sys = sys.map(|x| match (&x, unsafe { (*(self.buf.as_ptr() as *const EVT_VARIANT).add(EvtSystemProviderGuid.0 as usize)).Type }) {
            // A provider without an identifier has none.
            (Value::Guid(g), 0) if *g == [0; 16] => Value::Null,
            _ => x,
        });
        Ok(Some(Record { h, sys, provider: name.to_str(), sess: self.sess.clone(), message: OnceCell::new(), names: Default::default() }))
    }
}

/// `EventLogRecord`. Texts are looked up when a script asks for them.
pub struct Record {
    h: H,
    sys: [Value; 18],
    provider: Rc<str>,
    sess: Rc<Session>,
    message: OnceCell<Value>,
    names: [OnceCell<Value>; 4],
}

const RECORD: &[(&str, &str)] = &[
    ("Id", "int"),
    ("Version", "System.Nullable[byte]"),
    ("Qualifiers", "System.Nullable[int]"),
    ("Level", "System.Nullable[byte]"),
    ("Task", "System.Nullable[int]"),
    ("Opcode", "System.Nullable[short]"),
    ("Keywords", "System.Nullable[long]"),
    ("RecordId", "System.Nullable[long]"),
    ("ProviderName", "string"),
    ("ProviderId", "System.Nullable[guid]"),
    ("LogName", "string"),
    ("ProcessId", "System.Nullable[int]"),
    ("ThreadId", "System.Nullable[int]"),
    ("MachineName", "string"),
    ("UserId", "System.Security.Principal.SecurityIdentifier"),
    ("TimeCreated", "System.Nullable[datetime]"),
    ("ActivityId", "System.Nullable[guid]"),
    ("RelatedActivityId", "System.Nullable[guid]"),
    ("ContainerLog", "string"),
    ("MatchedQueryIds", "System.Collections.Generic.IEnumerable[int]"),
    ("Bookmark", "System.Diagnostics.Eventing.Reader.EventBookmark"),
    ("LevelDisplayName", "string"),
    ("OpcodeDisplayName", "string"),
    ("TaskDisplayName", "string"),
    ("KeywordsDisplayNames", "System.Collections.Generic.IEnumerable[string]"),
    ("Properties", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventProperty]"),
];

impl Record {
    fn text(&self, f: EVT_FORMAT_MESSAGE_FLAGS) -> Option<Vec<u16>> {
        let p = self.sess.publisher(&self.provider)?;
        format(Some(p.0), Some(self.h.0), 0, f)
    }
    pub fn message(&self) -> Value {
        self.message.get_or_init(|| self.text(EvtFormatMessageEvent).map_or(Value::Null, |t| Value::string(String::from_utf16_lossy(&t)))).clone()
    }
    fn name(&self, i: usize, f: EVT_FORMAT_MESSAGE_FLAGS) -> Value {
        self.names[i].get_or_init(|| self.text(f).map_or(Value::Null, |t| Value::string(String::from_utf16_lossy(&t)))).clone()
    }
    fn info(&self, id: EVT_EVENT_PROPERTY_ID) -> Value {
        Buf::fill(|n, b, u| unsafe { EvtGetEventInfo(self.h.0, id, n, b, u) }).map_or(Value::Null, |b| b.value())
    }
    /// Text form of the event or of a bookmark at it.
    fn render(h: EVT_HANDLE, flags: EVT_RENDER_FLAGS) -> windows::core::Result<String> {
        let mut b = vec![0u16; 2048];
        loop {
            let (mut used, mut n) = (0, 0);
            match unsafe { EvtRender(None, h, flags.0, (b.len() * 2) as u32, Some(b.as_mut_ptr() as *mut _), &mut used, &mut n) } {
                Ok(()) => return Ok(String::from_utf16_lossy(&b[..(used as usize / 2).saturating_sub(1)])),
                Err(e) if code(&e) == 122 => b.resize(used as usize / 2 + 1, 0),
                Err(e) => return Err(e),
            }
        }
    }
    fn bookmark(&self) -> Value {
        let text = unsafe { EvtCreateBookmark(PCWSTR::null()) }.and_then(|b| {
            let b = H(b);
            unsafe { EvtUpdateBookmark(b.0, self.h.0)? };
            Self::render(b.0, EvtRenderBookmark)
        });
        text.map_or(Value::Null, |t| obj(&format!("{READER}EventBookmark"), [("BookmarkXml", Value::string(t))]))
    }
    /// Values of the event's own data.
    fn values(&self) -> windows::core::Result<Vec<Value>> {
        let ctx = H(unsafe { EvtCreateRenderContext(None, EvtRenderContextUser.0)? });
        let mut b = vec![0u64; 256];
        loop {
            let (mut used, mut n) = (0, 0);
            match unsafe { EvtRender(Some(ctx.0), self.h.0, EvtRenderEventValues.0, (b.len() * 8) as u32, Some(b.as_mut_ptr() as *mut _), &mut used, &mut n) } {
                Ok(()) => return Ok((0..n as usize).map(|i| unsafe { decode(&*(b.as_ptr() as *const EVT_VARIANT).add(i)) }).collect()),
                Err(e) if code(&e) == 122 => b.resize(used as usize / 8 + 1, 0),
                Err(e) => return Err(e),
            }
        }
    }
}

const RECORD_METHODS: &[(&str, &str)] = &[
    ("Dispose", "void Dispose(), void IDisposable.Dispose()"),
    ("Equals", "bool Equals(System.Object obj)"),
    ("FormatDescription", "string FormatDescription(), string FormatDescription(System.Collections.Generic.IEnumerable[System.Object] values)"),
    ("GetHashCode", "int GetHashCode()"),
    ("GetPropertyValues", "System.Collections.Generic.IList[System.Object] GetPropertyValues(System.Diagnostics.Eventing.Reader.EventLogPropertySelector propertySelector)"),
    ("GetType", "type GetType()"),
    ("ToString", "string ToString()"),
    ("ToXml", "string ToXml()"),
];

/// Definitions for Get-Member from tables of properties and methods.
fn defs(props: &[(&str, &str)], writable: &[&str], methods: &[(&str, &str)]) -> Vec<(String, &'static str, String)> {
    let mut o: Vec<_> = methods.iter().map(|(n, d)| (n.to_string(), "Method", d.to_string())).collect();
    o.extend(props.iter().map(|(n, t)| (n.to_string(), "Property", format!("{t} {n} {{get;{}}}", if writable.contains(n) { "set;" } else { "" }))));
    o
}

impl NativeObj for Record {
    fn type_name(&self) -> Rc<str> {
        format!("{READER}EventLogRecord").into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), format!("{READER}EventRecord").into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        std::iter::once("Message").chain(RECORD.iter().map(|p| p.0)).map(Rc::from).collect()
    }
    fn notes(&self) -> &'static [&'static str] {
        &["Message"]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "FormatDescription", "ToXml"]
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        Some(defs(RECORD, &[], RECORD_METHODS))
    }
    fn get(&self, n: &str) -> Option<Value> {
        if n.eq_ignore_ascii_case("Message") {
            return Some(self.message());
        }
        let i = RECORD.iter().position(|p| p.0.eq_ignore_ascii_case(n))?;
        if let Some(v) = self.sys.get(i) {
            return Some(v.clone());
        }
        Some(match RECORD[i].0 {
            "ContainerLog" => self.info(EvtEventPath),
            "MatchedQueryIds" => match self.info(EvtEventQueryIDs) {
                Value::Null => Value::typed_array(Ty::UInt, vec![]),
                v => v,
            },
            "Bookmark" => self.bookmark(),
            "LevelDisplayName" => self.name(0, EvtFormatMessageLevel),
            "OpcodeDisplayName" => self.name(1, EvtFormatMessageOpcode),
            "TaskDisplayName" => self.name(2, EvtFormatMessageTask),
            "KeywordsDisplayNames" => {
                let t = self.names[3].get_or_init(|| {
                    let t = self.text(EvtFormatMessageKeyword).unwrap_or_default();
                    Value::typed_array(Ty::String, t.split(|c| *c == 0).filter(|w| !w.is_empty()).map(|w| Value::string(String::from_utf16_lossy(w))).collect())
                });
                t.clone()
            }
            _ => {
                let ty = format!("{READER}EventProperty");
                let v = self.values().unwrap_or_default().into_iter().map(|v| obj(&ty, [("Value", v)])).collect();
                Value::list(ArrKind::List, Ty::Named(ty.as_str().into()), v)
            }
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("toxml", []) => Some(Self::render(self.h.0, EvtRenderEventXml).map(Value::string).or_else(ended)),
            ("formatdescription", []) => Some(Ok(self.message())),
            ("dispose", []) => Some(Ok(Value::Empty)),
            _ => None,
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- channels --------------------------------------------------------------------

/// `EventLogConfiguration`, with the state of the log when a command adds it.
pub struct Channel {
    h: H,
    name: Rc<str>,
    pub state: Option<[Value; 6]>,
}

const CHANNEL: &[(&str, &str, EVT_CHANNEL_CONFIG_PROPERTY_ID)] = &[
    ("LogName", "string", EVT_CHANNEL_CONFIG_PROPERTY_ID(-1)),
    ("LogType", "System.Diagnostics.Eventing.Reader.EventLogType", EvtChannelConfigType),
    ("LogIsolation", "System.Diagnostics.Eventing.Reader.EventLogIsolation", EvtChannelConfigIsolation),
    ("IsEnabled", "bool", EvtChannelConfigEnabled),
    ("IsClassicLog", "bool", EvtChannelConfigClassicEventlog),
    ("SecurityDescriptor", "string", EvtChannelConfigAccess),
    ("LogFilePath", "string", EvtChannelLoggingConfigLogFilePath),
    ("MaximumSizeInBytes", "long", EvtChannelLoggingConfigMaxSize),
    ("LogMode", "System.Diagnostics.Eventing.Reader.EventLogMode", EvtChannelLoggingConfigRetention),
    ("OwningProviderName", "string", EvtChannelConfigOwningPublisher),
    ("ProviderNames", "System.Collections.Generic.IEnumerable[string]", EvtChannelPublisherList),
    ("ProviderLevel", "System.Nullable[int]", EvtChannelPublishingConfigLevel),
    ("ProviderKeywords", "System.Nullable[long]", EvtChannelPublishingConfigKeywords),
    ("ProviderBufferSize", "System.Nullable[int]", EvtChannelPublishingConfigBufferSize),
    ("ProviderMinimumNumberOfBuffers", "System.Nullable[int]", EvtChannelPublishingConfigMinBuffers),
    ("ProviderMaximumNumberOfBuffers", "System.Nullable[int]", EvtChannelPublishingConfigMaxBuffers),
    ("ProviderLatency", "System.Nullable[int]", EvtChannelPublishingConfigLatency),
    ("ProviderControlGuid", "System.Nullable[guid]", EvtChannelPublishingConfigControlGuid),
];
const STATE: [&str; 6] = ["FileSize", "IsLogFull", "LastAccessTime", "LastWriteTime", "OldestRecordNumber", "RecordCount"];
const WRITABLE: &[&str] = &["IsEnabled", "LogFilePath", "LogMode", "MaximumSizeInBytes", "ProviderKeywords", "ProviderLevel", "SecurityDescriptor"];

impl Channel {
    pub fn open(s: &Rc<Session>, name: &str) -> windows::core::Result<Channel> {
        Ok(Channel { h: H(unsafe { EvtOpenChannelConfig(s.raw(), &HSTRING::from(name), 0)? }), name: name.into(), state: None })
    }
    fn prop(&self, id: EVT_CHANNEL_CONFIG_PROPERTY_ID) -> Value {
        Buf::fill(|n, b, u| unsafe { EvtGetChannelConfigProperty(self.h.0, id, 0, n, b, u) }).map_or(Value::Null, |b| b.value())
    }
    /// Analytic and debug logs can only be read from the oldest record on.
    pub fn direct(&self) -> bool {
        matches!(self.prop(EvtChannelConfigType).as_i64(), Some(2 | 3))
    }
    /// Reads size, times and counts of the log.
    pub fn read_state(&mut self, s: &Rc<Session>) -> windows::core::Result<()> {
        let l = H(unsafe { EvtOpenLog(s.raw(), &HSTRING::from(&*self.name), EvtOpenChannelPath.0)? });
        let get = |id| {
            Buf::fill(|n, b, u| unsafe { EvtGetLogInfo(l.0, id, n, b, u) }).map(|b| match b.value() {
                Value::ULong(n) => Value::Long(n as i64),
                v => v,
            })
        };
        self.state = Some([get(EvtLogFileSize)?, get(EvtLogFull)?, get(EvtLogLastAccessTime)?, get(EvtLogLastWriteTime)?, get(EvtLogOldestRecordNumber)?, get(EvtLogNumberOfLogRecords)?]);
        Ok(())
    }
    fn assign(&self, id: EVT_CHANNEL_CONFIG_PROPERTY_ID, v: EVT_VARIANT) -> R<()> {
        unsafe { EvtSetChannelConfigProperty(self.h.0, id, 0, &v) }.or_else(ended)
    }
}

fn enum_text(ty: &str, n: i64) -> Value {
    enum_int(&format!("{READER}{ty}"), n)
}

impl NativeObj for Channel {
    fn type_name(&self) -> Rc<str> {
        format!("{READER}EventLogConfiguration").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let s: &[_] = if self.state.is_some() { &STATE } else { &[] };
        s.iter().copied().chain(CHANNEL.iter().map(|p| p.0)).map(Rc::from).collect()
    }
    fn notes(&self) -> &'static [&'static str] {
        &STATE
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "SaveChanges"]
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let p: Vec<(&str, &str)> = CHANNEL.iter().map(|p| (p.0, p.1)).collect();
        let m = [
            ("Dispose", "void Dispose(), void IDisposable.Dispose()"),
            ("Equals", "bool Equals(System.Object obj)"),
            ("GetHashCode", "int GetHashCode()"),
            ("GetType", "type GetType()"),
            ("SaveChanges", "void SaveChanges()"),
            ("ToString", "string ToString()"),
        ];
        Some(defs(&p, WRITABLE, &m))
    }
    fn get(&self, n: &str) -> Option<Value> {
        if let (Some(s), Some(i)) = (&self.state, STATE.iter().position(|p| p.eq_ignore_ascii_case(n))) {
            return Some(s[i].clone());
        }
        let p = CHANNEL.iter().find(|p| p.0.eq_ignore_ascii_case(n))?;
        let v = if p.2 .0 < 0 { Value::Str(self.name.clone()) } else { self.prop(p.2) };
        let n = v.as_i64();
        Some(match p.0 {
            "LogType" => enum_text("EventLogType", n?),
            "LogIsolation" => enum_text("EventLogIsolation", n?),
            "LogMode" => {
                // Without retention the log is circular; with it, a full log is
                // archived or stays as it is.
                let kept = v.truthy();
                enum_text("EventLogMode", if !kept { 0 } else if self.prop(EvtChannelLoggingConfigAutoBackup).truthy() { 1 } else { 2 })
            }
            "ProviderNames" if v.is_null() => Value::typed_array(Ty::String, vec![]),
            "MaximumSizeInBytes" | "ProviderKeywords" => n.or(match v {
                Value::ULong(u) => Some(u as i64),
                _ => None,
            })
            .map_or(Value::Null, Value::Long),
            "ProviderLevel" | "ProviderBufferSize" | "ProviderMinimumNumberOfBuffers" | "ProviderMaximumNumberOfBuffers" | "ProviderLatency" => n.map_or(Value::Null, |n| Value::Int(n as i32)),
            _ => v,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let p = CHANNEL.iter().find(|p| p.0.eq_ignore_ascii_case(n) && WRITABLE.contains(&p.0))?;
        let mut x = EVT_VARIANT { Count: 0, ..Default::default() };
        let text;
        Some(match p.0 {
            "IsEnabled" => {
                (x.Type, x.Anonymous.BooleanVal) = (EvtVarTypeBoolean.0 as u32, v.truthy().into());
                self.assign(p.2, x)
            }
            "LogFilePath" | "SecurityDescriptor" => {
                text = HSTRING::from(&*v.to_str());
                (x.Type, x.Anonymous.StringVal) = (EvtVarTypeString.0 as u32, PCWSTR(text.as_ptr()));
                self.assign(p.2, x)
            }
            "LogMode" => {
                let mode = match v {
                    Value::Str(s) => enum_value(&format!("{READER}EventLogMode"), s).as_i64(),
                    v => v.as_i64(),
                };
                let Some(m) = mode else { return Some(no_overload("LogMode", 1)) };
                x.Type = EvtVarTypeBoolean.0 as u32;
                x.Anonymous.BooleanVal = (m != 0).into();
                let r = self.assign(EvtChannelLoggingConfigRetention, x);
                x.Anonymous.BooleanVal = (m == 1).into();
                r.and_then(|_| self.assign(EvtChannelLoggingConfigAutoBackup, x))
            }
            _ => {
                let Some(n) = v.as_i64().or_else(|| v.to_string_lossy().trim().parse().ok()) else { return Some(no_overload(p.0, 1)) };
                if p.0 == "ProviderLevel" {
                    (x.Type, x.Anonymous.UInt32Val) = (EvtVarTypeUInt32.0 as u32, n as u32);
                } else {
                    (x.Type, x.Anonymous.UInt64Val) = (EvtVarTypeUInt64.0 as u32, n as u64);
                }
                self.assign(p.2, x)
            }
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("savechanges", []) => Some(unsafe { EvtSaveChannelConfig(self.h.0, 0) }.map(|_| Value::Empty).or_else(ended)),
            ("dispose", []) => Some(Ok(Value::Empty)),
            _ => None,
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- providers -------------------------------------------------------------------

/// `ProviderMetadata`
pub struct Provider {
    pub name: Rc<str>,
    h: Rc<H>,
    sess: Rc<Session>,
    /// Levels, opcodes, keywords and tasks.
    parts: [OnceCell<Vec<Part>>; 4],
    links: OnceCell<Vec<(u32, Value)>>,
    /// Missing when the provider has no manifest.
    events: OnceCell<Option<Vec<Value>>>,
}

#[derive(Clone)]
struct Part {
    name: Value,
    value: i64,
    obj: Value,
}

/// Array of the metadata, then name, value and message of its elements.
type PartIds = (EVT_PUBLISHER_METADATA_PROPERTY_ID, [EVT_PUBLISHER_METADATA_PROPERTY_ID; 3], &'static str);
const PARTS: [PartIds; 4] = [
    (EvtPublisherMetadataLevels, [EvtPublisherMetadataLevelName, EvtPublisherMetadataLevelValue, EvtPublisherMetadataLevelMessageID], "EventLevel"),
    (EvtPublisherMetadataOpcodes, [EvtPublisherMetadataOpcodeName, EvtPublisherMetadataOpcodeValue, EvtPublisherMetadataOpcodeMessageID], "EventOpcode"),
    (EvtPublisherMetadataKeywords, [EvtPublisherMetadataKeywordName, EvtPublisherMetadataKeywordValue, EvtPublisherMetadataKeywordMessageID], "EventKeyword"),
    (EvtPublisherMetadataTasks, [EvtPublisherMetadataTaskName, EvtPublisherMetadataTaskValue, EvtPublisherMetadataTaskMessageID], "EventTask"),
];
const LEVEL: usize = 0;
const OPCODE: usize = 1;
const KEYWORD: usize = 2;
const TASK: usize = 3;

const PROVIDER: &[(&str, &str)] = &[
    ("Name", "string"),
    ("Id", "guid"),
    ("MessageFilePath", "string"),
    ("ResourceFilePath", "string"),
    ("ParameterFilePath", "string"),
    ("HelpLink", "uri"),
    ("DisplayName", "string"),
    ("LogLinks", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventLogLink]"),
    ("Levels", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventLevel]"),
    ("Opcodes", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventOpcode]"),
    ("Keywords", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventKeyword]"),
    ("Tasks", "System.Collections.Generic.IList[System.Diagnostics.Eventing.Reader.EventTask]"),
    ("Events", "System.Collections.Generic.IEnumerable[System.Diagnostics.Eventing.Reader.EventMetadata]"),
];

fn metadata(h: &H, id: EVT_PUBLISHER_METADATA_PROPERTY_ID) -> Value {
    Buf::fill(|n, b, u| unsafe { EvtGetPublisherMetadataProperty(h.0, id, 0, n, b, u) }).map_or(Value::Null, |b| b.value())
}

/// Rows of an array in the metadata with the wanted columns.
fn rows<const N: usize>(h: &H, id: EVT_PUBLISHER_METADATA_PROPERTY_ID, cols: [EVT_PUBLISHER_METADATA_PROPERTY_ID; N]) -> Vec<[Value; N]> {
    let Some(a) = metadata(h, id).as_i64() else { return vec![] };
    let a = H(EVT_HANDLE(a as isize));
    let mut n = 0;
    if unsafe { EvtGetObjectArraySize(a.0 .0, &mut n) }.is_err() {
        return vec![];
    }
    let cell = |i, c: EVT_PUBLISHER_METADATA_PROPERTY_ID| Buf::fill(|n, b, u| unsafe { EvtGetObjectArrayProperty(a.0 .0, c.0 as u32, i, 0, n, b, u) }).map_or(Value::Null, |b| b.value());
    (0..n).map(|i| cols.map(|c| cell(i, c))).collect()
}

fn part(kind: usize, name: Value, value: i64, text: Value, guid: Value) -> Part {
    let ty = format!("{READER}{}", PARTS[kind].2);
    let v = if kind == KEYWORD { Value::Long(value) } else { Value::Int(value as i32) };
    let o = if kind == TASK {
        obj(&ty, [("Name", name.clone()), ("Value", v), ("DisplayName", text), ("EventGuid", if guid.is_null() { Value::Guid([0; 16]) } else { guid })])
    } else {
        obj(&ty, [("Name", name.clone()), ("Value", v), ("DisplayName", text)])
    };
    Part { name, value, obj: o }
}

fn number(v: &Value) -> i64 {
    match v {
        Value::ULong(n) => *n as i64,
        v => v.as_i64().unwrap_or(0),
    }
}

/// Levels, opcodes, keywords or tasks a provider declares.
fn read_parts(h: &H, kind: usize, base: Option<&[Part]>) -> Vec<Part> {
    let (array, [name, value, msg], _) = PARTS[kind];
    rows(h, array, [name, value, msg, EvtPublisherMetadataTaskEventGuid].map(|c| if kind != TASK && c == EvtPublisherMetadataTaskEventGuid { name } else { c }))
        .into_iter()
        .map(|[name, value, msg, guid]| {
            let mut value = number(&value);
            if kind == OPCODE {
                value >>= 16;
            }
            let id = number(&msg) as u32;
            let text = match base {
                // Names of the system itself come with their own texts.
                Some(b) if id == ALL => b.iter().find(|p| p.value == value && p.name.to_str() == name.to_str()).map_or(Value::Null, |p| display_name(&p.obj)),
                _ => message_text(h, id),
            };
            part(kind, name, value, text, if kind == TASK { guid } else { Value::Null })
        })
        .collect()
}

fn display_name(v: &Value) -> Value {
    match v {
        Value::Obj(o) => match o.members.borrow().get("DisplayName") {
            Some(Member::Prop(v) | Member::Note(v)) => v.clone(),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

impl Provider {
    fn parts(&self, kind: usize) -> &[Part] {
        self.parts[kind].get_or_init(|| {
            let base = self.sess.base().map(|b| read_parts(b, kind, None)).unwrap_or_default();
            read_parts(&self.h, kind, Some(&base))
        })
    }
    /// Logs the provider writes to, with their number in its manifest.
    fn links(&self) -> &[(u32, Value)] {
        self.links.get_or_init(|| {
            let ids = [EvtPublisherMetadataChannelReferencePath, EvtPublisherMetadataChannelReferenceID, EvtPublisherMetadataChannelReferenceFlags, EvtPublisherMetadataChannelReferenceMessageID];
            rows(&self.h, EvtPublisherMetadataChannelReferences, ids)
                .into_iter()
                .map(|[path, id, flags, msg]| {
                    let imported = number(&flags) == 1;
                    let mut text = message_text(&self.h, number(&msg) as u32);
                    if text.is_null() && imported {
                        let id = match path.to_str().to_ascii_lowercase().as_str() {
                            "application" => 256,
                            "security" => 257,
                            "system" => 258,
                            _ => ALL,
                        };
                        text = self.sess.base().map_or(Value::Null, |b| message_text(b, id));
                    }
                    (number(&id) as u32, obj(&format!("{READER}EventLogLink"), [("LogName", path), ("IsImported", Value::Bool(imported)), ("DisplayName", text)]))
                })
                .collect()
        })
    }
    pub fn log_names(&self) -> Vec<String> {
        self.links()
            .iter()
            .filter_map(|(_, l)| match l {
                Value::Obj(o) => match o.members.borrow().get("LogName") {
                    Some(Member::Prop(v) | Member::Note(v)) => Some(v.to_string_lossy()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }
    fn find(&self, kind: usize, value: i64) -> Value {
        match self.parts(kind).iter().find(|p| p.value == value) {
            Some(p) => p.obj.clone(),
            None => part(kind, Value::Null, value, Value::Null, Value::Null).obj,
        }
    }
    /// Events of the manifest.
    pub fn events(&self) -> Option<&[Value]> {
        let all = self.events.get_or_init(|| {
            let mut o = Vec::new();
            let e = H(unsafe { EvtOpenEventMetadataEnum(self.h.0, 0) }.ok()?);
            while let Ok(m) = unsafe { EvtNextEventMetadata(e.0, 0) } {
                let m = H(m);
                let get = |id| Buf::fill(|n, b, u| unsafe { EvtGetEventMetadataProperty(m.0, id, 0, n, b, u) }).map_or(Value::Null, |b| b.value());
                let num = |id| number(&get(id));
                let channel = num(EventMetadataEventChannel) as u32;
                let link = self.links().iter().find(|l| l.0 == channel).map_or_else(
                    || obj(&format!("{READER}EventLogLink"), [("LogName", Value::Null), ("IsImported", Value::Bool(false)), ("DisplayName", Value::Null)]),
                    |l| l.1.clone(),
                );
                let bits = num(EventMetadataEventKeyword) as u64;
                let keys = (0..64).rev().map(|b| 1u64 << b).filter(|b| bits & b != 0).map(|b| self.find(KEYWORD, b as i64)).collect();
                o.push(obj(
                    &format!("{READER}EventMetadata"),
                    [
                        ("Id", Value::Long(num(EventMetadataEventID))),
                        ("Version", Value::Byte(num(EventMetadataEventVersion) as u8)),
                        ("LogLink", link),
                        ("Level", self.find(LEVEL, num(EventMetadataEventLevel))),
                        ("Opcode", self.find(OPCODE, num(EventMetadataEventOpcode))),
                        ("Task", self.find(TASK, num(EventMetadataEventTask))),
                        ("Keywords", Value::list(ArrKind::List, Ty::Named(format!("{READER}EventKeyword").into()), keys)),
                        ("Template", get(EventMetadataEventTemplate)),
                        ("Description", message_text(&self.h, num(EventMetadataEventMessageID) as u32)),
                    ],
                ));
            }
            Some(o)
        });
        all.as_deref()
    }
    pub fn id(&self) -> Value {
        match metadata(&self.h, EvtPublisherMetadataPublisherGuid) {
            Value::Null => Value::Guid([0; 16]),
            v => v,
        }
    }
}

impl NativeObj for Provider {
    fn type_name(&self) -> Rc<str> {
        format!("{READER}ProviderMetadata").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        PROVIDER.iter().map(|p| Rc::from(p.0)).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose"]
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let m = [
            ("Dispose", "void Dispose(), void IDisposable.Dispose()"),
            ("Equals", "bool Equals(System.Object obj)"),
            ("GetHashCode", "int GetHashCode()"),
            ("GetType", "type GetType()"),
            ("ToString", "string ToString()"),
        ];
        Some(defs(PROVIDER, &[], &m))
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = PROVIDER.iter().find(|p| p.0.eq_ignore_ascii_case(n))?;
        let parts = |k: usize| Value::list(ArrKind::List, Ty::Named(format!("{READER}{}", PARTS[k].2).into()), self.parts(k).iter().map(|p| p.obj.clone()).collect());
        Some(match p.0 {
            "Name" => Value::Str(self.name.clone()),
            "Id" => self.id(),
            "MessageFilePath" => metadata(&self.h, EvtPublisherMetadataMessageFilePath),
            "ResourceFilePath" => metadata(&self.h, EvtPublisherMetadataResourceFilePath),
            "ParameterFilePath" => metadata(&self.h, EvtPublisherMetadataParameterFilePath),
            "HelpLink" => match metadata(&self.h, EvtPublisherMetadataHelpLink) {
                Value::Str(s) if !s.is_empty() => rsh_core::dotnet::parse_native("System.Uri", &s).unwrap_or(Value::Null),
                _ => Value::Null,
            },
            "DisplayName" => message_text(&self.h, number(&metadata(&self.h, EvtPublisherMetadataPublisherMessageID)) as u32),
            "LogLinks" => Value::list(ArrKind::List, Ty::Named(format!("{READER}EventLogLink").into()), self.links().iter().map(|l| l.1.clone()).collect()),
            "Levels" => parts(LEVEL),
            "Opcodes" => parts(OPCODE),
            "Keywords" => parts(KEYWORD),
            "Tasks" => parts(TASK),
            _ => self.events().map_or(Value::Null, |e| Value::list(ArrKind::List, Ty::Named(format!("{READER}EventMetadata").into()), e.to_vec())),
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        (n.eq_ignore_ascii_case("Dispose") && a.is_empty()).then(|| Ok(Value::Empty))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
