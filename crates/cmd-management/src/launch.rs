//! Starting programs: `CreateProcess`, `ShellExecuteEx` and the streams of
//! redirected children.

use rsh_core::as_any;
use rsh_core::dotnet::names;
use rsh_core::encoding::Enc;
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::provider::wide;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Error, Read, Result as IoResult, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Environment::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Shell::*;

/// How a child is to be started.
#[derive(Default)]
pub struct Launch {
    pub file: String,
    /// Command line after the program name, passed on as it is.
    pub args: String,
    pub dir: String,
    /// `None` hands down the environment of the shell.
    pub env: Option<Vec<(String, String)>>,
    /// `SW_*` value for the first window.
    pub show: Option<u16>,
    pub flags: u32,
    /// Handles for input, output and errors. Without any, the child uses its
    /// console.
    pub std: [Option<OwnedHandle>; 3],
    /// Hand down the standard handles of the shell even without redirection.
    pub attach: bool,
    /// Domain, user, password.
    pub login: Option<(String, String, String)>,
    pub profile: bool,
}

pub struct Child {
    pub process: OwnedHandle,
    pub thread: OwnedHandle,
}

impl Child {
    /// Lets a child created with `CREATE_SUSPENDED` run.
    pub fn resume(&self) {
        unsafe { ResumeThread(self.thread.as_raw_handle() as _) };
    }
}

fn env_block(v: &[(String, String)]) -> Vec<u16> {
    let mut v: Vec<_> = v.iter().filter(|x| !x.0.is_empty()).collect();
    // Windows expects the names in order, without regard to case.
    v.sort_by_key(|x| x.0.to_uppercase());
    v.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    let mut b: Vec<u16> = v.iter().flat_map(|(k, x)| wide(&format!("{k}={x}"))).collect();
    b.push(0);
    if b.len() == 1 {
        b.push(0);
    }
    b
}

/// Copy of one of our own standard handles that a child may inherit.
fn own_std(which: u32) -> Option<OwnedHandle> {
    unsafe {
        let h = GetStdHandle(which);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut n = std::ptr::null_mut();
        let me = GetCurrentProcess();
        (DuplicateHandle(me, h, me, &mut n, 0, 1, DUPLICATE_SAME_ACCESS) != 0).then(|| OwnedHandle::from_raw_handle(n as _))
    }
}

pub fn create(mut l: Launch) -> IoResult<Child> {
    let file = l.file.trim();
    let mut line = wide(&match (file.starts_with('"'), l.args.is_empty()) {
        (true, true) => file.to_string(),
        (true, false) => format!("{file} {}", l.args),
        (false, true) => format!("\"{file}\""),
        (false, false) => format!("\"{file}\" {}", l.args),
    });
    let dir = wide(&l.dir);
    let dir = if l.dir.is_empty() { std::ptr::null() } else { dir.as_ptr() };
    let env = l.env.as_deref().map(env_block);
    let env = env.as_ref().map_or(std::ptr::null(), |e| e.as_ptr() as *const core::ffi::c_void);
    let mut flags = l.flags | CREATE_UNICODE_ENVIRONMENT;
    // Text output of the shell comes before that of the child.
    rsh_core::host::flush();
    unsafe {
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
        if let Some(s) = l.show {
            si.StartupInfo.dwFlags |= STARTF_USESHOWWINDOW;
            si.StartupInfo.wShowWindow = s;
        }
        let mut list: Vec<HANDLE> = Vec::new();
        if l.attach || l.std.iter().any(|h| h.is_some()) {
            for (i, w) in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].into_iter().enumerate() {
                if l.std[i].is_none() {
                    l.std[i] = own_std(w);
                }
                let h = l.std[i].as_ref().map_or(std::ptr::null_mut(), |h| h.as_raw_handle() as HANDLE);
                if !h.is_null() {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                    list.push(h);
                }
                match i {
                    0 => si.StartupInfo.hStdInput = h,
                    1 => si.StartupInfo.hStdOutput = h,
                    _ => si.StartupInfo.hStdError = h,
                }
            }
            si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
        }
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = if let Some((domain, user, pass)) = &l.login {
            let (d, u, mut p) = (wide(domain), wide(user), wide(pass));
            let mode = if l.profile { LOGON_WITH_PROFILE } else { 0 };
            let ok = CreateProcessWithLogonW(u.as_ptr(), d.as_ptr(), p.as_ptr(), mode, std::ptr::null(), line.as_mut_ptr(), flags, env, dir, &si.StartupInfo, &mut pi);
            let e = GetLastError();
            p.iter_mut().for_each(|c| *c = 0);
            SetLastError(e);
            ok
        } else {
            // Only the listed handles are inherited, so that a long-running
            // child does not keep unrelated pipes of the shell open.
            let mut attrs: Vec<u8> = Vec::new();
            if !list.is_empty() {
                let mut n = 0;
                InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut n);
                attrs.resize(n, 0);
                si.lpAttributeList = attrs.as_mut_ptr() as _;
                if InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &mut n) == 0
                    || UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, list.as_ptr() as _, list.len() * size_of::<HANDLE>(), std::ptr::null_mut(), std::ptr::null()) == 0
                {
                    return Err(Error::last_os_error());
                }
                si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
                flags |= EXTENDED_STARTUPINFO_PRESENT;
            }
            let ok = CreateProcessW(std::ptr::null(), line.as_mut_ptr(), std::ptr::null(), std::ptr::null(), !list.is_empty() as i32, flags, env, dir, &si.StartupInfo, &mut pi);
            let e = GetLastError();
            if !si.lpAttributeList.is_null() {
                DeleteProcThreadAttributeList(si.lpAttributeList);
            }
            SetLastError(e);
            ok
        };
        if ok == 0 {
            return Err(Error::last_os_error());
        }
        Ok(Child { process: OwnedHandle::from_raw_handle(pi.hProcess as _), thread: OwnedHandle::from_raw_handle(pi.hThread as _) })
    }
}

/// Opens a file, program or address the way Explorer does. There may be no
/// new process, for example when a running program shows the document.
pub fn shell_open(file: &str, args: &str, dir: &str, verb: Option<&str>, show: i32) -> IoResult<Option<OwnedHandle>> {
    rsh_core::host::flush();
    let (f, a, d, v) = (wide(file), wide(args), wide(dir), verb.map(wide));
    let (has_args, has_dir) = (!args.is_empty(), !dir.is_empty());
    // Shell extensions need a thread with a single-threaded apartment.
    let run = move || unsafe {
        use windows_sys::Win32::System::Com::*;
        let com = CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        let mut i: SHELLEXECUTEINFOW = std::mem::zeroed();
        i.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        i.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC;
        i.lpFile = f.as_ptr();
        if has_args {
            i.lpParameters = a.as_ptr();
        }
        if has_dir {
            i.lpDirectory = d.as_ptr();
        }
        if let Some(v) = &v {
            i.lpVerb = v.as_ptr();
        }
        i.nShow = show;
        let r = if ShellExecuteExW(&mut i) == 0 {
            Err(Error::last_os_error())
        } else {
            Ok((!i.hProcess.is_null()).then(|| OwnedHandle::from_raw_handle(i.hProcess as _)))
        };
        if com >= 0 {
            CoUninitialize();
        }
        r
    };
    std::thread::spawn(run).join().unwrap_or_else(|_| Err(Error::other("ShellExecuteEx failed")))
}

/// The environment a new session of the user would get.
pub fn fresh_env() -> Vec<(String, String)> {
    let mut v = Vec::new();
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) == 0 {
            return v;
        }
        let mut b = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut b, token, 0) != 0 {
            let mut p = b as *const u16;
            while *p != 0 {
                let n = (0..).take_while(|i| *p.add(*i) != 0).count();
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                // Entries such as `=C:=C:\dir` start with an equals sign.
                if let Some(i) = s.char_indices().skip(1).find(|c| c.1 == '=').map(|c| c.0) {
                    v.push((s[..i].to_string(), s[i + 1..].to_string()));
                }
                p = p.add(n + 1);
            }
            DestroyEnvironmentBlock(b);
        }
        CloseHandle(token);
    }
    v
}

// ---- jobs ---------------------------------------------------------------------------------------

/// Follows a process together with everything it starts.
pub struct Tree(OwnedHandle);

impl Tree {
    pub fn of(p: &OwnedHandle) -> Option<Tree> {
        unsafe {
            let j = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if j.is_null() {
                return None;
            }
            let j = Tree(OwnedHandle::from_raw_handle(j as _));
            (AssignProcessToJobObject(j.0.as_raw_handle() as _, p.as_raw_handle() as _) != 0).then_some(j)
        }
    }
    fn alive(&self) -> bool {
        unsafe {
            let mut i: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            QueryInformationJobObject(self.0.as_raw_handle() as _, JobObjectBasicAccountingInformation, &mut i as *mut _ as _, size_of_val(&i) as u32, std::ptr::null_mut()) != 0 && i.ActiveProcesses > 0
        }
    }
    pub fn wait(&self, sh: &mut Shell) -> R<()> {
        while self.alive() {
            sh.sleep(10)?;
        }
        Ok(())
    }
}

/// Waits for a process. `None` waits without limit; false after a timeout.
pub fn wait(sh: &mut Shell, h: &OwnedHandle, ms: Option<u64>) -> R<bool> {
    let from = std::time::Instant::now();
    loop {
        let left = ms.map_or(u64::MAX, |m| m.saturating_sub(from.elapsed().as_millis() as u64));
        // Short steps, so that Ctrl+C is noticed.
        let r = unsafe { WaitForSingleObject(h.as_raw_handle() as _, left.min(50) as u32) };
        if r == WAIT_OBJECT_0 {
            return Ok(true);
        }
        if left == 0 || r == WAIT_FAILED {
            return Ok(false);
        }
        sh.check_interrupt()?;
    }
}

// ---- redirected streams ---------------------------------------------------------------------------

/// Encoding console programs write with.
pub fn console_enc() -> Enc {
    match unsafe { GetConsoleOutputCP() } {
        0 | 65001 => Enc::Utf8,
        n => Enc::Cp(n),
    }
}

/// `StandardOutput` and `StandardError` of a child.
pub struct PipeIn {
    r: RefCell<Option<BufReader<std::fs::File>>>,
    enc: Enc,
}

impl PipeIn {
    pub fn value(h: OwnedHandle, enc: Enc) -> Value {
        Value::native(PipeIn { r: RefCell::new(Some(BufReader::new(h.into()))), enc })
    }
    fn line(&self) -> Option<String> {
        let mut g = self.r.borrow_mut();
        let r = g.as_mut()?;
        let mut b = Vec::new();
        r.read_until(b'\n', &mut b).ok().filter(|n| *n > 0)?;
        if b.last() == Some(&b'\n') {
            b.pop();
            if b.last() == Some(&b'\r') {
                b.pop();
            }
        }
        Some(self.enc.decode(&b))
    }
    fn end(&self) -> bool {
        self.r.borrow_mut().as_mut().is_none_or(|r| r.fill_buf().map_or(true, |b| b.is_empty()))
    }
    fn char(&self, take: bool) -> Option<char> {
        let mut g = self.r.borrow_mut();
        let r = g.as_mut()?;
        let b = r.fill_buf().ok()?;
        let first = *b.first()?;
        let n = if self.enc == Enc::Utf8 { [1, 2, 3, 4][(first.leading_ones().saturating_sub(1) as usize).min(3)].min(b.len()) } else { 1 };
        let c = self.enc.decode(&b[..n]).chars().next();
        if take {
            r.consume(n);
        }
        c
    }
}

impl NativeObj for PipeIn {
    fn type_name(&self) -> Rc<str> {
        "System.IO.StreamReader".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.IO.StreamReader", "System.IO.TextReader", "System.MarshalByRefObject", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["EndOfStream"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Peek", "Read", "ReadLine", "ReadLineAsync", "ReadToEnd", "ReadToEndAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("EndOfStream").then(|| Value::Bool(self.end()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("readline", 0) => self.line().map_or(Value::Null, Value::string),
            ("readtoend", 0) => {
                let mut b = Vec::new();
                if let Some(r) = self.r.borrow_mut().as_mut() {
                    let _ = r.read_to_end(&mut b);
                }
                Value::string(self.enc.decode(&b))
            }
            ("readlineasync", 0) => Task::done(self.line().map_or(Value::Null, Value::string)),
            ("readtoendasync", 0) => {
                let Some(mut r) = self.r.borrow_mut().take() else { return Some(Ok(Task::done(Value::str("")))) };
                let (tx, rx) = channel();
                std::thread::spawn(move || {
                    let mut b = Vec::new();
                    let _ = r.read_to_end(&mut b);
                    let _ = tx.send(b);
                });
                Value::native(Task { rx, enc: self.enc, v: RefCell::new(None) })
            }
            (m @ ("read" | "peek"), 0) => Value::Int(self.char(m == "read").map_or(-1, |c| c as i32)),
            ("close" | "dispose", 0) => {
                *self.r.borrow_mut() = None;
                Value::Empty
            }
            _ => return None,
        }))
    }
    as_any!();
}

/// Text that a thread is still reading.
struct Task {
    rx: Receiver<Vec<u8>>,
    enc: Enc,
    v: RefCell<Option<Value>>,
}
impl Task {
    fn done(v: Value) -> Value {
        Value::native(Task { rx: channel().1, enc: Enc::Utf8, v: RefCell::new(Some(v)) })
    }
    fn result(&self) -> Value {
        self.v.borrow_mut().get_or_insert_with(|| Value::string(self.enc.decode(&self.rx.recv().unwrap_or_default()))).clone()
    }
    fn ready(&self) -> bool {
        let mut v = self.v.borrow_mut();
        if v.is_none() {
            if let Ok(b) = self.rx.try_recv() {
                *v = Some(Value::string(self.enc.decode(&b)));
            }
        }
        v.is_some()
    }
}
impl NativeObj for Task {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.Tasks.Task`1[[System.String]]".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.Threading.Tasks.Task`1[[System.String]]", "System.Threading.Tasks.Task", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Result", "IsCompleted", "IsCompletedSuccessfully", "IsFaulted", "IsCanceled", "Status"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetAwaiter", "GetResult", "Wait"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "result" => self.result(),
            "iscompleted" | "iscompletedsuccessfully" => Value::Bool(self.ready()),
            "isfaulted" | "iscanceled" => Value::Bool(false),
            "status" => Value::str(if self.ready() { "RanToCompletion" } else { "WaitingForActivation" }),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "getawaiter" => Ok(me.clone()),
            "getresult" => Ok(self.result()),
            "wait" => {
                let end = a.first().and_then(|v| v.as_i64()).filter(|m| *m >= 0).map(|m| std::time::Instant::now() + std::time::Duration::from_millis(m as u64));
                while !self.ready() {
                    if end.is_some_and(|e| std::time::Instant::now() >= e) {
                        return Some(Ok(Value::Bool(false)));
                    }
                    if let Err(e) = sh.sleep(5) {
                        return Some(Err(e));
                    }
                }
                Ok(if a.is_empty() { Value::Empty } else { Value::Bool(true) })
            }
            _ => return None,
        })
    }
    as_any!();
}

/// `StandardInput` of a child.
pub struct PipeOut {
    w: RefCell<Option<std::fs::File>>,
    enc: Enc,
    flush: Cell<bool>,
}
impl PipeOut {
    pub fn value(h: OwnedHandle, enc: Enc) -> Value {
        Value::native(PipeOut { w: RefCell::new(Some(h.into())), enc, flush: Cell::new(true) })
    }
}
impl NativeObj for PipeOut {
    fn type_name(&self) -> Rc<str> {
        "System.IO.StreamWriter".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.IO.StreamWriter", "System.IO.TextWriter", "System.MarshalByRefObject", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["AutoFlush", "NewLine"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Flush", "Write", "WriteLine"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "autoflush" => Some(Value::Bool(self.flush.get())),
            "newline" => Some(Value::str("\r\n")),
            _ => None,
        }
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        n.eq_ignore_ascii_case("AutoFlush").then(|| {
            self.flush.set(v.truthy());
            Ok(())
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let nl = match n.to_ascii_lowercase().as_str() {
            "write" => "",
            "writeline" => "\r\n",
            "flush" => return Some(Ok(Value::Empty)),
            "close" | "dispose" => {
                *self.w.borrow_mut() = None;
                return Some(Ok(Value::Empty));
            }
            _ => return None,
        };
        let mut t = String::new();
        if let Some(v) = a.first() {
            match sh.to_str(v) {
                Ok(s) => t.push_str(&s),
                Err(e) => return Some(Err(e)),
            }
        }
        t.push_str(nl);
        Some(match self.w.borrow_mut().as_mut() {
            None => net_err("System.ObjectDisposedException", "Cannot write to a closed TextWriter."),
            Some(w) => match w.write_all(&self.enc.encode(&t)) {
                Ok(()) => Ok(Value::Empty),
                Err(e) => net_err("System.IO.IOException", rsh_core::provider::filesystem::os_text(&e)),
            },
        })
    }
    as_any!();
}
