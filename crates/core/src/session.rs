//! Creating a session: built-in variables, drives, aliases, and the
//! automatic variables that are computed when they are read.

use crate::binder;
use crate::error::{invocation_info, throw, Position};
use crate::interp::*;
use crate::pipeline::CommandRef;
use crate::provider::{self, Drive};
use crate::script::ScriptBlock;
use crate::state::{Extensions, State};
use crate::sym::intern;
use crate::types::{enum_value, Ty};
use crate::value::*;
use std::cell::RefCell;
use std::rc::Rc;

/// Aliases that exist in every session. The second list is Windows only.
const ALIASES: &str = "?=Where-Object %=ForEach-Object ac=Add-Content cd=Set-Location chdir=Set-Location clc=Clear-Content clear=Clear-Host clhy=Clear-History cli=Clear-Item clp=Clear-ItemProperty cls=Clear-Host clv=Clear-Variable copy=Copy-Item cpi=Copy-Item cvpa=Convert-Path dbp=Disable-PSBreakpoint del=Remove-Item dir=Get-ChildItem ebp=Enable-PSBreakpoint echo=Write-Output epal=Export-Alias epcsv=Export-Csv erase=Remove-Item etsn=Enter-PSSession exsn=Exit-PSSession fc=Format-Custom fhx=Format-Hex fl=Format-List foreach=ForEach-Object ft=Format-Table fw=Format-Wide gal=Get-Alias gbp=Get-PSBreakpoint gc=Get-Content gci=Get-ChildItem gcm=Get-Command gcs=Get-PSCallStack gdr=Get-PSDrive gerr=Get-Error ghy=Get-History gi=Get-Item gjb=Get-Job gl=Get-Location gm=Get-Member gmo=Get-Module gp=Get-ItemProperty gps=Get-Process gpv=Get-ItemPropertyValue group=Group-Object gsn=Get-PSSession gtz=Get-TimeZone gu=Get-Unique gv=Get-Variable h=Get-History history=Get-History icm=Invoke-Command iex=Invoke-Expression ihy=Invoke-History ii=Invoke-Item ipal=Import-Alias ipcsv=Import-Csv ipmo=Import-Module irm=Invoke-RestMethod iwr=Invoke-WebRequest kill=Stop-Process man=help md=mkdir measure=Measure-Object mi=Move-Item move=Move-Item mp=Move-ItemProperty nal=New-Alias ndr=New-PSDrive ni=New-Item nmo=New-Module nsn=New-PSSession nv=New-Variable oh=Out-Host popd=Pop-Location ps=Get-Process pushd=Push-Location pwd=Get-Location r=Invoke-History rbp=Remove-PSBreakpoint rcjb=Receive-Job rcsn=Receive-PSSession rd=Remove-Item rdr=Remove-PSDrive ren=Rename-Item ri=Remove-Item rjb=Remove-Job rmo=Remove-Module rni=Rename-Item rnp=Rename-ItemProperty rp=Remove-ItemProperty rsn=Remove-PSSession rv=Remove-Variable rvpa=Resolve-Path sajb=Start-Job sal=Set-Alias saps=Start-Process sbp=Set-PSBreakpoint select=Select-Object set=Set-Variable si=Set-Item sl=Set-Location sls=Select-String sp=Set-ItemProperty spjb=Stop-Job spps=Stop-Process sv=Set-Variable type=Get-Content where=Where-Object wjb=Wait-Job";
const WIN_ALIASES: &str = "cat=Get-Content clear=Clear-Host compare=Compare-Object cp=Copy-Item cpp=Copy-ItemProperty diff=Compare-Object dnsn=Disconnect-PSSession cnsn=Connect-PSSession gcb=Get-Clipboard gin=Get-ComputerInfo gsv=Get-Service ls=Get-ChildItem mount=New-PSDrive mv=Move-Item ogv=Out-GridView rm=Remove-Item rmdir=Remove-Item sasv=Start-Service scb=Set-Clipboard shcm=Show-Command sleep=Start-Sleep sort=Sort-Object spsv=Stop-Service start=Start-Process stz=Set-TimeZone tee=Tee-Object write=Write-Output";

/// The command behind an alias that the shell defines itself.
pub fn builtin_alias(name: &str) -> Option<&'static str> {
    let win = if cfg!(windows) { WIN_ALIASES } else { "" };
    ALIASES.split(' ').chain(win.split(' ')).filter_map(|p| p.rsplit_once('=')).find(|p| p.0.eq_ignore_ascii_case(name)).map(|p| p.1)
}

pub const PROMPT: &str = r#""PS $($ExecutionContext.SessionState.Path.CurrentLocation)$('>' * ($NestedPromptLevel + 1)) ""#;

impl Shell {
    pub fn new() -> Shell {
        let global = Scope::new(ScopeKind::Global, None);
        let mut sh = Shell {
            scope: global.clone(),
            global,
            syms: Shell::sym_init(),
            namespaces: RefCell::new(vec!["System".into()]),
            last_ok: true,
            errors: Rc::new(PsArray { kind: ArrKind::ArrayList, elem: Ty::Object, items: RefCell::new(vec![]) }),
            frames: vec![],
            src: crate::ast::Source::new("", None),
            span: (0, 0),
            in_try: 0,
            depth: 0,
            cmd: Rc::new(CmdCtx { name: "".into(), common: binder::no_common(), span: (0, 0), lists: None, failed: Default::default() }),
            streams: Rc::new([Target::Host, Target::Host, Target::Host, Target::Host, Target::Host, Target::Host, Target::Host]),
            host: crate::host::Host::new(),
            modules: vec![],
            cmdlets: Default::default(),
            tracing: false,
            state: State::new(),
            ext: Extensions::default(),
        };
        sh.ext.providers = vec![
            Rc::new(provider::FileSystem),
            Rc::new(provider::Environment),
            Rc::new(provider::Variable),
            Rc::new(provider::FunctionProvider),
            Rc::new(provider::AliasProvider),
        ];
        #[cfg(windows)]
        {
            sh.ext.providers.insert(1, Rc::new(provider::registry::Registry));
            sh.ext.statics.push(Rc::new(provider::registry::statics));
        }
        sh.ext.provider_get = Some(Rc::new(|sh, p| {
            let l = sh.locate_path(p)?;
            if !l.prov.clone().exists(sh, &l.path) {
                return Ok(Value::Null);
            }
            l.prov.clone().get_content(sh, &l)
        }));
        sh.ext.provider_set = Some(Rc::new(|sh, p, v| {
            let l = sh.locate_path(p)?;
            l.prov.clone().set_content(sh, &l, v.to_vec())
        }));
        sh.init_drives();
        sh.init_vars();
        sh.init_aliases();
        sh
    }

    fn init_drives(&mut self) {
        let mut d = Vec::with_capacity(16);
        for r in provider::logical_drives() {
            let n = r.trim_end_matches(":\\").to_string();
            d.push(Drive::new(&n, "FileSystem", &r));
        }
        d.push(Drive::new("Alias", "Alias", ""));
        d.push(Drive::new("Env", "Environment", ""));
        d.push(Drive::new("Function", "Function", ""));
        d.push(Drive::new("Variable", "Variable", ""));
        if cfg!(windows) {
            let mut k = Drive::new("HKCU", "Registry", "HKEY_CURRENT_USER");
            k.description = "The software settings for the current user".into();
            d.push(k);
            let mut k = Drive::new("HKLM", "Registry", "HKEY_LOCAL_MACHINE");
            k.description = "The configuration settings for the local computer".into();
            d.push(k);
        }
        let t = crate::dotnet::statics::temp_dir();
        d.push(Drive::new("Temp", "FileSystem", &t));
        self.state.drives = d;
    }

    /// Defines a global variable with options.
    pub fn define(&mut self, name: &str, v: Value, f: impl FnOnce(&mut VarOpts)) {
        let mut o = VarOpts { description: "".into(), ..Default::default() };
        f(&mut o);
        let sym = intern(name);
        self.global.put(sym, v);
        let mut t = self.global.vars.borrow_mut();
        if let Some(i) = t.slot(sym) {
            t.vars[i].opts = Some(Box::new(o));
        }
    }

    fn init_vars(&mut self) {
        let g = self.global.clone();
        let put = |n: &str, v: Value| g.put(intern(n), v);
        let pref = |n: &str| enum_value("System.Management.Automation.ActionPreference", n);
        // Assigned text becomes a value of the enumeration.
        let typed = |n: &str, v: Value| {
            let ty = if let Value::Enum(d, _) = &v { Some(crate::types::Ty::Enum(d.clone())) } else { None };
            g.put(intern(n), v);
            let mut t = g.vars.borrow_mut();
            if let Some(i) = t.slot(intern(n)) {
                t.vars[i].opts = Some(Box::new(VarOpts { ty, description: "".into(), ..Default::default() }));
            }
        };
        for (n, v) in [("ErrorActionPreference", "Continue"), ("WarningPreference", "Continue"), ("InformationPreference", "SilentlyContinue"), ("VerbosePreference", "SilentlyContinue"), ("DebugPreference", "SilentlyContinue"), ("ProgressPreference", "Continue")] {
            typed(n, pref(v));
        }
        typed("ConfirmPreference", enum_value("System.Management.Automation.ConfirmImpact", "High"));
        put("WhatIfPreference", Value::Bool(false));
        typed("ErrorView", enum_value("System.Management.Automation.ErrorView", "ConciseView"));
        put("FormatEnumerationLimit", Value::Int(4));
        put("MaximumHistoryCount", Value::Int(4096));
        let at = g.vars.borrow().slot(intern("MaximumHistoryCount"));
        if let Some(i) = at {
            let range = crate::binder::Validate::Range(Value::Int(1), Value::Int(32767));
            g.vars.borrow_mut().vars[i].opts = Some(Box::new(VarOpts { validate: vec![range], description: "".into(), ..Default::default() }));
        }
        put("PSDefaultParameterValues", Value::hash(PsHash::table()));
        put("PSModuleAutoLoadingPreference", Value::str("All"));
        put("PSNativeCommandArgumentPassing", Value::str("Windows"));
        put("PSNativeCommandUseErrorActionPreference", Value::Bool(false));
        put("PSSessionConfigurationName", Value::str("http://schemas.microsoft.com/powershell/Microsoft.PowerShell"));
        put("PSEmailServer", Value::str(""));
        put("PSSessionApplicationName", Value::str("wsman"));
        put("OutputEncoding", Value::native(crate::dotnet::EncodingObj(crate::encoding::Enc::Utf8)));
        put("NestedPromptLevel", Value::Int(0));
        put("StackTrace", Value::str(""));
        put("$", Value::str(""));
        put("^", Value::str(""));
        put("Error", Value::Array(self.errors.clone()));

        let fixed = |o: &mut VarOpts| {
            o.constant = true;
            o.all_scope = true;
        };
        let home = crate::state::home();
        self.define("HOME", Value::str(&home), |o| {
            o.readonly = true;
            o.all_scope = true;
        });
        let ps_home = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned())).unwrap_or_default();
        self.define("PSHOME", Value::string(ps_home), fixed);
        self.define("PID", Value::Int(std::process::id() as i32), fixed);
        self.define("ShellId", Value::str("Microsoft.PowerShell"), fixed);
        self.define("PSEdition", Value::str("Core"), fixed);
        self.define("IsWindows", Value::Bool(cfg!(windows)), fixed);
        self.define("IsLinux", Value::Bool(cfg!(target_os = "linux")), fixed);
        self.define("IsMacOS", Value::Bool(cfg!(target_os = "macos")), fixed);
        self.define("IsCoreCLR", Value::Bool(true), fixed);
        self.define("EnabledExperimentalFeatures", Value::typed_array(Ty::String, vec![]), fixed);

        // `RUSTYSHELL_HOME` moves the profiles of the user, for tests and
        // portable installations.
        let dir = match std::env::var("RUSTYSHELL_HOME") {
            Ok(d) if !d.is_empty() => d.trim_end_matches('\\').to_string(),
            _ => format!("{}\\RustyShell", provider::documents().unwrap_or(home)),
        };
        let p = Value::string(format!("{dir}\\Microsoft.PowerShell_profile.ps1"));
        let Value::Str(cur) = &p else { unreachable!() };
        put("PROFILE", {
            let o = PsObject::custom();
            *o.base.borrow_mut() = Value::Str(cur.clone());
            *o.types.borrow_mut() = Rc::from([Rc::from("System.String"), Rc::from("System.Object")]);
            let here = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned())).unwrap_or_default();
            o.add("AllUsersAllHosts", Value::string(format!("{here}\\profile.ps1")));
            o.add("AllUsersCurrentHost", Value::string(format!("{here}\\Microsoft.PowerShell_profile.ps1")));
            o.add("CurrentUserAllHosts", Value::string(format!("{dir}\\profile.ps1")));
            o.add("CurrentUserCurrentHost", p.clone());
            Value::Obj(Rc::new(o))
        });
    }

    fn init_aliases(&mut self) {
        let mut m = rustc_hash::FxHashMap::default();
        for (list, _) in [(ALIASES, 0), (if cfg!(windows) { WIN_ALIASES } else { "" }, 1)] {
            for a in list.split_whitespace() {
                // `?` and `%` are names, so split at the last sign before the target.
                let (n, t) = a.rsplit_once('=').unwrap();
                let ro = matches!(n, "?" | "%" | "foreach" | "where" | "select" | "ac" | "clc" | "clhy" | "cli" | "clp" | "clv" | "cnsn" | "compare" | "cpi" | "cpp" | "cvpa" | "dbp" | "diff" | "dnsn" | "ebp" | "epal" | "epcsv" | "fc" | "fl" | "ft" | "fw" | "gal" | "gbp" | "gc" | "gci" | "gcm" | "gcs" | "gdr" | "gerr" | "ghy" | "gi" | "gl" | "gm" | "gmo" | "gp" | "gps" | "gpv" | "group" | "gsv" | "gu" | "gv" | "iex" | "ihy" | "ii" | "ipal" | "ipcsv" | "ipmo" | "irm" | "iwr" | "measure" | "mi" | "mp" | "nal" | "ndr" | "ni" | "nmo" | "nv" | "ogv" | "oh" | "rbp" | "rcsn" | "rdr" | "ri" | "rmo" | "rni" | "rnp" | "rp" | "rv" | "rvpa" | "sal" | "saps" | "sasv" | "sbp" | "shcm" | "si" | "sl" | "sleep" | "sort" | "sp" | "spps" | "spsv" | "start" | "sv" | "tee" | "write");
                let name: Rc<str> = n.into();
                m.insert(name.clone(), Alias { name, target: t.into(), readonly: ro, constant: false, description: "".into(), module: "".into() });
            }
        }
        *self.global.aliases.borrow_mut() = Some(Box::new(m));
    }

    /// `$PSVersionTable`
    pub fn version_table() -> Value {
        let h = PsHash::ordered();
        let (a, b, c) = crate::PS_VERSION;
        let ver = |s: &str| crate::dotnet::parse_native("System.Version", s).unwrap();
        h.set_str("PSVersion", crate::dotnet::parse_native("System.Management.Automation.SemanticVersion", &format!("{a}.{b}.{c}")).unwrap());
        h.set_str("PSEdition", Value::str("Core"));
        h.set_str("Implementation", Value::string(format!("RustyShell {}", crate::VERSION)));
        h.set_str("OS", Value::string(crate::dotnet::statics::os_version_string()));
        h.set_str("Platform", Value::str(if cfg!(windows) { "Win32NT" } else { "Unix" }));
        h.set_str("PSCompatibleVersions", Value::array(["1.0", "2.0", "3.0", "4.0", "5.0", "5.1", "6.0", "7.0"].iter().map(|v| ver(v)).collect()));
        h.set_str("PSRemotingProtocolVersion", ver("2.3"));
        h.set_str("SerializationVersion", ver("1.1.0.1"));
        h.set_str("WSManStackVersion", ver("3.0"));
        Value::hash(h)
    }

    /// Innermost function or script frame.
    fn frame(&self) -> Option<Rc<Frame>> {
        self.frames.last().cloned()
    }

    /// Variables whose value depends on where they are read.
    pub fn auto_var(&mut self, sym: u32, name: &str) -> Option<Value> {
        if sym == self.syms.question {
            return Some(Value::Bool(self.last_ok));
        }
        Some(match name.to_ascii_lowercase().as_str() {
            "pwd" => crate::shellobj::path_info(self),
            "psscriptroot" | "pscommandpath" => {
                let f = self.src.file.clone().or_else(|| self.frame().and_then(|f| f.block.source().file.clone()));
                let f = f.unwrap_or_else(|| "".into());
                if name.eq_ignore_ascii_case("PSCommandPath") {
                    Value::Str(f)
                } else {
                    Value::string(std::path::Path::new(&*f).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())
                }
            }
            "psboundparameters" => {
                let h = PsHash::new(HashKind::Dictionary);
                if let Some(f) = self.frame() {
                    if let Some(b) = &*f.bound.borrow() {
                        for (p, v) in b.meta.params.iter().zip(&b.vals) {
                            if let Some(v) = v {
                                let v = if p.is_switch && matches!(v, Value::Bool(_)) { Value::native(crate::script::SwitchParam(v.truthy())) } else { v.clone() };
                                h.set_str(&p.name, v);
                            }
                        }
                    }
                    let c = &f.common;
                    for (n, v) in [("Verbose", c.verbose), ("Debug", c.debug), ("WhatIf", c.what_if), ("Confirm", c.confirm)] {
                        if let Some(b) = v {
                            h.set_str(n, Value::native(crate::script::SwitchParam(b)));
                        }
                    }
                    if let Some(a) = c.error_action {
                        h.set_str("ErrorAction", enum_value("System.Management.Automation.ActionPreference", &format!("{a:?}")));
                    }
                }
                self.bound_table(h)
            }
            "myinvocation" => self.my_invocation(),
            "pscmdlet" => {
                // Like every variable it is visible in the scopes below.
                let f = self.frames.iter().rev().find(|f| f.bound.borrow().as_ref().is_some_and(|b| b.meta.advanced) && f.scope.reaches(&self.scope))?.clone();
                Value::native(crate::shellobj::PsCmdlet { frame: f })
            }
            "input" => self.input_enumerator(),
            "psversiontable" => {
                let v = Shell::version_table();
                self.define("PSVersionTable", v.clone(), |o| {
                    o.constant = true;
                    o.all_scope = true;
                });
                v
            }
            "psculture" => Value::str(&crate::culture::current().name),
            "psuiculture" => Value::str(&crate::culture::ui().name),
            "host" => Value::native(crate::shellobj::HostObj),
            "executioncontext" => Value::native(crate::shellobj::ExecContext(self.current_module())),
            "psstyle" => {
                let v = crate::shellobj::ps_style();
                self.global.put(sym, v.clone());
                v
            }
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "null" => Value::Null,
            _ => return None,
        })
    }

    fn my_invocation(&mut self) -> Value {
        let f = self.frame();
        // `Frame::src` is the text of the caller.
        let p = Position { src: f.as_ref().map_or_else(|| self.src.clone(), |f| f.src.clone()), span: f.as_ref().map_or(self.span, |f| f.call_span) };
        // The position belongs to the caller's text; drop it if it does not fit.
        let span = if p.span.1 as usize <= p.src.text.len() && p.src.text.is_char_boundary(p.span.0 as usize) && p.src.text.is_char_boundary(p.span.1 as usize) { p.span } else { (0, 0) };
        let p = Position { src: p.src, span };
        let v = invocation_info(&p, f.as_ref().map(|f| f.name.clone()));
        if let (Value::Obj(o), Some(f)) = (&v, &f) {
            let cmd = match (&f.func, f.is_script, &f.block.source().file) {
                (Some(x), ..) => provider::CmdInfo::new(CommandRef::Function(x.clone())),
                (None, script, Some(file)) if script || f.scope.kind == ScopeKind::Module => provider::CmdInfo::new(CommandRef::Script(file.clone())),
                _ => obj("System.Management.Automation.ScriptInfo", [("Name", Value::Str(f.name.clone())), ("CommandType", Value::str("Script")), ("Definition", Value::str(f.block.text())), ("ScriptBlock", Value::Block(f.block.clone()))]),
            };
            let own = |k: &str, v: Value| o.members.borrow_mut().set(k.into(), Member::Prop(v));
            own("MyCommand", cmd);
            own("BoundParameters", self.auto_var(0, "PSBoundParameters").unwrap_or(Value::Null));
            own("UnboundArguments", f.scope.get(self.syms.args).unwrap_or_else(|| Value::array(vec![])));
            own("ExpectingInput", Value::Bool(f.expecting_input));
            own("CommandOrigin", Value::str(if self.frames.len() == 1 { "Runspace" } else { "Internal" }));
            own("PipelineLength", Value::Int(1));
            own("PipelinePosition", Value::Int(1));
            own("DisplayScriptPosition", Value::Null);
            own("HistoryId", Value::Long(self.state.history.len() as i64 + 1));
        }
        v
    }

    /// Asks for a missing mandatory parameter.
    pub fn prompt_param(&mut self, name: &str, ty: &Ty) -> R<Value> {
        use std::io::IsTerminal;
        if !self.host.interactive || self.host.noninteractive || !std::io::stdin().is_terminal() {
            return throw(
                "System.Management.Automation.ParameterBindingException",
                format!("Cannot process command because of one or more missing mandatory parameters: {name}."),
                "MissingMandatoryParameter",
                "InvalidArgument",
                Value::Null,
            );
        }
        if matches!(ty, Ty::Named(n) if &**n == "System.Security.SecureString") {
            let s = self.host.read_secret(&format!("{name}: ")).unwrap_or_default();
            return Ok(Value::native(crate::dotnet::Secure::new(&s)));
        }
        if let Ty::Array(_) = ty {
            let mut v = Vec::new();
            loop {
                match self.host.read_line(&format!("{name}[{}]: ", v.len())) {
                    Some(l) if !l.is_empty() => v.push(Value::string(l)),
                    _ => return Ok(Value::array(v)),
                }
            }
        }
        Ok(Value::opt_str(self.host.read_line(&format!("{name}: "))))
    }

    /// Sleeps in small steps so that Ctrl+C works.
    pub fn sleep(&mut self, ms: u64) -> R<()> {
        crate::host::flush();
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        loop {
            self.check_interrupt()?;
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
        }
    }

    /// Runs a block with `$_` and arguments and returns everything it wrote.
    pub fn block_output(&mut self, sb: &Rc<ScriptBlock>, item: Option<Value>, args: &[Value]) -> R<Vec<Value>> {
        let mut c = crate::pipeline::Collect::default();
        self.run_block_with(sb, item, args, &mut c)?;
        Ok(c.0)
    }
}

/// `$PSBoundParameters` of running functions: the table scripts see and the
/// values of the binder it was last matched with.
#[derive(Default)]
struct BoundTables(std::cell::RefCell<Vec<(std::rc::Weak<crate::interp::Frame>, Rc<PsHash>, PsHash)>>);

impl Shell {
    /// Hands out the same table for each use in a function, so that changes
    /// of the script stay. Pipeline input updates its entries.
    fn bound_table(&mut self, now: PsHash) -> Value {
        let Some(f) = self.frame() else { return Value::hash(now) };
        let t = self.ext.get::<BoundTables>("$PSBoundParameters");
        let mut l = t.0.borrow_mut();
        l.retain(|e| e.0.strong_count() > 0);
        if let Some(e) = l.iter_mut().find(|e| std::ptr::eq(e.0.as_ptr(), Rc::as_ptr(&f))) {
            // Switches are made anew each time.
            let same = |a: &Value, b: &Value| a.same(b) || matches!((a.as_native::<crate::script::SwitchParam>(), b.as_native::<crate::script::SwitchParam>()), (Some(a), Some(b)) if a.0 == b.0);
            for (k, v) in now.entries() {
                if !e.2.get(&k).is_some_and(|old| same(&old, &v)) {
                    e.1.set(k, v);
                }
            }
            for k in e.2.keys().into_iter().filter(|k| !now.contains(k)) {
                e.1.remove(&k);
            }
            e.2 = now;
            return Value::Hash(e.1.clone());
        }
        let own = PsHash::new(HashKind::Dictionary);
        for (k, v) in now.entries() {
            own.set(k, v);
        }
        let own = Rc::new(own);
        l.push((Rc::downgrade(&f), own.clone(), now));
        Value::Hash(own)
    }
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    /// Returns to the prompt state after an error or Ctrl+C unwound the
    /// interpreter.
    pub fn fresh_scope(&mut self) {
        self.reset_state();
        self.scope = Scope::new(ScopeKind::Function, Some(self.global.clone()));
    }

    /// Returns to the top level after an error or interrupt.
    pub fn reset(&mut self) {
        self.reset_state();
        self.streams = Rc::new([Target::Host, Target::Host, Target::Host, Target::Host, Target::Host, Target::Host, Target::Host]);
    }

    fn reset_state(&mut self) {
        self.scope = self.global.clone();
        self.frames.clear();
        self.in_try = 0;
        self.depth = 0;
        self.state.returning = false;
        self.state.pipelines.clear();
        self.state.stop_depth = None;
        self.cmd = Shell::plain_ctx("");
    }
}
