//! `System.Diagnostics.Process` objects. The whole list comes from one
//! system call; a process is only opened when a property needs it.

use crate::launch::*;
use rsh_core::as_any;
use rsh_core::datetime::DateTime;
use rsh_core::dotnet::names;
use rsh_core::encoding::Enc;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::provider::filesystem::os_text;
use rsh_core::provider::from_wide;
use rsh_core::types::{enum_int, enum_value, Ty};
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::{Error, Result as IoResult};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::rc::Rc;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const TYPE: &str = "System.Diagnostics.Process";

fn new_info(sh: &mut Shell, a: &[Value]) -> R<Value> {
    sh.construct(&Rc::new(Ty::Named("System.Diagnostics.ProcessStartInfo".into())), a)
}
fn note(v: &Value, n: &str) -> Option<Value> {
    match v {
        Value::Obj(o) => o.note(n),
        _ => None,
    }
}

// ---- system snapshot ---------------------------------------------------------------------------

#[repr(C)]
struct RawText {
    len: u16,
    max: u16,
    buf: *const u16,
}
#[repr(C)]
struct RawProc {
    next: u32,
    threads: u32,
    _private_ws: i64,
    _faults: u32,
    _peak_threads: u32,
    _cycles: u64,
    create: i64,
    user: i64,
    kernel: i64,
    name: RawText,
    prio: i32,
    id: usize,
    parent: usize,
    handles: u32,
    session: u32,
    _key: usize,
    peak_virt: usize,
    virt: usize,
    _page_faults: u32,
    peak_ws: usize,
    ws: usize,
    _peak_paged: usize,
    paged_sys: usize,
    _peak_nonpaged: usize,
    nonpaged: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private: usize,
    _io: [i64; 6],
}
#[repr(C)]
struct RawThread {
    kernel: i64,
    user: i64,
    create: i64,
    _wait: u32,
    start: usize,
    _pid: usize,
    tid: usize,
    prio: i32,
    base: i32,
    _switches: u32,
    state: u32,
    reason: u32,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, buf: *mut core::ffi::c_void, len: u32, need: *mut u32) -> i32;
    fn NtQueryInformationProcess(h: HANDLE, class: u32, buf: *mut core::ffi::c_void, len: u32, need: *mut u32) -> i32;
}

/// Throws a `Win32Exception` with its error number.
fn win32_error<T>(e: &Error, msg: String) -> R<T> {
    let r = ErrorRecord::new("System.ComponentModel.Win32Exception", msg, "Win32Exception", "NotSpecified", Value::Null);
    if let Value::Native(n) = &r.exception {
        n.set_extra("NativeErrorCode", Member::Prop(Value::Int(e.raw_os_error().unwrap_or(0))));
    }
    Err(Flow::Throw(Rc::new(r)))
}

/// Figures of one process at the time of the query.
pub struct Snap {
    pub id: u32,
    pub parent: u32,
    pub name: Rc<str>,
    pub create: i64,
    session: u32,
    user: i64,
    kernel: i64,
    handles: u32,
    prio: i32,
    peak_virt: usize,
    virt: usize,
    peak_ws: usize,
    ws: usize,
    paged_sys: usize,
    nonpaged: usize,
    pagefile: usize,
    peak_pagefile: usize,
    private: usize,
}

fn raw(mut f: impl FnMut(&RawProc, &[RawThread])) {
    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    // 64-bit elements keep the buffer aligned.
    let mut b: Vec<u64> = vec![0; 1 << 16];
    unsafe {
        loop {
            let mut need = 0;
            let r = NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, b.as_mut_ptr() as _, (b.len() * 8) as u32, &mut need);
            if r >= 0 {
                break;
            }
            // STATUS_INFO_LENGTH_MISMATCH; the list may grow until the next try.
            if r as u32 != 0xC000_0004 {
                return;
            }
            b.resize(need as usize / 8 + (1 << 13), 0);
        }
        let mut p = b.as_ptr() as *const u8;
        loop {
            let i = &*(p as *const RawProc);
            f(i, std::slice::from_raw_parts(p.add(size_of::<RawProc>()) as *const RawThread, i.threads as usize));
            if i.next == 0 {
                return;
            }
            p = p.add(i.next as usize);
        }
    }
}

fn snap(p: &RawProc) -> Snap {
    let name = if p.id == 0 {
        "Idle".into()
    } else if p.name.buf.is_null() || p.name.len == 0 {
        p.id.to_string()
    } else {
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p.name.buf, p.name.len as usize / 2) });
        let s = s.rsplit('\\').next().unwrap_or_default();
        let n = s.len().saturating_sub(4);
        if s.is_char_boundary(n) && s[n..].eq_ignore_ascii_case(".exe") { s[..n].to_string() } else { s.to_string() }
    };
    Snap {
        id: p.id as u32,
        parent: p.parent as u32,
        name: name.into(),
        create: p.create,
        session: p.session,
        user: p.user,
        kernel: p.kernel,
        handles: p.handles,
        prio: p.prio,
        peak_virt: p.peak_virt,
        virt: p.virt,
        peak_ws: p.peak_ws,
        ws: p.ws,
        paged_sys: p.paged_sys,
        nonpaged: p.nonpaged,
        pagefile: p.pagefile,
        peak_pagefile: p.peak_pagefile,
        private: p.private,
    }
}

pub fn snapshot() -> Vec<Rc<Snap>> {
    let mut v = Vec::with_capacity(512);
    raw(|p, _| v.push(Rc::new(snap(p))));
    v
}

pub fn snap_of(id: u32) -> Option<Rc<Snap>> {
    let mut o = None;
    raw(|p, _| {
        if p.id == id as usize {
            o = Some(Rc::new(snap(p)));
        }
    });
    o
}

// ---- the object ----------------------------------------------------------------------------------

pub struct Proc {
    id: Cell<Option<u32>>,
    /// Creation time; tells a later process with the same id apart.
    create: Cell<i64>,
    snap: RefCell<Option<Rc<Snap>>>,
    handle: RefCell<Option<Rc<OwnedHandle>>>,
    info: RefCell<Option<Value>>,
    /// Input, output, errors.
    pipes: RefCell<[Option<Value>; 3]>,
    user: Option<Rc<str>>,
    events: Cell<bool>,
}

const BASIC: u32 = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;

fn times(h: &OwnedHandle) -> Option<[i64; 4]> {
    unsafe {
        let mut t: [FILETIME; 4] = std::mem::zeroed();
        let [a, b, c, d] = &mut t;
        (GetProcessTimes(h.as_raw_handle() as _, a, b, c, d) != 0).then(|| t.map(|f| (f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64))
    }
}

impl Proc {
    fn blank() -> Proc {
        Proc {
            id: Cell::new(None),
            create: Cell::new(0),
            snap: RefCell::new(None),
            handle: RefCell::new(None),
            info: RefCell::new(None),
            pipes: RefCell::new([None, None, None]),
            user: None,
            events: Cell::new(false),
        }
    }
    pub fn empty(info: Value) -> Value {
        let p = Self::blank();
        *p.info.borrow_mut() = Some(info);
        Value::native(p)
    }
    pub fn from_snap(s: Rc<Snap>, user: Option<Rc<str>>) -> Value {
        let mut p = Self::blank();
        p.user = user;
        p.id.set(Some(s.id));
        p.create.set(s.create);
        *p.snap.borrow_mut() = Some(s);
        Value::native(p)
    }
    pub fn from_handle(h: OwnedHandle, info: Option<Value>) -> Value {
        let p = Self::blank();
        p.adopt(h);
        *p.info.borrow_mut() = info;
        Value::native(p)
    }
    /// Takes over the handle of a process just started.
    fn adopt(&self, h: OwnedHandle) {
        self.id.set(Some(unsafe { GetProcessId(h.as_raw_handle() as _) }));
        self.create.set(times(&h).map_or(0, |t| t[0]));
        *self.snap.borrow_mut() = None;
        *self.handle.borrow_mut() = Some(Rc::new(h));
    }
    pub fn id(&self) -> u32 {
        self.id.get().unwrap_or(0)
    }
    pub fn name(&self) -> Rc<str> {
        self.snap().map_or_else(|| self.image().map_or("".into(), |p| Path::new(&p).file_stem().map_or("".into(), |s| s.to_string_lossy().into())), |s| s.name.clone())
    }
    fn snap(&self) -> Option<Rc<Snap>> {
        let id = self.id.get()?;
        if self.snap.borrow().is_none() {
            // The id may belong to a new process by now.
            *self.snap.borrow_mut() = snap_of(id).filter(|s| self.create.get() == 0 || s.create == self.create.get());
        }
        self.snap.borrow().clone()
    }

    /// Opens the process with more rights. Fails when it is gone.
    fn open(&self, rights: u32) -> IoResult<OwnedHandle> {
        let h = unsafe { OpenProcess(rights | PROCESS_QUERY_LIMITED_INFORMATION, 0, self.id()) };
        if h.is_null() {
            return Err(Error::last_os_error());
        }
        let h = unsafe { OwnedHandle::from_raw_handle(h as _) };
        match times(&h) {
            Some(t) if self.create.get() != 0 && t[0] != self.create.get() => Err(Error::from_raw_os_error(ERROR_INVALID_PARAMETER as i32)),
            _ => Ok(h),
        }
    }
    pub fn handle(&self) -> IoResult<Rc<OwnedHandle>> {
        if let Some(h) = &*self.handle.borrow() {
            return Ok(h.clone());
        }
        let h = Rc::new(self.open(BASIC)?);
        *self.handle.borrow_mut() = Some(h.clone());
        Ok(h)
    }
    pub fn exited(&self) -> bool {
        match self.handle() {
            Ok(h) => unsafe { WaitForSingleObject(h.as_raw_handle() as _, 0) == WAIT_OBJECT_0 },
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => !snap_of(self.id()).is_some_and(|s| self.create.get() == 0 || s.create == self.create.get()),
            Err(_) => true,
        }
    }
    pub fn exit_code(&self) -> Option<i32> {
        let h = self.handle().ok()?;
        let mut c = 0;
        (self.exited() && unsafe { GetExitCodeProcess(h.as_raw_handle() as _, &mut c) } != 0).then_some(c as i32)
    }
    pub fn kill(&self) -> IoResult<()> {
        if self.exited() {
            return Ok(());
        }
        let end = |h: &OwnedHandle| unsafe {
            // .NET ends processes with -1.
            if TerminateProcess(h.as_raw_handle() as _, u32::MAX) != 0 { Ok(()) } else { Err(Error::last_os_error()) }
        };
        // The handle of a child we started already has the right.
        if let Ok(h) = self.handle() {
            if end(&h).is_ok() {
                return Ok(());
            }
        }
        let h = self.open(PROCESS_TERMINATE)?;
        match end(&h) {
            Err(_) if self.exited() => Ok(()),
            r => r,
        }
    }
    /// Kills everything the process started, then the process.
    fn kill_tree(&self) -> IoResult<()> {
        let all = snapshot();
        let me = self.kill();
        let mut todo = vec![(self.id(), self.create.get())];
        while let Some((id, since)) = todo.pop() {
            for s in all.iter().filter(|s| s.parent == id && s.id != 0 && s.create >= since) {
                todo.push((s.id, s.create));
                if let Some(p) = as_proc(&Proc::from_snap(s.clone(), None)) {
                    let _ = p.kill();
                }
            }
        }
        me
    }
    pub fn image(&self) -> Option<String> {
        let h = self.handle().ok()?;
        let mut b = vec![0u16; 32768];
        let mut n = b.len() as u32;
        (unsafe { QueryFullProcessImageNameW(h.as_raw_handle() as _, 0, b.as_mut_ptr(), &mut n) } != 0).then(|| String::from_utf16_lossy(&b[..n as usize]))
    }
    fn command_line(&self) -> Option<String> {
        const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
        let h = self.handle().ok()?;
        let h = h.as_raw_handle() as HANDLE;
        unsafe {
            let mut n = 0;
            NtQueryInformationProcess(h, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut n);
            let mut b = vec![0u64; n as usize / 8 + 2];
            if n == 0 || NtQueryInformationProcess(h, PROCESS_COMMAND_LINE_INFORMATION, b.as_mut_ptr() as _, (b.len() * 8) as u32, &mut n) < 0 {
                return None;
            }
            let t = &*(b.as_ptr() as *const RawText);
            (!t.buf.is_null()).then(|| String::from_utf16_lossy(std::slice::from_raw_parts(t.buf, t.len as usize / 2)))
        }
    }
    pub fn modules(&self) -> IoResult<Vec<Value>> {
        let h = self.open(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let p = h.as_raw_handle() as HANDLE;
        unsafe {
            let mut m: Vec<HMODULE> = vec![std::ptr::null_mut(); 512];
            loop {
                let mut need = 0;
                if K32EnumProcessModulesEx(p, m.as_mut_ptr(), (m.len() * size_of::<HMODULE>()) as u32, &mut need, LIST_MODULES_ALL) == 0 {
                    return Err(Error::last_os_error());
                }
                let n = need as usize / size_of::<HMODULE>();
                let full = n > m.len();
                m.resize(n, std::ptr::null_mut());
                if !full {
                    break;
                }
            }
            let mut b = vec![0u16; 32768];
            Ok(m.into_iter()
                .filter_map(|x| {
                    let n = K32GetModuleFileNameExW(p, x, b.as_mut_ptr(), b.len() as u32) as usize;
                    let mut i: MODULEINFO = std::mem::zeroed();
                    if n == 0 || K32GetModuleInformation(p, x, &mut i, size_of::<MODULEINFO>() as u32) == 0 {
                        return None;
                    }
                    let path = String::from_utf16_lossy(&b[..n]);
                    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
                    Some(Value::native(Module { path: path.into(), base: i.lpBaseOfDll as i64, size: i.SizeOfImage as i32, entry: i.EntryPoint as i64 }))
                })
                .collect())
        }
    }
    fn threads(&self) -> Vec<Value> {
        let mut o = Vec::new();
        let date = |t: i64| Value::Date(DateTime::from_filetime(t).to_local());
        raw(|p, t| {
            if p.id as u32 != self.id() || self.create.get() != 0 && p.create != self.create.get() {
                return;
            }
            o = t
                .iter()
                .map(|t| {
                    obj(
                        "System.Diagnostics.ProcessThread",
                        [
                            ("BasePriority", Value::Int(t.base)),
                            ("CurrentPriority", Value::Int(t.prio)),
                            ("Id", Value::Int(t.tid as i32)),
                            ("PriorityBoostEnabled", Value::Null),
                            ("PriorityLevel", Value::Null),
                            ("StartAddress", Value::Long(t.start as i64)),
                            ("ThreadState", enum_int("System.Diagnostics.ThreadState", t.state as i64)),
                            // The reason only means something for a waiting thread.
                            ("WaitReason", if t.state == 5 { enum_int("System.Diagnostics.ThreadWaitReason", wait_reason(t.reason)) } else { Value::Null }),
                            ("PrivilegedProcessorTime", Value::Span(t.kernel)),
                            ("StartTime", date(t.create)),
                            ("TotalProcessorTime", Value::Span(t.kernel + t.user)),
                            ("UserProcessorTime", Value::Span(t.user)),
                            ("Site", Value::Null),
                            ("Container", Value::Null),
                        ],
                    )
                })
                .collect();
        });
        o
    }
    fn window(&self) -> Option<HWND> {
        struct Find(u32, HWND);
        unsafe extern "system" fn each(w: HWND, p: LPARAM) -> i32 {
            unsafe {
                let f = &mut *(p as *mut Find);
                let mut id = 0;
                GetWindowThreadProcessId(w, &mut id);
                // The main window is visible and belongs to no other one.
                if id == f.0 && GetWindow(w, GW_OWNER).is_null() && IsWindowVisible(w) != 0 {
                    f.1 = w;
                    return 0;
                }
                1
            }
        }
        let mut f = Find(self.id.get()?, std::ptr::null_mut());
        unsafe { EnumWindows(Some(each), &mut f as *mut _ as LPARAM) };
        (!f.1.is_null()).then_some(f.1)
    }
    /// Account of the process as `DOMAIN\name`.
    pub fn owner(&self) -> Option<Rc<str>> {
        let h = self.handle().ok()?;
        token_user(h.as_raw_handle() as _)
    }
    fn start_info(&self, sh: &mut Shell) -> R<Value> {
        if let Some(i) = &*self.info.borrow() {
            return Ok(i.clone());
        }
        if self.id.get().is_some() {
            return net_err("System.InvalidOperationException", "Process was not started by this object, so requested information cannot be determined.");
        }
        let i = new_info(sh, &[])?;
        *self.info.borrow_mut() = Some(i.clone());
        Ok(i)
    }

    /// `Process.Start()` with the settings of a `ProcessStartInfo`.
    fn start(&self, sh: &mut Shell, info: &Value) -> R<bool> {
        let mut text = |n: &str| -> R<Rc<str>> {
            let v = sh.get_member(info, n)?;
            sh.to_str(&v)
        };
        let (file, mut args, dir, verb, user, domain) = (text("FileName")?, text("Arguments")?.to_string(), text("WorkingDirectory")?, text("Verb")?, text("UserName")?, text("Domain")?);
        let clear = text("PasswordInClearText")?;
        let show = text("WindowStyle")?;
        if file.is_empty() {
            return net_err("System.InvalidOperationException", "Cannot start process because a file name has not been provided.");
        }
        let list = sh.get_member(info, "ArgumentList")?.to_vec();
        if !list.is_empty() {
            let mut v = Vec::new();
            for x in &list {
                v.push(quote(&sh.to_str(x)?));
            }
            args = v.join(" ");
        }
        let mut flag = |n: &str| -> R<bool> { Ok(sh.get_member(info, n)?.truthy()) };
        let shell = flag("UseShellExecute")?;
        let redirect = [flag("RedirectStandardInput")?, flag("RedirectStandardOutput")?, flag("RedirectStandardError")?];
        let (hidden, profile) = (flag("CreateNoWindow")?, flag("LoadUserProfile")?);
        let show = match &*show {
            "Hidden" => SW_HIDE,
            "Minimized" => SW_SHOWMINIMIZED,
            "Maximized" => SW_SHOWMAXIMIZED,
            _ => SW_SHOWNORMAL,
        };
        let here = if dir.is_empty() { sh.fs_location().to_string() } else { dir.to_string() };
        let failed = |e: Error| win32_error(&e, start_error(&file, &here, &e));
        if shell {
            if redirect.contains(&true) {
                return net_err("System.InvalidOperationException", "The Process object must have the UseShellExecute property set to false in order to redirect IO streams.");
            }
            return match shell_open(&file, &args, &here, (!verb.is_empty()).then_some(&verb), show) {
                Ok(Some(h)) => {
                    self.adopt(h);
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(e) => failed(e),
            };
        }
        // The child writes to the same place as the shell.
        let mut l = Launch { file: file.to_string(), args, dir: here.clone(), profile, attach: !hidden || !std::io::IsTerminal::is_terminal(&std::io::stdout()), ..Default::default() };
        if hidden {
            l.flags |= CREATE_NO_WINDOW;
        }
        if show != SW_SHOWNORMAL {
            l.show = Some(show as u16);
        }
        if let Value::Hash(h) = sh.get_member(info, "Environment")? {
            let mut env = Vec::new();
            for (k, v) in h.entries() {
                let k = k.to_string_lossy();
                if !v.is_null() {
                    env.push((k, sh.to_str(&v)?.to_string()));
                }
            }
            l.env = Some(env);
        }
        if !user.is_empty() {
            let mut pass = clear.to_string();
            let p = sh.get_member(info, "Password")?;
            if let Some(s) = p.as_native::<rsh_core::dotnet::text::Secure>() {
                pass = s.reveal();
            }
            l.login = Some((if domain.is_empty() { ".".into() } else { domain.to_string() }, user.to_string(), pass));
        }
        let enc = |sh: &mut Shell, n: &str| -> R<Enc> { Ok(Enc::from_value(&sh.get_member(info, n)?).unwrap_or_else(console_enc)) };
        let encs = [enc(sh, "StandardInputEncoding")?, enc(sh, "StandardOutputEncoding")?, enc(sh, "StandardErrorEncoding")?];
        let mut ours: [Option<OwnedHandle>; 3] = [None, None, None];
        for i in 0..3 {
            if redirect[i] {
                let (r, w) = match std::io::pipe() {
                    Ok(p) => p,
                    Err(e) => return failed(e),
                };
                let (a, b) = if i == 0 { (OwnedHandle::from(w), OwnedHandle::from(r)) } else { (OwnedHandle::from(r), OwnedHandle::from(w)) };
                ours[i] = Some(a);
                l.std[i] = Some(b);
            }
        }
        let c = match create(l) {
            Ok(c) => c,
            Err(e) => return failed(e),
        };
        self.adopt(c.process);
        let [i, o, e] = ours;
        *self.pipes.borrow_mut() = [i.map(|h| PipeOut::value(h, encs[0])), o.map(|h| PipeIn::value(h, encs[1])), e.map(|h| PipeIn::value(h, encs[2]))];
        Ok(true)
    }
}

pub fn start_error(file: &str, dir: &str, e: &Error) -> String {
    format!("An error occurred trying to start process '{file}' with working directory '{dir}'. {}", os_text(e))
}

/// Quotes one argument so that C programs read it back unchanged.
fn quote(s: &str) -> String {
    if !s.is_empty() && !s.contains([' ', '\t', '\n', '\x0b', '"']) {
        return s.to_string();
    }
    let mut o = String::from("\"");
    let mut back = 0;
    for c in s.chars() {
        if c == '\\' {
            back += 1;
            continue;
        }
        let n = if c == '"' { back * 2 + 1 } else { back };
        o.extend(std::iter::repeat_n('\\', n));
        back = 0;
        o.push(c);
    }
    o.extend(std::iter::repeat_n('\\', back * 2));
    o.push('"');
    o
}

/// The kernel repeats its first seven reasons with an offset of seven.
fn wait_reason(r: u32) -> i64 {
    match r {
        0 | 7 => 0,
        1 | 8 => 1,
        2 | 9 => 2,
        3 | 10 => 3,
        4 | 11 => 4,
        5 | 12 => 5,
        6 | 13 => 6,
        14 => 7,
        15 => 8,
        16 => 9,
        17 => 10,
        18 => 11,
        19 => 12,
        _ => 13,
    }
}

thread_local! {
    static ACCOUNTS: RefCell<Vec<(Vec<u8>, Option<Rc<str>>)>> = const { RefCell::new(Vec::new()) };
}

/// Name of an account id. Lookups are slow, so results are kept.
fn account(sid: PSID) -> Option<Rc<str>> {
    unsafe {
        let key = std::slice::from_raw_parts(sid as *const u8, GetLengthSid(sid) as usize).to_vec();
        if let Some(n) = ACCOUNTS.with(|a| a.borrow().iter().find(|x| x.0 == key).map(|x| x.1.clone())) {
            return n;
        }
        let (mut n, mut d) = ([0u16; 256], [0u16; 256]);
        let (mut nl, mut dl, mut kind) = (256, 256, 0);
        let r: Option<Rc<str>> = (LookupAccountSidW(std::ptr::null(), sid, n.as_mut_ptr(), &mut nl, d.as_mut_ptr(), &mut dl, &mut kind) != 0).then(|| {
            let (n, d) = (from_wide(&n), from_wide(&d));
            if d.is_empty() { n.into() } else { format!("{d}\\{n}").into() }
        });
        ACCOUNTS.with(|a| a.borrow_mut().push((key, r.clone())));
        r
    }
}

fn token_user(p: HANDLE) -> Option<Rc<str>> {
    unsafe {
        let mut t = std::ptr::null_mut();
        if OpenProcessToken(p, TOKEN_QUERY, &mut t) == 0 {
            return None;
        }
        let mut b = [0u64; 32];
        let mut n = 0;
        let ok = GetTokenInformation(t, TokenUser, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut n);
        CloseHandle(t);
        if ok == 0 { None } else { account((*(b.as_ptr() as *const TOKEN_USER)).User.Sid) }
    }
}
/// Account the shell runs as.
pub fn my_account() -> Option<Rc<str>> {
    token_user(unsafe { GetCurrentProcess() })
}

const PROPS: &[&str] = &[
    "Name", "Id", "PriorityClass", "FileVersion", "HandleCount", "WorkingSet", "PagedMemorySize", "PrivateMemorySize", "VirtualMemorySize", "TotalProcessorTime", "SI", "Handles", "VM", "WS", "PM", "NPM", "Path",
    "CommandLine", "Parent", "Company", "CPU", "ProductVersion", "Description", "Product", "__NounName", "SafeHandle", "Handle", "BasePriority", "ExitCode", "HasExited", "StartTime", "ExitTime", "MachineName",
    "MaxWorkingSet", "MinWorkingSet", "Modules", "NonpagedSystemMemorySize64", "NonpagedSystemMemorySize", "PagedMemorySize64", "PagedSystemMemorySize64", "PagedSystemMemorySize", "PeakPagedMemorySize64",
    "PeakPagedMemorySize", "PeakWorkingSet64", "PeakWorkingSet", "PeakVirtualMemorySize64", "PeakVirtualMemorySize", "PriorityBoostEnabled", "PrivateMemorySize64", "ProcessorAffinity", "SessionId", "StartInfo",
    "Threads", "VirtualMemorySize64", "EnableRaisingEvents", "StandardInput", "StandardOutput", "StandardError", "WorkingSet64", "SynchronizingObject", "MainModule", "MainWindowHandle", "MainWindowTitle",
    "Responding", "PrivilegedProcessorTime", "UserProcessorTime", "ProcessName", "Site", "Container",
];

impl NativeObj for Proc {
    fn type_name(&self) -> Rc<str> {
        TYPE.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = names(&[TYPE, "System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"]);
        if self.user.is_some() {
            v.insert(0, "System.Diagnostics.Process#IncludeUserName".into());
        }
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = names(PROPS);
        if self.user.is_some() {
            v.insert(0, "UserName".into());
        }
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "CloseMainWindow", "Dispose", "Kill", "Refresh", "Start", "WaitForExit", "WaitForInputIdle"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let k = n.to_ascii_lowercase();
        let small = |v: usize| Value::Int(v as i32);
        let big = |v: usize| Value::Long(v as i64);
        let date = |t: i64| Value::Date(DateTime::from_filetime(t).to_local());
        // The system's own processes tell nobody their times.
        let closed = matches!(self.id(), 0 | 4);
        let s = || self.snap();
        let num = |f: fn(&Snap) -> usize, wide: bool| Some(s().map_or(Value::Null, |s| if wide { big(f(&s)) } else { small(f(&s)) }));
        let time = |f: fn(&Snap) -> i64, i: &[usize]| {
            if closed {
                return None;
            }
            // Of a process that ended only the handle knows the times.
            match s() {
                Some(s) if self.handle.borrow().is_none() => Some(f(&s)),
                _ => times(&*self.handle().ok()?).map(|t| i.iter().map(|i| t[*i]).sum()),
            }
        };
        let version = |k: &str| {
            let p = self.image()?;
            note(&rsh_core::dotnet::io::version_info(Path::new(&p)), k)
        };
        let or_null = |v: Option<Value>| Some(v.unwrap_or(Value::Null));
        match k.as_str() {
            "name" | "processname" => {
                // An ended process has no name any more.
                let n = self.name();
                Some(if self.id.get().is_none() || n.is_empty() { Value::Null } else { Value::Str(n) })
            },
            "id" => or_null(self.id.get().map(|i| Value::Int(i as i32))),
            "username" => self.user.clone().map(|u| if u.is_empty() { Value::Null } else { Value::Str(u) }),
            "handlecount" | "handles" => num(|s| s.handles as usize, false),
            "si" | "sessionid" => num(|s| s.session as usize, false),
            "basepriority" => num(|s| s.prio as usize, false),
            "ws" | "workingset64" => num(|s| s.ws, true),
            "workingset" => num(|s| s.ws, false),
            "pm" | "pagedmemorysize64" => num(|s| s.pagefile, true),
            "pagedmemorysize" => num(|s| s.pagefile, false),
            "npm" | "nonpagedsystemmemorysize64" => num(|s| s.nonpaged, true),
            "nonpagedsystemmemorysize" => num(|s| s.nonpaged, false),
            "vm" | "virtualmemorysize64" => num(|s| s.virt, true),
            "virtualmemorysize" => num(|s| s.virt, false),
            "privatememorysize64" => num(|s| s.private, true),
            "privatememorysize" => num(|s| s.private, false),
            "pagedsystemmemorysize64" => num(|s| s.paged_sys, true),
            "pagedsystemmemorysize" => num(|s| s.paged_sys, false),
            "peakpagedmemorysize64" => num(|s| s.peak_pagefile, true),
            "peakpagedmemorysize" => num(|s| s.peak_pagefile, false),
            "peakworkingset64" => num(|s| s.peak_ws, true),
            "peakworkingset" => num(|s| s.peak_ws, false),
            "peakvirtualmemorysize64" => num(|s| s.peak_virt, true),
            "peakvirtualmemorysize" => num(|s| s.peak_virt, false),
            "cpu" => or_null(time(|s| s.user + s.kernel, &[2, 3]).map(|t| Value::Double(t as f64 / 1e7))),
            "totalprocessortime" => or_null(time(|s| s.user + s.kernel, &[2, 3]).map(Value::Span)),
            "privilegedprocessortime" => or_null(time(|s| s.kernel, &[2]).map(Value::Span)),
            "userprocessortime" => or_null(time(|s| s.user, &[3]).map(Value::Span)),
            "starttime" => or_null(time(|s| s.create, &[0]).map(date)),
            "exittime" => or_null((self.exited() && self.id.get().is_some()).then(|| self.handle().ok().and_then(|h| times(&h)).map(|t| date(t[1]))).flatten()),
            "hasexited" => or_null((self.id.get().is_some() && !closed).then(|| Value::Bool(self.exited()))),
            "exitcode" => or_null(self.exit_code().map(Value::Int)),
            "path" => or_null(self.image().map(Value::string)),
            "commandline" => or_null(self.command_line().map(Value::string)),
            "parent" => or_null(s().and_then(|s| snap_of(s.parent).filter(|p| p.id != 0 && p.create <= s.create)).map(|p| Proc::from_snap(p, None))),
            "company" => or_null(version("CompanyName")),
            "description" => or_null(version("FileDescription")),
            "product" => or_null(version("ProductName")),
            "fileversion" => or_null(version("FileVersion")),
            "productversion" => or_null(version("ProductVersion")),
            "priorityclass" => {
                let h = self.handle().ok();
                let c = h.map_or(0, |h| unsafe { GetPriorityClass(h.as_raw_handle() as _) });
                Some(if c == 0 { Value::Null } else { enum_int("System.Diagnostics.ProcessPriorityClass", c as i64) })
            }
            "priorityboostenabled" => {
                let mut b = 0;
                or_null(self.handle().ok().and_then(|h| (unsafe { GetProcessPriorityBoost(h.as_raw_handle() as _, &mut b) } != 0).then_some(Value::Bool(b == 0))))
            }
            "processoraffinity" => {
                let (mut a, mut b) = (0, 0);
                or_null(self.handle().ok().and_then(|h| (unsafe { GetProcessAffinityMask(h.as_raw_handle() as _, &mut a, &mut b) } != 0).then_some(Value::Long(a as i64))))
            }
            "minworkingset" | "maxworkingset" => {
                let (mut a, mut b) = (0, 0);
                let r = self.open(PROCESS_QUERY_INFORMATION).ok().filter(|h| unsafe { GetProcessWorkingSetSize(h.as_raw_handle() as _, &mut a, &mut b) } != 0);
                or_null(r.map(|_| Value::Long(if k.starts_with("min") { a } else { b } as i64)))
            }
            "handle" | "safehandle" => or_null(self.handle().ok().map(|h| Value::Long(h.as_raw_handle() as i64))),
            "machinename" => Some(Value::str(".")),
            "modules" => Some(self.modules().map_or(Value::Null, Value::array)),
            "mainmodule" => or_null(self.modules().ok().and_then(|m| m.into_iter().next())),
            "threads" => Some(Value::array(self.threads())),
            "mainwindowhandle" => Some(Value::Long(self.window().map_or(0, |w| w as i64))),
            "mainwindowtitle" => Some(Value::string(self.window().map_or(String::new(), |w| unsafe {
                let mut b = [0u16; 1024];
                let n = GetWindowTextW(w, b.as_mut_ptr(), 1024);
                String::from_utf16_lossy(&b[..n.max(0) as usize])
            }))),
            "responding" => Some(Value::Bool(self.window().is_none_or(|w| unsafe { SendMessageTimeoutW(w, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 5000, std::ptr::null_mut()) != 0 }))),
            "standardinput" => or_null(self.pipes.borrow()[0].clone()),
            "standardoutput" => or_null(self.pipes.borrow()[1].clone()),
            "standarderror" => or_null(self.pipes.borrow()[2].clone()),
            "enableraisingevents" => Some(Value::Bool(self.events.get())),
            "__nounname" => Some(Value::str("Process")),
            "synchronizingobject" | "site" | "container" => Some(Value::Null),
            _ => None,
        }
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let done = |ok: i32| if ok != 0 { Ok(()) } else { let e = Error::last_os_error(); win32_error(&e, os_text(&e)) };
        let open = || self.open(PROCESS_SET_INFORMATION | PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION).or_else(|e| win32_error(&e, os_text(&e)));
        match n.to_ascii_lowercase().as_str() {
            "startinfo" => {
                *self.info.borrow_mut() = Some(v.clone());
                Some(Ok(()))
            }
            "enableraisingevents" => {
                self.events.set(v.truthy());
                Some(Ok(()))
            }
            "priorityclass" => {
                let c = match v {
                    Value::Str(s) => enum_value("System.Diagnostics.ProcessPriorityClass", s).as_i64(),
                    v => v.as_i64(),
                };
                let Some(c) = c else {
                    return Some(throw("System.Management.Automation.SetValueInvocationException", format!("Cannot convert value \"{}\" to type \"System.Diagnostics.ProcessPriorityClass\".", v.to_string_lossy()), "ExceptionWhenSetting", "NotSpecified", Value::Null));
                };
                Some(open().and_then(|h| done(unsafe { SetPriorityClass(h.as_raw_handle() as _, c as u32) })))
            }
            "processoraffinity" => Some(open().and_then(|h| done(unsafe { SetProcessAffinityMask(h.as_raw_handle() as _, v.as_i64().unwrap_or(0) as usize) }))),
            "priorityboostenabled" => Some(open().and_then(|h| done(unsafe { SetProcessPriorityBoost(h.as_raw_handle() as _, !v.truthy() as i32) }))),
            _ => None,
        }
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "get_startinfo" => self.start_info(sh),
            "kill" => {
                let r = if a.first().is_some_and(|v| v.truthy()) { self.kill_tree() } else { self.kill() };
                match r {
                    Ok(()) => Ok(Value::Empty),
                    Err(e) => win32_error(&e, os_text(&e)),
                }
            }
            "waitforexit" => {
                let ms = match a.first() {
                    Some(Value::Span(t)) => Some(t / 10_000),
                    Some(v) => v.as_i64(),
                    None => None,
                };
                let ms = ms.filter(|m| *m >= 0).map(|m| m as u64);
                match self.handle() {
                    Ok(h) => wait(sh, &h, ms).map(|r| if a.is_empty() { Value::Empty } else { Value::Bool(r) }),
                    Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => win32_error(&e, os_text(&e)),
                    // It ended before anyone waited.
                    Err(_) => Ok(if a.is_empty() { Value::Empty } else { Value::Bool(true) }),
                }
            }
            "waitforinputidle" => match self.open(PROCESS_QUERY_INFORMATION | PROCESS_SYNCHRONIZE) {
                Ok(h) => Ok(Value::Bool(unsafe { WaitForInputIdle(h.as_raw_handle() as _, a.first().and_then(|v| v.as_i64()).unwrap_or(-1) as u32) } == 0)),
                Err(e) => win32_error(&e, os_text(&e)),
            },
            "closemainwindow" => Ok(Value::Bool(self.window().is_some_and(|w| unsafe { PostMessageW(w, WM_CLOSE, 0, 0) != 0 }))),
            "refresh" => {
                *self.snap.borrow_mut() = None;
                Ok(Value::Empty)
            }
            "close" | "dispose" => {
                *self.pipes.borrow_mut() = [None, None, None];
                Ok(Value::Empty)
            }
            "start" => self.start_info(sh).and_then(|i| self.start(sh, &i)).map(Value::Bool),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        if self.id.get().is_none() { TYPE.into() } else { format!("{TYPE} ({})", self.name()) }
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let (id, create) = (self.id.get()?, self.create.get());
        Some(Box::new(move || {
            let p = Proc::blank();
            p.id.set(Some(id));
            p.create.set(create);
            Value::native(p)
        }))
    }
    as_any!();
}

/// A program file loaded into a process.
struct Module {
    path: Rc<str>,
    base: i64,
    size: i32,
    entry: i64,
}
impl NativeObj for Module {
    fn type_name(&self) -> Rc<str> {
        "System.Diagnostics.ProcessModule".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.Diagnostics.ProcessModule", "System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Size", "Company", "FileVersion", "ProductVersion", "Description", "Product", "ModuleName", "FileName", "BaseAddress", "ModuleMemorySize", "EntryPointAddress", "FileVersionInfo", "Site", "Container"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let info = || rsh_core::dotnet::io::version_info(Path::new(&*self.path));
        let v = |k: &str| Some(note(&info(), k).unwrap_or(Value::Null));
        match n.to_ascii_lowercase().as_str() {
            "size" => Some(Value::Int(self.size / 1024)),
            "modulename" => Some(Value::str(self.path.rsplit('\\').next().unwrap_or(&self.path))),
            "filename" => Some(Value::Str(self.path.clone())),
            "baseaddress" => Some(Value::Long(self.base)),
            "modulememorysize" => Some(Value::Int(self.size)),
            "entrypointaddress" => Some(Value::Long(self.entry)),
            "fileversioninfo" => Some(info()),
            "company" => v("CompanyName"),
            "fileversion" => v("FileVersion"),
            "productversion" => v("ProductVersion"),
            "description" => v("FileDescription"),
            "product" => v("ProductName"),
            "site" | "container" => Some(Value::Null),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        format!("System.Diagnostics.ProcessModule ({})", self.path.rsplit('\\').next().unwrap_or(&self.path))
    }
    as_any!();
}

// ---- static members -------------------------------------------------------------------------------

/// Finds the process object behind a value.
pub fn as_proc(v: &Value) -> Option<&Proc> {
    v.as_native::<Proc>()
}

fn no_id<T>(id: i64) -> R<T> {
    net_err("System.ArgumentException", format!("Process with an Id of {id} is not running."))
}

pub fn statics(sh: &mut Shell, ty: &str, n: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    if ty != TYPE {
        return None;
    }
    let a = a?;
    let text = |sh: &mut Shell, i: usize| a.get(i).map_or(Ok("".into()), |v| sh.to_str(v));
    Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
        ("getcurrentprocess", 0) => snap_of(std::process::id()).map_or_else(|| no_id(0), |s| Ok(Proc::from_snap(s, None))),
        ("getprocesses", 0 | 1) => Ok(Value::array(snapshot().into_iter().map(|s| Proc::from_snap(s, None)).collect())),
        ("getprocessbyid", 1 | 2) => {
            let id = a[0].as_i64().or_else(|| a[0].to_string_lossy().trim().parse().ok()).unwrap_or(-1);
            u32::try_from(id).ok().and_then(snap_of).map_or_else(|| no_id(id), |s| Ok(Proc::from_snap(s, None)))
        }
        ("getprocessesbyname", 1 | 2) => text(sh, 0).map(|n| {
            let n = if n.len() > 4 && n.to_ascii_lowercase().ends_with(".exe") { &n[..n.len() - 4] } else { &n };
            Value::array(snapshot().into_iter().filter(|s| eq_ci(&s.name, n)).map(|s| Proc::from_snap(s, None)).collect())
        }),
        ("start", 1 | 2) => {
            let info = if a.len() == 1 && !matches!(a[0], Value::Str(_)) {
                Ok(a[0].clone())
            } else {
                // A list of arguments is quoted, a string is passed on as it is.
                let list = a.get(1).filter(|v| matches!(v, Value::Array(_)));
                text(sh, 0).and_then(|f| {
                    let args = if list.is_some() { "".into() } else { text(sh, 1)? };
                    let i = new_info(sh, &[Value::Str(f), Value::Str(args)])?;
                    if let Some(l) = list {
                        sh.set_member(&i, "ArgumentList", l.clone())?;
                    }
                    Ok(i)
                })
            };
            info.and_then(|i| {
                let p = Proc::empty(i.clone());
                let started = match as_proc(&p) {
                    Some(x) => x.start(sh, &i)?,
                    None => false,
                };
                Ok(if started { p } else { Value::Null })
            })
        }
        ("enterdebugmode" | "leavedebugmode", 0) => Ok(Value::Empty),
        _ => return None,
    })
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    (ty == TYPE && a.is_empty()).then(|| Ok(Proc::empty(new_info(sh, &[])?)))
}

/// Error about one process in the wording of the process commands.
pub fn proc_error(v: &Value, msg: String, id: &str, cat: &str) -> ErrorRecord {
    ErrorRecord::new("Microsoft.PowerShell.Commands.ProcessCommandException", msg, id, cat, v.clone())
}

/// Command line of the debugger registered for crashes.
pub fn debugger() -> Option<String> {
    use rsh_core::provider::registry::{Key, RegData};
    let k = Key::open(r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\AeDebug", false).ok()?;
    match k.get("Debugger")? {
        RegData::Str(s) | RegData::Expand(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    }
}

