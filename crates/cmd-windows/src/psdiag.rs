//! The PSDiagnostics commands: settings of event logs and trace sessions.
//!
//! Logs are read and changed through the event log API. Trace sessions belong
//! to `logman.exe`, the tool of Windows that the original module calls, too.

use crate::cim::arg;
use crate::evt::{ended, Channel, Session};
use crate::wsman::sure;
use rsh_core::error::throw;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;

pub const COMMANDS: &[(&str, CmdletEntry)] = &[
    ("disable-pstrace", CmdletEntry::Proc(|cx| ps_trace(cx, false))),
    ("disable-pswsmancombinedtrace", CmdletEntry::Proc(|cx| logman(cx, &stop_args(COMBINED, true)))),
    ("disable-wsmantrace", CmdletEntry::Proc(|cx| logman(cx, &stop_args(WSMAN, true)))),
    ("enable-pstrace", CmdletEntry::Proc(|cx| ps_trace(cx, true))),
    ("enable-pswsmancombinedtrace", CmdletEntry::Proc(combined_trace)),
    ("enable-wsmantrace", CmdletEntry::Proc(wsman_trace)),
    ("get-logproperties", CmdletEntry::Proc(get_log)),
    ("set-logproperties", CmdletEntry::Proc(set_log)),
    ("start-trace", CmdletEntry::Proc(start_trace)),
    ("stop-trace", CmdletEntry::Proc(stop_trace)),
];

/// Names of the trace sessions.
const COMBINED: &str = "PSTrace";
const WSMAN: &str = "wsmlog";
const DETAILS: &str = "Microsoft.PowerShell.Diagnostics.LogDetails";

/// Providers around WinRM: service, remote shell, IPMI, plug-in host and
/// event forwarding.
const WSMAN_PROVIDERS: [&str; 8] = [
    "04c6e16d-b99f-4a3a-9b3e-b8325bbc781e",
    "c0a36be8-a515-4cfa-b2b6-2676366efff7",
    "f1cab2c0-8beb-4fa2-90e1-8f17e0acdd5d",
    "03992646-3dfe-4477-80e3-85936ace7abb",
    "651d672b-e11f-41b7-add3-c2f6a4023672",
    "d5c6a3e9-fa9c-434e-9653-165b4fc869e4",
    "6e1b64d7-d3be-4651-90fb-3583af89d7f1",
    "6fcdf39a-ef67-483d-a661-76d715c6b008",
];

// ---- event logs -------------------------------------------------------------------

fn open(name: &str) -> R<Channel> {
    Session::open(None, None).and_then(|s| Channel::open(&s, name)).or_else(ended)
}

fn details(name: &str) -> R<Value> {
    let c = open(name)?;
    let get = |n: &str| c.get(n).unwrap_or(Value::Null);
    let mode = get("LogMode").as_i64().unwrap_or(0);
    Ok(obj(
        DETAILS,
        [
            ("Name", Value::str(name)),
            ("Enabled", Value::Bool(get("IsEnabled").truthy())),
            ("Type", Value::str(["Admin", "Operational", "Analytic", "Debug"].get(get("LogType").as_i64().unwrap_or(0) as usize).copied().unwrap_or_default())),
            ("Retention", Value::Bool(mode != 0)),
            ("AutoBackup", Value::Bool(mode == 1)),
            ("MaxLogSize", Value::int(get("MaximumSizeInBytes").as_i64().unwrap_or(0))),
        ],
    ))
}

fn get_log(cx: &mut Cx) -> R<()> {
    for n in arg(cx, "Name").unwrap_or(Value::Null).to_vec() {
        let v = details(&n.to_str())?;
        cx.write(v)?;
    }
    Ok(())
}

/// Settings of a log in the order they are written.
fn changes(kind: &str, enabled: bool, retention: bool, backup: bool, size: i64) -> R<Vec<(&'static str, Value)>> {
    if backup && !retention {
        return throw(
            "System.InvalidOperationException",
            "Operation is not valid due to the current state of the object.",
            "Operation is not valid due to the current state of the object.",
            "OperationStopped",
            Value::Null,
        );
    }
    let mut o = vec![("IsEnabled", Value::Bool(enabled))];
    // Trace logs refuse other changes while they are on.
    if !(enabled && matches!(kind, "Analytic" | "Debug")) {
        o.push(("LogMode", Value::int(if !retention { 0 } else if backup { 1 } else { 2 })));
        o.push(("MaximumSizeInBytes", Value::Long(size)));
    }
    Ok(o)
}

fn write_log(cx: &mut Cx, d: &Value, force: bool) -> R<()> {
    let mut on = |n: &str| cx.sh.get_member(d, n);
    let (name, kind) = (on("Name")?.to_str(), on("Type")?.to_str());
    let (enabled, retention, backup) = (on("Enabled")?.truthy(), on("Retention")?.truthy(), on("AutoBackup")?.truthy());
    let list = changes(&kind, enabled, retention, backup, on("MaxLogSize")?.as_i64().unwrap_or(0))?;
    let c = open(&name)?;
    // Switching a trace log on empties it.
    if enabled && c.direct() && !force && !sure(cx.sh, "Event log", &format!("Enabling the log {name} deletes the events in it.\nDo you want to continue?")) {
        return Ok(());
    }
    for (n, v) in list {
        c.set(n, &v).unwrap_or(Ok(()))?;
    }
    c.call(cx.sh, &Value::Null, "SaveChanges", &[]).unwrap_or(Ok(Value::Null)).map(|_| ())
}

fn set_log(cx: &mut Cx) -> R<()> {
    let (d, force) = (arg(cx, "LogDetails").unwrap_or(Value::Null), cx.args.switch("Force"));
    write_log(cx, &d, force)
}

/// Trace logs of PowerShell 7 that differ from the wanted state are switched.
fn ps_trace(cx: &mut Cx, on: bool) -> R<()> {
    let force = !on || cx.args.switch("Force");
    let logs: &[&str] = if cx.args.switch("AnalyticOnly") { &["PowerShellCore/Analytic"] } else { &["PowerShellCore/Analytic", "PowerShellCore/Debug"] };
    for l in logs {
        let d = details(l)?;
        if cx.sh.get_member(&d, "Enabled")?.truthy() != on {
            cx.sh.set_member(&d, "Enabled", Value::Bool(on))?;
            write_log(cx, &d, force)?;
        }
    }
    Ok(())
}

// ---- trace sessions ----------------------------------------------------------------

#[derive(Default)]
struct Trace {
    session: String,
    file: Option<String>,
    providers: Option<String>,
    live: bool,
    format: Option<String>,
    /// Smallest and largest number of buffers.
    buffers: (i64, i64),
    buffer_kb: i64,
    max_mb: i64,
}

fn start_args(t: &Trace) -> Vec<String> {
    let mut o = vec!["start".to_string(), t.session.clone()];
    if t.live {
        o.push("-ets".into());
    }
    let mut add = |k: &str, v: &[String]| {
        o.push(k.into());
        o.extend_from_slice(v);
    };
    for (k, v) in [("-o", &t.file), ("-pf", &t.providers), ("-f", &t.format)] {
        if let Some(v) = v {
            add(k, &[v.clone()]);
        }
    }
    if t.buffers != (0, 256) {
        add("-nb", &[t.buffers.0.to_string(), t.buffers.1.to_string()]);
    }
    for (k, v) in [("-bs", t.buffer_kb), ("-max", t.max_mb)] {
        if v != 0 {
            add(k, &[v.to_string()]);
        }
    }
    o
}
fn stop_args(session: &str, live: bool) -> [Vec<String>; 2] {
    // The first call writes what is still in the buffers.
    ["update", "stop"].map(|a| [a, session].into_iter().chain(live.then_some("-ets")).map(String::from).collect())
}

fn system_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join("System32")
}

/// Runs `logman.exe` and passes on its messages.
fn logman(cx: &mut Cx, calls: &[Vec<String>]) -> R<()> {
    let exe = system_dir().join("logman.exe");
    for a in calls {
        let r = std::process::Command::new(&exe).args(a).stdin(std::process::Stdio::null()).output();
        let r = rsh_core::error::io(r, &exe.to_string_lossy())?;
        for l in rsh_core::encoding::decode_native(&r.stdout).lines() {
            cx.write(Value::str(l))?;
        }
        cx.sh.global.put(cx.sh.syms.lastexit, Value::Int(r.status.code().unwrap_or(-1)));
    }
    Ok(())
}

fn start_trace(cx: &mut Cx) -> R<()> {
    let text = |n: &str| arg(cx, n).map(|v| v.to_str().to_string()).filter(|s| !s.is_empty());
    let int = |n: &str, d: i64| arg(cx, n).and_then(|v| v.as_i64()).unwrap_or(d);
    let t = Trace {
        session: text("SessionName").unwrap_or_default(),
        file: text("OutputFilePath"),
        providers: text("ProviderFilePath"),
        live: cx.args.switch("ETS"),
        format: text("Format"),
        buffers: (int("MinBuffers", 0), int("MaxBuffers", 256)),
        buffer_kb: int("BufferSizeInKB", 0),
        max_mb: int("MaxLogFileSizeInMB", 0),
    };
    logman(cx, &[start_args(&t)])
}

fn stop_trace(cx: &mut Cx) -> R<()> {
    let name = arg(cx, "SessionName").unwrap_or(Value::Null).to_str();
    let live = cx.args.switch("ETS");
    logman(cx, &stop_args(&name, live))
}

/// Starts a session with a provider list that is needed only for the start.
fn with_providers(cx: &mut Cx, lines: &[String], mut t: Trace) -> R<()> {
    let p = std::env::temp_dir().join(format!("rustyshell-{}-{}.txt", t.session, std::process::id()));
    let shown = p.to_string_lossy().to_string();
    rsh_core::error::io(std::fs::write(&p, lines.join("\r\n") + "\r\n"), &shown)?;
    t.providers = Some(shown);
    let r = logman(cx, &[start_args(&t)]);
    let _ = std::fs::remove_file(&p);
    r
}

fn wsman_trace(cx: &mut Cx) -> R<()> {
    let lines = WSMAN_PROVIDERS.map(|g| format!("{{{g}}} 0xffffffff 0xff"));
    let file = system_dir().join("wsmtraces.log").to_string_lossy().to_string();
    let t = Trace { session: WSMAN.into(), file: Some(file), live: true, format: Some("bincirc".into()), buffers: (16, 256), buffer_kb: 64, max_mb: 256, ..Trace::default() };
    with_providers(cx, &lines, t)
}

fn combined_trace(cx: &mut Cx) -> R<()> {
    let keep = cx.args.switch("DoNotOverwriteExistingTrace");
    let home = cx.sh.get_var("PSHOME").unwrap_or(Value::Null).to_str().to_string();
    let dir = std::path::Path::new(&home).join("Traces");
    rsh_core::error::io(std::fs::create_dir_all(&dir), &dir.to_string_lossy())?;
    let stamp = rsh_core::datetime::DateTime::now().ticks;
    let file = dir.join(if keep { format!("PSTrace_{stamp:x}.etl") } else { "PSTrace.etl".into() });
    if !keep && file.is_file() {
        rsh_core::error::io(std::fs::remove_file(&file), &file.to_string_lossy())?;
    }
    let lines = ["PowerShellCore 0 5".to_string(), "Microsoft-Windows-WinRM 0 5".to_string()];
    with_providers(cx, &lines, Trace { session: COMBINED.into(), file: Some(file.to_string_lossy().into()), live: true, buffers: (0, 256), ..Trace::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_arguments() {
        let t = Trace { session: "s".into(), file: Some("C:\\a b.etl".into()), live: true, format: Some("bincirc".into()), buffers: (16, 256), buffer_kb: 64, max_mb: 5, ..Trace::default() };
        assert_eq!(start_args(&t), ["start", "s", "-ets", "-o", "C:\\a b.etl", "-f", "bincirc", "-nb", "16", "256", "-bs", "64", "-max", "5"]);
        assert_eq!(start_args(&Trace { session: "s".into(), buffers: (0, 256), ..Trace::default() }), ["start", "s"]);
        assert_eq!(stop_args("s", true), [["update", "s", "-ets"], ["stop", "s", "-ets"]]);
        assert_eq!(stop_args("s", false), [["update", "s"], ["stop", "s"]]);
    }

    #[test]
    fn log_changes() {
        let names = |r: R<Vec<(&'static str, Value)>>| r.ok().map(|l| l.into_iter().map(|c| c.0).collect::<Vec<_>>());
        assert_eq!(names(changes("Analytic", true, false, false, 1)), Some(vec!["IsEnabled"]));
        assert_eq!(names(changes("Operational", true, true, true, 1)), Some(vec!["IsEnabled", "LogMode", "MaximumSizeInBytes"]));
        assert_eq!(names(changes("Operational", true, false, true, 1)), None);
    }
}
