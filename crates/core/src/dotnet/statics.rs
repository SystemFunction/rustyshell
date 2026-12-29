//! Static members and constructors of host types.

use super::*;
use crate::culture::{current, invariant};
use crate::datetime::{self, DateTime, Kind, TICKS_DAY, TICKS_HOUR, TICKS_MIN, TICKS_SEC};
use crate::encoding::Enc;
use crate::error::{io, Exception};
use crate::members::{culture_arg, net_err, no_overload, set_ref};
use crate::num;
use crate::ops;
use crate::types::{enum_def, enum_value};
use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};

fn i32_or_long(v: i64) -> Value {
    Value::int(v)
}

// ---- properties -------------------------------------------------------------------

pub fn static_prop(sh: &mut Shell, t: &Rc<Ty>, n: &str) -> Option<R<Value>> {
    let l = n.to_ascii_lowercase();
    let full = t.full_name();
    let v = match (&**t, l.as_str()) {
        (Ty::Named(n), "get") if **n == *ACCELERATORS => accelerators_get(),
        (Ty::Named(n), "value") if &**n == "System.Management.Automation.Internal.AutomationNull" => Value::Empty,
        (Ty::Int, "maxvalue") => Value::Int(i32::MAX),
        (Ty::Int, "minvalue") => Value::Int(i32::MIN),
        (Ty::Long, "maxvalue") => Value::Long(i64::MAX),
        (Ty::Long, "minvalue") => Value::Long(i64::MIN),
        (Ty::UInt, "maxvalue") => Value::UInt(u32::MAX),
        (Ty::ULong, "maxvalue") => Value::ULong(u64::MAX),
        (Ty::Short, "maxvalue") => Value::Short(i16::MAX),
        (Ty::Short, "minvalue") => Value::Short(i16::MIN),
        (Ty::UShort, "maxvalue") => Value::UShort(u16::MAX),
        (Ty::Byte, "maxvalue") => Value::Byte(u8::MAX),
        (Ty::SByte, "maxvalue") => Value::SByte(i8::MAX),
        (Ty::SByte, "minvalue") => Value::SByte(i8::MIN),
        (Ty::UInt | Ty::ULong | Ty::UShort | Ty::Byte, "minvalue") => t.default_value(),
        (Ty::Char, "maxvalue") => Value::Char('\u{ffff}'),
        (Ty::Char, "minvalue") => Value::Char('\0'),
        (Ty::Double, "maxvalue") => Value::Double(f64::MAX),
        (Ty::Double, "minvalue") => Value::Double(f64::MIN),
        (Ty::Double, "nan") => Value::Double(f64::NAN),
        (Ty::Double, "positiveinfinity") => Value::Double(f64::INFINITY),
        (Ty::Double, "negativeinfinity") => Value::Double(f64::NEG_INFINITY),
        (Ty::Double, "epsilon") => Value::Double(5e-324),
        (Ty::Single, "maxvalue") => Value::Single(f32::MAX),
        (Ty::Single, "minvalue") => Value::Single(f32::MIN),
        (Ty::Single, "nan") => Value::Single(f32::NAN),
        (Ty::Single, "epsilon") => Value::Single(1e-45),
        (Ty::Single, "positiveinfinity") => Value::Single(f32::INFINITY),
        (Ty::Single, "negativeinfinity") => Value::Single(f32::NEG_INFINITY),
        (Ty::Decimal, "maxvalue") => Value::Decimal(rust_decimal::Decimal::MAX),
        (Ty::Decimal, "minvalue") => Value::Decimal(rust_decimal::Decimal::MIN),
        (Ty::Decimal | Ty::BigInt, "zero") => t.default_value(),
        (Ty::Decimal, "one") => Value::Decimal(1.into()),
        (Ty::BigInt, "one") => Value::Big(Rc::new(1.into())),
        (Ty::BigInt, "minusone") => Value::Big(Rc::new((-1).into())),
        (Ty::Bool, "truestring") => Value::str("True"),
        (Ty::Bool, "falsestring") => Value::str("False"),
        (Ty::String, "empty") => Value::str(""),
        (Ty::Guid, "empty") => Value::Guid([0; 16]),
        (Ty::DateTime, "now") => Value::Date(DateTime::now()),
        (Ty::DateTime, "utcnow") => Value::Date(DateTime::utc_now()),
        (Ty::DateTime, "today") => {
            let d = DateTime::now();
            Value::Date(DateTime::new(d.ticks - d.time_of_day(), d.kind))
        }
        (Ty::DateTime, "maxvalue") => Value::Date(DateTime::new(datetime::MAX_TICKS, Kind::Unspecified)),
        (Ty::DateTime, "minvalue") => Value::Date(DateTime::new(0, Kind::Unspecified)),
        (Ty::DateTime, "unixepoch") => Value::Date(DateTime::new(datetime::UNIX_EPOCH, Kind::Utc)),
        (Ty::TimeSpan, "zero") => Value::Span(0),
        (Ty::TimeSpan, "maxvalue") => Value::Span(i64::MAX),
        (Ty::TimeSpan, "minvalue") => Value::Span(i64::MIN),
        (Ty::TimeSpan, "ticksperday") => Value::Long(TICKS_DAY),
        (Ty::TimeSpan, "ticksperhour") => Value::Long(TICKS_HOUR),
        (Ty::TimeSpan, "ticksperminute") => Value::Long(TICKS_MIN),
        (Ty::TimeSpan, "tickspersecond") => Value::Long(TICKS_SEC),
        (Ty::TimeSpan, "tickspermillisecond") => Value::Long(10_000),
        (Ty::Type, "emptytypes") => Value::typed_array(Ty::Type, vec![]),
        _ => match (full.as_str(), l.as_str()) {
            ("System.Math", "pi") => Value::Double(std::f64::consts::PI),
            ("System.Math", "e") => Value::Double(std::f64::consts::E),
            ("System.Math", "tau") => Value::Double(std::f64::consts::TAU),
            ("System.MathF", "pi") => Value::Single(std::f32::consts::PI),
            ("System.MathF", "e") => Value::Single(std::f32::consts::E),
            ("System.IO.Path", "directoryseparatorchar") => Value::Char(std::path::MAIN_SEPARATOR),
            ("System.IO.Path", "altdirectoryseparatorchar") => Value::Char('/'),
            ("System.IO.Path", "pathseparator") => Value::Char(if cfg!(windows) { ';' } else { ':' }),
            ("System.IO.Path", "volumeseparatorchar") => Value::Char(if cfg!(windows) { ':' } else { '/' }),
            ("System.IntPtr" | "System.UIntPtr", "zero") => Value::Long(0),
            ("System.IntPtr" | "System.UIntPtr", "size") => Value::Int(std::mem::size_of::<usize>() as i32),
            ("System.DBNull", "value") => obj("System.DBNull", [("ToString", Value::str(""))]),
            ("System.BitConverter", "islittleendian") => Value::Bool(cfg!(target_endian = "little")),
            ("System.Text.Encoding", n) => {
                let e = match n {
                    "utf8" => Enc::Utf8Bom,
                    "default" => Enc::Utf8,
                    "unicode" => Enc::Utf16Le,
                    "bigendianunicode" => Enc::Utf16Be,
                    "utf32" => Enc::Utf32Le,
                    "ascii" => Enc::Ascii,
                    "latin1" => Enc::Latin1,
                    _ => return None,
                };
                Value::native(EncodingObj(e))
            }
            ("System.Globalization.CultureInfo", "currentculture") => Value::native(CultureObj(current())),
            ("System.Globalization.CultureInfo", "currentuiculture" | "installeduiculture") => Value::native(CultureObj(crate::culture::ui())),
            ("System.Globalization.CultureInfo", "invariantculture") => Value::native(CultureObj(invariant())),
            ("System.Globalization.NumberFormatInfo", "invariantinfo" | "currentinfo") => return Value::native(CultureObj(if l == "currentinfo" { current() } else { invariant() })).as_native::<CultureObj>().and_then(|c| c.get("NumberFormat")).map(Ok),
            ("System.Globalization.DateTimeFormatInfo", "invariantinfo" | "currentinfo") => return CultureObj(if l == "currentinfo" { current() } else { invariant() }).get("DateTimeFormat").map(Ok),
            ("System.Diagnostics.Stopwatch", "frequency") => Value::Long(10_000_000),
            ("System.Diagnostics.Stopwatch", "ishighresolution") => Value::Bool(true),
            ("System.StringComparer", _) => obj("System.StringComparer", [("Name", Value::str(&l))]),
            ("System.Net.IPAddress", "loopback") => Value::native(IpObj([127, 0, 0, 1].into())),
            ("System.Net.IPAddress", "any" | "none" | "broadcast") => Value::native(IpObj(if l == "any" { [0, 0, 0, 0].into() } else { [255, 255, 255, 255].into() })),
            ("System.Net.IPAddress", "ipv6loopback") => Value::native(IpObj(std::net::Ipv6Addr::LOCALHOST.into())),
            ("System.Net.IPAddress", "ipv6any") => Value::native(IpObj(std::net::Ipv6Addr::UNSPECIFIED.into())),
            ("System.DateTimeOffset", "now") => Value::native(DateOffset::from_date(&DateTime::now())),
            ("System.DateTimeOffset", "utcnow") => Value::native(DateOffset::from_date(&DateTime::utc_now())),
            ("System.DateTimeOffset", "unixepoch") => Value::native(DateOffset { ticks: datetime::UNIX_EPOCH, offset: 0 }),
            ("System.TimeZoneInfo", "local") => time_zone(None).unwrap_or(Value::Null),
            ("System.TimeZoneInfo", "utc") => time_zone(Some("UTC")).unwrap_or(Value::Null),
            ("System.Random", "shared") => Value::native(RandomObj(RefCell::new(Rng::System))),
            ("System.Threading.Thread", "currentthread") => Value::native(super::text::ThreadObj),
            ("System.AppContext" | "System.AppDomain", "basedirectory") => Value::string(exe_dir()),
            ("System.AppDomain", "currentdomain") => obj("System.AppDomain", [("FriendlyName", Value::str("rustyshell")), ("BaseDirectory", Value::string(exe_dir())), ("Id", Value::Int(1))]),
            ("System.Net.ServicePointManager", p) => match sh.ext.get::<ServicePoint>("net.servicepoint").0.borrow().get(p) {
                Some(v) => v.clone(),
                None => match p {
                    "securityprotocol" => enum_value("System.Net.SecurityProtocolType", "SystemDefault"),
                    "defaultconnectionlimit" => Value::Int(2),
                    "maxservicepoints" => Value::Int(0),
                    "maxservicepointidletime" => Value::Int(100_000),
                    "dnsrefreshtimeout" => Value::Int(120_000),
                    "expect100continue" | "usenaglealgorithm" => Value::Bool(true),
                    "checkcertificaterevocationlist" | "enablednsroundrobin" | "reuseport" => Value::Bool(false),
                    "servercertificatevalidationcallback" => Value::Null,
                    _ => return None,
                },
            },
            ("System.Runtime.InteropServices.RuntimeInformation", p) => match p {
                "frameworkdescription" => Value::string(format!("RustyShell {}", crate::VERSION)),
                "osdescription" => Value::string(os_version_string()),
                "osarchitecture" | "processarchitecture" => enum_value("System.Runtime.InteropServices.Architecture", if cfg!(target_arch = "aarch64") { "Arm64" } else { "X64" }),
                "runtimeidentifier" => Value::str("win-x64"),
                _ => return None,
            },
            ("System.Runtime.InteropServices.OSPlatform", p @ ("windows" | "linux" | "osx")) => Value::str(p.to_uppercase()),
            ("System.Environment", _) => return env_prop(sh, &l).map(Ok),
            ("System.Console", _) => return console_prop(sh, &l),
            _ => return None,
        },
    };
    Some(Ok(v))
}

fn exe_dir() -> String {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| format!("{}\\", d.display()))).unwrap_or_default()
}

/// Settings of `[System.Net.ServicePointManager]` made by scripts.
#[derive(Default)]
pub struct ServicePoint(pub RefCell<std::collections::HashMap<String, Value>>);

pub fn set_static_prop(sh: &mut Shell, t: &Rc<Ty>, n: &str, v: &Value) -> Option<R<()>> {
    let l = n.to_ascii_lowercase();
    match (t.full_name().as_str(), l.as_str()) {
        // Kept for the web classes, which read these settings.
        ("System.Net.ServicePointManager", p) => {
            let v = if p == "securityprotocol" {
                match sh.convert(v, &Ty::Enum(enum_def("System.Net.SecurityProtocolType")?)) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                }
            } else {
                v.clone()
            };
            sh.ext.get::<ServicePoint>("net.servicepoint").0.borrow_mut().insert(l, v);
        }
        ("System.Environment", "currentdirectory") => return Some(io(std::env::set_current_dir(&*v.to_str()), &v.to_str())),
        ("System.Environment", "exitcode") => sh.state.exit_code = v.as_i64().unwrap_or(0) as i32,
        ("System.Console", "title") => sh.host.set_title(&v.to_str()),
        ("System.Console", "outputencoding" | "inputencoding") => {}
        ("System.Console", "foregroundcolor" | "backgroundcolor") => {
            let c = v.as_i64().or_else(|| enum_def("System.ConsoleColor")?.parse(&v.to_str())).unwrap_or(7);
            let s = crate::host::color_code(c as u8, l.starts_with('b'));
            sh.host.write(&s);
        }
        ("System.Console", "cursorvisible") => {
            let s = if v.truthy() { "\x1b[?25h" } else { "\x1b[?25l" };
            sh.host.write(s);
        }
        ("System.Console", "cursorleft" | "cursortop" | "treatcontrolcasinput" | "buffercolumns" | "bufferwidth" | "bufferheight" | "windowwidth" | "windowheight") => {}
        ("System.Globalization.CultureInfo", "currentculture" | "defaultthreadcurrentculture") => {
            if let Some(c) = culture_arg(v).or_else(|| crate::culture::get(&v.to_str())) {
                crate::culture::set_current(c);
            }
        }
        ("System.Globalization.CultureInfo", "currentuiculture" | "defaultthreadcurrentuiculture") => {
            if let Some(c) = culture_arg(v).or_else(|| crate::culture::get(&v.to_str())) {
                crate::culture::set_ui(c);
            }
        }
        _ => return None,
    }
    Some(Ok(()))
}

pub fn os_version() -> (u32, u32, u32) {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        static V: OnceLock<(u32, u32, u32)> = OnceLock::new();
        *V.get_or_init(|| {
            // The registry reports the real version regardless of manifests.
            let g = |n: &str| crate::provider::reg_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", n);
            let b = g("CurrentBuildNumber").and_then(|b| b.parse().ok()).unwrap_or(0);
            (10, 0, b)
        })
    }
    #[cfg(not(windows))]
    (0, 0, 0)
}
pub fn os_version_string() -> String {
    let v = os_version();
    format!("Microsoft Windows {}.{}.{}", v.0, v.1, v.2)
}

fn env_prop(sh: &mut Shell, l: &str) -> Option<Value> {
    let v = os_version();
    Some(match l {
        "newline" => Value::str("\r\n"),
        "machinename" => Value::string(std::env::var("COMPUTERNAME").unwrap_or_default()),
        "username" => Value::string(std::env::var("USERNAME").unwrap_or_default()),
        "userdomainname" => Value::string(std::env::var("USERDOMAIN").unwrap_or_default()),
        "processorcount" => Value::Int(std::thread::available_parallelism().map_or(1, |n| n.get()) as i32),
        "currentdirectory" => Value::string(std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()),
        "systemdirectory" => Value::string(format!("{}\\system32", std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\WINDOWS".into()))),
        "osversion" => obj(
            "System.OperatingSystem",
            [
                ("Platform", enum_value("System.PlatformID", "Win32NT")),
                ("ServicePack", Value::str("")),
                ("Version", Value::native(VersionObj([v.0 as i32, v.1 as i32, v.2 as i32, 0]))),
                ("VersionString", Value::string(format!("Microsoft Windows NT {}.{}.{}.0", v.0, v.1, v.2))),
                ("ToString", Value::string(format!("Microsoft Windows NT {}.{}.{}.0", v.0, v.1, v.2))),
            ],
        ),
        "version" => Value::native(VersionObj([crate::PS_VERSION.0 as i32, crate::PS_VERSION.1 as i32, crate::PS_VERSION.2 as i32, -1])),
        "is64bitoperatingsystem" | "is64bitprocess" => Value::Bool(cfg!(target_pointer_width = "64")),
        "isprivilegedprocess" => Value::Bool(crate::state::is_admin()),
        "processid" => Value::Int(std::process::id() as i32),
        "processpath" => Value::opt_str(std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned())),
        "commandline" => Value::string(std::env::args().collect::<Vec<_>>().join(" ")),
        "exitcode" => Value::Int(sh.state.exit_code),
        "userinteractive" => Value::Bool(true),
        "hasshutdownstarted" => Value::Bool(false),
        "currentmanagedthreadid" => Value::Int(1),
        "systempagesize" => Value::Int(4096),
        "stacktrace" => Value::string(sh.stack_trace(sh.span)),
        "tickcount" => Value::Int(uptime_ms() as i32),
        "tickcount64" => Value::Long(uptime_ms()),
        _ => return None,
    })
}
pub fn uptime_ms() -> i64 {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount64() as i64
    }
    #[cfg(not(windows))]
    0
}

fn console_prop(sh: &mut Shell, l: &str) -> Option<R<Value>> {
    let (w, h) = (sh.host.width() as i32, sh.host.height() as i32);
    Some(Ok(match l {
        "windowwidth" | "bufferwidth" | "largestwindowwidth" => Value::Int(w),
        "windowheight" | "bufferheight" | "largestwindowheight" => Value::Int(h),
        "cursorleft" => Value::Int(crate::host::cursor().0),
        "cursortop" => Value::Int(crate::host::cursor().1),
        "outputencoding" | "inputencoding" => Value::native(EncodingObj(Enc::Utf8)),
        "title" => Value::string(sh.host.title()),
        "isinputredirected" => Value::Bool(!std::io::IsTerminal::is_terminal(&std::io::stdin())),
        "isoutputredirected" => Value::Bool(!sh.host.stdout_tty),
        "iserrorredirected" => Value::Bool(!sh.host.stderr_tty),
        "foregroundcolor" => enum_value("System.ConsoleColor", "Gray"),
        "backgroundcolor" => enum_value("System.ConsoleColor", "Black"),
        "cursorvisible" => Value::Bool(true),
        "keyavailable" => Value::Bool(crate::host::key_available()),
        "capslock" | "numberlock" | "treatcontrolcasinput" => Value::Bool(false),
        "out" | "error" => Value::native(ConsoleWriter(l == "error")),
        "in" => Value::native(ConsoleReader),
        _ => return None,
    }))
}

struct ConsoleWriter(bool);
impl NativeObj for ConsoleWriter {
    fn type_name(&self) -> Rc<str> {
        "System.IO.TextWriter".into()
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = match a.len() {
            0 | 1 => s(a, 0).to_string(),
            _ => crate::fmtstr::composite(&s(a, 0), &a[1..], &mut |v| v.to_string_lossy()).unwrap_or_default(),
        };
        match n.to_ascii_lowercase().as_str() {
            "writeline" if self.0 => sh.host.write_error(&t),
            "write" if self.0 => {
                use std::io::Write;
                let _ = std::io::stderr().write_all(t.as_bytes());
            }
            "writeline" => sh.host.write_line(&t),
            "write" => sh.host.write(&t),
            "flush" => crate::host::flush(),
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    as_any!();
}
struct ConsoleReader;
impl NativeObj for ConsoleReader {
    fn type_name(&self) -> Rc<str> {
        "System.IO.TextReader".into()
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "readline" => Some(Ok(Value::opt_str(sh.host.read_line("")))),
            "readtoend" => Some(Ok(Value::string(crate::encoding::decode_auto(&crate::host::read_all_stdin())))),
            _ => None,
        }
    }
    as_any!();
}

// ---- time zones ----------------------------------------------------------------------

#[cfg(windows)]
pub fn time_zones() -> Vec<(String, String, String, String, i32)> {
    crate::provider::time_zones()
}

/// `TimeZoneInfo`
struct Zone {
    id: String,
    display: String,
    standard: String,
    daylight: String,
    bias: i32,
    has_dst: bool,
}
impl NativeObj for Zone {
    fn type_name(&self) -> Rc<str> {
        "System.TimeZoneInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Id", "HasIanaId", "DisplayName", "StandardName", "DaylightName", "BaseUtcOffset", "SupportsDaylightSavingTime"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetUtcOffset", "HasSameRules", "IsDaylightSavingTime"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "id" => Value::str(&self.id),
            "hasianaid" => Value::Bool(self.id == "UTC"),
            "displayname" => Value::str(&self.display),
            "standardname" => Value::str(&self.standard),
            "daylightname" => Value::str(&self.daylight),
            "baseutcoffset" => Value::Span(-(self.bias as i64) * TICKS_MIN),
            "supportsdaylightsavingtime" => Value::Bool(self.has_dst),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let base = -(self.bias as i64) * TICKS_MIN;
        match (l.as_str(), a.len()) {
            ("getutcoffset" | "isdaylightsavingtime", 1) => Some(sh.convert(&a[0], &Ty::DateTime).map(|v| {
                let Value::Date(d) = v else { return Value::Null };
                // A time without a kind is meant to be in this zone.
                let utc = if let Kind::Unspecified = d.kind { DateTime::new(d.ticks - base, Kind::Utc) } else { d.to_utc() };
                let off = convert_zone(&utc, &self.id).map_or(base, |x| x.ticks - utc.ticks);
                if l == "getutcoffset" { Value::Span(off) } else { Value::Bool(self.has_dst && off != base) }
            })),
            ("hassamerules", 1) => Some(Ok(Value::Bool(a[0].as_native::<Zone>().is_some_and(|z| z.bias == self.bias && z.has_dst == self.has_dst)))),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        self.display.clone()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Zone>().is_some_and(|z| z.id == self.id)
    }
    as_any!();
}

/// `TimeZoneInfo` by id; the local zone when `id` is `None`.
pub fn time_zone(id: Option<&str>) -> Option<Value> {
    let mk = |id: &str, disp: &str, std: &str, dst: &str, bias: i32, has_dst: bool| Value::native(Zone { id: id.into(), display: disp.into(), standard: std.into(), daylight: dst.into(), bias, has_dst });
    if cfg!(not(windows)) && id.is_some_and(|i| i.eq_ignore_ascii_case("UTC")) {
        return Some(mk("UTC", "(UTC) Coordinated Universal Time", "Coordinated Universal Time", "Coordinated Universal Time", 0, false));
    }
    #[cfg(windows)]
    {
        let id = match id {
            Some(i) => i.to_string(),
            None => crate::provider::local_zone_id(),
        };
        let z = time_zones().into_iter().find(|z| z.0.eq_ignore_ascii_case(&id))?;
        let dst = crate::provider::zone_has_dst(&z.0);
        Some(mk(&z.0, &z.1, &z.2, if z.0 == "UTC" { &z.2 } else { &z.3 }, z.4, dst))
    }
    #[cfg(not(windows))]
    None
}

fn convert_zone(d: &DateTime, id: &str) -> Option<DateTime> {
    let u = d.to_utc();
    if id.eq_ignore_ascii_case("UTC") {
        return Some(u);
    }
    #[cfg(windows)]
    {
        let off = crate::provider::zone_offset(id, &u)?;
        Some(DateTime::new(u.ticks + off, Kind::Unspecified))
    }
    #[cfg(not(windows))]
    None
}

// ---- methods -----------------------------------------------------------------------------

fn parse_err<T>(s: &str) -> R<T> {
    net_err("System.FormatException", format!("The input string '{s}' was not in a correct format."))
}

fn radix(sh: &mut Shell, v: &Value, a: &[Value]) -> R<i128> {
    if a.len() == 2 {
        if let Value::Str(t) = v {
            let b = int(sh, a, 1)? as u32;
            if ![2, 8, 10, 16].contains(&b) {
                return net_err("System.ArgumentException", "Invalid Base.");
            }
            let t = t.trim();
            let t = if b == 16 { t.strip_prefix("0x").or(t.strip_prefix("0X")).unwrap_or(t) } else { t };
            return i128::from_str_radix(t, b).or_else(|_| net_err("System.FormatException", "Could not find any recognizable digits."));
        }
    }
    match v {
        Value::Double(_) | Value::Single(_) | Value::Decimal(_) => Ok(num::round_even(num::to_f64(v).unwrap_or(0.0)) as i128),
        Value::Str(t) => t.trim().parse().or_else(|_| parse_err(t)),
        Value::Null | Value::Empty => Ok(0),
        v => Ok(crate::fmtstr::to_i128(v).unwrap_or(0)),
    }
}

fn number_style_hex(a: &[Value]) -> bool {
    a.iter().skip(1).any(|v| matches!(v, Value::Enum(d, _) if d.name.ends_with("NumberStyles")) && v.to_str().contains("Hex") || matches!(v, Value::Str(s) if s.to_ascii_lowercase().contains("hex")))
}

fn parse_number(sh: &mut Shell, t: &Ty, a: &[Value]) -> R<Value> {
    let x = s(a, 0);
    if number_style_hex(a) {
        let n = i128::from_str_radix(x.trim(), 16).or_else(|_| parse_err(&x))?;
        return match t {
            Ty::Int => Ok(Value::Int(n as u32 as i32)),
            Ty::Long => Ok(Value::Long(n as u64 as i64)),
            t => sh.convert(&Value::Long(n as i64), t),
        };
    }
    let c = a.iter().find_map(culture_arg).unwrap_or_else(current);
    let mut y = x.trim().to_string();
    if matches!(t, Ty::Double | Ty::Single | Ty::Decimal) {
        if !c.group.is_empty() {
            y = y.replace(&c.group, "");
        }
        if c.decimal != "." {
            y = y.replace(&c.decimal, ".");
        }
    }
    let plain = y.trim_start_matches(['+', '-']);
    let floaty = matches!(t, Ty::Double | Ty::Single | Ty::Decimal);
    let ok = !plain.is_empty() && plain.bytes().all(|b| b.is_ascii_digit() || floaty && b".eE+-".contains(&b)) && !plain.starts_with(['e', 'E']);
    if !ok {
        if let (Ty::Double, Some(d)) = (t, num::parse_f64(&y)) {
            return Ok(Value::Double(d));
        }
        return parse_err(&x);
    }
    if matches!(t, Ty::Decimal) {
        if let Ok(d) = y.parse() {
            return Ok(Value::Decimal(d));
        }
    }
    if matches!(t, Ty::BigInt) {
        return y.parse().map(|b| Value::Big(Rc::new(b))).or_else(|_| parse_err(&x));
    }
    match sh.convert(&Value::string(y), t) {
        Ok(v) => Ok(v),
        Err(_) if floaty => parse_err(&x),
        Err(_) => net_err("System.OverflowException", format!("Value was either too large or too small for {}.", an_int(t))),
    }
}
fn an_int(t: &Ty) -> String {
    let n = t.short_name();
    if n.starts_with(['I', 'U']) { format!("an {n}") } else { format!("a {n}") }
}

/// `[enum]::Parse`: unlike a cast, no abbreviations, and case counts by default.
fn parse_enum(sh: &mut Shell, t: &Ty, d: &crate::types::EnumDef, text: &str, ci: bool) -> R<Value> {
    for w in text.split(',').map(str::trim) {
        let known = w.parse::<i64>().is_ok() || d.members.iter().any(|m| if ci { m.0.eq_ignore_ascii_case(w) } else { *m.0 == *w });
        if !known {
            return net_err("System.ArgumentException", format!("Requested value '{w}' was not found."));
        }
    }
    sh.convert(&Value::str(text), t)
}

pub fn static_method(sh: &mut Shell, t: &Rc<Ty>, n: &str, a: &[Value]) -> Option<R<Value>> {
    let l = n.to_ascii_lowercase();
    let r = (|| -> R<Option<Value>> {
        // Shared by all types.
        match (l.as_str(), a.len()) {
            ("equals", 2) | ("referenceequals", 2) if !matches!(**t, Ty::String) => return Ok(Some(Value::Bool(if l == "equals" { ops::equals(&a[0], &a[1], true) } else { a[0].same(&a[1]) }))),
            _ => {}
        }
        match &**t {
            Ty::Int | Ty::Long | Ty::Double | Ty::Single | Ty::Decimal | Ty::Byte | Ty::SByte | Ty::Short | Ty::UShort | Ty::UInt | Ty::ULong | Ty::BigInt => {
                if let Some(v) = number_static(sh, t, &l, a)? {
                    return Ok(Some(v));
                }
            }
            Ty::Bool => match (l.as_str(), a.len()) {
                ("parse", 1) => match s(a, 0).trim().to_ascii_lowercase().as_str() {
                    "true" => return Ok(Some(Value::Bool(true))),
                    "false" => return Ok(Some(Value::Bool(false))),
                    _ => return net_err("System.FormatException", format!("String '{}' was not recognized as a valid Boolean.", s(a, 0))),
                },
                ("tryparse", 2) => {
                    let v = match s(a, 0).trim().to_ascii_lowercase().as_str() {
                        "true" => Some(true),
                        "false" => Some(false),
                        _ => None,
                    };
                    set_ref(a.get(1), Value::Bool(v.unwrap_or(false)));
                    return Ok(Some(Value::Bool(v.is_some())));
                }
                _ => {}
            },
            Ty::Char => return char_static(sh, &l, a),
            Ty::String => return string_static(sh, &l, a),
            Ty::DateTime => return date_static(sh, &l, a),
            Ty::TimeSpan => return span_static(sh, &l, a),
            Ty::Guid => {
                return Ok(Some(match (l.as_str(), a.len()) {
                    ("newguid" | "createversion7", _) => Value::Guid(new_guid()),
                    ("parse", 1) => match num::parse_guid(&s(a, 0)) {
                        Some(g) => Value::Guid(g),
                        None => return net_err("System.FormatException", "Unrecognized Guid format."),
                    },
                    ("tryparse", 2) => {
                        let g = num::parse_guid(&s(a, 0));
                        set_ref(a.get(1), Value::Guid(g.unwrap_or([0; 16])));
                        Value::Bool(g.is_some())
                    }
                    _ => return Ok(None),
                }))
            }
            Ty::ScriptBlock if l == "create" && a.len() == 1 => {
                let b = sh.parse_snippet(&s(a, 0)).map_err(|e| match e {
                    Flow::Throw(e) => crate::members::invocation_error(&e, "Create", 1),
                    e => e,
                })?;
                return Ok(Some(Value::Block(crate::script::ScriptBlock::new(b))));
            }
            Ty::Type if l == "gettype" => return Ok(Some(sh.resolve_type(&s(a, 0)).map_or(Value::Null, |t| Value::Type(Rc::new(t))))),
            Ty::Enum(d) => match (l.as_str(), a.len()) {
                ("getnames", 0) => return Ok(Some(Value::strings(d.members.iter().map(|m| m.0.clone())))),
                ("getvalues", 0) => return Ok(Some(Value::typed_array((**t).clone(), d.members.iter().map(|m| Value::Enum(d.clone(), m.1)).collect()))),
                ("parse", 1 | 2 | 3) => {
                    let ci = a.last().is_some_and(|v| matches!(v, Value::Bool(true)));
                    return parse_enum(sh, t, d, &s(a, 0), ci).map(Some);
                }
                ("tryparse", 2 | 3) => {
                    let v = d.parse(&s(a, 0));
                    set_ref(a.last(), Value::Enum(d.clone(), v.unwrap_or(0)));
                    return Ok(Some(Value::Bool(v.is_some())));
                }
                ("isdefined", 1) => return enum_static(sh, &l, &[Value::Type(t.clone()), a[0].clone()]),
                _ => {}
            },
            _ => {}
        }
        let full = t.full_name();
        match full.split('`').next().unwrap() {
            "System.Math" | "System.MathF" => math(sh, &l, a),
            "System.Convert" => convert(sh, &l, a),
            "System.BitConverter" => bit_converter(sh, &l, a),
            "System.Array" => array_static(sh, &l, a),
            "System.Enum" => enum_static(sh, &l, a),
            "System.Management.Automation.PSStyle" => crate::shellobj::style_map(n, a).transpose(),
            "System.Management.Automation.ProxyCommand" => crate::proxy::proxy(sh, n, a).transpose(),
            "System.Environment" => environment(sh, &l, a),
            "System.IO.Path" => path_static(sh, &l, a),
            "System.IO.File" => file_static(sh, &l, a),
            "System.IO.Directory" => dir_static(sh, &l, a),
            "System.Console" => console_static(sh, &l, a),
            "System.Text.Encoding" => Ok(match (l.as_str(), a.len()) {
                ("getencoding", 1..) => match Enc::parse(&s(a, 0)) {
                    Some(e) => Some(Value::native(EncodingObj(e))),
                    None => return net_err("System.ArgumentException", format!("'{}' is not a supported encoding name. (Parameter 'name')", s(a, 0))),
                },
                ("registerprovider", 1) => Some(Value::Empty),
                ("convert", 3) => {
                    let (Some(x), Some(y)) = (Enc::from_value(&a[0]), Enc::from_value(&a[1])) else { return Ok(None) };
                    let b = bytes(sh, &a[2])?;
                    Some(Value::bytes(&y.encode(&x.decode(&b))))
                }
                _ => None,
            }),
            "System.Text.RegularExpressions.Regex" => match (l.as_str(), a.len()) {
                ("escape", 1) => Ok(Some(Value::string(super::regex::escape(&s(a, 0))))),
                ("unescape", 1) => Ok(Some(Value::string(super::regex::unescape(&s(a, 0))))),
                ("replace", 3 | 4) => {
                    let p = s(a, 1);
                    regex_call(sh, &p, opts_of(a.get(3)), n, &[a[0].clone(), a[2].clone()]).transpose()
                }
                (_, 2 | 3) => {
                    let p = s(a, 1);
                    regex_call(sh, &p, opts_of(a.get(2)), n, &a[..1]).transpose()
                }
                _ => Ok(None),
            },
            "System.GC" => Ok(Some(match l.as_str() {
                "gettotalmemory" => Value::Long(crate::provider::working_set() as i64),
                "collectioncount" => Value::Int(0),
                _ => Value::Empty,
            })),
            "System.Threading.Thread" if l == "sleep" => {
                let ms = match &a[0] {
                    Value::Span(t) => t / 10_000,
                    _ => int(sh, a, 0)?,
                };
                sh.sleep(ms.max(0) as u64)?;
                Ok(Some(Value::Empty))
            }
            "System.Diagnostics.Stopwatch" => Ok(match l.as_str() {
                "startnew" => Some(Value::native(Stopwatch::new(true))),
                "gettimestamp" => Some(Value::Long((sh.state.started.elapsed().as_nanos() / 100) as i64)),
                _ => None,
            }),
            "System.Version" | "System.Management.Automation.SemanticVersion" | "System.Net.IPAddress" => match (l.as_str(), a.len()) {
                ("parse", 1) if full.ends_with("SemanticVersion") => super::text::semver(&s(a, 0)).map(Some),
                ("parse", 1) => match parse_native(&full, &s(a, 0)) {
                    Some(v) => Ok(Some(v)),
                    None if full.ends_with("IPAddress") => net_err("System.FormatException", "An invalid IP address was specified."),
                    None => net_err("System.ArgumentException", "Version string portion was too short or too long. (Parameter 'input')"),
                },
                ("tryparse", 2) => {
                    let v = parse_native(&full, &s(a, 0));
                    let ok = v.is_some();
                    set_ref(a.get(1), v.unwrap_or(Value::Null));
                    Ok(Some(Value::Bool(ok)))
                }
                ("isloopback", 1) => Ok(Some(Value::Bool(a[0].as_native::<IpObj>().is_some_and(|i| i.0.is_loopback())))),
                _ => Ok(None),
            },
            "System.Linq.Enumerable" => super::linq::call(sh, n, a),
            "System.Uri" => Ok(match (l.as_str(), a.len()) {
                ("escapedatastring" | "hexescape", 1) => Some(Value::string(escape_uri(&s(a, 0), false))),
                ("escapeuristring", 1) => Some(Value::string(escape_uri(&s(a, 0), true))),
                ("unescapedatastring", 1) => Some(Value::string(unescape_uri(&s(a, 0), false))),
                ("iswellformeduristring", 1 | 2) => {
                    let u = UriObj::new(&s(a, 0));
                    let k = s(a, 1).to_ascii_lowercase();
                    let fine = !s(a, 0).contains([' ', '"', '<', '>', '\\']);
                    Some(Value::Bool(fine && (u.absolute && !u.host.is_empty() || k == "relativeorabsolute" || k == "relative" && !u.absolute)))
                }
                ("trycreate", 3) => {
                    let u = UriObj::new(&s(a, 0));
                    let ok = u.absolute || !s(a, 1).eq_ignore_ascii_case("Absolute");
                    set_ref(a.get(2), if ok { Value::native(u) } else { Value::Null });
                    Some(Value::Bool(ok))
                }
                ("checkschemename", 1) => Some(Value::Bool(s(a, 0).bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)))),
                _ => None,
            }),
            "System.Net.WebUtility" | "System.Web.HttpUtility" => Ok(match (l.as_str(), a.len()) {
                ("htmlencode", 1) => Some(Value::string(html_encode(&s(a, 0)))),
                ("htmldecode", 1) => Some(Value::string(html_decode(&s(a, 0)))),
                ("urlencode", 1) => {
                    let mut o = String::new();
                    let lower = full.ends_with("HttpUtility");
                    for b in s(a, 0).bytes() {
                        match b {
                            b' ' => o.push('+'),
                            b if b.is_ascii_alphanumeric() || b"-_.!*()".contains(&b) => o.push(b as char),
                            b if lower => o.push_str(&format!("%{b:02x}")),
                            b => o.push_str(&format!("%{b:02X}")),
                        }
                    }
                    Some(Value::string(o))
                }
                ("urldecode", 1) => Some(Value::string(unescape_uri(&s(a, 0), true))),
                ("urlpathencode", 1) => Some(Value::string(escape_uri(&s(a, 0), true))),
                ("parsequerystring", 1) => {
                    let h = PsHash::ordered();
                    for p in s(a, 0).trim_start_matches('?').split('&').filter(|p| !p.is_empty()) {
                        let (k, v) = p.split_once('=').unwrap_or((p, ""));
                        h.set_str(&unescape_uri(k, true), Value::string(unescape_uri(v, true)));
                    }
                    Some(Value::hash(h))
                }
                _ => None,
            }),
            "System.Globalization.CultureInfo" => match (l.as_str(), a.len()) {
                ("getcultureinfo" | "createspecificculture", 1) => match crate::culture::get(&s(a, 0)) {
                    Some(c) => Ok(Some(Value::native(CultureObj(c)))),
                    None => net_err("System.Globalization.CultureNotFoundException", format!("Culture is not supported. (Parameter 'name')\n{} is an invalid culture identifier.", s(a, 0))),
                },
                ("getcultures", 1) => Ok(Some(Value::array(crate::culture::all().into_iter().map(|c| Value::native(CultureObj(c))).collect()))),
                _ => Ok(None),
            },
            "System.DateTimeOffset" => Ok(match (l.as_str(), a.len()) {
                ("fromunixtimeseconds", 1) => Some(Value::native(DateOffset { ticks: datetime::UNIX_EPOCH + int(sh, a, 0)? * TICKS_SEC, offset: 0 })),
                ("fromunixtimemilliseconds", 1) => Some(Value::native(DateOffset { ticks: datetime::UNIX_EPOCH + int(sh, a, 0)? * 10_000, offset: 0 })),
                ("parse", 1..) => {
                    let Value::Date(d) = sh.convert(&a[0], &Ty::DateTime)? else { return Ok(None) };
                    Some(Value::native(DateOffset::from_date(&d)))
                }
                _ => None,
            }),
            "System.TimeZoneInfo" => Ok(match (l.as_str(), a.len()) {
                #[cfg(windows)]
                ("getsystemtimezones", 0) => Some(Value::array(time_zones().iter().filter_map(|z| time_zone(Some(&z.0))).collect())),
                ("findsystemtimezonebyid", 1) => match time_zone(Some(&s(a, 0))) {
                    Some(z) => Some(z),
                    None => return net_err("System.TimeZoneNotFoundException", format!("The time zone ID '{}' was not found on the local computer.", s(a, 0))),
                },
                ("converttimebysystemtimezoneid", 2) | ("converttime", 2) | ("converttimefromutc", 2) => {
                    let Value::Date(mut d) = sh.convert(&a[0], &Ty::DateTime)? else { return Ok(None) };
                    if l == "converttimefromutc" {
                        d.kind = Kind::Utc;
                    }
                    let id = match &a[1] {
                        v if v.as_native::<Zone>().is_some() => sh.get_member(v, "Id")?.to_str(),
                        v => v.to_str(),
                    };
                    match convert_zone(&d, &id) {
                        Some(d) => Some(Value::Date(d)),
                        None => return net_err("System.TimeZoneNotFoundException", format!("The time zone ID '{id}' was not found on the local computer.")),
                    }
                }
                ("converttimetoutc", 1) => {
                    let Value::Date(d) = sh.convert(&a[0], &Ty::DateTime)? else { return Ok(None) };
                    Some(Value::Date(d.to_utc()))
                }
                _ => None,
            }),
            "System.Activator" if l == "createinstance" && !a.is_empty() => match &a[0] {
                Value::Type(t) => {
                    let args = if let (2, Some(Value::Array(x))) = (a.len(), a.get(1)) { x.items.borrow().clone() } else { a[1..].to_vec() };
                    sh.construct(t, &args).map(Some)
                }
                _ => Ok(None),
            },
            "System.Management.Automation.WildcardPattern" => Ok(match (l.as_str(), a.len()) {
                ("escape", 1) => Some(Value::string(crate::text::wildcard_escape(&s(a, 0)))),
                ("unescape", 1) => Some(Value::string(s(a, 0).replace("`", ""))),
                ("containswildcardcharacters", 1) => Some(Value::Bool(crate::text::Wildcard::has_wildcards(&s(a, 0)))),
                ("get", 2) => Some(obj("System.Management.Automation.WildcardPattern", [("Pattern", Value::Str(s(a, 0)))])),
                _ => None,
            }),
            "System.Management.Automation.Language.CodeGeneration" if a.len() == 1 => {
                let t = s(a, 0);
                let each = |f: fn(char) -> &'static str, twice: bool| {
                    let mut o = String::with_capacity(t.len() + 2);
                    for c in t.chars() {
                        let mark = f(c);
                        if !mark.is_empty() && !twice {
                            o.push_str(mark);
                        }
                        o.push(c);
                        if !mark.is_empty() && twice {
                            o.push(c);
                        }
                    }
                    o
                };
                Ok(Some(Value::string(match l.as_str() {
                    "escapesinglequotedstringcontent" => each(|c| if matches!(c, '\'' | '\u{2018}'..='\u{201b}') { "'" } else { "" }, true),
                    "escapeformatstringcontent" => each(|c| if matches!(c, '{' | '}') { "{" } else { "" }, true),
                    "escapevariablename" => each(|c| if matches!(c, '{' | '}' | '`') { "`" } else { "" }, false),
                    "escapeblockcommentcontent" => t.replace("<#", "<`#").replace("#>", "#`>"),
                    _ => return Ok(None),
                })))
            }
            "System.Management.Automation.LanguagePrimitives" => {
                let flag = |i: usize| a.get(i).is_some_and(|v| v.truthy());
                let to_type = |v: Option<&Value>| match v.map(Value::unwrap_base) {
                    Some(Value::Type(t)) => t,
                    _ => Rc::new(Ty::Object),
                };
                let order = |a: &Value, b: &Value, ci: bool| crate::ops::compare(a, b, !ci).map(|o| Value::Int(o as i32));
                Ok(Some(match (l.as_str(), a.len()) {
                    ("convertto", 2 | 3) => {
                        let t = to_type(a.get(1));
                        sh.convert(&a[0], &t)?
                    }
                    ("tryconvertto", 3 | 4) => {
                        let t = to_type(a.get(1));
                        let r = sh.convert(&a[0], &t);
                        let ok = r.is_ok();
                        set_ref(a.last(), r.unwrap_or(Value::Null));
                        Value::Bool(ok)
                    }
                    ("compare", 2..=4) => order(&a[0], &a[1], flag(2))?,
                    ("trycompare", 3..=5) => {
                        let r = order(&a[0], &a[1], flag(3));
                        let ok = r.is_ok();
                        set_ref(a.get(2), r.unwrap_or(Value::Int(0)));
                        Value::Bool(ok)
                    }
                    ("equals", 2..=4) => Value::Bool(crate::ops::equals(&a[0], &a[1], !flag(2))),
                    ("istrue", 1) => Value::Bool(a[0].truthy()),
                    ("isnull", 1) => Value::Bool(a[0].is_null()),
                    ("isobjectenumerable", 1) => Value::Bool(a[0].enumerate().is_some()),
                    ("getenumerable" | "getenumerator", 1) => a[0].enumerate().map_or(Value::Null, Value::array),
                    ("converttypenametopstypename", 1) => match sh.resolve_type(&s(a, 0)) {
                        Some(t) => Value::string(format!("[{}]", t.short_name().to_lowercase()).replace("[int32]", "[int]").replace("[int64]", "[long]").replace("[boolean]", "[bool]")),
                        None => Value::string(format!("[{}]", s(a, 0))),
                    },
                    _ => return Ok(None),
                }))
            }
            "System.Management.Automation.Language.Parser" if l == "parseinput" || l == "parsefile" => {
                let (text, file) = if l == "parsefile" {
                    let p = sh.resolve_fs_path(&s(a, 0));
                    (io(crate::pipeline::read_script(&p), &p)?, Some(Rc::from(p)))
                } else {
                    (s(a, 0).to_string(), None)
                };
                let src = crate::ast::Source::new(text.as_str(), file.clone());
                let (list, _) = crate::parser::tokenize(&text);
                let (tree, found) = crate::parser::parse_all(&text, file, &|n| sh.resolve_type(n));
                let errs = found
                    .into_iter()
                    .map(|e| crate::interp::parse_error_object(&e, &src))
                    .collect();
                set_ref(a.get(1), Value::array(crate::astobj::tokens(&src, &list)));
                set_ref(a.get(2), Value::array(errs));
                Ok(Some(crate::astobj::block_ast(&tree)))
            }
            "System.Runtime.InteropServices.RuntimeInformation" if l == "isosplatform" => Ok(Some(Value::Bool(s(a, 0).eq_ignore_ascii_case(if cfg!(windows) { "WINDOWS" } else { "LINUX" })))),
            "System.Runtime.InteropServices.Marshal" => Ok(match l.as_str() {
                // Handles into a table; no raw memory is exposed.
                "securestringtobstr" | "securestringtoglobalallocunicode" | "securestringtocotaskmemunicode" => {
                    let Some(x) = a.first().and_then(|v| v.as_native::<Secure>()) else { return Ok(None) };
                    let t = sh.ext.get::<Handles>("marshal");
                    let mut t = t.0.borrow_mut();
                    t.push(Some(x.reveal()));
                    Some(Value::Long(t.len() as i64))
                }
                "ptrtostringauto" | "ptrtostringbstr" | "ptrtostringuni" => {
                    let i = int(sh, a, 0)?;
                    let t = sh.ext.get::<Handles>("marshal");
                    let v = t.0.borrow().get((i - 1).max(0) as usize).cloned().flatten();
                    Some(Value::opt_str(v))
                }
                "zerofreebstr" | "zerofreeglobalallocunicode" | "zerofreecotaskmemunicode" | "freebstr" => {
                    let i = int(sh, a, 0)?;
                    let t = sh.ext.get::<Handles>("marshal");
                    if let Some(x) = t.0.borrow_mut().get_mut((i - 1).max(0) as usize) {
                        *x = None;
                    }
                    Some(Value::Empty)
                }
                "getlastwin32error" => Some(Value::Int(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))),
                _ => None,
            }),
            "System.Tuple" if l == "create" => {
                if a.is_empty() || a.len() > 8 {
                    return Ok(None);
                }
                Ok(Some(Value::native(TupleObj(a.to_vec()))))
            }
            ACCELERATORS => accelerators_call(sh, &l, a),
            "System.Net.Dns" => Ok(match l.as_str() {
                "gethostname" => Some(Value::string(std::env::var("COMPUTERNAME").unwrap_or_default())),
                // Entries with canonical names come from the network crate.
                "gethostaddresses" => {
                    use std::net::ToSocketAddrs;
                    let h = s(a, 0);
                    let ips: Vec<Value> = match (&*h, 0u16).to_socket_addrs() {
                        Ok(i) => i.map(|x| Value::native(IpObj(x.ip()))).collect(),
                        Err(e) => return net_err("System.Net.Sockets.SocketException", e.to_string().split(" (os error").next().unwrap_or("").trim().to_string()),
                    };
                    Some(Value::array(ips))
                }
                _ => None,
            }),
            "System.Security.Cryptography.RandomNumberGenerator" => Ok(match (l.as_str(), a.len()) {
                ("getbytes", 1) => {
                    let mut b = vec![0u8; int(sh, a, 0)?.max(0) as usize];
                    random_bytes(&mut b);
                    Some(Value::bytes(&b))
                }
                ("getint32", 1) => Some(Value::Int(Rng::System.next_range(0, int(sh, a, 0)?) as i32)),
                ("getint32", 2) => Some(Value::Int(Rng::System.next_range(int(sh, a, 0)?, int(sh, a, 1)?) as i32)),
                ("fill", 1) => {
                    if let Value::Array(x) = &a[0] {
                        let mut b = vec![0u8; x.items.borrow().len()];
                        random_bytes(&mut b);
                        *x.items.borrow_mut() = b.into_iter().map(Value::Byte).collect();
                    }
                    Some(Value::Empty)
                }
                ("create", 0) => Some(Value::native(RandomObj(RefCell::new(Rng::System)))),
                _ => None,
            }),
            "System.Reflection.Assembly" if l.starts_with("load") => Ok(Some(Value::Null)),
            _ => Ok(None),
        }
    })();
    r.transpose()
}

#[derive(Default)]
struct Handles(RefCell<Vec<Option<String>>>);

fn number_static(sh: &mut Shell, t: &Ty, l: &str, a: &[Value]) -> R<Option<Value>> {
    let f = |sh: &mut Shell, i| f64_arg(sh, a, i);
    Ok(Some(match (l, a.len()) {
        ("parse", 1..=3) => parse_number(sh, t, a)?,
        ("tryparse", 2..=4) => {
            let r = if a[0].is_null() { parse_err("") } else { parse_number(sh, t, &a[..a.len() - 1]) };
            let ok = r.is_ok();
            set_ref(a.last(), r.unwrap_or_else(|_| t.default_value()));
            Value::Bool(ok)
        }
        ("isnan", 1) => Value::Bool(f(sh, 0)?.is_nan()),
        ("isinfinity", 1) => Value::Bool(f(sh, 0)?.is_infinite()),
        ("ispositiveinfinity", 1) => Value::Bool(f(sh, 0)? == f64::INFINITY),
        ("isnegativeinfinity", 1) => Value::Bool(f(sh, 0)? == f64::NEG_INFINITY),
        ("isfinite", 1) => Value::Bool(f(sh, 0)?.is_finite()),
        ("isinteger", 1) => Value::Bool(f(sh, 0)?.fract() == 0.0),
        ("pow", 2) if matches!(t, Ty::BigInt) => {
            let b = num::to_big(&a[0]).unwrap_or_default();
            Value::Big(Rc::new(b.pow(int(sh, a, 1)?.max(0) as u32)))
        }
        ("modpow", 3) => {
            let g = |i: usize| num::to_big(&a[i]).unwrap_or_default();
            Value::Big(Rc::new(g(0).modpow(&g(1), &g(2))))
        }
        ("gcd" | "greatestcommondivisor", 2) => {
            let (mut x, mut y) = (num::to_big(&a[0]).unwrap_or_default(), num::to_big(&a[1]).unwrap_or_default());
            while y != 0.into() {
                let r = &x % &y;
                x = std::mem::replace(&mut y, r);
            }
            Value::Big(Rc::new(num_traits::Signed::abs(&x)))
        }
        ("log" | "log10", 1) if matches!(t, Ty::BigInt) => {
            let d = f(sh, 0)?;
            Value::Double(if l == "log" { d.ln() } else { d.log10() })
        }
        ("add", 2) => ops::arith(&a[0], &a[1], ops::Arith::Add)?,
        ("subtract", 2) => ops::arith(&a[0], &a[1], ops::Arith::Sub)?,
        ("multiply", 2) => ops::arith(&a[0], &a[1], ops::Arith::Mul)?,
        ("remainder", 2) => ops::arith(&a[0], &a[1], ops::Arith::Rem)?,
        ("divide", 2) if matches!(t, Ty::BigInt) => {
            let (x, y) = (num::to_big(&a[0]).unwrap_or_default(), num::to_big(&a[1]).unwrap_or_default());
            if y == 0.into() {
                return net_err("System.DivideByZeroException", "Attempted to divide by zero.");
            }
            Value::Big(Rc::new(x / y))
        }
        ("abs" | "round" | "floor" | "ceiling" | "truncate" | "max" | "min" | "sign" | "sqrt" | "clamp", _) => return math(sh, l, a),
        ("compare", 2) => Value::Int(ops::compare_loose(&a[0], &a[1], true) as i32),
        _ => return Ok(None),
    }))
}

fn math(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let f = |sh: &mut Shell, i| f64_arg(sh, a, i);
    // Integer arguments keep their type where .NET has such overloads.
    let ints = a.iter().all(|v| v.is_integer());
    let decs = !ints && a.iter().any(|v| matches!(v, Value::Decimal(_)));
    let d = |i: usize| num::to_decimal(&a[i]).unwrap_or_default();
    let one = |g: fn(f64) -> f64, sh: &mut Shell| -> R<Option<Value>> { Ok(Some(Value::Double(g(f64_arg(sh, a, 0)?)))) };
    Ok(Some(match (l, a.len()) {
        ("abs", 1) => match &a[0] {
            Value::Decimal(x) => Value::Decimal(x.abs()),
            Value::Int(i32::MIN) | Value::Long(i64::MIN) => return net_err("System.OverflowException", "Negating the minimum value of a twos complement number is invalid."),
            Value::Int(x) => Value::Int(x.abs()),
            Value::Single(x) => Value::Single(x.abs()),
            v if v.is_integer() => i32_or_long(v.as_i64().unwrap_or(0).abs()),
            _ => Value::Double(f(sh, 0)?.abs()),
        },
        ("max" | "min", 2) => {
            let max = l == "max";
            if ints || decs || a.iter().all(|v| matches!(v, Value::Single(_))) {
                let g = ops::compare(&a[0], &a[1], true)? == std::cmp::Ordering::Greater;
                let v = if g == max { &a[0] } else { &a[1] };
                // The result has the wider type of both.
                match ops::arith(&a[0], &a[1], ops::Arith::Add) {
                    Ok(w) if w.type_name() != v.type_name() && !ints => sh.convert(v, &w.ty())?,
                    _ => v.clone(),
                }
            } else {
                let (x, y) = (f(sh, 0)?, f(sh, 1)?);
                Value::Double(if x.is_nan() || y.is_nan() { f64::NAN } else if max { x.max(y) } else { x.min(y) })
            }
        }
        ("round", 1..=3) => {
            let mut digits = 0;
            let mut away = false;
            for v in &a[1..] {
                match v {
                    Value::Int(n) => digits = *n,
                    Value::Enum(_, n) => away = *n == 1,
                    v => match v.to_str().to_ascii_lowercase().as_str() {
                        "awayfromzero" => away = true,
                        "toeven" => {}
                        _ => digits = int(sh, std::slice::from_ref(v), 0)? as i32,
                    },
                }
            }
            if !(0..=28).contains(&digits) || digits > 15 && !decs {
                return net_err("System.ArgumentOutOfRangeException", "Rounding digits must be between 0 and 15, inclusive. (Parameter 'digits')");
            }
            if let Value::Decimal(x) = &a[0] {
                use rust_decimal::RoundingStrategy::*;
                return Ok(Some(Value::Decimal(x.round_dp_with_strategy(digits as u32, if away { MidpointAwayFromZero } else { MidpointNearestEven }))));
            }
            let x = f(sh, 0)?;
            let p = 10f64.powi(digits);
            let y = x * p;
            let r = if !y.is_finite() || y.abs() >= 1e16 { return Ok(Some(Value::Double(x))) } else if away { y.round() } else { num::round_even(y) };
            Value::Double(r / p)
        }
        ("floor" | "ceiling" | "truncate", 1) => {
            if let Value::Decimal(x) = &a[0] {
                return Ok(Some(Value::Decimal(match l {
                    "floor" => x.floor(),
                    "ceiling" => x.ceil(),
                    _ => x.trunc(),
                })));
            }
            let x = f(sh, 0)?;
            Value::Double(match l {
                "floor" => x.floor(),
                "ceiling" => x.ceil(),
                _ => x.trunc(),
            })
        }
        ("pow", 2) => Value::Double(f(sh, 0)?.powf(f(sh, 1)?)),
        ("sqrt", 1) => return one(f64::sqrt, sh),
        ("cbrt", 1) => return one(f64::cbrt, sh),
        ("exp", 1) => return one(f64::exp, sh),
        ("log", 1) => return one(f64::ln, sh),
        ("log", 2) => Value::Double(f(sh, 0)?.ln() / f(sh, 1)?.ln()),
        ("log10", 1) => return one(f64::log10, sh),
        ("log2", 1) => return one(f64::log2, sh),
        ("sin", 1) => return one(f64::sin, sh),
        ("cos", 1) => return one(f64::cos, sh),
        ("tan", 1) => return one(f64::tan, sh),
        ("asin", 1) => return one(f64::asin, sh),
        ("acos", 1) => return one(f64::acos, sh),
        ("atan", 1) => return one(f64::atan, sh),
        ("sinh", 1) => return one(f64::sinh, sh),
        ("cosh", 1) => return one(f64::cosh, sh),
        ("tanh", 1) => return one(f64::tanh, sh),
        ("atan2", 2) => Value::Double(f(sh, 0)?.atan2(f(sh, 1)?)),
        ("ieeeremainder", 2) => {
            let (x, y) = (f(sh, 0)?, f(sh, 1)?);
            Value::Double(x - y * num::round_even(x / y))
        }
        ("sign", 1) => Value::Int(if decs { d(0).cmp(&0.into()) as i32 } else { f(sh, 0)?.partial_cmp(&0.0).map_or(0, |o| o as i32) }),
        ("clamp", 3) => {
            let lo = ops::compare(&a[0], &a[1], true)? == std::cmp::Ordering::Less;
            let hi = ops::compare(&a[0], &a[2], true)? == std::cmp::Ordering::Greater;
            if lo { a[1].clone() } else if hi { a[2].clone() } else { a[0].clone() }
        }
        ("divrem", 2 | 3) => {
            let (x, y) = (int(sh, a, 0)?, int(sh, a, 1)?);
            if y == 0 {
                return net_err("System.DivideByZeroException", "Attempted to divide by zero.");
            }
            if a.len() == 3 {
                set_ref(a.get(2), i32_or_long(x % y));
                i32_or_long(x / y)
            } else {
                obj("System.ValueTuple`2", [("Item1", i32_or_long(x / y)), ("Item2", i32_or_long(x % y))])
            }
        }
        ("bigmul", 2) => Value::Long(int(sh, a, 0)?.wrapping_mul(int(sh, a, 1)?)),
        _ => return Ok(None),
    }))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
pub fn base64(b: &[u8]) -> String {
    let mut o = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            o.push(if i <= c.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    o
}
pub fn unbase64(s: &str) -> Option<Vec<u8>> {
    let mut o = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits, mut n, mut pad) = (0u32, 0, 0, 0);
    for b in s.bytes().filter(|b| !b.is_ascii_whitespace()) {
        n += 1;
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return None;
        }
        acc = acc << 6 | B64.iter().position(|x| *x == b)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            o.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (n % 4 == 0 && pad <= 2).then_some(o)
}

fn convert(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let ranged = |sh: &mut Shell, lo: i128, hi: i128, name: &str| -> R<i128> {
        let mut n = radix(sh, &a[0], a)?;
        // Hex and binary text is read as the raw bit pattern.
        if a.len() == 2 && lo < 0 && n > hi && n <= hi * 2 + 1 {
            n -= (hi + 1) * 2;
        }
        if n < lo || n > hi {
            return net_err("System.OverflowException", format!("Value was either too large or too small for {name}."));
        }
        Ok(n)
    };
    if a.is_empty() {
        return Ok(None);
    }
    Ok(Some(match l {
        "tobase64string" => {
            let b = bytes(sh, &a[0])?;
            let t = base64(&b);
            if a.len() == 2 && (a[1].as_i64() == Some(1) || a[1].to_str().eq_ignore_ascii_case("InsertLineBreaks")) {
                Value::string(t.as_bytes().chunks(76).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\r\n"))
            } else {
                Value::string(t)
            }
        }
        "frombase64string" => match unbase64(&s(a, 0)) {
            Some(b) => Value::bytes(&b),
            None => return net_err("System.FormatException", "The input is not a valid Base-64 string as it contains a non-base 64 character, more than two padding characters, or an illegal character among the padding characters."),
        },
        "tohexstring" | "tohexstringlower" => {
            let up = l == "tohexstring";
            Value::string(bytes(sh, &a[0])?.iter().map(|b| if up { format!("{b:02X}") } else { format!("{b:02x}") }).collect())
        }
        "fromhexstring" => {
            let t = s(a, 0);
            let r: Option<Vec<u8>> = (t.len() % 2 == 0 && t.is_ascii()).then(|| (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok()).collect()).flatten();
            match r {
                Some(b) => Value::bytes(&b),
                None => return net_err("System.FormatException", "The input is not a valid hex string as its length is not a multiple of 2 or contains a non-hex character."),
            }
        }
        "toint32" => Value::Int(ranged(sh, i32::MIN as i128, i32::MAX as i128, "an Int32")? as i32),
        "toint64" => Value::Long(ranged(sh, i64::MIN as i128, i64::MAX as i128, "an Int64")? as i64),
        "toint16" => Value::Short(ranged(sh, i16::MIN as i128, i16::MAX as i128, "an Int16")? as i16),
        "touint32" => Value::UInt(ranged(sh, 0, u32::MAX as i128, "a UInt32")? as u32),
        "touint64" => Value::ULong(ranged(sh, 0, u64::MAX as i128, "a UInt64")? as u64),
        "touint16" => Value::UShort(ranged(sh, 0, u16::MAX as i128, "a UInt16")? as u16),
        "tobyte" => Value::Byte(ranged(sh, 0, 255, "an unsigned byte")? as u8),
        "tosbyte" => Value::SByte(ranged(sh, -128, 127, "a signed byte")? as i8),
        "todouble" => sh.convert(&a[0], &Ty::Double)?,
        "tosingle" => sh.convert(&a[0], &Ty::Single)?,
        "todecimal" => sh.convert(&a[0], &Ty::Decimal)?,
        "todatetime" => sh.convert(&a[0], &Ty::DateTime)?,
        "tochar" => sh.convert(&a[0], &Ty::Char)?,
        "toboolean" => match &a[0] {
            Value::Str(t) => match t.trim().to_ascii_lowercase().as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return net_err("System.FormatException", format!("String '{t}' was not recognized as a valid Boolean.")),
            },
            v => Value::Bool(v.truthy()),
        },
        "tostring" => {
            if a.len() == 2 && a[1].is_integer() {
                let b = int(sh, a, 1)?;
                let bits: u64 = match &a[0] {
                    Value::Byte(n) => *n as u64,
                    Value::Short(n) => *n as u16 as u64,
                    Value::Int(n) => *n as u32 as u64,
                    v => v.as_i64().unwrap_or(0) as u64,
                };
                return Ok(Some(Value::string(match b {
                    2 => format!("{bits:b}"),
                    8 => format!("{bits:o}"),
                    16 => format!("{bits:x}"),
                    10 => a[0].to_string_lossy(),
                    _ => return net_err("System.ArgumentException", "Invalid Base."),
                })));
            }
            Value::Str(sh.to_str(&a[0])?)
        }
        "changetype" => match &a[1] {
            Value::Type(t) => sh.convert(&a[0], t)?,
            v => match sh.resolve_type(&v.to_str()) {
                Some(t) => sh.convert(&a[0], &t)?,
                None => return Ok(None),
            },
        },
        "isdbnull" => Value::Bool(&*a[0].type_name() == "System.DBNull"),
        "gettypecode" => return sh.call_member(&a[0], "GetTypeCode", &[]).map(Some),
        _ => return Ok(None),
    }))
}

fn bit_converter(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    if a.is_empty() {
        return Ok(None);
    }
    if l == "getbytes" {
        return Ok(Some(Value::bytes(&match &a[0] {
            Value::Bool(b) => vec![*b as u8],
            Value::Char(c) => (*c as u16).to_le_bytes().to_vec(),
            Value::Byte(n) => (*n as u16).to_le_bytes().to_vec(),
            Value::Short(n) => n.to_le_bytes().to_vec(),
            Value::UShort(n) => n.to_le_bytes().to_vec(),
            Value::UInt(n) => n.to_le_bytes().to_vec(),
            Value::Long(n) => n.to_le_bytes().to_vec(),
            Value::ULong(n) => n.to_le_bytes().to_vec(),
            Value::Single(n) => n.to_le_bytes().to_vec(),
            Value::Double(n) => n.to_le_bytes().to_vec(),
            _ => (int(sh, a, 0)? as i32).to_le_bytes().to_vec(),
        })));
    }
    match l {
        "doubletoint64bits" => return Ok(Some(Value::Long(f64_arg(sh, a, 0)?.to_bits() as i64))),
        "int64bitstodouble" => return Ok(Some(Value::Double(f64::from_bits(int(sh, a, 0)? as u64)))),
        _ => {}
    }
    let b = bytes(sh, &a[0])?;
    let at = int(sh, a, 1)?.max(0) as usize;
    if l == "tostring" {
        let n = if a.len() == 3 { int(sh, a, 2)? as usize } else { b.len().saturating_sub(at) };
        return Ok(Some(Value::string(b.iter().skip(at).take(n).map(|x| format!("{x:02X}")).collect::<Vec<_>>().join("-"))));
    }
    let n = match l {
        "toboolean" => 1,
        "toint16" | "touint16" | "tochar" => 2,
        "toint32" | "touint32" | "tosingle" => 4,
        "toint64" | "touint64" | "todouble" => 8,
        _ => return Ok(None),
    };
    let Some(x) = b.get(at..at + n) else {
        return net_err("System.ArgumentException", "Destination array is not long enough to copy all the items in the collection. Check array index and length.");
    };
    Ok(Some(match l {
        "toboolean" => Value::Bool(x[0] != 0),
        "toint16" => Value::Short(i16::from_le_bytes(x.try_into().unwrap())),
        "touint16" => Value::UShort(u16::from_le_bytes(x.try_into().unwrap())),
        "tochar" => Value::Char(char::from_u32(u16::from_le_bytes(x.try_into().unwrap()) as u32).unwrap_or('\u{fffd}')),
        "toint32" => Value::Int(i32::from_le_bytes(x.try_into().unwrap())),
        "touint32" => Value::UInt(u32::from_le_bytes(x.try_into().unwrap())),
        "tosingle" => Value::Single(f32::from_le_bytes(x.try_into().unwrap())),
        "toint64" => Value::Long(i64::from_le_bytes(x.try_into().unwrap())),
        "touint64" => Value::ULong(u64::from_le_bytes(x.try_into().unwrap())),
        _ => Value::Double(f64::from_le_bytes(x.try_into().unwrap())),
    }))
}

fn char_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let c = match a.first() {
        Some(Value::Str(t)) if a.len() == 2 => t.chars().nth(int(sh, a, 1)? as usize).unwrap_or('\0'),
        Some(v) => match sh.convert(v, &Ty::Char)? {
            Value::Char(c) => c,
            _ => '\0',
        },
        None => return Ok(None),
    };
    Ok(Some(match l {
        "isdigit" | "isnumber" => Value::Bool(c.is_numeric()),
        "isasciidigit" => Value::Bool(c.is_ascii_digit()),
        "isletter" => Value::Bool(c.is_alphabetic()),
        "isasciiletter" => Value::Bool(c.is_ascii_alphabetic()),
        "isletterordigit" => Value::Bool(c.is_alphanumeric()),
        "iswhitespace" => Value::Bool(c.is_whitespace()),
        "isupper" => Value::Bool(c.is_uppercase()),
        "islower" => Value::Bool(c.is_lowercase()),
        "iscontrol" => Value::Bool(c.is_control()),
        "ispunctuation" => Value::Bool(c.is_ascii_punctuation() && !"$+<=>^`|~".contains(c) || "¡§«¶·»¿‐‑‒–—―‘’‚“”„†‡•…‰".contains(c)),
        "issymbol" => Value::Bool("$+<=>^`|~¢£¤¥¦¨©¬®¯°±´¸×÷€".contains(c)),
        "isseparator" => Value::Bool(c == ' ' || c == '\u{a0}' || ('\u{2000}'..='\u{200a}').contains(&c)),
        "issurrogate" => Value::Bool(false),
        "toupper" | "toupperinvariant" => Value::Char(c.to_uppercase().next().unwrap_or(c)),
        "tolower" | "tolowerinvariant" => Value::Char(c.to_lowercase().next().unwrap_or(c)),
        "tostring" => Value::string(c.to_string()),
        "getnumericvalue" => Value::Double(c.to_digit(10).map_or(-1.0, |d| d as f64)),
        "convertfromutf32" => Value::string(char::from_u32(int(sh, a, 0)? as u32).map_or(String::new(), |c| c.to_string())),
        "converttoutf32" => Value::Int(c as i32),
        "parse" => Value::Char(c),
        "getunicodecategory" => enum_value("System.Globalization.UnicodeCategory", if c.is_uppercase() { "UppercaseLetter" } else if c.is_lowercase() { "LowercaseLetter" } else if c.is_ascii_digit() { "DecimalDigitNumber" } else { "OtherSymbol" }),
        _ => return Ok(None),
    }))
}

fn string_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let ci = |v: Option<&Value>| match v {
        Some(Value::Bool(b)) => *b,
        Some(v) => v.to_str().ends_with("IgnoreCase"),
        None => false,
    };
    Ok(Some(match (l, a.len()) {
        ("isnullorempty", 1) => Value::Bool(s(a, 0).is_empty()),
        ("isnullorwhitespace", 1) => Value::Bool(s(a, 0).trim().is_empty()),
        ("join", 1..) => {
            let sep = s(a, 0);
            let items = if a.len() == 2 { a[1].to_vec() } else { a[1..].to_vec() };
            let mut o = String::new();
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    o.push_str(&sep);
                }
                match x {
                    Value::Double(d) => o.push_str(&num::fmt_double(*d)),
                    x => o.push_str(&*sh.to_str(x)?),
                }
            }
            Value::string(o)
        }
        ("format", 1..) => {
            let (f, rest) = if culture_arg(&a[0]).is_some() { (s(a, 1), &a[2..]) } else { (s(a, 0), &a[1..]) };
            let args = if let [Value::Array(x)] = rest { x.items.borrow().clone() } else { rest.to_vec() };
            match crate::fmtstr::composite(&f, &args, &mut |v| v.to_string_lossy()) {
                Ok(t) => Value::string(t),
                Err(e) => return net_err("System.FormatException", e),
            }
        }
        ("concat", _) => {
            let items = if let [Value::Array(x)] = a { x.items.borrow().clone() } else { a.to_vec() };
            let mut o = String::new();
            for x in &items {
                o.push_str(&*sh.to_text(x)?);
            }
            Value::string(o)
        }
        ("compare", 2..) => Value::Int(match a.get(2) {
            Some(v) if v.to_str().starts_with("Ordinal") => {
                let (x, y) = (s(a, 0), s(a, 1));
                if ci(a.get(2)) { x.to_uppercase().cmp(&y.to_uppercase()) as i32 } else { x.cmp(&y) as i32 }
            }
            v => crate::text::compare(&s(a, 0), &s(a, 1), ci(v)) as i32,
        }),
        ("compareordinal", 2) => Value::Int(s(a, 0).encode_utf16().cmp(s(a, 1).encode_utf16()) as i32),
        ("equals", 2 | 3) => Value::Bool(if ci(a.get(2)) { eq_ci(&s(a, 0), &s(a, 1)) } else { s(a, 0) == s(a, 1) && a[0].is_null() == a[1].is_null() }),
        ("copy" | "intern", 1) => a[0].clone(),
        ("new", _) => return Ok(None),
        _ => return Ok(None),
    }))
}

fn date_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let c = a.iter().find_map(culture_arg).unwrap_or_else(current);
    let bad = |t: &str| net_err::<Option<Value>>("System.FormatException", format!("String '{t}' was not recognized as a valid DateTime."));
    let utc = a.iter().any(|v| matches!(v, Value::Enum(d, _) if d.name.ends_with("DateTimeStyles")) && v.to_str().contains("AdjustToUniversal"));
    let assume = a.iter().any(|v| matches!(v, Value::Enum(d, _) if d.name.ends_with("DateTimeStyles")) && v.to_str().contains("AssumeUniversal"));
    let style = |d: DateTime| {
        let mut d = d;
        if assume && d.kind == Kind::Unspecified {
            d.kind = Kind::Utc;
            d = d.to_local();
        }
        if utc { d.to_utc() } else { d }
    };
    let exact = |fmts: &Value, t: &str| -> Option<DateTime> { fmts.to_vec().iter().find_map(|f| datetime::parse_exact(t, &f.to_str(), &c)) };
    Ok(Some(match (l, a.len()) {
        ("parse", 1..=3) => match datetime::parse(&s(a, 0), &c) {
            Some(d) => Value::Date(style(d)),
            None => return bad(&s(a, 0)),
        },
        ("parseexact", 3 | 4) => match exact(&a[1], &s(a, 0)) {
            Some(d) => Value::Date(style(d)),
            None => return bad(&s(a, 0)),
        },
        ("tryparse", 2..=4) => {
            let d = datetime::parse(&s(a, 0), &c);
            set_ref(a.last(), Value::Date(d.map_or(DateTime::new(0, Kind::Unspecified), style)));
            Value::Bool(d.is_some())
        }
        ("tryparseexact", 5) => {
            let d = exact(&a[1], &s(a, 0));
            set_ref(a.last(), Value::Date(d.map_or(DateTime::new(0, Kind::Unspecified), style)));
            Value::Bool(d.is_some())
        }
        ("daysinmonth", 2) => {
            let (y, m) = (int(sh, a, 0)?, int(sh, a, 1)?);
            if !(1..=12).contains(&m) {
                return net_err("System.ArgumentOutOfRangeException", "Month must be between one and twelve. (Parameter 'month')");
            }
            Value::Int(datetime::days_in_month(y, m) as i32)
        }
        ("isleapyear", 1) => Value::Bool(datetime::is_leap(int(sh, a, 0)?)),
        ("fromfiletime", 1) => Value::Date(DateTime::from_filetime(int(sh, a, 0)?).to_local()),
        ("fromfiletimeutc", 1) => Value::Date(DateTime::from_filetime(int(sh, a, 0)?).to_utc()),
        ("fromoadate", 1) => Value::Date(DateTime::new(599_264_352_000_000_000 + (f64_arg(sh, a, 0)? * TICKS_DAY as f64).round() as i64, Kind::Unspecified)),
        ("frombinary", 1) => {
            let b = int(sh, a, 0)?;
            let t = b & 0x3FFF_FFFF_FFFF_FFFF;
            Value::Date(match (b as u64) >> 62 {
                0 => DateTime::new(t, Kind::Unspecified),
                1 => DateTime::new(t, Kind::Utc),
                _ => DateTime::new(t, Kind::Utc).to_local(),
            })
        }
        ("specifykind", 2) => {
            let Value::Date(d) = sh.convert(&a[0], &Ty::DateTime)? else { return Ok(None) };
            let k = match a[1].to_str().to_ascii_lowercase().as_str() {
                "utc" | "1" => Kind::Utc,
                "local" | "2" => Kind::Local,
                _ => Kind::Unspecified,
            };
            Value::Date(DateTime::new(d.ticks, k))
        }
        ("compare", 2) => Value::Int(ops::compare(&a[0], &a[1], true)? as i32),
        _ => return Ok(None),
    }))
}

fn span_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let unit = match l {
        "fromdays" => TICKS_DAY,
        "fromhours" => TICKS_HOUR,
        "fromminutes" => TICKS_MIN,
        "fromseconds" => TICKS_SEC,
        "frommilliseconds" => 10_000,
        "frommicroseconds" => 10,
        "fromticks" => 1,
        _ => 0,
    };
    if unit > 0 && !a.is_empty() {
        let v = f64_arg(sh, a, 0)? * unit as f64;
        if v.abs() > i64::MAX as f64 {
            return net_err("System.OverflowException", "TimeSpan overflowed because the duration is too long.");
        }
        return Ok(Some(Value::Span(v.round() as i64)));
    }
    Ok(Some(match (l, a.len()) {
        ("parse" | "parseexact", 1..) => match datetime::parse_span(&s(a, 0)) {
            Some(t) => Value::Span(t),
            None => return net_err("System.FormatException", format!("String '{}' was not recognized as a valid TimeSpan.", s(a, 0))),
        },
        ("tryparse", 2 | 3) => {
            let t = datetime::parse_span(&s(a, 0));
            set_ref(a.last(), Value::Span(t.unwrap_or(0)));
            Value::Bool(t.is_some())
        }
        ("compare", 2) => Value::Int(ops::compare(&a[0], &a[1], true)? as i32),
        _ => return Ok(None),
    }))
}

fn array_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    if l == "createinstance" && a.len() >= 2 {
        let Value::Type(t) = &a[0] else { return Ok(None) };
        let n = int(sh, a, 1)?.max(0) as usize;
        if a.len() == 3 {
            return MdArray::create(sh, (**t).clone(), &a[1..]).map(Some);
        }
        return Ok(Some(Value::typed_array((**t).clone(), vec![t.default_value(); n])));
    }
    if l == "empty" {
        return Ok(Some(Value::array(vec![])));
    }
    let arr = match a.first() {
        Some(Value::Array(x)) => x.clone(),
        Some(v) if v.as_native::<crate::members::PsRef>().is_some() => {
            let r = v.as_native::<crate::members::PsRef>().unwrap();
            if l == "resize" && a.len() == 2 {
                let mut items = r.read().to_vec();
                let (e, n) = (r.read(), int(sh, a, 1)?.max(0) as usize);
                let elem = if let Value::Array(x) = &e { x.elem.clone() } else { Ty::Object };
                items.resize(n, elem.default_value());
                r.write(Value::typed_array(elem, items));
                return Ok(Some(Value::Empty));
            }
            match r.read() {
                Value::Array(x) => x,
                _ => return Ok(None),
            }
        }
        Some(v) => match v.enumerate() {
            Some(items) => Rc::new(PsArray::new(items)),
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    Ok(Some(match (l, a.len()) {
        ("reverse", 1) => {
            arr.items.borrow_mut().reverse();
            Value::Empty
        }
        ("reverse", 3) => {
            let (i, n) = (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize);
            if let Some(x) = arr.items.borrow_mut().get_mut(i..i + n) {
                x.reverse();
            }
            Value::Empty
        }
        ("sort", 1) => {
            arr.items.borrow_mut().sort_by(|x, y| ops::compare_loose(x, y, true));
            Value::Empty
        }
        ("sort", 2) => {
            match &a[1] {
                // Keys and items sorted together.
                Value::Array(v) => {
                    let mut p: Vec<(Value, Value)> = arr.items.borrow().iter().cloned().zip(v.items.borrow().iter().cloned()).collect();
                    p.sort_by(|x, y| ops::compare_loose(&x.0, &y.0, true));
                    let (k, i): (Vec<_>, Vec<_>) = p.into_iter().unzip();
                    *arr.items.borrow_mut() = k;
                    *v.items.borrow_mut() = i;
                }
                c => {
                    let l = Value::list(ArrKind::List, Ty::Object, arr.items.borrow().clone());
                    if c.as_native::<SetObj>().is_none() && !matches!(c, Value::Block(_)) && sh.method_names(c).iter().all(|m| !m.0.eq_ignore_ascii_case("Compare")) {
                        arr.items.borrow_mut().sort_by(|x, y| ops::compare_loose(x, y, false));
                    } else {
                        sh.call_member(&l, "Sort", std::slice::from_ref(c))?;
                        *arr.items.borrow_mut() = l.to_vec();
                    }
                }
            }
            Value::Empty
        }
        ("indexof", 2) => Value::Int(arr.items.borrow().iter().position(|x| ops::equals(x, &a[1], true)).map_or(-1, |i| i as i32)),
        ("lastindexof", 2) => Value::Int(arr.items.borrow().iter().rposition(|x| ops::equals(x, &a[1], true)).map_or(-1, |i| i as i32)),
        ("clear", _) => {
            let d = arr.elem.default_value();
            let (i, n) = if a.len() == 3 { (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize) } else { (0, usize::MAX) };
            arr.items.borrow_mut().iter_mut().skip(i).take(n).for_each(|x| *x = d.clone());
            Value::Empty
        }
        ("copy", 3 | 5) => {
            let (si, dst, di, n) = if a.len() == 3 { (0, &a[1], 0, int(sh, a, 2)?) } else { (int(sh, a, 1)?, &a[2], int(sh, a, 3)?, int(sh, a, 4)?) };
            let Value::Array(d) = dst else { return Ok(None) };
            let src: Vec<Value> = arr.items.borrow().iter().skip(si as usize).take(n as usize).cloned().collect();
            let mut o = d.items.borrow_mut();
            if di as usize + src.len() > o.len() || src.len() < n as usize {
                return net_err("System.ArgumentException", "Destination array was not long enough. Check the destination index, length, and the array's lower bounds. (Parameter 'destinationArray')");
            }
            for (i, x) in src.into_iter().enumerate() {
                o[di as usize + i] = x;
            }
            Value::Empty
        }
        ("binarysearch", 2) => return sh.call_member(&Value::list(ArrKind::List, Ty::Object, arr.items.borrow().clone()), "BinarySearch", &a[1..]).map(Some),
        ("find" | "findall" | "findindex" | "findlast" | "exists" | "trueforall", 2) => {
            let v = sh.call_member(&Value::list(ArrKind::List, Ty::Object, arr.items.borrow().clone()), l, &a[1..])?;
            if l == "findall" { Value::array(v.to_vec()) } else { v }
        }
        ("foreach" | "convertall", 2) => {
            let Value::Block(b) = &a[1] else { return Ok(None) };
            let mut o = Vec::new();
            for x in arr.items.borrow().clone() {
                o.push(sh.call_block_with(b, Some(x.clone()), &[x])?);
            }
            if l == "foreach" { Value::Empty } else { Value::array(o) }
        }
        _ => return Ok(None),
    }))
}

fn enum_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let Some(Value::Type(t)) = a.first() else { return Ok(None) };
    let Ty::Enum(d) = &**t else {
        return net_err("System.ArgumentException", "Type provided must be an Enum. (Parameter 'enumType')");
    };
    Ok(Some(match (l, a.len()) {
        ("getnames", 1) => Value::strings(d.members.iter().map(|m| m.0.clone())),
        ("getvalues", 1) => Value::typed_array((**t).clone(), d.members.iter().map(|m| Value::Enum(d.clone(), m.1)).collect()),
        ("getname", 2) => match a[1].as_i64() {
            Some(n) => Value::opt_str(d.members.iter().find(|m| m.1 == n).map(|m| m.0.clone())),
            None => Value::Null,
        },
        ("parse", 2 | 3) => {
            let ci = a.last().is_some_and(|v| matches!(v, Value::Bool(true)));
            parse_enum(sh, &Ty::Enum(d.clone()), &d, &s(a, 1), ci)?
        }
        ("tryparse", 3 | 4) => {
            let v = d.parse(&s(a, 1));
            set_ref(a.last(), Value::Enum(d.clone(), v.unwrap_or(0)));
            Value::Bool(v.is_some())
        }
        ("isdefined", 2) => Value::Bool(match &a[1] {
            Value::Str(x) => d.members.iter().any(|m| *m.0 == **x),
            v => v.as_i64().is_some_and(|n| d.members.iter().any(|m| m.1 == n)),
        }),
        ("toobject", 2) => Value::Enum(d.clone(), int(sh, a, 1)?),
        ("getunderlyingtype", 1) => Value::Type(Rc::new(d.underlying.clone())),
        _ => return Ok(None),
    }))
}

fn environment(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    Ok(Some(match (l, a.len()) {
        ("getenvironmentvariable", 1) => Value::opt_str(std::env::var(&*s(a, 0)).ok()),
        ("getenvironmentvariable", 2) => match s(a, 1).to_ascii_lowercase().as_str() {
            "process" | "0" => Value::opt_str(std::env::var(&*s(a, 0)).ok()),
            sc => Value::opt_str(crate::provider::env_scope(sc == "machine" || sc == "2").into_iter().find(|v| v.0.eq_ignore_ascii_case(&s(a, 0))).map(|v| v.1)),
        },
        ("setenvironmentvariable", 2 | 3) => {
            let sc = s(a, 2).to_ascii_lowercase();
            if a.len() == 3 && sc != "process" && sc != "0" {
                crate::provider::set_env_scope(sc == "machine" || sc == "2", &s(a, 0), &s(a, 1))?;
                return Ok(Some(Value::Empty));
            }
            if s(a, 1).is_empty() { std::env::remove_var(&*s(a, 0)) } else { std::env::set_var(&*s(a, 0), &*s(a, 1)) }
            sh.state.command_epoch += 1;
            Value::Empty
        }
        ("getenvironmentvariables", 0 | 1) => {
            let h = PsHash::table();
            let sc = s(a, 0).to_ascii_lowercase();
            if a.is_empty() || sc == "process" {
                std::env::vars().for_each(|(k, v)| h.set_str(&k, Value::string(v)));
            } else {
                crate::provider::env_scope(sc == "machine").into_iter().for_each(|(k, v)| h.set_str(&k, Value::string(v)));
            }
            Value::hash(h)
        }
        ("expandenvironmentvariables", 1) => Value::string(crate::provider::expand_env(&s(a, 0))),
        ("getfolderpath", 1 | 2) => Value::string(crate::provider::special_folder(&s(a, 0)).unwrap_or_default()),
        ("getlogicaldrives", 0) => Value::strings(crate::provider::logical_drives()),
        ("getcommandlineargs", 0) => Value::strings(std::env::args()),
        ("exit", 0 | 1) => return Err(Flow::Exit(int(sh, a, 0)? as i32)),
        ("failfast", _) => return Err(Flow::Exit(-1)),
        _ => return Ok(None),
    }))
}

/// Resolves `.` and `..` without touching the disk.
pub fn full_path(p: &str, base: &str) -> String {
    let p = p.replace('/', "\\");
    let b = p.as_bytes();
    let abs = if p.starts_with("\\\\") {
        p
    } else if b.len() >= 3 && b[1] == b':' && b[2] == b'\\' {
        p
    } else if b.len() >= 2 && b[1] == b':' {
        format!("{}\\{}", if base[..2.min(base.len())].eq_ignore_ascii_case(&p[..2]) { base.trim_end_matches('\\') } else { &p[..2] }, &p[2..])
    } else if p.starts_with('\\') {
        format!("{}{p}", root_of(base).trim_end_matches('\\'))
    } else {
        format!("{}\\{p}", base.trim_end_matches('\\'))
    };
    let root = root_of(&abs);
    let mut parts: Vec<&str> = Vec::new();
    for s in abs[root.len().min(abs.len())..].split('\\') {
        match s {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s.trim_end_matches(['.', ' ']).trim_end_matches('\0')),
        }
    }
    let trail = abs.ends_with('\\') && !parts.is_empty();
    let mut o = format!("{}{}{}", root, if root.ends_with('\\') || parts.is_empty() { "" } else { "\\" }, parts.join("\\"));
    if trail {
        o.push('\\');
    }
    o
}

fn path_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    let p = s(a, 0);
    let name_at = |p: &str| p.rfind(['\\', '/', ':']).map_or(0, |i| i + 1);
    let ext_at = |p: &str| p.rfind('.').filter(|i| *i >= name_at(p));
    Ok(Some(match (l, a.len()) {
        ("combine", _) => {
            let parts = if let [Value::Array(x)] = a { x.items.borrow().clone() } else { a.to_vec() };
            let mut o = String::new();
            for x in &parts {
                let x = x.to_str();
                if x.is_empty() {
                    continue;
                }
                if o.is_empty() || x.starts_with(['\\', '/']) || x.as_bytes().get(1) == Some(&b':') {
                    o = x.to_string();
                } else {
                    if !o.ends_with(['\\', '/', ':']) {
                        o.push('\\');
                    }
                    o.push_str(&x);
                }
            }
            Value::string(o)
        }
        ("join", _) => {
            let mut o = String::new();
            for x in a.iter().map(|x| x.to_str()).filter(|x| !x.is_empty()) {
                if !o.is_empty() && !o.ends_with(['\\', '/']) && !x.starts_with(['\\', '/']) {
                    o.push('\\');
                }
                o.push_str(&x);
            }
            Value::string(o)
        }
        _ if a.is_empty() => match l {
            "gettemppath" => Value::string(temp_dir()),
            "gettempfilename" => {
                let f = format!("{}tmp{}.tmp", temp_dir(), &num::fmt_guid(&new_guid())[..6]);
                io(fs::write(&f, b""), &f)?;
                Value::string(f)
            }
            "getrandomfilename" => {
                let g = num::fmt_guid(&new_guid()).replace('-', "");
                Value::string(format!("{}.{}", &g[..8], &g[8..11]))
            }
            "getinvalidfilenamechars" => Value::typed_array(Ty::Char, "\"<>|\0".chars().chain((1..32).map(|c| c as u8 as char)).chain(":*?\\/".chars()).map(Value::Char).collect()),
            "getinvalidpathchars" => Value::typed_array(Ty::Char, "|\0".chars().chain((1..32).map(|c| c as u8 as char)).map(Value::Char).collect()),
            _ => return Ok(None),
        },
        ("getfilename", 1) => Value::str(&p[name_at(&p)..]),
        ("getfilenamewithoutextension", 1) => Value::str(&p[name_at(&p)..ext_at(&p).unwrap_or(p.len())]),
        ("getextension", 1) => Value::str(ext_at(&p).filter(|i| i + 1 < p.len()).map_or("", |i| &p[i..])),
        ("hasextension", 1) => Value::Bool(ext_at(&p).is_some_and(|i| i + 1 < p.len())),
        ("changeextension", 2) => {
            let stem = &p[..ext_at(&p).unwrap_or(p.len())];
            let e = s(a, 1);
            Value::string(if a[1].is_null() { stem.to_string() } else { format!("{stem}{}{e}", if e.starts_with('.') { "" } else { "." }) })
        }
        ("getdirectoryname", 1) => {
            let root = root_of(&p.replace('/', "\\"));
            let q = p.replace('/', "\\");
            if q.len() <= root.len() {
                Value::Null
            } else {
                let i = q.rfind('\\').unwrap_or(0);
                Value::str(&q[..i.max(root.len())])
            }
        }
        ("getpathroot", 1) => Value::string(if p.as_bytes().get(1) == Some(&b':') && p.len() == 2 { p.to_string() } else { root_of(&p) }),
        ("ispathrooted" | "ispathfullyqualified", 1) => {
            let b = p.as_bytes();
            let drive = b.len() >= 2 && b[1] == b':';
            Value::Bool(if l == "ispathrooted" { drive || p.starts_with(['\\', '/']) } else { drive && b.len() > 2 && matches!(b[2], b'\\' | b'/') || p.starts_with("\\\\") })
        }
        ("getfullpath", 1 | 2) => {
            let base = if a.len() == 2 { s(a, 1).to_string() } else { sh.fs_location() };
            Value::string(full_path(&p, &base))
        }
        ("getrelativepath", 2) => {
            let loc = sh.fs_location();
            let (f, t) = (full_path(&p, &loc), full_path(&s(a, 1), &loc));
            Value::string(relative_path(&f, &t))
        }
        ("exists", 1) => Value::Bool(!p.is_empty() && Path::new(&sh.resolve_fs_path(&p)).exists()),
        ("trimendingdirectoryseparator", 1) => Value::str(p.trim_end_matches(['\\', '/'])),
        ("endsindirectoryseparator", 1) => Value::Bool(p.ends_with(['\\', '/'])),
        _ => return Ok(None),
    }))
}
pub fn temp_dir() -> String {
    let t = std::env::temp_dir().to_string_lossy().into_owned();
    if t.ends_with('\\') { t } else { format!("{t}\\") }
}
pub fn relative_path(from: &str, to: &str) -> String {
    if !root_of(from).eq_ignore_ascii_case(&root_of(to)) {
        return to.to_string();
    }
    let f: Vec<&str> = from.split('\\').filter(|s| !s.is_empty()).collect();
    let t: Vec<&str> = to.split('\\').filter(|s| !s.is_empty()).collect();
    let n = f.iter().zip(&t).take_while(|(a, b)| eq_ci(a, b)).count();
    let mut o: Vec<&str> = vec![".."; f.len() - n];
    o.extend(&t[n..]);
    if o.is_empty() { ".".into() } else { o.join("\\") }
}

fn enc_arg(a: &[Value], i: usize) -> Option<Enc> {
    a.get(i).and_then(Enc::from_value)
}

fn file_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    if a.is_empty() {
        return Ok(None);
    }
    // .NET resolves against the process directory; the shell keeps both in sync.
    let p = sh.resolve_fs_path(&s(a, 0));
    let pp = Path::new(&p);
    let read = |p: &str| -> R<Vec<u8>> {
        match fs::read(p) {
            Ok(b) => Ok(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !Path::new(p).parent().is_some_and(|d| d.exists()) => net_err("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'.")),
            Err(e) => io(Err(e), p),
        }
    };
    let text = |b: Vec<u8>, e: Option<Enc>| match (crate::encoding::detect_bom(&b), e) {
        (None, Some(e)) => e.decode(&b),
        _ => crate::encoding::decode_auto(&b),
    };
    let lines = |v: &Value| -> String {
        let mut o = String::new();
        for x in v.to_vec() {
            o.push_str(&x.to_str());
            o.push_str("\r\n");
        }
        o
    };
    let put = |b: Vec<u8>, append: bool, e: Enc| -> R<()> {
        use std::io::Write;
        let fresh = !append || !pp.exists() || pp.metadata().is_ok_and(|m| m.len() == 0);
        let mut o = fs::OpenOptions::new();
        o.create(true).write(true);
        if append {
            o.append(true)
        } else {
            o.truncate(true)
        };
        let mut f = match o.open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return net_err("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'.")),
            Err(e) => return io(Err(e), &p),
        };
        if fresh {
            io(f.write_all(e.bom()), &p)?;
        }
        io(f.write_all(&b), &p)
    };
    let item = |p: &str| FsItem::value(p, None);
    Ok(Some(match (l, a.len()) {
        ("exists", 1) => Value::Bool(!s(a, 0).is_empty() && pp.is_file()),
        ("readalltext", 1 | 2) => Value::string(text(read(&p)?, enc_arg(a, 1))),
        ("readalllines" | "readlines", 1 | 2) => {
            let t = text(read(&p)?, enc_arg(a, 1));
            Value::typed_array(Ty::String, t.lines().map(Value::str).collect())
        }
        ("readallbytes", 1) => Value::bytes(&read(&p)?),
        ("writealltext", 2 | 3) | ("appendalltext", 2 | 3) => {
            let e = enc_arg(a, 2).unwrap_or(Enc::Utf8);
            put(e.encode(&s(a, 1)), l == "appendalltext", e)?;
            Value::Empty
        }
        ("writealllines", 2 | 3) | ("appendalllines", 2 | 3) => {
            let e = enc_arg(a, 2).unwrap_or(Enc::Utf8);
            put(e.encode(&lines(&a[1])), l == "appendalllines", e)?;
            Value::Empty
        }
        ("writeallbytes" | "appendallbytes", 2) => {
            let b = bytes(sh, &a[1])?;
            put(b, l == "appendallbytes", Enc::Utf8)?;
            Value::Empty
        }
        ("delete", 1) => {
            if pp.exists() {
                io(fs::remove_file(pp), &p)?;
            }
            Value::Empty
        }
        ("copy", 2 | 3) => {
            let d = sh.resolve_fs_path(&s(a, 1));
            if Path::new(&d).exists() && !a.get(2).is_some_and(|v| v.truthy()) {
                return net_err("System.IO.IOException", format!("The file '{d}' already exists."));
            }
            io(fs::copy(pp, &d), &p)?;
            Value::Empty
        }
        ("move", 2 | 3) => {
            let d = sh.resolve_fs_path(&s(a, 1));
            if Path::new(&d).exists() && !a.get(2).is_some_and(|v| v.truthy()) {
                return net_err("System.IO.IOException", "Cannot create a file when that file already exists.");
            }
            io(fs::rename(pp, &d), &p)?;
            Value::Empty
        }
        ("replace", 3 | 4) => {
            let d = sh.resolve_fs_path(&s(a, 1));
            if !s(a, 2).is_empty() {
                let b = sh.resolve_fs_path(&s(a, 2));
                io(fs::copy(&d, &b), &d)?;
            }
            io(fs::rename(pp, &d), &p)?;
            Value::Empty
        }
        ("openread", 1) => Stream::open(&p, "open", "read")?,
        ("openwrite", 1) => Stream::open(&p, "openorcreate", "write")?,
        ("create", _) => Stream::open(&p, "create", "readwrite")?,
        ("open", 2..=4) => Stream::open(&p, &s(a, 1), &s(a, 2))?,
        ("opentext", 1) => Reader::open(&p, None)?,
        ("createtext", 1) => Writer::open(&p, false, Enc::Utf8)?,
        ("appendtext", 1) => Writer::open(&p, true, Enc::Utf8)?,
        ("getlastwritetime" | "getlastwritetimeutc" | "getcreationtime" | "getcreationtimeutc" | "getlastaccesstime" | "getlastaccesstimeutc" | "getattributes", 1) => {
            let i = item(&p);
            let Value::Native(x) = &i else { return Ok(None) };
            x.get(&l[3..]).unwrap_or(Value::Null)
        }
        ("setlastwritetime" | "setlastwritetimeutc" | "setcreationtime" | "setcreationtimeutc" | "setlastaccesstime" | "setlastaccesstimeutc" | "setattributes", 2) => {
            sh.set_member(&item(&p), &l[3..], a[1].clone())?;
            Value::Empty
        }
        ("createsymboliclink", 2) => {
            crate::provider::symlink(&s(a, 1), &p, Path::new(&*s(a, 1)).is_dir())?;
            item(&p)
        }
        ("resolvelinktarget", 2) => item(&p).as_native::<FsItem>().and_then(|f| f.link_target()).map_or(Value::Null, |t| item(&t)),
        _ => return Ok(None),
    }))
}

fn dir_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    if l == "getcurrentdirectory" {
        return Ok(Some(Value::string(sh.fs_location())));
    }
    if l == "getlogicaldrives" {
        return Ok(Some(Value::strings(crate::provider::logical_drives())));
    }
    if a.is_empty() {
        return Ok(None);
    }
    let p = sh.resolve_fs_path(&s(a, 0));
    let pp = PathBuf::from(&p);
    let missing = || net_err::<Option<Value>>("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'."));
    Ok(Some(match (l, a.len()) {
        ("exists", 1) => Value::Bool(!s(a, 0).is_empty() && pp.is_dir()),
        ("createdirectory", 1) => {
            io(fs::create_dir_all(&pp), &p)?;
            FsItem::value(&p, Some(true))
        }
        ("delete", 1 | 2) => {
            if !pp.is_dir() {
                return missing();
            }
            io(if a.get(1).is_some_and(|v| v.truthy()) { fs::remove_dir_all(&pp) } else { fs::remove_dir(&pp) }, &p)?;
            Value::Empty
        }
        ("move", 2) => {
            let d = sh.resolve_fs_path(&s(a, 1));
            io(fs::rename(&pp, &d), &p)?;
            Value::Empty
        }
        ("getfiles" | "getdirectories" | "getfilesystementries" | "enumeratefiles" | "enumeratedirectories" | "enumeratefilesystementries", _) => {
            let kind = if l.ends_with("files") { Some(false) } else if l.ends_with("directories") { Some(true) } else { None };
            Value::strings(list_dir(&p, a.get(1).map(|v| v.to_str()).as_deref(), a.get(2), kind)?)
        }
        ("getparent", 1) => pp.parent().map_or(Value::Null, |d| FsItem::value(&d.to_string_lossy(), Some(true))),
        ("getdirectoryroot", 1) => Value::string(root_of(&p)),
        ("setcurrentdirectory", 1) => {
            io(std::env::set_current_dir(&pp), &p)?;
            Value::Empty
        }
        _ if l.starts_with("get") || l.starts_with("set") || l == "createsymboliclink" => return file_static(sh, l, a),
        _ => return Ok(None),
    }))
}

fn console_static(sh: &mut Shell, l: &str, a: &[Value]) -> R<Option<Value>> {
    Ok(Some(match (l, a.len()) {
        ("writeline" | "write", _) => {
            let mut t = match a.len() {
                0 => String::new(),
                1 => sh.to_str(&a[0])?.to_string(),
                _ => crate::fmtstr::composite(&s(a, 0), &a[1..], &mut |v| v.to_string_lossy()).or_else(|e| net_err("System.FormatException", e))?,
            };
            if l == "writeline" {
                t.push_str("\r\n");
            }
            sh.host.write(&t);
            Value::Empty
        }
        ("readline", 0) => Value::opt_str(sh.host.read_line("")),
        ("readkey", 0 | 1) => crate::host::read_key(!a.first().is_some_and(|v| v.truthy())),
        ("read", 0) => Value::Int(sh.host.read_line("").and_then(|s| s.chars().next()).map_or(-1, |c| c as i32)),
        ("clear", 0) => {
            sh.host.write("\x1b[2J\x1b[3J\x1b[H");
            Value::Empty
        }
        ("beep", _) => {
            sh.host.write("\x07");
            Value::Empty
        }
        ("resetcolor", 0) => {
            sh.host.write("\x1b[0m");
            Value::Empty
        }
        ("setcursorposition", 2) => {
            let (x, y) = (int(sh, a, 0)?, int(sh, a, 1)?);
            sh.host.write(&format!("\x1b[{};{}H", y + 1, x + 1));
            Value::Empty
        }
        ("openstandardinput", _) => Value::native(Stream::memory(crate::host::read_all_stdin())),
        _ => return Ok(None),
    }))
}

pub fn html_encode(t: &str) -> String {
    let mut o = String::with_capacity(t.len());
    for c in t.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            '\u{a0}'..='\u{ff}' => o.push_str(&format!("&#{};", c as u32)),
            c => o.push(c),
        }
    }
    o
}
pub fn html_decode(t: &str) -> String {
    let mut o = String::with_capacity(t.len());
    let mut r = t;
    while let Some(i) = r.find('&') {
        o.push_str(&r[..i]);
        r = &r[i..];
        let end = r.find(';').filter(|e| *e < 12);
        let hit = end.and_then(|e| {
            let n = &r[1..e];
            let c = match n {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => '\u{a0}',
                "copy" => '©',
                "reg" => '®',
                "euro" => '€',
                "auml" => 'ä',
                "ouml" => 'ö',
                "uuml" => 'ü',
                "Auml" => 'Ä',
                "Ouml" => 'Ö',
                "Uuml" => 'Ü',
                "szlig" => 'ß',
                "ndash" => '–',
                "mdash" => '—',
                "hellip" => '…',
                _ => {
                    let d = n.strip_prefix('#')?;
                    let u = match d.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok()?,
                        None => d.parse().ok()?,
                    };
                    char::from_u32(u)?
                }
            };
            Some((c, e + 1))
        });
        match hit {
            Some((c, n)) => {
                o.push(c);
                r = &r[n..];
            }
            None => {
                o.push('&');
                r = &r[1..];
            }
        }
    }
    o.push_str(r);
    o
}

// ---- constructors ----------------------------------------------------------------------------

pub fn construct(sh: &mut Shell, t: &Rc<Ty>, a: &[Value]) -> Option<R<Value>> {
    let r = (|| -> R<Option<Value>> {
        let items_of = |v: Option<&Value>| match v {
            Some(v) if !v.is_number() => v.to_vec(),
            _ => vec![],
        };
        Ok(Some(match &**t {
            Ty::Named(n) if n.contains("[,") => {
                let e = sh.resolve_type(&n[..n.rfind('[').unwrap()]).unwrap_or(Ty::Object);
                MdArray::create(sh, e, a)?
            }
            Ty::Object => Value::Obj(Rc::new(PsObject::custom())),
            Ty::PSObject => match a.first() {
                Some(Value::Hash(_)) => sh.convert(&a[0], &Ty::PSObject)?,
                Some(v) => v.clone(),
                None => Value::Obj(Rc::new(PsObject::custom())),
            },
            Ty::String => match (a.len(), a.first()) {
                (0, _) => Value::str(""),
                (2, Some(c)) if !matches!(c, Value::Array(_)) => Value::string(c.to_str().repeat(int(sh, a, 1)?.max(0) as usize)),
                (1, Some(Value::Array(x))) => Value::string(x.items.borrow().iter().map(|c| c.to_string_lossy()).collect()),
                (3, Some(Value::Array(x))) => {
                    let (i, n) = (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize);
                    Value::string(x.items.borrow().iter().skip(i).take(n).map(|c| c.to_string_lossy()).collect())
                }
                (_, Some(v)) => Value::Str(v.to_str()),
                _ => return Ok(None),
            },
            Ty::DateTime if a.len() == 1 && matches!(a[0], Value::Str(_)) => Value::Date(DateTime::new(int(sh, a, 0)?, Kind::Unspecified)),
            Ty::DateTime => {
                let n: Vec<i64> = (0..a.len().min(7)).map(|i| if a[i].is_number() { int(sh, a, i) } else { Ok(0) }).collect::<R<_>>()?;
                let kind = match a.last() {
                    Some(v) if matches!(v, Value::Enum(..)) || matches!(v, Value::Str(_)) => match v.to_str().to_ascii_lowercase().as_str() {
                        "utc" => Kind::Utc,
                        "local" => Kind::Local,
                        _ => Kind::Unspecified,
                    },
                    _ => Kind::Unspecified,
                };
                let bad = "Year, Month, and Day parameters describe an un-representable DateTime.";
                let d = match a.len() {
                    0 => Some(DateTime::new(0, kind)),
                    1 | 2 => Some(DateTime::new(n[0], kind)),
                    3..=5 => DateTime::ymd(n[0], n[1], n[2]),
                    _ => DateTime::ymd_hms(n[0], n[1], n[2], n[3], n[4], n[5]).and_then(|d| d.add_ticks(n.get(6).copied().unwrap_or(0) * 10_000)),
                };
                match d {
                    Some(d) => Value::Date(DateTime::new(d.ticks, kind)),
                    None => return net_err("System.ArgumentOutOfRangeException", bad),
                }
            }
            Ty::TimeSpan => {
                let n: Vec<i64> = (0..a.len()).map(|i| int(sh, a, i)).collect::<R<_>>()?;
                Value::Span(match n[..] {
                    [] => 0,
                    [t] => t,
                    [h, m, s] => h * TICKS_HOUR + m * TICKS_MIN + s * TICKS_SEC,
                    [d, h, m, s] => d * TICKS_DAY + h * TICKS_HOUR + m * TICKS_MIN + s * TICKS_SEC,
                    [d, h, m, s, ms, ..] => d * TICKS_DAY + h * TICKS_HOUR + m * TICKS_MIN + s * TICKS_SEC + ms * 10_000,
                    _ => return Ok(None),
                })
            }
            Ty::Guid => match a.first() {
                None => Value::Guid([0; 16]),
                Some(Value::Str(x)) => match sh.convert(&a[0], &Ty::Guid) {
                    Ok(g) => g,
                    Err(_) if x.trim().len() < 32 => return net_err("System.FormatException", "Unrecognized Guid format."),
                    Err(_) => return net_err("System.FormatException", "Guid should contain 32 digits with 4 dashes (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx)."),
                },
                Some(Value::Array(_)) => {
                    let b = bytes(sh, &a[0])?;
                    match <[u8; 16]>::try_from(b) {
                        Ok(b) => Value::Guid([b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
                        Err(_) => return net_err("System.ArgumentException", "Byte array for Guid must be exactly 16 bytes long. (Parameter 'b')"),
                    }
                }
                Some(v) => sh.convert(v, &Ty::Guid)?,
            },
            Ty::ArrayList => Value::list(ArrKind::ArrayList, Ty::Object, items_of(a.first())),
            Ty::List(e) => {
                let v = sh.convert_all(items_of(a.first()), e)?;
                Value::list(ArrKind::List, (**e).clone(), v)
            }
            Ty::Array(e) => {
                let mut n = Vec::new();
                for i in 0..a.len() {
                    n.push(int(sh, a, i)?.max(0) as usize);
                }
                match n[..] {
                    [n] => Value::typed_array((**e).clone(), vec![e.default_value(); n]),
                    [n, m] => Value::array((0..n).map(|_| Value::typed_array((**e).clone(), vec![e.default_value(); m])).collect()),
                    _ => return Ok(None),
                }
            }
            Ty::Hashtable | Ty::Ordered | Ty::Dictionary(_) => {
                let mut h = PsHash::new(match &**t {
                    Ty::Hashtable => HashKind::Hashtable,
                    Ty::Ordered => HashKind::Ordered,
                    _ => HashKind::Dictionary,
                });
                // `::new()` is case-sensitive unless a comparer says otherwise.
                h.ci = a.iter().any(|v| &*v.type_name() == "System.StringComparer" && simple_name(v).contains("ignorecase"));
                if let Ty::Dictionary(kv) = &**t {
                    h.kv = Some(Box::new((**kv).clone()));
                }
                if let Some(Value::Hash(o)) = a.first() {
                    for (k, v) in o.entries() {
                        h.set(k, v);
                    }
                }
                Value::hash(h)
            }
            Ty::BigInt if a.len() == 1 => match &a[0] {
                Value::Array(_) => Value::Big(Rc::new(num_bigint::BigInt::from_signed_bytes_le(&bytes(sh, &a[0])?))),
                v => sh.convert(v, &Ty::BigInt)?,
            },
            Ty::Decimal | Ty::Int | Ty::Long | Ty::Double | Ty::Bool | Ty::Byte | Ty::Char if a.len() < 2 => match a.first() {
                Some(v) => sh.convert(v, t)?,
                None => t.default_value(),
            },
            Ty::Nullable(e) => match a.first() {
                Some(v) => sh.convert(v, e)?,
                None => Value::Null,
            },
            Ty::Switch => Value::native(crate::script::SwitchParam(a.first().is_some_and(|v| v.truthy()))),
            Ty::Generic(n, e) => {
                let e0 = e.first().cloned().unwrap_or(Ty::Object);
                match &**n {
                    // Collections shared between threads come from an extension.
                    n if n.starts_with("System.Collections.Concurrent.") && !sh.ext.constructors.is_empty() => return Ok(None),
                    "System.Collections.Generic.HashSet" | "System.Collections.Generic.SortedSet" => {
                        let ci = a.iter().any(|v| &*v.type_name() == "System.StringComparer" && simple_name(v).contains("ignorecase"));
                        let o = SetObj::new(e0, n.ends_with("SortedSet"), ci);
                        for v in a.iter().filter(|v| &*v.type_name() != "System.StringComparer" && !v.is_number()) {
                            o.extend(sh, v)?;
                        }
                        Value::native(o)
                    }
                    "System.Collections.Generic.SortedDictionary" | "System.Collections.Generic.SortedList" | "System.Collections.Concurrent.ConcurrentDictionary" => {
                        let mut h = PsHash::new(if n.contains("Sorted") { HashKind::SortedDictionary } else { HashKind::Dictionary });
                        h.kv = Some(Box::new((e0, e.get(1).cloned().unwrap_or(Ty::Object))));
                        if let Some(Value::Hash(o)) = a.first() {
                            o.entries().into_iter().for_each(|(k, v)| h.set(k, v));
                            crate::members::sort_keys(&h);
                        }
                        Value::hash(h)
                    }
                    "System.Collections.Generic.KeyValuePair" => obj("System.Collections.Generic.KeyValuePair`2", [("Key", a.first().cloned().unwrap_or(Value::Null)), ("Value", a.get(1).cloned().unwrap_or(Value::Null))]),
                    "System.Tuple" => return static_method(sh, &Rc::new(Ty::Named("System.Tuple".into())), "Create", a).transpose(),
                    n if n.ends_with("Queue") || n.ends_with("Stack") || n.ends_with("ConcurrentBag") || n.ends_with("LinkedList") => Value::native(SeqObj { ty: t.full_name().into(), items: RefCell::new(sh.convert_all(items_of(a.first()), &e0)?.into()), elem: e0, lifo: n.ends_with("Stack") }),
                    n if n.ends_with("Collection") => {
                        let v = sh.convert_all(items_of(a.first()), &e0)?;
                        Value::list(ArrKind::List, e0, v)
                    }
                    _ => return Ok(None),
                }
            }
            Ty::Named(n) => return named(sh, n, a),
            _ => return Ok(None),
        }))
    })();
    r.transpose()
}

fn simple_name(v: &Value) -> String {
    match v {
        Value::Obj(o) => o.note("Name").map_or(String::new(), |n| n.to_string_lossy()),
        _ => String::new(),
    }
}

fn named(sh: &mut Shell, n: &str, a: &[Value]) -> R<Option<Value>> {
    if n.ends_with("Exception") {
        let m = match a.first() {
            Some(v) => v.to_str(),
            None => format!("Exception of type '{n}' was thrown.").into(),
        };
        // ArgumentException variants take the parameter name.
        let m: Rc<str> = match (n, a.len()) {
            ("System.ArgumentNullException", 1) => format!("Value cannot be null. (Parameter '{m}')").into(),
            ("System.ArgumentNullException" | "System.ArgumentOutOfRangeException", 2) => format!("{} (Parameter '{m}')", s(a, 1)).into(),
            ("System.ArgumentException", 2) if matches!(a[1], Value::Str(_)) => format!("{m} (Parameter '{}')", s(a, 1)).into(),
            ("System.ArgumentOutOfRangeException", 1) => format!("Specified argument was out of the range of valid values. (Parameter '{m}')").into(),
            _ => m,
        };
        let mut e = Exception::new(n, &m);
        e.inner = a.iter().skip(1).find(|v| crate::interp::is_exception(v)).cloned();
        return Ok(Some(Value::native(e)));
    }
    let path = |sh: &mut Shell| sh.resolve_fs_path(&s(a, 0));
    Ok(Some(match n {
        "System.Text.StringBuilder" => Value::native(StringBuilder(RefCell::new(match a.first() {
            Some(v) if !v.is_number() => v.to_string_lossy(),
            _ => String::new(),
        }))),
        "System.Random" => Value::native(RandomObj(RefCell::new(if a.is_empty() { Rng::System } else { Rng::seeded(int(sh, a, 0)? as i32) }))),
        "System.Diagnostics.Stopwatch" => Value::native(Stopwatch::new(false)),
        "System.Text.RegularExpressions.Regex" => RegexObj::create(&s(a, 0), opts_of(a.get(1)))?,
        "System.Version" => match a.len() {
            0 => Value::native(VersionObj([0, 0, -1, -1])),
            1 => match VersionObj::parse(&s(a, 0)) {
                Some(v) => Value::native(v),
                None => return net_err("System.ArgumentException", "Version string portion was too short or too long. (Parameter 'version')"),
            },
            k => {
                let mut v = [-1; 4];
                for (i, x) in v.iter_mut().enumerate().take(k.min(4)) {
                    *x = int(sh, a, i)? as i32;
                }
                Value::native(VersionObj(v))
            }
        },
        "System.Management.Automation.CommandMetadata" if a.len() == 1 => crate::proxy::Metadata::new(sh, &a[0])?,
        "System.Management.Automation.SemanticVersion" => {
            let bad = |n: &str| net_err("System.Management.Automation.PSArgumentException", format!("Cannot process argument because the value of argument \"{n}\" is not valid. Change the value of the \"{n}\" argument and run the operation again."));
            match a {
                [Value::Null] => return net_err("System.Management.Automation.PSArgumentNullException", "Cannot process argument because the value of argument \"version\" is null. Change the value of argument \"version\" to a non-null value."),
                [v] if v.as_native::<VersionObj>().is_some() => match super::text::semver_from(v) {
                    Some(v) => Value::native(v),
                    None => return bad("version"),
                },
                [v] if !v.is_number() => super::text::semver(&v.to_str())?,
                _ => {
                    let mut n = [0; 3];
                    for (i, k) in ["major", "minor", "patch"].iter().enumerate().take(a.len()) {
                        n[i] = int(sh, a, i)? as i32;
                        if n[i] < 0 {
                            return bad(k);
                        }
                    }
                    let (mut pre, mut build) = (s(a, 3).to_string(), s(a, 4).to_string());
                    let label = |t: &str| t.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'));
                    if a.len() == 4 {
                        // One label holds both parts.
                        let t = std::mem::take(&mut pre);
                        let (p, b) = t.split_once('+').unwrap_or((&t, ""));
                        if !label(p) || !label(b) || t.ends_with('+') {
                            return net_err("System.FormatException", "label");
                        }
                        (pre, build) = (p.into(), b.into());
                    } else if !label(&pre) {
                        return net_err("System.FormatException", "preReleaseLabel");
                    } else if !label(&build) {
                        return net_err("System.FormatException", "buildLabel");
                    }
                    Value::native(SemVer { major: n[0], minor: n[1], patch: n[2], pre, build })
                }
            }
        }
        "System.Uri" => match a.len() {
            1 => {
                let u = UriObj::new(&s(a, 0));
                if !u.absolute {
                    return net_err("System.UriFormatException", "Invalid URI: The format of the URI could not be determined.");
                }
                Value::native(u)
            }
            2 => match a[0].as_native::<UriObj>() {
                Some(b) => Value::native(b.join(&s(a, 1))),
                None if UriObj::new(&s(a, 0)).absolute && !["relative", "absolute", "relativeorabsolute"].contains(&s(a, 1).to_ascii_lowercase().as_str()) => Value::native(UriObj::new(&s(a, 0)).join(&s(a, 1))),
                None => Value::native(UriObj::new(&s(a, 0))),
            },
            _ => return Ok(None),
        },
        "System.UriBuilder" => {
            let u = UriObj::new(&s(a, 0));
            let o = PsObject::typed("System.UriBuilder");
            for (k, v) in [("Scheme", Value::str(&u.scheme)), ("UserName", Value::str(&u.user)), ("Host", Value::str(&u.host)), ("Port", Value::Int(u.port)), ("Path", Value::str(&u.path)), ("Query", Value::str(&u.query)), ("Fragment", Value::str(&u.fragment))] {
                o.members.borrow_mut().set(k.into(), Member::Prop(v));
            }
            let get = sh.parse("[uri]($this.Scheme + '://' + $(if ($this.UserName) { $this.UserName + '@' }) + $this.Host + $(if ($this.Port -gt 0 -and -not (($this.Scheme -eq 'https' -and $this.Port -eq 443) -or ($this.Scheme -eq 'http' -and $this.Port -eq 80))) { ':' + $this.Port }) + $(if ($this.Path.StartsWith('/')) { $this.Path } else { '/' + $this.Path }) + $(if ($this.Query) { '?' + $this.Query.TrimStart('?') }) + $this.Fragment)", None)?;
            o.members.borrow_mut().set("Uri".into(), Member::Script { get: Some(crate::script::ScriptBlock::new(get)), set: None });
            let ts = sh.parse("$this.Uri.AbsoluteUri", None)?;
            o.members.borrow_mut().set("ToString".into(), Member::Method(crate::script::ScriptBlock::new(ts)));
            Value::Obj(Rc::new(o))
        }
        "System.IO.FileInfo" => FsItem::value(&path(sh), Some(false)),
        "System.IO.DirectoryInfo" => FsItem::value(&path(sh), Some(true)),
        "System.IO.DriveInfo" => crate::provider::drive_info(&s(a, 0)),
        "System.IO.MemoryStream" => Value::native(Stream::memory(match a.first() {
            Some(v) if !v.is_number() => bytes(sh, v)?,
            _ => vec![],
        })),
        "System.IO.FileStream" => {
            let p = path(sh);
            Stream::open(&p, &s(a, 1), &s(a, 2))?
        }
        "System.IO.StringReader" => Reader::text(s(a, 0).to_string(), "System.IO.StringReader"),
        // Streams of other crates bring their own readers and writers.
        "System.IO.StreamReader" | "System.IO.StreamWriter" if matches!(&a[0], Value::Native(_)) && a[0].as_native::<Stream>().is_none() && a[0].as_native::<FsItem>().is_none() => return Ok(None),
        "System.IO.StreamReader" => match a[0].as_native::<Stream>() {
            Some(x) => {
                let b = io(x.read_all(), "stream")?;
                Reader::text(enc_arg(a, 1).map_or_else(|| crate::encoding::decode_auto(&b), |e| e.decode(&b)), "System.IO.StreamReader")
            }
            None => {
                let p = path(sh);
                Reader::open(&p, enc_arg(a, 1))?
            }
        },
        "System.IO.StringWriter" => Writer::string(),
        "System.IO.StreamWriter" => match a[0].as_native::<Stream>() {
            Some(_) => Writer::on_stream(a[0].clone(), enc_arg(a, 1).unwrap_or(Enc::Utf8)),
            None => {
                let p = path(sh);
                Writer::open(&p, a.get(1).is_some_and(|v| v.truthy()), enc_arg(a, 2).unwrap_or(Enc::Utf8))?
            }
        },
        "System.Text.UTF8Encoding" => Value::native(EncodingObj(if a.first().is_some_and(|v| v.truthy()) { Enc::Utf8Bom } else { Enc::Utf8 })),
        "System.Text.UnicodeEncoding" => Value::native(EncodingObj(if a.first().is_some_and(|v| v.truthy()) { Enc::Utf16Be } else { Enc::Utf16Le })),
        "System.Text.ASCIIEncoding" => Value::native(EncodingObj(Enc::Ascii)),
        "System.Text.UTF32Encoding" => Value::native(EncodingObj(Enc::Utf32Le)),
        "System.Globalization.CultureInfo" => match crate::culture::get(&s(a, 0)) {
            Some(c) => Value::native(CultureObj(c)),
            None => return net_err("System.Globalization.CultureNotFoundException", format!("Culture is not supported. (Parameter 'name')\n{} is an invalid culture identifier.", s(a, 0))),
        },
        "System.DateTimeOffset" => match a.len() {
            1 | 2 => {
                let Value::Date(d) = sh.convert(&a[0], &Ty::DateTime)? else { return Ok(None) };
                let mut o = DateOffset::from_date(&d);
                if let Some(Value::Span(t)) = a.get(1) {
                    o.offset = *t;
                }
                Value::native(o)
            }
            7 | 8 => {
                let mut n = [0; 6];
                for (i, x) in n.iter_mut().enumerate() {
                    *x = int(sh, a, i)?;
                }
                let Some(d) = DateTime::ymd_hms(n[0], n[1], n[2], n[3], n[4], n[5]) else { return net_err("System.ArgumentOutOfRangeException", "Year, Month, and Day parameters describe an un-representable DateTime.") };
                let Some(Value::Span(o)) = a.last() else { return Ok(None) };
                Value::native(DateOffset { ticks: d.ticks, offset: *o })
            }
            _ => return Ok(None),
        },
        "System.Net.IPAddress" => match &a[0] {
            Value::Array(_) => {
                let b = bytes(sh, &a[0])?;
                match b.len() {
                    4 => Value::native(IpObj(<[u8; 4]>::try_from(b).unwrap().into())),
                    16 => Value::native(IpObj(<[u8; 16]>::try_from(b).unwrap().into())),
                    _ => return net_err("System.ArgumentException", "An invalid IP address was specified. (Parameter 'address')"),
                }
            }
            _ => Value::native(IpObj((int(sh, a, 0)? as u32).to_le_bytes().into())),
        },
        "System.Net.IPEndPoint" => obj("System.Net.IPEndPoint", [("Address", a[0].clone()), ("Port", a.get(1).cloned().unwrap_or(Value::Int(0))), ("ToString", Value::string(format!("{}:{}", s(a, 0), s(a, 1))))]),
        "System.Security.SecureString" => Value::native(Secure::new("")),
        "System.Management.Automation.PSCredential" => {
            let p = match a.get(1).and_then(|v| v.as_native::<Secure>()) {
                Some(x) => x.reveal(),
                None => return Ok(None),
            };
            Value::native(Credential { user: s(a, 0), pass: p.into() })
        }
        "System.Net.NetworkCredential" => obj("System.Net.NetworkCredential", [
            ("UserName", Value::Str(s(a, 0))),
            ("Password", match a.get(1).and_then(|v| v.as_native::<Secure>()) {
                Some(x) => Value::string(x.reveal()),
                None => Value::Str(s(a, 1)),
            }),
            ("SecurePassword", match a.get(1) {
                Some(v) if v.as_native::<Secure>().is_some() => v.clone(),
                _ => Value::native(Secure::new(&s(a, 1))),
            }),
            ("Domain", Value::Str(s(a, 2))),
        ]),
        "System.Management.Automation.PSNoteProperty" | "System.Management.Automation.PSVariable" | "System.Management.Automation.PSVariableProperty" => obj(n, [("Name", Value::Str(s(a, 0))), ("Value", a.get(1).cloned().unwrap_or(Value::Null))]),
        "System.Management.Automation.PSScriptProperty" => obj(n, [("Name", Value::Str(s(a, 0))), ("GetterScript", a.get(1).cloned().unwrap_or(Value::Null)), ("SetterScript", a.get(2).cloned().unwrap_or(Value::Null))]),
        "System.Management.Automation.PSScriptMethod" => obj(n, [("Name", Value::Str(s(a, 0))), ("Script", a.get(1).cloned().unwrap_or(Value::Null))]),
        "System.Management.Automation.PSAliasProperty" => obj(n, [("Name", Value::Str(s(a, 0))), ("ReferencedMemberName", Value::Str(s(a, 1)))]),
        "System.Management.Automation.WarningRecord" | "System.Management.Automation.VerboseRecord" | "System.Management.Automation.DebugRecord" if !a.is_empty() => {
            crate::pipeline::message_record(n.rsplit('.').next().unwrap().trim_end_matches("Record"), &a.last().unwrap().to_str())
        }
        "System.Management.Automation.ErrorRecord" => {
            if a.len() < 4 {
                return no_overload("new", a.len());
            }
            let ex = if crate::interp::is_exception(&a[0]) { a[0].clone() } else { Value::native(Exception::new("System.Exception", &s(a, 0))) };
            let cat = match &a[2] {
                Value::Enum(..) | Value::Str(_) => a[2].to_str(),
                v => crate::types::enum_int("System.Management.Automation.ErrorCategory", v.as_i64().unwrap_or(0)).to_str(),
            };
            Value::native(crate::error::ErrorRecord::from_exception(ex, &s(a, 1), &cat, a[3].clone()))
        }
        "System.Management.Automation.CompletionResult" => obj(n, [
            ("CompletionText", Value::Str(s(a, 0))),
            ("ListItemText", Value::Str(if a.len() > 1 { s(a, 1) } else { s(a, 0) })),
            ("ResultType", match a.get(2) {
                Some(v) => enum_value("System.Management.Automation.CompletionResultType", &v.to_str()),
                None => enum_value("System.Management.Automation.CompletionResultType", "Text"),
            }),
            ("ToolTip", Value::Str(if a.len() > 3 { s(a, 3) } else { s(a, 0) })),
        ]),
        "System.Management.Automation.WildcardPattern" => obj(n, [("Pattern", Value::Str(s(a, 0)))]),
        "System.Management.Automation.RuntimeDefinedParameter" => obj(n, [("Name", Value::Str(s(a, 0))), ("ParameterType", a.get(1).cloned().unwrap_or(Value::Null)), ("Value", Value::Null), ("IsSet", Value::Bool(false)), ("Attributes", a.get(2).cloned().unwrap_or_else(|| Value::list(ArrKind::List, Ty::Object, vec![])))]),
        "System.Management.Automation.RuntimeDefinedParameterDictionary" => Value::hash(PsHash::table()),
        "System.Management.Automation.ParameterAttribute" => obj(n, [("Mandatory", Value::Bool(false)), ("Position", Value::Int(i32::MIN)), ("ParameterSetName", Value::str("__AllParameterSets")), ("HelpMessage", Value::Null), ("ValueFromPipeline", Value::Bool(false)), ("ValueFromPipelineByPropertyName", Value::Bool(false)), ("ValueFromRemainingArguments", Value::Bool(false)), ("DontShow", Value::Bool(false))]),
        "System.Management.Automation.ValidateRangeAttribute" => obj(n, [("MinRange", a.first().cloned().unwrap_or(Value::Null)), ("MaxRange", a.get(1).cloned().unwrap_or(Value::Null))]),
        "System.Management.Automation.ValidatePatternAttribute" => obj(n, [("RegexPattern", Value::Str(s(a, 0)))]),
        "System.Management.Automation.ValidateNotNullAttribute" | "System.Management.Automation.ValidateNotNullOrEmptyAttribute" => obj(n, []),
        "System.Management.Automation.AliasAttribute" => obj(n, [("AliasNames", Value::array(a.to_vec()))]),
        "System.Management.Automation.ValidateSetAttribute" => obj(n, [("ValidValues", Value::array(if let [Value::Array(x)] = a { x.items.borrow().clone() } else { a.to_vec() }))]),
        "System.Collections.Queue" | "System.Collections.Stack" => Value::native(SeqObj { ty: n.into(), elem: Ty::Object, lifo: n.ends_with("Stack"), items: RefCell::new(a.first().filter(|v| !v.is_number()).map(|v| v.to_vec()).unwrap_or_default().into()) }),
        "System.Collections.SortedList" => Value::hash(PsHash::new(HashKind::SortedDictionary)),
        "System.Collections.Specialized.StringCollection" => Value::list(ArrKind::List, Ty::String, vec![]),
        "System.Collections.DictionaryEntry" => crate::members::dict_entry(a.first().cloned().unwrap_or(Value::Null), a.get(1).cloned().unwrap_or(Value::Null)),
        "System.Management.Automation.Host.ChoiceDescription" => obj(n, [("Label", Value::Str(s(a, 0))), ("HelpMessage", Value::Str(s(a, 1)))]),
        "System.Management.Automation.Host.Coordinates" | "System.Management.Automation.Host.Size" | "System.Management.Automation.Host.Rectangle" => {
            let v = (0..a.len()).map(|i| int(sh, a, i).map(|n| n as i32)).collect::<R<Vec<_>>>()?;
            match HostNums::make(n, &v) {
                Some(v) => v,
                None => return Ok(None),
            }
        }
        "System.IntPtr" => Value::Long(int(sh, a, 0)?),
        "System.Diagnostics.ProcessStartInfo" => {
            let o = PsObject::typed(n);
            for (k, v) in [
                ("FileName", Value::Str(s(a, 0))),
                ("Arguments", Value::Str(s(a, 1))),
                ("ArgumentList", Value::list(ArrKind::List, Ty::String, vec![])),
                ("WorkingDirectory", Value::str("")),
                ("UseShellExecute", Value::Bool(false)),
                ("RedirectStandardOutput", Value::Bool(false)),
                ("RedirectStandardError", Value::Bool(false)),
                ("RedirectStandardInput", Value::Bool(false)),
                ("CreateNoWindow", Value::Bool(false)),
                ("Verb", Value::str("")),
                ("WindowStyle", crate::types::enum_value("System.Diagnostics.ProcessWindowStyle", "Normal")),
                ("UserName", Value::str("")),
                ("Domain", Value::str("")),
                ("Password", Value::Null),
                ("PasswordInClearText", Value::Null),
                ("LoadUserProfile", Value::Bool(false)),
                ("StandardInputEncoding", Value::Null),
                ("StandardOutputEncoding", Value::Null),
                ("StandardErrorEncoding", Value::Null),
                ("ErrorDialog", Value::Bool(false)),
            ] {
                o.members.borrow_mut().set(k.into(), Member::Prop(v));
            }
            let env = Rc::new(PsHash::table());
            for (k, v) in std::env::vars_os() {
                env.set_str(&k.to_string_lossy(), Value::string(v.to_string_lossy().into_owned()));
            }
            for k in ["Environment", "EnvironmentVariables"] {
                o.members.borrow_mut().set(k.into(), Member::Prop(Value::Hash(env.clone())));
            }
            Value::Obj(Rc::new(o))
        }
        _ => return Ok(None),
    }))
}
