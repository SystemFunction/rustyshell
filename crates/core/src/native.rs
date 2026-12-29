//! External programs as pipeline stages.

use crate::binder::Arg;
use crate::encoding::decode_native;
use crate::error::{throw, ErrorRecord};
use crate::interp::{Shell, Target};
use crate::pipeline::{CommandRef, Sink};
use crate::value::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

struct Prog {
    path: Rc<str>,
    args: Vec<Arg>,
}

pub struct NativeStage {
    progs: Vec<Prog>,
    piped: bool,
    merge_err: bool,
    err_host: bool,
    children: Vec<Child>,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<(bool, Vec<u8>)>>,
    fmt: Option<crate::format::Formatter>,
    done: bool,
}

impl NativeStage {
    pub fn new(path: Rc<str>, args: Vec<Arg>, piped: bool, merge: bool, streams: &[Target; 7]) -> Self {
        NativeStage {
            progs: vec![Prog { path, args }],
            piped,
            merge_err: merge && matches!(streams[2], Target::Merge(_)) || matches!(streams[2], Target::File(_) | Target::Null | Target::Merge(_)),
            err_host: matches!(streams[2], Target::Host),
            children: vec![],
            stdin: None,
            rx: None,
            fmt: None,
            done: false,
        }
    }
    /// Programs can be joined directly when no stream needs to be seen.
    pub fn can_chain(&self, next: &NativeStage) -> bool {
        self.err_host && next.err_host
    }
    pub fn chain(&mut self, mut next: NativeStage) {
        self.progs.append(&mut next.progs);
    }

    pub fn begin(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        let to_host = out.is_host() && !self.merge_err && sh.host.capture.is_none() && sh.host.transcript.is_none();
        crate::host::flush();
        let n = self.progs.len();
        let cwd = sh.fs_location();
        let mut prev: Option<Stdio> = None;
        let (tx, rx) = channel();
        for (i, p) in self.progs.iter().enumerate() {
            if !Path::new(&*p.path).extension().is_some_and(|e| ["exe", "com", "bat", "cmd"].iter().any(|x| e.eq_ignore_ascii_case(x))) && cfg!(windows) {
                // Documents open with their associated program.
                self.done = true;
                return open_document(&p.path);
            }
            let mut c = Command::new(&*p.path);
            build_args(sh, &mut c, p)?;
            c.current_dir(&cwd);
            let first = i == 0;
            let last = i + 1 == n;
            c.stdin(match prev.take() {
                Some(s) => s,
                None if first && self.piped => Stdio::piped(),
                None => Stdio::inherit(),
            });
            c.stdout(if last && to_host { Stdio::inherit() } else { Stdio::piped() });
            c.stderr(if self.merge_err || sh.host.capture.is_some() { Stdio::piped() } else { Stdio::inherit() });
            let mut child = match c.spawn() {
                Ok(c) => c,
                Err(e) => {
                    self.done = true;
                    let name = Path::new(&*p.path).file_name().map_or(String::new(), |f| f.to_string_lossy().into_owned());
                    let hint = if e.raw_os_error() == Some(740) { "The requested operation requires elevation.".to_string() } else { e.to_string() };
                    return throw(
                        "System.Management.Automation.ApplicationFailedException",
                        format!("Program '{name}' failed to run: {hint}"),
                        "NativeCommandFailed",
                        "ResourceUnavailable",
                        Value::Null,
                    );
                }
            };
            if first {
                self.stdin = child.stdin.take();
            }
            if last {
                if let Some(o) = child.stdout.take() {
                    pump(o, false, tx.clone());
                }
            } else {
                prev = child.stdout.take().map(Stdio::from);
            }
            if let Some(e) = child.stderr.take() {
                pump(e, true, tx.clone());
            }
            self.children.push(child);
        }
        drop(tx);
        self.rx = Some(rx);
        // Windowed programs run on their own when nothing reads their output.
        if to_host && !self.piped && n == 1 && is_gui(&self.progs[0].path) {
            self.children.clear();
            self.done = true;
        }
        Ok(())
    }

    fn deliver(&mut self, sh: &mut Shell, err: bool, line: Vec<u8>, out: &mut dyn Sink) -> R<()> {
        let s = decode_native(&line);
        if !err {
            return out.write(sh, Value::string(s));
        }
        match &sh.streams[2].clone() {
            Target::Null => Ok(()),
            Target::Merge(m) => {
                let e = ErrorRecord::new("System.Management.Automation.RemoteException", &s, "NativeCommandError", "NotSpecified", Value::string(s.clone()));
                m.borrow_mut().push(Value::Native(NativeRef::new(e)));
                // Flushes the merged record in order.
                out.write(sh, Value::Empty).or(Ok(()))
            }
            Target::Call(f) => {
                let e = ErrorRecord::new("System.Management.Automation.RemoteException", &s, "NativeCommandError", "NotSpecified", Value::string(s.clone()));
                f(2, Value::Native(NativeRef::new(e)));
                Ok(())
            }
            Target::File(f) => {
                let _ = writeln!(f.borrow_mut(), "{s}\r");
                Ok(())
            }
            Target::Host => {
                sh.host.write_error(&s);
                Ok(())
            }
        }
    }

    pub fn process(&mut self, sh: &mut Shell, v: Value, out: &mut dyn Sink) -> R<()> {
        if !self.piped || self.done {
            return Ok(());
        }
        let mut text = String::new();
        match &v {
            Value::Str(s) if self.fmt.is_none() => {
                text.push_str(s);
                text.push_str("\r\n");
            }
            v => {
                let w = sh.host.width();
                let mut f = self.fmt.take().unwrap_or_else(|| crate::format::Formatter::new(w));
                f.write(sh, v, &mut |l: &str| {
                    text.push_str(&crate::host::style().plain(l));
                    text.push_str("\r\n");
                })?;
                self.fmt = Some(f);
            }
        }
        self.send(text.as_bytes());
        while let Some(Ok((e, l))) = self.rx.as_ref().map(|r| r.try_recv()) {
            self.deliver(sh, e, l, out)?;
        }
        Ok(())
    }

    fn send(&mut self, b: &[u8]) {
        if let Some(i) = &mut self.stdin {
            if i.write_all(b).is_err() {
                // The program closed its input; keep draining its output.
                self.stdin = None;
            }
        }
    }

    pub fn end(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        if let Some(mut f) = self.fmt.take() {
            let mut text = String::new();
            f.finish(sh, &mut |l: &str| {
                text.push_str(&crate::host::style().plain(l));
                text.push_str("\r\n");
            })?;
            self.send(text.as_bytes());
        }
        self.stdin = None;
        if self.done && self.children.is_empty() {
            return Ok(());
        }
        if let Some(rx) = self.rx.take() {
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok((e, l)) => self.deliver(sh, e, l, out)?,
                    Err(RecvTimeoutError::Timeout) => {
                        if let Err(e) = sh.check_interrupt() {
                            self.kill();
                            return Err(e);
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        let mut code = 0;
        for c in &mut self.children {
            code = match c.wait() {
                Ok(s) => s.code().unwrap_or(-1),
                Err(_) => -1,
            };
        }
        self.children.clear();
        self.done = true;
        sh.host.mid_line = false;
        sh.global.put(sh.syms.lastexit, Value::Int(code));
        // Ctrl+C reached the program first; the script ends with it.
        sh.check_interrupt()?;
        if code != 0 {
            sh.mark_failed();
            if sh.get_var("PSNativeCommandUseErrorActionPreference").is_some_and(|v| v.truthy()) {
                let name = Path::new(&*self.progs.last().unwrap().path).file_name().unwrap_or_default().to_string_lossy().into_owned();
                sh.write_error(Rc::new(ErrorRecord::new(
                    "System.Management.Automation.NativeCommandExitException",
                    format!("Program \"{name}\" ended with non-zero exit code: {code} (0x{:08X}).", code as u32),
                    "ProgramExitedWithNonZeroCode",
                    "NotSpecified",
                    Value::string(self.progs.last().unwrap().path.to_string()),
                )))?;
            }
        }
        Ok(())
    }

    fn kill(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.children.clear();
    }

    /// Cleans up when the pipeline ended before the program did.
    pub fn abandon(&mut self, failed: bool) {
        if !self.children.is_empty() {
            self.stdin = None;
            let _ = failed;
            self.kill();
        }
    }
}

/// Splits a byte stream into lines on its own thread.
fn pump(r: impl Read + Send + 'static, err: bool, tx: Sender<(bool, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut r = BufReader::with_capacity(1 << 16, r);
        loop {
            let mut l = Vec::new();
            match r.read_until(b'\n', &mut l) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    if l.last() == Some(&b'\n') {
                        l.pop();
                        if l.last() == Some(&b'\r') {
                            l.pop();
                        }
                    }
                    if tx.send((err, l)).is_err() {
                        return;
                    }
                }
            }
        }
    });
}

fn arg_strings(sh: &mut Shell, v: &Value, o: &mut Vec<String>) -> R<()> {
    match v {
        Value::Null | Value::Empty => {}
        v => match v.enumerate() {
            Some(items) => {
                for x in items {
                    arg_strings(sh, &x, o)?;
                }
            }
            None => {
                let s = sh.to_str(v)?;
                // `~` and `~\x` expand to the home directory.
                if s.starts_with('~') && (s.len() == 1 || matches!(s.as_bytes()[1], b'\\' | b'/')) {
                    o.push(format!("{}{}", crate::state::home(), &s[1..]));
                } else {
                    o.push(s.to_string());
                }
            }
        },
    }
    Ok(())
}

fn build_args(sh: &mut Shell, c: &mut Command, p: &Prog) -> R<()> {
    let base = Path::new(&*p.path).file_stem().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    // These parse their own command line, so quotes are passed as written.
    let raw = matches!(base.as_str(), "cmd" | "cscript" | "wscript" | "find");
    let mut a = Vec::new();
    for x in &p.args {
        match x {
            Arg::Pos(v) | Arg::Num(v, _) => arg_strings(sh, v, &mut a)?,
            Arg::Named { name, value: Some(v) } if &**name == "--%" => {
                let t = expand_percent(&v.to_str());
                push_all(c, &mut a, raw);
                raw_arg(c, &t);
                continue;
            }
            Arg::Named { name, value } => match value {
                None => a.push(format!("-{name}")),
                Some(v) => {
                    let mut t = Vec::new();
                    arg_strings(sh, v, &mut t)?;
                    a.push(format!("-{name}:{}", t.join(" ")));
                }
            },
        }
    }
    push_all(c, &mut a, raw);
    Ok(())
}

fn push_all(c: &mut Command, a: &mut Vec<String>, raw: bool) {
    for s in a.drain(..) {
        if raw {
            let q = s.is_empty() || s.contains([' ', '\t']) && !(s.starts_with('"') && s.ends_with('"') && s.len() > 1);
            raw_arg(c, &if q { format!("\"{s}\"") } else { s });
        } else {
            c.arg(s);
        }
    }
}

#[cfg(windows)]
fn raw_arg(c: &mut Command, s: &str) {
    use std::os::windows::process::CommandExt;
    c.raw_arg(s);
}
#[cfg(not(windows))]
fn raw_arg(c: &mut Command, s: &str) {
    c.arg(s);
}

/// `%NAME%` expansion after `--%`.
fn expand_percent(s: &str) -> String {
    let mut o = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        o.push_str(&rest[..i]);
        let r = &rest[i + 1..];
        match r.find('%').and_then(|j| std::env::var(&r[..j]).ok().map(|v| (j, v))) {
            Some((j, v)) => {
                o.push_str(&v);
                rest = &r[j + 1..];
            }
            None => {
                o.push('%');
                rest = r;
            }
        }
    }
    o.push_str(rest);
    o
}

/// Reads the PE header to tell windowed programs from console ones.
pub fn is_gui(path: &str) -> bool {
    let read = || -> std::io::Result<bool> {
        use std::io::{Seek, SeekFrom};
        let mut f = std::fs::File::open(path)?;
        let mut h = [0u8; 64];
        f.read_exact(&mut h)?;
        if &h[..2] != b"MZ" {
            return Ok(false);
        }
        let off = u32::from_le_bytes([h[60], h[61], h[62], h[63]]) as u64;
        f.seek(SeekFrom::Start(off + 24 + 68))?;
        let mut s = [0u8; 2];
        f.read_exact(&mut s)?;
        Ok(u16::from_le_bytes(s) == 2)
    };
    read().unwrap_or(false)
}

#[cfg(windows)]
pub fn open_document(path: &str) -> R<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let w: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let r = unsafe { ShellExecuteW(std::ptr::null_mut(), std::ptr::null(), w.as_ptr(), std::ptr::null(), std::ptr::null(), 1) } as isize;
    if r <= 32 {
        return throw(
            "System.Management.Automation.ApplicationFailedException",
            format!("Program '{path}' failed to run: No application is associated with the specified file for this operation."),
            "NativeCommandFailed",
            "ResourceUnavailable",
            Value::Null,
        );
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn open_document(path: &str) -> R<()> {
    crate::error::io(Command::new("xdg-open").arg(path).spawn().map(|_| ()), path)
}

pub fn path_exts() -> Vec<String> {
    std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').filter(|s| !s.is_empty()).map(|s| s.to_ascii_lowercase()).collect()
}

/// Files in `dir` named `stem.*`, found with a single directory query.
#[cfg(windows)]
fn probe(dir: &Path, stem: &str) -> Vec<String> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::*;
    let pat: Vec<u16> = dir.join(format!("{stem}.*")).to_string_lossy().encode_utf16().chain([0]).collect();
    let mut v = Vec::new();
    unsafe {
        let mut d: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileExW(pat.as_ptr(), FindExInfoBasic, &mut d as *mut _ as *mut _, FindExSearchNameMatch, std::ptr::null(), 0);
        if h == INVALID_HANDLE_VALUE {
            return v;
        }
        loop {
            if d.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                let n = d.cFileName.iter().position(|c| *c == 0).unwrap_or(260);
                v.push(String::from_utf16_lossy(&d.cFileName[..n]));
            }
            if FindNextFileW(h, &mut d) == 0 {
                break;
            }
        }
        FindClose(h);
    }
    v
}
#[cfg(not(windows))]
fn probe(dir: &Path, stem: &str) -> Vec<String> {
    if dir.join(stem).is_file() {
        vec![stem.to_string()]
    } else {
        vec![]
    }
}

fn classify(p: &Path) -> CommandRef {
    let s: Rc<str> = p.to_string_lossy().into();
    if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ps1")) {
        CommandRef::Script(s)
    } else {
        CommandRef::App(s)
    }
}

impl Shell {
    /// Finds a script or program by path or through `PATH`.
    pub fn find_external(&mut self, name: &str) -> Option<CommandRef> {
        if name.is_empty() || name.contains(['*', '?', '"', '<', '>', '|']) {
            return None;
        }
        let exts = path_exts();
        if name.contains(['\\', '/']) || name.as_bytes().get(1) == Some(&b':') {
            let p = PathBuf::from(self.resolve_fs_path(name));
            if p.is_file() {
                return Some(classify(&p));
            }
            for e in std::iter::once(".ps1".to_string()).chain(exts) {
                let q = PathBuf::from(format!("{}{e}", p.display()));
                if q.is_file() {
                    return Some(classify(&q));
                }
            }
            return None;
        }
        self.find_in_path(name, true).into_iter().next().map(|p| classify(&p))
    }

    /// All matches on `PATH`, best first.
    pub fn find_in_path(&self, name: &str, first: bool) -> Vec<PathBuf> {
        let exts = path_exts();
        let mut found = Vec::new();
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let hits = probe(&dir, name);
            let mut cand: Vec<(usize, String)> = Vec::new();
            for h in hits {
                let low = h.to_ascii_lowercase();
                let n = name.to_ascii_lowercase();
                if low == n {
                    cand.push((0, h));
                } else if low == format!("{n}.ps1") {
                    cand.push((1, h));
                } else if let Some(i) = exts.iter().position(|e| low == format!("{n}{e}")) {
                    cand.push((2 + i, h));
                }
            }
            // A bare name with an extension needs an exact match.
            if cfg!(windows) && name.contains('.') && dir.join(name).is_file() && !cand.iter().any(|c| c.0 == 0) {
                cand.push((0, name.to_string()));
            }
            cand.retain(|(k, n)| *k != 0 || n.contains('.') || !cfg!(windows));
            cand.sort();
            found.extend(cand.into_iter().map(|c| dir.join(c.1)));
            if first && !found.is_empty() {
                break;
            }
        }
        found
    }
}

/// Physical memory that is free right now, in bytes.
pub fn free_memory() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: the struct is plain data and carries its own size.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut m) != 0 {
                return m.ullAvailPhys;
            }
        }
    }
    u64::MAX
}
