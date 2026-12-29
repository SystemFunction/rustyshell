//! Start-Transcript, Stop-Transcript and Show-Command.

use crate::add;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[("start-transcript", Proc(start)), ("stop-transcript", Proc(stop)), ("show-command", Proc(show_command))]);
}

struct Open {
    path: String,
    file: std::fs::File,
    /// `-IncludeInvocationHeader`
    times: bool,
}

#[derive(Default)]
struct Transcripts(RefCell<Vec<Open>>);

/// Writes to every open transcript.
struct Tee(Rc<Transcripts>);
impl Write for Tee {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        for o in self.0 .0.borrow_mut().iter_mut() {
            o.file.write_all(b)?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

const NL: &str = if cfg!(windows) { "\r\n" } else { "\n" };
const LINE: &str = "**********************";

fn stamp() -> String {
    let d = rsh_core::datetime::DateTime::now();
    format!("{:04}{:02}{:02}{:02}{:02}{:02}", d.year(), d.month(), d.day(), d.hour(), d.minute(), d.second())
}

fn block(lines: &[String]) -> String {
    let mut t = format!("{LINE}{NL}");
    for l in lines {
        t.push_str(l);
        t.push_str(NL);
    }
    t + LINE + NL
}

/// Text above a command typed at the prompt, if a transcript asks for it.
pub fn invocation_header(sh: &mut Shell) -> Option<String> {
    let t = sh.ext.get::<Transcripts>("transcripts");
    let wanted = t.0.borrow().iter().any(|o| o.times);
    wanted.then(|| block(&[format!("Command start time: {}", stamp())]))
}

/// Ends all transcripts, at the end of the session.
pub fn stop_all(sh: &mut Shell) {
    while close(sh).is_some() {}
}

fn close(sh: &mut Shell) -> Option<String> {
    let t = sh.ext.get::<Transcripts>("transcripts");
    let mut o = t.0.borrow_mut().pop()?;
    let _ = o.file.write_all(block(&["PowerShell transcript end".into(), format!("End time: {}", stamp())]).as_bytes());
    if t.0.borrow().is_empty() {
        sh.host.transcript = None;
    }
    Some(o.path)
}

/// A string with the property `Path`.
fn message(text: String, path: &str) -> Value {
    let o = PsObject::custom();
    *o.base.borrow_mut() = Value::string(text);
    *o.types.borrow_mut() = Rc::from([Rc::from("System.String"), Rc::from("System.Object")]);
    o.add("Path", Value::str(path));
    Value::Obj(Rc::new(o))
}

fn cannot<T>(why: impl std::fmt::Display) -> R<T> {
    throw("System.Management.Automation.PSInvalidOperationException", format!("Transcription cannot be started due to the error: {why}"), "CannotStartTranscription", "InvalidOperation", Value::Null)
}

fn default_name() -> String {
    const SET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let id: String = rsh_core::dotnet::new_guid()[8..].iter().map(|b| SET[*b as usize % SET.len()] as char).collect();
    let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "localhost".into());
    format!("PowerShell_transcript.{host}.{id}.{}.txt", stamp())
}

fn start(cx: &mut Cx) -> R<()> {
    let path = if let Some(p) = cx.str("LiteralPath") {
        cx.sh.resolve_fs_path(&p)
    } else if let Some(p) = cx.str("Path") {
        if Wildcard::has_wildcards(&p) {
            let l = cx.sh.expand_path(&p, false, true)?;
            match l.as_slice() {
                [x] => cx.sh.resolve_fs_path(&x.path),
                [] => return cannot(format!("No file matches '{p}'.")),
                _ => return cannot(format!("'{p}' matches more than one file.")),
            }
        } else {
            cx.sh.resolve_fs_path(&p)
        }
    } else if let Some(d) = cx.str("OutputDirectory") {
        Path::new(&cx.sh.resolve_fs_path(&d)).join(default_name()).to_string_lossy().into_owned()
    } else if let Some(v) = cx.sh.get_var("Transcript").filter(|v| !v.is_null()) {
        cx.sh.resolve_fs_path(&v.to_str())
    } else {
        let d = rsh_core::provider::special_folder("MyDocuments").unwrap_or_else(|| cx.sh.fs_location());
        Path::new(&d).join(default_name()).to_string_lossy().into_owned()
    };
    let file = Path::new(&path);
    if file.is_dir() {
        return cannot(format!("File path {path} resolves to a directory."));
    }
    let (append, force) = (cx.switch("Append"), cx.switch("Force"));
    if !cx.should_process(&path, "Start-Transcript")? {
        return Ok(());
    }
    if file.exists() {
        if cx.switch("NoClobber") && !append {
            return throw("System.UnauthorizedAccessException", format!("File {path} already exists and NoClobber was specified."), "NoClobber", "ResourceExists", Value::string(path));
        }
        let mut p = rsh_core::error::io(std::fs::metadata(file), &path)?.permissions();
        if p.readonly() {
            if !force {
                return throw("System.UnauthorizedAccessException", format!("The file {path} is read-only. Use -Force to clear the attribute and write to it."), "FileReadOnly", "InvalidArgument", Value::string(path));
            }
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            let _ = std::fs::set_permissions(file, p);
        }
    }
    let t = cx.sh.ext.get::<Transcripts>("transcripts");
    if t.0.borrow().iter().any(|o| o.path.eq_ignore_ascii_case(&path)) {
        return cannot(format!("The file '{path}' already receives a transcript."));
    }
    if let Some(d) = file.parent() {
        if let Err(e) = std::fs::create_dir_all(d) {
            return cannot(e);
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true);
    if append { o.append(true) } else { o.write(true).truncate(true) };
    let mut f = match o.open(file) {
        Ok(f) => f,
        Err(e) => return cannot(e),
    };
    let head = header(cx.sh, cx.switch("UseMinimalHeader"))?;
    if let Err(e) = f.write_all(head.as_bytes()) {
        return cannot(e);
    }
    t.0.borrow_mut().push(Open { path: path.clone(), file: f, times: cx.switch("IncludeInvocationHeader") });
    cx.sh.host.transcript = Some(Box::new(Tee(t)));
    cx.write(message(format!("Transcript started, output file is {path}"), &path))
}

fn header(sh: &mut Shell, minimal: bool) -> R<String> {
    let mut l = vec!["PowerShell transcript start".to_string(), format!("Start time: {}", stamp())];
    if !minimal {
        let var = |n: &str| std::env::var(n).unwrap_or_default();
        let user = if var("USERNAME").is_empty() { var("USER") } else { format!("{}\\{}", var("USERDOMAIN"), var("USERNAME")) };
        let os = crate::typedata::block_of(sh, "[Environment]::OSVersion.VersionString").and_then(|b| sh.block_output(&b, None, &[])).ok().and_then(|v| v.first().map(|v| v.to_str())).unwrap_or_default();
        l.push(format!("Username: {user}"));
        l.push(format!("RunAs User: {user}"));
        l.push("Configuration Name: ".into());
        l.push(format!("Machine: {} ({os})", if cfg!(windows) { var("COMPUTERNAME") } else { var("HOSTNAME") }));
        l.push(format!("Host Application: {}", std::env::args().collect::<Vec<_>>().join(" ")));
        l.push(format!("Process ID: {}", std::process::id()));
        if let Some(Value::Hash(h)) = sh.get_var("PSVersionTable") {
            for (k, v) in h.entries() {
                let v: Vec<String> = v.to_vec().iter().map(|x| x.to_string_lossy()).collect();
                l.push(format!("{}: {}", k.to_string_lossy(), v.join(", ")));
            }
        }
    }
    Ok(block(&l))
}

fn stop(cx: &mut Cx) -> R<()> {
    if !cx.should_process("", "Stop-Transcript")? {
        return Ok(());
    }
    match close(cx.sh) {
        Some(p) => cx.write(message(format!("Transcript stopped, output file is {p}"), &p)),
        None => throw("System.Management.Automation.PSInvalidOperationException", "An error occurred stopping transcription: The host is not currently transcribing.", "InvalidOperation", "InvalidOperation", Value::Null),
    }
}

// ---- Show-Command ----------------------------------------------------------------------------

/// Asks for the parameters in the console, where PowerShell opens a window.
fn show_command(cx: &mut Cx) -> R<()> {
    let Some(name) = cx.str("Name") else {
        return crate::variables::unsupported(cx, "the list of all commands needs a window. Use Get-Command, or name a command");
    };
    let found = cx.sh.call_command("Get-Command", &[("Name", Value::Str(name.clone())), ("ErrorAction", Value::str("Ignore"))], None)?;
    let Some(c) = found.first().cloned() else {
        return cx.error(ErrorRecord::new("System.InvalidOperationException", format!("A command named '{name}' was not found."), "CannotFindCommand", "InvalidOperation", Value::Null));
    };
    if !cx.sh.host.interactive || cx.sh.host.noninteractive {
        return crate::variables::unsupported(cx, "it asks for the parameters at an interactive prompt");
    }
    let sets = cx.sh.get_member(&c, "ParameterSets")?.to_vec();
    let mut set = sets.first().cloned().unwrap_or(Value::Null);
    for s in &sets {
        if cx.sh.get_member(s, "IsDefault")?.truthy() {
            set = s.clone();
        }
    }
    let name = cx.sh.get_member(&c, "Name")?.to_str();
    let mut line = name.to_string();
    cx.sh.host.write_line(&format!("Parameters of {name}. Leave the ones you do not need empty."));
    const COMMON: [&str; 15] = ["Verbose", "Debug", "ErrorAction", "WarningAction", "InformationAction", "ProgressAction", "ErrorVariable", "WarningVariable", "InformationVariable", "OutVariable", "OutBuffer", "PipelineVariable", "WhatIf", "Confirm", "UseTransaction"];
    for p in cx.sh.get_member(&set, "Parameters")?.to_vec() {
        let n = cx.sh.get_member(&p, "Name")?.to_str();
        if COMMON.contains(&&*n) {
            continue;
        }
        let ty = cx.sh.get_member(&p, "ParameterType")?.to_str();
        let must = cx.sh.get_member(&p, "IsMandatory")?.truthy();
        let switch = ty.ends_with("SwitchParameter");
        let hint = if switch { "y/N".to_string() } else { ty.trim_start_matches("System.").to_string() };
        loop {
            // The end of the input ends the questions.
            let Some(a) = cx.sh.host.read_line(&format!("{n}{} [{hint}]: ", if must { " *" } else { "" })) else { return Ok(()) };
            let a = a.trim();
            if a.is_empty() && must {
                continue;
            }
            if switch && a.to_ascii_lowercase().starts_with('y') {
                line.push_str(&format!(" -{n}"));
            } else if !switch && !a.is_empty() {
                // Expressions stay as typed, plain text is quoted.
                let raw = a.starts_with(['$', '(', '@', '\'', '"', '{']) || a.parse::<f64>().is_ok();
                line.push_str(&if raw { format!(" -{n} {a}") } else { format!(" -{n} '{}'", a.replace('\'', "''")) });
            }
            break;
        }
    }
    if cx.switch("PassThru") {
        return cx.write(Value::string(line));
    }
    cx.sh.host.write_line(&line);
    let sb = cx.sh.parse(&line, None)?;
    let out = cx.sh.block_output(&rsh_core::script::ScriptBlock::new(sb), None, &[])?;
    cx.write_all(out)
}
