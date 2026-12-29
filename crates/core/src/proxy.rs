//! Pipelines that a script feeds step by step, and the text of functions that
//! stand in for a command.

use crate::binder::{CmdMeta, ParamMeta, Validate};
use crate::error::throw;
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::members::no_overload;
use crate::pipeline::{Collect, Stepper};
use crate::provider::{param_table, CmdInfo};
use crate::value::{Flow, NativeObj, Value, R};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

// ---- steppable pipelines --------------------------------------------------------------------

/// `System.Management.Automation.SteppablePipeline`
pub struct Steppable {
    make: RefCell<Option<Stepper>>,
    expects: Cell<bool>,
}

impl Steppable {
    /// `{ command ... | command ... }.GetSteppablePipeline()`
    pub fn new(sh: &Shell, b: &Rc<ScriptBlock>) -> R<Value> {
        let bad = |m: &str| throw("System.Management.Automation.PSInvalidOperationException", m, "PSInvalidOperationException", "InvalidOperation", Value::Null);
        const ONE: &str = "Only a script block that contains exactly one pipeline or command can be converted. Expressions or control structures are not permitted. Verify that the script block contains exactly one pipeline or command.";
        let a = &b.ast;
        if a.begin.is_some() || a.process.is_some() || a.dynamic.is_some() || a.clean.is_some() {
            return bad("The script block cannot be converted because it contains more than one clause. Expressions or control structures are not permitted. Verify that the script block contains exactly one pipeline or command.");
        }
        let body = a.end.as_deref().map_or(&[][..], |b| b);
        match body {
            [] => bad("An empty script block cannot be converted. Verify that the script block contains exactly one pipeline or command."),
            [s] => match Stepper::new(sh, b, s) {
                Some(p) => Ok(Value::native(Steppable { make: RefCell::new(Some(p)), expects: Cell::new(false) })),
                None => bad(ONE),
            },
            _ => bad(ONE),
        }
    }

    fn with(&self, sh: &mut Shell, f: impl FnOnce(&mut Stepper, &mut Shell, &mut Collect) -> R<()>) -> R<Value> {
        let Some(mut p) = self.make.borrow_mut().take() else {
            return throw("System.Management.Automation.PSInvalidOperationException", "Cannot perform operation because the pipeline is running or has ended.", "PSInvalidOperationException", "InvalidOperation", Value::Null);
        };
        let mut out = Collect::default();
        let r = f(&mut p, sh, &mut out);
        *self.make.borrow_mut() = Some(p);
        match r {
            Ok(()) => {}
            // What came before the error is not lost.
            Err(Flow::Throw(e)) if out.0.is_empty() => return Err(Flow::Throw(e)),
            Err(e) => return Err(e),
        }
        Ok(if out.0.is_empty() { Value::Empty } else { Value::array(out.0) })
    }
}

impl NativeObj for Steppable {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.SteppablePipeline".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec![]
    }
    fn get(&self, _: &str) -> Option<Value> {
        None
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Begin", "Clean", "Dispose", "End", "Process"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("begin", [x] | [x, _]) => {
                let expects = match x.as_native::<crate::shellobj::PsCmdlet>() {
                    Some(c) => c.frame.expecting_input,
                    None => x.truthy(),
                };
                self.expects.set(expects);
                self.with(sh, |p, sh, o| p.begin(sh, expects, o))
            }
            ("process", [] | [_]) => {
                let v = a.first().cloned().filter(|_| self.expects.get());
                self.with(sh, |p, sh, o| p.process(sh, v, o))
            }
            ("end", []) => self.with(sh, |p, sh, o| p.end(sh, o)),
            ("clean" | "dispose", []) => {
                if let Some(mut p) = self.make.borrow_mut().take() {
                    p.clean(sh);
                }
                Ok(Value::Empty)
            }
            ("begin" | "process" | "end" | "clean" | "dispose", _) => no_overload(n, a.len()),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- links and traits of the commands ---------------------------------------------------------

const LINKS: &str = include_str!("../data/links.tsv");

/// Help link, remoting capability and confirm impact of a built-in command.
fn traits(name: &str) -> Option<(String, &'static str, &'static str)> {
    let l = LINKS.lines().find(|l| l.split('\t').next().is_some_and(|n| n.eq_ignore_ascii_case(name)))?;
    let mut f = l.split('\t').skip(1);
    let link = f.next().unwrap_or("");
    let link = if link.is_empty() { String::new() } else { format!("https://go.microsoft.com/fwlink/?LinkID={link}") };
    let or = |s: Option<&'static str>, d| s.filter(|s| !s.is_empty()).unwrap_or(d);
    Some((link, or(f.next(), "PowerShell"), or(f.next(), "Medium")))
}

pub fn help_uri(name: &str) -> String {
    traits(name).map_or_else(String::new, |t| t.0)
}

pub fn remoting(name: &str) -> &'static str {
    traits(name).map_or("PowerShell", |t| t.1)
}

// ---- command metadata -------------------------------------------------------------------------

/// Parameter types are known by their short names, a script needs more.
fn full_type(ty: String) -> String {
    let (name, rest) = ty.split_at(ty.find('[').unwrap_or(ty.len()));
    if name.contains('.') || crate::types::builtin(name).is_some() {
        return ty;
    }
    let tables = [include_str!("../data/enums.tsv"), include_str!("../data/types.tsv")];
    let full = tables.iter().flat_map(|t| t.lines()).filter_map(|l| l.split('\t').next()).find(|n| n.strip_suffix(name).is_some_and(|p| p.ends_with(['.', '+'])));
    match full.filter(|n| crate::types::builtin(n).is_some()) {
        Some(n) => format!("{n}{rest}"),
        None => format!("System.Object{rest}"),
    }
}

/// `System.Management.Automation.CommandMetadata`
pub struct Metadata {
    name: Rc<str>,
    kind: &'static str,
    meta: Rc<CmdMeta>,
    positional: bool,
    confirm: Option<String>,
    help: String,
}

impl Metadata {
    pub fn new(sh: &mut Shell, v: &Value) -> R<Value> {
        let info = match v.as_native::<CmdInfo>() {
            Some(c) => c,
            None => {
                if v.as_native::<Metadata>().is_some() {
                    return Ok(v.clone());
                }
                return no_overload("new", 1);
            }
        };
        let name = info.name();
        let module = info.module();
        let kind = info.kind();
        let Some(meta) = info.meta(sh)? else { return no_overload("new", 1) };
        let meta = if meta.params.iter().any(|p| p.dynamic) {
            let mut m = (*meta).clone();
            m.params.retain(|p| !p.dynamic);
            Rc::new(m)
        } else {
            meta
        };
        let mut m = Metadata { name: name.clone(), kind, meta, positional: true, confirm: None, help: help_uri(&name) };
        if let crate::pipeline::CommandRef::Function(f) = &info.cmd {
            let arg = |k: &str| f.block.ast.params.as_ref().and_then(|p| p.attrs.iter().find(|a| a.is("CmdletBinding"))).and_then(|a| a.text(k, &f.block.ast.src));
            m.positional = arg("PositionalBinding").is_none_or(|t| !t.eq_ignore_ascii_case("$false"));
            m.confirm = arg("ConfirmImpact").map(|t| t.rsplit(':').next().unwrap_or("").trim_matches(['\'', '"']).to_string());
            m.help = arg("HelpUri").map(|t| t.trim_matches(['\'', '"']).to_string()).unwrap_or_default();
        } else if !module.is_empty() {
            m.name = format!("{module}\\{name}").into();
        }
        Ok(Value::native(m))
    }

    fn any(&self) -> bool {
        self.meta.is_cmdlet || self.meta.advanced
    }
    fn default_set(&self) -> Rc<str> {
        let i = self.meta.default_set.trailing_zeros() as usize;
        self.meta.set_names.get(i).cloned().filter(|_| self.meta.default_set != crate::binder::ALL_SETS).unwrap_or_else(|| "__AllParameterSets".into())
    }
    fn impact(&self) -> String {
        if !self.meta.should_process {
            return if self.any() && !self.meta.is_cmdlet { "Medium" } else { "None" }.into();
        }
        self.confirm.clone().unwrap_or_else(|| traits(self.short()).map_or(if self.meta.high_impact { "High" } else { "Medium" }, |t| t.2).into())
    }
    fn short(&self) -> &str {
        self.name.rsplit('\\').next().unwrap_or(&self.name)
    }

    fn decl(&self) -> String {
        if !self.any() {
            return String::new();
        }
        let mut v = Vec::new();
        let set = self.default_set();
        if &*set != "__AllParameterSets" {
            v.push(format!("DefaultParameterSetName='{}'", single(&set)));
        }
        if self.meta.should_process {
            v.push("SupportsShouldProcess=$true".into());
            v.push(format!("ConfirmImpact='{}'", self.impact()));
        }
        if !self.positional {
            v.push("PositionalBinding=$false".into());
        }
        if !self.help.is_empty() {
            v.push(format!("HelpUri='{}'", single(&self.help)));
        }
        let r = remoting(self.short());
        if r != "PowerShell" {
            v.push(format!("RemotingCapability='{r}'"));
        }
        format!("[CmdletBinding({})]", v.join(", "))
    }

    fn params(&self) -> String {
        let l: Vec<String> = self.meta.params.iter().map(|p| self.param(p)).collect();
        l.join(",\r\n")
    }

    fn param(&self, p: &ParamMeta) -> String {
        let mut o = String::new();
        let mut line = |s: String| {
            o.push_str("\r\n    ");
            o.push_str(&s);
        };
        if self.any() {
            for (i, n) in self.meta.set_names.iter().enumerate().map(|(i, n)| (Some(i), Some(n))).chain([(None, None)]) {
                let hit = p.sets.iter().find(|s| match i {
                    Some(i) => s.mask != crate::binder::ALL_SETS && s.mask & (1 << i) != 0,
                    None => s.mask == crate::binder::ALL_SETS,
                });
                let Some(s) = hit else { continue };
                let mut v = Vec::new();
                if let Some(n) = n {
                    v.push(format!("ParameterSetName='{}'", single(n)));
                }
                if s.mandatory {
                    v.push("Mandatory=$true".into());
                }
                if let Some(x) = s.pos {
                    v.push(format!("Position={x}"));
                }
                for (on, t) in [(s.by_value, "ValueFromPipeline"), (s.by_name, "ValueFromPipelineByPropertyName"), (s.remaining, "ValueFromRemainingArguments")] {
                    if on {
                        v.push(format!("{t}=$true"));
                    }
                }
                if let Some(h) = &p.help {
                    v.push(format!("HelpMessage='{}'", single(h)));
                }
                if !v.is_empty() {
                    line(format!("[Parameter({})]", v.join(", ")));
                }
            }
        }
        if !p.aliases.is_empty() {
            line(format!("[Alias({})]", quoted(&p.aliases)));
        }
        let mut seen: Vec<String> = Vec::new();
        for t in p.validate.iter().filter_map(check) {
            if !seen.contains(&t) {
                line(t.clone());
                seen.push(t);
            }
        }
        for (on, t) in [(p.allow_empty_collection, "AllowEmptyCollection"), (p.allow_empty, "AllowEmptyString"), (p.allow_null, "AllowNull")] {
            if on && !self.meta.is_cmdlet {
                line(format!("[{t}()]"));
            }
        }
        let ty = p.ty.syntax_name();
        line(format!("[{}]", if ty.eq_ignore_ascii_case("Object") { "System.Object".into() } else { full_type(ty) }));
        line(format!("${{{}}}", p.name.replace('`', "``").replace('}', "`}").replace('{', "`{")));
        o
    }

    fn begin(&self) -> String {
        let name = single(&self.name);
        let kind = self.kind;
        let origin = if kind == "Function" { "" } else { "$myInvocation.CommandOrigin" };
        if self.any() {
            return format!(
                "
    try {{
        $outBuffer = $null
        if ($PSBoundParameters.TryGetValue('OutBuffer', [ref]$outBuffer))
        {{
            $PSBoundParameters['OutBuffer'] = 1
        }}

        $wrappedCmd = $ExecutionContext.InvokeCommand.GetCommand('{name}', [System.Management.Automation.CommandTypes]::{kind})
        $scriptCmd = {{& $wrappedCmd @PSBoundParameters }}

        $steppablePipeline = $scriptCmd.GetSteppablePipeline({origin})
        $steppablePipeline.Begin($PSCmdlet)
    }} catch {{
        throw
    }}
"
            );
        }
        format!(
            "
    try {{
        $wrappedCmd = $ExecutionContext.InvokeCommand.GetCommand('{name}', [System.Management.Automation.CommandTypes]::{kind})
        $PSBoundParameters.Add('$args', $args)
        $scriptCmd = {{& $wrappedCmd @PSBoundParameters }}

        $steppablePipeline = $scriptCmd.GetSteppablePipeline({origin})
        $steppablePipeline.Begin($myInvocation.ExpectingInput, $ExecutionContext)
    }} catch {{
        throw
    }}
"
        )
    }

    fn create(&self, help: Option<&str>) -> String {
        let help = help.filter(|h| !h.is_empty()).map_or_else(|| format!("\n.ForwardHelpTargetName {}\n.ForwardHelpCategory {}\n", self.name, self.kind), |h| h.replace("#>", "#`>"));
        lines(&format!("{}\nparam({})\n\nbegin\n{{{}}}\n\nprocess\n{{{PROCESS}}}\n\nend\n{{{END}}}\n\nclean\n{{{CLEAN}}}\n<#\n{help}\n#>\n", self.decl(), self.params(), self.begin()))
    }
}

const PROCESS: &str = "
    try {
        $steppablePipeline.Process($_)
    } catch {
        throw
    }
";
const END: &str = "
    try {
        $steppablePipeline.End()
    } catch {
        throw
    }
";
const CLEAN: &str = "
    if ($null -ne $steppablePipeline) {
        $steppablePipeline.Clean()
    }
";

fn lines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Text for between single quotes.
fn single(s: &str) -> String {
    s.replace('\'', "''")
}

fn quoted(l: &[Rc<str>]) -> String {
    l.iter().map(|s| format!("'{}'", single(s))).collect::<Vec<_>>().join(",")
}

/// A check as an attribute.
fn check(v: &Validate) -> Option<String> {
    Some(match v {
        Validate::Set { values, .. } => format!("[ValidateSet({})]", quoted(values)),
        Validate::Range(a, b) => format!("[ValidateRange({}, {})]", a.to_str(), b.to_str()),
        Validate::RangeKind(k) => format!("[ValidateRange('{k}')]"),
        Validate::Pattern { rx, .. } => format!("[ValidatePattern('{}')]", single(rx)),
        Validate::Length(a, b) => format!("[ValidateLength({a}, {b})]"),
        Validate::Count(a, b) => format!("[ValidateCount({a}, {b})]"),
        Validate::NotNull => "[ValidateNotNull()]".into(),
        Validate::NotNullOrEmpty => "[ValidateNotNullOrEmpty()]".into(),
        Validate::NotNullOrWhiteSpace => "[ValidateNotNullOrWhiteSpace()]".into(),
        Validate::Script { block, .. } => format!("[ValidateScript({{ {} }})]", block.text().trim()),
        Validate::Transform => return None,
    })
}

impl NativeObj for Metadata {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.CommandMetadata".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Name", "CommandType", "DefaultParameterSetName", "SupportsShouldProcess", "SupportsPaging", "PositionalBinding", "SupportsTransactions", "HelpUri", "RemotingCapability", "ConfirmImpact", "Parameters"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(self.short()),
            "commandtype" => Value::Null,
            "defaultparametersetname" => Value::Str(self.default_set()),
            "supportsshouldprocess" => Value::Bool(self.meta.should_process),
            "supportspaging" | "supportstransactions" => Value::Bool(false),
            "positionalbinding" => Value::Bool(self.positional),
            "helpuri" => Value::str(&self.help),
            "remotingcapability" => crate::types::enum_value("System.Management.Automation.RemotingCapability", remoting(self.short())),
            "confirmimpact" => crate::types::enum_value("System.Management.Automation.ConfirmImpact", &self.impact()),
            "parameters" => {
                let v = param_table(&self.meta);
                if let Value::Hash(h) = &v {
                    for (p, _) in crate::binder::COMMON_PARAMS {
                        h.remove(&Value::str(p));
                    }
                }
                v
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `[System.Management.Automation.ProxyCommand]::...`
pub fn proxy(sh: &mut Shell, n: &str, a: &[Value]) -> Option<R<Value>> {
    let n = n.to_ascii_lowercase();
    if !matches!(n.as_str(), "create" | "getcmdletbindingattribute" | "getparamblock" | "getbegin" | "getprocess" | "getend" | "getclean" | "getdynamicparam") {
        return None;
    }
    Some((|| {
        let v = match a.first() {
            Some(v) if !v.is_null() => Metadata::new(sh, v)?,
            _ => return throw("System.ArgumentNullException", "Cannot process argument because the value of argument \"commandMetadata\" is null. Change the value of argument \"commandMetadata\" to a non-null value.", "ArgumentNullException", "InvalidArgument", Value::Null),
        };
        let m = v.as_native::<Metadata>().unwrap();
        Ok(Value::string(match n.as_str() {
            "create" => m.create(a.get(1).map(|h| h.to_str()).as_deref()),
            "getcmdletbindingattribute" => m.decl(),
            "getparamblock" => m.params(),
            "getbegin" => lines(&m.begin()),
            "getprocess" => lines(PROCESS),
            "getend" => lines(END),
            "getclean" => lines(CLEAN),
            _ => String::new(),
        }))
    })())
}
