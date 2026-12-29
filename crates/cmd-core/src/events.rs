//! Events: subscriptions, actions, the event queue, timers and file system
//! watchers. Sources on other threads only leave a note; everything else
//! happens on the thread of the session, between two statements.

use crate::add;
use crate::jobs::{capture, event_job, new_shared, Job, JobState, Out, Shared};
use rsh_core::binder::Arg;
use rsh_core::datetime::DateTime;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use rsh_core::wire::{WError, Wire};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("register-objectevent", Proc(|cx| subscribe(cx, true))),
        ("register-engineevent", Proc(|cx| subscribe(cx, false))),
        ("new-event", Proc(new_event)),
        ("get-event", Proc(get_event)),
        ("wait-event", Proc(wait_event)),
        ("remove-event", All(remove_event)),
        ("get-eventsubscriber", Proc(get_subscriber)),
        ("unregister-event", All(unregister)),
    ]);
    sh.ext.constructors.push(Rc::new(construct));
    sh.ext.pump = Some(Rc::new(pump));
}

// ---- notes from other threads ---------------------------------------------------------------

/// What happened, free of references to a session.
#[derive(Clone)]
enum Note {
    Elapsed(i64),
    /// Kind of change, full path, name, old full path and old name.
    File(&'static str, String, String, Option<(String, String)>),
    Error(String),
    Disposed,
}

#[derive(Default)]
struct Queue {
    notes: Mutex<VecDeque<(i32, Note)>>,
    wake: Condvar,
}

/// Listeners of a timer or watcher.
#[derive(Default)]
struct Source {
    hooks: Mutex<Vec<(Arc<Queue>, i32, &'static str)>>,
}

impl Source {
    fn raise(&self, event: &str, n: Note) {
        for (q, id, _) in self.hooks.lock().unwrap().iter().filter(|h| h.2 == event) {
            let mut l = q.notes.lock().unwrap();
            // Nobody has taken these for a long time.
            if l.len() < 100_000 {
                l.push_back((*id, n.clone()));
            }
            q.wake.notify_all();
        }
    }
}

// ---- subscriptions --------------------------------------------------------------------------------

struct Sub {
    id: i32,
    ident: Rc<str>,
    source: Value,
    /// Empty for engine events.
    event: &'static str,
    action: Option<Rc<ScriptBlock>>,
    shared: Option<Arc<Shared>>,
    job: Value,
    data: Value,
    support: bool,
    forward: bool,
    /// Runs left; negative without a limit.
    left: Cell<i32>,
    /// Added with `add_Event()`: the action only gets sender and arguments.
    delegate: bool,
    /// State seen last of a source that is asked for its state.
    seen: RefCell<Option<String>>,
}

#[derive(Default)]
struct Manager {
    subs: RefCell<Vec<Rc<Sub>>>,
    events: RefCell<Vec<(i32, Rc<str>, Value)>>,
    next_sub: Cell<i32>,
    next_event: Cell<i32>,
    queue: Arc<Queue>,
    asked: Cell<Option<Instant>>,
    /// Events for actions that wait for the next statement.
    pending: RefCell<VecDeque<(i32, Rc<str>, Value)>>,
    /// An action is running.
    busy: Cell<bool>,
}

fn manager(sh: &mut Shell) -> Rc<Manager> {
    sh.ext.get::<Manager>("events")
}

/// Tells the engine whether something may happen between two statements.
fn update(sh: &mut Shell) {
    let m = manager(sh);
    sh.state.events_on = !m.busy.get() && (!m.subs.borrow().is_empty() || !m.pending.borrow().is_empty());
    crate::debug::update(sh);
}

/// Events of a type, `None` for types without events.
fn events_of(v: &Value) -> &'static [&'static str] {
    for t in v.type_names() {
        return match &*t {
            "System.Timers.Timer" => &["Elapsed", "Disposed"],
            "System.IO.FileSystemWatcher" => &["Changed", "Created", "Deleted", "Renamed", "Error", "Disposed"],
            "System.Diagnostics.Process" => &["Exited"],
            "System.Management.Automation.Job" => &["StateChanged"],
            "System.Management.Automation.PowerShell" => &["InvocationStateChanged"],
            "System.Management.Automation.Runspaces.LocalRunspace" | "System.Management.Automation.Runspaces.Runspace" | "System.Management.Automation.Runspaces.RunspacePool" => &["StateChanged"],
            _ => continue,
        };
    }
    &[]
}

fn source_of(v: &Value) -> Option<&Source> {
    v.as_native::<Timer>().map(|t| &t.0.source).or_else(|| v.as_native::<Watcher>().map(|w| &w.0.source))
}

/// State of a source that has no thread of its own to report it.
fn state_of(sh: &mut Shell, v: &Value) -> Option<String> {
    let path: &[&str] = if v.as_native::<Job>().is_some() {
        &["State"]
    } else if v.type_names().iter().any(|t| &**t == "System.Diagnostics.Process") {
        &["HasExited"]
    } else if v.type_names().iter().any(|t| t.ends_with(".PowerShell")) {
        &["InvocationStateInfo", "State"]
    } else if v.type_names().iter().any(|t| t.ends_with("RunspacePool")) {
        &["RunspacePoolStateInfo", "State"]
    } else {
        &["RunspaceStateInfo", "State"]
    };
    let mut x = v.clone();
    for p in path {
        x = sh.try_member(&x, p).ok()??;
    }
    Some(x.to_string_lossy())
}

struct New<'a> {
    source: Value,
    event: &'static str,
    ident: Option<Rc<str>>,
    action: Option<&'a Rc<ScriptBlock>>,
    data: Value,
    support: bool,
    forward: bool,
    limit: i32,
    delegate: bool,
}

fn attach(sh: &mut Shell, n: New) -> R<Rc<Sub>> {
    let m = manager(sh);
    let id = m.next_sub.get() + 1;
    m.next_sub.set(id);
    let ident = n.ident.unwrap_or_else(|| Value::Guid(rsh_core::dotnet::new_guid()).to_str());
    // The action keeps the local variables of this moment.
    let action = match n.action {
        Some(a) => match sh.call_member(&Value::Block(a.clone()), "GetNewClosure", &[])? {
            Value::Block(b) => Some(b),
            _ => None,
        },
        None => None,
    };
    let shared = action.is_some().then(new_shared);
    let job = match (&shared, n.action) {
        (Some(s), Some(a)) if !n.delegate => event_job(sh, ident.clone(), a.text().to_string(), s.clone(), !n.support),
        _ => Value::Null,
    };
    let seen = if n.event.is_empty() || source_of(&n.source).is_some() { None } else { state_of(sh, &n.source) };
    if let Some(s) = source_of(&n.source) {
        s.hooks.lock().unwrap().push((m.queue.clone(), id, n.event));
    }
    let s = Rc::new(Sub {
        id,
        ident,
        source: n.source,
        event: n.event,
        action,
        shared,
        job,
        data: n.data,
        support: n.support,
        forward: n.forward,
        left: Cell::new(if n.limit > 0 { n.limit } else { -1 }),
        delegate: n.delegate,
        seen: RefCell::new(seen),
    });
    m.subs.borrow_mut().push(s.clone());
    update(sh);
    Ok(s)
}

fn detach(sh: &mut Shell, s: &Rc<Sub>) {
    let m = manager(sh);
    m.subs.borrow_mut().retain(|x| x.id != s.id);
    if let Some(src) = source_of(&s.source) {
        src.hooks.lock().unwrap().retain(|h| h.1 != s.id || !Arc::ptr_eq(&h.0, &m.queue));
    }
    if let Some(x) = &s.shared {
        x.set(JobState::Stopped);
    }
    update(sh);
}

/// The job of an action is gone, so the action ends as well.
pub fn job_removed(sh: &mut Shell, shared: &Arc<Shared>) {
    let s = manager(sh).subs.borrow().iter().find(|s| s.shared.as_ref().is_some_and(|x| Arc::ptr_eq(x, shared))).cloned();
    if let Some(s) = s {
        detach(sh, &s);
    }
}

fn subscribe(cx: &mut Cx, object: bool) -> R<()> {
    let bad = |m: String, id: &str| throw("System.ArgumentException", m, id, "InvalidArgument", Value::Null);
    let ident = cx.str("SourceIdentifier");
    let action = match cx.args.get("Action") {
        Some(Value::Block(b)) => Some(b.clone()),
        _ => None,
    };
    let forward = cx.switch("Forward");
    if forward && action.is_some() {
        return bad("The action is not supported when you are forwarding events.".into(), "ACTION_AND_FORWARD_NOT_SUPPORTED");
    }
    if !object && !forward && action.is_none() {
        return bad("Action must be specified for non-forwarded events.".into(), "ACTION_MANDATORY_FOR_LOCAL");
    }
    let (mut source, mut event) = (Value::Null, "");
    if object {
        source = cx.args.val("InputObject");
        let name = cx.str("EventName").unwrap_or_default();
        event = match events_of(&source).iter().find(|e| e.eq_ignore_ascii_case(&name)) {
            Some(e) => e,
            None => return bad(format!("Cannot register for the specified event. An event with the name '{name}' does not exist. (Parameter 'eventName')"), "INVALID_REGISTRATION"),
        };
        if let Some(i) = &ident {
            if i.to_ascii_lowercase().starts_with("powershell.") {
                return bad(format!("Cannot register for the specified event. The event source identifier '{i}' is reserved for the PowerShell engine. (Parameter 'sourceIdentifier')"), "INVALID_REGISTRATION");
            }
            if manager(cx.sh).subs.borrow().iter().any(|s| s.ident.eq_ignore_ascii_case(i)) {
                return bad(format!("Cannot subscribe to the specified event. A subscriber with the source identifier '{i}' already exists."), "SUBSCRIBER_EXISTS");
            }
        }
    }
    let n = New {
        source,
        event,
        ident,
        action: action.as_ref(),
        data: cx.args.val("MessageData"),
        support: cx.switch("SupportEvent"),
        forward,
        limit: cx.int("MaxTriggerCount").unwrap_or(0) as i32,
        delegate: false,
    };
    let s = attach(cx.sh, n)?;
    if s.job.is_null() || s.support { Ok(()) } else { cx.write(s.job.clone()) }
}

fn sub_value(s: &Sub) -> Value {
    obj("System.Management.Automation.PSEventSubscriber", [
        ("SubscriptionId", Value::Int(s.id)),
        ("SourceObject", s.source.clone()),
        ("EventName", if s.event.is_empty() { Value::Null } else { Value::str(s.event) }),
        ("SourceIdentifier", Value::Str(s.ident.clone())),
        ("Action", s.job.clone()),
        ("HandlerDelegate", Value::Null),
        ("SupportEvent", Value::Bool(s.support)),
        ("ForwardEvent", Value::Bool(s.forward)),
    ])
}

fn get_subscriber(cx: &mut Cx) -> R<()> {
    let l = manager(cx.sh).subs.borrow().clone();
    let all = cx.switch("Force");
    let l: Vec<Rc<Sub>> = l.into_iter().filter(|s| all || !(s.support || s.delegate)).collect();
    if let Some(id) = cx.int("SubscriptionId") {
        return match l.iter().find(|s| s.id as i64 == id) {
            Some(s) => cx.write(sub_value(s)),
            None => cx.err("System.ArgumentException", format!("Event subscription with identifier '{id}' does not exist."), "INVALID_SUBSCRIPTION_IDENTIFIER", "InvalidArgument", Value::Null),
        };
    }
    let name = cx.str("SourceIdentifier");
    let w = name.as_ref().map(|n| Wildcard::new(n, true));
    let mut any = false;
    for s in l.iter().filter(|s| w.as_ref().is_none_or(|w| w.is_match(&s.ident))) {
        any = true;
        cx.write(sub_value(s))?;
    }
    match name {
        Some(n) if !any && !Wildcard::has_wildcards(&n) => cx.err("System.ArgumentException", format!("Event subscription with source identifier '{n}' does not exist."), "INVALID_SOURCE_IDENTIFIER", "InvalidArgument", Value::Null),
        _ => Ok(()),
    }
}

fn unregister(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let all = cx.switch("Force");
    let l: Vec<Rc<Sub>> = manager(cx.sh).subs.borrow().iter().filter(|s| all || !(s.support || s.delegate)).cloned().collect();
    let mut hit: Vec<Rc<Sub>> = Vec::new();
    let mut ids: Vec<i64> = cx.int("SubscriptionId").into_iter().collect();
    let mut names: Vec<Rc<str>> = cx.str("SourceIdentifier").into_iter().collect();
    if !items.is_empty() {
        (ids, names) = (vec![], vec![]);
        for v in &items {
            match (cx.sh.try_member(v, "SubscriptionId")?, cx.sh.try_member(v, "SourceIdentifier")?) {
                (Some(i), _) if !i.is_null() => ids.extend(i.as_i64()),
                (_, Some(n)) if !n.is_null() => names.push(n.to_str()),
                _ => names.push(v.to_str()),
            }
        }
    }
    for id in ids {
        match l.iter().find(|s| s.id as i64 == id) {
            Some(s) => hit.push(s.clone()),
            None => cx.err("System.ArgumentException", format!("Event subscription with identifier '{id}' does not exist."), "INVALID_SUBSCRIPTION_IDENTIFIER", "InvalidArgument", Value::Null)?,
        }
    }
    for n in names {
        let w = Wildcard::new(&n, true);
        let k = hit.len();
        hit.extend(l.iter().filter(|s| w.is_match(&s.ident)).cloned());
        if hit.len() == k && !Wildcard::has_wildcards(&n) {
            cx.err("System.ArgumentException", format!("Event subscription with identifier '{n}' does not exist."), "INVALID_SOURCE_IDENTIFIER", "InvalidArgument", Value::Null)?;
        }
    }
    for s in hit {
        if cx.should_process(&format!("Event subscription '{}'", s.ident), "Unsubscribe")? {
            detach(cx.sh, &s);
        }
    }
    Ok(())
}

// ---- events --------------------------------------------------------------------------------------------

fn event_value(sh: &mut Shell, ident: &Rc<str>, sender: Value, args: Value, list: Vec<Value>, data: Value) -> (i32, Value) {
    let m = manager(sh);
    let id = m.next_event.get() + 1;
    m.next_event.set(id);
    let v = obj("System.Management.Automation.PSEventArgs", [
        ("ComputerName", Value::Null),
        ("RunspaceId", Value::Guid(crate::runspace::current().guid)),
        ("EventIdentifier", Value::Int(id)),
        ("Sender", sender),
        ("SourceEventArgs", args),
        ("SourceArgs", Value::array(list)),
        ("SourceIdentifier", Value::Str(ident.clone())),
        ("TimeGenerated", Value::Date(DateTime::now())),
        ("MessageData", data),
    ]);
    (id, v)
}

/// Puts an event into the queue, or in line for the actions that want it.
fn fire(sh: &mut Shell, id: i32, ident: &Rc<str>, e: Value) {
    let m = manager(sh);
    let action = m.subs.borrow().iter().any(|s| s.action.is_some() && s.ident.eq_ignore_ascii_case(ident));
    if action {
        m.pending.borrow_mut().push_back((id, ident.clone(), e));
        return;
    }
    count(sh, ident);
    m.events.borrow_mut().push((id, ident.clone(), e));
    m.queue.wake.notify_all();
}

/// Ends subscriptions that have seen all the events they wanted.
fn count(sh: &mut Shell, ident: &str) {
    let l: Vec<Rc<Sub>> = manager(sh).subs.borrow().iter().filter(|s| s.left.get() > 0 && s.ident.eq_ignore_ascii_case(ident)).cloned().collect();
    for s in l {
        s.left.set(s.left.get() - 1);
        if s.left.get() == 0 {
            detach(sh, &s);
        }
    }
}

/// Runs the actions of events in line.
fn run_actions(sh: &mut Shell) -> R<()> {
    let m = manager(sh);
    if m.busy.get() {
        return Ok(());
    }
    loop {
        let Some((id, ident, e)) = m.pending.borrow_mut().pop_front() else { return Ok(()) };
        let subs: Vec<Rc<Sub>> = m.subs.borrow().iter().filter(|s| s.action.is_some() && s.ident.eq_ignore_ascii_case(&ident)).cloned().collect();
        if subs.is_empty() {
            // The action is gone, so the event is kept like any other.
            m.events.borrow_mut().push((id, ident, e));
            continue;
        }
        m.busy.set(true);
        update(sh);
        let r = subs.iter().try_for_each(|s| act(sh, s, &e));
        m.busy.set(false);
        count(sh, &ident);
        update(sh);
        r?;
    }
}

fn act(sh: &mut Shell, s: &Rc<Sub>, e: &Value) -> R<()> {
    let (Some(a), Some(shared)) = (&s.action, &s.shared) else { return Ok(()) };
    let (sender, args, list) = (sh.get_member(e, "Sender")?, sh.get_member(e, "SourceEventArgs")?, sh.get_member(e, "SourceArgs")?);
    let list = if s.delegate { vec![sender.clone(), args.clone()] } else { list.to_vec() };
    if let Some(b) = &*a.bound.borrow() {
        for (n, v) in [("Event", e.clone()), ("EventSubscriber", sub_value(s)), ("Sender", sender), ("EventArgs", args)] {
            b.put(rsh_core::sym::intern(n), v);
        }
    }
    let list = list.into_iter().map(Arg::Pos).collect();
    let streams = sh.streams.clone();
    let errors = sh.errors.items.borrow().clone();
    let r = if s.delegate {
        let mut out = rsh_core::format::HostSink::new(sh);
        let r = sh.invoke_block(a, list, None, &mut out);
        out.finish(sh).and(r)
    } else {
        capture(sh, shared, true);
        sh.invoke_block(a, list, None, &mut Out(shared.clone()))
    };
    sh.streams = streams;
    if !s.delegate {
        // They belong to the job until it is received.
        *sh.errors.items.borrow_mut() = errors;
    }
    match r {
        Err(Flow::Throw(x)) => {
            if s.delegate {
                sh.report_error(&x);
            } else {
                let w = WError::pack(sh, &x);
                shared.push(2, Wire::Error(Box::new(w)));
                shared.set(JobState::Failed);
            }
        }
        Err(Flow::Return | Flow::Break(_) | Flow::Continue(_) | Flow::StopPipeline(_)) | Ok(()) => {
            if shared.state() == JobState::NotStarted {
                shared.set(JobState::Running);
            }
        }
        Err(x) => return Err(x),
    }
    Ok(())
}

/// Takes the notes of other threads and handles them.
pub fn pump(sh: &mut Shell) -> R<()> {
    let m = manager(sh);
    loop {
        let Some((id, n)) = m.queue.notes.lock().unwrap().pop_front() else { break };
        let Some(s) = m.subs.borrow().iter().find(|s| s.id == id).cloned() else { continue };
        let args = match n {
            Note::Elapsed(t) => obj("System.Timers.ElapsedEventArgs", [("SignalTime", Value::Date(DateTime::local(t)))]),
            Note::File(kind, full, name, old) => {
                let kind = enum_value("System.IO.WatcherChangeTypes", kind);
                match old {
                    Some((of, on)) => obj("System.IO.RenamedEventArgs", [("OldFullPath", Value::string(of)), ("OldName", Value::string(on)), ("ChangeType", kind), ("FullPath", Value::string(full)), ("Name", Value::string(name))]),
                    None => obj("System.IO.FileSystemEventArgs", [("ChangeType", kind), ("FullPath", Value::string(full)), ("Name", Value::string(name))]),
                }
            }
            Note::Error(t) => obj("System.IO.ErrorEventArgs", [("Message", Value::string(t))]),
            Note::Disposed => obj("System.EventArgs", []),
        };
        raise(sh, &s, args);
    }
    // Sources without a thread are asked now and then.
    if m.asked.get().is_some_and(|t| t.elapsed() < Duration::from_millis(5)) {
        return run_actions(sh);
    }
    let ask: Vec<Rc<Sub>> = m.subs.borrow().iter().filter(|s| !s.event.is_empty() && source_of(&s.source).is_none()).cloned().collect();
    for s in ask {
        let now = state_of(sh, &s.source);
        let old = s.seen.replace(now.clone());
        let (Some(now), Some(old)) = (now, old) else { continue };
        if now == old {
            continue;
        }
        let get = |sh: &mut Shell, n: &str| sh.try_member(&s.source, n).map(|v| v.unwrap_or(Value::Null));
        let args = match s.event {
            "Exited" => obj("System.EventArgs", []),
            "InvocationStateChanged" => obj("System.Management.Automation.PSInvocationStateChangedEventArgs", [("InvocationStateInfo", get(sh, "InvocationStateInfo")?)]),
            _ if s.source.as_native::<Job>().is_some() => {
                let before = obj("System.Management.Automation.JobStateInfo", [("State", enum_value("System.Management.Automation.JobState", &old)), ("Reason", Value::Null), ("ToString", Value::string(old))]);
                obj("System.Management.Automation.JobStateEventArgs", [("JobStateInfo", get(sh, "JobStateInfo")?), ("PreviousJobStateInfo", before)])
            }
            _ if s.source.type_name().ends_with("Pool") => obj("System.Management.Automation.Runspaces.RunspacePoolStateChangedEventArgs", [("RunspacePoolStateInfo", get(sh, "RunspacePoolStateInfo")?)]),
            _ => obj("System.Management.Automation.Runspaces.RunspaceStateEventArgs", [("RunspaceStateInfo", get(sh, "RunspaceStateInfo")?)]),
        };
        raise(sh, &s, args);
    }
    m.asked.set(Some(Instant::now()));
    run_actions(sh)
}

fn raise(sh: &mut Shell, s: &Rc<Sub>, args: Value) {
    let list = vec![s.source.clone(), args.clone()];
    let (id, e) = event_value(sh, &s.ident, s.source.clone(), args, list, s.data.clone());
    fire(sh, id, &s.ident, e);
}

/// Raises an event of the engine such as `PowerShell.Exiting`.
fn engine_event(sh: &mut Shell, ident: &str) -> R<()> {
    let ident: Rc<str> = ident.into();
    if !manager(sh).subs.borrow().iter().any(|s| s.ident.eq_ignore_ascii_case(&ident)) {
        return Ok(());
    }
    let (id, e) = event_value(sh, &ident, Value::Null, Value::Null, vec![], Value::Null);
    fire(sh, id, &ident, e);
    run_actions(sh)
}

/// The session ends: runs the actions of `PowerShell.Exiting`.
pub fn exiting(sh: &mut Shell) -> R<()> {
    engine_event(sh, "PowerShell.Exiting")
}

/// The prompt waits for a key: handles waiting events and `PowerShell.OnIdle`.
pub fn idle(sh: &mut Shell) -> R<()> {
    pump(sh)?;
    engine_event(sh, "PowerShell.OnIdle")
}

fn new_event(cx: &mut Cx) -> R<()> {
    let ident = cx.str("SourceIdentifier").unwrap_or_default();
    let (sender, list, data) = (cx.args.val("Sender"), cx.args.vec("EventArguments"), cx.args.val("MessageData"));
    let (id, e) = event_value(cx.sh, &ident, sender, Value::Null, list, data);
    fire(cx.sh, id, &ident, e.clone());
    update(cx.sh);
    cx.write(e)
}

/// Queued events by id or name; unknown ones are errors.
fn chosen(cx: &mut Cx, id: Option<i64>, name: Option<Rc<str>>) -> R<Vec<(i32, Rc<str>, Value)>> {
    pump(cx.sh)?;
    let l = manager(cx.sh).events.borrow().clone();
    if let Some(id) = id {
        let l: Vec<_> = l.into_iter().filter(|e| e.0 as i64 == id).collect();
        if l.is_empty() {
            cx.err("System.ArgumentException", format!("Event with identifier '{id}' does not exist."), "INVALID_EVENT_IDENTIFIER", "InvalidArgument", Value::Null)?;
        }
        return Ok(l);
    }
    let Some(n) = name else { return Ok(l) };
    let w = Wildcard::new(&n, true);
    let l: Vec<_> = l.into_iter().filter(|e| w.is_match(&e.1)).collect();
    if l.is_empty() && !Wildcard::has_wildcards(&n) {
        cx.err("System.ArgumentException", format!("Event with source identifier '{n}' does not exist."), "INVALID_SOURCE_IDENTIFIER", "InvalidArgument", Value::Null)?;
    }
    Ok(l)
}

fn get_event(cx: &mut Cx) -> R<()> {
    let (id, name) = (cx.int("EventIdentifier"), cx.str("SourceIdentifier"));
    chosen(cx, id, name)?.into_iter().try_for_each(|e| cx.write(e.2))
}

fn remove_event(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let mut want: Vec<(Option<i64>, Option<Rc<str>>)> = Vec::new();
    if items.is_empty() {
        want.push((cx.int("EventIdentifier"), cx.str("SourceIdentifier")));
    }
    for v in &items {
        let id = cx.sh.try_member(v, "EventIdentifier")?.and_then(|i| i.as_i64());
        want.push((id.or(v.as_i64()), Some(v.to_str())));
    }
    for (id, name) in want {
        for e in chosen(cx, id, name)? {
            if cx.should_process(&format!("Event '{}'", e.1), "Remove")? {
                manager(cx.sh).events.borrow_mut().retain(|x| x.0 != e.0);
            }
        }
    }
    Ok(())
}

fn wait_event(cx: &mut Cx) -> R<()> {
    let w = cx.str("SourceIdentifier").map(|n| Wildcard::new(&n, true));
    let limit = cx.args.get("Timeout").and_then(|t| t.as_i64()).filter(|t| *t >= 0).map(|t| Duration::from_secs(t as u64));
    let start = Instant::now();
    rsh_core::host::flush();
    let m = manager(cx.sh);
    loop {
        pump(cx.sh)?;
        let hit = m.events.borrow().iter().find(|e| w.as_ref().is_none_or(|w| w.is_match(&e.1))).map(|e| e.2.clone());
        if let Some(e) = hit {
            return cx.write(e);
        }
        cx.sh.check_interrupt()?;
        if limit.is_some_and(|l| start.elapsed() >= l) {
            return Ok(());
        }
        let g = m.queue.notes.lock().unwrap();
        if g.is_empty() {
            drop(m.queue.wake.wait_timeout(g, Duration::from_millis(20)));
        }
    }
}

// ---- objects with events ----------------------------------------------------------------------------------

fn construct(_: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let text = |i: usize| a.get(i).map(|v| v.to_string_lossy()).unwrap_or_default();
    match ty {
        "System.Timers.Timer" => {
            let ms = match a.first() {
                Some(Value::Span(t)) => *t as f64 / 1e4,
                Some(v) => rsh_core::num::to_f64(v).unwrap_or(0.0),
                None => 100.0,
            };
            if ms <= 0.0 {
                return Some(throw("System.Management.Automation.MethodInvocationException", format!("Exception calling \".ctor\" with \"1\" argument(s): \"Invalid value '{ms}' for parameter 'interval'.\""), "ArgumentException", "NotSpecified", Value::Null));
            }
            Some(Ok(Value::native(Timer(Arc::new(TimerData { interval: Mutex::new(ms), again: Mutex::new(true), run: AtomicU64::new(0), on: Mutex::new(false), wake: Condvar::new(), source: Source::default() })))))
        }
        "System.IO.FileSystemWatcher" => {
            let w = Arc::new(WatchData {
                set: Mutex::new(WatchSet { path: String::new(), filter: "*".into(), deep: false, notify: 19, buffer: 8192, on: false }),
                run: AtomicU64::new(0),
                stop: Mutex::new(None),
                source: Source::default(),
            });
            if !a.is_empty() {
                if let Err(e) = w.set_path(&text(0), "path") {
                    return Some(Err(e));
                }
            }
            if a.len() > 1 {
                w.set.lock().unwrap().filter = text(1);
            }
            Some(Ok(Value::native(Watcher(w))))
        }
        _ => None,
    }
}

fn number(v: &Value) -> Option<f64> {
    rsh_core::num::to_f64(v).or_else(|| v.to_string_lossy().trim().parse().ok())
}

/// `add_Name({ … })` and `remove_Name({ … })`.
fn handler(sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
    let find = |e: &str| events_of(me).iter().find(|x| x.eq_ignore_ascii_case(e)).copied();
    if let (Some(event), Some(Value::Block(b))) = (n.strip_prefix("add_").and_then(find), a.first()) {
        let n = New { source: me.clone(), event, ident: None, action: Some(b), data: Value::Null, support: true, forward: false, limit: 0, delegate: true };
        return Some(attach(sh, n).map(|_| Value::Empty));
    }
    if let (Some(event), Some(Value::Block(b))) = (n.strip_prefix("remove_").and_then(find), a.first()) {
        let hit = manager(sh).subs.borrow().iter().find(|s| s.delegate && s.event == event && s.source.same(me) && s.action.as_ref().is_some_and(|x| Rc::ptr_eq(&x.ast, &b.ast))).cloned();
        if let Some(s) = hit {
            detach(sh, &s);
        }
        return Some(Ok(Value::Empty));
    }
    None
}

struct TimerData {
    interval: Mutex<f64>,
    again: Mutex<bool>,
    /// Number of the current start; older threads end.
    run: AtomicU64,
    on: Mutex<bool>,
    wake: Condvar,
    source: Source,
}
struct Timer(Arc<TimerData>);

impl TimerData {
    fn start(self: &Arc<Self>) {
        let mut on = self.on.lock().unwrap();
        *on = true;
        let run = self.run.fetch_add(1, Ordering::AcqRel) + 1;
        self.wake.notify_all();
        drop(on);
        let t = self.clone();
        let _ = std::thread::Builder::new().name("timer".into()).spawn(move || {
            let mut next = Instant::now();
            loop {
                next += Duration::from_secs_f64(*t.interval.lock().unwrap() / 1000.0);
                let mut g = t.on.lock().unwrap();
                loop {
                    if t.run.load(Ordering::Acquire) != run {
                        return;
                    }
                    let left = next.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    g = t.wake.wait_timeout(g, left).unwrap().0;
                }
                let again = *t.again.lock().unwrap();
                if !again {
                    *g = false;
                }
                drop(g);
                t.source.raise("Elapsed", Note::Elapsed(DateTime::now().ticks));
                if !again {
                    return;
                }
            }
        });
    }
    fn stop(&self) {
        *self.on.lock().unwrap() = false;
        self.run.fetch_add(1, Ordering::AcqRel);
        self.wake.notify_all();
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        // A timer nobody can reach any more has no listeners either.
        self.0.stop();
    }
}

impl NativeObj for Timer {
    fn type_name(&self) -> Rc<str> {
        "System.Timers.Timer".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        ["System.Timers.Timer", "System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"].map(Rc::from).to_vec()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["AutoReset", "Enabled", "Interval", "Site", "SynchronizingObject", "Container"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["BeginInit", "Close", "Dispose", "EndInit", "Start", "Stop"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "autoreset" => Value::Bool(*self.0.again.lock().unwrap()),
            "enabled" => Value::Bool(*self.0.on.lock().unwrap()),
            "interval" => Value::Double(*self.0.interval.lock().unwrap()),
            "site" | "synchronizingobject" | "container" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "autoreset" => {
                *self.0.again.lock().unwrap() = v.truthy();
                Ok(())
            }
            "enabled" => {
                let on = *self.0.on.lock().unwrap();
                if v.truthy() && !on {
                    self.0.start();
                } else if !v.truthy() {
                    self.0.stop();
                }
                Ok(())
            }
            "interval" => {
                let Some(ms) = number(v) else {
                    let t = v.to_string_lossy();
                    return Some(throw("System.Management.Automation.SetValueInvocationException", format!("Exception setting \"Interval\": \"Cannot convert value \"{t}\" to type \"System.Double\". Error: \"The input string '{t}' was not in a correct format.\"\""), "ExceptionWhenSetting", "NotSpecified", Value::Null));
                };
                if ms <= 0.0 {
                    return Some(throw("System.Management.Automation.SetValueInvocationException", format!("Exception setting \"Interval\": \"'{ms}' is not a valid value for 'Interval'. 'Interval' must be greater than 0.\""), "ExceptionWhenSetting", "NotSpecified", Value::Null));
                }
                *self.0.interval.lock().unwrap() = ms;
                if *self.0.on.lock().unwrap() {
                    self.0.start();
                }
                Ok(())
            }
            "site" | "synchronizingobject" => Ok(()),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        match l.as_str() {
            "start" => {
                if !*self.0.on.lock().unwrap() {
                    self.0.start();
                }
            }
            "stop" => self.0.stop(),
            "close" | "dispose" => {
                self.0.stop();
                self.0.source.raise("Disposed", Note::Disposed);
            }
            "begininit" | "endinit" => {}
            _ => return handler(sh, me, &l, a),
        }
        Some(Ok(Value::Empty))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone)]
struct WatchSet {
    path: String,
    filter: String,
    deep: bool,
    /// `NotifyFilters` as a number, the same bits Windows uses.
    notify: i64,
    buffer: usize,
    on: bool,
}

struct WatchData {
    set: Mutex<WatchSet>,
    run: AtomicU64,
    /// Handle of the event that ends the thread.
    stop: Mutex<Option<usize>>,
    source: Source,
}
struct Watcher(Arc<WatchData>);

impl WatchData {
    fn set_path(&self, p: &str, arg: &str) -> R<()> {
        if !std::path::Path::new(p).is_dir() {
            return throw("System.ArgumentException", format!("The directory name '{p}' does not exist. (Parameter '{arg}')"), "ArgumentException", "NotSpecified", Value::Null);
        }
        self.set.lock().unwrap().path = p.to_string();
        Ok(())
    }

    fn start(self: &Arc<Self>) -> std::io::Result<()> {
        self.halt();
        let set = self.set.lock().unwrap().clone();
        let full = std::path::absolute(&set.path)?.to_string_lossy().into_owned();
        watch::spawn(self.clone(), full, set)?;
        self.set.lock().unwrap().on = true;
        Ok(())
    }
    fn halt(&self) {
        self.run.fetch_add(1, Ordering::AcqRel);
        self.set.lock().unwrap().on = false;
        if let Some(h) = self.stop.lock().unwrap().take() {
            watch::signal(h);
        }
    }

    /// Reports a change if it passes the filter.
    fn report(&self, base: &str, set: &WatchSet, kind: &'static str, name: String, old: Option<String>) {
        let w = Wildcard::new(if set.filter.is_empty() || set.filter == "*.*" { "*" } else { &set.filter }, true);
        let fits = |n: &str| w.is_match(n.rsplit(['\\', '/']).next().unwrap_or(n));
        if !fits(&name) && !old.as_deref().is_some_and(fits) {
            return;
        }
        let full = |n: &str| std::path::Path::new(base).join(n).to_string_lossy().into_owned();
        let old = old.map(|o| (full(&o), o));
        self.source.raise(kind, Note::File(kind, full(&name), name, old));
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.halt();
    }
}

impl NativeObj for Watcher {
    fn type_name(&self) -> Rc<str> {
        "System.IO.FileSystemWatcher".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        ["System.IO.FileSystemWatcher", "System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"].map(Rc::from).to_vec()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["NotifyFilter", "Filters", "EnableRaisingEvents", "Filter", "IncludeSubdirectories", "InternalBufferSize", "Path", "Site", "SynchronizingObject", "Container"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["BeginInit", "Dispose", "EndInit", "WaitForChanged"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let s = self.0.set.lock().unwrap();
        Some(match n.to_ascii_lowercase().as_str() {
            "path" => Value::str(&s.path),
            "filter" => Value::str(&s.filter),
            "filters" => Value::array(vec![Value::str(&s.filter)]),
            "enableraisingevents" => Value::Bool(s.on),
            "includesubdirectories" => Value::Bool(s.deep),
            "internalbuffersize" => Value::Int(s.buffer as i32),
            "notifyfilter" => rsh_core::types::enum_int("System.IO.NotifyFilters", s.notify),
            "site" | "synchronizingobject" | "container" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let w = &self.0;
        let l = n.to_ascii_lowercase();
        let r = match l.as_str() {
            "path" => w.set_path(&v.to_string_lossy(), "Path"),
            "filter" => {
                w.set.lock().unwrap().filter = if v.to_string_lossy().is_empty() { "*".into() } else { v.to_string_lossy() };
                Ok(())
            }
            "includesubdirectories" => {
                w.set.lock().unwrap().deep = v.truthy();
                Ok(())
            }
            "internalbuffersize" => {
                w.set.lock().unwrap().buffer = number(v).unwrap_or(8192.0).max(4096.0) as usize;
                Ok(())
            }
            "notifyfilter" => {
                let bits = match v {
                    Value::Enum(_, n) => Some(*n),
                    v if v.is_number() => v.as_i64(),
                    v => rsh_core::types::enum_def("System.IO.NotifyFilters").and_then(|d| d.parse(&v.to_string_lossy())),
                };
                match bits {
                    Some(b) => {
                        w.set.lock().unwrap().notify = b;
                        Ok(())
                    }
                    None => throw("System.Management.Automation.SetValueInvocationException", format!("Exception setting \"NotifyFilter\": \"Cannot convert value '{}' to type 'System.IO.NotifyFilters'.\"", v.to_string_lossy()), "ExceptionWhenSetting", "NotSpecified", Value::Null),
                }
            }
            "enableraisingevents" => {
                let on = w.set.lock().unwrap().on;
                match v.truthy() {
                    false => {
                        w.halt();
                        Ok(())
                    }
                    true if on => Ok(()),
                    true => match w.start() {
                        Ok(()) => Ok(()),
                        Err(e) => throw("System.IO.FileNotFoundException", format!("Error reading the {} directory. {e}", w.set.lock().unwrap().path), "ExceptionWhenSetting", "NotSpecified", Value::Null),
                    },
                }
            }
            "site" | "synchronizingobject" => Ok(()),
            _ => return None,
        };
        // A running watcher starts again with the new settings.
        if r.is_ok() && l != "enableraisingevents" && w.set.lock().unwrap().on {
            let _ = w.start();
        }
        Some(r)
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        match l.as_str() {
            "dispose" => {
                self.0.halt();
                self.0.source.raise("Disposed", Note::Disposed);
                Some(Ok(Value::Empty))
            }
            "begininit" | "endinit" => Some(Ok(Value::Empty)),
            "waitforchanged" => Some(self.wait(sh, a)),
            _ => handler(sh, me, &l, a),
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Watcher {
    /// Blocks until something changes: change types and a time limit.
    fn wait(&self, sh: &mut Shell, a: &[Value]) -> R<Value> {
        let q = Arc::new(Queue::default());
        let want = a.first().map(|v| v.to_string_lossy()).unwrap_or_else(|| "All".into());
        let limit = match a.get(1) {
            Some(Value::Span(t)) => Some(Duration::from_nanos((*t).max(0) as u64 * 100)),
            Some(v) => v.as_i64().filter(|n| *n >= 0).map(|n| Duration::from_millis(n as u64)),
            None => None,
        };
        for e in ["Changed", "Created", "Deleted", "Renamed"] {
            if want == "All" || want.split(", ").any(|w| w == e) {
                self.0.source.hooks.lock().unwrap().push((q.clone(), 0, e));
            }
        }
        let was = self.0.set.lock().unwrap().on;
        if !was {
            if let Err(e) = self.0.start() {
                return throw("System.IO.IOException", e.to_string(), "IOException", "NotSpecified", Value::Null);
            }
        }
        let start = Instant::now();
        let r = loop {
            let g = q.notes.lock().unwrap();
            let mut g = q.wake.wait_timeout(g, Duration::from_millis(50)).unwrap().0;
            if let Some((_, Note::File(kind, _, name, old))) = g.pop_front() {
                break Ok((Some(kind), name, old.map(|o| o.1)));
            }
            drop(g);
            if let Err(e) = sh.check_interrupt() {
                break Err(e);
            }
            if limit.is_some_and(|l| start.elapsed() >= l) {
                break Ok((None, String::new(), None));
            }
        };
        self.0.source.hooks.lock().unwrap().retain(|h| !Arc::ptr_eq(&h.0, &q));
        if !was {
            self.0.halt();
        }
        let (kind, name, old) = r?;
        let text = |s: Option<String>| s.filter(|s| !s.is_empty()).map_or(Value::Null, Value::string);
        Ok(obj("System.IO.WaitForChangedResult", [
            ("ChangeType", kind.map_or(Value::Int(0), |k| enum_value("System.IO.WatcherChangeTypes", k))),
            ("Name", text(Some(name))),
            ("OldName", text(old)),
            ("TimedOut", Value::Bool(kind.is_none())),
        ]))
    }
}

#[cfg(windows)]
mod watch {
    use super::{Note, WatchData, WatchSet};
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE};
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    pub fn signal(h: usize) {
        // The thread closes the handle after it has seen the signal.
        unsafe { SetEvent(h as HANDLE) };
    }

    pub fn spawn(w: Arc<WatchData>, full: String, set: WatchSet) -> std::io::Result<()> {
        let wide: Vec<u16> = full.encode_utf16().chain([0]).collect();
        let dir = unsafe { CreateFileW(wide.as_ptr(), FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, std::ptr::null_mut()) };
        if dir == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let (stop, ready) = unsafe { (CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()), CreateEventW(std::ptr::null(), 1, 0, std::ptr::null())) };
        *w.stop.lock().unwrap() = Some(stop as usize);
        let (dir, stop, ready) = (dir as usize, stop as usize, ready as usize);
        // The first request is under way before the caller goes on.
        let (tx, rx) = std::sync::mpsc::channel();
        let r = std::thread::Builder::new().name("watcher".into()).spawn(move || {
            run(&w, &full, &set, dir as HANDLE, stop as HANDLE, ready as HANDLE, tx);
            // `halt` only signals a handle that is still registered.
            let mut g = w.stop.lock().unwrap();
            if *g == Some(stop) {
                *g = None;
            }
            unsafe {
                CloseHandle(dir as HANDLE);
                CloseHandle(ready as HANDLE);
                CloseHandle(stop as HANDLE);
            }
        });
        r?;
        let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
        Ok(())
    }

    fn run(w: &WatchData, base: &str, set: &WatchSet, dir: HANDLE, stop: HANDLE, ready: HANDLE, tx: std::sync::mpsc::Sender<()>) {
        let mut buf = vec![0u32; set.buffer.min(65536) / 4];
        loop {
            let mut o: OVERLAPPED = unsafe { std::mem::zeroed() };
            o.hEvent = ready;
            let mut n = 0u32;
            let size = (buf.len() * 4) as u32;
            let ok = unsafe {
                ResetEvent(ready);
                ReadDirectoryChangesW(dir, buf.as_mut_ptr().cast(), size, set.deep as i32, set.notify as u32, std::ptr::null_mut(), &mut o, None)
            };
            let err = unsafe { GetLastError() };
            let _ = tx.send(());
            if ok == 0 && err != ERROR_IO_PENDING {
                w.source.raise("Error", Note::Error(std::io::Error::from_raw_os_error(err as i32).to_string()));
                return;
            }
            let hs = [stop, ready];
            let r = unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE) };
            if r != WAIT_OBJECT_0 + 1 {
                // The buffer must stay until the request is gone.
                unsafe {
                    CancelIoEx(dir, &o);
                    GetOverlappedResult(dir, &o, &mut n, 1);
                }
                return;
            }
            if unsafe { GetOverlappedResult(dir, &o, &mut n, 0) } == 0 {
                w.source.raise("Error", Note::Error(std::io::Error::last_os_error().to_string()));
                return;
            }
            if n == 0 {
                w.source.raise("Error", Note::Error("Too many changes at once in directory.".into()));
                continue;
            }
            let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), n as usize) };
            changes(w, base, set, bytes);
        }
    }

    /// Records of 12 bytes and a name: offset of the next one, action, length.
    fn changes(w: &WatchData, base: &str, set: &WatchSet, b: &[u8]) {
        let num = |i: usize| b.get(i..i + 4).map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]));
        let (mut i, mut old) = (0, None);
        loop {
            let (next, action, len) = (num(i) as usize, num(i + 4), num(i + 8) as usize);
            let Some(raw) = b.get(i + 12..i + 12 + len) else { return };
            let name = String::from_utf16_lossy(&raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>());
            match action {
                1 => w.report(base, set, "Created", name, None),
                2 => w.report(base, set, "Deleted", name, None),
                3 => w.report(base, set, "Changed", name, None),
                4 => old = Some(name),
                5 => w.report(base, set, "Renamed", name, old.take()),
                _ => {}
            }
            if next == 0 {
                return;
            }
            i += next;
        }
    }
}

#[cfg(not(windows))]
mod watch {
    use super::{WatchData, WatchSet};
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    pub fn signal(_: usize) {}

    type Snapshot = BTreeMap<String, (u64, Option<SystemTime>)>;

    fn scan(base: &Path, rel: &Path, deep: bool, o: &mut Snapshot) {
        for e in std::fs::read_dir(base.join(rel)).into_iter().flatten().flatten() {
            let name = rel.join(e.file_name());
            if let Ok(m) = e.metadata() {
                if deep && m.is_dir() {
                    scan(base, &name, deep, o);
                }
                o.insert(name.to_string_lossy().into_owned(), (m.len(), m.modified().ok()));
            }
        }
    }

    /// Compares the folder with its last state four times a second.
    pub fn spawn(w: Arc<WatchData>, full: String, set: WatchSet) -> std::io::Result<()> {
        std::fs::read_dir(&full)?;
        let run = w.run.load(Ordering::Acquire);
        let mut old = Snapshot::new();
        scan(Path::new(&full), Path::new(""), set.deep, &mut old);
        std::thread::Builder::new().name("watcher".into()).spawn(move || {
            while w.run.load(Ordering::Acquire) == run {
                std::thread::sleep(Duration::from_millis(250));
                let mut new = Snapshot::new();
                scan(Path::new(&full), Path::new(""), set.deep, &mut new);
                for (n, v) in &new {
                    match old.get(n) {
                        None => w.report(&full, &set, "Created", n.clone(), None),
                        Some(o) if o != v => w.report(&full, &set, "Changed", n.clone(), None),
                        _ => {}
                    }
                }
                for n in old.keys().filter(|n| !new.contains_key(*n)) {
                    w.report(&full, &set, "Deleted", n.clone(), None);
                }
                old = new;
            }
        })?;
        Ok(())
    }
}
