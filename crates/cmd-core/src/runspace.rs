//! Runspaces, runspace pools and the `[powershell]` object. A runspace is a
//! thread that owns a session and takes its work from a queue.

use crate::add;
use crate::jobs::{capture, new_shared, session, JobState, Out, Shared, STACK};
use rsh_core::binder::Arg;
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::format::{col, rcol, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Collect, Cx, Sink};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_value, Ty};
use rsh_core::value::*;
use rsh_core::wire::{WError, Wire};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::Duration;

pub fn register(sh: &mut Shell) {
    MAIN.get_or_init(|| (std::thread::current().id(), Space::new("Local", false, None)));
    add(sh, &[
        ("get-runspace", Proc(get_runspace)),
        ("get-runspacedebug", Proc(get_debug)),
        ("enable-runspacedebug", Proc(|cx| set_debug(cx, true))),
        ("disable-runspacedebug", Proc(|cx| set_debug(cx, false))),
    ]);
    register_views(VIEWS);
    sh.ext.statics.push(Rc::new(statics));
    sh.ext.constructors.push(Rc::new(construct));
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["System.Management.Automation.Runspaces.Runspace"],
        group: None,
        kind: ViewKind::Table {
            autosize: false,
            cols: &[
                rcol("Id", 3, Get::P("Id")),
                col("Name", 15, Get::P("Name")),
                col("ComputerName", 15, Get::P("ComputerName")),
                col("Type", 13, Get::P("Type")),
                col("State", 13, Get::P("State")),
                col("Availability", 15, Get::P("RunspaceAvailability")),
            ],
        },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.PSRunspaceDebug"],
        group: None,
        kind: ViewKind::Table {
            autosize: false,
            cols: &[rcol("Id", 3, Get::P("RunspaceId")), col("Name", 20, Get::P("RunspaceName")), col("Enabled", 10, Get::P("Enabled")), col("BreakAll", 10, Get::P("BreakAll"))],
        },
    },
];

// ---- work for a runspace ----------------------------------------------------------------

/// One command of a pipeline.
pub struct Cmd {
    pub text: String,
    pub script: bool,
    /// Runs in a scope of its own.
    pub local: bool,
    pub args: Vec<(Option<String>, Option<Wire>)>,
}

#[derive(Default)]
pub struct Batch {
    pub statements: Vec<Vec<Cmd>>,
    pub input: Option<Vec<Wire>>,
    pub using: Vec<(String, Wire)>,
}

enum Task {
    Run(Batch, Arc<Shared>),
    Set(String, Wire),
    Get(String, std::sync::mpsc::Sender<Wire>),
    Reset,
}

#[derive(Default)]
struct Queue {
    tasks: Mutex<VecDeque<Task>>,
    wake: Condvar,
    closed: AtomicBool,
    idle: AtomicUsize,
}

impl Queue {
    fn push(&self, t: Task) {
        self.tasks.lock().unwrap().push_back(t);
        self.wake.notify_one();
    }
    fn next(&self) -> Option<Task> {
        let mut g = self.tasks.lock().unwrap();
        self.idle.fetch_add(1, Ordering::AcqRel);
        let r = loop {
            if let Some(t) = g.pop_front() {
                break Some(t);
            }
            if self.closed.load(Ordering::Acquire) {
                break None;
            }
            g = self.wake.wait(g).unwrap();
        };
        self.idle.fetch_sub(1, Ordering::AcqRel);
        r
    }
    fn close(&self) {
        // Taking the lock makes sure no worker misses the change.
        let g = self.tasks.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        drop(g);
        self.wake.notify_all();
    }
}

/// Contents of an `InitialSessionState`.
#[derive(Default, Clone)]
pub struct Setup {
    vars: Vec<(String, Wire)>,
    functions: Vec<(String, String)>,
    aliases: Vec<(String, String)>,
    modules: Vec<Wire>,
    scripts: Vec<String>,
}

impl Setup {
    fn apply(&self, sh: &mut Shell) -> R<()> {
        for (n, v) in &self.vars {
            let v = v.unpack(sh);
            sh.set_var(n, v)?;
        }
        for (n, t) in &self.functions {
            sh.run_text(&format!("function global:{n} {{\n{t}\n}}"), None, &mut Collect::default())?;
        }
        for (n, t) in &self.aliases {
            sh.call_command("Set-Alias", &[("Name", Value::str(n)), ("Value", Value::str(t)), ("Scope", Value::str("Global"))], None)?;
        }
        for m in &self.modules {
            let m = m.unpack(sh);
            sh.call_command("Import-Module", &[("Name", m)], None)?;
        }
        for s in &self.scripts {
            let p = sh.resolve_fs_path(s);
            sh.run_file(&p, vec![], true, &mut Collect::default())?;
        }
        Ok(())
    }
}

/// Runs the pipelines of a batch one after the other.
fn run_batch(sh: &mut Shell, b: &Batch, shared: &Arc<Shared>, to_host: bool) -> R<()> {
    sh.reset();
    sh.state.cancel = Some(shared.cancel.clone());
    let h = PsHash::table();
    for (k, v) in &b.using {
        h.set_str(k, v.unpack(sh));
    }
    sh.state.using_vars = Some(Rc::new(h));
    capture(sh, shared, to_host);
    let mut out = Out(shared.clone());
    for (n, st) in b.statements.iter().enumerate() {
        let mut input: Option<Vec<Value>> = b.input.as_ref().filter(|_| n == 0).map(|i| i.iter().map(|w| w.unpack(sh)).collect());
        for (i, c) in st.iter().enumerate() {
            let args: Vec<Arg> = c
                .args
                .iter()
                .map(|(n, v)| {
                    let v = v.as_ref().map(|w| w.unpack(sh));
                    match n {
                        Some(n) => Arg::Named { name: n.trim_start_matches('-').trim_end_matches(':').into(), value: v },
                        None => Arg::Pos(v.unwrap_or(Value::Null)),
                    }
                })
                .collect();
            if i + 1 == st.len() {
                run_cmd(sh, c, args, input.take(), &mut out)?;
            } else {
                let mut mid = Collect::default();
                run_cmd(sh, c, args, input.take(), &mut mid)?;
                input = Some(mid.0);
            }
        }
    }
    Ok(())
}

fn run_cmd(sh: &mut Shell, c: &Cmd, args: Vec<Arg>, input: Option<Vec<Value>>, out: &mut dyn Sink) -> R<()> {
    if !c.script {
        return sh.invoke_command(&c.text, args, input, out);
    }
    let ast = sh.parse(&c.text, None)?;
    sh.invoke_block_ex(&ScriptBlock::new(ast), args, input, !c.local, out)
}

/// The error that ends a run, the way the caller of the run sees it.
fn outcome(e: Rc<ErrorRecord>) -> Rc<ErrorRecord> {
    let msg = e.exception_message();
    let (ty, msg) = if e.exception.type_name().ends_with(".ActionPreferenceStopException") {
        return e;
    } else if e.is(rsh_core::error::STOPPED) {
        ("ActionPreferenceStopException", format!("The running command stopped because the preference variable \"ErrorActionPreference\" or common parameter is set to Stop: {msg}"))
    } else if e.is(rsh_core::error::WRAPPED) && !e.is(rsh_core::error::THROWN) {
        ("CmdletInvocationException", msg.to_string())
    } else {
        return e;
    };
    let mut x = rsh_core::error::Exception::new(&format!("System.Management.Automation.{ty}"), &msg);
    x.inner = Some(e.exception.clone()).filter(|_| ty.starts_with("Cmdlet"));
    x.props.push(("ErrorRecord".into(), Value::Native(rsh_core::value::NativeRef::new((*e).clone()))));
    let mut r = (*e).clone();
    r.exception = Value::native(x);
    Rc::new(r)
}

fn execute(sh: &mut Shell, b: &Batch, shared: &Arc<Shared>, to_host: bool) {
    if shared.cancel.load(Ordering::Relaxed) {
        return shared.set(JobState::Stopped);
    }
    shared.set(JobState::Running);
    let failures = sh.state.failures;
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_batch(sh, b, shared, to_host)));
    shared.failed.store(sh.state.failures != failures, Ordering::Relaxed);
    let st = match r {
        Ok(Err(Flow::Throw(e))) => {
            let w = WError::pack(sh, &outcome(e));
            shared.push(0, Wire::Error(Box::new(w)));
            JobState::Failed
        }
        Ok(Err(Flow::Interrupt)) => JobState::Stopped,
        Ok(_) => JobState::Completed,
        Err(_) => {
            let e = ErrorRecord::new("System.InvalidOperationException", "An internal error ended the command.", "RunspaceInternalError", "OperationStopped", Value::Null);
            let w = WError::pack(sh, &e);
            shared.push(0, Wire::Error(Box::new(w)));
            JobState::Failed
        }
    };
    rsh_core::host::flush();
    shared.set(st);
}

// ---- runspaces ------------------------------------------------------------------------------

pub struct Space {
    pub id: i32,
    pub guid: [u8; 16],
    pub name: Mutex<String>,
    /// `Local` or `Remote`
    pub ty: &'static str,
    state: Mutex<&'static str>,
    busy: AtomicUsize,
    /// `Write-Host` reaches the console.
    host: bool,
    setup: Mutex<Setup>,
    queue: Arc<Queue>,
    /// Work given to the runspace that may still run.
    running: Mutex<Option<Arc<Shared>>>,
    debug: Mutex<(bool, bool)>,
}

static MAIN: OnceLock<(ThreadId, Arc<Space>)> = OnceLock::new();
static SPACES: Mutex<Vec<Arc<Space>>> = Mutex::new(Vec::new());
static NEXT: AtomicI32 = AtomicI32::new(1);

thread_local! {
    static CURRENT: RefCell<Option<Arc<Space>>> = const { RefCell::new(None) };
}

/// The runspace this thread works for.
pub fn current() -> Arc<Space> {
    if let Some(s) = CURRENT.with(|c| c.borrow().clone()) {
        return s;
    }
    let main = MAIN.get_or_init(|| (std::thread::current().id(), Space::new("Local", false, None)));
    let s = if main.0 == std::thread::current().id() {
        main.1.clone()
    } else {
        let s = Space::new("Local", false, None);
        *s.state.lock().unwrap() = "Opened";
        s
    };
    CURRENT.with(|c| *c.borrow_mut() = Some(s.clone()));
    s
}

impl Space {
    pub fn new(ty: &'static str, host: bool, setup: Option<Setup>) -> Arc<Space> {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let s = Arc::new(Space {
            id,
            guid: rsh_core::dotnet::new_guid(),
            name: Mutex::new(format!("Runspace{id}")),
            ty,
            state: Mutex::new(if id == 1 { "Opened" } else { "BeforeOpen" }),
            busy: AtomicUsize::new(0),
            host,
            setup: Mutex::new(setup.unwrap_or_default()),
            queue: Arc::default(),
            running: Mutex::default(),
            debug: Mutex::new((false, false)),
        });
        SPACES.lock().unwrap().push(s.clone());
        s
    }

    pub fn state(&self) -> &'static str {
        *self.state.lock().unwrap()
    }

    pub fn available(&self) -> &'static str {
        if self.state() != "Opened" {
            "None"
        } else if self.busy.load(Ordering::Acquire) > 0 {
            "Busy"
        } else {
            "Available"
        }
    }

    fn is_current(&self) -> bool {
        current().id == self.id
    }

    /// Starts the thread of the runspace.
    pub fn open(self: &Arc<Self>, sh: &Shell) -> R<()> {
        let mut st = self.state.lock().unwrap();
        if *st != "BeforeOpen" {
            let s = *st;
            drop(st);
            return fail("Open", 0, "Runspaces.InvalidRunspaceStateException", format!("Cannot open the runspace because the runspace is not in the BeforeOpen state. Current state of the runspace is '{s}'."));
        }
        let (me, factory, loc) = (self.clone(), sh.ext.factory.unwrap_or(Shell::new), sh.state.location.to_string());
        let r = std::thread::Builder::new().name(format!("runspace-{}", self.id)).stack_size(STACK).spawn(move || me.work(factory, &loc));
        *st = if r.is_ok() { "Opened" } else { "Broken" };
        Ok(())
    }

    fn work(self: Arc<Self>, factory: fn() -> Shell, loc: &str) {
        CURRENT.with(|c| *c.borrow_mut() = Some(self.clone()));
        let mut sh = session(factory, loc, &Arc::default());
        let first = prepare(&mut sh, &self.setup.lock().unwrap().clone());
        let mut first = Some(first);
        while let Some(t) = self.queue.next() {
            match t {
                Task::Run(b, s) => {
                    // Problems of the start are shown with the first command.
                    first.take().into_iter().flatten().for_each(|e| s.push(2, e));
                    execute(&mut sh, &b, &s, self.host);
                    self.busy.fetch_sub(1, Ordering::AcqRel);
                }
                Task::Reset => {
                    let loc = sh.state.location.to_string();
                    sh = session(factory, &loc, &Arc::default());
                    prepare(&mut sh, &self.setup.lock().unwrap().clone());
                }
                t => simple(&mut sh, t),
            }
        }
    }

    pub fn submit(&self, b: Batch) -> Arc<Shared> {
        let s = new_shared();
        s.state.lock().unwrap().0 = JobState::Running;
        *self.running.lock().unwrap() = Some(s.clone());
        self.busy.fetch_add(1, Ordering::AcqRel);
        self.queue.push(Task::Run(b, s.clone()));
        s
    }

    pub fn close(&self) {
        if self.id == 1 {
            return;
        }
        *self.state.lock().unwrap() = "Closed";
        if let Some(r) = self.running.lock().unwrap().take() {
            r.cancel.store(true, Ordering::Relaxed);
        }
        self.queue.close();
    }

    pub fn dispose(&self) {
        self.close();
        SPACES.lock().unwrap().retain(|s| s.id != self.id || s.id == 1);
    }

    fn set_var(&self, sh: &mut Shell, n: &str, v: &Value) {
        if self.is_current() {
            let _ = sh.set_var(n, v.clone());
        } else if self.state() == "BeforeOpen" {
            let w = Wire::pack(sh, v);
            self.setup.lock().unwrap().vars.push((n.into(), w));
        } else {
            self.queue.push(Task::Set(n.into(), Wire::pack(sh, v)));
        }
    }

    fn get_var(&self, sh: &mut Shell, n: &str) -> R<Value> {
        if self.is_current() {
            return Ok(sh.get_var(n).unwrap_or(Value::Null));
        }
        if self.state() != "Opened" {
            return Ok(Value::Null);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.queue.push(Task::Get(n.into(), tx));
        loop {
            sh.check_interrupt()?;
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(w) => return Ok(w.unpack(sh)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if self.state() == "Opened" => {}
                Err(_) => return Ok(Value::Null),
            }
        }
    }
}

/// Fills a new session. The errors come back packed.
fn prepare(sh: &mut Shell, s: &Setup) -> Vec<Wire> {
    let c = new_shared();
    capture(sh, &c, false);
    let r = s.apply(sh);
    let mut o: Vec<Wire> = std::mem::take(&mut *c.out.lock().unwrap()).into_iter().filter(|x| x.0 == 2).map(|x| x.1).collect();
    if let Err(Flow::Throw(e)) = r {
        o.push(Wire::Error(Box::new(WError::pack(sh, &e))));
    }
    sh.reset();
    o
}

fn simple(sh: &mut Shell, t: Task) {
    match t {
        Task::Set(n, w) => {
            let v = w.unpack(sh);
            let _ = sh.set_var(&n, v);
        }
        Task::Get(n, tx) => {
            let v = sh.get_var(&n).unwrap_or(Value::Null);
            let _ = tx.send(Wire::pack(sh, &v));
        }
        Task::Run(..) | Task::Reset => {}
    }
}

// ---- pools -------------------------------------------------------------------------------------

pub struct Pool {
    guid: [u8; 16],
    min: AtomicI32,
    max: AtomicI32,
    state: Mutex<&'static str>,
    host: bool,
    setup: Setup,
    queue: Arc<Queue>,
    workers: AtomicUsize,
    waiting: AtomicUsize,
    running: Mutex<Vec<Arc<Shared>>>,
}

impl Pool {
    fn state(&self) -> &'static str {
        *self.state.lock().unwrap()
    }

    fn grow(self: &Arc<Self>, sh: &Shell) {
        let (me, factory, loc) = (self.clone(), sh.ext.factory.unwrap_or(Shell::new), sh.state.location.to_string());
        self.workers.fetch_add(1, Ordering::AcqRel);
        let r = std::thread::Builder::new().name("runspace-pool".into()).stack_size(STACK).spawn(move || {
            let space = Space::new("Local", me.host, None);
            *space.state.lock().unwrap() = "Opened";
            CURRENT.with(|c| *c.borrow_mut() = Some(space.clone()));
            let mut sh = session(factory, &loc, &Arc::default());
            let mut first = Some(prepare(&mut sh, &me.setup));
            while let Some(t) = me.queue.next() {
                match t {
                    Task::Run(b, s) => {
                        me.waiting.fetch_sub(1, Ordering::AcqRel);
                        space.busy.store(1, Ordering::Release);
                        first.take().into_iter().flatten().for_each(|e| s.push(2, e));
                        execute(&mut sh, &b, &s, me.host);
                        space.busy.store(0, Ordering::Release);
                        me.running.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &s));
                    }
                    t => simple(&mut sh, t),
                }
            }
            space.dispose();
            me.workers.fetch_sub(1, Ordering::AcqRel);
        });
        if r.is_err() {
            self.workers.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn submit(self: &Arc<Self>, sh: &Shell, b: Batch) -> Arc<Shared> {
        let s = new_shared();
        s.state.lock().unwrap().0 = JobState::Running;
        self.running.lock().unwrap().push(s.clone());
        let waiting = self.waiting.fetch_add(1, Ordering::AcqRel) + 1;
        // Another thread helps as long as the limit allows it.
        if waiting > self.queue.idle.load(Ordering::Acquire) && (self.workers.load(Ordering::Acquire) as i32) < self.max.load(Ordering::Relaxed) {
            self.grow(sh);
        }
        self.queue.push(Task::Run(b, s.clone()));
        s
    }

    fn close(&self) {
        *self.state.lock().unwrap() = "Closed";
        for r in self.running.lock().unwrap().drain(..) {
            r.cancel.store(true, Ordering::Relaxed);
        }
        self.queue.close();
    }
}

pub struct PoolObj(pub Arc<Pool>);

impl NativeObj for PoolObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.RunspacePool".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["InstanceId", "IsDisposed", "RunspacePoolStateInfo", "InitialSessionState", "ConnectionInfo", "CleanupInterval", "RunspacePoolAvailability", "ThreadOptions", "ApartmentState"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["BeginClose", "BeginOpen", "Close", "Dispose", "EndClose", "EndOpen", "GetAvailableRunspaces", "GetMaxRunspaces", "GetMinRunspaces", "Open", "SetMaxRunspaces", "SetMinRunspaces"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let st = self.0.state();
        Some(match n.to_ascii_lowercase().as_str() {
            "instanceid" => Value::Guid(self.0.guid),
            "isdisposed" => Value::Bool(st == "Closed"),
            "runspacepoolstateinfo" => state_info("System.Management.Automation.RunspacePoolStateInfo", "System.Management.Automation.Runspaces.RunspacePoolState", st, Value::Null),
            "runspacepoolavailability" => enum_value("System.Management.Automation.Runspaces.RunspacePoolAvailability", if st != "Opened" { "None" } else if self.free() > 0 { "Available" } else { "Busy" }),
            "cleanupinterval" => Value::Span(15 * 60 * 10_000_000),
            "threadoptions" => enum_value("System.Management.Automation.Runspaces.PSThreadOptions", "Default"),
            "apartmentstate" => enum_value("System.Threading.ApartmentState", "Unknown"),
            "initialsessionstate" | "connectioninfo" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, _: &Value) -> Option<R<()>> {
        matches!(n.to_ascii_lowercase().as_str(), "cleanupinterval" | "threadoptions" | "apartmentstate").then_some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let p = &self.0;
        let limit = |x: &AtomicI32| {
            let v = a.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let ok = v > 0;
            if ok {
                x.store(v, Ordering::Relaxed);
            }
            Value::Bool(ok)
        };
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("open", 0) | ("beginopen", _) => {
                let mut st = p.state.lock().unwrap();
                if *st != "BeforeOpen" {
                    let s = *st;
                    drop(st);
                    return Some(fail("Open", 0, "Runspaces.InvalidRunspacePoolStateException", format!("Cannot open the runspace pool because it is not in the 'BeforeOpen' state. The current state is '{s}'.")));
                }
                *st = "Opened";
                drop(st);
                for _ in 0..p.min.load(Ordering::Relaxed) {
                    p.grow(sh);
                }
                if n.len() > 4 { obj("System.Management.Automation.Runspaces.AsyncResult", [("IsCompleted", Value::Bool(true))]) } else { Value::Empty }
            }
            ("endopen" | "endclose", _) => Value::Empty,
            ("close" | "dispose", 0) | ("beginclose", _) => {
                p.close();
                Value::Empty
            }
            ("getmaxrunspaces", 0) => Value::Int(p.max.load(Ordering::Relaxed)),
            ("getminrunspaces", 0) => Value::Int(p.min.load(Ordering::Relaxed)),
            ("setmaxrunspaces", 1) => limit(&p.max),
            ("setminrunspaces", 1) => limit(&p.min),
            ("getavailablerunspaces", 0) => Value::Int(self.free()),
            _ => return None,
        }))
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let p = self.0.clone();
        Some(Box::new(move || Value::native(PoolObj(p.clone()))))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl PoolObj {
    fn free(&self) -> i32 {
        (self.0.max.load(Ordering::Relaxed) - self.0.running.lock().unwrap().len() as i32).max(0)
    }
}

// ---- objects -------------------------------------------------------------------------------------------

fn state_info(ty: &str, state: &str, s: &str, reason: Value) -> Value {
    obj(ty, [("State", enum_value(state, s)), ("Reason", reason), ("ToString", Value::str(s))])
}

/// The error of a failed method call.
fn fail<T>(method: &str, argc: usize, ty: &str, msg: impl AsRef<str>) -> R<T> {
    let inner = Value::native(Exception::new(&format!("System.Management.Automation.{ty}"), msg.as_ref()));
    wrapped(method, argc, inner, msg.as_ref())
}

fn wrapped<T>(method: &str, argc: usize, inner: Value, msg: &str) -> R<T> {
    let id = inner.type_name().rsplit('.').next().unwrap_or("").to_string();
    let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"{method}\" with \"{argc}\" argument(s): \"{msg}\""));
    x.inner = Some(inner);
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), &id, "NotSpecified", Value::Null))))
}

pub struct RunspaceObj(pub Arc<Space>);

impl NativeObj for RunspaceObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.LocalRunspace".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Management.Automation.Runspaces.RunspaceBase".into(), "System.Management.Automation.Runspaces.Runspace".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["ThreadOptions", "JobManager", "Version", "RunspaceStateInfo", "RunspaceAvailability", "InitialSessionState", "OriginalConnectionInfo", "LastJobId", "ConnectionInfo", "Events", "Debugger", "Id", "InstanceId", "Name", "RunspaceIsRemote", "SessionStateProxy", "ApartmentState"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "CloseAsync", "CreateNestedPipeline", "CreatePipeline", "Dispose", "GetApplicationPrivateData", "Open", "OpenAsync", "ResetRunspaceState"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let s = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "id" => Value::Int(s.id),
            "name" => Value::str(s.name.lock().unwrap().as_str()),
            "instanceid" => Value::Guid(s.guid),
            "computername" => Value::str("localhost"),
            "type" => Value::str(s.ty),
            "state" => enum_value("System.Management.Automation.Runspaces.RunspaceState", s.state()),
            "runspacestateinfo" => state_info("System.Management.Automation.Runspaces.RunspaceStateInfo", "System.Management.Automation.Runspaces.RunspaceState", s.state(), Value::Null),
            "runspaceavailability" => enum_value("System.Management.Automation.Runspaces.RunspaceAvailability", s.available()),
            "version" => rsh_core::dotnet::parse_native("System.Version", "7.7").unwrap_or(Value::Null),
            "runspaceisremote" => Value::Bool(false),
            "sessionstateproxy" => Value::native(Proxy(s.clone(), false)),
            "threadoptions" => enum_value("System.Management.Automation.Runspaces.PSThreadOptions", "Default"),
            "apartmentstate" => enum_value("System.Threading.ApartmentState", "Unknown"),
            "connectioninfo" | "originalconnectioninfo" | "events" | "debugger" | "jobmanager" | "initialsessionstate" => Value::Null,
            "lastjobid" => Value::Int(0),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "name" => *self.0.name.lock().unwrap() = v.to_string_lossy(),
            "threadoptions" | "apartmentstate" => {}
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("open" | "openasync", 0) => self.0.open(sh).map(|_| Value::Empty),
            ("close" | "closeasync", 0) => {
                self.0.close();
                Ok(Value::Empty)
            }
            ("dispose", 0) => {
                self.0.dispose();
                Ok(Value::Empty)
            }
            ("createpipeline" | "createnestedpipeline", _) => {
                let p = PsData::new(Where::Space(self.0.clone()));
                if let Some(t) = a.first() {
                    p.push(CmdV { text: t.to_string_lossy(), script: true, local: false, args: vec![] });
                }
                Ok(Value::native(Pipeline(p)))
            }
            ("resetrunspacestate", 0) => {
                self.0.queue.push(Task::Reset);
                Ok(Value::Empty)
            }
            ("getapplicationprivatedata", 0) => Ok(Value::hash(PsHash::table())),
            _ => return None,
        })
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<RunspaceObj>().is_some_and(|x| x.0.id == self.0.id)
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let p = self.0.clone();
        Some(Box::new(move || Value::native(RunspaceObj(p.clone()))))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `SessionStateProxy` and its `PSVariable`.
struct Proxy(Arc<Space>, bool);

impl NativeObj for Proxy {
    fn type_name(&self) -> Rc<str> {
        if self.1 { "System.Management.Automation.PSVariableIntrinsics" } else { "System.Management.Automation.Runspaces.SessionStateProxy" }.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        if self.1 { vec![] } else { vec!["PSVariable".into(), "LanguageMode".into()] }
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.1 { &["Get", "GetValue", "Set"] } else { &["GetVariable", "SetVariable"] }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "psvariable" if !self.1 => Value::native(Proxy(self.0.clone(), true)),
            "languagemode" if !self.1 => enum_value("System.Management.Automation.PSLanguageMode", "FullLanguage"),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let name = a.first()?.to_string_lossy();
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("setvariable", 2) | ("set", 2) => {
                self.0.set_var(sh, &name, &a[1]);
                Ok(Value::Empty)
            }
            ("getvariable", 1) | ("getvalue", 1 | 2) => self.0.get_var(sh, &name).map(|v| if v.is_null() { a.get(1).cloned().unwrap_or(v) } else { v }),
            ("get", 1) => self.0.get_var(sh, &name).map(|v| obj("System.Management.Automation.PSVariable", [("Name", Value::str(&name)), ("Value", v)])),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- output collections -------------------------------------------------------------------------------------

#[derive(Default)]
struct Items {
    list: RefCell<Vec<Value>>,
    closed: Cell<bool>,
}

/// Takes the results of a run apart.
struct Feed {
    shared: RefCell<Option<Arc<Shared>>>,
    /// One list per stream; 1 is the output.
    sinks: RefCell<Vec<Rc<Items>>>,
    thrown: RefCell<Option<Rc<ErrorRecord>>>,
    errors: Cell<bool>,
}

impl Feed {
    fn new() -> Rc<Feed> {
        Rc::new(Feed { shared: RefCell::default(), sinks: RefCell::new((0..7).map(|_| Rc::default()).collect()), thrown: RefCell::default(), errors: Cell::new(false) })
    }
    /// Moves what has arrived into the lists.
    fn pull(&self) {
        let l = match &*self.shared.borrow() {
            Some(s) => {
                if s.failed.load(Ordering::Relaxed) {
                    self.errors.set(true);
                }
                std::mem::take(&mut *s.out.lock().unwrap())
            }
            None => return,
        };
        for (n, w) in l {
            if let (0, Wire::Error(e)) = (n, &w) {
                *self.thrown.borrow_mut() = Some(Rc::new(crate::sync::helper(None, |sh| e.unpack(sh))));
                self.errors.set(true);
                continue;
            }
            if n == 2 {
                self.errors.set(true);
            }
            let v = crate::sync::helper(None, |sh| w.unpack(sh));
            self.sinks.borrow()[(n as usize).min(6)].list.borrow_mut().push(v);
        }
    }
}

/// `PSDataCollection<T>`
pub struct DataColl {
    elem: Rc<str>,
    items: Rc<Items>,
    feed: RefCell<Option<Rc<Feed>>>,
}

impl DataColl {
    fn list(&self) -> Vec<Value> {
        self.pull();
        self.items.list.borrow().clone()
    }
    fn pull(&self) {
        if let Some(f) = &*self.feed.borrow() {
            f.pull();
        }
    }
}

impl NativeObj for DataColl {
    fn type_name(&self) -> Rc<str> {
        format!("System.Management.Automation.PSDataCollection`1[{}]", self.elem).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["DataAddedCount", "SerializeInput", "IsAutoGenerated", "IsOpen", "Count", "IsReadOnly", "BlockingEnumerator", "EnumeratorNeverBlocks"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Complete", "Contains", "CopyTo", "Dispose", "GetEnumerator", "IndexOf", "Insert", "ReadAll", "Remove", "RemoveAt"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(self.list().len() as i32),
            "isopen" => Value::Bool(!self.items.closed.get() && self.feed.borrow().as_ref().is_none_or(|f| f.shared.borrow().as_ref().is_none_or(|s| !s.done()))),
            "isreadonly" | "serializeinput" | "isautogenerated" | "blockingenumerator" | "enumeratorneverblocks" => Value::Bool(false),
            "dataaddedcount" => Value::Int(1),
            _ => return None,
        })
    }
    fn set(&self, n: &str, _: &Value) -> Option<R<()>> {
        matches!(n.to_ascii_lowercase().as_str(), "dataaddedcount" | "serializeinput" | "blockingenumerator" | "enumeratorneverblocks").then_some(Ok(()))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let n = i.as_i64()?;
        let l = self.list();
        let k = if n < 0 { n + l.len() as i64 } else { n };
        Some(usize::try_from(k).ok().and_then(|k| l.get(k).cloned()).unwrap_or(Value::Null))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.list())
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        self.pull();
        Some(match (l.as_str(), a.len()) {
            ("complete" | "dispose", 0) => {
                self.items.closed.set(true);
                Ok(Value::Empty)
            }
            ("readall", 0) => Ok(Value::list(ArrKind::List, Ty::Object, std::mem::take(&mut *self.items.list.borrow_mut()))),
            ("clear", 0) => {
                self.items.list.borrow_mut().clear();
                Ok(Value::Empty)
            }
            ("add", 1) if self.items.closed.get() => return Some(fail("Add", 1, "PSInvalidOperationException", "Objects cannot be added to a closed buffer. Make sure the buffer is open for Add and Insert operations to succeed.")),
            ("add" | "insert" | "remove" | "removeat" | "contains" | "indexof" | "getenumerator", _) => {
                let t = Value::list(ArrKind::List, Ty::Object, self.items.list.borrow().clone());
                let r = sh.call_member(&t, n, a);
                *self.items.list.borrow_mut() = t.to_vec();
                r
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- [powershell] ---------------------------------------------------------------------------------------------

struct CmdV {
    text: String,
    script: bool,
    local: bool,
    args: Vec<(Option<String>, Option<Value>)>,
}

enum Where {
    /// A runspace of its own, made for the first run.
    Own(Option<Setup>),
    Space(Arc<Space>),
    Pool(Arc<Pool>),
    /// The session of the caller.
    Here,
}

pub struct PsData {
    guid: [u8; 16],
    target: RefCell<Where>,
    owner: Cell<bool>,
    cmds: RefCell<Vec<Vec<CmdV>>>,
    feed: Rc<Feed>,
    history: RefCell<Value>,
}

impl PsData {
    fn new(t: Where) -> Rc<PsData> {
        let owner = matches!(t, Where::Own(_));
        Rc::new(PsData { guid: rsh_core::dotnet::new_guid(), target: RefCell::new(t), owner: Cell::new(owner), cmds: RefCell::new(vec![vec![]]), feed: Feed::new(), history: RefCell::new(Value::Null) })
    }

    fn push(&self, c: CmdV) {
        self.cmds.borrow_mut().last_mut().unwrap().push(c);
    }

    fn state(&self) -> &'static str {
        match self.feed.shared.borrow().as_ref().map(|s| s.state()) {
            None | Some(JobState::NotStarted) => "NotStarted",
            Some(JobState::Running) => "Running",
            Some(JobState::Completed) => "Completed",
            Some(JobState::Failed) => "Failed",
            Some(JobState::Stopped) => "Stopped",
        }
    }

    fn coll(&self, n: usize, elem: &str) -> Value {
        self.feed.pull();
        Value::native(DataColl { elem: elem.into(), items: self.feed.sinks.borrow()[n].clone(), feed: RefCell::new(Some(self.feed.clone())) })
    }

    /// Sends the commands to their runspace.
    fn start(&self, sh: &mut Shell, method: &str, argc: usize, input: Option<Vec<Value>>, out: Rc<Items>) -> R<Arc<Shared>> {
        if self.cmds.borrow().iter().all(|s| s.is_empty()) {
            return fail(method, argc, "PSInvalidOperationException", "No commands are specified.");
        }
        if self.state() == "Running" {
            return fail(method, argc, "InvalidPowerShellStateException", "The state of the current PowerShell instance is not valid for this operation.");
        }
        self.feed.pull();
        let mut b = Batch { input: input.map(|i| i.iter().map(|v| Wire::pack(sh, v)).collect()), ..Default::default() };
        for s in self.cmds.borrow().iter().filter(|s| !s.is_empty()) {
            let mut l = Vec::new();
            for c in s {
                let args = c.args.iter().map(|(n, v)| (n.clone(), v.as_ref().map(|v| Wire::pack(sh, v)))).collect();
                l.push(Cmd { text: c.text.clone(), script: c.script, local: c.local, args });
            }
            b.statements.push(l);
        }
        if let Where::Own(s) = &mut *self.target.borrow_mut() {
            let r = Space::new("Local", false, s.take());
            r.open(sh)?;
            *s = None;
            self.feed.errors.set(false);
            // Kept from now on: later runs see the same session.
            let keep = r.clone();
            drop(r);
            OWN.with(|o| o.borrow_mut().push((self.guid, keep)));
        }
        let own = OWN.with(|o| o.borrow().iter().find(|x| x.0 == self.guid).map(|x| x.1.clone()));
        if let Some(s) = own {
            *self.target.borrow_mut() = Where::Space(s);
            OWN.with(|o| o.borrow_mut().retain(|x| x.0 != self.guid));
        }
        let shared = match &*self.target.borrow() {
            Where::Space(s) if s.is_current() => return self.here(sh, b, out),
            Where::Space(s) => {
                if s.state() != "Opened" {
                    return fail(method, argc, "Runspaces.InvalidRunspaceStateException", format!("Cannot perform operation because the runspace is not in the 'Opened' state. Current state of runspace is '{}'.", s.state()));
                }
                s.submit(b)
            }
            Where::Pool(p) => {
                if p.state() != "Opened" {
                    return fail(method, argc, "Runspaces.InvalidRunspacePoolStateException", format!("Cannot perform the operation because the runspace pool is not in the 'Opened' state. The current state is '{}'.", p.state()));
                }
                p.submit(sh, b)
            }
            Where::Here | Where::Own(_) => return self.here(sh, b, out),
        };
        self.ready(shared.clone(), out);
        Ok(shared)
    }

    fn ready(&self, shared: Arc<Shared>, out: Rc<Items>) {
        self.feed.errors.set(false);
        *self.feed.thrown.borrow_mut() = None;
        self.feed.sinks.borrow_mut()[1] = out;
        *self.feed.shared.borrow_mut() = Some(shared);
    }

    /// Runs inside the calling session.
    fn here(&self, sh: &mut Shell, b: Batch, out: Rc<Items>) -> R<Arc<Shared>> {
        let shared = new_shared();
        self.ready(shared.clone(), out);
        let old = sh.streams.clone();
        capture(sh, &shared, true);
        shared.set(JobState::Running);
        let failures = sh.state.failures;
        let mut r = Ok(());
        'all: for (n, st) in b.statements.iter().enumerate() {
            let mut input: Option<Vec<Value>> = b.input.as_ref().filter(|_| n == 0).map(|i| i.iter().map(|w| w.unpack(sh)).collect());
            for c in st {
                let args = c
                    .args
                    .iter()
                    .map(|(n, v)| {
                        let v = v.as_ref().map(|w| w.unpack(sh));
                        match n {
                            Some(n) => Arg::Named { name: n.as_str().into(), value: v },
                            None => Arg::Pos(v.unwrap_or(Value::Null)),
                        }
                    })
                    .collect();
                let mut o = Collect::default();
                r = run_cmd(sh, c, args, input.take(), &mut o);
                if r.is_err() {
                    break 'all;
                }
                input = Some(o.0);
            }
            self.feed.sinks.borrow()[1].list.borrow_mut().extend(input.unwrap_or_default());
        }
        sh.streams = old;
        shared.failed.store(sh.state.failures != failures, Ordering::Relaxed);
        match r {
            Err(Flow::Throw(e)) => {
                *self.feed.thrown.borrow_mut() = Some(outcome(e));
                self.feed.errors.set(true);
                shared.set(JobState::Failed);
            }
            Err(e) => {
                shared.set(JobState::Stopped);
                return Err(e);
            }
            Ok(()) => shared.set(JobState::Completed),
        }
        Ok(shared)
    }

    /// Waits for the end and raises the error that ended the run.
    fn finish(&self, sh: &mut Shell, method: &str, argc: usize, s: &Arc<Shared>) -> R<()> {
        wait_for(sh, s, None)?;
        self.feed.pull();
        let e = self.feed.thrown.borrow().clone();
        match e {
            Some(e) => wrapped(method, argc, e.exception.clone(), &e.exception_message()),
            None => Ok(()),
        }
    }

    fn add_method(self: &Rc<Self>, l: &str, a: &[Value]) -> Option<R<()>> {
        let text = |v: &Value| match v {
            Value::Block(b) => b.text().to_string(),
            v => v.to_string_lossy(),
        };
        let last = |f: &mut dyn FnMut(&mut CmdV)| -> R<()> {
            match self.cmds.borrow_mut().last_mut().and_then(|s| s.last_mut()) {
                Some(c) => {
                    f(c);
                    Ok(())
                }
                None => fail(if l == "addargument" { "AddArgument" } else { "AddParameter" }, a.len(), "PSInvalidOperationException", "A command is required to add a parameter. A command must be added to the PowerShell instance before adding a parameter."),
            }
        };
        Some(match (l, a.len()) {
            ("addscript", 1 | 2) => {
                self.push(CmdV { text: text(&a[0]), script: true, local: a.get(1).is_some_and(|v| v.truthy()), args: vec![] });
                Ok(())
            }
            ("addcommand", 1 | 2) => {
                let c = match &a[0] {
                    Value::Native(n) if n.downcast::<CommandObj>().is_some() => {
                        let c = n.downcast::<CommandObj>().unwrap();
                        CmdV { text: c.text.to_string(), script: c.script, local: c.local, args: c.args.borrow().clone() }
                    }
                    v => {
                        let t = v.to_string_lossy();
                        CmdV { text: t, script: false, local: a.get(1).is_some_and(|v| v.truthy()), args: vec![] }
                    }
                };
                self.push(c);
                Ok(())
            }
            ("addparameter", 1 | 2) => last(&mut |c| c.args.push((Some(a[0].to_string_lossy()), a.get(1).cloned()))),
            ("addargument", 1) => last(&mut |c| c.args.push((None, Some(a[0].clone())))),
            ("addparameters", 1) => last(&mut |c| match a[0].as_entries().or_else(|| if let Value::Hash(h) = &a[0] { Some(h.entries()) } else { None }) {
                Some(l) => c.args.extend(l.into_iter().map(|(k, v)| (Some(k.to_string_lossy()), Some(v)))),
                None => c.args.extend(a[0].to_vec().into_iter().map(|v| (None, Some(v)))),
            }),
            ("addstatement", 0) => {
                let mut c = self.cmds.borrow_mut();
                if c.last().is_some_and(|s| !s.is_empty()) {
                    c.push(vec![]);
                }
                Ok(())
            }
            _ => return None,
        })
    }
}

thread_local! {
    /// Runspaces just made for a `[powershell]` object.
    static OWN: RefCell<Vec<([u8; 16], Arc<Space>)>> = const { RefCell::new(Vec::new()) };
}

/// Waits for a run. An interrupt stops it as well. False after the time limit.
pub fn wait_for(sh: &mut Shell, s: &Arc<Shared>, limit: Option<Duration>) -> R<bool> {
    let start = std::time::Instant::now();
    rsh_core::host::flush();
    loop {
        if s.done() {
            return Ok(true);
        }
        if let Err(e) = sh.check_interrupt() {
            s.cancel.store(true, Ordering::Relaxed);
            return Err(e);
        }
        let mut w = Duration::from_millis(20);
        if let Some(l) = limit {
            if start.elapsed() >= l {
                return Ok(false);
            }
            w = w.min(l - start.elapsed());
        }
        let g = s.state.lock().unwrap();
        if matches!(g.0, JobState::Running | JobState::NotStarted) {
            drop(s.changed.wait_timeout(g, w));
        }
    }
}

pub struct PowerShell(pub Rc<PsData>);

impl PowerShell {
    fn input(a: Option<&Value>) -> Option<Vec<Value>> {
        a.filter(|v| !v.is_null()).map(|v| v.to_vec())
    }
}

impl NativeObj for PowerShell {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PowerShell".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Commands", "Streams", "InstanceId", "InvocationStateInfo", "IsNested", "HadErrors", "Runspace", "RunspacePool", "IsRunspaceOwner", "HistoryString"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AddArgument", "AddCommand", "AddParameter", "AddParameters", "AddScript", "AddStatement", "AsJob", "BeginInvoke", "BeginStop", "CreateNestedPowerShell", "Dispose", "EndInvoke", "EndStop", "Invoke", "InvokeAsync", "Stop", "StopAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = &self.0;
        p.feed.pull();
        Some(match n.to_ascii_lowercase().as_str() {
            "commands" => Value::native(PsCommand(p.clone())),
            "streams" => Value::native(Streams(p.clone())),
            "instanceid" => Value::Guid(p.guid),
            "invocationstateinfo" => {
                let why = p.feed.thrown.borrow().as_ref().map_or(Value::Null, |e| e.exception.clone());
                state_info("System.Management.Automation.PSInvocationStateInfo", "System.Management.Automation.PSInvocationState", p.state(), why)
            }
            "haderrors" => Value::Bool(p.feed.errors.get()),
            "isnested" => Value::Bool(false),
            "isrunspaceowner" => Value::Bool(p.owner.get()),
            "historystring" => p.history.borrow().clone(),
            "runspace" => match &*p.target.borrow() {
                Where::Space(s) => Value::native(RunspaceObj(s.clone())),
                Where::Here => Value::native(RunspaceObj(current())),
                Where::Own(_) => return None,
                Where::Pool(_) => Value::Null,
            },
            "runspacepool" => match &*p.target.borrow() {
                Where::Pool(s) => Value::native(PoolObj(s.clone())),
                _ => Value::Null,
            },
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let p = &self.0;
        match n.to_ascii_lowercase().as_str() {
            "runspace" => match v.as_native::<RunspaceObj>() {
                Some(r) => {
                    *p.target.borrow_mut() = Where::Space(r.0.clone());
                    p.owner.set(false);
                }
                None => return Some(fail("set_Runspace", 1, "PSArgumentException", "A runspace is expected.")),
            },
            "runspacepool" => match v.as_native::<PoolObj>() {
                Some(r) => {
                    *p.target.borrow_mut() = Where::Pool(r.0.clone());
                    p.owner.set(false);
                }
                None => return Some(fail("set_RunspacePool", 1, "PSArgumentException", "A runspace pool is expected.")),
            },
            "commands" => match v.as_native::<PsCommand>() {
                Some(c) => {
                    let l = c.0.cmds.borrow().iter().map(|s| s.iter().map(|c| CmdV { text: c.text.clone(), script: c.script, local: c.local, args: c.args.clone() }).collect()).collect();
                    *p.cmds.borrow_mut() = l;
                }
                None => return None,
            },
            "historystring" => *p.history.borrow_mut() = v.clone(),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let p = &self.0;
        let l = n.to_ascii_lowercase();
        if let Some(r) = p.add_method(&l, a) {
            return Some(r.map(|_| me.clone()));
        }
        Some(match (l.as_str(), a.len()) {
            // Asked for before the first run: the runspace is made now.
            ("get_runspace", 0) if matches!(&*p.target.borrow(), Where::Own(_)) => {
                let setup = match &mut *p.target.borrow_mut() {
                    Where::Own(s) => s.take(),
                    _ => None,
                };
                let s = Space::new("Local", false, setup);
                if let Err(e) = s.open(sh) {
                    return Some(Err(e));
                }
                *p.target.borrow_mut() = Where::Space(s.clone());
                Ok(Value::native(RunspaceObj(s)))
            }
            ("invoke", 0..=3) => {
                let out: Rc<Items> = Rc::default();
                // The second argument may be a list that takes the output.
                let list = a.get(1).filter(|v| matches!(v, Value::Array(_)) || v.as_native::<DataColl>().is_some()).cloned();
                p.start(sh, "Invoke", a.len(), Self::input(a.first()), out.clone()).and_then(|s| p.finish(sh, "Invoke", a.len(), &s)).map(|_| {
                    let v = std::mem::take(&mut *out.list.borrow_mut());
                    match list {
                        Some(Value::Array(x)) => {
                            x.items.borrow_mut().extend(v);
                            Value::Empty
                        }
                        Some(x) => {
                            x.as_native::<DataColl>().unwrap().items.list.borrow_mut().extend(v);
                            Value::Empty
                        }
                        None => Value::native(DataColl { elem: "Collection".into(), items: Rc::new(Items { list: RefCell::new(v), closed: Cell::new(false) }), feed: RefCell::new(None) }).to_collection(),
                    }
                })
            }
            ("begininvoke" | "invokeasync", 0..=5) => {
                let given = a.get(1).and_then(|v| v.as_native::<DataColl>());
                let out = given.map(|g| g.items.clone()).unwrap_or_default();
                let r = p.start(sh, n, a.len(), Self::input(a.first()), out.clone());
                if let (Some(g), Ok(_)) = (given, &r) {
                    *g.feed.borrow_mut() = Some(p.feed.clone());
                }
                let fresh = given.is_none();
                r.map(|s| Value::native(Async { ps: p.clone(), shared: s, out, fresh, task: l == "invokeasync", state: a.get(4).cloned().unwrap_or(Value::Null) }))
            }
            ("endinvoke", 1) => {
                let Some(x) = a[0].as_native::<Async>() else {
                    return Some(fail("EndInvoke", 1, "PSArgumentException", "The asyncResult object was not created by calling BeginInvoke on this PowerShell instance."));
                };
                let r = p.finish(sh, "EndInvoke", 1, &x.shared);
                r.map(|_| x.result())
            }
            ("stop", 0) | ("beginstop" | "stopasync", _) => {
                let s = p.feed.shared.borrow().clone();
                if let Some(s) = s {
                    if !s.done() {
                        s.cancel.store(true, Ordering::Relaxed);
                        if let Err(e) = wait_for(sh, &s, Some(Duration::from_secs(10))) {
                            return Some(Err(e));
                        }
                    }
                }
                Ok(if l == "stop" { Value::Empty } else { obj("System.Management.Automation.PowerShellAsyncResult", [("IsCompleted", Value::Bool(true))]) })
            }
            ("endstop", 1) => Ok(Value::Empty),
            ("dispose", 0) => {
                if let Some(s) = p.feed.shared.borrow().as_ref() {
                    if !s.done() {
                        s.cancel.store(true, Ordering::Relaxed);
                    }
                }
                if p.owner.get() {
                    if let Where::Space(s) = &*p.target.borrow() {
                        s.dispose();
                    }
                }
                Ok(Value::Empty)
            }
            ("createnestedpowershell", 0) => Ok(Value::native(PowerShell(PsData::new(Where::Here)))),
            ("asjob", 0) => {
                let r = p.start(sh, "AsJob", 0, None, Rc::default());
                let text = p.cmds.borrow().iter().flatten().map(|c| c.text.clone()).collect::<Vec<_>>().join(" | ");
                r.map(|s| crate::jobs::remote_job(sh, None, text, "localhost", s))
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

trait ToCollection {
    fn to_collection(self) -> Value;
}
impl ToCollection for Value {
    /// `Collection<PSObject>`, what `Invoke` returns.
    fn to_collection(self) -> Value {
        Value::list(ArrKind::List, Ty::PSObject, self.to_vec())
    }
}

/// `$ps.Commands`
struct PsCommand(Rc<PsData>);
impl NativeObj for PsCommand {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSCommand".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Commands".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AddArgument", "AddCommand", "AddParameter", "AddScript", "AddStatement", "Clear", "Clone"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Commands").then(|| {
            let l = self.0.cmds.borrow();
            let l = l.iter().flatten().map(|c| Value::native(CommandObj { text: c.text.as_str().into(), script: c.script, local: c.local, args: RefCell::new(c.args.clone()) }));
            Value::list(ArrKind::List, Ty::Object, l.collect())
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        if l == "clear" {
            *self.0.cmds.borrow_mut() = vec![vec![]];
            return Some(Ok(Value::Empty));
        }
        // `Pipeline.Commands.Add` takes a name or a command object.
        let l = if l == "add" { "addcommand" } else { l.as_str() };
        self.0.add_method(l, a).map(|r| r.map(|_| me.clone()))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `Runspaces.Command`
struct CommandObj {
    text: Rc<str>,
    script: bool,
    local: bool,
    args: RefCell<Vec<(Option<String>, Option<Value>)>>,
}
impl NativeObj for CommandObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.Command".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Parameters", "CommandText", "IsScript", "UseLocalScope", "IsEndOfStatement"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "commandtext" => Value::Str(self.text.clone()),
            "isscript" => Value::Bool(self.script),
            "uselocalscope" => Value::Bool(self.local),
            "isendofstatement" => Value::Bool(false),
            "parameters" => {
                let l = self.args.borrow().iter().map(|(n, v)| obj("System.Management.Automation.Runspaces.CommandParameter", [("Name", Value::opt_str(n.as_deref())), ("Value", v.clone().unwrap_or(Value::Null))])).collect();
                Value::list(ArrKind::List, Ty::Object, l)
            }
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.text.to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `$ps.Streams`
struct Streams(Rc<PsData>);
const STREAMS: [(&str, usize, &str); 6] = [
    ("Error", 2, "System.Management.Automation.ErrorRecord"),
    ("Progress", 0, "System.Management.Automation.ProgressRecord"),
    ("Verbose", 4, "System.Management.Automation.VerboseRecord"),
    ("Debug", 5, "System.Management.Automation.DebugRecord"),
    ("Warning", 3, "System.Management.Automation.WarningRecord"),
    ("Information", 6, "System.Management.Automation.InformationRecord"),
];
impl NativeObj for Streams {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSDataStreams".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        STREAMS.iter().map(|s| Rc::from(s.0)).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ClearStreams"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        STREAMS.iter().find(|s| s.0.eq_ignore_ascii_case(n)).map(|s| self.0.coll(s.1, s.2))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("ClearStreams").then(|| {
            self.0.feed.pull();
            for (i, s) in self.0.feed.sinks.borrow().iter().enumerate() {
                if i != 1 {
                    s.list.borrow_mut().clear();
                }
            }
            Ok(Value::Empty)
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// What `BeginInvoke` and `InvokeAsync` return.
struct Async {
    ps: Rc<PsData>,
    shared: Arc<Shared>,
    out: Rc<Items>,
    /// The output list belongs to this run.
    fresh: bool,
    task: bool,
    state: Value,
}
impl Async {
    fn result(&self) -> Value {
        self.ps.feed.pull();
        let items = if self.fresh { self.out.clone() } else { Rc::default() };
        Value::native(DataColl { elem: "System.Management.Automation.PSObject".into(), items, feed: RefCell::new(None) })
    }
}
impl NativeObj for Async {
    fn type_name(&self) -> Rc<str> {
        if self.task { "System.Threading.Tasks.Task`1[System.Management.Automation.PSDataCollection`1[System.Management.Automation.PSObject]]" } else { "System.Management.Automation.PowerShellAsyncResult" }.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let l: &[&str] = if self.task { &["Result", "Id", "Exception", "Status", "IsCanceled", "IsCompleted", "IsCompletedSuccessfully", "IsFaulted"] } else { &["AsyncState", "AsyncWaitHandle", "CompletedSynchronously", "IsCompleted"] };
        l.iter().map(|x| Rc::from(*x)).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.task { &["Dispose", "GetAwaiter", "GetResult", "Wait"] } else { &[] }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let st = self.shared.state();
        Some(match n.to_ascii_lowercase().as_str() {
            "iscompleted" => Value::Bool(self.shared.done()),
            "asyncstate" => self.state.clone(),
            "completedsynchronously" => Value::Bool(false),
            "asyncwaithandle" => Value::native(Waiter(self.shared.clone())),
            "iscompletedsuccessfully" if self.task => Value::Bool(st == JobState::Completed),
            "isfaulted" if self.task => Value::Bool(st == JobState::Failed),
            "iscanceled" if self.task => Value::Bool(st == JobState::Stopped),
            "id" if self.task => Value::Int(1),
            "status" if self.task => Value::str(match st {
                JobState::Completed => "RanToCompletion",
                JobState::Failed => "Faulted",
                JobState::Stopped => "Canceled",
                _ => "WaitingForActivation",
            }),
            "exception" if self.task => {
                self.ps.feed.pull();
                self.ps.feed.thrown.borrow().as_ref().map_or(Value::Null, |e| e.exception.clone())
            }
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !self.task {
            return None;
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "getawaiter" | "configureawait" => Ok(me.clone()),
            "getresult" | "get_result" => self.ps.finish(sh, "GetResult", 0, &self.shared).map(|_| self.result()),
            "wait" => {
                let l = a.first().and_then(|v| v.as_i64()).and_then(|v| u64::try_from(v).ok()).map(Duration::from_millis);
                wait_for(sh, &self.shared, l).map(|ok| if a.is_empty() { Value::Empty } else { Value::Bool(ok) })
            }
            "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Wait handle of a run.
struct Waiter(Arc<Shared>);
impl NativeObj for Waiter {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.ManualResetEvent".into()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "WaitOne"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "waitone" => {
                let l = match a.first() {
                    Some(Value::Span(t)) => u64::try_from(*t / 10_000).ok(),
                    Some(v) => v.as_i64().and_then(|v| u64::try_from(v).ok()),
                    None => None,
                };
                wait_for(sh, &self.0, l.map(Duration::from_millis)).map(Value::Bool)
            }
            "close" | "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The older `Runspace.CreatePipeline()` object.
struct Pipeline(Rc<PsData>);
impl NativeObj for Pipeline {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.LocalPipeline".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Runspace", "IsNested", "Input", "Output", "Error", "PipelineStateInfo", "InstanceId", "Commands", "SetPipelineSessionState", "HadErrors"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "Invoke", "InvokeAsync", "Stop"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        self.0.feed.pull();
        Some(match n.to_ascii_lowercase().as_str() {
            "commands" => Value::native(PsCommand(self.0.clone())),
            "output" => self.0.coll(1, "System.Management.Automation.PSObject"),
            "error" => self.0.coll(2, "System.Object"),
            "haderrors" => Value::Bool(self.0.feed.errors.get()),
            "pipelinestateinfo" => state_info("System.Management.Automation.Runspaces.PipelineStateInfo", "System.Management.Automation.Runspaces.PipelineState", self.0.state(), Value::Null),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let p = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "invoke" => {
                let out: Rc<Items> = Rc::default();
                p.start(sh, "Invoke", a.len(), PowerShell::input(a.first()), out.clone()).and_then(|s| p.finish(sh, "Invoke", a.len(), &s)).map(|_| Value::list(ArrKind::List, Ty::PSObject, std::mem::take(&mut *out.list.borrow_mut())))
            }
            "invokeasync" => p.start(sh, "InvokeAsync", 0, None, Rc::default()).map(|_| Value::Empty),
            "stop" => {
                if let Some(s) = p.feed.shared.borrow().as_ref() {
                    s.cancel.store(true, Ordering::Relaxed);
                }
                Ok(Value::Empty)
            }
            "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- initial session state ------------------------------------------------------------------------------------------

pub struct Iss {
    vars: Value,
    commands: Value,
    scripts: Value,
    modules: RefCell<Vec<Value>>,
    other: RefCell<Members>,
}

impl Iss {
    fn new() -> Value {
        let l = || Value::list(ArrKind::List, Ty::Object, vec![]);
        Value::native(Iss { vars: l(), commands: l(), scripts: l(), modules: RefCell::default(), other: RefCell::default() })
    }

    fn setup(&self, sh: &mut Shell) -> Setup {
        let mut s = Setup::default();
        let text = |v: &Value, n: &str| match v {
            Value::Obj(o) => o.note(n).map(|x| x.to_string_lossy()).unwrap_or_default(),
            _ => String::new(),
        };
        for v in self.vars.to_vec() {
            let x = if let Value::Obj(o) = &v { o.note("Value").unwrap_or(Value::Null) } else { Value::Null };
            s.vars.push((text(&v, "Name"), Wire::pack(sh, &x)));
        }
        for c in self.commands.to_vec() {
            match &*c.type_name() {
                t if t.ends_with("FunctionEntry") => s.functions.push((text(&c, "Name"), text(&c, "Definition"))),
                t if t.ends_with("AliasEntry") => s.aliases.push((text(&c, "Name"), text(&c, "Definition"))),
                _ => {}
            }
        }
        s.scripts = self.scripts.to_vec().iter().map(|v| v.to_string_lossy()).collect();
        s.modules = self.modules.borrow().iter().map(|m| Wire::pack(sh, m)).collect();
        s
    }
}

impl NativeObj for Iss {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.InitialSessionState".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["LanguageMode", "TranscriptDirectory", "UserDriveEnabled", "ThreadOptions", "ApartmentState", "ExecutionPolicy", "ThrowOnRunspaceOpenError", "AuthorizationManager", "StartupScripts", "Modules", "Assemblies", "Formats", "Types", "Providers", "Commands", "EnvironmentVariables", "Variables"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Clone", "ImportPSModule", "ImportPSModulesFromPath", "ImportPSSnapIn"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let l = n.to_ascii_lowercase();
        if let Some(Member::Note(v)) = self.other.borrow().get(&l) {
            return Some(v.clone());
        }
        Some(match l.as_str() {
            "variables" => self.vars.clone(),
            "commands" => self.commands.clone(),
            "startupscripts" => self.scripts.clone(),
            "modules" => Value::array(self.modules.borrow().clone()),
            "languagemode" => enum_value("System.Management.Automation.PSLanguageMode", "FullLanguage"),
            "threadoptions" => enum_value("System.Management.Automation.Runspaces.PSThreadOptions", "Default"),
            "apartmentstate" => enum_value("System.Threading.ApartmentState", "Unknown"),
            "throwonrunspaceopenerror" | "userdriveenabled" => Value::Bool(false),
            "assemblies" | "formats" | "types" | "providers" | "environmentvariables" => Value::list(ArrKind::List, Ty::Object, vec![]),
            "transcriptdirectory" | "authorizationmanager" | "executionpolicy" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let l = n.to_ascii_lowercase();
        self.props().iter().any(|p| p.eq_ignore_ascii_case(n)).then(|| {
            self.other.borrow_mut().set(l.as_str().into(), Member::Note(v.clone()));
            Ok(())
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("importpsmodule", 1) => self.modules.borrow_mut().extend(a[0].to_vec()),
            ("clone", 0) => return Some(Ok(me.clone())),
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- static members and constructors ------------------------------------------------------------------------------------

fn statics(sh: &mut Shell, ty: &str, n: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let ty = ty.strip_prefix("System.Management.Automation.")?;
    let l = n.to_ascii_lowercase();
    let iss = |sh: &mut Shell, a: &[Value]| a.iter().find_map(|v| v.as_native::<Iss>()).map(|i| i.setup(sh));
    let host = |a: &[Value]| a.iter().any(|v| v.type_name().starts_with("System.Management.Automation.Internal.Host"));
    Some(Ok(match (ty, l.as_str(), a) {
        ("PowerShell", "create", Some(a)) => {
            let t = match a.first() {
                Some(v) if v.as_native::<RunspaceObj>().is_some() => Where::Space(v.as_native::<RunspaceObj>().unwrap().0.clone()),
                Some(v) if v.to_string_lossy().eq_ignore_ascii_case("CurrentRunspace") => Where::Here,
                _ => Where::Own(iss(sh, a)),
            };
            Value::native(PowerShell(PsData::new(t)))
        }
        ("Runspaces.RunspaceFactory", "createrunspace" | "createoutofprocessrunspace", Some(a)) => {
            let s = iss(sh, a);
            Value::native(RunspaceObj(Space::new("Local", host(a), s)))
        }
        ("Runspaces.RunspaceFactory", "createrunspacepool", Some(a)) => {
            let nums: Vec<i32> = a.iter().filter(|v| v.is_number()).filter_map(|v| v.as_i64()).map(|v| v as i32).collect();
            let (min, max) = (nums.first().copied().unwrap_or(1), nums.get(1).copied().unwrap_or(1));
            if min < 1 || max < min {
                let what = if max < 1 { "maxRunspaces" } else { "minRunspaces" };
                return Some(rsh_core::error::throw("System.Management.Automation.MethodInvocationException", format!("Exception calling \"CreateRunspacePool\" with \"{}\" argument(s): \"The {} cannot be less than 1. (Parameter '{what}')\"", a.len(), if max < 1 { "maximum pool size" } else { "minimum pool size" }), "PSArgumentOutOfRangeException", "NotSpecified", Value::Null));
            }
            let setup = iss(sh, a).unwrap_or_default();
            let p = Pool { guid: rsh_core::dotnet::new_guid(), min: AtomicI32::new(min), max: AtomicI32::new(max), state: Mutex::new("BeforeOpen"), host: host(a), setup, queue: Arc::default(), workers: AtomicUsize::new(0), waiting: AtomicUsize::new(0), running: Mutex::default() };
            Value::native(PoolObj(Arc::new(p)))
        }
        ("Runspaces.InitialSessionState", "createdefault" | "createdefault2" | "create" | "createrestricted" | "createfromsessionconfigurationfile", Some(_)) => Iss::new(),
        ("Runspaces.Runspace", "defaultrunspace", None) => Value::native(RunspaceObj(current())),
        ("Runspaces.Runspace", "canusedefaultrunspace", None) => Value::Bool(true),
        _ => return None,
    }))
}

fn construct(_: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let ty = ty.strip_prefix("System.Management.Automation.")?;
    let full = format!("System.Management.Automation.{ty}");
    let at = |i: usize| a.get(i).cloned().unwrap_or(Value::Null);
    let text = |i: usize| match a.get(i) {
        Some(Value::Block(b)) => Value::str(b.text()),
        Some(v) => Value::Str(v.to_str()),
        None => Value::Null,
    };
    Some(Ok(match ty {
        "Runspaces.SessionStateVariableEntry" if a.len() >= 2 => obj(&full, [("Value", at(1)), ("Description", text(2)), ("Options", if a.len() > 3 { at(3) } else { enum_value("System.Management.Automation.ScopedItemOptions", "None") }), ("Name", text(0))]),
        "Runspaces.SessionStateFunctionEntry" | "Runspaces.SessionStateAliasEntry" if a.len() >= 2 => obj(&full, [("Definition", text(1)), ("Name", text(0))]),
        "Runspaces.SessionStateCmdletEntry" if a.len() >= 2 => obj(&full, [("ImplementingType", at(1)), ("Name", text(0))]),
        "Runspaces.CommandParameter" if !a.is_empty() => obj(&full, [("Name", text(0)), ("Value", at(1))]),
        "Runspaces.Command" if !a.is_empty() => Value::native(CommandObj { text: a[0].to_str(), script: at(1).truthy(), local: at(2).truthy(), args: RefCell::default() }),
        "PSCommand" => Value::native(PsCommand(PsData::new(Where::Own(None)))),
        "PSInvocationSettings" => obj(&full, [("AddToHistory", Value::Bool(false)), ("ErrorActionPreference", Value::Null), ("Host", Value::Null)]),
        t if t.starts_with("PSDataCollection") => {
            let elem = t.split_once('[').map_or("System.Management.Automation.PSObject", |x| x.1.trim_end_matches(']'));
            let list = a.first().filter(|v| !v.is_number()).map(|v| v.to_vec()).unwrap_or_default();
            Value::native(DataColl { elem: elem.into(), items: Rc::new(Items { list: RefCell::new(list), closed: Cell::new(false) }), feed: RefCell::new(None) })
        }
        _ => return None,
    }))
}

// ---- commands ----------------------------------------------------------------------------------------------------------------

fn spaces() -> Vec<Arc<Space>> {
    let mut l = SPACES.lock().unwrap().clone();
    l.sort_by_key(|s| s.id);
    l
}

/// Runspaces chosen by `-Name`, `-Id`, `-InstanceId` or `-Runspace`.
pub fn select(cx: &mut Cx) -> Vec<Arc<Space>> {
    let prefix = |a: &str, b: &str| if cx.args.has(a) { cx.args.vec(a) } else { cx.args.vec(b) };
    let (names, ids, guids) = (prefix("Name", "RunspaceName"), prefix("Id", "RunspaceId"), prefix("InstanceId", "RunspaceInstanceId"));
    let given = cx.args.vec("Runspace");
    if !given.is_empty() {
        return given.iter().filter_map(|v| v.as_native::<RunspaceObj>()).map(|r| r.0.clone()).collect();
    }
    let all = spaces();
    if names.is_empty() && ids.is_empty() && guids.is_empty() {
        return all;
    }
    all.into_iter()
        .filter(|s| {
            names.iter().any(|n| Wildcard::new(&n.to_string_lossy(), true).is_match(&s.name.lock().unwrap()))
                || ids.iter().any(|i| i.as_i64() == Some(s.id as i64))
                || guids.iter().any(|g| g.to_string_lossy() == Value::Guid(s.guid).to_string_lossy())
        })
        .collect()
}

fn get_runspace(cx: &mut Cx) -> R<()> {
    current();
    for s in select(cx) {
        cx.write(Value::native(RunspaceObj(s)))?;
    }
    Ok(())
}

fn get_debug(cx: &mut Cx) -> R<()> {
    for s in select(cx) {
        let d = *s.debug.lock().unwrap();
        cx.write(obj("Microsoft.PowerShell.Commands.PSRunspaceDebug", [("Enabled", Value::Bool(d.0)), ("BreakAll", Value::Bool(d.1)), ("RunspaceName", Value::str(s.name.lock().unwrap().as_str())), ("RunspaceId", Value::Int(s.id))]))?;
    }
    Ok(())
}

fn set_debug(cx: &mut Cx, on: bool) -> R<()> {
    let all = on && cx.switch("BreakAll");
    for s in select(cx) {
        *s.debug.lock().unwrap() = (on, all);
    }
    Ok(())
}
