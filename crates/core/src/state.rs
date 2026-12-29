//! Session state that is not part of the language: location, drives,
//! history and the hooks that cmdlet crates install.

use crate::interp::{CmdCtx, Shell};
use crate::pipeline::CommandRef;
use crate::provider::Drive;
use crate::text::Wildcard;
use crate::value::*;
use rustc_hash::FxHashMap;
use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

pub struct HistoryItem {
    pub id: i64,
    pub text: Rc<str>,
    pub status: Rc<str>,
    pub start: crate::datetime::DateTime,
    pub end: crate::datetime::DateTime,
}

pub struct State {
    /// Current location including the drive, e.g. `C:\Users` or `HKLM:\Software`.
    pub location: Rc<str>,
    /// Last file system location: the working directory of programs.
    pub fs_location: Rc<str>,
    /// Last location per drive (lowercase name).
    pub drive_locations: FxHashMap<String, Rc<str>>,
    pub location_stacks: FxHashMap<String, Vec<Rc<str>>>,
    pub previous_locations: Vec<Rc<str>>,
    pub next_locations: Vec<Rc<str>>,
    pub drives: Vec<Drive>,
    pub command_epoch: u64,
    pub command_cache: FxHashMap<Rc<str>, (u64, CommandRef)>,
    /// Number of loaded script modules; zero skips module lookups.
    pub modules_active: u32,
    /// `$using:` values inside jobs and parallel blocks.
    pub using_vars: Option<Rc<PsHash>>,
    /// Set to stop this session when it runs as a job; replaces Ctrl+C.
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub failures: u64,
    /// A command of the pipeline that just ended reported an error.
    pub stage_failed: bool,
    /// Text of the calculated column that failed last.
    pub column_failed: Option<String>,
    /// Argument being bound, to point at it when binding fails.
    pub bind_at: u32,
    /// Objects that cross a thread are copied as they are now, like the
    /// results of another process.
    pub by_value: bool,
    /// Evaluating the operand of `return`.
    pub returning: bool,
    pub pipelines: Vec<u64>,
    pub stop_depth: Option<Rc<CmdCtx>>,
    pub confirm_all: Cell<bool>,
    pub history: Vec<HistoryItem>,
    /// Command line the prompt records in place of the one typed (`Invoke-History`).
    pub history_text: Option<Rc<str>>,
    /// The debugger wants to hear about steps.
    pub debug_on: bool,
    /// Events of other threads may be waiting.
    pub events_on: bool,
    pub type_data: FxHashMap<String, Members>,
    /// Default display properties by lowercase type name.
    pub display_sets: FxHashMap<String, Vec<Rc<str>>>,
    pub started: std::time::Instant,
    pub command_name: String,
    pub is_login: bool,
    pub debug_trace: u8,
    /// Code of the last script that ended with `exit`.
    pub script_exit: Option<i32>,
    /// `[Environment]::ExitCode`
    pub exit_code: i32,
    wildcards: FxHashMap<(Rc<str>, bool), Rc<Wildcard>>,
}

impl State {
    pub fn new() -> Self {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "C:\\".into());
        let cwd = cwd.strip_prefix(r"\\?\").map(String::from).unwrap_or(cwd);
        State {
            location: cwd.as_str().into(),
            fs_location: cwd.into(),
            drive_locations: Default::default(),
            location_stacks: Default::default(),
            previous_locations: vec![],
            next_locations: vec![],
            drives: vec![],
            command_epoch: 0,
            command_cache: Default::default(),
            modules_active: 0,
            using_vars: None,
            cancel: None,
            failures: 0,
            stage_failed: false,
            column_failed: None,
            bind_at: u32::MAX,
            by_value: false,
            returning: false,
            pipelines: vec![],
            stop_depth: None,
            confirm_all: Cell::new(false),
            history: vec![],
            history_text: None,
            debug_on: false,
            events_on: false,
            type_data: Default::default(),
            display_sets: Default::default(),
            started: std::time::Instant::now(),
            command_name: String::new(),
            is_login: false,
            debug_trace: 0,
            script_exit: None,
            exit_code: 0,
            wildcards: Default::default(),
        }
    }
    pub fn wildcard(&mut self, p: &Rc<str>, ci: bool) -> Rc<Wildcard> {
        if let Some(w) = self.wildcards.get(&(p.clone(), ci)) {
            return w.clone();
        }
        if self.wildcards.len() > 256 {
            self.wildcards.clear();
        }
        let w = Rc::new(Wildcard::new(p, ci));
        self.wildcards.insert((p.clone(), ci), w.clone());
        w
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

type Hook<F> = Option<Rc<F>>;

/// Hooks filled in by cmdlet crates and the host program.
#[derive(Default)]
pub struct Extensions {
    pub providers: Vec<Rc<dyn crate::provider::Provider>>,
    pub start_background: Hook<dyn Fn(&mut Shell, &str) -> R<Value>>,
    pub provider_get: Hook<dyn Fn(&mut Shell, &str) -> R<Value>>,
    pub provider_set: Hook<dyn Fn(&mut Shell, &str, &Value) -> R<()>>,
    pub import_module: Hook<dyn Fn(&mut Shell, &Value) -> R<()>>,
    /// Loads the module that exports a command. True when something was loaded.
    pub autoload: Hook<dyn Fn(&mut Shell, &str) -> R<bool>>,
    /// Extra `[type]::Member(...)` implementations.
    pub statics: Vec<Rc<dyn Fn(&mut Shell, &str, &str, Option<&[Value]>) -> Option<R<Value>>>>,
    /// Extra constructors for `New-Object` and `::new()`.
    pub constructors: Vec<Rc<dyn Fn(&mut Shell, &str, &[Value]) -> Option<R<Value>>>>,
    /// Checks a script file against the execution policy before it runs.
    pub script_gate: Hook<dyn Fn(&mut Shell, &str) -> R<()>>,
    /// `New-Object -ComObject`
    pub com: Hook<dyn Fn(&mut Shell, &str) -> R<Value>>,
    /// Loads a `.ps1xml` file; true for format data, false for type data.
    pub load_ps1xml: Hook<dyn Fn(&mut Shell, &str, bool) -> R<()>>,
    /// Handles waiting events, called between statements while `State::events_on` is set.
    pub pump: Hook<dyn Fn(&mut Shell) -> R<()>>,
    /// Hears about every step while `Shell::tracing` is set.
    pub debugger: Hook<dyn Fn(&mut Shell, crate::interp::DebugEvent) -> R<()>>,
    /// Builds a session with the same commands on another thread.
    pub factory: Option<fn() -> Shell>,
    /// Per-crate storage, keyed by name.
    pub data: FxHashMap<&'static str, Rc<dyn Any>>,
}

impl Extensions {
    /// Typed per-crate state, created on first use.
    pub fn get<T: Default + 'static>(&mut self, key: &'static str) -> Rc<T> {
        self.data.entry(key).or_insert_with(|| Rc::new(T::default())).clone().downcast::<T>().expect("extension type")
    }
}

pub fn home() -> String {
    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_else(|_| if cfg!(windows) { "C:\\".into() } else { "/".into() })
}

/// Whether the process runs elevated. Asks the token, which needs none of the
/// bigger system libraries.
#[cfg(windows)]
pub fn is_admin() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    #[link(name = "api-ms-win-core-processthreads-l1-1-0", kind = "raw-dylib")]
    extern "system" {
        fn OpenProcessToken(process: HANDLE, access: u32, token: *mut HANDLE) -> i32;
    }
    #[link(name = "api-ms-win-security-base-l1-1-0", kind = "raw-dylib")]
    extern "system" {
        fn GetTokenInformation(token: HANDLE, class: i32, data: *mut u32, len: u32, used: *mut u32) -> i32;
    }
    const QUERY: u32 = 8;
    const ELEVATION: i32 = 20;
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(windows_sys::Win32::System::Threading::GetCurrentProcess(), QUERY, &mut token) == 0 {
            return false;
        }
        let (mut on, mut n) = (0u32, 0u32);
        let ok = GetTokenInformation(token, ELEVATION, &mut on, 4, &mut n);
        CloseHandle(token);
        ok != 0 && on != 0
    }
}
#[cfg(not(windows))]
pub fn is_admin() -> bool {
    false
}
