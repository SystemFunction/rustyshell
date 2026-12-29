//! Command history, strict mode, argument completers and the commands that
//! describe the engine itself.

use crate::add;
use crate::modules::{literal, literal_list};
use crate::variables::{unsupported, write_file};
use rsh_core::error::throw;
use rsh_core::format::{col, rcol, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::state::HistoryItem;
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_value, Ty};
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("get-history", All(get_history)),
        ("add-history", All(add_history)),
        ("clear-history", Proc(clear_history)),
        ("invoke-history", Proc(invoke_history)),
        ("set-strictmode", Proc(set_strict)),
        ("register-argumentcompleter", Proc(register_completer)),
        ("get-experimentalfeature", All(|_, _| Ok(()))),
        ("enable-experimentalfeature", All(feature)),
        ("disable-experimentalfeature", All(feature)),
        ("get-pssubsystem", Proc(subsystem)),
        ("get-pshostprocessinfo", All(host_processes)),
        ("enter-pshostprocess", Proc(|cx| unsupported(cx, "it cannot attach to the engine of another process."))),
        ("exit-pshostprocess", Proc(|cx| unsupported(cx, "it cannot attach to the engine of another process."))),
        ("new-pssessionconfigurationfile", Proc(session_file)),
        ("test-pssessionconfigurationfile", Proc(test_session_file)),
        ("new-psrolecapabilityfile", Proc(role_file)),
        ("get-pssessioncapability", Proc(no_endpoint)),
        ("get-pssessionconfiguration", Proc(no_endpoint)),
        ("set-pssessionconfiguration", Proc(no_endpoint)),
        ("register-pssessionconfiguration", Proc(no_endpoint)),
        ("unregister-pssessionconfiguration", Proc(no_endpoint)),
        ("enable-pssessionconfiguration", Proc(no_endpoint)),
        ("disable-pssessionconfiguration", Proc(no_endpoint)),
        ("enable-psremoting", Proc(no_endpoint)),
        ("disable-psremoting", Proc(no_endpoint)),
    ]);
    register_views(VIEWS);
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.HistoryInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[rcol("Id", 4, Get::P("Id")), rcol("Duration", 12, Get::F(duration)), col("CommandLine", 0, Get::P("CommandLine"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.Subsystem.SubsystemInfo"],
        group: None,
        kind: ViewKind::Table {
            autosize: true,
            cols: &[col("Kind", 0, Get::P("Kind")), col("SubsystemType", 0, Get::F(|sh, v| Ok(sh.get_member(v, "SubsystemType")?.to_string_lossy().rsplit('.').next().unwrap_or("").to_string()))), rcol("IsRegistered", 0, Get::P("IsRegistered")), col("Implementations", 0, Get::P("Implementations"))],
        },
    },
];

fn duration(sh: &mut Shell, v: &Value) -> R<String> {
    let Value::Span(t) = sh.get_member(v, "Duration")? else { return Ok(String::new()) };
    let ms = t / 10_000;
    let (h, m, s, f) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    Ok(if h > 0 {
        format!("{h}:{m:02}:{s:02}.{f:03}")
    } else if m > 0 {
        format!("{m}:{s:02}.{f:03}")
    } else {
        format!("{s}.{f:03}")
    })
}

// ---- history --------------------------------------------------------------------------

fn info(h: &HistoryItem) -> Value {
    obj("Microsoft.PowerShell.Commands.HistoryInfo", [
        ("Id", Value::Long(h.id)),
        ("CommandLine", Value::Str(h.text.clone())),
        ("ExecutionStatus", enum_value("System.Management.Automation.Runspaces.PipelineState", &h.status)),
        ("StartExecutionTime", Value::Date(h.start)),
        ("EndExecutionTime", Value::Date(h.end)),
        ("Duration", Value::Span(h.end.ticks - h.start.ticks)),
        ("ToString", Value::Str(h.text.clone())),
    ])
}

fn no_id(cx: &mut Cx, id: i64) -> R<()> {
    cx.err("System.ArgumentException", format!("Cannot locate the history for Id {id}."), "GetHistoryNoHistoryForId", "ObjectNotFound", Value::Long(id))
}

/// A wrong count next to several ids.
fn count_conflict(cx: &mut Cx) -> R<()> {
    let c = cx.args.get("Count").cloned().unwrap_or(Value::Null);
    cx.err("System.ArgumentException", "The command cannot process several Id values together with the Count parameter.", "GetHistoryNoCountWithMultipleIds", "InvalidArgument", c)
}

fn get_history(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let ids: Vec<i64> = if items.is_empty() { cx.args.vec("Id") } else { items }.iter().filter_map(|v| v.as_i64()).collect();
    let count = cx.int("Count");
    if ids.len() > 1 && count.is_some() {
        return count_conflict(cx);
    }
    let mut out = Vec::new();
    for id in &ids {
        match cx.sh.state.history.iter().position(|h| h.id == *id) {
            Some(i) => {
                let n = count.unwrap_or(1).max(1) as usize;
                out.extend(cx.sh.state.history[(i + 1).saturating_sub(n)..=i].iter().map(info));
            }
            None => no_id(cx, *id)?,
        }
    }
    if ids.is_empty() {
        let l = &cx.sh.state.history;
        let n = count.map_or(l.len(), |c| c.max(0) as usize);
        out.extend(l[l.len().saturating_sub(n)..].iter().map(info));
    }
    out.into_iter().try_for_each(|v| cx.write(v))
}

fn add_history(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items: Vec<Value> = items.into_iter().flat_map(|v| if matches!(v, Value::Array(_)) { v.to_vec() } else { vec![v] }).collect();
    let pass = cx.switch("Passthru");
    for v in items {
        let get = |cx: &mut Cx, n: &str| cx.sh.try_member(&v, n).ok().flatten().unwrap_or(Value::Null);
        let (text, status, start, end) = (get(cx, "CommandLine"), get(cx, "ExecutionStatus"), get(cx, "StartExecutionTime"), get(cx, "EndExecutionTime"));
        let start = cx.sh.convert(&start, &Ty::DateTime);
        let end = cx.sh.convert(&end, &Ty::DateTime);
        let ok = rsh_core::types::enum_def("System.Management.Automation.Runspaces.PipelineState").and_then(|d| d.members.iter().find(|m| m.0.eq_ignore_ascii_case(&status.to_string_lossy()) || status.as_i64() == Some(m.1)).map(|m| m.0.clone()));
        let (Value::Str(text), Some(status), Ok(Value::Date(start)), Ok(Value::Date(end))) = (text, ok, start, end) else {
            cx.err("System.Management.Automation.PSArgumentException", "Cannot add history because the input object has a format that is not valid.", "AddHistoryInvalidInput", "InvalidData", v)?;
            continue;
        };
        let id = cx.sh.state.history.last().map_or(1, |h| h.id + 1);
        cx.sh.state.history.push(HistoryItem { id, text, status: status.to_string().into(), start, end });
        if pass {
            let h = info(cx.sh.state.history.last().unwrap());
            cx.write(h)?;
        }
    }
    Ok(())
}

fn clear_history(cx: &mut Cx) -> R<()> {
    let ids: Vec<i64> = cx.args.vec("Id").iter().filter_map(|v| v.as_i64()).collect();
    let texts = cx.args.strs("CommandLine");
    let count = cx.int("Count");
    let newest = cx.switch("Newest");
    if count.is_some_and(|c| c < 1) {
        return cx.err("System.ArgumentException", "The Count value must be a positive number.", "ClearHistoryInvalidCountValue", "InvalidArgument", Value::Null);
    }
    if ids.len() > 1 && count.is_some() || texts.len() > 1 && count.is_some() {
        return count_conflict(cx);
    }
    let all: Vec<(i64, Rc<str>)> = cx.sh.state.history.iter().map(|h| (h.id, h.text.clone())).collect();
    let mut gone: Vec<i64> = Vec::new();
    for id in &ids {
        match all.iter().position(|h| h.0 == *id) {
            Some(i) => {
                let n = count.unwrap_or(1) as usize;
                // Going back from the id, or forward with -Newest.
                let r = if newest { i..(i + n).min(all.len()) } else { (i + 1).saturating_sub(n)..i + 1 };
                gone.extend(all[r].iter().map(|h| h.0));
            }
            None => no_id(cx, *id)?,
        }
    }
    for t in &texts {
        let w = Wildcard::new(t, true);
        let mut hit: Vec<i64> = all.iter().filter(|h| w.is_match(&h.1)).map(|h| h.0).collect();
        if hit.is_empty() {
            cx.err("System.ArgumentException", format!("Cannot locate the history for command line {t}."), "GetHistoryNoHistoryForCommandline", "ObjectNotFound", Value::Str(t.clone()))?;
        }
        if newest {
            hit.reverse();
        }
        gone.extend(hit.into_iter().take(count.map_or(usize::MAX, |c| c as usize)));
    }
    if ids.is_empty() && texts.is_empty() {
        let mut l: Vec<i64> = all.iter().map(|h| h.0).collect();
        if newest {
            l.reverse();
        }
        l.truncate(count.map_or(usize::MAX, |c| c as usize));
        if l.is_empty() || !cx.should_process("This command will clear all the entries from the session history.", "Clear-History")? {
            return Ok(());
        }
        gone = l;
        cx.sh.state.history.retain(|h| !gone.contains(&h.id));
        return Ok(());
    }
    for id in gone {
        let t = all.iter().find(|h| h.0 == id).map(|h| h.1.clone()).unwrap_or_default();
        if cx.should_process(&t, "Clear-History")? {
            cx.sh.state.history.retain(|h| h.id != id);
        }
    }
    Ok(())
}

/// Entries being run by `Invoke-History`, to notice a command that calls itself.
#[derive(Default)]
struct Running(RefCell<Vec<i64>>);

fn invoke_history(cx: &mut Cx) -> R<()> {
    let key = cx.str("Id");
    let found = {
        let l = &cx.sh.state.history;
        match &key {
            None => l.last().map(|h| (h.id, h.text.clone())),
            Some(k) => match k.trim().parse::<i64>() {
                Ok(n) => l.iter().find(|h| h.id == n).map(|h| (h.id, h.text.clone())),
                Err(_) => l.iter().rev().find(|h| h.text.starts_with(&**k)).map(|h| (h.id, h.text.clone())),
            },
        }
    };
    let Some((id, text)) = found else {
        return match key {
            None => throw("System.InvalidOperationException", "Cannot locate the most recent history entry.", "InvokeHistoryNoLastHistoryEntryFound", "InvalidOperation", Value::Null),
            Some(k) if k.trim().parse::<i64>().is_ok() => throw("System.ArgumentException", format!("Cannot locate the history for Id {k}."), "InvokeHistoryNoHistoryForId", "ObjectNotFound", Value::Str(k)),
            Some(k) => throw("System.ArgumentException", format!("Cannot locate the history for command line {k}."), "InvokeHistoryNoHistoryForCommandline", "ObjectNotFound", Value::Str(k)),
        };
    };
    let run = cx.sh.ext.get::<Running>("invoke-history");
    if run.0.borrow().contains(&id) {
        return throw("System.InvalidOperationException", "The Invoke-History command calls itself.", "InvokeHistoryLoopDetected", "InvalidOperation", Value::Null);
    }
    if !cx.should_process(&text, "Invoke-History")? {
        return Ok(());
    }
    // The prompt records the command that ran, not `r`.
    cx.sh.state.history_text = Some(text.clone());
    cx.sh.host.write_line(&text);
    run.0.borrow_mut().push(id);
    let r = cx.sh.run_text(&text, None, cx.out);
    run.0.borrow_mut().pop();
    r
}

// ---- strict mode -------------------------------------------------------------------------

fn set_strict(cx: &mut Cx) -> R<()> {
    let level = if cx.switch("Off") {
        0
    } else {
        let v = cx.args.get("Version").map(|v| v.to_string_lossy()).unwrap_or_default();
        let major = v.split('.').next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
        let minor = v.split('.').nth(1).and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
        match (major, minor) {
            (9999, _) => 3,
            (1, 0) | (2, 0) => major as u8,
            (3, 0) | (4, 0) | (5, 0 | 1) | (6, 0..=2) | (7, 0..=7) => 3,
            _ => {
                return throw(
                    "System.Management.Automation.ParameterBindingValidationException",
                    format!("Cannot validate argument on parameter 'Version'. The \"{v}\" argument does not contain a valid PowerShell version. Supply a valid version number and then try the command again."),
                    "ParameterArgumentValidationError",
                    "InvalidData",
                    Value::Null,
                )
            }
        }
    };
    cx.sh.scope.strict.set(Some(level));
    Ok(())
}

// ---- argument completers ---------------------------------------------------------------------

pub struct Completer {
    /// Lowercase command name; empty for every command.
    pub command: String,
    pub parameter: String,
    pub native: bool,
    pub block: Rc<ScriptBlock>,
}

/// Completers added with `Register-ArgumentCompleter`, newest last. The
/// prompt looks them up under the key `completers`.
#[derive(Default)]
pub struct Completers {
    pub list: RefCell<Vec<Completer>>,
    pub fallback: RefCell<Option<Rc<ScriptBlock>>>,
    pub changed: Cell<u32>,
}

fn register_completer(cx: &mut Cx) -> R<()> {
    let Some(Value::Block(b)) = cx.args.get("ScriptBlock").cloned() else { return Ok(()) };
    let t = cx.sh.ext.get::<Completers>("completers");
    t.changed.set(t.changed.get() + 1);
    if cx.switch("NativeFallback") {
        *t.fallback.borrow_mut() = Some(b);
        return Ok(());
    }
    let native = cx.switch("Native");
    let p = cx.str("ParameterName").unwrap_or_default().to_lowercase();
    let mut names: Vec<String> = cx.args.strs("CommandName").iter().map(|n| n.trim().to_lowercase()).collect();
    if names.is_empty() {
        names.push(String::new());
    }
    let mut l = t.list.borrow_mut();
    for n in names {
        l.retain(|c| !(c.command == n && c.parameter == p && c.native == native));
        l.push(Completer { command: n, parameter: p.clone(), native, block: b.clone() });
    }
    Ok(())
}

// ---- about the engine --------------------------------------------------------------------------

/// This engine has no experimental features.
fn feature(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let l = if items.is_empty() { cx.args.vec("Name") } else { items };
    for n in l {
        cx.err("System.Management.Automation.ItemNotFoundException", format!("No experimental feature was found that matched the name '{}'.", n.to_string_lossy()), "ItemNotFoundException", "ObjectNotFound", n)?;
    }
    Ok(())
}

fn subsystem(cx: &mut Cx) -> R<()> {
    let kind = cx.args.get("Kind").map(|v| v.to_string_lossy().to_ascii_lowercase());
    let ty = cx.args.get("SubsystemType").map(|v| v.to_string_lossy().to_ascii_lowercase());
    for (n, t) in [("CommandPredictor", "Prediction.ICommandPredictor"), ("CrossPlatformDsc", "DSC.ICrossPlatformDsc"), ("FeedbackProvider", "Feedback.IFeedbackProvider")] {
        let t = format!("System.Management.Automation.Subsystem.{t}");
        if kind.as_deref().is_some_and(|k| !k.eq_ignore_ascii_case(n)) || ty.as_deref().is_some_and(|k| !k.eq_ignore_ascii_case(&t)) {
            continue;
        }
        cx.write(obj("System.Management.Automation.Subsystem.SubsystemInfo", [
            ("Kind", enum_value("System.Management.Automation.Subsystem.SubsystemKind", n)),
            ("SubsystemType", Value::Type(Rc::new(Ty::Named(t.into())))),
            ("AllowUnregistration", Value::Bool(true)),
            ("AllowMultipleRegistration", Value::Bool(n != "CrossPlatformDsc")),
            ("RequiredCmdlets", Value::array(vec![])),
            ("RequiredFunctions", Value::array(vec![])),
            ("IsRegistered", Value::Bool(false)),
            ("Implementations", Value::array(vec![])),
        ]))?;
    }
    Ok(())
}

/// PowerShell processes announce themselves with a named pipe.
fn host_processes(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let mut found: Vec<(i64, String, String)> = Vec::new();
    let dir = if cfg!(windows) { "\\\\.\\pipe\\".to_string() } else { std::env::temp_dir().to_string_lossy().into_owned() };
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // PSHost.<start time>.<process id>.<domain>.<process name>
        let p: Vec<&str> = n.splitn(5, '.').collect();
        if let ["PSHost" | "CoreFxPipe_PSHost", _, id, domain, name] = p[..] {
            if let Ok(id) = id.parse() {
                found.push((id, domain.into(), name.into()));
            }
        }
    }
    found.sort();
    let names = cx.args.strs("Name");
    let mut ids: Vec<i64> = cx.args.vec("Id").iter().filter_map(|v| v.as_i64()).collect();
    for p in if items.is_empty() { cx.args.vec("Process") } else { items } {
        ids.extend(cx.sh.get_member(&p, "Id")?.as_i64());
    }
    for (id, domain, name) in found {
        if !names.is_empty() && !names.iter().any(|n| Wildcard::new(n, true).is_match(&name)) || !ids.is_empty() && !ids.contains(&id) {
            continue;
        }
        cx.write(obj("Microsoft.PowerShell.Commands.PSHostProcessInfo", [("ProcessName", Value::string(name)), ("ProcessId", Value::Int(id as i32)), ("AppDomainName", Value::string(domain)), ("MainWindowTitle", Value::str(""))]))?;
    }
    Ok(())
}

fn no_endpoint(cx: &mut Cx) -> R<()> {
    unsupported(cx, "session configurations belong to the WinRM service, which cannot host this shell. Use SSH remoting (-HostName) instead.")
}

// ---- configuration files ----------------------------------------------------------------------------

/// `(description, key, value, placeholder)`; without a value the key is commented out.
type Entry<'a> = (&'a str, &'a str, Option<String>, &'a str);

fn write_config(cx: &mut Cx, ext: &str, id: &str, what: &str, keys: Vec<Entry>) -> R<()> {
    let p = cx.str("Path").unwrap_or_default();
    if !p.to_ascii_lowercase().ends_with(ext) || Wildcard::has_wildcards(&p) {
        return throw("System.InvalidOperationException", format!("{what} file path '{p}' is not valid. The path argument must resolve to a single file in the file system with a '{ext}' extension. Please fix the path specification and try again."), id, "InvalidOperation", Value::Str(p));
    }
    let path = cx.sh.resolve_fs_path(&p);
    let mut o = String::from("@{\r\n\r\n");
    for (doc, k, v, blank) in keys {
        o += &format!("# {doc}\r\n");
        o += &match v {
            Some(v) => format!("{k} = {v}\r\n\r\n"),
            None => format!("# {k} = {blank}\r\n\r\n"),
        };
    }
    o += "}\r\n";
    write_file(&path, o.as_bytes(), false, false)
}

fn user() -> Rc<str> {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default().into()
}

/// Entries both kinds of files have.
fn common_entries(cx: &Cx, full: bool) -> Vec<Entry<'static>> {
    let one = |n: &str| cx.args.get(n).filter(|v| !v.is_null()).map(literal);
    let many = |n: &str| cx.args.has(n).then(|| literal_list(&cx.args.vec(n)));
    let mut l: Vec<Entry<'static>> = vec![
        ("Modules the session imports.", "ModulesToImport", many("ModulesToImport"), "'MyModule'"),
        ("Aliases the user can see.", "VisibleAliases", many("VisibleAliases"), "'Alias1', 'Alias2'"),
        ("Cmdlets the user can see.", "VisibleCmdlets", many("VisibleCmdlets"), "'Get-Process', 'Get-Service'"),
        ("Functions the user can see.", "VisibleFunctions", many("VisibleFunctions"), "'Invoke-Function1'"),
        ("Programs and scripts the user can see.", "VisibleExternalCommands", many("VisibleExternalCommands"), "'program1'"),
        ("Providers the user can see.", "VisibleProviders", many("VisibleProviders"), "'FileSystem'"),
        ("Scripts that run at the start of the session.", "ScriptsToProcess", many("ScriptsToProcess"), "'C:\\Config\\Start.ps1'"),
        ("Aliases the session defines.", "AliasDefinitions", many("AliasDefinitions"), "@{ Name = 'Alias1'; Value = 'Command1' }"),
        ("Functions the session defines.", "FunctionDefinitions", many("FunctionDefinitions"), "@{ Name = 'Function1'; ScriptBlock = { param($x) $x } }"),
        ("Variables the session defines.", "VariableDefinitions", one("VariableDefinitions"), "@{ Name = 'Variable1'; Value = 'Text' }"),
        ("Environment variables the session sets.", "EnvironmentVariables", one("EnvironmentVariables"), "@{ Variable1 = 'Text' }"),
        ("Type files (.ps1xml) the session loads.", "TypesToProcess", many("TypesToProcess"), "'C:\\Config\\Types.ps1xml'"),
        ("Format files (.ps1xml) the session loads.", "FormatsToProcess", many("FormatsToProcess"), "'C:\\Config\\Formats.ps1xml'"),
        ("Assemblies the session loads.", "AssembliesToLoad", many("AssembliesToLoad"), "'System.Web'"),
    ];
    if !full {
        l.retain(|e| e.2.is_some());
    }
    l
}

fn session_file(cx: &mut Cx) -> R<()> {
    let one = |n: &str| cx.args.get(n).filter(|v| !v.is_null()).map(literal);
    let many = |n: &str| cx.args.has(n).then(|| literal_list(&cx.args.vec(n)));
    let quote = |s: &str| Some(format!("'{}'", s.replace('\'', "''")));
    let full = cx.switch("Full");
    let guid = cx.args.get("Guid").cloned().unwrap_or_else(|| Value::Guid(rsh_core::dotnet::new_guid()));
    let kind = cx.args.get("SessionType").map(|v| v.to_string_lossy()).unwrap_or_else(|| "Default".into());
    let author = cx.str("Author").unwrap_or_else(user);
    let mut keys: Vec<Entry> = vec![
        ("Version of the file format.", "SchemaVersion", quote(&cx.args.get("SchemaVersion").map_or("2.0.0.0".into(), |v| v.to_string_lossy())), ""),
        ("Unique ID of this file.", "GUID", quote(&guid.to_string_lossy()), ""),
        ("Author of this file.", "Author", quote(&author), ""),
        ("What the settings are for.", "Description", one("Description"), "''"),
    ];
    if full {
        keys.push(("Company or vendor.", "CompanyName", one("CompanyName").or_else(|| quote("Unknown")), ""));
        keys.push(("Copyright statement.", "Copyright", one("Copyright").or_else(|| quote(&format!("(c) {author}. All rights reserved."))), ""));
    }
    keys.extend([
        ("Defaults of the session: 'RestrictedRemoteServer', 'Empty' or 'Default'.", "SessionType", quote(&kind), ""),
        ("Folder for transcripts.", "TranscriptDirectory", one("TranscriptDirectory"), "'C:\\Transcripts\\'"),
        ("Runs the session as a virtual administrator account.", "RunAsVirtualAccount", cx.switch("RunAsVirtualAccount").then(|| "$true".into()), "$true"),
        ("Groups of the virtual account.", "RunAsVirtualAccountGroups", many("RunAsVirtualAccountGroups"), "'Remote Desktop Users'"),
        ("Gives every user a drive of their own.", "MountUserDrive", cx.switch("MountUserDrive").then(|| "$true".into()), "$true"),
        ("Size limit of the user drive in bytes.", "UserDriveMaximumSize", one("UserDriveMaximumSize"), "50000000"),
        ("Group managed service account of the session.", "GroupManagedServiceAccount", one("GroupManagedServiceAccount"), "'DOMAIN\\Account$'"),
        ("Security groups and the role capabilities they get.", "RoleDefinitions", one("RoleDefinitions"), "@{ 'DOMAIN\\Group' = @{ RoleCapabilities = 'Role1' } }"),
        ("Groups a user must belong to.", "RequiredGroups", one("RequiredGroups"), "@{ And = 'Group1', 'Group2' }"),
        ("Language mode: FullLanguage, RestrictedLanguage, ConstrainedLanguage or NoLanguage.", "LanguageMode", one("LanguageMode").map(|v| format!("'{}'", v.trim_matches('\''))), "'FullLanguage'"),
        ("Execution policy of the session.", "ExecutionPolicy", one("ExecutionPolicy").map(|v| format!("'{}'", v.trim_matches('\''))), "'Restricted'"),
        ("Engine version of the session.", "PowerShellVersion", one("PowerShellVersion"), "'7.0'"),
    ]);
    // Only the usual keys are listed unless everything is asked for.
    let usual = ["TranscriptDirectory", "RunAsVirtualAccount", "RoleDefinitions"];
    keys.retain(|k| full || k.2.is_some() || k.1 == "Description" || usual.contains(&k.1));
    keys.extend(common_entries(cx, full));
    write_config(cx, ".pssc", "InvalidPSSessionConfigurationFilePath", "PSSession Configuration", keys)
}

fn role_file(cx: &mut Cx) -> R<()> {
    let one = |n: &str| cx.args.get(n).filter(|v| !v.is_null()).map(literal);
    let quote = |s: &str| Some(format!("'{}'", s.replace('\'', "''")));
    let guid = cx.args.get("Guid").cloned().unwrap_or_else(|| Value::Guid(rsh_core::dotnet::new_guid()));
    let author = cx.str("Author").unwrap_or_else(user);
    let mut keys: Vec<Entry> = vec![
        ("Unique ID of this file.", "GUID", quote(&guid.to_string_lossy()), ""),
        ("Author of this file.", "Author", quote(&author), ""),
        ("What the role is for.", "Description", one("Description"), "''"),
        ("Company or vendor.", "CompanyName", one("CompanyName").or_else(|| quote("Unknown")), ""),
        ("Copyright statement.", "Copyright", one("Copyright").or_else(|| quote(&format!("(c) {author}. All rights reserved."))), ""),
    ];
    keys.extend(common_entries(cx, true));
    write_config(cx, ".psrc", "InvalidRoleCapabilityFilePath", "PSRole Capability", keys)
}

fn test_session_file(cx: &mut Cx) -> R<()> {
    const KEYS: &[&str] = &[
        "AliasDefinitions", "AssembliesToLoad", "Author", "CompanyName", "Copyright", "Description", "EnforceInputParameterValidation", "EnvironmentVariables", "ExecutionPolicy", "FormatsToProcess", "FunctionDefinitions", "GroupManagedServiceAccount", "GUID", "LanguageMode", "ModulesToImport",
        "MountUserDrive", "PowerShellVersion", "RequiredGroups", "RoleDefinitions", "RunAsVirtualAccount", "RunAsVirtualAccountGroups", "SchemaVersion", "ScriptsToProcess", "SessionType", "TranscriptDirectory", "TypesToProcess", "UserDriveMaximumSize", "VariableDefinitions", "VisibleAliases",
        "VisibleCmdlets", "VisibleExternalCommands", "VisibleFunctions", "VisibleProviders",
    ];
    let p = cx.str("Path").unwrap_or_default();
    let path = cx.sh.resolve_fs_path(&p);
    if !path.to_ascii_lowercase().ends_with(".pssc") || !std::path::Path::new(&path).is_file() {
        return throw("System.IO.FileNotFoundException", format!("The specified configuration file '{p}' was not loaded because no valid configuration file was found."), "PSSessionConfigurationFileNotFound", "ResourceUnavailable", Value::Str(p));
    }
    let v = cx.sh.read_data_file(&path)?;
    let Value::Hash(h) = &v else { return cx.write(Value::Bool(false)) };
    let mut ok = h.get_str("SchemaVersion").is_some();
    if !ok {
        cx.sh.verbose(&format!("The member 'SchemaVersion' must be present in the configuration file {path}."))?;
    }
    for (k, _) in h.entries() {
        let k = k.to_string_lossy();
        if !KEYS.iter().any(|x| x.eq_ignore_ascii_case(&k)) {
            cx.sh.verbose(&format!("The member '{k}' is not valid. Remove the member from the configuration file {path}."))?;
            ok = false;
        }
    }
    cx.write(Value::Bool(ok))
}
