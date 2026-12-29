//! `Invoke-Command` and sessions. A local session is a runspace that keeps
//! its state between calls; other computers are reached with the `ssh` program.

use crate::add;
use crate::clixml;
use crate::jobs::{new_shared, remote_job, replay_from, script_of, using_of, wires, JobState, Shared};
use crate::runspace::{Batch, Cmd, RunspaceObj, Space};
use crate::variables::unsupported;
use rsh_core::binder::Arg;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::format::{col, rcol, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use rsh_core::wire::{WError, Wire};
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("invoke-command", All(invoke_command)),
        ("new-pssession", All(new_session)),
        ("get-pssession", Proc(get_session)),
        ("remove-pssession", All(remove_session)),
        ("enter-pssession", All(enter_session)),
        ("exit-pssession", Proc(exit_session)),
        ("connect-pssession", All(only_wsman)),
        ("disconnect-pssession", All(only_wsman)),
        ("receive-pssession", All(only_wsman)),
        ("new-pssessionoption", Proc(session_option)),
        ("new-pstransportoption", Proc(transport_option)),
        ("import-pssession", Proc(import_session)),
        ("export-pssession", Proc(export_session)),
    ]);
    register_views(VIEWS);
}

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["System.Management.Automation.Runspaces.PSSession"],
    group: None,
    kind: ViewKind::Table {
        autosize: false,
        cols: &[
            rcol("Id", 3, Get::P("Id")),
            col("Name", 15, Get::P("Name")),
            col("Transport", 9, Get::P("Transport")),
            col("ComputerName", 15, Get::P("ComputerName")),
            col("ComputerType", 15, Get::P("ComputerType")),
            col("State", 13, Get::P("State")),
            col("ConfigurationName", 20, Get::P("ConfigurationName")),
            rcol("Availability", 13, Get::P("Availability")),
        ],
    },
}];

// ---- sessions ----------------------------------------------------------------------------

enum Kind {
    Local(Arc<Space>),
    Ssh(Arc<Link>),
}

pub struct Sess {
    id: i32,
    guid: [u8; 16],
    name: RefCell<Rc<str>>,
    computer: Rc<str>,
    kind: Kind,
    closed: Cell<bool>,
    /// How to reach the computer again.
    target: Option<Target>,
}

#[derive(Default)]
struct Sessions {
    list: RefCell<Vec<Rc<Sess>>>,
    next: Cell<i32>,
    /// Set by `Exit-PSSession` while a session is entered.
    leave: Cell<bool>,
    entered: Cell<u32>,
}

pub struct SessObj(pub Rc<Sess>);

impl Sess {
    fn state(&self) -> &'static str {
        if self.closed.get() {
            return "Closed";
        }
        match &self.kind {
            Kind::Local(s) => s.state(),
            Kind::Ssh(l) if l.broken() => "Broken",
            Kind::Ssh(_) => "Opened",
        }
    }

    fn available(&self) -> &'static str {
        match &self.kind {
            Kind::Local(s) if !self.closed.get() => s.available(),
            Kind::Ssh(l) if self.state() == "Opened" => if l.busy() { "Busy" } else { "Available" },
            _ => "None",
        }
    }

    fn submit(&self, sh: &mut Shell, w: &Work) -> Arc<Shared> {
        match &self.kind {
            Kind::Local(s) => {
                let cmd = Cmd { text: w.script.clone(), script: true, local: false, args: w.args.iter().map(|a| (None, Some(a.clone()))).collect() };
                s.submit(Batch { statements: vec![vec![cmd]], input: (!w.input.is_empty()).then(|| w.input.clone()), using: w.using.clone() })
            }
            Kind::Ssh(l) => l.submit(sh, w),
        }
    }

    fn close(&self) {
        self.closed.set(true);
        match &self.kind {
            Kind::Local(s) => s.dispose(),
            Kind::Ssh(l) => l.close(),
        }
    }
}

impl NativeObj for SessObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Runspaces.PSSession".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["State", "IdleTimeout", "OutputBufferingMode", "DisconnectedOn", "ExpiresOn", "ComputerType", "ComputerName", "ContainerId", "VMName", "VMId", "ConfigurationName", "InstanceId", "Id", "Name", "Availability", "ApplicationPrivateData", "Runspace", "Transport"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let s = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "id" => Value::Int(s.id),
            "name" => Value::Str(s.name.borrow().clone()),
            "instanceid" => Value::Guid(s.guid),
            "computername" => Value::Str(s.computer.clone()),
            "computertype" => enum_value("System.Management.Automation.Runspaces.TargetMachineType", "RemoteMachine"),
            "transport" => Value::str(if matches!(s.kind, Kind::Local(_)) { "Local" } else { "SSH" }),
            "configurationname" => Value::str(if matches!(s.kind, Kind::Local(_)) { "RustyShell" } else { "DefaultShell" }),
            "state" => enum_value("System.Management.Automation.Runspaces.RunspaceState", s.state()),
            "availability" => enum_value("System.Management.Automation.Runspaces.RunspaceAvailability", s.available()),
            "runspace" => match &s.kind {
                Kind::Local(r) => Value::native(RunspaceObj(r.clone())),
                Kind::Ssh(_) => Value::Null,
            },
            "idletimeout" | "outputbufferingmode" | "disconnectedon" | "expireson" | "containerid" | "vmname" | "vmid" | "applicationprivatedata" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        n.eq_ignore_ascii_case("Name").then(|| {
            *self.0.name.borrow_mut() = v.to_str();
            Ok(())
        })
    }
    fn to_str(&self) -> String {
        format!("[PSSession]{}", self.0.name.borrow())
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<SessObj>().is_some_and(|x| Rc::ptr_eq(&x.0, &self.0))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// What a session runs.
struct Work {
    script: String,
    args: Vec<Wire>,
    input: Vec<Wire>,
    using: Vec<(String, Wire)>,
}

fn is_local(n: &str) -> bool {
    let n = n.to_lowercase();
    matches!(n.as_str(), "." | "localhost" | "127.0.0.1" | "::1") || std::env::var("COMPUTERNAME").is_ok_and(|c| c.eq_ignore_ascii_case(&n))
}

/// A computer that would need WinRM.
fn no_winrm(cx: &mut Cx, name: &str) -> R<()> {
    let mut e = ErrorRecord::new(
        "System.Management.Automation.Remoting.PSRemotingTransportException",
        &format!("[{name}] Connecting to remote server {name} failed: this shell has no WinRM client. Use SSH remoting with the HostName parameter."),
        "WinRMNotSupported,PSSessionStateBroken",
        "OpenError",
        Value::str(name),
    );
    e.fatal = Cell::new(false);
    cx.error(e)
}

fn add_session(sh: &mut Shell, computer: &str, name: Option<Rc<str>>, kind: Kind, target: Option<Target>) -> Rc<Sess> {
    let t = sh.ext.get::<Sessions>("sessions");
    let id = t.next.get() + 1;
    t.next.set(id);
    let name = name.unwrap_or_else(|| format!("Runspace{id}").into());
    let guid = match &kind {
        Kind::Local(s) => s.guid,
        Kind::Ssh(_) => rsh_core::dotnet::new_guid(),
    };
    Rc::new(Sess { id, guid, name: RefCell::new(name), computer: computer.into(), kind, closed: Cell::new(false), target })
}

fn local_session(sh: &mut Shell, computer: &str, name: Option<Rc<str>>) -> R<Rc<Sess>> {
    let s = Space::new("Remote", false, None);
    s.open(sh)?;
    Ok(add_session(sh, computer, name, Kind::Local(s), None))
}

/// Sessions the connection parameters of the command ask for. The names of
/// `-HostName` win over `-ComputerName`.
fn connect(cx: &mut Cx, names: &[Rc<str>]) -> R<Vec<Rc<Sess>>> {
    let mut o = Vec::new();
    for bad in ["ConnectionUri", "VMId", "VMName", "ContainerId", "UseWindowsPowerShell"] {
        if cx.args.has(bad) {
            unsupported(cx, &format!("connections with the {bad} parameter need parts of Windows PowerShell or Hyper-V. Use -HostName for SSH."))?;
            return Ok(o);
        }
    }
    for t in Target::from_args(cx) {
        let name = names.get(o.len()).cloned();
        match Link::open(cx.sh, &t) {
            Ok(l) => {
                let h = t.host.clone();
                o.push(add_session(cx.sh, &h, name, Kind::Ssh(Arc::new(l)), Some(t)));
            }
            Err(Flow::Throw(e)) => cx.sh.write_error(e)?,
            Err(e) => return Err(e),
        }
    }
    if cx.args.has("HostName") || cx.args.has("SSHConnection") {
        return Ok(o);
    }
    for c in cx.args.strs("ComputerName") {
        let name = names.get(o.len()).cloned();
        if is_local(&c) {
            let c = if &*c == "." { "localhost" } else { &c };
            o.push(local_session(cx.sh, c, name)?);
        } else {
            no_winrm(cx, &c)?;
        }
    }
    Ok(o)
}

fn new_session(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let names = cx.args.strs("Name");
    let mut l = Vec::new();
    let given = if items.is_empty() { cx.args.vec("Session") } else { items };
    let any = ["ComputerName", "HostName", "SSHConnection", "ConnectionUri", "VMId", "VMName", "ContainerId", "UseWindowsPowerShell"].iter().any(|n| cx.args.has(n));
    if !given.is_empty() {
        for v in &given {
            let name = names.get(l.len()).cloned();
            match v.as_native::<SessObj>().map(|s| s.0.clone()) {
                // A new session like the given one.
                Some(s) => match &s.target {
                    Some(t) => {
                        let k = Link::open(cx.sh, t)?;
                        l.push(add_session(cx.sh, &s.computer, name, Kind::Ssh(Arc::new(k)), Some(t.clone())));
                    }
                    None => l.push(local_session(cx.sh, &s.computer, name)?),
                },
                None => {
                    let c = v.to_string_lossy();
                    if is_local(&c) { l.push(local_session(cx.sh, &c, name)?) } else { no_winrm(cx, &c)? }
                }
            }
        }
    } else if any {
        l = connect(cx, &names)?;
    } else {
        l.push(local_session(cx.sh, "localhost", names.first().cloned())?);
    }
    let t = cx.sh.ext.get::<Sessions>("sessions");
    for s in l {
        t.list.borrow_mut().push(s.clone());
        cx.write(Value::native(SessObj(s)))?;
    }
    Ok(())
}

/// Sessions selected by `-Session`, `-Id`, `-Name`, `-InstanceId` or `-ComputerName`.
fn select(cx: &mut Cx, items: Vec<Value>) -> R<Vec<Rc<Sess>>> {
    let all = cx.sh.ext.get::<Sessions>("sessions").list.borrow().clone();
    let given = if items.is_empty() { cx.args.vec("Session") } else { items };
    let mut o: Vec<Rc<Sess>> = given.iter().filter_map(|v| v.as_native::<SessObj>()).map(|s| s.0.clone()).collect();
    let missing = |cx: &mut Cx, what: String, v: Value| cx.err("System.ArgumentException", format!("The remote session with the {what} is not available."), "PSSessionNotFound", "ObjectNotFound", v);
    for id in cx.args.vec("Id") {
        match all.iter().find(|s| Some(s.id as i64) == id.as_i64()) {
            Some(s) => o.push(s.clone()),
            None => missing(cx, format!("session ID {}", id.to_string_lossy()), id)?,
        }
    }
    for g in cx.args.vec("InstanceId") {
        match all.iter().find(|s| Value::Guid(s.guid).to_string_lossy() == g.to_string_lossy()) {
            Some(s) => o.push(s.clone()),
            None => missing(cx, format!("InstanceId {}", g.to_string_lossy()), g)?,
        }
    }
    for (p, by_name) in [("Name", true), ("ComputerName", false)] {
        for n in cx.args.strs(p) {
            let w = Wildcard::new(&n, true);
            let k = o.len();
            o.extend(all.iter().filter(|s| if by_name { w.is_match(&s.name.borrow()) } else { w.is_match(&s.computer) }).cloned());
            if o.len() == k && by_name && !Wildcard::has_wildcards(&n) {
                missing(cx, format!("name {n}"), Value::Str(n))?;
            }
        }
    }
    Ok(o)
}

fn get_session(cx: &mut Cx) -> R<()> {
    let any = ["Id", "Name", "InstanceId", "ComputerName"].iter().any(|n| cx.args.has(n));
    let mut l = if any { select(cx, vec![])? } else { cx.sh.ext.get::<Sessions>("sessions").list.borrow().clone() };
    if let Some(s) = cx.args.get("State").map(|v| v.to_string_lossy()).filter(|s| s != "All") {
        l.retain(|x| x.state().eq_ignore_ascii_case(&s));
    }
    l.into_iter().try_for_each(|s| cx.write(Value::native(SessObj(s))))
}

fn remove_session(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    for s in select(cx, items)? {
        let n = s.name.borrow().to_string();
        if cx.should_process(&n, "Remove-PSSession")? {
            s.close();
            cx.sh.ext.get::<Sessions>("sessions").list.borrow_mut().retain(|x| !Rc::ptr_eq(x, &s));
        }
    }
    Ok(())
}

/// Disconnecting needs a server that keeps the session, which only WinRM has.
fn only_wsman(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let verb = cx.sh.cmd.name.split('-').next().unwrap_or("").to_string();
    if cx.args.has("ComputerName") || cx.args.has("ConnectionUri") {
        return unsupported(cx, "sessions can only be kept by the WinRM service, which this shell does not use.");
    }
    for s in select(cx, items)? {
        let n = s.name.borrow().to_string();
        cx.err("System.Management.Automation.Remoting.PSRemotingDataStructureException", format!("{verb}-PSSession is not possible for session {n}: {} sessions end with their connection.", if matches!(s.kind, Kind::Local(_)) { "local" } else { "SSH" }), "CannotDisconnectSession", "InvalidOperation", Value::native(SessObj(s)))?;
    }
    Ok(())
}

// ---- Invoke-Command -------------------------------------------------------------------------

fn invoke_command(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let remote = ["Session", "ComputerName", "HostName", "SSHConnection", "ConnectionUri", "VMId", "VMName", "ContainerId"].iter().any(|n| cx.args.has(n));
    let items = if items.is_empty() { cx.args.vec("InputObject") } else { items };
    if !remote {
        let Some(Value::Block(b)) = cx.args.get("ScriptBlock").cloned() else { return Ok(()) };
        let args = cx.args.vec("ArgumentList").into_iter().map(Arg::Pos).collect();
        let input = (cx.piped || !items.is_empty()).then_some(items);
        return cx.sh.invoke_block_ex(&b, args, input, cx.switch("NoNewScope"), cx.out);
    }
    if cx.switch("InDisconnectedSession") {
        return unsupported(cx, "sessions can only be kept by the WinRM service, which this shell does not use.");
    }
    let script = script_of(cx)?;
    let using = using_of(cx.sh, &script);
    let args = cx.args.vec("ArgumentList");
    let work = Work { args: wires(cx.sh, &args), input: wires(cx.sh, &items), using, script };
    let own = !cx.args.has("Session");
    let sessions = if own { connect(cx, &[])? } else { select(cx, vec![])? };
    let mut runs = Vec::new();
    for s in sessions {
        if s.state() != "Opened" {
            let n = s.name.borrow().to_string();
            cx.err("System.Management.Automation.PSInvalidOperationException", format!("Because the session state for session {n}, {}, {} is not equal to Open, you cannot run a command in the session.  The session state is {}.", Value::Guid(s.guid).to_string_lossy(), s.computer, s.state()), "InvokeCommandCommandSessionStateBroken", "OpenError", Value::native(SessObj(s.clone())))?;
            continue;
        }
        let r = s.submit(cx.sh, &work);
        runs.push((s, r, false));
    }
    if runs.is_empty() {
        return Ok(());
    }
    if cx.switch("AsJob") {
        let name = cx.str("JobName");
        let place = runs.iter().map(|r| r.0.computer.to_string()).collect::<Vec<_>>().join(",");
        let all = if runs.len() == 1 && !own { runs[0].1.clone() } else { join(runs, own) };
        let j = remote_job(cx.sh, name, work.script.clone(), &place, all);
        return cx.write(j);
    }
    let r = collect(cx, &mut runs);
    for (s, run, done) in &runs {
        if !done {
            run.cancel.store(true, Ordering::Relaxed);
        }
        if own {
            s.close();
        }
    }
    r
}

/// Merges several runs into one that a job can show.
fn join(runs: Vec<(Rc<Sess>, Arc<Shared>, bool)>, own: bool) -> Arc<Shared> {
    let all = new_shared();
    all.set(JobState::Running);
    let mut parts: Vec<(Arc<Shared>, Option<Box<dyn FnOnce() + Send>>)> = runs
        .into_iter()
        .map(|(s, r, _)| {
            let end: Option<Box<dyn FnOnce() + Send>> = own.then(|| match &s.kind {
                Kind::Local(x) => {
                    let x = x.clone();
                    Box::new(move || x.dispose()) as Box<dyn FnOnce() + Send>
                }
                Kind::Ssh(x) => {
                    let x = x.clone();
                    Box::new(move || x.close())
                }
            });
            (r, end)
        })
        .collect();
    let to = all.clone();
    let r = std::thread::Builder::new().name("remote-job".into()).spawn(move || {
        let mut failed = false;
        while !parts.is_empty() {
            let stop = to.cancel.load(Ordering::Relaxed);
            parts.retain_mut(|(p, end)| {
                if stop {
                    p.cancel.store(true, Ordering::Relaxed);
                }
                let done = p.done();
                for (n, w) in std::mem::take(&mut *p.out.lock().unwrap()) {
                    to.push(if n == 0 { 2 } else { n }, w);
                }
                if done {
                    failed |= p.state() == JobState::Failed;
                    if let Some(e) = end.take() {
                        e();
                    }
                }
                !done
            });
            std::thread::sleep(Duration::from_millis(5));
        }
        let st = if to.cancel.load(Ordering::Relaxed) { JobState::Stopped } else if failed { JobState::Failed } else { JobState::Completed };
        to.set(st);
    });
    if r.is_err() {
        all.set(JobState::Failed);
    }
    all
}

/// Writes what the sessions send until all of them are done.
fn collect(cx: &mut Cx, runs: &mut [(Rc<Sess>, Arc<Shared>, bool)]) -> R<()> {
    rsh_core::host::flush();
    loop {
        let mut busy = None;
        for (s, r, done) in runs.iter_mut() {
            if *done {
                continue;
            }
            let end = r.done();
            let batch = std::mem::take(&mut *r.out.lock().unwrap());
            for (n, w) in &batch {
                match n {
                    1 => {
                        let v = w.unpack(cx.sh);
                        mark(&v, s);
                        cx.write(v)?;
                    }
                    // The error that ended the remote script is reported here.
                    n => replay_from(cx, (*n).max(2), w, None, true)?,
                }
            }
            if end {
                *done = true;
            } else {
                busy = Some(r.clone());
            }
        }
        let Some(r) = busy else { return Ok(()) };
        cx.sh.check_interrupt()?;
        let g = r.state.lock().unwrap();
        if matches!(g.0, JobState::Running | JobState::NotStarted) {
            drop(r.changed.wait_timeout(g, Duration::from_millis(10)));
        }
    }
}

/// Notes on an object which session it came from.
fn mark(v: &Value, s: &Sess) {
    if let Value::Obj(o) = v {
        if o.note("PSComputerName").is_none() {
            o.set("PSComputerName", Value::Str(s.computer.clone()));
            o.set("RunspaceId", Value::Guid(s.guid));
        }
    }
}

// ---- interactive sessions ----------------------------------------------------------------------

fn exit_session(cx: &mut Cx) -> R<()> {
    let t = cx.sh.ext.get::<Sessions>("sessions");
    if t.entered.get() > 0 {
        t.leave.set(true);
    }
    Ok(())
}

fn enter_session(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let hosts = cx.args.strs("HostName");
    // The remote prompt runs directly in the terminal.
    if let Some(t) = Target::from_args(cx).into_iter().next().filter(|_| !hosts.is_empty()) {
        if !cx.sh.host.interactive {
            return throw("System.InvalidOperationException", "Enter-PSSession needs an interactive prompt. Use Invoke-Command in scripts.", "HostDoesNotSupportPushRunspace", "InvalidOperation", Value::Null);
        }
        let mut c = t.command(cx.sh, true)?;
        rsh_core::host::flush();
        let r = c.status();
        let code = rsh_core::error::io(r, "ssh")?.code().unwrap_or(1);
        if code != 0 {
            return cx.err("System.Management.Automation.Remoting.PSRemotingTransportException", format!("The SSH session with {} ended with exit code {code}.", t.host), "SSHSessionEnded", "OpenError", Value::str(&t.host));
        }
        return Ok(());
    }
    let own = cx.args.has("ComputerName");
    let l = if own { connect(cx, &[])? } else { select(cx, items)? };
    let Some(s) = l.first().cloned() else { return Ok(()) };
    if !cx.sh.host.interactive {
        return throw("System.InvalidOperationException", "Enter-PSSession needs an interactive prompt. Use Invoke-Command in scripts.", "HostDoesNotSupportPushRunspace", "InvalidOperation", Value::Null);
    }
    let t = cx.sh.ext.get::<Sessions>("sessions");
    t.entered.set(t.entered.get() + 1);
    let r = prompt_loop(cx, &s, &t);
    t.entered.set(t.entered.get() - 1);
    t.leave.set(false);
    if own {
        s.close();
    }
    r
}

/// Reads commands and runs them in the session until `exit`.
fn prompt_loop(cx: &mut Cx, s: &Rc<Sess>, t: &Rc<Sessions>) -> R<()> {
    let ask = |cx: &mut Cx, text: String| -> R<Vec<Value>> {
        let run = s.submit(cx.sh, &Work { script: text, args: vec![], input: vec![], using: vec![] });
        let mut o = Vec::new();
        crate::runspace::wait_for(cx.sh, &run, None)?;
        for (n, w) in std::mem::take(&mut *run.out.lock().unwrap()) {
            if n == 1 { o.push(w.unpack(cx.sh)) } else { replay_from(cx, n.max(2), &w, None, true)? }
        }
        Ok(o)
    };
    while s.state() == "Opened" && !t.leave.get() {
        let p = ask(cx, "prompt".into()).ok().and_then(|v| v.first().map(|v| v.to_string_lossy())).unwrap_or_else(|| "PS> ".into());
        let Some(line) = cx.sh.host.read_line(&format!("[{}]: {p}", s.computer)) else { break };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        if text.eq_ignore_ascii_case("exit") || text.eq_ignore_ascii_case("Exit-PSSession") || text.eq_ignore_ascii_case("exsn") {
            break;
        }
        // Results are laid out in the session, as they are at its own prompt.
        match ask(cx, format!("& {{\n{text}\n}} | Out-String -Stream -Width {}", cx.sh.host.width())) {
            Ok(l) => l.iter().for_each(|v| cx.sh.host.write_line(&v.to_string_lossy())),
            Err(Flow::Throw(e)) => cx.sh.write_error(e)?,
            Err(Flow::Interrupt) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---- ssh ---------------------------------------------------------------------------------------

/// How to reach a computer with `ssh`.
#[derive(Clone, Default)]
struct Target {
    host: String,
    user: Option<String>,
    port: Option<i64>,
    key: Option<String>,
    /// Program that answers on the other side.
    shell: String,
    timeout: Option<Duration>,
    options: Vec<(String, String)>,
}

impl Target {
    fn from_args(cx: &mut Cx) -> Vec<Target> {
        let text = |v: Option<Value>| v.filter(|v| !v.is_null()).map(|v| v.to_string_lossy()).filter(|s| !s.is_empty());
        let build = |host: String, get: &dyn Fn(&str) -> Option<Value>| {
            let mut t = Target { host, shell: "pwsh".into(), ..Default::default() };
            t.user = text(get("UserName"));
            t.port = get("Port").and_then(|v| v.as_i64()).filter(|p| *p > 0);
            t.key = text(get("KeyFilePath")).or_else(|| text(get("IdentityFilePath")));
            // `powershell` is the name of the PSRP subsystem, not of a program.
            if let Some(s) = text(get("Subsystem")).filter(|s| !s.eq_ignore_ascii_case("powershell")) {
                t.shell = s;
            }
            t.timeout = get("ConnectingTimeout").and_then(|v| v.as_i64()).and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0).map(Duration::from_millis);
            if let Some(Value::Hash(h)) = get("Options") {
                t.options = h.entries().iter().map(|(k, v)| (k.to_string_lossy(), v.to_string_lossy())).collect();
            }
            // user@host:port
            if let Some((u, h)) = t.host.clone().split_once('@') {
                t.user.get_or_insert(u.into());
                t.host = h.into();
            }
            if let Some((h, p)) = t.host.clone().rsplit_once(':') {
                if let Ok(p) = p.parse() {
                    if !h.contains(':') {
                        t.port.get_or_insert(p);
                        t.host = h.into();
                    }
                }
            }
            t
        };
        let mut o: Vec<Target> = cx.args.strs("HostName").iter().map(|h| build(h.to_string(), &|n| cx.args.get(n).cloned())).collect();
        for c in cx.args.vec("SSHConnection") {
            if let Value::Hash(h) = &c {
                let host = text(h.get_str("HostName").or_else(|| h.get_str("ComputerName"))).unwrap_or_default();
                o.push(build(host, &|n| h.get_str(n)));
            }
        }
        o
    }

    fn command(&self, sh: &mut Shell, terminal: bool) -> R<Command> {
        let Some(exe) = sh.find_in_path("ssh", true).into_iter().next() else {
            return throw("System.Management.Automation.CommandNotFoundException", "The program ssh was not found. Install an SSH client to use remote sessions.", "SSHNotFound", "ObjectNotFound", Value::str("ssh"));
        };
        // Values that begin with a dash would be read as options.
        if self.host.is_empty() || self.host.starts_with('-') || self.user.as_deref().is_some_and(|u| u.starts_with('-')) {
            return throw("System.ArgumentException", format!("The host name '{}' is not valid.", self.host), "InvalidHostName", "InvalidArgument", Value::str(&self.host));
        }
        let mut c = Command::new(exe);
        c.arg(if terminal { "-t" } else { "-T" });
        if let Some(p) = self.port {
            c.arg("-p").arg(p.to_string());
        }
        if let Some(k) = &self.key {
            c.arg("-i").arg(sh.resolve_fs_path(k));
        }
        if let Some(t) = self.timeout {
            c.arg("-o").arg(format!("ConnectTimeout={}", t.as_secs().max(1)));
        }
        for (k, v) in &self.options {
            c.arg("-o").arg(format!("{k}={v}"));
        }
        if let Some(u) = &self.user {
            c.arg("-l").arg(u);
        }
        c.arg("--").arg(&self.host).arg(&self.shell).arg("-NoLogo");
        Ok(c)
    }
}

/// Runs on the other side: reads one request per line and answers with
/// lines of the form `#<stream> <data>`, closed by `#end`.
const SERVER: &str = r##"
$ProgressPreference = 'SilentlyContinue'
function global:__send($n, $v) {
    $t = [System.Management.Automation.PSSerializer]::Serialize($v, 4)
    [Console]::Out.WriteLine('#' + $n + ' ' + [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($t)))
}
function global:__fail($e) {
    __send 2 ([pscustomobject]@{ Text = "$e"; Type = $e.Exception.GetType().FullName; Id = "$($e.FullyQualifiedErrorId)"; Category = "$($e.CategoryInfo.Category)"; Activity = "$($e.CategoryInfo.Activity)" })
}
[Console]::Out.WriteLine('#ready')
while ($null -ne ($__line = [Console]::In.ReadLine())) {
    if (-not $__line) { continue }
    $__r = [System.Management.Automation.PSSerializer]::Deserialize([System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($__line)))
    foreach ($__k in @($__r.Using.Keys)) { Set-Variable -Name "__using_$__k" -Value $__r.Using[$__k] -Scope Global }
    $__a = @($__r.Arguments)
    try {
        $__b = [scriptblock]::Create($__r.Script)
        . { if ($__r.Piped) { @($__r.Items) | . $__b @__a } else { . $__b @__a } } *>&1 | ForEach-Object {
            if ($_ -is [System.Management.Automation.ErrorRecord]) { __fail $_ }
            elseif ($_ -is [System.Management.Automation.WarningRecord]) { __send 3 "$_" }
            elseif ($_ -is [System.Management.Automation.VerboseRecord]) { __send 4 "$_" }
            elseif ($_ -is [System.Management.Automation.DebugRecord]) { __send 5 "$_" }
            elseif ($_ -is [System.Management.Automation.InformationRecord]) { __send 6 "$_" }
            else { __send 1 $_ }
        }
    } catch { __fail $_ }
    [Console]::Out.WriteLine('#end')
}
"##;

/// An open connection. One command runs at a time.
pub struct Link {
    host: String,
    child: Mutex<Child>,
    pipe: Mutex<Pipe>,
    complaints: Arc<Mutex<String>>,
    ended: std::sync::atomic::AtomicBool,
}

struct Pipe {
    input: Option<std::process::ChildStdin>,
    lines: Receiver<String>,
}

impl Link {
    fn open(sh: &mut Shell, t: &Target) -> R<Link> {
        let mut c = t.command(sh, false)?;
        let utf16: Vec<u8> = SERVER.replace("\r\n", "\n").encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        c.args(["-NoProfile", "-NonInteractive", "-EncodedCommand"]).arg(rsh_core::dotnet::statics::base64(&utf16));
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = rsh_core::error::io(c.spawn(), "ssh")?;
        let (tx, lines) = std::sync::mpsc::channel();
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for l in BufReader::new(out).split(b'\n') {
                let Ok(l) = l else { break };
                let l = String::from_utf8_lossy(&l).trim_end_matches('\r').to_string();
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let complaints: Arc<Mutex<String>> = Arc::default();
        let (to, mut err) = (complaints.clone(), child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut b = [0; 4096];
            while let Ok(n) = err.read(&mut b) {
                if n == 0 {
                    break;
                }
                to.lock().unwrap().push_str(&String::from_utf8_lossy(&b[..n]));
            }
        });
        let input = child.stdin.take();
        let l = Link { host: t.host.clone(), child: Mutex::new(child), pipe: Mutex::new(Pipe { input, lines }), complaints, ended: Default::default() };
        let start = Instant::now();
        rsh_core::host::flush();
        loop {
            if let Err(e) = sh.check_interrupt() {
                l.close();
                return Err(e);
            }
            let r = l.pipe.lock().unwrap().lines.recv_timeout(Duration::from_millis(50));
            match r {
                Ok(s) if s == "#ready" => return Ok(l),
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(50));
                    l.close();
                    let why = l.complaints.lock().unwrap().trim().to_string();
                    let why = if why.is_empty() { format!("the connection closed before {} answered", t.shell) } else { why };
                    return throw("System.Management.Automation.Remoting.PSRemotingTransportException", format!("[{}] The SSH client session has ended with error message: {why}", t.host), "PSSessionOpenFailed", "OpenError", Value::str(&t.host));
                }
                Err(_) if t.timeout.is_some_and(|x| start.elapsed() > x) => {
                    l.close();
                    return throw("System.Management.Automation.Remoting.PSRemotingTransportException", format!("[{}] The SSH connection attempt timed out.", t.host), "PSSessionOpenFailed", "OpenError", Value::str(&t.host));
                }
                Err(_) => {}
            }
        }
    }

    fn broken(&self) -> bool {
        self.ended.load(Ordering::Acquire) || !matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    fn busy(&self) -> bool {
        self.pipe.try_lock().is_err()
    }

    fn close(&self) {
        self.ended.store(true, Ordering::Release);
        // Only the ssh process started here is ended.
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }

    fn submit(self: &Arc<Self>, sh: &mut Shell, w: &Work) -> Arc<Shared> {
        let shared = new_shared();
        shared.set(JobState::Running);
        let list = |sh: &mut Shell, l: &[Wire]| Value::array(l.iter().map(|x| x.unpack(sh)).collect());
        let using = PsHash::table();
        for (k, v) in &w.using {
            using.set_str(k, v.unpack(sh));
        }
        let req = PsHash::table();
        req.set_str("Script", Value::string(plain_using(&w.script)));
        req.set_str("Arguments", list(sh, &w.args));
        req.set_str("Items", list(sh, &w.input));
        req.set_str("Piped", Value::Bool(!w.input.is_empty()));
        req.set_str("Using", Value::hash(using));
        let text = match clixml::serialize(sh, &Value::hash(req), 6) {
            Ok(t) => rsh_core::dotnet::statics::base64(t.as_bytes()),
            Err(_) => String::new(),
        };
        let (me, to) = (self.clone(), shared.clone());
        let r = std::thread::Builder::new().name("ssh-session".into()).stack_size(16 << 20).spawn(move || {
            let st = me.exchange(&text, &to);
            to.set(st);
        });
        if r.is_err() {
            shared.set(JobState::Failed);
        }
        shared
    }

    /// Sends a request and hands on the answers.
    fn exchange(&self, text: &str, to: &Arc<Shared>) -> JobState {
        let mut p = self.pipe.lock().unwrap();
        let sent = p.input.as_mut().is_some_and(|i| i.write_all(text.as_bytes()).and_then(|_| i.write_all(b"\n")).and_then(|_| i.flush()).is_ok());
        let host = self.host.clone();
        let fail = |id: &str, msg: String| {
            crate::sync::helper(None, |sh| {
                let e = ErrorRecord::new("System.Management.Automation.Remoting.PSRemotingTransportException", &msg, id, "OpenError", Value::str(&host));
                let w = WError::pack(sh, &e);
                to.push(2, Wire::Error(Box::new(w)));
            });
        };
        while sent {
            if to.cancel.load(Ordering::Relaxed) {
                // The answer to a stopped command could not be told apart from
                // the next one, so the connection ends with it.
                self.close();
                return JobState::Stopped;
            }
            let l = match p.lines.recv_timeout(Duration::from_millis(50)) {
                Ok(l) => l,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            };
            if l == "#end" {
                return JobState::Completed;
            }
            let Some((n, data)) = l.strip_prefix('#').and_then(|r| r.split_once(' ')).and_then(|(n, d)| Some((n.parse::<u8>().ok()?, d))) else {
                // Output of programs that bypassed the pipeline.
                to.push(1, Wire::Str(l.as_str().into()));
                continue;
            };
            crate::sync::helper(None, |sh| {
                let ty = Value::Type(Rc::new(sh.resolve_type("System.Convert").unwrap_or(rsh_core::types::Ty::Object)));
                let v = sh.static_call(&ty, "FromBase64String", &[Value::str(data)]).map(|b| b.to_vec().iter().map(|x| x.as_i64().unwrap_or(0) as u8).collect::<Vec<u8>>());
                let Ok(items) = v.and_then(|b| clixml::deserialize(sh, &String::from_utf8_lossy(&b))) else { return };
                for v in items {
                    if n == 2 {
                        let get = |k: &str| if let Value::Obj(o) = &v { o.note(k).map(|x| x.to_string_lossy()).unwrap_or_default() } else { String::new() };
                        let e = ErrorRecord::new(&get("Type"), &get("Text"), &get("Id"), &get("Category"), Value::Null);
                        *e.activity.borrow_mut() = get("Activity").into();
                        let w = WError::pack(sh, &e);
                        to.push(2, Wire::Error(Box::new(w)));
                    } else {
                        let w = Wire::pack(sh, &v);
                        to.push(n, w);
                    }
                }
            });
        }
        self.ended.store(true, Ordering::Release);
        let why = self.complaints.lock().unwrap().trim().to_string();
        fail("PSSessionStateBroken", format!("[{}] The SSH connection ended while a command was running. {why}", self.host));
        JobState::Failed
    }
}

/// `$using:x` becomes the variable the server sets for it.
fn plain_using(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.to_ascii_lowercase().find("using:") {
        let before = &rest[..i];
        let name = rest[i + 6..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
        if name && (before.ends_with('$') || before.ends_with("${") || before.ends_with('@')) {
            o += before;
            o += "__using_";
        } else {
            o += &rest[..i + 6];
        }
        rest = &rest[i + 6..];
    }
    o + rest
}

// ---- options -----------------------------------------------------------------------------------------

fn session_option(cx: &mut Cx) -> R<()> {
    let on = |n: &str| Value::Bool(cx.switch(n));
    let any = |n: &str| cx.args.get(n).cloned().unwrap_or(Value::Null);
    let time = |n: &str, d: i64| Value::Span(cx.args.get(n).and_then(|v| v.as_i64()).unwrap_or(d) * 10_000);
    let choice = |n: &str, ty: &str, d: &str| cx.args.get(n).cloned().unwrap_or_else(|| enum_value(ty, d));
    let v = obj("System.Management.Automation.Remoting.PSSessionOption", [
        ("MaximumConnectionRedirectionCount", Value::Int(cx.args.get("MaximumRedirection").and_then(|v| v.as_i64()).unwrap_or(5) as i32)),
        ("NoCompression", on("NoCompression")),
        ("NoMachineProfile", on("NoMachineProfile")),
        ("ProxyAccessType", choice("ProxyAccessType", "System.Management.Automation.Remoting.ProxyAccessType", "None")),
        ("ProxyAuthentication", choice("ProxyAuthentication", "System.Management.Automation.Runspaces.AuthenticationMechanism", "Negotiate")),
        ("ProxyCredential", any("ProxyCredential")),
        ("SkipCACheck", on("SkipCACheck")),
        ("SkipCNCheck", on("SkipCNCheck")),
        ("SkipRevocationCheck", on("SkipRevocationCheck")),
        ("OperationTimeout", time("OperationTimeout", 180_000)),
        ("NoEncryption", on("NoEncryption")),
        ("UseUTF16", on("UseUTF16")),
        ("IncludePortInSPN", on("IncludePortInSPN")),
        ("OutputBufferingMode", choice("OutputBufferingMode", "System.Management.Automation.Runspaces.OutputBufferingMode", "None")),
        ("MaxConnectionRetryCount", Value::Int(cx.args.get("MaxConnectionRetryCount").and_then(|v| v.as_i64()).unwrap_or(0) as i32)),
        ("Culture", any("Culture")),
        ("UICulture", any("UICulture")),
        ("MaximumReceivedDataSizePerCommand", any("MaximumReceivedDataSizePerCommand")),
        ("MaximumReceivedObjectSize", any("MaximumReceivedObjectSize")),
        ("ApplicationArguments", any("ApplicationArguments")),
        ("OpenTimeout", time("OpenTimeout", 180_000)),
        ("CancelTimeout", time("CancelTimeout", 60_000)),
        ("IdleTimeout", time("IdleTimeout", -1)),
    ]);
    cx.write(v)
}

fn transport_option(cx: &mut Cx) -> R<()> {
    let l = ["ProcessIdleTimeoutSec", "MaxIdleTimeoutSec", "MaxSessions", "MaxConcurrentCommandsPerSession", "MaxSessionsPerUser", "MaxMemoryPerSessionMB", "MaxProcessesPerSession", "MaxConcurrentUsers", "IdleTimeoutSec", "OutputBufferingMode"].map(|n| (n, cx.args.get(n).cloned().unwrap_or(Value::Null)));
    cx.write(obj("Microsoft.PowerShell.Commands.WSManConfigurationOption", l))
}

// ---- implicit remoting --------------------------------------------------------------------------------------

/// Describes commands of a session: one object per command.
const DESCRIBE: &str = r#"param($Name, $Module)
$p = @{ Name = $Name; CommandType = 'Function', 'Cmdlet' }
if ($Module) { $p.Module = $Module }
Get-Command @p -ErrorAction SilentlyContinue | ForEach-Object {
    $c = $_
    $l = foreach ($x in $c.Parameters.Values) {
        if ([System.Management.Automation.PSCmdlet]::CommonParameters -notcontains $x.Name) { '{0}{1}' -f $(if ("$($x.ParameterType)" -match 'Switch') { '!' }), $x.Name }
    }
    [pscustomobject]@{ Name = $c.Name; Parameters = "$l" }
}"#;

/// Functions that forward calls to the session `$__session`.
fn proxies(cx: &mut Cx, s: &Rc<Sess>) -> R<Vec<(String, String)>> {
    let names = cx.args.strs("CommandName");
    let modules = cx.args.strs("Module");
    let list = |l: &[Rc<str>]| if l.is_empty() { Value::Null } else { Value::strings(l.iter().map(|x| x.to_string())) };
    let args = [if names.is_empty() { Value::str("*") } else { list(&names) }, list(&modules)];
    let w = Work { script: DESCRIBE.into(), args: wires(cx.sh, &args), input: vec![], using: vec![] };
    let run = s.submit(cx.sh, &w);
    crate::runspace::wait_for(cx.sh, &run, None)?;
    let mut o = Vec::new();
    for (n, w) in std::mem::take(&mut *run.out.lock().unwrap()) {
        if n != 1 {
            replay_from(cx, n.max(2), &w, None, true)?;
            continue;
        }
        let Value::Obj(c) = w.unpack(cx.sh) else { continue };
        let name = c.note("Name").map(|v| v.to_string_lossy()).unwrap_or_default();
        // The names end up in script text: only plain ones are taken over.
        let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !plain(&name) || name.eq_ignore_ascii_case("Exit-PSSession") {
            continue;
        }
        let ps = c.note("Parameters").map(|v| v.to_string_lossy()).unwrap_or_default();
        let ps: Vec<String> = ps
            .split(' ')
            .map(|p| p.strip_prefix('!').map_or((p, false), |p| (p, true)))
            .filter(|p| plain(p.0))
            .map(|(p, sw)| format!("    {}${{{p}}}", if sw { "[switch]" } else { "" }))
            .collect();
        let body = format!(
            "param(\n{},\n    [Parameter(ValueFromPipeline)]${{__item}}\n)\nbegin {{ $__all = [System.Collections.ArrayList]::new(); $__piped = $MyInvocation.ExpectingInput }}\nprocess {{ if ($__piped) {{ [void]$__all.Add($__item) }} }}\nend {{\n    [void]$PSBoundParameters.Remove('__item')\n    $__p = @{{}}; foreach ($__k in $PSBoundParameters.Keys) {{ $__p[$__k] = $PSBoundParameters[$__k]; if ($__p[$__k] -is [switch]) {{ $__p[$__k] = [bool]$__p[$__k] }} }}\n    $__c = @{{ Session = (__Session); ScriptBlock = {{ param($n, $p) if ($MyInvocation.ExpectingInput) {{ $input | & $n @p }} else {{ & $n @p }} }}; ArgumentList = '{name}', $__p }}\n    if ($__piped) {{ $__all | Invoke-Command @__c }} else {{ Invoke-Command @__c }}\n}}",
            if ps.is_empty() { "    $__none".to_string() } else { ps.join(",\n") }
        );
        o.push((name, body));
    }
    Ok(o)
}

/// Skips commands that exist here already unless `-AllowClobber` is given.
fn keep_new(cx: &mut Cx, l: &mut Vec<(String, String)>) -> R<()> {
    if cx.switch("AllowClobber") {
        return Ok(());
    }
    // `Get-Item` becomes `Get-<Prefix>Item`.
    let prefix = cx.str("Prefix").unwrap_or_default();
    let named = |n: &str| match n.split_once('-') {
        Some((v, noun)) => format!("{v}-{prefix}{noun}"),
        None => format!("{prefix}{n}"),
    };
    let sh = &mut *cx.sh;
    let n = l.len();
    l.retain(|c| matches!(sh.try_resolve(&named(&c.0)), Ok(None)));
    if l.len() < n {
        sh.warn(&format!("Proxy creation has been skipped for {} command(s), because they would hide existing local commands. Use the AllowClobber parameter if you want to hide existing local commands.", n - l.len()))?;
    }
    Ok(())
}

fn import_session(cx: &mut Cx) -> R<()> {
    let Some(s) = select(cx, vec![])?.into_iter().next() else { return Ok(()) };
    let mut l = proxies(cx, &s)?;
    keep_new(cx, &mut l)?;
    let prefix = cx.str("Prefix");
    let mut text = String::from("param($__given)\nfunction __Session { $script:__given }\n");
    for (n, b) in &l {
        text += &format!("function {n} {{\n{b}\n}}\n");
    }
    let names: Vec<Value> = l.iter().map(|x| Value::str(&x.0)).collect();
    text += "Export-ModuleMember -Function $args\n";
    let ast = cx.sh.parse(&text, None)?;
    let mut args = vec![Value::native(SessObj(s))];
    args.extend(names);
    let id = rsh_core::dotnet::new_guid();
    let name = format!("tmp_{}", Value::Guid(id).to_string_lossy().replace('-', "").get(..8).unwrap_or("0"));
    let m = cx.sh.call_command("New-Module", &[("Name", Value::string(name)), ("ScriptBlock", Value::Block(rsh_core::script::ScriptBlock::new(ast))), ("ArgumentList", Value::array(args))], None)?;
    let mut a = vec![("ModuleInfo", Value::array(m)), ("PassThru", Value::Bool(true)), ("Global", Value::Bool(true)), ("DisableNameChecking", Value::Bool(true))];
    if let Some(p) = prefix {
        a.push(("Prefix", Value::Str(p)));
    }
    for v in cx.sh.call_command("Import-Module", &a, None)? {
        cx.write(v)?;
    }
    Ok(())
}

fn export_session(cx: &mut Cx) -> R<()> {
    let Some(s) = select(cx, vec![])?.into_iter().next() else { return Ok(()) };
    let out = cx.str("OutputModule").unwrap_or_default();
    let dir = std::path::PathBuf::from(if out.contains(['\\', '/']) { cx.sh.resolve_fs_path(&out) } else { rsh_core::module::module_paths().first().map(|p| format!("{p}\\{out}")).unwrap_or_else(|| out.to_string()) });
    if dir.exists() && !cx.switch("Force") {
        return throw("System.IO.IOException", format!("The module folder {} exists already. Use the Force parameter to replace its files.", dir.display()), "ExportProxyCommandOutputExists", "ResourceExists", Value::Str(out));
    }
    let mut l = proxies(cx, &s)?;
    keep_new(cx, &mut l)?;
    let open = match &s.target {
        Some(t) => {
            let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
            let mut o = format!("New-PSSession -HostName {}", q(&t.host));
            if let Some(u) = &t.user {
                o += &format!(" -UserName {}", q(u));
            }
            if let Some(p) = t.port {
                o += &format!(" -Port {p}");
            }
            if let Some(k) = &t.key {
                o += &format!(" -KeyFilePath {}", q(k));
            }
            o
        }
        None => "New-PSSession".into(),
    };
    let mut text = format!("# Commands of a remote session, made by Export-PSSession.\r\nfunction __Session {{\r\n    if (-not $script:__open -or $script:__open.State -ne 'Opened') {{ $script:__open = {open} }}\r\n    $script:__open\r\n}}\r\n");
    for (n, b) in &l {
        text += &format!("function {n} {{\r\n{}\r\n}}\r\n", b.replace('\n', "\r\n"));
    }
    let names: Vec<String> = l.iter().map(|x| format!("'{}'", x.0)).collect();
    let names = if names.is_empty() { "@()".into() } else { names.join(", ") };
    let file = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let d = dir.to_string_lossy().into_owned();
    rsh_core::error::io(std::fs::create_dir_all(&dir), &d)?;
    let manifest = format!("@{{\r\n    GUID = '{}'\r\n    ModuleVersion = '1.0'\r\n    Description = 'Commands of a remote session'\r\n    RootModule = '{}.psm1'\r\n    FunctionsToExport = {names}\r\n}}\r\n", Value::Guid(rsh_core::dotnet::new_guid()).to_string_lossy(), file.replace('\'', "''"));
    for (e, t) in [("psm1", text), ("psd1", manifest)] {
        let p = dir.join(format!("{file}.{e}"));
        crate::variables::write_file(&p.to_string_lossy(), t.as_bytes(), false, true)?;
        let v = cx.sh.call_command("Get-Item", &[("LiteralPath", Value::string(p.to_string_lossy().into_owned()))], None)?;
        v.into_iter().try_for_each(|v| cx.write(v))?;
    }
    Ok(())
}
