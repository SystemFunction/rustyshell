//! Get-ComputerInfo and Get-HotFix.

use crate::cim::prepare;
use crate::com;
use crate::sid::Sid;
use crate::wmi::{coerce, CimInstance, CimTy, Conn, Origin, Target};
use crate::wmiaccel;
use rsh_core::datetime::{DateTime, Kind, TICKS_SEC};
use rsh_core::error::ErrorRecord;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_def, enum_int, Ty};
use rsh_core::value::*;
use rustc_hash::FxHashMap;
use std::rc::Rc;
use windows::core::HSTRING;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::*;

pub const COMMANDS: &[(&str, CmdletEntry)] = &[("get-computerinfo", CmdletEntry::Proc(computer_info)), ("get-hotfix", CmdletEntry::Proc(hot_fix))];

const DATA: &str = include_str!("../data/computerinfo.tsv");
const PS: &str = "Microsoft.PowerShell.Commands.";
const VERSION_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

// ---- registry ------------------------------------------------------------------

/// A text or number value; other kinds are not read.
fn reg(root: HKEY, key: &str, name: &str) -> Option<Value> {
    let (k, n) = (HSTRING::from(key), HSTRING::from(name));
    let mut buf = vec![0u8; 2048];
    let mut len = buf.len() as u32;
    let mut kind = REG_VALUE_TYPE::default();
    let r = unsafe { RegGetValueW(root, &k, &n, RRF_RT_REG_SZ | RRF_RT_REG_DWORD, Some(&mut kind), Some(buf.as_mut_ptr() as *mut _), Some(&mut len)) };
    if r != ERROR_SUCCESS {
        return None;
    }
    if kind == REG_DWORD {
        return Some(Value::Int(i32::from_le_bytes(buf[..4].try_into().ok()?)));
    }
    let w: Vec<u16> = buf[..len as usize].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    Some(Value::string(String::from_utf16_lossy(&w)))
}

// ---- CIM -----------------------------------------------------------------------

/// All instances a query finds; a failure finds none.
fn rows(sh: &mut Shell, ns: &str, q: &str) -> R<Vec<CimInstance>> {
    let Ok(conn) = Conn::open(&Target::local(), ns) else { return Ok(vec![]) };
    let ns: Rc<str> = ns.into();
    let mut o = Vec::new();
    let e = conn.query("WQL", q, 0);
    let c = conn.clone();
    let _ = conn.each(sh, e, None, &|| Value::Null, |_, x| {
        if let Some(i) = crate::wmi::decode(&c, &ns, x, &Origin::default()).as_native::<CimInstance>() {
            o.push(i.clone());
        }
        Ok(())
    })?;
    Ok(o)
}

/// Collects what the requested properties need, each source once.
#[derive(Default)]
struct Facts {
    first: FxHashMap<&'static str, Option<CimInstance>>,
}

impl Facts {
    fn class(&mut self, sh: &mut Shell, class: &'static str) -> R<Option<CimInstance>> {
        if let Some(i) = self.first.get(class) {
            return Ok(i.clone());
        }
        let i = rows(sh, "root/cimv2", &format!("select * from {class}"))?.into_iter().next();
        self.first.insert(class, i.clone());
        Ok(i)
    }
    fn prop(&mut self, sh: &mut Shell, class: &'static str, n: &str) -> R<Value> {
        Ok(self.class(sh, class)?.and_then(|i| i.value(n)).unwrap_or(Value::Null))
    }
}

const OS: &str = "Win32_OperatingSystem";
const SYSTEM: &str = "Win32_ComputerSystem";
const BIOS: &str = "Win32_Bios";

fn enum_of(t: &str, v: &Value) -> Value {
    v.as_i64().map_or(Value::Null, |n| enum_int(&format!("{PS}{t}"), n))
}

fn enums_of(t: &str, v: &Value) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    Value::typed_array(Ty::Named(format!("{PS}{t}").into()), v.to_vec().iter().map(|x| enum_of(t, x)).collect())
}

/// Product suites named by the bits of a mask.
fn suites(mask: &Value) -> Value {
    let Some(mask) = mask.as_i64() else { return Value::Null };
    let t = format!("{PS}OSProductSuite");
    let mut bits: Vec<i64> = enum_def(&t).map(|d| d.members.iter().map(|v| v.1).filter(|v| v & mask != 0).collect()).unwrap_or_default();
    bits.sort_by_key(|b| *b as u32);
    Value::typed_array(Ty::Named(t.as_str().into()), bits.into_iter().map(|b| enum_int(&t, b)).collect())
}

/// Culture name of a locale number.
fn locale_name(lcid: u32) -> Value {
    let mut b = [0u16; 85];
    let n = unsafe { windows::Win32::Globalization::LCIDToLocaleName(lcid, Some(&mut b), 0) };
    if n > 1 {
        Value::string(String::from_utf16_lossy(&b[..n as usize - 1]))
    } else {
        Value::Null
    }
}

/// Culture name of hexadecimal text such as `0409`.
fn locale_of(v: &Value) -> Value {
    u32::from_str_radix(&v.to_string_lossy(), 16).map_or(Value::Null, locale_name)
}

fn adapters(sh: &mut Shell) -> R<Value> {
    let mut o = Vec::new();
    let configs = rows(sh, "root/cimv2", "select * from Win32_NetworkAdapterConfiguration")?;
    for a in rows(sh, "root/cimv2", "select * from Win32_NetworkAdapter")? {
        let get = |i: &CimInstance, n: &str| i.value(n).unwrap_or(Value::Null);
        let (status, index) = (get(&a, "NetConnectionStatus"), get(&a, "Index"));
        let Some(c) = configs.iter().find(|c| !status.is_null() && !index.is_null() && get(c, "Index").as_i64() == index.as_i64()) else { continue };
        let on = status.as_i64() == Some(2);
        let of = |n: &str| if on { get(c, n) } else { Value::Null };
        o.push(obj(
            &format!("{PS}NetworkAdapter"),
            [
                ("Description", get(&a, "Description")),
                ("ConnectionID", get(&a, "NetConnectionID")),
                ("DHCPEnabled", of("DHCPEnabled")),
                ("DHCPServer", of("DHCPServer")),
                ("ConnectionStatus", enum_of("NetConnectionStatus", &status)),
                ("IPAddresses", of("IPAddress")),
            ],
        ));
    }
    Ok(Value::typed_array(Ty::Named(format!("{PS}NetworkAdapter").into()), o))
}

fn processors(sh: &mut Shell) -> R<Value> {
    let list = rows(sh, "root/cimv2", "select * from Win32_Processor")?;
    let o = list
        .iter()
        .map(|p| {
            let get = |n: &str| p.value(n).unwrap_or(Value::Null);
            let en = |n: &str, t: &str| enum_of(t, &get(n));
            obj(
                &format!("{PS}Processor"),
                [
                    ("Name", get("Name")),
                    ("Manufacturer", get("Manufacturer")),
                    ("Description", get("Description")),
                    ("Architecture", en("Architecture", "CpuArchitecture")),
                    ("AddressWidth", get("AddressWidth")),
                    ("DataWidth", get("DataWidth")),
                    ("MaxClockSpeed", get("MaxClockSpeed")),
                    ("CurrentClockSpeed", get("CurrentClockSpeed")),
                    ("NumberOfCores", get("NumberOfCores")),
                    ("NumberOfLogicalProcessors", get("NumberOfLogicalProcessors")),
                    ("ProcessorID", get("ProcessorId")),
                    ("SocketDesignation", get("SocketDesignation")),
                    ("ProcessorType", en("ProcessorType", "ProcessorType")),
                    ("Role", get("Role")),
                    ("Status", get("Status")),
                    ("CpuStatus", en("CpuStatus", "CpuStatus")),
                    ("Availability", en("Availability", "CpuAvailability")),
                ],
            )
        })
        .collect();
    Ok(Value::typed_array(Ty::Named(format!("{PS}Processor").into()), o))
}

fn hot_fixes(sh: &mut Shell) -> R<Value> {
    let list = rows(sh, "root/cimv2", "select HotFixID,Description,InstalledOn,FixComments from Win32_QuickFixEngineering")?;
    let o = list.iter().map(|p| obj(&format!("{PS}HotFix"), ["HotFixID", "Description", "InstalledOn", "FixComments"].map(|n| (n, p.value(n).unwrap_or(Value::Null))))).collect();
    Ok(Value::typed_array(Ty::Named(format!("{PS}HotFix").into()), o))
}

/// Installed server parts, most complete first.
fn server_level() -> Value {
    let on = |n: &str| reg(HKEY_LOCAL_MACHINE, &format!(r"{VERSION_KEY}\Server\ServerLevels"), n).and_then(|v| v.as_i64()) == Some(1);
    let level = if on("NanoServer") {
        1
    } else if on("ServerCore") {
        match (on("Server-Gui-Mgmt"), on("Server-Gui-Shell")) {
            (true, true) => 4,
            (true, false) => 3,
            _ => 2,
        }
    } else {
        return Value::Null;
    };
    enum_of("ServerLevel", &Value::Int(level))
}

#[link(name = "slc")]
extern "system" {
    fn SLGetWindowsInformationDWORD(name: *const u16, value: *mut u32) -> i32;
}

/// State of Device Guard, when the edition is licensed for it.
fn device_guard(sh: &mut Shell) -> R<Option<CimInstance>> {
    let mut policy = 0;
    let name = HSTRING::from("CodeIntegrity-AllowConfigurablePolicy");
    let hr = unsafe { SLGetWindowsInformationDWORD(name.as_ptr(), &mut policy) };
    if hr != 0 || policy != 1 {
        return Ok(None);
    }
    Ok(rows(sh, "root/Microsoft/Windows/DeviceGuard", "select * from Win32_DeviceGuard")?.into_iter().next())
}

fn fact(sh: &mut Shell, f: &mut Facts, guard: &mut Option<Option<CimInstance>>, src: &str) -> R<Value> {
    use windows::Win32::System::SystemInformation::*;
    let (kind, n) = src.split_once('.').unwrap_or((src, ""));
    Ok(match kind {
        "r" => reg(HKEY_LOCAL_MACHINE, VERSION_KEY, n).unwrap_or(Value::Null),
        "b" if n == "Characteristics" => f.prop(sh, BIOS, "BiosCharacteristics")?,
        "b" => f.prop(sh, BIOS, n)?,
        "c" => f.prop(sh, SYSTEM, n)?,
        "o" => f.prop(sh, OS, n)?,
        "g" | "x" if kind == "g" || n == "guard" => {
            if guard.is_none() {
                *guard = Some(device_guard(sh)?);
            }
            let i = guard.as_ref().and_then(|g| g.as_ref());
            let get = |n: &str| i.and_then(|i| i.value(n)).unwrap_or(Value::Null);
            let status = get("VirtualizationBasedSecurityStatus").as_i64().unwrap_or(0);
            match n {
                "guard" => Value::Int(status as i32),
                _ if status == 0 => Value::Null,
                "CodeIntegrityPolicyEnforcementStatus" => get("CodeIntegrityPolicyEnforcementStatus"),
                "UserModeCodeIntegrityPolicyEnforcementStatus" => get("UsermodeCodeIntegrityPolicyEnforcementStatus"),
                n => get(n),
            }
        }
        _ => match n {
            "installdate" => match reg(HKEY_LOCAL_MACHINE, VERSION_KEY, "InstallDate").and_then(|v| v.as_i64()) {
                Some(s) => Value::Date(DateTime::new(DateTime::ymd_hms(1970, 1, 1, 0, 0, 0).unwrap().ticks + s * TICKS_SEC, Kind::Unspecified)),
                None => Value::Null,
            },
            "firmware" => {
                let mut t = FIRMWARE_TYPE::default();
                unsafe { GetFirmwareType(&mut t) }.map_or(Value::Null, |_| Value::Int(t.0))
            }
            "memory" => {
                let mut kb = 0;
                unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.map_or(Value::Null, |_| Value::ULong(kb))
            }
            "role" => {
                use windows::Win32::System::Power::*;
                let r = unsafe { PowerDeterminePlatformRoleEx(POWER_PLATFORM_ROLE_V2) }.0;
                Value::Int(if r > 8 { 0 } else { r })
            }
            "adapters" => adapters(sh)?,
            "processors" => processors(sh)?,
            "hotfixes" => hot_fixes(sh)?,
            "locale" => locale_of(&f.prop(sh, OS, "Locale")?),
            "language" => f.prop(sh, OS, "OSLanguage")?.as_i64().map_or(Value::Null, |n| locale_name(n as u32)),
            "keyboard" => locale_of(&f.prop(sh, "Win32_Keyboard", "Layout")?),
            "productsuites" => suites(&f.prop(sh, OS, "OSProductSuite")?),
            "suites" => suites(&f.prop(sh, OS, "SuiteMask")?),
            "uptime" => match f.prop(sh, OS, "LastBootUpTime")? {
                Value::Date(d) => Value::Span(DateTime::now().to_utc().ticks - d.to_utc().ticks),
                _ => Value::Null,
            },
            "inuse" => match (f.prop(sh, OS, "TotalVirtualMemorySize")?.as_i64(), f.prop(sh, OS, "FreeVirtualMemory")?.as_i64()) {
                (Some(t), Some(u)) => Value::ULong((t - u) as u64),
                _ => Value::Null,
            },
            "paging" => {
                let v = rows(sh, "root/cimv2", "select Caption from Win32_PageFileUsage")?;
                Value::typed_array(Ty::String, v.iter().map(|i| i.value("Caption").unwrap_or(Value::Null)).collect())
            }
            "hal" => {
                let dir = f.prop(sh, OS, "SystemDirectory")?.to_string_lossy();
                let file = format!("{dir}\\hal.dll").replace('\\', "\\\\");
                rows(sh, "root/cimv2", &format!("select Version from CIM_DataFile where Name='{file}'"))?.first().and_then(|i| i.value("Version")).unwrap_or(Value::Null)
            }
            "level" => server_level(),
            "timezone" => {
                let ty = Rc::new(Ty::Named("System.TimeZoneInfo".into()));
                match rsh_core::dotnet::statics::static_prop(sh, &ty, "Local") {
                    Some(Ok(z)) => sh.try_member(&z, "DisplayName")?.unwrap_or(Value::Null),
                    _ => Value::Null,
                }
            }
            "logon" => reg(HKEY_CURRENT_USER, "Volatile Environment", "LOGONSERVER").unwrap_or(Value::Null),
            "hv.HypervisorPresent" => f.prop(sh, SYSTEM, "HypervisorPresent")?,
            // The other values mean nothing while a hypervisor runs.
            n => {
                if f.prop(sh, SYSTEM, "HypervisorPresent")?.truthy() {
                    return Ok(Value::Null);
                }
                match n.split_once('.') {
                    Some(("hvo", n)) => f.prop(sh, OS, n)?,
                    Some(("hvp", n)) => f.prop(sh, "Win32_Processor", n)?,
                    _ => Value::Null,
                }
            }
        },
    })
}

/// Gives a value the type the property declares.
fn typed(v: Value, t: &str) -> Value {
    if v.is_null() {
        return v;
    }
    let code = match t.trim_end_matches("[]") {
        "s" => return if t.ends_with("[]") { Value::typed_array(Ty::String, v.to_vec().iter().map(|x| Value::Str(x.to_str())).collect()) } else { Value::Str(v.to_str()) },
        "dt" | "ts" => return v,
        "b" => 1,
        "u16" => 4,
        "i16" => 5,
        "u32" => 6,
        "i32" => 7,
        "u64" => 8,
        "i64" => 9,
        "NetworkAdapter" | "Processor" | "HotFix" | "OSProductSuite" => return v,
        e => return if t.ends_with("[]") { enums_of(e, &v) } else if matches!(v, Value::Enum(..)) { v } else { enum_of(e, &v) },
    };
    let c = if t.ends_with("[]") { CimTy(code).array() } else { CimTy(code) };
    coerce(&v, c).unwrap_or(v)
}

fn computer_info(cx: &mut Cx) -> R<()> {
    let table: Vec<(&str, &str, &str)> = DATA
        .lines()
        .filter_map(|l| {
            let mut p = l.split('\t');
            Some((p.next()?, p.next()?, p.next()?))
        })
        .collect();
    let asked = cx.args.strs("Property");
    let all = asked.is_empty() || asked.iter().any(|n| &**n == "*");
    let mut list: Vec<(&str, &str, &str)> = Vec::new();
    if all {
        list = table;
    } else {
        for n in &asked {
            let w = Wildcard::new(n, true);
            for p in &table {
                if w.is_match(p.0) && !list.iter().any(|x| x.0 == p.0) {
                    list.push(*p);
                }
            }
        }
    }
    let (mut f, mut guard) = (Facts::default(), None);
    let o = if all { PsObject::typed(&format!("{PS}ComputerInfo")) } else { PsObject::custom() };
    for (n, t, src) in list {
        cx.sh.check_interrupt()?;
        let v = typed(fact(cx.sh, &mut f, &mut guard, src)?, t);
        o.members.borrow_mut().set(n.into(), if all { Member::Prop(v) } else { Member::Note(v) });
    }
    cx.write(Value::Obj(Rc::new(o)))
}

fn hot_fix(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    com::init();
    let (ids, about) = (cx.args.strs("Id"), cx.args.strs("Description"));
    let mut computers = cx.args.strs("ComputerName");
    if computers.is_empty() {
        computers.push("localhost".into());
    }
    let mut q = "Select * from Win32_QuickFixEngineering".to_string();
    if !ids.is_empty() {
        let c: Vec<String> = ids.iter().map(|i| format!("HotFixID= '{}'", i.replace('\'', "\\'"))).collect();
        q += &format!(" where ({})", c.join(" Or "));
    }
    let wild: Vec<Wildcard> = about.iter().map(|d| Wildcard::new(d, true)).collect();
    let cred = crate::cim::arg(cx, "Credential").and_then(|c| c.as_native::<rsh_core::dotnet::Credential>().map(|c| (c.user.clone(), c.pass.clone())));
    for c in computers {
        let target = Target::host(&c, cred.as_ref().map(|(u, p)| crate::wmi::Auth::new(u, p)));
        let mut found = ids.is_empty();
        for v in wmiaccel::query(cx.sh, &target, "root\\cimv2", &q)? {
            let get = |sh: &mut Shell, n: &str| sh.try_member(&v, n).ok().flatten().unwrap_or(Value::Null).to_string_lossy();
            let text = get(cx.sh, "Description");
            if !wild.is_empty() && !wild.iter().any(|w| w.is_match(&text)) {
                continue;
            }
            // Accounts may be recorded by their identifier.
            if let Some(name) = Sid::parse(&get(cx.sh, "InstalledBy")).and_then(|s| s.account()) {
                cx.sh.set_member(&v, "InstalledBy", Value::string(name))?;
            }
            found = true;
            cx.write(v)?;
        }
        if !found {
            cx.error(ErrorRecord::new(
                "System.ArgumentException",
                format!("Cannot find the requested hotfix on the '{c}' computer. Verify the input and run the command again."),
                "GetHotFixNoEntriesFound,Microsoft.PowerShell.Commands.GetHotFixCommand",
                "ObjectNotFound",
                Value::Null,
            ))?;
        }
    }
    Ok(())
}
