//! Parameter metadata and argument binding, shared by cmdlets and functions.

use crate::ast::{BlockAst, ExprKind};
use crate::error::{throw, ErrorRecord};
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::text::{self, wild_match};
use crate::types::Ty;
use crate::value::*;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone)]
pub enum Validate {
    Set { values: Vec<Rc<str>>, case: bool, msg: Option<Rc<str>> },
    Range(Value, Value),
    RangeKind(Rc<str>),
    Pattern { rx: Rc<str>, opts: u32, msg: Option<Rc<str>> },
    Length(i64, i64),
    Count(i64, i64),
    NotNull,
    NotNullOrEmpty,
    NotNullOrWhiteSpace,
    Script { block: Rc<ScriptBlock>, msg: Option<Rc<str>> },
    Transform,
}

/// One bit per parameter set; `Where-Object` has more than 32.
pub type SetMask = u64;
pub const ALL_SETS: SetMask = SetMask::MAX;

#[derive(Clone, Copy)]
pub struct SetInfo {
    /// Bit mask of parameter sets this entry applies to.
    pub mask: SetMask,
    pub pos: Option<i32>,
    pub mandatory: bool,
    pub by_value: bool,
    pub by_name: bool,
    pub remaining: bool,
}

#[derive(Clone)]
pub struct ParamMeta {
    pub name: Rc<str>,
    pub sym: u32,
    pub ty: Ty,
    pub aliases: Vec<Rc<str>>,
    pub sets: Vec<SetInfo>,
    pub mask: SetMask,
    pub validate: Vec<Validate>,
    pub allow_null: bool,
    pub allow_empty: bool,
    pub allow_empty_collection: bool,
    pub is_switch: bool,
    /// Index into the param block for the default value.
    pub ast: Option<usize>,
    pub hidden: bool,
    /// Decided when the command is called, not part of its definition.
    pub dynamic: bool,
    pub help: Option<Rc<str>>,
    pub completions: Vec<Rc<str>>,
    pub completer: Option<Rc<ScriptBlock>>,
}

impl ParamMeta {
    pub fn in_set(&self, valid: SetMask) -> impl Iterator<Item = &SetInfo> {
        self.sets.iter().filter(move |s| s.mask & valid != 0)
    }
    pub fn mandatory(&self, valid: SetMask) -> bool {
        self.in_set(valid).any(|s| s.mandatory)
    }
}

#[derive(Clone)]
pub struct CmdMeta {
    pub name: Rc<str>,
    pub module: Rc<str>,
    pub params: Vec<ParamMeta>,
    pub set_names: Vec<Rc<str>>,
    pub default_set: SetMask,
    /// Has `[CmdletBinding()]` or `[Parameter()]`, so extra arguments are errors.
    pub advanced: bool,
    pub should_process: bool,
    pub high_impact: bool,
    pub output: Vec<Rc<str>>,
    /// Sole by-value pipeline parameter that takes any object.
    pub fast_input: Option<usize>,
    pub is_cmdlet: bool,
}

#[derive(Clone, Default)]
pub struct Common {
    pub verbose: Option<bool>,
    pub debug: Option<bool>,
    pub error_action: Option<Pref>,
    pub warning_action: Option<Pref>,
    pub information_action: Option<Pref>,
    pub progress_action: Option<Pref>,
    pub error_var: Option<Rc<str>>,
    pub warning_var: Option<Rc<str>>,
    pub information_var: Option<Rc<str>>,
    pub out_var: Option<Rc<str>>,
    pub pipeline_var: Option<Rc<str>>,
    pub what_if: Option<bool>,
    pub confirm: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pref {
    SilentlyContinue,
    Stop,
    Continue,
    Inquire,
    Ignore,
    Break,
}

impl Pref {
    pub fn parse(v: &Value) -> Option<Pref> {
        if let Value::Enum(_, n) = v {
            return Some(match n {
                0 => Pref::SilentlyContinue,
                1 => Pref::Stop,
                2 => Pref::Continue,
                3 => Pref::Inquire,
                4 => Pref::Ignore,
                _ => Pref::Break,
            });
        }
        if let Some(n) = v.as_i64() {
            return [Pref::SilentlyContinue, Pref::Stop, Pref::Continue, Pref::Inquire, Pref::Ignore].get(n as usize).copied();
        }
        let s = v.to_str().trim().to_ascii_lowercase();
        let all = [
            ("suspend", Pref::Break),
            ("silentlycontinue", Pref::SilentlyContinue),
            ("stop", Pref::Stop),
            ("continue", Pref::Continue),
            ("inquire", Pref::Inquire),
            ("ignore", Pref::Ignore),
            ("break", Pref::Break),
        ];
        // Unique beginnings are enough.
        all.iter().find(|(n, _)| *n == s).or_else(|| {
            let mut c = all.iter().filter(|(n, _)| !s.is_empty() && n.starts_with(&*s));
            c.next().filter(|_| c.next().is_none())
        }).map(|x| x.1)
    }
}

pub const COMMON_PARAMS: [(&str, &str); 15] = [
    ("Verbose", "vb"),
    ("Debug", "db"),
    ("ErrorAction", "ea"),
    ("WarningAction", "wa"),
    ("InformationAction", "infa"),
    ("ProgressAction", "proga"),
    ("ErrorVariable", "ev"),
    ("WarningVariable", "wv"),
    ("InformationVariable", "iv"),
    ("OutVariable", "ov"),
    ("OutBuffer", "ob"),
    ("PipelineVariable", "pv"),
    ("WhatIf", "wi"),
    ("Confirm", "cf"),
    ("UseTransaction", "usetx"),
];

#[derive(Clone)]
pub enum Arg {
    Pos(Value),
    /// A number whose text differs from how its value prints, such as `1.0`.
    Num(Value, Rc<str>),
    Named { name: Rc<str>, value: Option<Value> },
}

/// Bound arguments of one command invocation.
pub struct Bound {
    pub meta: Rc<CmdMeta>,
    pub vals: Vec<Option<Value>>,
    /// Bits of parameters given on the command line.
    pub explicit: Vec<bool>,
    pub delayed: Vec<(usize, Rc<ScriptBlock>)>,
    pub common: Rc<Common>,
    /// Unbound arguments (`$args`).
    pub rest: Vec<Value>,
    pub valid: SetMask,
}

thread_local! {
    static CMDLETS: RefCell<FxHashMap<String, Rc<CmdMeta>>> = RefCell::default();
    static LINES: FxHashMap<String, &'static str> =
        include_str!("../data/cmdlets.tsv").lines().filter_map(|l| l.split('\t').next().map(|n| (n.to_ascii_lowercase(), l))).collect();
    static NO_COMMON: Rc<Common> = Rc::default();
}

/// The .NET class behind a cmdlet, as error ids show it.
pub fn class_name(cmdlet: &str) -> Option<String> {
    let key = cmdlet.to_ascii_lowercase();
    let line = LINES.with(|l| l.get(&key).copied())?;
    let mut f = line.split('\t');
    let name = f.next()?;
    if f.nth(1) != Some("Cmdlet") {
        return None;
    }
    let own = include_str!("../data/classes.tsv").lines().find_map(|l| l.split_once('\t').filter(|e| e.0 == name));
    Some(own.map_or_else(|| format!("Microsoft.PowerShell.Commands.{}Command", name.replace('-', "")), |e| e.1.into()))
}

/// The full name of a cmdlet class if there is one of this name.
pub fn cmdlet_class(ty: &str) -> Option<String> {
    if !ty.starts_with("Microsoft.") && !ty.starts_with("System.Management.Automation.") {
        return None;
    }
    if let Some((_, c)) = include_str!("../data/classes.tsv").lines().filter_map(|l| l.split_once('\t')).find(|e| e.1.eq_ignore_ascii_case(ty)) {
        return Some(c.into());
    }
    let short = ty.strip_prefix("Microsoft.PowerShell.Commands.")?.strip_suffix("Command")?;
    let line = LINES.with(|l| l.iter().find(|(k, _)| k.len() == short.len() + 1 && k.replace('-', "").eq_ignore_ascii_case(short)).map(|e| *e.1))?;
    class_name(line.split('\t').next()?)
}

pub fn no_common() -> Rc<Common> {
    NO_COMMON.with(|c| c.clone())
}

/// Parameters that only some providers know, as the running command has them.
pub type ProviderArgs = Vec<(Rc<str>, Value)>;

thread_local! {
    static PROVIDER_PARAMS: RefCell<FxHashMap<&'static str, &'static str>> = RefCell::default();
}

/// Adds parameters of a provider to an item command, written like the
/// parameters in the command list. They must be there before its first use.
pub fn provider_params(lname: &'static str, spec: &'static str) {
    PROVIDER_PARAMS.with(|p| p.borrow_mut().insert(lname, spec));
}

/// Appends the parameters of providers; they are not shown in the syntax.
fn with_provider_params(lname: &str, line: &str) -> CmdMeta {
    let Some(x) = PROVIDER_PARAMS.with(|p| p.borrow().get(lname).copied()) else { return parse_meta(line) };
    let n = x.split(';').count();
    let mut m = parse_meta(&format!("{line};{x}"));
    m.params.iter_mut().rev().take(n).for_each(|p| {
        p.hidden = true;
        p.dynamic = true;
    });
    m
}

impl Bound {
    /// Values for the provider, when the command has such parameters.
    pub fn provider_args(&self) -> Option<ProviderArgs> {
        let p = &self.meta.params;
        if !p.last().is_some_and(|p| p.hidden) || !self.meta.is_cmdlet {
            return None;
        }
        Some(p.iter().zip(&self.vals).filter(|(p, _)| p.hidden || *p.name == *"Force").filter_map(|(p, v)| Some((p.name.clone(), v.clone()?))).collect())
    }
}

/// Metadata of a built-in cmdlet by lowercase name.
pub fn cmdlet_meta(lname: &str) -> Option<Rc<CmdMeta>> {
    if let Some(m) = CMDLETS.with(|c| c.borrow().get(lname).cloned()) {
        return Some(m);
    }
    let line = LINES.with(|l| l.get(lname).copied())?;
    let m = Rc::new(with_provider_params(lname, line));
    CMDLETS.with(|c| c.borrow_mut().insert(lname.into(), m.clone()));
    Some(m)
}

/// PowerShell implements this command as a function.
pub fn is_listed_function(name: &str) -> bool {
    LINES.with(|l| l.get(name.to_ascii_lowercase().as_str()).is_some_and(|l| l.split('\t').nth(2) == Some("Function")))
}

pub fn all_cmdlet_names() -> Vec<(&'static str, &'static str, bool)> {
    let mut v: Vec<_> = LINES.with(|l| {
        l.values()
            .map(|l| {
                let mut f = l.split('\t');
                (f.next().unwrap(), f.next().unwrap_or(""), f.next() == Some("Function"))
            })
            .collect()
    });
    v.sort_by_key(|x| x.0.to_ascii_lowercase());
    v
}

/// Modules whose commands are part of this program although none of them
/// is listed under the module's name.
pub fn builtin_module_file(name: &str) -> bool {
    ["Microsoft.PowerShell.Operation.Validation", "Microsoft.PowerShell.LocalAccounts", "PSReadLine", "PackageManagement", "PowerShellGet", "ThreadJob", "CimCmdlets"].iter().any(|m| m.eq_ignore_ascii_case(name))
}

fn meta_ty(s: &str) -> Ty {
    if let Some(b) = s.strip_suffix("[]") {
        return Ty::Array(Rc::new(meta_ty(b)));
    }
    if let Some(b) = s.strip_suffix('?') {
        return Ty::Nullable(Rc::new(meta_ty(b)));
    }
    if let Some(e) = s.strip_prefix("enum:") {
        return crate::types::enum_def(e).map_or(Ty::String, Ty::Enum);
    }
    match s {
        "switch" => Ty::Switch,
        "string" => Ty::String,
        "int" => Ty::Int,
        "uint" => Ty::UInt,
        "long" => Ty::Long,
        "ulong" => Ty::ULong,
        "short" => Ty::Short,
        "ushort" => Ty::UShort,
        "byte" => Ty::Byte,
        "char" => Ty::Char,
        "bool" => Ty::Bool,
        "double" => Ty::Double,
        "float" | "single" => Ty::Single,
        "decimal" => Ty::Decimal,
        "datetime" => Ty::DateTime,
        "timespan" => Ty::TimeSpan,
        "guid" => Ty::Guid,
        "scriptblock" => Ty::ScriptBlock,
        "hashtable" => Ty::Hashtable,
        "psmoduleinfo" => Ty::Named("System.Management.Automation.PSModuleInfo".into()),
        "pscredential" | "securestring" | "version" | "uri" | "cultureinfo" | "xml" | "regex" => {
            let full = match s {
                "pscredential" => "System.Management.Automation.PSCredential",
                "securestring" => "System.Security.SecureString",
                "version" => "System.Version",
                "uri" => "System.Uri",
                "cultureinfo" => "System.Globalization.CultureInfo",
                "xml" => "System.Xml.XmlDocument",
                _ => "System.Text.RegularExpressions.Regex",
            };
            Ty::Named(full.into())
        }
        "ciminstance" => Ty::Named("Microsoft.Management.Infrastructure.CimInstance".into()),
        "cimclass" => Ty::Named("Microsoft.Management.Infrastructure.CimClass".into()),
        "CimSession" => Ty::Named("Microsoft.Management.Infrastructure.CimSession".into()),
        // Everything else (psobject, encodings, provider types) is
        // interpreted by the cmdlet itself.
        _ => Ty::Object,
    }
}

fn parse_meta(line: &str) -> CmdMeta {
    let f: Vec<&str> = line.split('\t').collect();
    let mut sets: Vec<Rc<str>> = Vec::new();
    let mut params = Vec::new();
    // Number ranges: cmdlet, parameter, then two limits or a kind.
    let ranges: Vec<Vec<&str>> = include_str!("../data/ranges.tsv").lines().filter(|l| l.strip_prefix(f[0]).is_some_and(|r| r.starts_with('\t'))).map(|l| l.split('\t').collect()).collect();
    let late = include_str!("../data/dynamic.tsv").lines().find_map(|l| l.split_once('\t').filter(|e| e.0 == f[0])).map_or("", |e| e.1);
    for p in f[6].split(';').filter(|p| !p.is_empty()) {
        let c: Vec<&str> = p.split('|').collect();
        let mut infos: Vec<SetInfo> = Vec::new();
        for s in c[3].split(',').filter(|s| !s.is_empty()) {
            let q: Vec<&str> = s.split(':').collect();
            let mask = if q[0] == "*" {
                ALL_SETS
            } else {
                let i = sets.iter().position(|x| **x == *q[0]).unwrap_or_else(|| {
                    sets.push(q[0].into());
                    sets.len() - 1
                });
                1 << i.min(62)
            };
            let has = |x| q[2].contains(x);
            infos.push(SetInfo { mask, pos: q[1].parse().ok(), mandatory: has('M'), by_value: has('V'), by_name: has('P'), remaining: has('R') });
        }
        let ty = meta_ty(c[1]);
        let mut validate = vec![];
        // `!`: neither null nor empty.
        let filled = c[4] == "!";
        if filled {
            validate.push(Validate::NotNullOrEmpty);
        } else if !c[4].is_empty() {
            validate.push(Validate::Set { values: c[4].split(',').map(Rc::from).collect(), case: false, msg: None });
        }
        validate.extend(ranges.iter().filter(|r| r[1] == c[0]).filter_map(|r| {
            let n = |s: &str| s.parse::<i64>().ok().map(|n| i32::try_from(n).map_or(Value::Long(n), Value::Int));
            match r[..] {
                [_, _, lo, hi] => Some(Validate::Range(n(lo)?, n(hi)?)),
                _ => Some(Validate::RangeKind(r[2].into())),
            }
        }));
        params.push(ParamMeta {
            name: c[0].into(),
            sym: crate::sym::intern(c[0]),
            is_switch: matches!(ty, Ty::Switch),
            ty,
            aliases: c[2].split(',').filter(|a| !a.is_empty()).map(Rc::from).collect(),
            mask: infos.iter().fold(0, |a, s| a | s.mask),
            sets: infos,
            validate,
            // The check above has its own message.
            allow_null: filled,
            allow_empty: filled,
            allow_empty_collection: filled,
            ast: None,
            hidden: false,
            dynamic: late.split(',').any(|n| n == c[0]),
            help: None,
            completions: vec![],
            completer: None,
        });
    }
    // A default set may have no parameter of its own.
    let default_set = if f[3].is_empty() || sets.is_empty() {
        0
    } else {
        let i = sets.iter().position(|s| **s == *f[3]).unwrap_or_else(|| {
            sets.push(f[3].into());
            sets.len() - 1
        });
        1 << i.min(31)
    };
    let mut m = CmdMeta {
        name: f[0].into(),
        module: f[1].into(),
        params,
        set_names: sets,
        default_set,
        advanced: true,
        should_process: f[4] == "S",
        high_impact: false,
        output: f[5].split(',').filter(|s| !s.is_empty()).map(Rc::from).collect(),
        fast_input: None,
        is_cmdlet: true,
    };
    m.fast_input = fast_input(&m);
    // Null and empty input is legal wherever objects are passed through.
    let lenient = ["InputObject", "Value", "Object", "Message", "Property", "ArgumentList", "MessageData", "String", "ReferenceObject", "DifferenceObject"];
    for p in &mut m.params {
        let path = match &*m.name {
            "Test-Path" => matches!(&*p.name, "Path" | "LiteralPath"),
            "Join-Path" => matches!(&*p.name, "ChildPath" | "AdditionalChildPath"),
            _ => false,
        };
        if path || lenient.iter().any(|l| **l == *p.name) || matches!(p.ty, Ty::Object) {
            p.allow_null = true;
            p.allow_empty = true;
            p.allow_empty_collection = true;
        }
    }
    // Which empty values a parameter takes: `n` null, `e` strings, `c`
    // collections; `N` and `E` forbid null and any empty value.
    for l in include_str!("../data/empty.tsv").lines().filter_map(|l| l.strip_prefix(f[0])?.strip_prefix('\t')) {
        let Some((n, how)) = l.split_once('\t') else { continue };
        if let Some(p) = m.params.iter_mut().find(|p| *p.name == *n) {
            p.allow_null |= how.contains('n');
            p.allow_empty |= how.contains('e');
            p.allow_empty_collection |= how.contains('c');
            // Wrapped empty strings pass.
            if how.contains('E') && !how.contains('e') && !matches!(&p.ty, Ty::Array(t) if matches!(**t, Ty::Object)) {
                p.validate.push(Validate::NotNullOrEmpty);
            } else if how.contains(['N', 'E']) {
                p.validate.push(Validate::NotNull);
            }
        }
    }
    m
}

fn fast_input(m: &CmdMeta) -> Option<usize> {
    let mut it = m.params.iter().enumerate().filter(|(_, p)| p.sets.iter().any(|s| s.by_value || s.by_name));
    match (it.next(), it.next()) {
        (Some((i, p)), None) if matches!(p.ty, Ty::Object | Ty::PSObject) && p.validate.is_empty() && p.sets.iter().all(|s| s.by_value) => Some(i),
        _ => None,
    }
}

impl Shell {
    /// Builds binder metadata from a function's param block.
    pub fn block_meta(&mut self, name: &str, b: &Rc<BlockAst>) -> R<Rc<CmdMeta>> {
        if let Some(m) = b.meta.get() {
            return Ok(m.clone());
        }
        let mut m = CmdMeta {
            name: name.into(),
            module: "".into(),
            params: vec![],
            set_names: vec![],
            default_set: 0,
            advanced: false,
            should_process: false,
            high_impact: false,
            output: vec![],
            fast_input: None,
            is_cmdlet: false,
        };
        let mut positional = true;
        let mut default_name: Option<Rc<str>> = None;
        if let Some(pb) = &b.params {
            for a in &pb.attrs {
                let n = a.name.to_ascii_lowercase();
                if n == "cmdletbinding" {
                    m.advanced = true;
                    for (k, v) in &a.named {
                        let val = match v {
                            Some(e) => self.eval(e)?,
                            None => Value::Bool(true),
                        };
                        match k.to_ascii_lowercase().as_str() {
                            "defaultparametersetname" => default_name = Some(val.to_str()),
                            "supportsshouldprocess" => m.should_process = val.truthy(),
                            "positionalbinding" => positional = val.truthy(),
                            "confirmimpact" => m.high_impact = val.to_str().eq_ignore_ascii_case("high"),
                            _ => {}
                        }
                    }
                } else if n == "outputtype" {
                    for e in &a.args {
                        let v = self.eval(e)?;
                        m.output.push(match &v {
                            Value::Type(t) => t.full_name().into(),
                            v => v.to_str(),
                        });
                    }
                }
            }
            for (i, p) in pb.params.iter().enumerate() {
                let ty = match &p.ty {
                    Some(t) => self.resolve_type_name(t)?,
                    None => Ty::Object,
                };
                let mut pm = ParamMeta {
                    name: p.name.clone(),
                    sym: p.sym,
                    is_switch: matches!(ty, Ty::Switch),
                    ty,
                    aliases: vec![],
                    sets: vec![],
                    mask: 0,
                    validate: vec![],
                    allow_null: false,
                    allow_empty: false,
                    allow_empty_collection: false,
                    ast: Some(i),
                    hidden: false,
                    dynamic: false,
                    help: None,
                    completions: vec![],
                    completer: None,
                };
                for a in &p.attrs {
                    let an = a.name.to_ascii_lowercase();
                    if an.trim_end_matches("attribute") == "parameter" {
                        m.advanced = true;
                        let mut s = SetInfo { mask: ALL_SETS, pos: None, mandatory: false, by_value: false, by_name: false, remaining: false };
                        for (k, v) in &a.named {
                            let val = match v {
                                Some(e) => self.eval(e)?,
                                None => Value::Bool(true),
                            };
                            match k.to_ascii_lowercase().as_str() {
                                "mandatory" => s.mandatory = val.truthy(),
                                "position" => s.pos = val.as_i64().map(|x| x as i32),
                                "valuefrompipeline" => s.by_value = val.truthy(),
                                "valuefrompipelinebypropertyname" => s.by_name = val.truthy(),
                                "valuefromremainingarguments" => s.remaining = val.truthy(),
                                "dontshow" => pm.hidden = val.truthy(),
                                "helpmessage" => pm.help = Some(val.to_str()),
                                "parametersetname" => {
                                    let n = val.to_str();
                                    if !n.eq_ignore_ascii_case("__AllParameterSets") {
                                        let i = m.set_names.iter().position(|x| x.eq_ignore_ascii_case(&n)).unwrap_or_else(|| {
                                            m.set_names.push(n.clone());
                                            m.set_names.len() - 1
                                        });
                                        s.mask = 1 << i.min(62);
                                    }
                                }
                                _ => {}
                            }
                        }
                        pm.sets.push(s);
                    } else if an == "alias" {
                        for e in &a.args {
                            pm.aliases.extend(self.eval(e)?.to_vec().iter().map(|v| v.to_str()));
                        }
                    } else if an == "argumentcompletions" {
                        for e in &a.args {
                            pm.completions.push(self.eval(e)?.to_str());
                        }
                    } else if an == "argumentcompleter" {
                        if let Some(Value::Block(b)) = a.args.first().map(|e| self.eval(e)).transpose()? {
                            pm.completer = Some(b);
                        }
                    } else {
                        self.validate_attr(a, &mut pm)?;
                    }
                }
                if pm.sets.is_empty() {
                    pm.sets.push(SetInfo { mask: ALL_SETS, pos: None, mandatory: false, by_value: false, by_name: false, remaining: false });
                }
                pm.mask = pm.sets.iter().fold(0, |a, s| a | s.mask);
                m.params.push(pm);
            }
        }
        // Without explicit positions, declaration order defines them.
        if positional && !m.params.iter().any(|p| p.sets.iter().any(|s| s.pos.is_some() || s.mask != ALL_SETS)) {
            let mut n = 0;
            for p in &mut m.params {
                if !p.is_switch && !p.sets.iter().any(|s| s.remaining) {
                    p.sets.iter_mut().for_each(|s| s.pos = Some(n));
                    n += 1;
                }
            }
        }
        if let Some(d) = default_name {
            m.default_set = match m.set_names.iter().position(|x| x.eq_ignore_ascii_case(&d)) {
                Some(i) => 1 << i,
                None => {
                    m.set_names.push(d);
                    1 << (m.set_names.len() - 1)
                }
            };
        }
        m.fast_input = fast_input(&m);
        let m = Rc::new(m);
        let _ = b.meta.set(m.clone());
        Ok(m)
    }

    pub fn validate_attr(&mut self, a: &crate::ast::Attr, pm: &mut ParamMeta) -> R<()> {
        let mut args = Vec::new();
        for e in &a.args {
            args.push(self.eval(e)?);
        }
        let mut msg = None;
        let mut case = false;
        let mut opts = text::RX_IGNORECASE;
        for (k, v) in &a.named {
            if let Some(e) = v {
                let v = self.eval(e)?;
                match k.to_ascii_lowercase().as_str() {
                    "errormessage" => msg = Some(v.to_str()),
                    "ignorecase" => case = !v.truthy(),
                    "options" => opts = v.as_i64().unwrap_or(1) as u32,
                    _ => {}
                }
            }
        }
        let int = |i: usize| args.get(i).and_then(|v: &Value| v.as_i64()).unwrap_or(0);
        let v = match a.name.to_ascii_lowercase().trim_end_matches("attribute") {
            "validateset" => {
                let mut values: Vec<Rc<str>> = Vec::new();
                for x in args.iter().flat_map(|a| a.to_vec()) {
                    if let Value::Type(t) = &x {
                        // A class implementing IValidateSetValuesGenerator.
                        if let Ty::Class(c) = &**t {
                            let o = self.new_instance(c, &[])?;
                            let r = self.call_member(&o, "GetValidValues", &[])?;
                            values.extend(r.to_vec().iter().map(|v| v.to_str()));
                            continue;
                        }
                    }
                    values.push(x.to_str());
                }
                Validate::Set { values, case, msg }
            }
            "validaterange" => match args.as_slice() {
                [k] => Validate::RangeKind(k.to_str()),
                [a, b] => Validate::Range(a.clone(), b.clone()),
                _ => return Ok(()),
            },
            "validatepattern" => Validate::Pattern { rx: args[0].to_str(), opts, msg },
            "validatelength" => Validate::Length(int(0), int(1)),
            "validatecount" => Validate::Count(int(0), int(1)),
            "validatenotnull" => Validate::NotNull,
            "validatenotnullorempty" => Validate::NotNullOrEmpty,
            "validatenotnullorwhitespace" => Validate::NotNullOrWhiteSpace,
            "validatescript" => match args.first() {
                Some(Value::Block(b)) => Validate::Script { block: b.clone(), msg },
                _ => return Ok(()),
            },
            "allownull" => {
                pm.allow_null = true;
                return Ok(());
            }
            "allowemptystring" => {
                pm.allow_empty = true;
                return Ok(());
            }
            "allowemptycollection" => {
                pm.allow_empty_collection = true;
                return Ok(());
            }
            _ => return Ok(()),
        };
        pm.validate.push(v);
        Ok(())
    }

    pub fn run_validate(&mut self, name: &str, v: &Value, checks: &[Validate], param: bool) -> R<()> {
        for c in checks {
            if let Some(m) = self.check_one(v, c)? {
                let text = if param { format!("Cannot validate argument on parameter '{name}'. {m}") } else { format!("The variable cannot be validated because the value {} is not a valid value for the {name} variable.", v.to_str()) };
                let (ty, id, cat) = if param {
                    ("System.Management.Automation.ParameterBindingValidationException", "ParameterArgumentValidationError", "InvalidData")
                } else {
                    ("System.Management.Automation.ValidationMetadataException", "ValidateSetFailure", "MetadataError")
                };
                let cause = param.then(|| crate::error::caused("System.Management.Automation.ValidationMetadataException", &m, None));
                return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(crate::error::caused(ty, &text, cause), id, cat, Value::Null))));
            }
        }
        Ok(())
    }

    /// Error text when validation fails.
    fn check_one(&mut self, v: &Value, c: &Validate) -> R<Option<String>> {
        // Collections validate element by element except where noted.
        let each = |v: &Value| -> Vec<Value> {
            match v {
                Value::Array(a) => a.items.borrow().clone(),
                v => vec![v.clone()],
            }
        };
        let fill = |m: &Option<Rc<str>>, a: &str, b: &str, d: String| m.as_ref().map_or(d, |m| m.replace("{0}", a).replace("{1}", b));
        Ok(match c {
            Validate::Set { values, case, msg } => each(v).iter().find_map(|x| {
                let s = x.to_str();
                let ok = values.iter().any(|p| if *case { **p == *s } else { eq_ci(p, &s) });
                (!ok).then(|| {
                    let set = values.join(",");
                    fill(msg, &s, &set, format!("The argument \"{s}\" does not belong to the set \"{set}\" specified by the ValidateSet attribute. Supply an argument that is in the set and then try the command again."))
                })
            }),
            Validate::Range(lo, hi) => {
                for x in each(v) {
                    if crate::ops::compare(&x, hi, false)?.is_gt() {
                        return Ok(Some(format!(
                            "The {} argument is greater than the maximum allowed range of {}. Supply an argument that is less than or equal to {} and then try the command again.",
                            x.to_str(), hi.to_str(), hi.to_str()
                        )));
                    }
                    if crate::ops::compare(&x, lo, false)?.is_lt() {
                        return Ok(Some(format!(
                            "The {} argument is less than the minimum allowed range of {}. Supply an argument that is greater than or equal to {} and then try the command again.",
                            x.to_str(), lo.to_str(), lo.to_str()
                        )));
                    }
                }
                None
            }
            Validate::RangeKind(k) => each(v).iter().find_map(|x| {
                let n = crate::num::to_f64(x).unwrap_or(0.0);
                let ok = match k.to_ascii_lowercase().as_str() {
                    "positive" => n > 0.0,
                    "nonnegative" => n >= 0.0,
                    "negative" => n < 0.0,
                    _ => n <= 0.0,
                };
                (!ok).then(|| format!("The argument \"{}\" cannot be validated because its value is not {}.", x.to_str(), k.to_lowercase()))
            }),
            Validate::Pattern { rx, opts, msg } => each(v).iter().find_map(|x| {
                let s = x.to_str();
                let ok = text::regex_for(rx, *opts, &s).ok().and_then(|r| r.is_match(&s).ok()).unwrap_or(false);
                (!ok).then(|| fill(msg, &s, rx, format!("The argument \"{s}\" does not match the \"{rx}\" pattern. Supply an argument that matches \"{rx}\" and try the command again.")))
            }),
            Validate::Length(a, b) => each(v).iter().find_map(|x| {
                let n = text::utf16_len(&x.to_str()) as i64;
                if n < *a {
                    Some(format!("The character length ({n}) of the argument is too short. Specify an argument with a length that is greater than or equal to \"{a}\", and then try the command again."))
                } else if n > *b {
                    Some(format!("The character length of the {n} argument is too long. Shorten the character length of the argument so it is fewer than or equal to \"{b}\" characters, and then try the command again."))
                } else {
                    None
                }
            }),
            Validate::Count(a, b) => {
                let n = v.to_vec().len() as i64;
                (n < *a || n > *b).then(|| format!("The parameter requires at least {a} value(s) and no more than {b} value(s) - {n} value(s) were provided."))
            }
            Validate::NotNull => v.is_null().then(|| "The argument is null. Provide a valid value for the argument, and then try running the command again.".into()),
            Validate::NotNullOrEmpty | Validate::NotNullOrWhiteSpace => {
                let ws = matches!(c, Validate::NotNullOrWhiteSpace);
                let empty = |x: &Value| match x {
                    Value::Str(s) => s.is_empty() || ws && s.trim().is_empty(),
                    x => x.is_null(),
                };
                let bad = match v {
                    Value::Array(a) => {
                        let a = a.items.borrow();
                        a.is_empty() || a.iter().any(empty)
                    }
                    Value::Hash(h) => h.is_empty(),
                    v => empty(v),
                };
                bad.then(|| "The argument is null or empty. Provide an argument that is not null or empty, and then try the command again.".into())
            }
            Validate::Script { block, msg } => {
                for x in each(v) {
                    let r = self.call_block_with(block, Some(x.clone()), &[])?;
                    if !r.truthy() {
                        let t = block.text().trim().to_string();
                        return Ok(Some(fill(
                            msg,
                            &x.to_str(),
                            &t,
                            format!("The \"{t}\" validation script for the argument with value \"{}\" did not return a result of True. Determine why the validation script failed, and then try the command again.", x.to_str()),
                        )));
                    }
                }
                None
            }
            Validate::Transform => None,
        })
    }
}

pub enum Found {
    Param(usize),
    Common(usize),
}

pub fn find_param(m: &CmdMeta, name: &str) -> Result<Found, Option<Vec<Rc<str>>>> {
    if let Some(i) = m.params.iter().position(|p| p.name.eq_ignore_ascii_case(name) || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))) {
        return Ok(Found::Param(i));
    }
    let ssp = |i: usize| m.should_process || !(12..=13).contains(&i);
    if m.advanced {
        if let Some(i) = COMMON_PARAMS.iter().position(|(n, a)| n.eq_ignore_ascii_case(name) || a.eq_ignore_ascii_case(name)) {
            if ssp(i) {
                return Ok(Found::Common(i));
            }
        }
    }
    let pre = |n: &str| n.len() > name.len() && n.is_char_boundary(name.len()) && n[..name.len()].eq_ignore_ascii_case(name);
    let mut hits: Vec<usize> = Vec::new();
    for (i, p) in m.params.iter().enumerate() {
        if pre(&p.name) || p.aliases.iter().any(|a| pre(a)) {
            hits.push(i);
        }
    }
    let common: Vec<usize> = if m.advanced { (0..COMMON_PARAMS.len()).filter(|i| pre(COMMON_PARAMS[*i].0) && ssp(*i)).collect() } else { vec![] };
    match (hits.as_slice(), common.as_slice()) {
        ([i], _) => Ok(Found::Param(*i)),
        ([], [i]) => Ok(Found::Common(*i)),
        ([], []) => Err(None),
        _ => Err(Some(hits.iter().map(|i| m.params[*i].name.clone()).chain(common.iter().map(|i| Rc::from(COMMON_PARAMS[*i].0))).collect())),
    }
}

const PBE: &str = "System.Management.Automation.ParameterBindingException";

/// Cheap check whether a value already has the parameter's type.
fn matches_ty(v: &Value, ty: &Ty) -> bool {
    match ty {
        Ty::Object | Ty::PSObject => true,
        Ty::Array(t) => match v {
            Value::Array(a) => a.items.borrow().iter().all(|x| matches_ty(x, t)),
            v => matches_ty(v, t),
        },
        Ty::Nullable(t) => matches_ty(v, t),
        Ty::Switch => matches!(v, Value::Bool(_)),
        Ty::Int => matches!(v, Value::Int(_)),
        Ty::Long => matches!(v, Value::Int(_) | Value::Long(_)),
        // Names of members count, so `Add-Member NoteProperty x 1` works.
        Ty::Enum(d) => matches!(v, Value::Str(s) if d.parse(s).is_some()) || ty.is_instance(v),
        ty => ty.is_instance(v),
    }
}

impl Bound {
    pub fn empty(meta: Rc<CmdMeta>) -> Self {
        let n = meta.params.len();
        Bound { meta, vals: vec![None; n], explicit: vec![false; n], delayed: vec![], common: no_common(), rest: vec![], valid: ALL_SETS }
    }
    pub fn index(&self, name: &str) -> Option<usize> {
        self.meta.params.iter().position(|p| p.name.eq_ignore_ascii_case(name))
    }
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.vals[self.index(name)?].as_ref()
    }
    pub fn has(&self, name: &str) -> bool {
        self.index(name).is_some_and(|i| self.vals[i].is_some())
    }
    pub fn val(&self, name: &str) -> Value {
        self.get(name).cloned().unwrap_or(Value::Null)
    }
    pub fn switch(&self, name: &str) -> bool {
        self.get(name).is_some_and(|v| v.truthy())
    }
    pub fn str(&self, name: &str) -> Option<Rc<str>> {
        self.get(name).filter(|v| !v.is_null()).map(|v| v.to_str())
    }
    pub fn strs(&self, name: &str) -> Vec<Rc<str>> {
        self.get(name).map(|v| v.to_vec().iter().map(|x| x.to_str()).collect()).unwrap_or_default()
    }
    pub fn vec(&self, name: &str) -> Vec<Value> {
        self.get(name).map(|v| v.to_vec()).unwrap_or_default()
    }
    pub fn int(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(|v| v.as_i64())
    }
    pub fn set(&mut self, name: &str, v: Value) {
        if let Some(i) = self.index(name) {
            self.vals[i] = Some(v);
        }
    }
    /// Name of the active parameter set.
    pub fn set_name(&self) -> Rc<str> {
        let m = &self.meta;
        let v = if self.valid & m.default_set != 0 { m.default_set } else { self.valid };
        if m.set_names.is_empty() || v == ALL_SETS {
            return "__AllParameterSets".into();
        }
        m.set_names.get(v.trailing_zeros() as usize).cloned().unwrap_or_else(|| "__AllParameterSets".into())
    }

    fn put(&mut self, sh: &mut Shell, i: usize, v: Value) -> R<()> {
        let meta = self.meta.clone();
        let p = &meta.params[i];
        self.vals[i] = Some(coerce(sh, &meta, p, v, self.valid)?);
        self.valid &= p.mask;
        Ok(())
    }
}

/// Converts and validates one argument.
fn coerce(sh: &mut Shell, m: &CmdMeta, p: &ParamMeta, v: Value, valid: SetMask) -> R<Value> {
    if p.is_switch {
        return Ok(match v {
            v @ Value::Bool(_) => v,
            v => Value::Bool(v.truthy()),
        });
    }
    let v = if let Value::Empty = v { Value::Null } else { v };
    // `Set-StrictMode -Version Latest` stands for the highest version.
    let v = match &v {
        Value::Str(s) if s.eq_ignore_ascii_case("latest") && &*m.name == "Set-StrictMode" => Value::str("9999.9999"),
        _ => v,
    };
    let r = if matches!(p.ty, Ty::Object) {
        v
    } else if m.is_cmdlet && matches!(p.ty, Ty::Array(_)) && v.is_null() {
        Value::Null
    } else {
        match sh.convert(&v, &p.ty) {
            Ok(x) => x,
            Err(Flow::Throw(e)) => {
                let (pre, id) = if m.is_cmdlet && !matches!(&p.ty, Ty::Named(t) if t.ends_with("PSCredential")) { (format!("Cannot bind parameter '{}'.", p.name), "CannotConvertArgumentNoMessage") } else { (format!("Cannot process argument transformation on parameter '{}'.", p.name), "ParameterArgumentTransformationError") };
                let ty = if m.is_cmdlet { PBE } else { "System.Management.Automation.ParameterBindingArgumentTransformationException" };
                let msg = format!("{pre} {}", e.message());
                let cause = crate::error::cast_cause(&e);
                let cause = if m.is_cmdlet { cause } else { Some(crate::error::caused("System.Management.Automation.ArgumentTransformationMetadataException", &e.message(), cause)) };
                let r = ErrorRecord::from_exception(crate::error::caused(ty, &msg, cause), id, if m.is_cmdlet { "InvalidArgument" } else { "InvalidData" }, Value::Null);
                return Err(Flow::Throw(Rc::new(r)));
            }
            Err(e) => return Err(e),
        }
    };
    let bad = |what: &str, id: &str| {
        throw(
            "System.Management.Automation.ParameterBindingValidationException",
            format!("Cannot bind argument to parameter '{}' because it is {what}.", p.name),
            id,
            "InvalidData",
            Value::Null,
        )
    };
    if !p.validate.is_empty() {
        sh.run_validate(&p.name, &r, &p.validate, true)?;
    }
    if p.mandatory(valid) {
        match &r {
            x if x.is_null() && !p.allow_null => return bad("null", "ParameterArgumentValidationErrorNullNotAllowed"),
            Value::Str(s) if s.is_empty() && !p.allow_empty => return bad("an empty string", "ParameterArgumentValidationErrorEmptyStringNotAllowed"),
            Value::Array(a) => {
                let a = a.items.borrow();
                if a.is_empty() && !p.allow_empty_collection {
                    return bad("an empty collection", "ParameterArgumentValidationErrorEmptyCollectionNotAllowed");
                }
                if !p.allow_null && !matches!(p.ty, Ty::Object) && a.iter().any(|x| x.is_null()) {
                    return bad("null", "ParameterArgumentValidationErrorNullNotAllowed");
                }
                if !p.allow_empty && matches!(&p.ty, Ty::Array(t) if matches!(**t, Ty::String)) && a.iter().any(|x| matches!(x, Value::Str(s) if s.is_empty())) {
                    return bad("an empty string", "ParameterArgumentValidationErrorEmptyStringNotAllowed");
                }
            }
            _ => {}
        }
    }
    Ok(r)
}

pub const SUSPEND: &str = "The Suspend ActionPreference value is reserved for future use and is not supported at this time. For more information about preference variables, see the Help topic, \"about_Preference_Variables.\"";

fn set_common(c: &mut Common, i: usize, v: Option<Value>) -> R<()> {
    let flag = |v: &Option<Value>| Some(v.as_ref().is_none_or(|v| v.truthy()));
    let text = |v: &Option<Value>| v.as_ref().map(|v| v.to_str());
    let pref = |v: &Option<Value>| -> R<Option<Pref>> {
        let v = v.clone().unwrap_or(Value::Null);
        match Pref::parse(&v) {
            _ if v.to_str().eq_ignore_ascii_case("suspend") => throw(PBE, format!("Cannot bind parameter '{0}' to the target. Exception setting \"{0}\": \"{SUSPEND}\"", COMMON_PARAMS[i].0), "ParameterBindingFailed", "WriteError", Value::Null),
            Some(p) => Ok(Some(p)),
            None => throw(
                PBE,
                format!(
                    "Cannot bind parameter '{}'. Cannot convert value \"{}\" to type \"System.Management.Automation.ActionPreference\". Error: \"{}\"",
                    COMMON_PARAMS[i].0,
                    v.to_str(),
                    crate::types::enum_def("System.Management.Automation.ActionPreference").map_or(String::new(), |d| d.mismatch(&v.to_str()))
                ),
                "CannotConvertArgumentNoMessage",
                "InvalidArgument",
                Value::Null,
            ),
        }
    };
    match i {
        0 => c.verbose = flag(&v),
        1 => c.debug = flag(&v),
        2 => c.error_action = pref(&v)?,
        3 => c.warning_action = pref(&v)?,
        4 => c.information_action = pref(&v)?,
        5 => c.progress_action = pref(&v)?,
        6 => c.error_var = text(&v),
        7 => c.warning_var = text(&v),
        8 => c.information_var = text(&v),
        9 => c.out_var = text(&v),
        11 => c.pipeline_var = text(&v),
        12 => c.what_if = flag(&v),
        13 => c.confirm = flag(&v),
        _ => {}
    }
    Ok(())
}

/// Binds command-line arguments. Pipeline parameters are filled in later.
pub fn bind(sh: &mut Shell, meta: &Rc<CmdMeta>, args: Vec<Arg>, has_input: bool) -> R<Bound> {
    let mut b = Bound::empty(meta.clone());
    let mut common: Option<Common> = None;
    let mut positional: Vec<(u32, Value)> = Vec::new();
    // Unknown parameters and their values, for `$args` or a parameter that
    // takes the remaining arguments.
    let mut loose: Vec<(u32, Value)> = Vec::new();
    let takes_rest = !meta.advanced || meta.params.iter().any(|p| p.sets.iter().any(|s| s.remaining));
    let mut literal = false;
    let mut unknown: Option<(u32, Rc<str>)> = None;
    let mut it = args.into_iter().peekable();
    let mut at = u32::MAX;
    // Default values from $PSDefaultParameterValues are applied last.
    while let Some(a) = it.next() {
        at = at.wrapping_add(1);
        sh.state.bind_at = at;
        let (name, value) = match a {
            Arg::Pos(v) | Arg::Num(v, _) => {
                positional.push((at, v));
                continue;
            }
            // `--` ends the parameters.
            Arg::Named { name, value: None } if &*name == "-" && !literal => {
                literal = true;
                continue;
            }
            Arg::Named { name, value } if literal => {
                positional.push((at, Value::string(format!("-{name}"))));
                positional.extend(value.map(|v| (at, v)));
                continue;
            }
            Arg::Named { name, value } => (name, value),
        };
        let found = match find_param(meta, &name) {
            Ok(f) => f,
            Err(x) if takes_rest && (x.is_none() || !meta.advanced) => {
                match value {
                    Some(v) => {
                        loose.push((at, Value::string(format!("-{name}:"))));
                        loose.push((at, v));
                    }
                    None => loose.push((at, Value::string(format!("-{name}")))),
                }
                // What follows may be its value and has no position.
                if let Some(Arg::Pos(v) | Arg::Num(v, _)) = it.next_if(|a| matches!(a, Arg::Pos(_) | Arg::Num(..))) {
                    at += 1;
                    loose.push((at, v));
                }
                continue;
            }
            Err(None) => {
                // Positional arguments before it that fit nowhere come first.
                unknown.get_or_insert((at, name));
                if it.next_if(|a| matches!(a, Arg::Pos(_) | Arg::Num(..))).is_some() {
                    at += 1;
                }
                continue;
            }
            Err(Some(c)) => {
                return throw(
                    PBE,
                    format!("Parameter cannot be processed because the parameter name '{name}' is ambiguous. Possible matches include: {}.", c.iter().map(|x| format!("-{x}")).collect::<Vec<_>>().join(" ")),
                    "AmbiguousParameter",
                    "InvalidArgument",
                    Value::Null,
                )
            }
        };
        let is_switch = match found {
            Found::Param(i) => meta.params[i].is_switch,
            Found::Common(i) => matches!(i, 0 | 1 | 12 | 13),
        };
        let value = match value {
            Some(v) => Some(v),
            None if is_switch => None,
            None => match it.peek() {
                Some(Arg::Pos(_) | Arg::Num(..)) => {
                    let next = it.next();
                    at += 1;
                    sh.state.bind_at = at;
                    match next {
                        // Text and versions take a number as it was written.
                        Some(Arg::Num(_, t)) if matches!(found, Found::Param(i) if matches!(&meta.params[i].ty, Ty::String) || meta.params[i].ty.full_name() == "System.Version") => Some(Value::Str(t)),
                        Some(Arg::Pos(v) | Arg::Num(v, _)) => Some(v),
                        _ => unreachable!(),
                    }
                }
                _ => {
                    let (n, t) = match found {
                        Found::Param(i) => (meta.params[i].name.to_string(), meta.params[i].ty.full_name()),
                        Found::Common(i) => (COMMON_PARAMS[i].0.to_string(), "System.String".to_string()),
                    };
                    return throw(PBE, format!("Missing an argument for parameter '{n}'. Specify a parameter of type '{t}' and try again."), "MissingArgument", "InvalidArgument", Value::Null);
                }
            },
        };
        match found {
            Found::Common(i) => set_common(common.get_or_insert_with(Default::default), i, value)?,
            Found::Param(i) => {
                if b.vals[i].is_some() {
                    return throw(
                        PBE,
                        format!("Cannot bind parameter because parameter '{}' is specified more than once. To provide multiple values to parameters that can accept multiple values, use the array syntax. For example, \"-parameter value1,value2,value3\".", meta.params[i].name),
                        "ParameterAlreadyBound",
                        "InvalidArgument",
                        Value::Null,
                    );
                }
                let p = &meta.params[i];
                b.explicit[i] = true;
                let v = value.unwrap_or(Value::Bool(true));
                // `{ $_.Name }` for a pipeline-bound, non-scriptblock parameter.
                if let Value::Block(sb) = &v {
                    if has_input && p.sets.iter().any(|s| s.by_value || s.by_name) && !matches!(p.ty, Ty::ScriptBlock | Ty::Object | Ty::PSObject) && !matches!(&p.ty, Ty::Array(t) if matches!(**t, Ty::ScriptBlock | Ty::Object)) {
                        b.delayed.push((i, sb.clone()));
                        b.valid &= p.mask;
                        continue;
                    }
                }
                b.put(sh, i, v)?;
                if b.valid == 0 {
                    sh.state.bind_at = u32::MAX;
                    return ambiguous(meta);
                }
            }
        }
    }
    if let Some(c) = common {
        b.common = Rc::new(c);
    }
    let r = bind_positional(sh, meta, &mut b, positional, loose);
    if let Some((at, name)) = unknown {
        if r.is_ok() || matches!(&r, Err(Flow::Throw(e)) if e.id.starts_with("PositionalParameterNotFound") && sh.state.bind_at > at) {
            sh.state.bind_at = at;
            return throw(PBE, format!("A parameter cannot be found that matches parameter name '{name}'."), "NamedParameterNotFound", "InvalidArgument", Value::Null);
        }
    }
    r?;
    sh.state.bind_at = u32::MAX;
    apply_defaults(sh, meta, &mut b)?;
    Ok(b)
}

fn ambiguous<T>(m: &CmdMeta) -> R<T> {
    let _ = m;
    throw(PBE, "Parameter set cannot be resolved using the specified named parameters. One or more parameters issued cannot be used together or an insufficient number of parameters were provided.", "AmbiguousParameterSet", "InvalidArgument", Value::Null)
}

fn bind_positional(sh: &mut Shell, meta: &Rc<CmdMeta>, b: &mut Bound, positional: Vec<(u32, Value)>, loose: Vec<(u32, Value)>) -> R<()> {
    if positional.is_empty() && loose.is_empty() {
        return Ok(());
    }
    let mut it = positional.into_iter().peekable();
    // Candidate (position, param) pairs in order.
    loop {
        if it.peek().is_none() {
            if loose.is_empty() {
                return Ok(());
            }
            break;
        }
        let mut best: Option<i32> = None;
        for (i, p) in meta.params.iter().enumerate() {
            if b.vals[i].is_some() || b.delayed.iter().any(|d| d.0 == i) {
                continue;
            }
            for s in p.in_set(b.valid) {
                if let (Some(q), false) = (s.pos, s.remaining) {
                    best = Some(best.map_or(q, |x| x.min(q)));
                }
            }
        }
        let Some(pos) = best else { break };
        let mut cand: Vec<usize> = Vec::new();
        for pass in 0..2 {
            for (i, p) in meta.params.iter().enumerate() {
                if b.vals[i].is_some() || cand.contains(&i) || b.delayed.iter().any(|d| d.0 == i) {
                    continue;
                }
                let mask = if pass == 0 { b.valid & meta.default_set } else { b.valid };
                if p.in_set(mask).any(|s| s.pos == Some(pos) && !s.remaining) {
                    cand.push(i);
                }
            }
        }
        let (at, v) = it.next().unwrap();
        sh.state.bind_at = at;
        let pick = cand.iter().copied().find(|i| matches_ty(&v, &meta.params[*i].ty)).or(cand.first().copied()).unwrap();
        b.explicit[pick] = true;
        // Try the other candidates when the conversion fails.
        let before = b.valid;
        match b.put(sh, pick, v.clone()) {
            Ok(()) => {}
            Err(e) => {
                let mut done = false;
                for i in cand {
                    if i != pick && b.put(sh, i, v.clone()).is_ok() {
                        b.explicit[i] = true;
                        b.explicit[pick] = false;
                        done = true;
                        break;
                    }
                }
                if !done {
                    b.valid = before;
                    return Err(e);
                }
            }
        }
    }
    let mut first = u32::MAX;
    let mut rest: Vec<(u32, Value)> = it.chain(loose).collect();
    rest.sort_by_key(|x| x.0);
    let rest: Vec<Value> = rest
        .into_iter()
        .map(|(at, v)| {
            first = first.min(at);
            v
        })
        .collect();
    sh.state.bind_at = first;
    if let Some(i) = meta.params.iter().enumerate().position(|(i, p)| b.vals[i].is_none() && p.in_set(b.valid).any(|s| s.remaining)) {
        let v = if rest.len() == 1 && matches!(rest[0], Value::Array(_)) { rest[0].clone() } else { Value::array(rest) };
        b.explicit[i] = true;
        return b.put(sh, i, v);
    }
    if meta.advanced && !rest.is_empty() {
        return throw(
            PBE,
            format!("A positional parameter cannot be found that accepts argument '{}'.", match &rest[0] { Value::Null => "$null".into(), v => v.to_str() }),
            "PositionalParameterNotFound",
            "InvalidArgument",
            Value::Null,
        );
    }
    b.rest = rest;
    Ok(())
}

/// Separates arguments that only a dynamic parameter could take.
pub fn known_args(meta: &CmdMeta, args: &[Arg]) -> Vec<Arg> {
    let mut o = Vec::with_capacity(args.len());
    let mut skip = false;
    for a in args {
        match a {
            Arg::Named { name, value } => {
                skip = find_param(meta, name).is_err();
                if skip {
                    skip = value.is_none();
                    continue;
                }
                o.push(a.clone());
            }
            Arg::Pos(_) if skip => skip = false,
            a => o.push(a.clone()),
        }
    }
    o
}

/// Metadata of a `RuntimeDefinedParameter`.
pub fn dynamic_param(sh: &mut Shell, meta: &mut CmdMeta, name: &str, def: &Value) -> R<()> {
    let ty = match sh.try_member(def, "ParameterType")? {
        Some(Value::Type(t)) => (*t).clone(),
        Some(v) if !v.is_null() => sh.resolve_type(&v.to_str()).unwrap_or(Ty::Object),
        _ => Ty::Object,
    };
    let mut p = ParamMeta {
        name: name.into(),
        sym: crate::sym::intern(name),
        is_switch: matches!(ty, Ty::Switch),
        ty,
        aliases: vec![],
        sets: vec![],
        mask: ALL_SETS,
        validate: vec![],
        allow_null: false,
        allow_empty: false,
        allow_empty_collection: false,
        ast: None,
        hidden: false,
        dynamic: true,
        help: None,
        completions: vec![],
        completer: None,
    };
    let attrs = sh.try_member(def, "Attributes")?.map(|a| a.to_vec()).unwrap_or_default();
    for a in attrs {
        let get = |sh: &mut Shell, n: &str| sh.try_member(&a, n).map(|v| v.unwrap_or(Value::Null));
        let t = a.type_name();
        match t.rsplit('.').next().unwrap_or(&t) {
            "ParameterAttribute" => {
                let set = get(sh, "ParameterSetName")?.to_str();
                let mask = if set.is_empty() || &*set == "__AllParameterSets" {
                    ALL_SETS
                } else {
                    let i = match meta.set_names.iter().position(|s| eq_ci(s, &set)) {
                        Some(i) => i,
                        None => {
                            meta.set_names.push(set);
                            meta.set_names.len() - 1
                        }
                    };
                    1 << i.min(62)
                };
                let pos = get(sh, "Position")?.as_i64().filter(|p| *p >= 0).map(|p| p as i32);
                let mut flag = |n: &str| get(sh, n).map(|v| v.truthy());
                p.sets.push(SetInfo { mask, pos, mandatory: flag("Mandatory")?, by_value: flag("ValueFromPipeline")?, by_name: flag("ValueFromPipelineByPropertyName")?, remaining: flag("ValueFromRemainingArguments")? });
            }
            "ValidateSetAttribute" => {
                let values: Vec<Rc<str>> = get(sh, "ValidValues")?.to_vec().iter().map(|v| v.to_str()).collect();
                p.completions = values.clone();
                p.validate.push(Validate::Set { values, case: false, msg: None });
            }
            "ValidateRangeAttribute" => p.validate.push(Validate::Range(get(sh, "MinRange")?, get(sh, "MaxRange")?)),
            "ValidatePatternAttribute" => p.validate.push(Validate::Pattern { rx: get(sh, "RegexPattern")?.to_str(), opts: 1, msg: None }),
            "ValidateNotNullAttribute" => p.validate.push(Validate::NotNull),
            "ValidateNotNullOrEmptyAttribute" => p.validate.push(Validate::NotNullOrEmpty),
            "AliasAttribute" => p.aliases.extend(get(sh, "AliasNames")?.to_vec().iter().map(|v| v.to_str())),
            _ => {}
        }
    }
    if p.sets.is_empty() {
        p.sets.push(SetInfo { mask: ALL_SETS, pos: None, mandatory: false, by_value: false, by_name: false, remaining: false });
    }
    p.mask = p.sets.iter().fold(0, |m, s| m | s.mask);
    meta.params.push(p);
    Ok(())
}

/// Applies `$PSDefaultParameterValues`.
fn apply_defaults(sh: &mut Shell, meta: &Rc<CmdMeta>, b: &mut Bound) -> R<()> {
    let Some(Value::Hash(h)) = sh.default_params() else { return Ok(()) };
    if h.is_empty() || h.get_str("Disabled").is_some_and(|v| v.truthy()) {
        return Ok(());
    }
    for (k, v) in h.entries() {
        let k = k.to_str();
        let Some((c, p)) = k.split_once(':') else { continue };
        if !wild_match(c.trim_matches(['\'', '"']), &meta.name) {
            continue;
        }
        let v = match &v {
            Value::Block(sb) => sh.call_block(sb, &[])?,
            v => v.clone(),
        };
        match find_param(meta, p.trim_matches(['\'', '"'])) {
            Ok(Found::Param(i)) if b.vals[i].is_none() && meta.params[i].mask & b.valid != 0 => b.put(sh, i, v)?,
            Ok(Found::Common(i)) => {
                let mut c = (*b.common).clone();
                let already = match i {
                    2 => c.error_action.is_some(),
                    0 => c.verbose.is_some(),
                    _ => false,
                };
                if !already {
                    set_common(&mut c, i, Some(v))?;
                    b.common = Rc::new(c);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Settles the parameter set and reports missing mandatory parameters.
/// `piped` lists parameters that pipeline input may still supply.
pub fn finish(sh: &mut Shell, b: &mut Bound, has_input: bool) -> R<()> {
    let meta = b.meta.clone();
    let missing = |b: &Bound, set: SetMask| -> Vec<usize> {
        meta.params
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                b.vals[*i].is_none()
                    && !b.delayed.iter().any(|d| d.0 == *i)
                    && p.in_set(set).any(|s| s.mandatory && !(has_input && (s.by_value || s.by_name)))
            })
            .map(|(i, _)| i)
            .collect()
    };
    if !meta.set_names.is_empty() {
        let all: SetMask = (1 << meta.set_names.len().min(63)) - 1;
        let mut v = b.valid & all;
        if b.valid == ALL_SETS {
            v = all;
        }
        if v.count_ones() > 1 && !has_input {
            // Prefer the default set, else a set without missing parameters.
            if meta.default_set & v != 0 && (missing(b, meta.default_set).is_empty() || v == all) {
                v = meta.default_set;
            } else {
                let ok: Vec<SetMask> = (0..63).map(|i| 1 << i).filter(|s| s & v != 0 && missing(b, *s).is_empty()).collect();
                match ok.as_slice() {
                    [s, ..] => v = *s,
                    [] if meta.default_set & v != 0 => v = meta.default_set,
                    [] => return ambiguous(&meta),
                }
            }
        }
        b.valid = v;
        if v.count_ones() > 1 {
            // Pipeline input decides later.
            return Ok(());
        }
    }
    let m = missing(b, b.valid);
    if m.is_empty() {
        return Ok(());
    }
    if sh.host.interactive && !sh.host.noninteractive {
        sh.host.write_line("");
        sh.host.write_line(&format!("cmdlet {} at command pipeline position 1", meta.name));
        sh.host.write_line("Supply values for the following parameters:");
        for i in m {
            let p = &meta.params[i];
            let v = sh.prompt_param(&p.name, &p.ty)?;
            b.put(sh, i, v)?;
        }
        return Ok(());
    }
    let names: Vec<&str> = m.iter().map(|i| &*meta.params[*i].name).collect();
    throw(
        PBE,
        format!("Cannot process command because of one or more missing mandatory parameters: {}.", names.join(" ")),
        "MissingMandatoryParameter",
        "InvalidArgument",
        Value::Null,
    )
}

/// Binds one pipeline object. Returns false when nothing accepts it.
pub fn bind_pipeline(sh: &mut Shell, b: &mut Bound, input: &Value) -> R<bool> {
    let meta = b.meta.clone();
    for (i, sb) in b.delayed.clone() {
        let v = sh.call_block_with(&sb, Some(input.clone()), &[])?;
        b.vals[i] = Some(coerce(sh, &meta, &meta.params[i], v, b.valid)?);
    }
    if let Some(i) = meta.fast_input {
        if !b.explicit[i] {
            b.vals[i] = Some(input.clone());
            return Ok(true);
        }
    }
    let mut any = !b.delayed.is_empty();
    // Values bound from the previous object do not carry over.
    let valid = b.valid;
    let mut open: Vec<usize> = (0..meta.params.len())
        .filter(|i| !b.explicit[*i] && !b.delayed.iter().any(|d| d.0 == *i) && meta.params[*i].in_set(valid).any(|s| s.by_value || s.by_name))
        .collect();
    // Parameters of the default set are served first.
    open.sort_by_key(|i| meta.params[*i].in_set(meta.default_set & valid).next().is_none());
    let had: Vec<Option<Value>> = open.iter().map(|i| b.vals[*i].take()).collect();
    let mut live = valid;
    // By value without coercion, by property name, by value with coercion.
    // Lists of anything come last: they stand for types unknown here.
    let mut typed = open.clone();
    typed.sort_by_key(|i| matches!(&meta.params[*i].ty, Ty::Array(t) if **t == Ty::Object));
    for i in typed {
        let p = &meta.params[i];
        if p.in_set(live).any(|s| s.by_value) && matches_ty(input, &p.ty) && (!input.is_null() || p.allow_null) {
            if matches!(p.ty, Ty::Object | Ty::PSObject) && open.iter().any(|j| *j != i && b.vals[*j].is_some()) {
                continue;
            }
            b.vals[i] = Some(coerce(sh, &meta, p, input.clone(), live)?);
            live &= p.sets.iter().filter(|s| s.by_value).fold(0, |a, s| a | s.mask);
            any = true;
        }
    }
    let is_object = !matches!(input, Value::Str(_)) && !input.is_number();
    if is_object && !input.is_null() {
        for &i in &open {
            let p = &meta.params[i];
            if b.vals[i].is_some() || !p.in_set(live).any(|s| s.by_name) {
                continue;
            }
            // Object-typed values stay unset when the object itself was bound.
            let mut v = sh.try_member(input, &p.name)?;
            if v.is_none() {
                for a in &p.aliases {
                    v = sh.try_member(input, a)?;
                    if v.is_some() {
                        break;
                    }
                }
            }
            if let Some(v) = v {
                if v.is_null() && p.mandatory(live) {
                    continue;
                }
                match coerce(sh, &meta, p, v, live) {
                    Ok(v) => {
                        b.vals[i] = Some(v);
                        live &= p.sets.iter().filter(|s| s.by_name).fold(0, |a, s| a | s.mask);
                        any = true;
                    }
                    Err(e @ Flow::Interrupt) => return Err(e),
                    Err(_) => {}
                }
            }
        }
    }
    if !any {
        for &i in &open {
            let p = &meta.params[i];
            if p.in_set(live).any(|s| s.by_value) {
                if input.is_null() && !p.allow_null && !matches!(p.ty, Ty::Object) && !p.mandatory(live) {
                    continue;
                }
                match coerce(sh, &meta, p, input.clone(), live) {
                    Ok(v) => {
                        b.vals[i] = Some(v);
                        any = true;
                        break;
                    }
                    Err(e) if open.iter().filter(|j| meta.params[**j].in_set(live).any(|s| s.by_value)).count() == 1 => {
                        return Err(e);
                    }
                    Err(_) => {}
                }
            }
        }
    }
    // Defaults and values from $PSDefaultParameterValues stay in effect.
    for (k, i) in open.iter().enumerate() {
        if b.vals[*i].is_none() && !any {
            b.vals[*i] = had[k].clone();
        }
    }
    if any {
        // Mandatory parameters that this object should have supplied.
        let need = |s: &SetInfo| s.mandatory && (s.mask == ALL_SETS || live.count_ones() == 1);
        let m: Vec<&str> = open.iter().filter(|i| b.vals[**i].is_none() && meta.params[**i].in_set(live).any(need)).map(|i| &*meta.params[*i].name).collect();
        if !m.is_empty() {
            return throw(
                PBE,
                format!("The input object cannot be bound because it did not contain the information required to bind all mandatory parameters:  {}", m.join(" ")),
                "InputObjectMissingMandatory",
                "InvalidArgument",
                input.clone(),
            );
        }
    }
    Ok(any)
}

pub fn input_error(input: &Value) -> ErrorRecord {
    ErrorRecord::new(
        PBE,
        "The input object cannot be bound to any parameters for the command either because the command does not take pipeline input or the input and its properties do not match any of the parameters that take pipeline input.",
        "InputObjectNotBound",
        "InvalidArgument",
        input.clone(),
    )
}

/// Parameters of one set in the order in which syntax lists them.
pub fn syntax_params(m: &CmdMeta, mask: SetMask) -> Vec<(&ParamMeta, SetInfo)> {
    let mut ps: Vec<(&ParamMeta, SetInfo)> = m.params.iter().filter(|p| !p.hidden).filter_map(|p| p.in_set(mask).next().map(|i| (p, *i))).collect();
    ps.sort_by_key(|(_, i)| (i.pos.is_none(), i.pos.unwrap_or(0), !i.mandatory));
    ps
}

/// `Get-Command -Syntax` text, one line per parameter set.
pub fn syntax(m: &CmdMeta) -> Vec<String> {
    syntax_with(m, &m.name, |p| format!("<{}>", type_label(m, p)))
}

/// Type of a parameter as shown in syntax. Built-in commands treat many .NET
/// types as plain objects, so theirs come from the metadata table.
pub fn type_label(m: &CmdMeta, p: &ParamMeta) -> String {
    match declared_type(m, p) {
        Some(t) => {
            let t = t.trim_start_matches("enum:");
            match t.split_once('<') {
                Some((g, a)) => format!("{g}[{}]", a.trim_end_matches('>').split('/').map(tail).collect::<Vec<_>>().join(",")),
                None => tail(t).to_string(),
            }
        }
        None => p.ty.syntax_name(),
    }
}

fn tail(t: &str) -> &str {
    t.trim_start_matches("enum:").trim_end_matches('?').rsplit(['.', '+']).next().unwrap_or(t)
}

/// The type a built-in command declares for a parameter (`enum:` in front of enums).
pub fn declared_type(m: &CmdMeta, p: &ParamMeta) -> Option<&'static str> {
    if !m.is_cmdlet {
        return None;
    }
    let l = LINES.with(|l| l.get(m.name.to_ascii_lowercase().as_str()).copied())?;
    l.split('\t').nth(6)?.split(';').find_map(|q| {
        let mut c = q.split('|');
        (c.next() == Some(&*p.name)).then(|| c.next()).flatten()
    })
}

/// Syntax lines with a given command name and rendering of value types.
pub fn syntax_with(m: &CmdMeta, name: &str, ty: impl Fn(&ParamMeta) -> String) -> Vec<String> {
    let mut sets: Vec<SetMask> = if m.set_names.is_empty() { vec![ALL_SETS] } else { (0..m.set_names.len()).map(|i| 1 << i).collect() };
    // The default set comes first.
    sets.sort_by_key(|s| s & m.default_set == 0);
    let mut out = Vec::new();
    for mask in sets {
        let mut parts = Vec::new();
        for (p, i) in syntax_params(m, mask) {
            let name = if i.pos.is_some() && !p.is_switch { format!("[-{}]", p.name) } else { format!("-{}", p.name) };
            let body = if p.is_switch { name } else { format!("{name} {}", ty(p)) };
            parts.push(if i.mandatory { body } else { format!("[{body}]") });
        }
        if m.should_process {
            parts.push("[-WhatIf] [-Confirm]".into());
        }
        if m.advanced || m.is_cmdlet {
            parts.push("[<CommonParameters>]".into());
        }
        out.push(format!("{name} {}", parts.join(" ")));
    }
    out
}

/// Default value expression of a script parameter, if it is a constant.
pub fn const_default(b: &BlockAst, i: usize) -> Option<Value> {
    match &b.params.as_ref()?.params.get(i)?.default.as_ref()?.kind {
        ExprKind::Const(v) => Some(v.clone()),
        _ => None,
    }
}
