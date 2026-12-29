//! Objects through which scripts reach the shell itself: `$Host`,
//! `$PSCmdlet`, `$ExecutionContext`, `$PWD` and `$PSStyle`.

use crate::binder::{no_common, Arg};
use crate::dotnet::{names, s};
use crate::error::{throw, ErrorRecord};
use crate::interp::*;
use crate::members::Enumerator;
use crate::pipeline::Collect;
use crate::provider::{provider_value, CmdInfo, Drive, DriveObj, Loc};
use crate::script::ScriptBlock;
use crate::types::enum_value;
use crate::value::*;
use std::rc::Rc;

/// `PathInfo` of a location.
pub fn path_object(l: &Loc) -> Value {
    let p = l.display();
    let drive = if l.drive.is_empty() { Value::Null } else { Value::native(DriveObj(Drive::new(&l.drive, l.prov.name(), &l.root), "".into())) };
    obj("System.Management.Automation.PathInfo", [("Drive", drive), ("Provider", provider_value(l.prov.name())), ("ProviderPath", Value::str(&l.path)), ("Path", Value::str(&p)), ("ToString", Value::string(p))])
}
/// `$PWD`
pub fn path_info(sh: &mut Shell) -> Value {
    match sh.current_loc() {
        Ok(l) => {
            let v = path_object(&l);
            if let Value::Obj(o) = &v {
                // Keep the text form exactly as shown in the prompt.
                let t = Value::Str(sh.state.location.clone());
                o.set("Path", t.clone());
                o.set("ToString", t);
            }
            v
        }
        Err(_) => Value::Str(sh.state.location.clone()),
    }
}

/// `$PSCmdlet`
pub struct PsCmdlet {
    pub frame: Rc<Frame>,
}

impl PsCmdlet {
    /// An error in the name of the function, located at its call.
    fn own(&self, e: &ErrorRecord) -> ErrorRecord {
        let mut n = e.clone();
        let name = &self.frame.name;
        let block = name.starts_with('<');
        let bare: &str = if e.command.borrow().is_some() { e.id.split(',').next().unwrap_or("") } else { &e.id };
        n.id = if block || bare.is_empty() { bare.into() } else { format!("{bare},{name}").into() };
        n.fatal.set(false);
        n.leave.set(0);
        n.activity = std::cell::RefCell::new(if block { "".into() } else { name.clone() });
        n.command = std::cell::RefCell::new(Some(name.clone()).filter(|_| !block));
        n.pos = std::cell::RefCell::new(Some(crate::error::Position { src: self.frame.src.clone(), span: self.frame.call_span }));
        n
    }
}

impl NativeObj for PsCmdlet {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSScriptCmdlet".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["ParameterSetName", "MyInvocation", "PagingParameters", "InvokeCommand", "InvokeProvider", "Host", "SessionState", "Stopping", "CommandRuntime", "CommandOrigin"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ShouldProcess", "ShouldContinue", "WriteObject", "WriteError", "WriteWarning", "WriteVerbose", "WriteDebug", "WriteInformation", "WriteProgress", "ThrowTerminatingError", "GetVariableValue", "GetUnresolvedProviderPathFromPSPath", "GetResolvedProviderPathFromPSPath", "CurrentProviderLocation"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "parametersetname" => match &*self.frame.bound.borrow() {
                Some(b) => {
                    let m = &b.meta;
                    let i = (b.valid & if b.valid & m.default_set != 0 && b.valid.count_ones() > 1 { m.default_set } else { crate::binder::ALL_SETS }).trailing_zeros() as usize;
                    Value::Str(m.set_names.get(i).cloned().unwrap_or_else(|| "__AllParameterSets".into()))
                }
                None => Value::str("__AllParameterSets"),
            },
            "host" => Value::native(HostObj),
            // This one belongs to the caller, the commands to the function.
            "sessionstate" => Value::native(SessionState(self.frame.from.owner())),
            "invokecommand" => Value::native(InvokeIntrinsics(self.frame.scope.owner())),
            "invokeprovider" => crate::internals::Provider::new(self.frame.scope.owner(), ""),
            "stopping" => Value::Bool(false),
            "commandorigin" => Value::str("Internal"),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = |i| s(a, i);
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("get_myinvocation", _) => sh.auto_var(0, "MyInvocation").unwrap_or(Value::Null),
                ("get_commandruntime", _) => me.clone(),
                ("shouldprocess", 1..=4) => {
                    // The preference comes from this command's own switches.
                    let old = std::mem::replace(&mut sh.cmd, self.frame.ctx.clone());
                    let name = self.frame.name.clone();
                    let r = if a.len() == 1 { sh.should_process(&t(0), &name) } else { sh.should_process(&t(0), &t(1)) };
                    sh.cmd = old;
                    Value::Bool(r?)
                }
                ("shouldcontinue", 2..) => Value::Bool(sh.host.choice(&t(1), &t(0), &["&Yes", "&No"], 0) == 0),
                // As a statement the call's value goes to the output.
                ("writeobject", 1) => match &a[0] {
                    Value::Array(_) => Value::array(vec![a[0].clone()]),
                    v => v.clone(),
                },
                ("writeobject", 2) => {
                    if a[1].truthy() {
                        a[0].clone()
                    } else {
                        Value::array(vec![a[0].clone()])
                    }
                }
                ("writeerror", 1) => {
                    let e = crate::types::as_error_record(&a[0]).unwrap_or_else(|| Rc::new(ErrorRecord::new("System.Exception", t(0), "", "NotSpecified", Value::Null)));
                    let e = Rc::new(self.own(&e));
                    e.how.set(0);
                    let old = std::mem::replace(&mut sh.cmd, self.frame.ctx.clone());
                    let r = sh.write_error(e);
                    sh.cmd = old;
                    r?;
                    Value::Empty
                }
                ("throwterminatingerror", 1) => {
                    let e = crate::types::as_error_record(&a[0]).unwrap_or_else(|| Rc::new(ErrorRecord::new("System.Exception", t(0), "", "NotSpecified", Value::Null)));
                    let e = self.own(&e);
                    if e.stack.borrow().is_empty() {
                        *e.stack.borrow_mut() = sh.stack_trace(sh.span).into();
                    }
                    e.how.set(crate::error::WRAPPED);
                    e.leave.set(Rc::as_ptr(&self.frame) as usize);
                    return Err(Flow::Throw(Rc::new(e)));
                }
                ("writewarning", 1) => {
                    sh.warn(&t(0))?;
                    Value::Empty
                }
                ("writeverbose", 1) => {
                    sh.verbose(&t(0))?;
                    Value::Empty
                }
                ("writedebug", 1) => {
                    sh.debug(&t(0))?;
                    Value::Empty
                }
                ("writeinformation", 1 | 2) => {
                    sh.write_stream(6, &t(0), a[0].clone())?;
                    Value::Empty
                }
                ("writeprogress", _) => Value::Empty,
                ("getvariablevalue", 1 | 2) => sh.get_var(&t(0)).unwrap_or_else(|| a.get(1).cloned().unwrap_or(Value::Null)),
                ("getunresolvedproviderpathfrompspath", 1) => Value::string(sh.locate_path(&t(0))?.path),
                ("getresolvedproviderpathfrompspath", 2) => {
                    let v = sh.expand_path(&t(0), false, true)?;
                    crate::members::set_ref(a.get(1), v.first().map_or(Value::Null, |l| provider_value(l.prov.name())));
                    Value::typed_array(crate::types::Ty::String, v.into_iter().map(|l| Value::string(l.path)).collect())
                }
                ("currentproviderlocation", 1) => path_info(sh),
                _ => return crate::members::no_overload(n, a.len()),
            })
        })())
    }
    as_any!();
}

/// `$Host`
pub struct HostObj;
impl NativeObj for HostObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Internal.Host.InternalHost".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Name", "Version", "InstanceId", "UI", "CurrentCulture", "CurrentUICulture", "PrivateData", "DebuggerEnabled", "IsRunspacePushed", "Runspace"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["SetShouldExit", "EnterNestedPrompt", "ExitNestedPrompt"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let culture = || Value::native(crate::dotnet::CultureObj(crate::culture::current()));
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str("ConsoleHost"),
            "version" => crate::dotnet::parse_native("System.Version", &format!("{}.{}.{}", crate::PS_VERSION.0, crate::PS_VERSION.1, crate::PS_VERSION.2))?,
            "instanceid" => Value::Guid(instance_id()),
            "ui" => Value::native(HostUi),
            "currentculture" => culture(),
            "currentuiculture" => Value::native(crate::dotnet::CultureObj(crate::culture::ui())),
            "privatedata" => obj("", [("ErrorForegroundColor", enum_value("System.ConsoleColor", "Red")), ("WarningForegroundColor", enum_value("System.ConsoleColor", "Yellow"))]),
            "debuggerenabled" => Value::Bool(true),
            "isrunspacepushed" => Value::Bool(false),
            "runspace" => obj("System.Management.Automation.Runspaces.LocalRunspace", [("Id", Value::Int(1)), ("Name", Value::str("Runspace1")), ("ComputerName", Value::str("localhost")), ("Type", Value::str("Local")), ("RunspaceStateInfo", obj("System.Management.Automation.Runspaces.RunspaceStateInfo", [("State", Value::str("Opened")), ("Reason", Value::Null), ("ToString", Value::str("Opened"))])), ("RunspaceAvailability", Value::str("Busy"))]),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "setshouldexit" => Some(Err(Flow::Exit(a.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32))),
            "enternestedprompt" | "exitnestedprompt" => Some(Ok(Value::Empty)),
            _ => None,
        }
    }
    as_any!();
}

fn instance_id() -> [u8; 16] {
    thread_local!(static ID: [u8; 16] = crate::dotnet::new_guid());
    ID.with(|i| *i)
}

struct HostUi;
impl NativeObj for HostUi {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Internal.Host.InternalHostUserInterface".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["RawUI", "SupportsVirtualTerminal"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Write", "WriteLine", "WriteErrorLine", "WriteWarningLine", "WriteVerboseLine", "WriteDebugLine", "ReadLine", "ReadLineAsSecureString", "PromptForChoice", "PromptForCredential", "Prompt"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "rawui" => Some(Value::native(RawUi)),
            "supportsvirtualterminal" => Some(Value::Bool(true)),
            _ => None,
        }
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = |i| s(a, i);
        // Write(foreground, background, text)
        let colored = |sh: &mut Shell, nl: bool| {
            let c = |i: usize, bg| crate::host::color_code(a[i].as_i64().or_else(|| crate::types::enum_def("System.ConsoleColor")?.parse(&t(i))).unwrap_or(7) as u8, bg);
            let x = format!("{}{}{}\x1b[0m", c(0, false), c(1, true), t(2));
            if nl { sh.host.write_line(&x) } else { sh.host.write(&x) }
        };
        match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("write", 1) => sh.host.write(&t(0)),
            ("write", 3) => colored(sh, false),
            ("writeline", 0) => sh.host.write_line(""),
            ("writeline", 1) => sh.host.write_line(&t(0)),
            ("writeline", 3) => colored(sh, true),
            ("writeerrorline", 1) => sh.host.write_error(&t(0)),
            ("writewarningline", 1) => sh.host.write_message(3, &t(0)),
            ("writeverboseline", 1) => sh.host.write_message(4, &t(0)),
            ("writedebugline", 1) => sh.host.write_message(5, &t(0)),
            ("readline", 0) => return Some(Ok(Value::opt_str(sh.host.read_line("")))),
            ("readlineassecurestring", 0) => return Some(Ok(Value::native(crate::dotnet::Secure::new(&sh.host.read_secret("").unwrap_or_default())))),
            ("promptforchoice", 4) => {
                let opts: Vec<Rc<str>> = a[2]
                    .to_vec()
                    .iter()
                    .map(|o| match o {
                        Value::Obj(p) => p.note("Label").map_or_else(|| "".into(), |v| v.to_str()),
                        v => v.to_str(),
                    })
                    .collect();
                let refs: Vec<&str> = opts.iter().map(|s| &**s).collect();
                let d = a[3].as_i64().unwrap_or(0).max(0) as usize;
                return Some(Ok(Value::Int(sh.host.choice(&t(0), &t(1), &refs, d) as i32)));
            }
            ("promptforcredential", 4 | 6) => {
                sh.host.write_line(&t(0));
                sh.host.write_line(&t(1));
                let u = if t(2).is_empty() { sh.host.read_line("User: ").unwrap_or_default() } else { t(2).to_string() };
                let p = sh.host.read_secret(&format!("Password for user {u}: ")).unwrap_or_default();
                return Some(Ok(Value::native(crate::dotnet::Credential { user: u.into(), pass: p.into() })));
            }
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    as_any!();
}

struct RawUi;
impl NativeObj for RawUi {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Internal.Host.InternalHostRawUserInterface".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["ForegroundColor", "BackgroundColor", "CursorPosition", "WindowPosition", "CursorSize", "BufferSize", "WindowSize", "MaxWindowSize", "MaxPhysicalWindowSize", "KeyAvailable", "WindowTitle"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ReadKey", "FlushInputBuffer", "SetBufferContents"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let size = || {
            let (w, h) = crate::host::console_size().unwrap_or((120, 50));
            crate::dotnet::HostNums::make("System.Management.Automation.Host.Size", &[w as i32, h as i32]).unwrap()
        };
        let at = |x: i32, y: i32| crate::dotnet::HostNums::make("System.Management.Automation.Host.Coordinates", &[x, y]).unwrap();
        Some(match n.to_ascii_lowercase().as_str() {
            "windowtitle" => Value::string(crate::host::console_title()),
            "windowsize" | "buffersize" | "maxwindowsize" | "maxphysicalwindowsize" => size(),
            "cursorposition" => {
                let c = crate::host::cursor();
                at(c.0, c.1)
            }
            "windowposition" => at(0, 0),
            "cursorsize" => Value::Int(25),
            "foregroundcolor" => enum_value("System.ConsoleColor", "Gray"),
            "backgroundcolor" => enum_value("System.ConsoleColor", "Black"),
            "keyavailable" => Value::Bool(crate::host::key_available()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "windowtitle" => crate::host::set_console_title(&v.to_str()),
            "cursorposition" => {
                let g = |k: &str| match v {
                    Value::Obj(o) => o.note(k).and_then(|v| v.as_i64()).unwrap_or(0),
                    Value::Hash(h) => h.get_str(k).and_then(|v| v.as_i64()).unwrap_or(0),
                    _ => 0,
                };
                crate::host::raw(&format!("\x1b[{};{}H", g("Y") + 1, g("X") + 1));
            }
            "foregroundcolor" | "backgroundcolor" => {
                let c = v.as_i64().or_else(|| crate::types::enum_def("System.ConsoleColor")?.parse(&v.to_str())).unwrap_or(7);
                crate::host::raw(&crate::host::color_code(c as u8, n.starts_with(['b', 'B'])));
            }
            "buffersize" | "windowsize" | "windowposition" | "cursorsize" => {}
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "readkey" => {
                let k = crate::host::read_key(!s(a, 0).contains("NoEcho"));
                let g = |p: &str| if let Value::Obj(o) = &k { o.note(p).unwrap_or(Value::Null) } else { Value::Null };
                Some(Ok(obj("System.Management.Automation.Host.KeyInfo", [("VirtualKeyCode", Value::Int(g("Key").as_i64().unwrap_or(0) as i32)), ("Character", g("KeyChar")), ("ControlKeyState", g("Modifiers")), ("KeyDown", Value::Bool(true))])))
            }
            "flushinputbuffer" | "setbuffercontents" => Some(Ok(Value::Empty)),
            _ => None,
        }
    }
    as_any!();
}

/// `$ExecutionContext` of a module, or of the code outside of modules.
pub struct ExecContext(pub Option<Rc<crate::module::Module>>);
impl NativeObj for ExecContext {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.EngineIntrinsics".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Host", "Events", "InvokeProvider", "SessionState", "InvokeCommand"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "host" => Value::native(HostObj),
            "sessionstate" => Value::native(SessionState(self.0.clone())),
            "invokeprovider" => crate::internals::Provider::new(self.0.clone(), ""),
            "invokecommand" => Value::native(InvokeIntrinsics(self.0.clone())),
            _ => return None,
        })
    }
    as_any!();
}

/// The state of a module, or of the code outside of modules.
pub struct SessionState(pub Option<Rc<crate::module::Module>>);

/// Runs `f` where the module, or the code outside of modules, is just now.
fn inside<T>(sh: &mut Shell, m: &Option<Rc<crate::module::Module>>, f: impl FnOnce(&mut Shell) -> T) -> T {
    let home = sh.home(m.as_ref());
    let old = std::mem::replace(&mut sh.scope, home);
    let r = f(sh);
    sh.scope = old;
    r
}

impl NativeObj for SessionState {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.SessionState".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Drive", "Provider", "Path", "PSVariable", "LanguageMode", "UseFullLanguageModeInDebugger", "Scripts", "Applications", "Module", "InvokeProvider", "InvokeCommand"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "path" => Value::native(PathIntrinsics),
            "module" => self.0.clone().map_or(Value::Null, |m| Value::native(crate::members::ModuleObj(m))),
            "invokeprovider" => crate::internals::Provider::new(self.0.clone(), ""),
            "drive" => crate::internals::Provider::new(self.0.clone(), "Drive"),
            "provider" => crate::internals::Provider::new(self.0.clone(), "Provider"),
            "psvariable" => Value::native(VarIntrinsics(self.0.clone())),
            "invokecommand" => Value::native(InvokeIntrinsics(self.0.clone())),
            "languagemode" => enum_value("System.Management.Automation.PSLanguageMode", "FullLanguage"),
            _ => return None,
        })
    }
    fn set(&self, n: &str, _: &Value) -> Option<R<()>> {
        n.eq_ignore_ascii_case("LanguageMode").then_some(Ok(()))
    }
    as_any!();
}

struct PathIntrinsics;
impl NativeObj for PathIntrinsics {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PathIntrinsics".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["CurrentLocation", "CurrentFileSystemLocation"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Combine", "GetUnresolvedProviderPathFromPSPath", "GetResolvedPSPathFromPSPath", "GetResolvedProviderPathFromPSPath", "IsPSAbsolute", "ParseChildName", "ParseParent", "SetLocation"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = |i| s(a, i);
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("get_currentlocation", _) => path_info(sh),
                ("get_currentfilesystemlocation", _) => {
                    let l = sh.locate_path(&sh.fs_location())?;
                    path_object(&l)
                }
                ("getunresolvedproviderpathfrompspath", 1..=3) => Value::string(sh.locate_path(&t(0))?.path),
                ("getresolvedpspathfrompspath", 1) => Value::array(sh.expand_path(&t(0), false, true)?.iter().map(path_object).collect()),
                ("getresolvedproviderpathfrompspath", 2) => Value::strings(sh.expand_path(&t(0), false, true)?.into_iter().map(|l| l.path)),
                ("combine", 2) => Value::string(format!("{}\\{}", t(0).trim_end_matches('\\'), t(1).trim_start_matches('\\'))),
                ("parsechildname", 1) => Value::string(sh.locate_path(&t(0))?.name()),
                ("parseparent", 2) => Value::string(sh.locate_path(&t(0))?.parent().map_or(String::new(), |p| p.display())),
                ("setlocation", 1) => {
                    let l = sh.expand_path(&t(0), false, true)?;
                    if let Some(l) = l.first() {
                        sh.set_location(l);
                    }
                    path_info(sh)
                }
                ("ispsabsolute", 2) => {
                    let d = crate::provider::split_drive(&t(0)).map(|x| x.0.to_string());
                    crate::members::set_ref(a.get(1), Value::opt_str(d.clone()));
                    Value::Bool(d.is_some())
                }
                _ => return crate::members::no_overload(n, a.len()),
            })
        })())
    }
    as_any!();
}

struct VarIntrinsics(Option<Rc<crate::module::Module>>);
impl NativeObj for VarIntrinsics {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSVariableIntrinsics".into()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Get", "GetValue", "Remove", "Set"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let v = s(a, 0);
        let v = v.strip_prefix("global:").or(v.strip_prefix("script:")).unwrap_or(&v);
        inside(sh, &self.0, |sh| Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("get", 1) => Ok(sh.var_object(v).unwrap_or(Value::Null)),
            ("getvalue", 1 | 2) => Ok(sh.get_var(v).unwrap_or_else(|| a.get(1).cloned().unwrap_or(Value::Null))),
            ("set", 2) => sh.set_var(v, a[1].clone()).map(|_| Value::Empty),
            ("remove", 1) => {
                let y = crate::sym::intern(v);
                if let Some(x) = sh.var_scope(y) {
                    x.vars.borrow_mut().remove(y);
                }
                Ok(Value::Empty)
            }
            _ => return None,
        }))
    }
    as_any!();
}

struct InvokeIntrinsics(Option<Rc<crate::module::Module>>);
impl NativeObj for InvokeIntrinsics {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.CommandInvocationIntrinsics".into()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ExpandString", "GetCommand", "GetCommands", "GetCommandName", "InvokeScript", "NewScriptBlock", "GetCmdlet"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = |i| s(a, i);
        if !self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) {
            return None;
        }
        inside(sh, &self.0, |sh| Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("expandstring", 1) => {
                    let q = t(0).replace('"', "`\"");
                    let b = sh.parse(&format!("\"{q}\""), None)?;
                    let mut c = Collect::default();
                    sh.run_block_here(&b, &mut c)?;
                    Value::from_output(c.0)
                }
                ("newscriptblock", 1) => Value::Block(ScriptBlock::new(sh.parse(&t(0), None)?)),
                ("invokescript", 1..) => {
                    let (block, rest) = match a {
                        [Value::Bool(_), Value::Block(b), rest @ ..] => (b.clone(), rest),
                        [Value::Block(b), rest @ ..] => (b.clone(), rest),
                        _ => (ScriptBlock::new(sh.parse(&t(0), None)?), &a[1..]),
                    };
                    let mut c = Collect::default();
                    sh.invoke_block(&block, rest.iter().cloned().map(Arg::Pos).collect(), None, &mut c)?;
                    Value::array(c.0)
                }
                ("getcommand" | "getcmdlet", 1 | 2) => match sh.try_resolve(&t(0))? {
                    Some(c) => CmdInfo::new(c),
                    None => Value::Null,
                },
                ("getcommands", 3) => Value::array(sh.call_command("Get-Command", &[("Name", a[0].clone())], None).unwrap_or_default()),
                _ => return crate::members::no_overload(n, a.len()),
            })
        })()))
    }
    as_any!();
}

/// `$PSStyle.Foreground` and `.Background`.
struct StyleColors(bool);
const COLORS: [(&str, u8); 16] = [
    ("Black", 30), ("Red", 31), ("Green", 32), ("Yellow", 33), ("Blue", 34), ("Magenta", 35), ("Cyan", 36), ("White", 37),
    ("BrightBlack", 90), ("BrightRed", 91), ("BrightGreen", 92), ("BrightYellow", 93), ("BrightBlue", 94), ("BrightMagenta", 95), ("BrightCyan", 96), ("BrightWhite", 97),
];
impl NativeObj for StyleColors {
    fn type_name(&self) -> Rc<str> {
        format!("System.Management.Automation.PSStyle+{}Color", if self.0 { "Background" } else { "Foreground" }).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        COLORS.iter().map(|c| c.0.into()).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["FromRgb"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let c = COLORS.iter().find(|c| c.0.eq_ignore_ascii_case(n))?.1;
        Some(Value::string(format!("\x1b[{}m", if self.0 { c + 10 } else { c })))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !n.eq_ignore_ascii_case("FromRgb") {
            return None;
        }
        Some((|| {
            let x = crate::dotnet::int(sh, a, 0)?;
            if a.len() == 3 {
                for (v, n) in a.iter().zip(["red", "green", "blue"]) {
                    if let Err(Flow::Throw(e)) = sh.convert(v, &crate::types::Ty::Byte) {
                        return throw("System.Management.Automation.MethodException", format!("Cannot convert argument \"{n}\", with value: \"{}\", for \"FromRgb\" to type \"System.Byte\": \"{}\"", v.to_str(), e.message()), "MethodArgumentConversionInvalidCastArgument", "NotSpecified", Value::Null);
                    }
                }
            }
            let (r, g, b) = if a.len() == 3 { (x, crate::dotnet::int(sh, a, 1)?, crate::dotnet::int(sh, a, 2)?) } else { (x >> 16 & 255, x >> 8 & 255, x & 255) };
            Ok(Value::string(format!("\x1b[{};2;{r};{g};{b}m", if self.0 { 48 } else { 38 })))
        })())
    }
    as_any!();
}

/// Codes of `$PSStyle` that cannot be changed.
const SGR: [(&str, u8); 17] = [
    ("Reset", 0), ("BlinkOff", 25), ("Blink", 5), ("BoldOff", 22), ("Bold", 1), ("DimOff", 22), ("Dim", 2), ("HiddenOff", 28), ("Hidden", 8), ("ReverseOff", 27),
    ("Reverse", 7), ("ItalicOff", 23), ("Italic", 3), ("UnderlineOff", 24), ("Underline", 4), ("StrikethroughOff", 29), ("Strikethrough", 9),
];
const PS_STYLE: &str = "System.Management.Automation.PSStyle";
const RENDERING: &str = "System.Management.Automation.OutputRendering";
const PROGRESS_VIEW: &str = "System.Management.Automation.ProgressView";

/// `$PSStyle` and the objects behind its properties.
#[derive(Clone, Copy, PartialEq)]
enum StylePart {
    All,
    Formatting,
    Progress,
    FileInfo,
    Extension,
}
struct StyleObj(StylePart);

/// Codes may not contain anything that would be visible.
fn style_codes(v: &Value) -> R<Rc<str>> {
    let t = v.to_str();
    if crate::host::strip_ansi(&t).is_empty() {
        return Ok(t);
    }
    crate::members::net_err("System.ArgumentException", &format!("The specified string contains printable content when it should only contain ANSI escape sequences: {t}"))
}
fn style_ext(v: &Value) -> R<Rc<str>> {
    let t = v.to_str();
    if t.starts_with('.') {
        return Ok(t);
    }
    crate::members::net_err("System.ArgumentException", "When adding or removing extensions, the extension must start with a period.")
}
/// Names of colours of a part, as places in `STYLES`.
fn style_range(p: StylePart) -> std::ops::Range<usize> {
    match p {
        StylePart::Formatting => 0..11,
        StylePart::Progress => 11..12,
        StylePart::FileInfo => 12..15,
        _ => 0..0,
    }
}
impl StyleObj {
    fn code(&self, n: &str) -> Option<usize> {
        style_range(self.0).find(|i| crate::host::STYLES[*i].0.eq_ignore_ascii_case(n))
    }
}
impl NativeObj for StyleObj {
    fn type_name(&self) -> Rc<str> {
        match self.0 {
            StylePart::All => PS_STYLE.into(),
            StylePart::Formatting => format!("{PS_STYLE}+FormattingData").into(),
            StylePart::Progress => format!("{PS_STYLE}+ProgressConfiguration").into(),
            StylePart::FileInfo => format!("{PS_STYLE}+FileInfoFormatting").into(),
            StylePart::Extension => format!("{PS_STYLE}+FileInfoFormatting+FileExtensionDictionary").into(),
        }
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut o: Vec<Rc<str>> = vec![];
        match self.0 {
            StylePart::All => {
                o.extend(SGR.iter().map(|x| Rc::from(x.0)));
                o.extend(["OutputRendering", "AutoSizeDefaultFormatting", "Formatting", "Progress", "FileInfo", "Foreground", "Background"].map(Rc::from));
            }
            StylePart::Extension => o.push("Keys".into()),
            p => o.extend(style_range(p).map(|i| Rc::from(crate::host::STYLES[i].0))),
        }
        match self.0 {
            StylePart::Progress => o.extend(["MaxWidth", "View", "UseOSCIndicator"].map(Rc::from)),
            StylePart::FileInfo => o.push("Extension".into()),
            _ => {}
        }
        o
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.0 {
            StylePart::All => &["FormatHyperlink"],
            StylePart::Extension => &["Add", "Clear", "ContainsKey", "Remove"],
            _ => &[],
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let st = crate::host::style();
        if let Some(i) = self.code(n) {
            return Some(Value::Str(st.get(i)));
        }
        let l = n.to_ascii_lowercase();
        Some(match (self.0, l.as_str()) {
            (StylePart::All, "outputrendering") => enum_value(RENDERING, ["Host", "PlainText", "Ansi"][st.rendering.get() as usize]),
            (StylePart::All, "autosizedefaultformatting") => Value::Bool(st.auto_size.get()),
            (StylePart::All, "formatting") => Value::native(StyleObj(StylePart::Formatting)),
            (StylePart::All, "progress") => Value::native(StyleObj(StylePart::Progress)),
            (StylePart::All, "fileinfo") => Value::native(StyleObj(StylePart::FileInfo)),
            (StylePart::All, "foreground") => Value::native(StyleColors(false)),
            (StylePart::All, "background") => Value::native(StyleColors(true)),
            (StylePart::All, _) => Value::string(format!("\x1b[{}m", SGR.iter().find(|x| x.0.eq_ignore_ascii_case(n))?.1)),
            (StylePart::Progress, "maxwidth") => Value::Int(st.max_width.get() as i32),
            (StylePart::Progress, "view") => enum_value(PROGRESS_VIEW, ["Minimal", "Classic"][st.view.get() as usize]),
            (StylePart::Progress, "useoscindicator") => Value::Bool(st.osc.get()),
            (StylePart::FileInfo, "extension") => Value::native(StyleObj(StylePart::Extension)),
            (StylePart::Extension, "keys") => Value::strings(st.ext.borrow().iter().map(|e| e.0.as_str())),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let st = crate::host::style();
        if let Some(i) = self.code(n) {
            return Some(style_codes(v).map(|t| st.text.borrow_mut()[i] = t));
        }
        let choice = |ty: &str| match crate::types::to_enum(ty, v) {
            Ok(Value::Enum(_, n)) => Ok(n),
            Ok(_) => Ok(0),
            Err(e) => Err(e),
        };
        Some(match (self.0, n.to_ascii_lowercase().as_str()) {
            (StylePart::All, "outputrendering") => choice(RENDERING).map(|n| st.rendering.set(n)),
            (StylePart::All, "autosizedefaultformatting") => Ok(st.auto_size.set(v.truthy())),
            (StylePart::Progress, "view") => choice(PROGRESS_VIEW).map(|n| st.view.set(n)),
            (StylePart::Progress, "useoscindicator") => Ok(st.osc.set(v.truthy())),
            (StylePart::Progress, "maxwidth") => match v.as_i64() {
                Some(w) if w >= 18 => Ok(st.max_width.set(w)),
                _ => crate::members::net_err("System.ArgumentOutOfRangeException", "The MaxWidth for the Progress rendering must be at least 18 to render correctly. (Parameter 'MaxWidth')"),
            },
            _ => return None,
        })
    }
    fn index(&self, i: &Value) -> Option<Value> {
        (self.0 == StylePart::Extension).then(|| crate::host::style().ext.borrow().iter().find(|e| e.0.eq_ignore_ascii_case(&i.to_str())).map_or(Value::Null, |e| Value::Str(e.1.clone())))
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        (self.0 == StylePart::Extension).then(|| {
            let (k, t) = (style_ext(i)?, style_codes(v)?);
            let st = crate::host::style();
            let mut l = st.ext.borrow_mut();
            match l.iter_mut().find(|e| e.0.eq_ignore_ascii_case(&k)) {
                Some(e) => e.1 = t,
                None => l.push((k.to_string(), t)),
            }
            Ok(())
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let st = crate::host::style();
        let l = n.to_ascii_lowercase();
        match (self.0, l.as_str(), a) {
            (StylePart::All, "formathyperlink", [t, u]) => {
                let u = u.to_str();
                let u = if u.contains("://") && !u.trim_end_matches('/').rsplit("://").next().unwrap().contains('/') { format!("{}/", u.trim_end_matches('/')) } else { u.to_string() };
                Some(Ok(Value::string(format!("\x1b]8;;{u}\x1b\\{}\x1b]8;;\x1b\\", t.to_str()))))
            }
            (StylePart::Extension, "add", [k, v]) => Some((|| {
                let (t, k) = (style_codes(v)?, style_ext(k)?);
                if st.ext.borrow().iter().any(|e| e.0.eq_ignore_ascii_case(&k)) {
                    return crate::members::net_err("System.ArgumentException", &format!("An item with the same key has already been added. Key: {k}"));
                }
                st.ext.borrow_mut().push((k.to_string(), t));
                Ok(Value::Empty)
            })()),
            (StylePart::Extension, "remove", [k]) => Some(style_ext(k).map(|k| {
                st.ext.borrow_mut().retain(|e| !e.0.eq_ignore_ascii_case(&k));
                Value::Empty
            })),
            (StylePart::Extension, "containskey", [k]) => Some(style_ext(k).map(|k| Value::Bool(st.ext.borrow().iter().any(|e| e.0.eq_ignore_ascii_case(&k))))),
            (StylePart::Extension, "clear", []) => {
                st.ext.borrow_mut().clear();
                Some(Ok(Value::Empty))
            }
            _ => None,
        }
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let mut o: Vec<(String, &'static str, String)> = vec![];
        let mut p = |n: &str, t: &str, set: bool| o.push((n.into(), "Property", format!("{t} {n} {{get;{}}}", if set { "set;" } else { "" })));
        match self.0 {
            StylePart::All => {
                SGR.iter().for_each(|x| p(x.0, "string", false));
                p("OutputRendering", RENDERING, true);
                p("AutoSizeDefaultFormatting", "bool", true);
                for (n, t) in [("Formatting", "FormattingData"), ("Progress", "ProgressConfiguration"), ("FileInfo", "FileInfoFormatting"), ("Foreground", "ForegroundColor"), ("Background", "BackgroundColor")] {
                    p(n, &format!("{PS_STYLE}+{t}"), false);
                }
                o.push(("FormatHyperlink".into(), "Method", "string FormatHyperlink(string text, uri link)".into()));
            }
            StylePart::Extension => {
                p("Keys", "System.Collections.Generic.IEnumerable[string]", false);
                for (n, d) in [("Add", "void Add(string extension, string decoration)"), ("Clear", "void Clear()"), ("ContainsKey", "bool ContainsKey(string extension)"), ("Remove", "void Remove(string extension)")] {
                    o.push((n.into(), "Method", d.into()));
                }
                o.push(("Item".into(), "ParameterizedProperty", "string Item(string extension) {get;set;}".into()));
            }
            r => {
                style_range(r).for_each(|i| p(crate::host::STYLES[i].0, "string", true));
                if r == StylePart::Progress {
                    p("MaxWidth", "int", true);
                    p("View", PROGRESS_VIEW, true);
                    p("UseOSCIndicator", "bool", true);
                }
                if r == StylePart::FileInfo {
                    p("Extension", &format!("{PS_STYLE}+FileInfoFormatting+FileExtensionDictionary"), false);
                }
            }
        }
        for (n, d) in [("Equals", "bool Equals(System.Object obj)"), ("GetHashCode", "int GetHashCode()"), ("GetType", "type GetType()"), ("ToString", "string ToString()")] {
            o.push((n.into(), "Method", d.into()));
        }
        Some(o)
    }
    as_any!();
}

pub fn ps_style() -> Value {
    Value::native(StyleObj(StylePart::All))
}

/// `[PSStyle]::MapForegroundColorToEscapeSequence()` and its relatives.
pub fn style_map(n: &str, a: &[Value]) -> Option<R<Value>> {
    let color = |v: &Value, bg: bool| -> R<String> {
        let c = crate::types::to_enum("System.ConsoleColor", v)?.as_i64().unwrap_or(0);
        Ok(crate::host::color_code(c as u8, bg).trim_start_matches("\x1b[").trim_end_matches('m').to_string())
    };
    Some((|| {
        Ok(Value::string(format!(
            "\x1b[{}m",
            match (n.to_ascii_lowercase().as_str(), a) {
                ("mapforegroundcolortoescapesequence", [c]) => color(c, false)?,
                ("mapbackgroundcolortoescapesequence", [c]) => color(c, true)?,
                ("mapcolorpairtoescapesequence", [f, b]) => format!("{};{}", color(f, false)?, color(b, true)?),
                _ => return crate::error::throw("System.Management.Automation.RuntimeException", format!("Method invocation failed because [{PS_STYLE}] does not contain a method named '{n}'."), "MethodNotFound", "InvalidOperation", Value::str(n)),
            }
        )))
    })())
}

impl Shell {
    /// Replaces the command context, e.g. for work done on behalf of a job.
    pub fn plain_ctx(name: &str) -> Rc<CmdCtx> {
        Rc::new(CmdCtx { name: name.into(), common: no_common(), span: (0, 0), lists: None, failed: Default::default() })
    }
    pub fn input_enumerator(&self) -> Value {
        let Some(f) = self.frames.last() else { return Enumerator::new(vec![]) };
        f.cursor.borrow_mut().get_or_insert_with(|| Enumerator::new(f.input.borrow().clone())).clone()
    }
    pub fn no_such<T>(&self, what: &str, name: &str, id: &str) -> R<T> {
        throw("System.Management.Automation.ItemNotFoundException", format!("Cannot find a {what} with the name '{name}'."), id, "ObjectNotFound", Value::str(name))
    }
}
