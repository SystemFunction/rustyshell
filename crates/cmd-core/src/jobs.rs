//! Background jobs, thread jobs and `ForEach-Object -Parallel`. Every job is
//! a thread with a session of its own.

use crate::add;
use rsh_core::binder::Arg;
use rsh_core::datetime::DateTime;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::{Shell, Target};
use rsh_core::pipeline::{CmdletEntry::*, Cx, Sink};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use rsh_core::wire::{WError, Wire};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("start-job", Proc(start_job)),
        ("start-threadjob", All(start_thread_job)),
        ("get-job", Proc(get_job)),
        ("receive-job", All(receive_job)),
        ("wait-job", All(wait_job)),
        ("stop-job", All(stop_job)),
        ("remove-job", All(remove_job)),
    ]);
    sh.ext.start_background = Some(Rc::new(|sh, text| {
        let vars = using_of(sh, text);
        let loc = sh.state.location.to_string();
        let s = Spec { script: text.into(), init: None, args: vec![], input: vec![], using: vars, location: loc, item: None };
        Ok(spawn(sh, s, "BackgroundJob", None, text.trim().into(), 0))
    }));
}

// ---- running a script on another thread --------------------------------------------

/// Everything a worker needs, free of references to the calling session.
pub struct Spec {
    pub script: String,
    pub init: Option<String>,
    pub args: Vec<Wire>,
    pub input: Vec<Wire>,
    pub using: Vec<(String, Wire)>,
    pub location: String,
    pub item: Option<Wire>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    NotStarted,
    Running,
    Completed,
    Failed,
    Stopped,
}

pub struct Shared {
    /// Output with its stream number. Number 0 is the error that ended a run.
    pub out: Mutex<Vec<(u8, Wire)>>,
    pub state: Mutex<(JobState, Option<i64>, Option<i64>)>,
    pub changed: Condvar,
    pub cancel: Arc<AtomicBool>,
    /// Results of `Start-Job` are property snapshots.
    snapshots: AtomicBool,
    /// Some command failed, even if the error was not shown.
    pub failed: AtomicBool,
}

impl Shared {
    pub fn state(&self) -> JobState {
        self.state.lock().unwrap().0
    }
    pub fn done(&self) -> bool {
        !matches!(self.state(), JobState::NotStarted | JobState::Running)
    }
    pub fn set(&self, s: JobState) {
        let mut g = self.state.lock().unwrap();
        g.0 = s;
        let now = DateTime::now().ticks;
        if s == JobState::Running {
            g.1 = Some(now);
        } else {
            g.2 = Some(now);
        }
        self.changed.notify_all();
    }
    pub fn push(&self, n: u8, w: Wire) {
        let w = if n == 1 && self.snapshots.load(Ordering::Relaxed) { w.deserialized() } else { w };
        self.out.lock().unwrap().push((n, w));
        self.changed.notify_all();
    }
}

pub struct Out(pub Arc<Shared>);
impl Sink for Out {
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        let old = std::mem::replace(&mut sh.state.by_value, self.0.snapshots.load(Ordering::Relaxed));
        let w = Wire::pack(sh, &v);
        sh.state.by_value = old;
        self.0.push(1, w);
        Ok(())
    }
}

/// `$using:` variables of a script text, copied from the caller.
pub fn using_of(sh: &mut Shell, text: &str) -> Vec<(String, Wire)> {
    let Ok(ast) = sh.parse(text, None) else { return vec![] };
    let Ok(h) = sh.capture_using(&ast) else { return vec![] };
    h.entries().into_iter().map(|(k, v)| (k.to_string_lossy(), Wire::pack(sh, &v))).collect()
}

/// Runs the script in `sh`, sending every stream to `out`.
fn run(sh: &mut Shell, s: &Spec, shared: &Arc<Shared>, to_host: bool) -> R<()> {
    let h = PsHash::table();
    for (k, v) in &s.using {
        h.set_str(k, v.unpack(sh));
    }
    sh.state.using_vars = Some(Rc::new(h));
    capture(sh, shared, to_host);
    if let Some(i) = &s.init {
        sh.run_text(i, None, &mut Out(shared.clone()))?;
    }
    let ast = sh.parse(&s.script, None)?;
    let sb = ScriptBlock::new(ast);
    let mut out = Out(shared.clone());
    if let Some(i) = &s.item {
        let i = i.unpack(sh);
        return sh.run_block_with(&sb, Some(i), &[], &mut out);
    }
    let args = s.args.iter().map(|a| Arg::Pos(a.unpack(sh))).collect();
    let input = (!s.input.is_empty()).then(|| s.input.iter().map(|a| a.unpack(sh)).collect());
    sh.invoke_block(&sb, args, input, &mut out)
}

/// Sends the streams of a session to `shared`.
pub fn capture(sh: &mut Shell, shared: &Arc<Shared>, to_host: bool) {
    let t = shared.clone();
    // The target closure needs a session to look into host objects.
    let factory = sh.ext.factory;
    let f: Rc<dyn Fn(u8, Value)> = Rc::new(move |n, v| {
        let w = crate::sync::helper(factory, |h| Wire::pack(h, &v));
        t.push(n, w);
    });
    let c = || Target::Call(f.clone());
    sh.streams = Rc::new([Target::Host, Target::Host, c(), c(), c(), c(), if to_host { Target::Host } else { c() }]);
}

pub fn new_shared() -> Arc<Shared> {
    Arc::new(Shared { out: Mutex::default(), state: Mutex::new((JobState::NotStarted, None, None)), changed: Condvar::new(), cancel: Arc::default(), snapshots: AtomicBool::new(false), failed: AtomicBool::new(false) })
}

/// Creates the session of a worker thread.
pub fn session(factory: fn() -> Shell, loc: &str, cancel: &Arc<AtomicBool>) -> Shell {
    let mut sh = factory();
    sh.host.noninteractive = true;
    sh.state.cancel = Some(cancel.clone());
    if let Ok(l) = sh.expand_path(loc, true, true) {
        if let Some(l) = l.first() {
            sh.set_location(l);
        }
    }
    sh
}

fn execute(sh: &mut Shell, s: &Spec, shared: &Arc<Shared>, to_host: bool) {
    shared.set(JobState::Running);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(sh, s, shared, to_host)));
    let st = match r {
        Ok(Err(Flow::Throw(e))) => {
            let w = WError::pack(sh, &e);
            shared.push(2, Wire::Error(Box::new(w)));
            JobState::Failed
        }
        Ok(Err(Flow::Interrupt)) => JobState::Stopped,
        Ok(_) => JobState::Completed,
        Err(_) => {
            let e = ErrorRecord::new("System.InvalidOperationException", "An internal error ended the job.", "JobInternalError", "OperationStopped", Value::Null);
            let w = WError::pack(sh, &e);
            shared.push(2, Wire::Error(Box::new(w)));
            JobState::Failed
        }
    };
    shared.set(st);
}

pub const STACK: usize = 256 << 20;

// ---- throttling of thread jobs --------------------------------------------------------

struct Gate {
    free: Mutex<i64>,
    wake: Condvar,
}
static GATE: Gate = Gate { free: Mutex::new(0), wake: Condvar::new() };

fn spawn(sh: &mut Shell, s: Spec, ty: &'static str, name: Option<Rc<str>>, command: String, throttle: i64) -> Value {
    let shared = new_shared();
    let table = sh.ext.get::<Jobs>("jobs");
    let id = table.next.get() + 1;
    // Background jobs count their child job as well.
    table.next.set(id + if ty == "ThreadJob" { 0 } else { 1 });
    shared.snapshots.store(ty == "BackgroundJob", Ordering::Relaxed);
    let factory = sh.ext.factory.unwrap_or(Shell::new);
    let sh2 = shared.clone();
    let r = std::thread::Builder::new().name(format!("job-{id}")).stack_size(STACK).spawn(move || {
        if throttle > 0 {
            let mut g = GATE.free.lock().unwrap();
            while *g >= throttle && !sh2.cancel.load(Ordering::Relaxed) {
                g = GATE.wake.wait_timeout(g, Duration::from_millis(100)).unwrap().0;
            }
            *g += 1;
        }
        if sh2.cancel.load(Ordering::Relaxed) {
            sh2.set(JobState::Stopped);
        } else {
            let mut sh = session(factory, &s.location, &sh2.cancel);
            execute(&mut sh, &s, &sh2, false);
        }
        if throttle > 0 {
            *GATE.free.lock().unwrap() -= 1;
            GATE.wake.notify_all();
        }
    });
    if r.is_err() {
        shared.set(JobState::Failed);
    } else if throttle == 0 {
        // Started right away, so it is never seen as not started.
        let mut g = shared.state.lock().unwrap();
        if g.0 == JobState::NotStarted {
            g.0 = JobState::Running;
        }
    }
    add_job(sh, id, ty, name, command, "", shared)
}

/// Lists a run as a job.
fn add_job(sh: &mut Shell, id: i32, ty: &'static str, name: Option<Rc<str>>, command: String, location: &str, shared: Arc<Shared>) -> Value {
    let table = sh.ext.get::<Jobs>("jobs");
    let j = Rc::new(JobData {
        id,
        name: RefCell::new(name.unwrap_or_else(|| format!("Job{id}").into())),
        ty,
        command: command.into(),
        location: location.into(),
        guid: rsh_core::dotnet::new_guid(),
        runspace: rsh_core::dotnet::new_guid(),
        shared,
        kept: RefCell::default(),
    });
    table.list.borrow_mut().push(j.clone());
    Value::native(Job(j))
}

/// A job for work that runs in a session (`Invoke-Command -AsJob`).
pub fn remote_job(sh: &mut Shell, name: Option<Rc<str>>, command: String, location: &str, shared: Arc<Shared>) -> Value {
    let table = sh.ext.get::<Jobs>("jobs");
    let id = table.next.get() + 1;
    table.next.set(id + 1);
    add_job(sh, id, "RemoteJob", name, command, location, shared)
}

/// The job that keeps the output of an event action.
pub fn event_job(sh: &mut Shell, name: Rc<str>, command: String, shared: Arc<Shared>, listed: bool) -> Value {
    if listed {
        let id = {
            let t = sh.ext.get::<Jobs>("jobs");
            t.next.set(t.next.get() + 1);
            t.next.get()
        };
        return add_job(sh, id, "PSEventJob", Some(name), command, "", shared);
    }
    let j = JobData { id: 0, name: RefCell::new(name), ty: "PSEventJob", command: command.into(), location: "".into(), guid: rsh_core::dotnet::new_guid(), runspace: rsh_core::dotnet::new_guid(), shared, kept: RefCell::default() };
    Value::native(Job(Rc::new(j)))
}

// ---- job objects ---------------------------------------------------------------------------

#[derive(Default)]
struct Jobs {
    list: RefCell<Vec<Rc<JobData>>>,
    next: Cell<i32>,
}

pub struct JobData {
    id: i32,
    name: RefCell<Rc<str>>,
    ty: &'static str,
    command: Rc<str>,
    location: Rc<str>,
    guid: [u8; 16],
    runspace: [u8; 16],
    shared: Arc<Shared>,
    /// Output already taken from the thread but not yet received.
    kept: RefCell<Vec<(u8, Wire)>>,
}

pub struct Job(pub Rc<JobData>);

impl JobData {
    fn pull(&self) {
        let mut g = self.shared.out.lock().unwrap();
        self.kept.borrow_mut().append(&mut g);
    }
    fn state_value(&self) -> Value {
        enum_value("System.Management.Automation.JobState", &format!("{:?}", self.shared.state()))
    }
}

impl NativeObj for Job {
    fn type_name(&self) -> Rc<str> {
        match self.0.ty {
            "ThreadJob" => "Microsoft.PowerShell.ThreadJob.ThreadJob",
            "PSTaskJob" => "Microsoft.PowerShell.Commands.PSTaskJob",
            "PSEventJob" => "System.Management.Automation.PSEventJob",
            _ => "System.Management.Automation.PSRemotingJob",
        }
        .into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Management.Automation.Job2".into(), "System.Management.Automation.Job".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        let l = ["State", "HasMoreData", "StatusMessage", "Location", "Command", "JobStateInfo", "Finished", "InstanceId", "Id", "Name", "ChildJobs", "PSBeginTime", "PSEndTime", "PSJobTypeName", "Output", "Error", "Progress", "Verbose", "Debug", "Warning", "Information"];
        if self.0.ty == "PSEventJob" {
            let mut o = vec!["Module", "StatusMessage", "HasMoreData"];
            o.extend(&l[3..]);
            o.push("State");
            return o.into_iter().map(Rc::from).collect();
        }
        l.map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let j = &self.0;
        let time = |t: Option<i64>| t.map_or(Value::Null, |t| Value::Date(DateTime::local(t)));
        Some(match n.to_ascii_lowercase().as_str() {
            "id" => Value::Int(j.id),
            "name" => Value::Str(j.name.borrow().clone()),
            "state" => j.state_value(),
            "jobstateinfo" => obj("System.Management.Automation.JobStateInfo", [("State", j.state_value()), ("Reason", Value::Null), ("ToString", Value::string(format!("{:?}", j.shared.state())))]),
            "hasmoredata" => {
                j.pull();
                Value::Bool(!j.kept.borrow().is_empty() || if j.ty == "PSEventJob" { j.shared.state() == JobState::Running } else { !j.shared.done() })
            }
            "statusmessage" => Value::str(""),
            "finished" => obj("System.Threading.ManualResetEvent", [("ToString", Value::str("System.Threading.ManualResetEvent"))]),
            "location" | "psjobtypename" if j.ty == "PSEventJob" => Value::str(""),
            "location" => if j.location.is_empty() { Value::str(if j.ty == "BackgroundJob" { "localhost" } else { "PowerShell" }) } else { Value::Str(j.location.clone()) },
            "command" => Value::Str(j.command.clone()),
            "module" if j.ty == "PSEventJob" => Value::string(format!("__DynamicModule_{}", Value::Guid(j.guid).to_string_lossy())),
            "instanceid" => Value::Guid(j.guid),
            "psjobtypename" => Value::str(j.ty),
            "psbegintime" => time(j.shared.state.lock().unwrap().1),
            "psendtime" => time(j.shared.state.lock().unwrap().2),
            "childjobs" => Value::array(if matches!(j.ty, "BackgroundJob" | "RemoteJob") { vec![Value::native(Job(j.clone()))] } else { vec![] }),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        let k = match n.to_ascii_lowercase().as_str() {
            "stopjob" => {
                self.0.shared.cancel.store(true, Ordering::Relaxed);
                return Some(Ok(Value::Empty));
            }
            "get_output" => 1,
            "get_error" => 2,
            "get_warning" => 3,
            "get_verbose" => 4,
            "get_debug" => 5,
            "get_information" => 6,
            "get_progress" => 7,
            _ => return None,
        };
        self.0.pull();
        Some(Ok(Value::array(self.0.kept.borrow().iter().filter(|x| x.0 == k).map(|x| x.1.unpack(sh)).collect())))
    }
    fn methods(&self) -> &'static [&'static str] {
        &["StopJob"]
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- commands -------------------------------------------------------------------------------------

pub fn wires(sh: &mut Shell, v: &[Value]) -> Vec<Wire> {
    v.iter().map(|x| Wire::pack(sh, x)).collect()
}

pub fn script_of(cx: &mut Cx) -> R<String> {
    if let Some(Value::Block(b)) = cx.args.get("ScriptBlock") {
        return Ok(b.text().to_string());
    }
    let f = cx.str("FilePath").or_else(|| cx.str("LiteralPath")).unwrap_or_else(|| "".into());
    let p = cx.sh.resolve_fs_path(&f);
    rsh_core::error::io(rsh_core::pipeline::read_script(&p), &p)
}

fn spec(cx: &mut Cx) -> R<Spec> {
    let script = script_of(cx)?;
    let using = using_of(cx.sh, &script);
    let a = cx.args.vec("ArgumentList");
    let init = match cx.args.get("InitializationScript") {
        Some(Value::Block(b)) => Some(b.text().to_string()),
        _ => None,
    };
    let location = cx.str("WorkingDirectory").unwrap_or_else(|| cx.sh.state.location.clone()).to_string();
    Ok(Spec { script, init, args: wires(cx.sh, &a), input: vec![], using, location, item: None })
}

fn start_job(cx: &mut Cx) -> R<()> {
    let mut s = spec(cx)?;
    if cx.piped {
        s.input = vec![Wire::pack(cx.sh, &cx.input.clone())];
    } else if cx.args.has("InputObject") {
        let v = cx.args.vec("InputObject");
        s.input = wires(cx.sh, &v);
    }
    let cmd = s.script.clone();
    let j = spawn(cx.sh, s, "BackgroundJob", cx.str("Name"), cmd, 0);
    cx.write(j)
}

fn start_thread_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let mut s = spec(cx)?;
    s.input = wires(cx.sh, &items);
    let cmd = s.script.clone();
    let j = spawn(cx.sh, s, "ThreadJob", cx.str("Name"), cmd, cx.int("ThrottleLimit").unwrap_or(5).max(1));
    cx.write(j)
}

/// Jobs selected by `-Job`, `-Id`, `-Name`, `-InstanceId` or `-State`.
fn select(cx: &mut Cx, items: Vec<Value>) -> R<Vec<Rc<JobData>>> {
    let all = cx.sh.ext.get::<Jobs>("jobs").list.borrow().clone();
    let mut v: Vec<Value> = items;
    if v.is_empty() {
        v = cx.args.vec("Job");
    }
    let mut o: Vec<Rc<JobData>> = v.iter().filter_map(|v| v.as_native::<Job>()).map(|j| j.0.clone()).collect();
    for id in cx.args.vec("Id") {
        match all.iter().find(|j| Some(j.id as i64) == id.as_i64()) {
            Some(j) => o.push(j.clone()),
            None => cx.err("System.Management.Automation.PSArgumentException", format!("The command cannot find a job with the job ID {}. Verify the value of the Id parameter and then try the command again.", id.to_string_lossy()), "JobWithSpecifiedSessionNotFound", "ObjectNotFound", id)?,
        }
    }
    for n in cx.args.strs("Name") {
        let w = Wildcard::new(&n, true);
        let k = o.len();
        o.extend(all.iter().filter(|j| w.is_match(&j.name.borrow())).cloned());
        if o.len() == k && !Wildcard::has_wildcards(&n) {
            cx.err("System.Management.Automation.PSArgumentException", format!("The command cannot find the job because the job name {n} was not found. Verify the value of the Name parameter, and then try the command again."), "JobWithSpecifiedNameNotFound", "ObjectNotFound", Value::Str(n))?;
        }
    }
    for g in cx.args.vec("InstanceId") {
        o.extend(all.iter().filter(|j| Value::Guid(j.guid).to_string_lossy() == g.to_string_lossy()).cloned());
    }
    if let Some(s) = cx.args.get("State") {
        let s = s.to_string_lossy();
        o.extend(all.iter().filter(|j| format!("{:?}", j.shared.state()).eq_ignore_ascii_case(&s)).cloned());
    }
    Ok(o)
}

fn get_job(cx: &mut Cx) -> R<()> {
    let any = ["Id", "Name", "InstanceId", "State"].iter().any(|n| cx.args.has(n));
    let mut l = if any { select(cx, vec![])? } else { cx.sh.ext.get::<Jobs>("jobs").list.borrow().clone() };
    if let Some(n) = cx.int("Newest") {
        l.drain(..l.len().saturating_sub(n.max(0) as usize));
    }
    for j in l {
        cx.write(Value::native(Job(j)))?;
    }
    Ok(())
}

/// Waits until `f` holds. False when the time ran out.
pub fn wait(cx: &mut Cx, limit: Option<Duration>, mut f: impl FnMut() -> bool) -> R<bool> {
    let start = Instant::now();
    rsh_core::host::flush();
    let mut nap = 1;
    while !f() {
        cx.sh.check_interrupt()?;
        cx.sh.pump()?;
        if limit.is_some_and(|l| start.elapsed() >= l) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(nap));
        nap = (nap * 2).min(20);
    }
    Ok(true)
}

fn wait_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let l = select(cx, items)?;
    if l.is_empty() {
        return Ok(());
    }
    let limit = cx.args.get("Timeout").and_then(rsh_core::num::to_f64).filter(|t| *t >= 0.0).map(Duration::from_secs_f64);
    let any = cx.switch("Any");
    let ok = wait(cx, limit, || if any { l.iter().any(|j| j.shared.done()) } else { l.iter().all(|j| j.shared.done()) })?;
    if !ok && !any {
        // Only finished jobs are returned after a timeout.
        for j in l.iter().filter(|j| j.shared.done()) {
            cx.write(Value::native(Job(j.clone())))?;
        }
        return Ok(());
    }
    for j in l.iter().filter(|j| j.shared.done()).take(if any { 1 } else { usize::MAX }) {
        cx.write(Value::native(Job(j.clone())))?;
    }
    Ok(())
}

/// Writes records of a job to the matching streams of the caller.
pub fn replay(cx: &mut Cx, n: u8, w: &Wire) -> R<()> {
    replay_from(cx, n, w, None, false)
}

/// `job`: the background job whose results are replayed. Positions in its
/// script, or in another session (`far`), mean nothing to the caller.
pub fn replay_from(cx: &mut Cx, n: u8, w: &Wire, job: Option<&JobData>, far: bool) -> R<()> {
    let job = job.filter(|j| j.ty == "BackgroundJob");
    if let (2, Wire::Error(e)) = (n, w) {
        let mut e = e.unpack(cx.sh);
        // The record keeps its own origin: the id names the command from here on.
        if e.command.borrow().as_deref().is_some_and(|c| c != "Write-Error") {
            if let Some(i) = rsh_core::value::NativeObj::get(&e, "FullyQualifiedErrorId") {
                e.id = i.to_str();
            }
        }
        *e.command.borrow_mut() = Some("".into());
        if let Some(i) = e.id.strip_suffix(",<ScriptBlock>") {
            e.id = i.into();
        }
        if far || job.is_some() {
            *e.pos.borrow_mut() = None;
        }
        return cx.sh.write_error(Rc::new(e));
    }
    let v = w.unpack(cx.sh);
    match n {
        1 => {
            // Results of `Start-Job` say where they come from.
            if let (Value::Obj(o), Some(j)) = (&v, job) {
                let mut m = o.members.borrow_mut();
                m.set("PSComputerName".into(), Member::Note(Value::str("localhost")));
                m.set("RunspaceId".into(), Member::Note(Value::Guid(j.runspace)));
                m.set("PSShowComputerName".into(), Member::Note(Value::Bool(false)));
                m.set("PSSourceJobInstanceId".into(), Member::Note(Value::Guid(j.guid)));
            }
            cx.write(v)
        }
        2 => cx.err("System.Exception", v.to_string_lossy(), "JobError", "NotSpecified", Value::Null),
        6 if v.to_string_lossy().is_empty() || matches!(&v, Value::Obj(o) if o.note("Source").is_some_and(|s| s.to_string_lossy() == "Write-Host")) => {
            let t = v.to_string_lossy();
            cx.sh.write_host_text(&format!("{t}\r\n"), &t)
        }
        n => {
            let t = match &v {
                Value::Obj(o) => o.note("Message").map_or_else(|| v.to_string_lossy(), |m| m.to_string_lossy()),
                v => v.to_string_lossy(),
            };
            match &cx.sh.streams[n as usize].clone() {
                // Whether to show it was decided where it was written.
                Target::Host if matches!(n, 4 | 5) => {
                    cx.sh.host.write_message(n as usize, &t);
                    Ok(())
                }
                _ => cx.sh.write_stream(n as usize, &t, v),
            }
        }
    }
}

fn receive_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let l = select(cx, items)?;
    let keep = cx.switch("Keep");
    let waiting = cx.switch("Wait");
    for j in &l {
        let mut from = 0;
        loop {
            let done = j.shared.done();
            j.pull();
            let batch: Vec<(u8, Wire)> = if keep {
                let k = j.kept.borrow();
                let b = k[from..].to_vec();
                from = k.len();
                b
            } else {
                std::mem::take(&mut *j.kept.borrow_mut())
            };
            for (n, w) in &batch {
                replay_from(cx, *n, w, Some(&j), false)?;
            }
            if done || !waiting {
                break;
            }
            let g = j.shared.state.lock().unwrap();
            drop(j.shared.changed.wait_timeout(g, Duration::from_millis(20)));
            cx.sh.check_interrupt()?;
        }
    }
    if cx.switch("AutoRemoveJob") {
        drop_jobs(cx.sh, &l);
    }
    Ok(())
}

fn stop_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let l = select(cx, items)?;
    for j in &l {
        if !j.shared.done() && cx.should_process(&format!("Job{}", j.id), "Stop-Job")? {
            j.shared.cancel.store(true, Ordering::Relaxed);
        }
    }
    wait(cx, Some(Duration::from_secs(5)), || l.iter().all(|j| j.shared.done() || !j.shared.cancel.load(Ordering::Relaxed)))?;
    if cx.switch("PassThru") {
        for j in l {
            cx.write(Value::native(Job(j)))?;
        }
    }
    Ok(())
}

fn drop_jobs(sh: &mut Shell, l: &[Rc<JobData>]) {
    for j in l.iter().filter(|j| j.ty == "PSEventJob") {
        crate::events::job_removed(sh, &j.shared);
    }
    sh.ext.get::<Jobs>("jobs").list.borrow_mut().retain(|j| !l.iter().any(|x| Rc::ptr_eq(x, j)));
}

fn remove_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let l = select(cx, items)?;
    for j in l {
        if !j.shared.done() {
            if !cx.switch("Force") {
                cx.err("System.ArgumentException", format!("The command cannot remove the job with the job ID {} because the job is not finished. To remove the job, first stop the job, or use the Force parameter.", j.id), "InvalidOperation", "InvalidOperation", Value::native(Job(j.clone())))?;
                continue;
            }
            j.shared.cancel.store(true, Ordering::Relaxed);
        }
        if cx.should_process(&format!("Job{}", j.id), "Remove-Job")? {
            drop_jobs(cx.sh, &[j]);
        }
    }
    Ok(())
}

// ---- ForEach-Object -Parallel -------------------------------------------------------------------------

pub fn parallel(cx: &mut Cx, b: &Rc<ScriptBlock>, items: Vec<Value>) -> R<()> {
    let script = b.text().to_string();
    let using = using_of(cx.sh, &script);
    let location = cx.sh.state.location.to_string();
    let limit = cx.int("ThrottleLimit").unwrap_or(5).max(1) as usize;
    let timeout = cx.int("TimeoutSeconds").filter(|t| *t > 0).map(|t| Duration::from_secs(t as u64));
    if items.is_empty() {
        return Ok(());
    }
    let work: Vec<Wire> = wires(cx.sh, &items);
    let n = work.len();
    let shared = new_shared();
    let queue = Arc::new(Mutex::new(work.into_iter().collect::<std::collections::VecDeque<_>>()));
    let factory = cx.sh.ext.factory.unwrap_or(Shell::new);
    let threads = limit.min(n);
    let running = Arc::new(std::sync::atomic::AtomicUsize::new(threads));
    let as_job = cx.switch("AsJob");
    let fresh = cx.switch("UseNewRunspace");
    if as_job {
        shared.state.lock().unwrap().0 = JobState::Running;
    }
    for _ in 0..threads {
        let (shared, queue, running, script, using, location) = (shared.clone(), queue.clone(), running.clone(), script.clone(), using.clone(), location.clone());
        let (left, all) = (running.clone(), shared.clone());
        let r = std::thread::Builder::new().stack_size(STACK).spawn(move || {
            let mut sh = session(factory, &location, &shared.cancel);
            let mut s = Spec { script, init: None, args: vec![], input: vec![], using, location, item: None };
            loop {
                let Some(i) = queue.lock().unwrap().pop_front() else { break };
                if shared.cancel.load(Ordering::Relaxed) {
                    break;
                }
                s.item = Some(i);
                // Each item starts from a clean set of variables.
                if fresh {
                    sh = session(factory, &s.location, &shared.cancel);
                } else {
                    sh.fresh_scope();
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut sh, &s, &shared, true)));
                if let Ok(Err(Flow::Throw(e))) = r {
                    let w = WError::pack(&mut sh, &e);
                    shared.push(2, Wire::Error(Box::new(w)));
                }
            }
            if running.fetch_sub(1, Ordering::AcqRel) == 1 {
                let st = if shared.cancel.load(Ordering::Relaxed) { JobState::Stopped } else { JobState::Completed };
                shared.set(st);
            }
        });
        if r.is_err() && left.fetch_sub(1, Ordering::AcqRel) == 1 {
            all.set(JobState::Failed);
        }
    }
    if as_job {
        let table = cx.sh.ext.get::<Jobs>("jobs");
        let id = table.next.get() + 1;
        table.next.set(id + 1);
        let j = Rc::new(JobData { id, name: RefCell::new(format!("Job{id}").into()), ty: "PSTaskJob", command: script.as_str().into(), location: "".into(), guid: rsh_core::dotnet::new_guid(), runspace: rsh_core::dotnet::new_guid(), shared, kept: RefCell::default() });
        table.list.borrow_mut().push(j.clone());
        return cx.write(Value::native(Job(j)));
    }
    let start = Instant::now();
    loop {
        let done = shared.done();
        let batch = std::mem::take(&mut *shared.out.lock().unwrap());
        for (n, w) in &batch {
            if let Err(e) = replay(cx, *n, w) {
                shared.cancel.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
        if done {
            return Ok(());
        }
        if timeout.is_some_and(|t| start.elapsed() > t) {
            shared.cancel.store(true, Ordering::Relaxed);
            return throw("System.TimeoutException", "The parallel block did not finish within the given time.", "ParallelTimeout", "OperationTimeout", Value::Null);
        }
        if let Err(e) = cx.sh.check_interrupt() {
            shared.cancel.store(true, Ordering::Relaxed);
            return Err(e);
        }
        let g = shared.state.lock().unwrap();
        if g.0 != JobState::Completed {
            drop(shared.changed.wait_timeout(g, Duration::from_millis(20)));
        }
    }
}
