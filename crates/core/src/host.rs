//! Console access. Output goes through a shared buffer that a background
//! thread writes out, so scripts never wait for the terminal line by line.

use std::io::{IsTerminal, Read, Write};
use std::rc::Rc;
use std::sync::{Condvar, Mutex, OnceLock};

struct Shared {
    buf: Mutex<Vec<u8>>,
    wake: Condvar,
    /// Held while writing so that `flush` and the thread stay in order.
    io: Mutex<()>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

fn shared() -> &'static Shared {
    SHARED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("console-writer".into()).spawn(|| {
            let s = shared();
            loop {
                {
                    let mut b = s.buf.lock().unwrap();
                    while b.is_empty() {
                        b = s.wake.wait(b).unwrap();
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
                flush();
            }
        });
        Shared { buf: Mutex::new(Vec::with_capacity(1 << 16)), wake: Condvar::new(), io: Mutex::new(()) }
    })
}

/// Writes everything buffered so far.
pub fn flush() {
    let Some(s) = SHARED.get() else { return };
    let _io = s.io.lock().unwrap_or_else(|e| e.into_inner());
    let data = std::mem::take(&mut *s.buf.lock().unwrap_or_else(|e| e.into_inner()));
    if !data.is_empty() {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(&data);
        let _ = o.flush();
    }
}

fn push(b: &[u8]) {
    let s = shared();
    let mut g = s.buf.lock().unwrap_or_else(|e| e.into_inner());
    let was_empty = g.is_empty();
    g.extend_from_slice(b);
    let full = g.len() > 1 << 18;
    drop(g);
    if was_empty {
        s.wake.notify_one();
    }
    if full {
        flush();
    }
}

pub struct Host {
    /// Reading commands from a console.
    pub interactive: bool,
    /// `-NonInteractive`
    pub noninteractive: bool,
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    /// ANSI sequences are written to stdout.
    pub color: bool,
    pub color_err: bool,
    /// The cursor is not at the start of a line.
    pub mid_line: bool,
    /// Gets a copy of everything shown, without colours.
    pub transcript: Option<Box<dyn Write>>,
    pub forced_width: Option<usize>,
    /// Captured output while a job or nested host runs.
    pub capture: Option<std::sync::mpsc::Sender<(u8, String)>>,
    progress_shown: bool,
}

pub const RESET: &str = "\x1b[0m";

/// The colours of `$PSStyle`, shared by everything that writes to the screen.
pub struct Style {
    /// See `ST_*`.
    pub text: std::cell::RefCell<Vec<Rc<str>>>,
    /// Colours of file name extensions, with their dot.
    pub ext: std::cell::RefCell<Vec<(String, Rc<str>)>>,
    /// 0 = Host, 1 = PlainText, 2 = Ansi
    pub rendering: std::cell::Cell<i64>,
    pub max_width: std::cell::Cell<i64>,
    /// 0 = Minimal, 1 = Classic
    pub view: std::cell::Cell<i64>,
    pub osc: std::cell::Cell<bool>,
    pub auto_size: std::cell::Cell<bool>,
}
/// Names and defaults of the changeable colours, in the order of `ST_*`.
pub const STYLES: [(&str, &str); 15] = [
    ("FormatAccent", "32;1"), ("ErrorAccent", "36;1"), ("Error", "31;1"), ("Warning", "33;1"), ("Verbose", "33;1"), ("Debug", "33;1"), ("TableHeader", "32;1"), ("CustomTableHeaderLabel", "32;1;3"),
    ("FeedbackName", "33"), ("FeedbackText", "96"), ("FeedbackAction", "97"), ("Style", "33;1"), ("Directory", "44;1"), ("SymbolicLink", "36;1"), ("Executable", "32;1"),
];
pub const ST_ACCENT: usize = 0;
pub const ST_ERROR_ACCENT: usize = 1;
pub const ST_ERROR: usize = 2;
pub const ST_WARNING: usize = 3;
pub const ST_VERBOSE: usize = 4;
pub const ST_DEBUG: usize = 5;
pub const ST_HEADER: usize = 6;
pub const ST_CUSTOM: usize = 7;
pub const ST_PROGRESS: usize = 11;
pub const ST_DIRECTORY: usize = 12;
pub const ST_LINK: usize = 13;
pub const ST_EXE: usize = 14;

impl Style {
    fn new() -> Self {
        let ext = |l: &[&str], c: &str| l.iter().map(|x| (format!(".{x}"), Rc::from(format!("\x1b[{c}m")))).collect::<Vec<_>>();
        let mut e = ext(&["zip", "tgz", "gz", "tar", "nupkg", "cab", "7z"], "31;1");
        e.extend(ext(&["ps1", "psd1", "psm1", "ps1xml"], "33;1"));
        Style {
            text: std::cell::RefCell::new(STYLES.iter().map(|s| Rc::from(format!("\x1b[{}m", s.1))).collect()),
            ext: std::cell::RefCell::new(e),
            rendering: Default::default(),
            max_width: std::cell::Cell::new(120),
            view: Default::default(),
            osc: Default::default(),
            auto_size: Default::default(),
        }
    }
    pub fn get(&self, i: usize) -> Rc<str> {
        self.text.borrow()[i].clone()
    }
    /// Text that leaves for a file, a variable or another program.
    pub fn plain<'a>(&self, s: &'a str) -> std::borrow::Cow<'a, str> {
        if self.rendering.get() == 2 || !s.contains('\x1b') {
            s.into()
        } else {
            strip_ansi(s).into()
        }
    }
}
thread_local! {
    static STYLE: Rc<Style> = Rc::new(Style::new());
}
pub fn style() -> Rc<Style> {
    STYLE.with(|s| s.clone())
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

impl Host {
    pub fn new() -> Self {
        let stdout_tty = std::io::stdout().is_terminal();
        let stderr_tty = std::io::stderr().is_terminal();
        let plain = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) || std::env::var("TERM").is_ok_and(|t| t == "dumb");
        if stdout_tty || stderr_tty {
            enable_vt();
        }
        Host {
            interactive: false,
            noninteractive: false,
            stdout_tty,
            stderr_tty,
            color: stdout_tty && !plain,
            color_err: stderr_tty && !plain,
            mid_line: false,
            transcript: None,
            forced_width: None,
            capture: None,
            progress_shown: false,
        }
    }

    /// Colours reach the screen.
    pub fn colors(&self) -> bool {
        match style().rendering.get() {
            0 => self.color,
            r => r == 2,
        }
    }

    pub fn title(&self) -> String {
        console_title()
    }
    pub fn set_title(&mut self, t: &str) {
        set_console_title(t);
    }

    pub fn width(&self) -> usize {
        self.forced_width.or_else(|| console_size().map(|s| s.0)).unwrap_or(120)
    }
    pub fn height(&self) -> usize {
        console_size().map_or(50, |s| s.1)
    }

    pub fn write(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.clear_progress();
        if let Some(c) = &self.capture {
            let _ = c.send((6, s.to_string()));
            return;
        }
        self.mid_line = !s.ends_with('\n');
        if let Some(t) = &mut self.transcript {
            let _ = t.write_all(strip_ansi(s).as_bytes());
        }
        if !s.contains('\x1b') || self.colors() {
            push(s.as_bytes());
        } else {
            push(strip_ansi(s).as_bytes());
        }
    }
    pub fn write_line(&mut self, s: &str) {
        if self.capture.is_some() {
            self.write(s);
            return;
        }
        let mut l = String::with_capacity(s.len() + 2);
        l.push_str(s);
        l.push_str(if cfg!(windows) { "\r\n" } else { "\n" });
        self.write(&l);
    }

    /// Error text goes to stderr.
    pub fn write_error(&mut self, s: &str) {
        self.clear_progress();
        if let Some(c) = &self.capture {
            let _ = c.send((2, s.to_string()));
            return;
        }
        if let Some(t) = &mut self.transcript {
            let _ = writeln!(t, "{}\r", strip_ansi(s));
        }
        flush();
        let mut e = std::io::stderr().lock();
        if self.mid_line && self.stdout_tty && self.stderr_tty {
            let _ = e.write_all(b"\r\n");
            self.mid_line = false;
        }
        let color = match style().rendering.get() {
            0 => self.color_err,
            r => r == 2,
        };
        let t = if color { std::borrow::Cow::Borrowed(s) } else { std::borrow::Cow::Owned(strip_ansi(s)) };
        for l in t.split('\n') {
            let _ = e.write_all(l.trim_end_matches('\r').as_bytes());
            let _ = e.write_all(b"\r\n");
        }
    }

    /// Warning, verbose, debug and information messages.
    pub fn write_message(&mut self, stream: usize, msg: &str) {
        let (pre, col) = match stream {
            3 => ("WARNING: ", style().get(ST_WARNING)),
            4 => ("VERBOSE: ", style().get(ST_VERBOSE)),
            5 => ("DEBUG: ", style().get(ST_DEBUG)),
            _ => ("", "".into()),
        };
        if let Some(c) = &self.capture {
            let _ = c.send((stream as u8, msg.to_string()));
            return;
        }
        if col.is_empty() {
            self.write_line(&format!("{pre}{msg}"));
        } else {
            self.write_line(&format!("{col}{pre}{msg}{RESET}"));
        }
    }

    pub fn progress(&mut self, activity: &str, status: &str, pct: i64) {
        if !self.stdout_tty || self.capture.is_some() {
            return;
        }
        let w = self.width().min(120);
        let bar = 20;
        let fill = (pct.clamp(0, 100) as usize * bar) / 100;
        let text = if pct >= 0 { format!("{activity} [{}{}] {pct}% {status}", "#".repeat(fill), " ".repeat(bar - fill)) } else { format!("{activity} {status}") };
        let text: String = text.chars().take(w.saturating_sub(1)).collect();
        push(format!("\r\x1b[2K{}{text}{RESET}", style().get(ST_PROGRESS)).as_bytes());
        self.progress_shown = true;
    }
    pub fn clear_progress(&mut self) {
        if self.progress_shown {
            self.progress_shown = false;
            push(b"\r\x1b[2K");
        }
    }

    /// Reads a line from standard input. `None` at end of input.
    pub fn read_line(&mut self, prompt: &str) -> Option<String> {
        if !prompt.is_empty() {
            self.write(prompt);
        }
        flush();
        self.mid_line = false;
        let mut s = String::new();
        match std::io::stdin().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(s.trim_end_matches(['\n', '\r']).to_string()),
        }
    }

    /// Reads without echo, showing `*` for each character.
    pub fn read_secret(&mut self, prompt: &str) -> Option<String> {
        if !prompt.is_empty() {
            self.write(prompt);
        }
        flush();
        let r = read_hidden();
        self.write_line("");
        r
    }

    /// Asks the user to pick one of `opts` (`&` marks the hot key).
    pub fn choice(&mut self, title: &str, msg: &str, opts: &[&str], default: usize) -> usize {
        if self.noninteractive || !std::io::stdin().is_terminal() {
            return default;
        }
        if !title.is_empty() {
            self.write_line("");
            self.write_line(title);
        }
        self.write_line(msg);
        let key = |o: &str| o.split_once('&').and_then(|(_, r)| r.chars().next()).unwrap_or('?').to_ascii_uppercase();
        let text: Vec<String> = opts.iter().map(|o| format!("[{}] {}", key(o), o.replace('&', ""))).collect();
        loop {
            let p = format!("{}  (default is \"{}\"): ", text.join("  "), key(opts[default]));
            let Some(l) = self.read_line(&p) else { return default };
            let l = l.trim().to_string();
            if l.is_empty() {
                return default;
            }
            if let Some(i) = opts.iter().position(|o| o.replace('&', "").eq_ignore_ascii_case(&l) || l.len() == 1 && key(o) == l.chars().next().unwrap().to_ascii_uppercase()) {
                return i;
            }
        }
    }
}

/// Removes ANSI escape sequences.
pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            o.push(c);
            continue;
        }
        match it.peek() {
            Some('[') => {
                it.next();
                for x in it.by_ref() {
                    if ('@'..='~').contains(&x) {
                        break;
                    }
                }
            }
            Some(']') => {
                it.next();
                while let Some(x) = it.next() {
                    if x == '\x07' {
                        break;
                    }
                    if x == '\x1b' {
                        it.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    o
}

/// Columns a string occupies on screen, ignoring escape sequences.
pub fn display_width(s: &str) -> usize {
    if s.is_ascii() && !s.contains('\x1b') {
        return s.len();
    }
    strip_ansi(s).chars().map(char_width).sum()
}
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    match u {
        0x300..=0x36F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

#[cfg(windows)]
fn enable_vt() {
    use windows_sys::Win32::System::Console::*;
    unsafe {
        for h in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let h = GetStdHandle(h);
            let mut m = 0;
            if GetConsoleMode(h, &mut m) != 0 {
                SetConsoleMode(h, m | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT);
            }
        }
    }
}
#[cfg(not(windows))]
fn enable_vt() {}

#[cfg(windows)]
pub fn console_size() -> Option<(usize, usize)> {
    use windows_sys::Win32::System::Console::*;
    unsafe {
        for h in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let mut i: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(h), &mut i) != 0 {
                return Some(((i.srWindow.Right - i.srWindow.Left + 1) as usize, (i.srWindow.Bottom - i.srWindow.Top + 1) as usize));
            }
        }
    }
    None
}
#[cfg(not(windows))]
pub fn console_size() -> Option<(usize, usize)> {
    None
}

#[cfg(windows)]
fn read_hidden() -> Option<String> {
    use windows_sys::Win32::System::Console::*;
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        let mut m = 0;
        let tty = GetConsoleMode(h, &mut m) != 0;
        if tty {
            SetConsoleMode(h, m & !(ENABLE_ECHO_INPUT));
        }
        let mut s = String::new();
        let r = std::io::stdin().read_line(&mut s);
        if tty {
            SetConsoleMode(h, m);
        }
        match r {
            Ok(n) if n > 0 => Some(s.trim_end_matches(['\n', '\r']).to_string()),
            _ => None,
        }
    }
}
#[cfg(not(windows))]
fn read_hidden() -> Option<String> {
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).ok().filter(|n| *n > 0).map(|_| s.trim_end().to_string())
}

pub fn read_all_stdin() -> Vec<u8> {
    let mut v = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut v);
    v
}

/// Writes a control sequence straight to the console buffer.
pub fn raw(s: &str) {
    push(s.as_bytes());
}

/// SGR sequence for a `ConsoleColor`.
pub fn color_code(c: u8, bg: bool) -> String {
    // Console colours order blue before red, ANSI the other way round.
    const MAP: [u8; 16] = [30, 34, 32, 36, 31, 35, 33, 37, 90, 94, 92, 96, 91, 95, 93, 97];
    format!("\x1b[{}m", MAP[(c & 15) as usize] + if bg { 10 } else { 0 })
}

#[cfg(windows)]
mod con {
    use crate::types::{enum_def, enum_int, enum_value};
    use crate::value::{obj, Value};
    use windows_sys::Win32::System::Console::*;

    pub fn console_title() -> String {
        let mut b = [0u16; 1024];
        let n = unsafe { GetConsoleTitleW(b.as_mut_ptr(), 1024) };
        String::from_utf16_lossy(&b[..n as usize])
    }
    pub fn set_console_title(t: &str) {
        let w: Vec<u16> = t.encode_utf16().chain([0]).collect();
        unsafe { SetConsoleTitleW(w.as_ptr()) };
    }
    pub fn cursor() -> (i32, i32) {
        super::flush();
        unsafe {
            let mut i: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut i) != 0 {
                return (i.dwCursorPosition.X as i32, i.dwCursorPosition.Y as i32);
            }
        }
        (0, 0)
    }
    fn is_key(r: &INPUT_RECORD) -> Option<KEY_EVENT_RECORD> {
        if r.EventType as u32 != KEY_EVENT {
            return None;
        }
        let k = unsafe { r.Event.KeyEvent };
        // Shift, Ctrl, Alt and the lock keys alone do not count.
        (k.bKeyDown != 0 && !matches!(k.wVirtualKeyCode, 0x10..=0x12 | 0x14 | 0x90 | 0x91)).then_some(k)
    }
    pub fn key_available() -> bool {
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            let mut n = 0;
            if GetNumberOfConsoleInputEvents(h, &mut n) == 0 || n == 0 {
                return false;
            }
            let mut v: Vec<INPUT_RECORD> = vec![std::mem::zeroed(); n as usize];
            let mut got = 0;
            PeekConsoleInputW(h, v.as_mut_ptr(), n, &mut got);
            v[..got as usize].iter().any(|r| is_key(r).is_some())
        }
    }
    /// Waits for a key press: `ConsoleKeyInfo`.
    pub fn read_key(echo: bool) -> Value {
        super::flush();
        loop {
            let k = unsafe {
                let mut r: INPUT_RECORD = std::mem::zeroed();
                let mut n = 0;
                if ReadConsoleInputW(GetStdHandle(STD_INPUT_HANDLE), &mut r, 1, &mut n) == 0 {
                    return Value::Null;
                }
                is_key(&r)
            };
            let Some(k) = k else { continue };
            let c = char::from_u32(unsafe { k.uChar.UnicodeChar } as u32).unwrap_or('\0');
            if echo && !c.is_control() {
                super::raw(&c.to_string());
            }
            let s = k.dwControlKeyState;
            let m = (s & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0) as i64 | ((s & SHIFT_PRESSED != 0) as i64) << 1 | ((s & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0) as i64) << 2;
            let key = if enum_def("System.ConsoleKey").is_some() { enum_int("System.ConsoleKey", k.wVirtualKeyCode as i64) } else { Value::Int(k.wVirtualKeyCode as i32) };
            let mods = if m == 0 { enum_value("System.ConsoleModifiers", "None") } else { enum_int("System.ConsoleModifiers", m) };
            return obj("System.ConsoleKeyInfo", [("KeyChar", Value::Char(c)), ("Key", key), ("Modifiers", mods)]);
        }
    }
}
#[cfg(not(windows))]
mod con {
    use crate::value::Value;
    pub fn console_title() -> String {
        String::new()
    }
    pub fn set_console_title(t: &str) {
        super::raw(&format!("\x1b]0;{t}\x07"));
    }
    pub fn cursor() -> (i32, i32) {
        (0, 0)
    }
    pub fn key_available() -> bool {
        false
    }
    pub fn read_key(_: bool) -> Value {
        Value::Null
    }
}
pub use con::*;
