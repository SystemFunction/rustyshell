//! `Get-`, `Start-`, `Stop-`, `Wait-` and `Debug-Process`.

use crate::common::*;
use crate::launch::*;
use crate::proc::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::format::{cell, col, list_lines, rcol, scaled, Get, ViewDef, ViewKind};
use rsh_core::pipeline::{Cmdlet, CommandRef, Cx};
use rsh_core::provider::filesystem::os_text;
use rsh_core::text::Wildcard;
use rsh_core::value::*;

use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::rc::Rc;
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_SUSPENDED};

pub use crate::launch::shell_open;

/// Processes chosen by `-Name`, `-Id` or `-InputObject`, sorted by name.
fn select(cx: &mut Cx, users: bool) -> R<Vec<Value>> {
    if cx.args.has("InputObject") {
        let (good, bad): (Vec<_>, Vec<_>) = cx.args.vec("InputObject").into_iter().partition(|v| as_proc(v).is_some());
        for v in bad {
            cx.error(rsh_core::binder::input_error(&v))?;
        }
        return Ok(good);
    }
    let all = snapshot();
    let mut hits: Vec<Rc<Snap>> = Vec::new();
    if cx.args.has("Id") {
        for v in cx.args.vec("Id") {
            let id = v.as_i64().unwrap_or(-1);
            match all.iter().find(|s| s.id as i64 == id) {
                Some(s) => hits.push(s.clone()),
                None => cx.err("Microsoft.PowerShell.Commands.ProcessCommandException", format!("Cannot find a process with the process identifier {id}."), "NoProcessFoundForGivenId", "ObjectNotFound", Value::Int(id as i32))?,
            }
        }
    } else if cx.args.has("Name") {
        for n in cx.args.strs("Name") {
            let glob = Wildcard::has_wildcards(&n);
            let w = Wildcard::new(&n, true);
            let old = hits.len();
            hits.extend(all.iter().filter(|s| if glob { w.is_match(&s.name) } else { eq_ci(&s.name, &n) }).cloned());
            if hits.len() == old && !glob {
                // A number as name usually means an id.
                let msg = match n.parse::<i64>() {
                    Ok(_) => format!("Cannot find a process with the name \"{n}\". Try running with -Id to search by Id of processes."),
                    Err(_) => format!("Cannot find a process with the name \"{n}\". Verify the process name and call the cmdlet again."),
                };
                let id = if n.parse::<i64>().is_ok() { "RecommendIdTagForGivenName" } else { "NoProcessFoundForGivenName" };
                cx.err("Microsoft.PowerShell.Commands.ProcessCommandException", msg, id, "ObjectNotFound", Value::Str(n))?;
            }
        }
    } else {
        hits = all;
    }
    hits.sort_by_cached_key(|s| (s.name.to_lowercase(), s.id));
    hits.dedup_by_key(|s| s.id);
    Ok(hits
        .into_iter()
        .map(|s| {
            let user = users.then(|| as_proc(&Proc::from_snap(s.clone(), None)).and_then(|p| p.owner()).unwrap_or_default());
            Proc::from_snap(s, user)
        })
        .collect())
}

pub fn get_process(cx: &mut Cx) -> R<()> {
    let (modules, versions) = (cx.switch("Module"), cx.switch("FileVersionInfo"));
    let users = cx.switch("IncludeUserName");
    let mut found = select(cx, users)?;
    if users && cx.args.has("InputObject") {
        found = found.into_iter().map(|v| as_proc(&v).and_then(|p| Some(Proc::from_snap(snap_of(p.id())?, Some(p.owner().unwrap_or_default())))).unwrap_or(v)).collect();
    }
    for v in found {
        let Some(p) = as_proc(&v) else { continue };
        let name = p.name();
        if modules {
            match p.modules() {
                Ok(list) => {
                    for m in list {
                        let m = if versions { cx.sh.get_member(&m, "FileVersionInfo")? } else { m };
                        cx.write(m)?;
                    }
                }
                Err(_) if versions => cx.error(proc_error(&v, format!("Cannot enumerate the modules and the file version information of the \"{name}\" process."), "CouldNotEnumerateModuleFileVer", "PermissionDenied"))?,
                Err(_) => cx.error(proc_error(&v, format!("Cannot enumerate the modules of the \"{name}\" process."), "CouldNotEnumerateModules", "PermissionDenied"))?,
            }
        } else if versions {
            match p.image() {
                Some(f) => cx.write(rsh_core::dotnet::io::version_info(Path::new(&f)))?,
                None => cx.error(proc_error(&v, format!("Cannot enumerate the file version information of the \"{name}\" process."), "CouldNotEnumerateFileVer", "PermissionDenied"))?,
            }
        } else {
            cx.write(v)?;
        }
    }
    Ok(())
}

// ---- Stop-Process ------------------------------------------------------------------------------

#[derive(Default)]
pub struct StopProcess {
    /// The shell itself was among the processes; it goes last.
    me: bool,
    yes: Option<bool>,
}

pub fn stop_process() -> Box<dyn Cmdlet> {
    Box::<StopProcess>::default()
}

impl Cmdlet for StopProcess {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let force = cx.switch("Force");
        for v in select(cx, false)? {
            let Some(p) = as_proc(&v) else { continue };
            let (name, id) = (p.name(), p.id());
            if !cx.should_process(&format!("{name} ({id})"), "Stop-Process")? {
                continue;
            }
            if !p.exited() {
                if id == std::process::id() {
                    self.me = true;
                    continue;
                }
                if !force {
                    let (owner, me) = (p.owner(), my_account());
                    if (owner.is_none() || owner != me) && !should_continue(cx, &format!("Are you sure you want to perform the Stop-Process operation on the following item: {name}({id})?"), &mut self.yes)? {
                        continue;
                    }
                }
                if let Err(e) = p.kill() {
                    cx.error(proc_error(&v, format!("Cannot stop process \"{name} ({id})\" because of the following error: {}", os_text(&e)), "CouldNotStopProcess", "CloseError"))?;
                    continue;
                }
            }
            if cx.switch("PassThru") {
                cx.write(v)?;
            }
        }
        Ok(())
    }
    fn end(&mut self, _: &mut Cx) -> R<()> {
        if self.me {
            rsh_core::host::flush();
            std::process::exit(-1);
        }
        Ok(())
    }
}

// ---- Wait-Process ---------------------------------------------------------------------------------

#[derive(Default)]
pub struct WaitProcess(Vec<Value>);

pub fn wait_process() -> Box<dyn Cmdlet> {
    Box::<WaitProcess>::default()
}

impl Cmdlet for WaitProcess {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        for v in select(cx, false)? {
            let bad = match as_proc(&v).map(|p| p.id()) {
                Some(0) => ("cannot wait on 'System Idle' process", "WaitOnIdleProcess"),
                Some(i) if i == std::process::id() => ("cannot wait on itself", "WaitOnItself"),
                _ => {
                    // Opened now, so that the end is not missed.
                    let _ = as_proc(&v).map(|p| p.handle());
                    self.0.push(v);
                    continue;
                }
            };
            cx.error(proc_error(&v, format!("This command stopped operation because it {}. Specify another process and Run your command again.", bad.0), bad.1, "ObjectNotFound"))?;
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let any = cx.switch("Any");
        let end = cx.int("Timeout").map(|t| std::time::Instant::now() + std::time::Duration::from_secs(t.max(0) as u64));
        let running = |v: &Value| as_proc(v).is_some_and(|p| !p.exited());
        let mut left: Vec<Value> = self.0.iter().filter(|v| running(v)).cloned().collect();
        let total = self.0.len();
        while !left.is_empty() && !(any && left.len() < total) {
            if end.is_some_and(|e| std::time::Instant::now() >= e) {
                for v in &left {
                    let (n, i) = as_proc(v).map_or(("".into(), 0), |p| (p.name(), p.id()));
                    cx.err("System.TimeoutException", format!("This command stopped operation because process \"{n} ({i})\" is not stopped in the specified time-out."), "ProcessNotTerminated", "CloseError", v.clone())?;
                }
                break;
            }
            let step = end.map_or(50, |e| e.saturating_duration_since(std::time::Instant::now()).as_millis().clamp(1, 50) as u64);
            match (left.len(), as_proc(&left[0]).and_then(|p| p.handle().ok())) {
                // One process can be waited for directly.
                (1, Some(h)) => {
                    wait(cx.sh, &h, Some(step))?;
                }
                _ => cx.sh.sleep(step.min(10))?,
            }
            left.retain(running);
        }
        if cx.switch("PassThru") {
            for v in std::mem::take(&mut self.0) {
                cx.write(v)?;
            }
        }
        Ok(())
    }
}

// ---- Debug-Process ----------------------------------------------------------------------------------

pub fn debug_process(cx: &mut Cx) -> R<()> {
    for v in select(cx, false)? {
        let Some(p) = as_proc(&v) else { continue };
        let (name, id) = (p.name(), p.id());
        if !cx.should_process(&format!("{name} ({id})"), "Debug-Process")? {
            continue;
        }
        if id == 0 {
            cx.error(proc_error(&v, format!("This command cannot be run because the debugger cannot be attached to the process \"{name} ({id})\". Specify another process and Run your command."), "NoDebuggerFound", "ObjectNotFound"))?;
            continue;
        }
        // The debugger is registered as `tool.exe -p %ld -e %ld`. The second
        // number belongs to a crash and does not exist here.
        let r = match debugger() {
            None => Err("The path specified does not exist.".to_string()),
            Some(d) => {
                let mut it = d.splitn(2, "%ld");
                let head = it.next().unwrap_or_default().to_string();
                let line = if it.next().is_some() { format!("{head}{id}") } else { format!("{head} -p {id}") };
                let (file, args) = match line.trim().strip_prefix('"').and_then(|l| l.split_once('"')) {
                    Some((f, a)) => (f.to_string(), a.trim().to_string()),
                    None => line.trim().split_once(' ').map_or((line.clone(), String::new()), |(f, a)| (f.to_string(), a.to_string())),
                };
                create(Launch { file, args, ..Default::default() }).map(|_| ()).map_err(|e| os_text(&e))
            }
        };
        if let Err(e) = r {
            cx.error(proc_error(&v, format!("Cannot debug process \"{name} ({id})\" because of the following error: {e}"), "CouldNotDebugProcess", "InvalidOperation"))?;
        }
    }
    Ok(())
}

// ---- Start-Process ------------------------------------------------------------------------------------

fn invalid(ty: &str, msg: String) -> ErrorRecord {
    ErrorRecord::new(&format!("System.{ty}"), msg, ty.rsplit('.').next().unwrap_or(ty), "InvalidOperation", Value::Null)
}
fn cannot_run<T>(msg: String) -> R<T> {
    throw("System.InvalidOperationException", format!("This command cannot be run due to the error: {msg}"), "InvalidOperationException", "InvalidOperation", Value::Null)
}

pub fn start_process(cx: &mut Cx) -> R<()> {
    let Some(name) = cx.str("FilePath") else { return Ok(()) };
    let no_window = cx.switch("NoNewWindow");
    if no_window && cx.args.has("WindowStyle") {
        return cx.error(invalid("InvalidOperationException", "Parameters \"-NoNewWindow\" and \"-WindowStyle\" cannot be specified at the same time.".into()));
    }
    let file = match cx.sh.find_external(&name) {
        Some(CommandRef::App(p) | CommandRef::Script(p)) => p.to_string(),
        _ => name.to_string(),
    };
    let args = cx.args.strs("ArgumentList").iter().map(|s| s.to_string()).collect::<Vec<_>>().join(" ");
    let dir = match cx.str("WorkingDirectory") {
        Some(d) => {
            let d = cx.sh.resolve_fs_path(&d);
            if !Path::new(&d).is_dir() {
                return cx.error(invalid("IO.DirectoryNotFoundException", "This command cannot be run because either the parameter \"WorkingDirectory\" has a value that is not valid or cannot be used with this command. Give a valid input and Run your command again.".into()));
            }
            d
        }
        None => Some(cx.sh.fs_location().to_string()).filter(|d| Path::new(d).is_dir()).unwrap_or_default(),
    };
    let mut redirect: [Option<String>; 3] = [None, None, None];
    for (i, n) in ["RedirectStandardInput", "RedirectStandardOutput", "RedirectStandardError"].into_iter().enumerate() {
        redirect[i] = cx.str(n).map(|p| cx.sh.resolve_fs_path(&p));
    }
    if redirect[0].as_ref().is_some_and(|p| !Path::new(p).is_file()) {
        let shown = redirect[0].clone().unwrap_or_default();
        return cx.error(invalid("IO.FileNotFoundException", format!("This command cannot be run because either the parameter \"RedirectStandardInput '{shown}'\" has a value that is not valid or cannot be used with this command. Give a valid input and Run your command again.")));
    }
    for (a, b, x, y) in [(0, 1, "RedirectStandardInput", "RedirectStandardOutput"), (0, 2, "RedirectStandardInput", "RedirectStandardError"), (1, 2, "RedirectStandardOutput", "RedirectStandardError")] {
        if let (Some(p), Some(q)) = (&redirect[a], &redirect[b]) {
            if p.eq_ignore_ascii_case(q) {
                return cx.error(invalid("InvalidOperationException", format!("This command cannot be run because \"{x}\" and \"{y}\" are same. Give different inputs and Run your command again.")));
            }
        }
    }
    let show = match cx.args.get("WindowStyle").and_then(|v| v.as_i64()) {
        Some(1) => 0,
        Some(2) => 2,
        Some(3) => 3,
        _ => 1,
    };
    if !cx.should_process(&format!("{file} {}", args.trim()), "Start-Process")? {
        return Ok(());
    }

    let own = ["Credential", "LoadUserProfile", "NoNewWindow", "RedirectStandardError", "RedirectStandardInput", "RedirectStandardOutput", "UseNewEnvironment", "Environment"].iter().any(|n| cx.args.has(n));
    let (tracked, handle): (Option<Tree>, Option<OwnedHandle>);
    let waits = cx.switch("Wait");
    if own {
        let mut l = Launch { file: file.clone(), args: args.clone(), dir: dir.clone(), attach: no_window, flags: CREATE_SUSPENDED, ..Default::default() };
        let cred = cx.args.get("Credential").and_then(|v| v.as_native::<rsh_core::dotnet::text::Credential>()).map(|c| (c.user.to_string(), c.pass.to_string()));
        if let Some((user, pass)) = cred {
            let (d, u) = user.split_once('\\').map_or((".", user.as_str()), |x| if x.0.is_empty() { (".", x.1) } else { x });
            l.login = Some((d.to_string(), u.to_string(), pass));
            l.profile = cx.switch("LoadUserProfile");
        }
        // Another user always gets a window of their own.
        if !no_window || l.login.is_some() {
            l.flags |= CREATE_NEW_CONSOLE;
            l.show = Some(show);
        }
        l.env = environment(cx)?;
        for (i, p) in redirect.iter().enumerate() {
            let Some(p) = p else { continue };
            let f = if i == 0 { std::fs::File::open(p) } else { std::fs::File::create(p) };
            l.std[i] = Some(rsh_core::error::io(f, p)?.into());
        }
        let c = match create(l) {
            Ok(c) => c,
            Err(e) if e.raw_os_error() == Some(0xc1) && cx.args.has("Credential") => {
                return throw("System.InvalidOperationException", format!("This command cannot be run because the input \"{name}\" is not a valid Application.  Give a valid application and run your command again."), "InvalidOperationException", "InvalidOperation", Value::Null)
            }
            Err(e) => return cannot_run(os_text(&e)),
        };
        // The job is set up before the first instruction runs, so no
        // grandchild is missed.
        tracked = if waits { Tree::of(&c.process) } else { None };
        c.resume();
        handle = Some(c.process);
    } else {
        let verb = cx.str("Verb").filter(|v| !v.is_empty());
        handle = match shell_open(&file, &args, &dir, verb.as_deref(), show as i32) {
            Ok(h) => h,
            Err(e) => return cannot_run(start_error(&file, &dir, &e)),
        };
        tracked = handle.as_ref().filter(|_| waits).and_then(Tree::of);
    }
    if !waits && !cx.switch("PassThru") {
        return Ok(());
    }
    let Some(h) = handle else {
        return throw("System.InvalidOperationException", "This command cannot be run completely because the system cannot find all the information required.", "InvalidOperationException", "InvalidOperation", Value::Null);
    };
    let p = Proc::from_handle(h, None);
    if cx.switch("PassThru") {
        cx.write(p.clone())?;
    }
    if waits {
        if let Some(h) = as_proc(&p).and_then(|p| p.handle().ok()) {
            wait(cx.sh, &h, None)?;
        }
        if let Some(t) = tracked {
            t.wait(cx.sh)?;
        }
    }
    Ok(())
}

/// Environment for the child; `None` when it is that of the shell.
fn environment(cx: &mut Cx) -> R<Option<Vec<(String, String)>>> {
    let fresh = cx.switch("UseNewEnvironment");
    let extra = match cx.args.get("Environment") {
        Some(Value::Hash(h)) => h.entries(),
        _ => vec![],
    };
    if !fresh && extra.is_empty() {
        return Ok(None);
    }
    let mut env = if fresh { fresh_env() } else { std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect() };
    for (k, v) in extra {
        let k = cx.sh.to_str(&k)?.to_string();
        let old = env.iter().position(|e| e.0.eq_ignore_ascii_case(&k));
        if let Some(i) = old {
            env.remove(i);
        }
        // `$null` removes a variable.
        if v.is_null() {
            continue;
        }
        let mut t = cx.sh.to_str(&v)?.to_string();
        // Written in capitals, the stored search paths are added.
        if k == "PATH" {
            for p in [r"HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Session Manager\Environment", r"HKEY_CURRENT_USER\Environment"] {
                let v = rsh_core::provider::registry::Key::open(p, false).ok().and_then(|k| k.get("Path")).map(|d| d.value(true));
                t = format!("{t};{}", v.map(|v| v.to_string_lossy()).unwrap_or_default());
            }
        }
        env.push((k, t));
    }
    Ok(Some(env))
}

// ---- views -----------------------------------------------------------------------------------------------

/// Values of a registry key, laid out like `Format-List`.
fn key_values(sh: &mut rsh_core::interp::Shell, v: &Value) -> R<String> {
    let p = sh.get_member(v, "PSPath")?.to_str();
    if p.is_empty() {
        return Ok(String::new());
    }
    let l = sh.locate_path(&p)?;
    let mut items = Vec::new();
    for (n, x) in l.prov.clone().props(sh, &l).unwrap_or_default() {
        items.push((n, cell(sh, &x)?));
    }
    let mut o: Vec<String> = Vec::new();
    list_lines(&items, usize::MAX, &mut |s| o.push(rsh_core::host::strip_ansi(s)));
    let mut o = o.join("\n");
    if let Some((i, _)) = o.char_indices().nth(5000) {
        o.truncate(i);
    }
    Ok(o)
}

pub static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.Win32.RegistryKey"],
        group: Some(("    Hive: ", Get::F(|sh, v| {
            let p = sh.get_member(v, "PSParentPath")?.to_str();
            Ok(p.rsplit_once("::").map_or(p.to_string(), |x| x.1.to_string()))
        }))),
        kind: ViewKind::Table { autosize: false, cols: &[col("Name", 30, Get::P("PSChildName")), col("Property", 0, Get::F(key_values))] },
    },
    ViewDef { types: &["System.Management.Automation.PathInfo"], group: None, kind: ViewKind::Table { autosize: false, cols: &[col("Path", 0, Get::P("Path"))] } },
    ViewDef {
        types: &["System.Diagnostics.Process#IncludeUserName"],
        group: None,
        kind: ViewKind::Table {
            autosize: false,
            cols: &[
                rcol("WS(M)", 10, Get::F(|sh, v| scaled(sh, v, "WorkingSet64", 1048576.0, "N2"))),
                rcol("CPU(s)", 8, Get::F(|sh, v| scaled(sh, v, "CPU", 1.0, "N2"))),
                rcol("Id", 7, Get::P("Id")),
                col("UserName", 30, Get::P("UserName")),
                col("ProcessName", 0, Get::P("ProcessName")),
            ],
        },
    },
    ViewDef {
        types: &["System.Diagnostics.ProcessModule"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[rcol("Size(K)", 10, Get::P("Size")), col("ModuleName", 50, Get::P("ModuleName")), col("FileName", 0, Get::P("FileName"))] },
    },
    ViewDef {
        types: &["System.Diagnostics.FileVersionInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("ProductVersion", 16, Get::P("ProductVersion")), col("FileVersion", 16, Get::P("FileVersion")), col("FileName", 0, Get::P("FileName"))] },
    },
];
