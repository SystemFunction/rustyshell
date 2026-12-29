//! Services through the service control manager.

use crate::common::*;
use rsh_core::as_any;
use rsh_core::dotnet::names;
use rsh_core::error::ErrorRecord;
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::error::throw;
use rsh_core::pipeline::Cx;
use rsh_core::provider::filesystem::os_text;
use rsh_core::provider::{from_wide, wide};
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_def, enum_int};
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::{Error, Result as IoResult};
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::System::Services::*;

const TYPE: &str = "System.ServiceProcess.ServiceController";
const STARTUP: &str = "Microsoft.PowerShell.Commands.ServiceStartupType";
const EXCEPTION: &str = "Microsoft.PowerShell.Commands.ServiceCommandException";
const DELETE_RIGHT: u32 = 0x1_0000;
const WRITE_DAC: u32 = 0x4_0000;
const WRITE_OWNER: u32 = 0x8_0000;

const NOTHING: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}
fn check(h: SC_HANDLE) -> IoResult<Sc> {
    if h.is_null() { Err(Error::last_os_error()) } else { Ok(Sc(h)) }
}
fn done(ok: i32) -> IoResult<()> {
    if ok == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}
fn manager(rights: u32) -> IoResult<Sc> {
    check(unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), rights) })
}
fn open(name: &str, rights: u32) -> IoResult<Sc> {
    let m = manager(SC_MANAGER_CONNECT)?;
    check(unsafe { OpenServiceW(m.0, wide(name).as_ptr(), rights) })
}
unsafe fn text(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe {
        let n = (0..).take_while(|i| *p.add(*i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

struct Config {
    start: u32,
    path: String,
    user: String,
    needs: Vec<String>,
}

pub struct Svc {
    name: Rc<str>,
    display: Rc<str>,
    status: Cell<SERVICE_STATUS_PROCESS>,
    config: RefCell<Option<Option<Rc<Config>>>>,
    /// Written by `Get-Service`, which adds properties.
    full: bool,
}

/// Services of a load order group, or all.
fn list(group: Option<&str>, full: bool) -> IoResult<Vec<Value>> {
    let m = manager(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    let g = group.map(wide);
    let g = g.as_ref().map_or(std::ptr::null(), |g| g.as_ptr());
    let kind = if group.is_some() { SERVICE_WIN32 | SERVICE_DRIVER } else { SERVICE_WIN32 };
    let mut o = Vec::with_capacity(512);
    let mut b: Vec<u64> = vec![0; 1 << 15];
    let mut resume = 0;
    unsafe {
        loop {
            let (mut need, mut n) = (0, 0);
            let ok = EnumServicesStatusExW(m.0, SC_ENUM_PROCESS_INFO, kind, SERVICE_STATE_ALL, b.as_mut_ptr() as _, (b.len() * 8) as u32, &mut need, &mut n, &mut resume, g);
            if ok == 0 && GetLastError() != ERROR_MORE_DATA {
                return Err(Error::last_os_error());
            }
            for s in std::slice::from_raw_parts(b.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, n as usize) {
                o.push(Svc::value(text(s.lpServiceName).into(), text(s.lpDisplayName).into(), s.ServiceStatusProcess, full));
            }
            if ok != 0 {
                return Ok(o);
            }
            if n == 0 {
                b.resize(b.len() * 2 + need as usize / 8, 0);
            }
        }
    }
}

/// One service or driver by its name.
fn one(name: &str, full: bool) -> Option<Value> {
    let m = manager(SC_MANAGER_CONNECT).ok()?;
    let mut b = [0u16; 512];
    let mut n = b.len() as u32;
    if unsafe { GetServiceDisplayNameW(m.0, wide(name).as_ptr(), b.as_mut_ptr(), &mut n) } == 0 {
        return None;
    }
    Some(Svc::value(name.into(), from_wide(&b).into(), query(name).unwrap_or(NOTHING), full))
}

fn query(name: &str) -> IoResult<SERVICE_STATUS_PROCESS> {
    let s = open(name, SERVICE_QUERY_STATUS)?;
    let mut i = NOTHING;
    let mut need = 0;
    done(unsafe { QueryServiceStatusEx(s.0, SC_STATUS_PROCESS_INFO, &mut i as *mut _ as _, size_of_val(&i) as u32, &mut need) })?;
    Ok(i)
}

fn as_svc(v: &Value) -> Option<&Svc> {
    v.as_native::<Svc>()
}

impl Svc {
    fn value(name: Rc<str>, display: Rc<str>, s: SERVICE_STATUS_PROCESS, full: bool) -> Value {
        Value::native(Svc { name, display, status: Cell::new(s), config: RefCell::new(None), full })
    }
    fn state(&self) -> u32 {
        self.status.get().dwCurrentState
    }
    fn refresh(&self) -> u32 {
        if let Ok(s) = query(&self.name) {
            self.status.set(s);
        }
        self.state()
    }
    fn config(&self) -> Option<Rc<Config>> {
        self.config
            .borrow_mut()
            .get_or_insert_with(|| {
                let s = open(&self.name, SERVICE_QUERY_CONFIG).ok()?;
                let mut b = [0u64; 1024];
                let mut need = 0;
                unsafe {
                    if QueryServiceConfigW(s.0, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut need) == 0 {
                        return None;
                    }
                    let c = &*(b.as_ptr() as *const QUERY_SERVICE_CONFIGW);
                    let mut needs = Vec::new();
                    let mut p = c.lpDependencies as *const u16;
                    while !p.is_null() && *p != 0 {
                        let t = text(p);
                        p = p.add(t.encode_utf16().count() + 1);
                        needs.push(t);
                    }
                    Some(Rc::new(Config { start: c.dwStartType, path: text(c.lpBinaryPathName), user: text(c.lpServiceStartName), needs }))
                }
            })
            .clone()
    }
    fn delayed(&self) -> Option<bool> {
        let s = open(&self.name, SERVICE_QUERY_CONFIG).ok()?;
        let mut i = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: 0 };
        let mut need = 0;
        (unsafe { QueryServiceConfig2W(s.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, &mut i as *mut _ as _, size_of_val(&i) as u32, &mut need) } != 0).then_some(i.fDelayedAutostart != 0)
    }
    fn description(&self) -> Option<String> {
        let s = open(&self.name, SERVICE_QUERY_CONFIG).ok()?;
        let mut b = [0u64; 1024];
        let mut need = 0;
        unsafe {
            if QueryServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut need) == 0 {
                return None;
            }
            let d = (*(b.as_ptr() as *const SERVICE_DESCRIPTIONW)).lpDescription;
            (!d.is_null()).then(|| text(d))
        }
    }
    /// Services that need this one, running or not.
    fn dependents(&self) -> IoResult<Vec<Value>> {
        let s = open(&self.name, SERVICE_ENUMERATE_DEPENDENTS)?;
        let (mut need, mut n) = (0, 0);
        unsafe {
            if EnumDependentServicesW(s.0, SERVICE_STATE_ALL, std::ptr::null_mut(), 0, &mut need, &mut n) != 0 {
                return Ok(vec![]);
            }
            let mut b = vec![0u64; need as usize / 8 + 1];
            done(EnumDependentServicesW(s.0, SERVICE_STATE_ALL, b.as_mut_ptr() as _, (b.len() * 8) as u32, &mut need, &mut n))?;
            Ok(std::slice::from_raw_parts(b.as_ptr() as *const ENUM_SERVICE_STATUSW, n as usize)
                .iter()
                .map(|s| {
                    let t = &s.ServiceStatus;
                    let st = SERVICE_STATUS_PROCESS { dwServiceType: t.dwServiceType, dwCurrentState: t.dwCurrentState, dwControlsAccepted: t.dwControlsAccepted, ..NOTHING };
                    Svc::value(text(s.lpServiceName).into(), text(s.lpDisplayName).into(), st, false)
                })
                .collect())
        }
    }
    fn required(&self) -> Vec<Value> {
        let mut o = Vec::new();
        for n in self.config().map(|c| c.needs.clone()).unwrap_or_default() {
            match n.strip_prefix('+') {
                Some(g) => o.extend(list(Some(g), false).unwrap_or_default()),
                None => o.push(one(&n, false).unwrap_or_else(|| Svc::value(n.as_str().into(), "".into(), NOTHING, false))),
            }
        }
        o
    }
    fn accepts(&self, bit: u32) -> bool {
        self.status.get().dwControlsAccepted & bit != 0
    }

    // ---- changes; the text of a failure is that of .NET -------------------------------

    fn open_for(&self, rights: u32) -> Result<Sc, (String, u32)> {
        open(&self.name, rights).map_err(|e| (format!("Cannot open '{}' service on computer '.'.", self.name), code(&e)))
    }
    fn start(&self, args: &[String]) -> Result<(), (String, u32)> {
        let s = self.open_for(SERVICE_START)?;
        let w: Vec<Vec<u16>> = args.iter().map(|a| wide(a)).collect();
        let p: Vec<*const u16> = w.iter().map(|a| a.as_ptr()).collect();
        done(unsafe { StartServiceW(s.0, p.len() as u32, if p.is_empty() { std::ptr::null() } else { p.as_ptr() }) }).map_err(|e| (format!("Cannot start service '{}' on computer '.'.", self.name), code(&e)))
    }
    fn control(&self, what: u32, rights: u32, verb: &str) -> Result<(), (String, u32)> {
        let s = self.open_for(rights)?;
        let mut st = unsafe { std::mem::zeroed::<SERVICE_STATUS>() };
        done(unsafe { ControlService(s.0, what, &mut st) }).map_err(|e| (format!("Cannot {verb} service '{}' on computer '.'.", self.name), code(&e)))
    }
    fn stop(&self, sh: &mut Shell) -> R<Result<(), (String, u32)>> {
        // Windows refuses while a dependent service still runs.
        for d in self.dependents().unwrap_or_default() {
            let Some(d) = as_svc(&d) else { continue };
            if d.refresh() != SERVICE_STOPPED {
                if let Err(e) = d.control(SERVICE_CONTROL_STOP, SERVICE_STOP, "stop") {
                    if e.1 != ERROR_SERVICE_NOT_ACTIVE {
                        return Ok(Err(e));
                    }
                }
                d.wait(sh, SERVICE_STOPPED, Some(Duration::from_secs(30)))?;
            }
        }
        Ok(self.control(SERVICE_CONTROL_STOP, SERVICE_STOP, "stop"))
    }
    fn wait(&self, sh: &mut Shell, state: u32, time: Option<Duration>) -> R<bool> {
        let from = Instant::now();
        while self.refresh() != state {
            if time.is_some_and(|t| from.elapsed() >= t) {
                return Ok(false);
            }
            sh.sleep(if from.elapsed().as_millis() < 500 { 20 } else { 200 })?;
        }
        Ok(true)
    }
}

fn code(e: &Error) -> u32 {
    e.raw_os_error().unwrap_or(0) as u32
}

impl NativeObj for Svc {
    fn type_name(&self) -> Rc<str> {
        TYPE.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = if self.full { ["StartupType", "BinaryPathName", "DelayedAutoStart", "Description", "UserName"].iter().map(|n| format!("System.Service.ServiceController#{n}").into()).collect() } else { vec![] };
        v.extend(names(&[TYPE, "System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"]));
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = if self.full { names(&["UserName", "Description", "DelayedAutoStart", "BinaryPathName", "StartupType"]) } else { vec![] };
        v.extend(names(&[
            "Name", "RequiredServices", "CanPauseAndContinue", "CanShutdown", "CanStop", "DisplayName", "DependentServices", "MachineName", "ServiceName", "ServicesDependedOn", "StartType", "ServiceHandle", "Status",
            "ServiceType", "Site", "Container",
        ]));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Continue", "Dispose", "ExecuteCommand", "Pause", "Refresh", "Start", "Stop", "WaitForStatus"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let k = n.to_ascii_lowercase();
        Some(match k.as_str() {
            "name" | "servicename" => Value::Str(self.name.clone()),
            "displayname" => Value::Str(self.display.clone()),
            "status" => enum_int("System.ServiceProcess.ServiceControllerStatus", self.state() as i64),
            "canstop" => Value::Bool(self.accepts(SERVICE_ACCEPT_STOP)),
            "canshutdown" => Value::Bool(self.accepts(SERVICE_ACCEPT_SHUTDOWN)),
            "canpauseandcontinue" => Value::Bool(self.accepts(SERVICE_ACCEPT_PAUSE_CONTINUE)),
            // Bits for per-user services have no name in .NET.
            "servicetype" => enum_int("System.ServiceProcess.ServiceType", self.status.get().dwServiceType as i64),
            "machinename" => Value::str("."),
            "dependentservices" => Value::array(self.dependents().unwrap_or_default()),
            "servicesdependedon" | "requiredservices" => Value::array(self.required()),
            "starttype" => self.config().map_or(Value::Null, |c| enum_int("System.ServiceProcess.ServiceStartMode", c.start as i64)),
            "servicehandle" | "site" | "container" => Value::Null,
            _ if !self.full => return None,
            "username" => self.config().map_or(Value::Null, |c| Value::str(&c.user)),
            "binarypathname" => self.config().map_or(Value::Null, |c| Value::str(&c.path)),
            "description" => self.description().map_or(Value::Null, Value::string),
            "delayedautostart" => self.delayed().map_or(Value::Null, Value::Bool),
            "startuptype" => {
                let v = match (self.config().map(|c| c.start), self.delayed()) {
                    (Some(2), Some(true)) => 10,
                    (Some(s), Some(_)) => s as i64,
                    _ => -1,
                };
                enum_int(STARTUP, v)
            }
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let r = match n.to_ascii_lowercase().as_str() {
            "refresh" => {
                self.refresh();
                *self.config.borrow_mut() = None;
                Ok(())
            }
            "close" | "dispose" => Ok(()),
            "start" => self.start(&a.iter().flat_map(|v| v.to_vec()).map(|v| v.to_string_lossy()).collect::<Vec<_>>()),
            "stop" => match self.stop(sh) {
                Ok(r) => r,
                Err(e) => return Some(Err(e)),
            },
            "pause" => self.control(SERVICE_CONTROL_PAUSE, SERVICE_PAUSE_CONTINUE, "pause"),
            "continue" => self.control(SERVICE_CONTROL_CONTINUE, SERVICE_PAUSE_CONTINUE, "resume"),
            "executecommand" => self.control(a.first()?.as_i64()? as u32, SERVICE_USER_DEFINED_CONTROL, "control"),
            "waitforstatus" => {
                let state = match a.first()? {
                    Value::Str(s) => enum_def("System.ServiceProcess.ServiceControllerStatus")?.parse(s)?,
                    v => v.as_i64()?,
                };
                let time = match a.get(1) {
                    Some(Value::Span(t)) => Some(Duration::from_millis((*t / 10_000).max(0) as u64)),
                    Some(Value::Str(s)) => match sh.convert(&Value::Str(s.clone()), &rsh_core::types::Ty::TimeSpan) {
                        Ok(Value::Span(t)) => Some(Duration::from_millis((t / 10_000).max(0) as u64)),
                        Ok(_) => None,
                        Err(e) => return Some(Err(e)),
                    },
                    _ => None,
                };
                return Some(match self.wait(sh, state as u32, time) {
                    Ok(true) => Ok(Value::Empty),
                    Ok(false) => net_err("System.ServiceProcess.TimeoutException", "Time out has expired and the operation has not been completed."),
                    Err(e) => Err(e),
                });
            }
            _ => return None,
        };
        Some(match r {
            Ok(()) => Ok(Value::Empty),
            Err((m, _)) => net_err("System.InvalidOperationException", m),
        })
    }
    fn to_str(&self) -> String {
        TYPE.to_string()
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let (n, d, s, f) = (self.name.to_string(), self.display.to_string(), self.status.get(), self.full);
        Some(Box::new(move || Svc::value(n.as_str().into(), d.as_str().into(), s, f)))
    }
    as_any!();
}

pub fn statics(sh: &mut Shell, ty: &str, n: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let _ = sh;
    if ty != TYPE || a.is_none() || !n.eq_ignore_ascii_case("GetServices") {
        return None;
    }
    Some(match list(None, false) {
        Ok(v) => Ok(Value::array(v)),
        Err(e) => net_err("System.ComponentModel.Win32Exception", os_text(&e)),
    })
}

/// `[ServiceController]::new("name")` also takes names that do not exist.
pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    if ty != TYPE || a.is_empty() {
        return None;
    }
    Some(sh.to_str(&a[0]).map(|n| one(&n, false).unwrap_or_else(|| Svc::value(n, "".into(), NOTHING, false))))
}

// ---- selection --------------------------------------------------------------------------------

fn no_manager(e: &Error) -> ErrorRecord {
    ErrorRecord::new(EXCEPTION, format!("Failed to open SCManager due to the following error: {}. Run PowerShell as admin and run your command again.", os_text(e)), "FailToOpenServiceControlManager", "PermissionDenied", Value::Null)
}

fn select(cx: &mut Cx, full: bool) -> R<Vec<Value>> {
    let (inc, exc) = (wildcards(cx.args.strs("Include")), wildcards(cx.args.strs("Exclude")));
    let mut hits: Vec<Value> = Vec::new();
    let all = |full| list(None, full).or_else(|e| Err(Flow::Throw(Rc::new(no_manager(&e)))));
    if cx.args.has("InputObject") {
        for v in cx.args.vec("InputObject") {
            if let Some(s) = as_svc(&v) {
                s.refresh();
                hits.push(v.clone());
            }
        }
    } else if cx.args.has("DisplayName") {
        let all = all(full)?;
        for p in cx.args.strs("DisplayName") {
            let w = Wildcard::new(&p, true);
            let old = hits.len();
            hits.extend(all.iter().filter(|v| as_svc(v).is_some_and(|s| w.is_match(&s.display))).cloned());
            if hits.len() == old && !Wildcard::has_wildcards(&p) {
                cx.err(EXCEPTION, format!("Cannot find any service with display name '{p}'."), "NoServiceFoundForGivenDisplayName", "ObjectNotFound", Value::Str(p))?;
            }
        }
    } else if cx.args.has("Name") {
        let mut every: Option<Vec<Value>> = None;
        for p in cx.args.strs("Name") {
            if Wildcard::has_wildcards(&p) {
                if every.is_none() {
                    every = Some(all(full)?);
                }
                let w = Wildcard::new(&p, true);
                hits.extend(every.iter().flatten().filter(|v| as_svc(v).is_some_and(|s| w.is_match(&s.name))).cloned());
                continue;
            }
            match one(&p, full) {
                Some(v) => hits.push(v),
                None => cx.err(EXCEPTION, format!("Cannot find any service with service name '{p}'."), "NoServiceFoundForGivenName", "ObjectNotFound", Value::Str(p))?,
            }
        }
    } else {
        hits = all(full)?;
    }
    let name = |v: &Value| as_svc(v).map(|s| s.name.to_uppercase()).unwrap_or_default();
    hits.retain(|v| {
        let n = as_svc(v).map_or("".into(), |s| s.name.clone());
        (inc.is_empty() || inc.iter().any(|w| w.is_match(&n))) && !exc.iter().any(|w| w.is_match(&n))
    });
    hits.sort_by_cached_key(name);
    hits.dedup_by(|a, b| name(a) == name(b));
    Ok(hits)
}

pub fn get_service(cx: &mut Cx) -> R<()> {
    let (up, down) = (cx.switch("DependentServices"), cx.switch("RequiredServices"));
    for v in select(cx, true)? {
        let Some(s) = as_svc(&v) else { continue };
        if up {
            let d = s.dependents().or_else(|_| throw("System.InvalidOperationException", format!("Cannot open '{}' service on computer '.'.", s.name), "System.InvalidOperationException", "NotSpecified", Value::Null))?;
            cx.write_all(d)?;
        }
        if down {
            cx.write_all(s.required())?;
        }
        if !up && !down {
            cx.write(v)?;
        }
    }
    Ok(())
}

// ---- state changes ----------------------------------------------------------------------------------

/// Error about a service; `what` completes "Service 'display (name)' …".
fn failed(cx: &mut Cx, v: &Value, what: &str, id: &str, cat: &str) -> R<()> {
    let (n, d) = as_svc(v).map_or(("".into(), "".into()), |s| (s.name.clone(), s.display.clone()));
    cx.err(EXCEPTION, format!("Service '{d} ({n})' {what}"), id, cat, v.clone())
}

fn allowed(cx: &mut Cx, v: &Value, action: &str) -> R<bool> {
    let Some(s) = as_svc(v) else { return Ok(false) };
    cx.should_process(&format!("{} ({})", s.display, s.name), action)
}

/// Waits for a state and tells the user every two seconds.
fn reach(cx: &mut Cx, v: &Value, state: u32, pending: u32, verb: &str, id: &str, msg: &str) -> R<bool> {
    let Some(s) = as_svc(v) else { return Ok(false) };
    loop {
        if s.wait(cx.sh, state, Some(Duration::from_secs(2)))? {
            return Ok(true);
        }
        if s.state() != pending {
            let text = msg.replace("{}", &format!("'{} ({})'", s.display, s.name));
            cx.err(EXCEPTION, text, id, "OpenError", v.clone())?;
            return Ok(false);
        }
        cx.sh.warn(&format!("Waiting for service '{} ({})' to {verb}...", s.display, s.name))?;
    }
}

fn do_start(cx: &mut Cx, v: &Value) -> R<bool> {
    let Some(s) = as_svc(v) else { return Ok(false) };
    if let Err((m, c)) = s.start(&[]) {
        if c != ERROR_SERVICE_ALREADY_RUNNING {
            failed(cx, v, &format!("cannot be started due to the following error: {m}"), "CouldNotStartService", "OpenError")?;
            return Ok(false);
        }
    }
    reach(cx, v, SERVICE_RUNNING, SERVICE_START_PENDING, "start", "StartServiceFailed", "Failed to start service {}.")
}

/// Stops a service and returns all that were stopped with it.
fn do_stop(cx: &mut Cx, v: &Value, force: bool, wait: bool) -> R<Vec<Value>> {
    let Some(s) = as_svc(v) else { return Ok(vec![]) };
    let deps = match s.dependents() {
        Ok(d) => d,
        Err(_) => {
            cx.err(EXCEPTION, format!("'Cannot access dependent services of '{} ({})'", s.display, s.name), "CouldNotAccessDependentServices", "InvalidOperation", v.clone())?;
            vec![]
        }
    };
    if !force && deps.iter().any(|d| as_svc(d).is_some_and(|d| d.state() != SERVICE_STOPPED)) {
        cx.err(EXCEPTION, format!("Cannot stop service '{} ({})' because it has dependent services. It can only be stopped if the Force flag is set.", s.display, s.name), "ServiceHasDependentServices", "InvalidOperation", v.clone())?;
        return Ok(vec![]);
    }
    let mut out: Vec<Value> = deps.into_iter().filter(|d| as_svc(d).is_some_and(|d| matches!(d.state(), SERVICE_RUNNING | SERVICE_START_PENDING) && d.accepts(SERVICE_ACCEPT_STOP))).collect();
    let down = |v: &Value| as_svc(v).is_some_and(|s| matches!(s.refresh(), SERVICE_STOPPED | SERVICE_STOP_PENDING));
    if let Err((m, c)) = s.stop(cx.sh)? {
        if c != ERROR_SERVICE_NOT_ACTIVE {
            failed(cx, v, &format!("cannot be stopped due to the following error: {m}"), "CouldNotStopService", "CloseError")?;
            out.retain(down);
            return Ok(out);
        }
    }
    if wait && !reach(cx, v, SERVICE_STOPPED, SERVICE_STOP_PENDING, "stop", "StopServiceFailed", "Service {} stop failed.")? {
        out.retain(down);
        return Ok(out);
    }
    out.retain(down);
    if down(v) {
        out.push(v.clone());
    }
    Ok(out)
}

/// Suspends or resumes.
fn do_pause(cx: &mut Cx, v: &Value, pause: bool) -> R<bool> {
    let Some(s) = as_svc(v) else { return Ok(false) };
    let (word, id) = if pause { ("suspended", "Suspend") } else { ("resumed", "Resume") };
    let r = if pause { s.control(SERVICE_CONTROL_PAUSE, SERVICE_PAUSE_CONTINUE, "pause") } else { s.control(SERVICE_CONTROL_CONTINUE, SERVICE_PAUSE_CONTINUE, "resume") };
    if let Err((m, c)) = r {
        if c == ERROR_SERVICE_NOT_ACTIVE {
            failed(cx, v, &format!("cannot be {word} because it is not currently running."), &format!("CouldNot{id}ServiceNotRunning"), "CloseError")?;
        } else if !s.accepts(SERVICE_ACCEPT_PAUSE_CONTINUE) {
            failed(cx, v, &format!("cannot be {word} because the service does not support being suspended or resumed."), &format!("CouldNot{id}ServiceNotSupported"), "CloseError")?;
        }
        failed(cx, v, &format!("cannot be {word} due to the following error: {m}"), &format!("CouldNot{id}Service"), "CloseError")?;
        return Ok(false);
    }
    if pause {
        reach(cx, v, SERVICE_PAUSED, SERVICE_PAUSE_PENDING, "suspend", "SuspendServiceFailed", "Service {} suspend failed.")
    } else {
        reach(cx, v, SERVICE_RUNNING, SERVICE_CONTINUE_PENDING, "resume", "ResumeServiceFailed", "Service {} resume failed.")
    }
}

pub fn start_service(cx: &mut Cx) -> R<()> {
    for v in select(cx, false)? {
        if allowed(cx, &v, "Start-Service")? && do_start(cx, &v)? && cx.switch("PassThru") {
            cx.write(v)?;
        }
    }
    Ok(())
}
pub fn stop_service(cx: &mut Cx) -> R<()> {
    let (force, wait) = (cx.switch("Force"), !cx.switch("NoWait"));
    for v in select(cx, false)? {
        if allowed(cx, &v, "Stop-Service")? {
            let gone = do_stop(cx, &v, force, wait)?;
            if cx.switch("PassThru") {
                cx.write_all(gone)?;
            }
        }
    }
    Ok(())
}
pub fn restart_service(cx: &mut Cx) -> R<()> {
    let force = cx.switch("Force");
    for v in select(cx, false)? {
        if allowed(cx, &v, "Restart-Service")? {
            // The service itself comes last in the list but has to start
            // before those that need it.
            for s in do_stop(cx, &v, force, true)?.into_iter().rev() {
                if do_start(cx, &s)? && cx.switch("PassThru") {
                    cx.write(s)?;
                }
            }
        }
    }
    Ok(())
}
pub fn suspend_service(cx: &mut Cx) -> R<()> {
    for v in select(cx, false)? {
        if allowed(cx, &v, "Suspend-Service")? && do_pause(cx, &v, true)? && cx.switch("PassThru") {
            cx.write(v)?;
        }
    }
    Ok(())
}
pub fn resume_service(cx: &mut Cx) -> R<()> {
    for v in select(cx, false)? {
        if allowed(cx, &v, "Resume-Service")? && do_pause(cx, &v, false)? && cx.switch("PassThru") {
            cx.write(v)?;
        }
    }
    Ok(())
}

// ---- Set-, New-, Remove-Service ----------------------------------------------------------------------

/// The service of `-Name` or `-InputObject`; a missing one is reported.
fn target(cx: &mut Cx) -> R<Option<Value>> {
    if let Some(v) = cx.args.get("InputObject").filter(|v| as_svc(v).is_some()).cloned() {
        return Ok(Some(v));
    }
    let n = cx.str("Name").unwrap_or_default();
    let v = one(&n, false);
    if v.is_none() {
        cx.err("System.InvalidOperationException", format!("Service '{n}' was not found on computer '.'."), "InvalidOperationException", "ObjectNotFound", Value::Str(n))?;
    }
    Ok(v)
}

/// Windows start type and whether the start is delayed.
fn startup(cx: &Cx) -> Option<(u32, bool)> {
    match cx.args.get("StartupType")?.as_i64()? {
        10 => Some((SERVICE_AUTO_START, true)),
        n => u32::try_from(n).ok().map(|n| (n, false)),
    }
}

fn login(cx: &Cx) -> Option<(Vec<u16>, Vec<u16>)> {
    cx.args.get("Credential").and_then(|v| v.as_native::<rsh_core::dotnet::text::Credential>()).map(|c| (wide(&c.user), wide(&c.pass)))
}

fn set_description(s: &Sc, t: &str) -> IoResult<()> {
    let mut w = wide(t);
    let d = SERVICE_DESCRIPTIONW { lpDescription: w.as_mut_ptr() };
    done(unsafe { ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, &d as *const _ as _) })
}
fn set_delayed(s: &Sc, on: bool) -> IoResult<()> {
    let d = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: on as i32 };
    done(unsafe { ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, &d as *const _ as _) })
}
fn set_security(s: &Sc, sddl: &str) -> IoResult<()> {
    unsafe {
        let mut p = std::ptr::null_mut();
        done(ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(sddl).as_ptr(), 1, &mut p, std::ptr::null_mut()))?;
        let r = done(SetServiceObjectSecurity(s.0, DACL_SECURITY_INFORMATION, p));
        LocalFree(p as _);
        r
    }
}
fn security_failed(cx: &mut Cx, v: &Value, e: &Error) -> R<()> {
    let n = as_svc(v).map_or("".into(), |s| s.name.clone());
    let cat = if code(e) == ERROR_ACCESS_DENIED { "PermissionDenied" } else { "InvalidOperation" };
    cx.err(EXCEPTION, format!("Service '{n}' security descriptor cannot be configured due to the following error: {}", os_text(e)), "CouldNotSetServiceSecurityDescriptorSddl", cat, v.clone())
}

pub fn set_service(cx: &mut Cx) -> R<()> {
    let Some(v) = target(cx)? else { return Ok(()) };
    if !allowed(cx, &v, "Set-Service")? {
        return Ok(());
    }
    let Some(svc) = as_svc(&v) else { return Ok(()) };
    let sddl = cx.str("SecurityDescriptorSddl").filter(|s| !s.is_empty());
    let display = cx.str("DisplayName").filter(|s| !s.is_empty());
    let start = startup(cx);
    let login = login(cx);
    let words = cx.str("Description");
    let denied = "PermissionDenied";
    // Without a setting to change, `-Status` needs no right to configure.
    if sddl.is_some() || display.is_some() || start.is_some() || login.is_some() || words.is_some() || !cx.args.has("Status") {
        let rights = SERVICE_CHANGE_CONFIG | if sddl.is_some() { WRITE_DAC | WRITE_OWNER } else { 0 };
        let s = match open(&svc.name, rights) {
            Ok(s) => s,
            Err(e) => return failed(cx, &v, &format!("cannot be configured due to the following error: {}", os_text(&e)), "CouldNotSetService", denied),
        };
        if display.is_some() || start.is_some() || login.is_some() {
            let d = display.as_deref().map(wide);
            let p = |w: Option<&Vec<u16>>| w.map_or(std::ptr::null(), |w| w.as_ptr());
            let ok = unsafe {
                ChangeServiceConfigW(
                    s.0,
                    SERVICE_NO_CHANGE,
                    start.map_or(SERVICE_NO_CHANGE, |s| s.0),
                    SERVICE_NO_CHANGE,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    p(login.as_ref().map(|l| &l.0)),
                    p(login.as_ref().map(|l| &l.1)),
                    p(d.as_ref()),
                )
            };
            if let Err(e) = done(ok) {
                return failed(cx, &v, &format!("cannot be configured due to the following error: {}", os_text(&e)), "CouldNotSetService", denied);
            }
        }
        if let Some(Err(e)) = words.map(|t| set_description(&s, &t)) {
            failed(cx, &v, &format!("description cannot be configured due to the following error: {}", os_text(&e)), "CouldNotSetServiceDescription", denied)?;
        }
        if let Some(Err(e)) = start.map(|x| set_delayed(&s, x.1)) {
            failed(cx, &v, &format!("automatic (delayed start) cannot be configured due to the following error: {}", os_text(&e)), "CouldNotSetServiceDelayedAutoStart", denied)?;
        }
        if let Some(Err(e)) = sddl.map(|t| set_security(&s, &t)) {
            security_failed(cx, &v, &e)?;
        }
    }
    let state = svc.refresh();
    match cx.str("Status").map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("running") if state == SERVICE_PAUSED => {
            do_pause(cx, &v, false)?;
        }
        Some("running") if state != SERVICE_RUNNING => {
            do_start(cx, &v)?;
        }
        Some("stopped") if state != SERVICE_STOPPED => {
            let force = cx.switch("Force");
            if !force && svc.dependents().is_ok_and(|d| !d.is_empty()) {
                return cx.err(EXCEPTION, format!("Cannot stop service '{} ({})' because it has dependent services.", svc.display, svc.name), "ServiceHasDependentServicesNoForce", "InvalidOperation", v.clone());
            }
            do_stop(cx, &v, force, true)?;
        }
        Some("paused") if state != SERVICE_PAUSED => {
            do_pause(cx, &v, true)?;
        }
        _ => {}
    }
    if cx.switch("PassThru") {
        if let Some(v) = one(&svc.name, false) {
            cx.write(v)?;
        }
    }
    Ok(())
}

pub fn new_service(cx: &mut Cx) -> R<()> {
    let (Some(name), Some(path)) = (cx.str("Name"), cx.str("BinaryPathName")) else { return Ok(()) };
    let display = cx.str("DisplayName").unwrap_or_default();
    if !cx.should_process(&format!("{display} ({name})"), "New-Service")? {
        return Ok(());
    }
    let (start, delayed) = startup(cx).unwrap_or((SERVICE_AUTO_START, false));
    let login = login(cx);
    // Names end with a null, the list with another one.
    let mut deps: Vec<u16> = cx.args.strs("DependsOn").iter().flat_map(|d| wide(d)).collect();
    deps.push(0);
    let has_deps = deps.len() > 1;
    let shown = if display.is_empty() { name.clone() } else { display.clone() };
    let made = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE).and_then(|m| {
        let p = |w: Option<&Vec<u16>>| w.map_or(std::ptr::null(), |w| w.as_ptr());
        check(unsafe {
            CreateServiceW(
                m.0,
                wide(&name).as_ptr(),
                wide(&shown).as_ptr(),
                SERVICE_CHANGE_CONFIG | WRITE_DAC | WRITE_OWNER,
                SERVICE_WIN32_OWN_PROCESS,
                start,
                SERVICE_ERROR_NORMAL,
                wide(&path).as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                if has_deps { deps.as_ptr() } else { std::ptr::null() },
                p(login.as_ref().map(|l| &l.0)),
                p(login.as_ref().map(|l| &l.1)),
            )
        })
    });
    let fail = |cx: &mut Cx, what: &str, e: &Error, id: &str| cx.err(EXCEPTION, format!("Service '{display} ({name})' {what} due to the following error: {}", os_text(e)), id, "PermissionDenied", Value::Str(name.clone()));
    let s = match made {
        Ok(s) => s,
        Err(e) => return fail(cx, "cannot be created", &e, "CouldNotNewService"),
    };
    if let Some(Err(e)) = cx.str("Description").map(|t| set_description(&s, &t)) {
        fail(cx, "was created, but its description cannot be configured", &e, "CouldNotNewServiceDescription")?;
    }
    if delayed {
        if let Err(e) = set_delayed(&s, true) {
            fail(cx, "was created, but its StartupType 'Automatic (Delayed Start)' could not be configured", &e, "CouldNotNewServiceDelayedAutoStart")?;
        }
    }
    let Some(v) = one(&name, false) else { return Ok(()) };
    if let Some(Err(e)) = cx.str("SecurityDescriptorSddl").filter(|t| !t.is_empty()).map(|t| set_security(&s, &t)) {
        security_failed(cx, &v, &e)?;
    }
    cx.write(v)
}

pub fn remove_service(cx: &mut Cx) -> R<()> {
    let Some(v) = target(cx)? else { return Ok(()) };
    if !allowed(cx, &v, "Remove-Service")? {
        return Ok(());
    }
    let name = as_svc(&v).map_or("".into(), |s| s.name.clone());
    if let Err(e) = open(&name, DELETE_RIGHT).and_then(|s| done(unsafe { DeleteService(s.0) })) {
        return failed(cx, &v, &format!("cannot be removed due to the following error: {}", os_text(&e)), "CouldNotRemoveService", "PermissionDenied");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lists_services() {
        let v = list(None, false).unwrap();
        assert!(v.len() > 20);
        assert!(one("RpcSs", false).is_some());
        assert!(one("no such service", false).is_none());
    }
}
