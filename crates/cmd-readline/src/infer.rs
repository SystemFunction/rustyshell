//! What value would an expression have? Completion needs members of things
//! that have not run yet. Harmless parts are evaluated, commands are
//! represented by a sample of what they return.

use crate::scan::{Assign, Scan};
use rsh_core::ast::*;
use rsh_core::interp::Shell;
use rsh_core::parser;
use rsh_core::pipeline::CommandRef;
use rsh_core::provider::CmdInfo;
use rsh_core::types::{ClassDef, Ty};
use rsh_core::value::{obj, PsHash, PsObject, Value};
use std::rc::Rc;

pub enum Inf {
    Val(Value),
    /// `[type]`
    Static(Ty),
    /// An instance of a class defined in script.
    Instance(Rc<ClassDef>),
}

impl Inf {
    fn val(self) -> Option<Value> {
        match self {
            Inf::Val(v) => Some(v),
            _ => None,
        }
    }
}

pub struct Infer<'a> {
    pub sh: &'a mut Shell,
    pub text: &'a [char],
    pub scan: &'a Scan,
    /// Limits recursion through variables that refer to each other.
    pub depth: usize,
}

/// Commands that hand their input on.
const PASS: [&str; 5] = ["where-object", "sort-object", "tee-object", "get-unique", "out-host"];

/// Harmless commands whose first result shows what they return.
const SAMPLES: &[(&str, &str)] = &[
    ("get-process", "Get-Process -Id $PID"),
    ("get-service", "Get-Service -Name Winmgmt"),
    ("get-date", "Get-Date"),
    ("get-command", "Get-Command Get-Date"),
    ("get-alias", "Get-Alias gci"),
    ("get-variable", "Get-Variable PID"),
    ("get-module", "Get-Module | Select-Object -First 1"),
    ("get-location", "Get-Location"),
    ("get-host", "Get-Host"),
    ("get-psdrive", "Get-PSDrive Env"),
    ("get-psprovider", "Get-PSProvider Environment"),
    ("get-history", "Get-History -Count 1"),
    ("get-culture", "Get-Culture"),
    ("get-uiculture", "Get-Culture"),
    ("get-timezone", "Get-TimeZone"),
    ("get-random", "1"),
    ("get-acl", "Get-Acl $PSHOME"),
    ("get-computerinfo", "$null"),
    ("get-executionpolicy", "Get-ExecutionPolicy"),
    ("get-psreadlineoption", "Get-PSReadLineOption"),
    ("get-psreadlinekeyhandler", "Get-PSReadLineKeyHandler -Chord Enter"),
    ("get-content", "''"),
    ("out-string", "''"),
    ("read-host", "''"),
    ("get-clipboard", "''"),
    ("join-path", "''"),
    ("split-path", "''"),
    ("resolve-path", "Get-Location"),
    ("test-path", "$true"),
    ("get-filehash", "[pscustomobject]@{Algorithm='';Hash='';Path=''}"),
    ("measure-command", "[timespan]0"),
    ("new-timespan", "[timespan]0"),
    ("new-guid", "[guid]::Empty"),
    ("select-string", "'a' | Select-String a"),
    ("select-xml", "[pscustomobject]@{Node=$null;Path='';Pattern=''}"),
    ("start-job", "[pscustomobject]@{Id=1;Name='';PSJobTypeName='';State='';HasMoreData=$true;Location='';Command='';ChildJobs=@();Output=@();Error=@();PSBeginTime=$null;PSEndTime=$null}"),
    ("get-job", "[pscustomobject]@{Id=1;Name='';PSJobTypeName='';State='';HasMoreData=$true;Location='';Command='';ChildJobs=@();Output=@();Error=@();PSBeginTime=$null;PSEndTime=$null}"),
];

impl Infer<'_> {
    /// The value of the text between two positions.
    pub fn range(&mut self, a: usize, b: usize) -> Vec<Value> {
        let t: String = self.text[a..b].iter().collect();
        self.source(&t)
    }
    fn source(&mut self, t: &str) -> Vec<Value> {
        let Ok(b) = parser::parse(t, None) else { return vec![] };
        let Some(s) = b.end.as_ref().and_then(|e| e.last()) else { return vec![] };
        self.stmt(s)
    }

    pub fn expr_text(&mut self, t: &str) -> Option<Inf> {
        let b = parser::parse(t, None).ok()?;
        match &b.end.as_ref()?.last()?.kind {
            StmtKind::Pipe(p) if p.elems.len() == 1 => match &p.elems[0] {
                PipeElem::Expr(e, _) => self.expr(e),
                PipeElem::Command(_) => None,
            },
            _ => None,
        }
    }

    fn stmt(&mut self, s: &Stmt) -> Vec<Value> {
        match &s.kind {
            StmtKind::Pipe(p) => self.pipeline(p),
            StmtKind::Return(Some(s)) => self.stmt(s),
            StmtKind::If { clauses, .. } => clauses.first().and_then(|c| c.1.last()).map_or(vec![], |s| self.stmt(s)),
            _ => vec![],
        }
    }

    pub fn pipeline(&mut self, p: &Pipeline) -> Vec<Value> {
        let mut cur: Vec<Value> = vec![];
        for e in &p.elems {
            cur = match e {
                PipeElem::Expr(e, _) => match self.expr(e).and_then(Inf::val) {
                    Some(v) => v.enumerate().unwrap_or_else(|| vec![v]),
                    None => vec![],
                },
                PipeElem::Command(c) => self.command(c, cur),
            };
            // A few elements tell enough.
            cur.truncate(20);
        }
        cur
    }

    fn strings(&mut self, e: &Expr, o: &mut Vec<String>) {
        match &e.kind {
            ExprKind::Const(v) => o.push(v.to_str().to_string()),
            ExprKind::Comma(l) => l.iter().for_each(|e| self.strings(e, o)),
            _ => {}
        }
    }

    fn command(&mut self, c: &Command, input: Vec<Value>) -> Vec<Value> {
        let Some(name) = c.lname.clone() else { return vec![] };
        let Ok(Some(cmd)) = self.sh.try_resolve(&name) else { return vec![] };
        let lname = match &cmd {
            CommandRef::Cmdlet(m, _) => m.name.to_ascii_lowercase(),
            CommandRef::Function(f) => f.name.to_ascii_lowercase(),
            _ => return vec![Value::str("")],
        };
        if PASS.contains(&lname.as_str()) {
            return input;
        }
        // Arguments by parameter name; positional ones under an empty name.
        let mut args: Vec<(String, Vec<String>)> = vec![(String::new(), vec![])];
        let mut block = None;
        let mut open: Option<String> = None;
        for a in &c.args {
            match a {
                CmdArg::Param { name, value, .. } => {
                    let mut v = vec![];
                    match value {
                        Some(e) => self.strings(e, &mut v),
                        None => open = Some(name.to_ascii_lowercase()),
                    }
                    args.push((name.to_ascii_lowercase(), v));
                }
                CmdArg::Value { expr, .. } => {
                    if let ExprKind::Block(b) = &expr.kind {
                        block.get_or_insert(b.clone());
                    }
                    let i = if open.take().is_some() { args.len() - 1 } else { 0 };
                    let mut v = std::mem::take(&mut args[i].1);
                    self.strings(expr, &mut v);
                    args[i].1 = v;
                }
                _ => {}
            }
        }
        let arg = |n: &str| args.iter().find(|a| !a.0.is_empty() && n.starts_with(&a.0)).map(|a| a.1.clone());
        match lname.as_str() {
            "foreach-object" => {
                let Some(s) = block.as_ref().and_then(|b| b.process.as_ref().or(b.end.as_ref())).and_then(|b| b.last()) else { return vec![] };
                let old = self.sh.global.get(rsh_core::sym::intern("_"));
                let Some(i) = input.first() else { return self.stmt(s) };
                self.sh.global.put(rsh_core::sym::intern("_"), i.clone());
                let r = self.stmt(s);
                self.sh.global.put(rsh_core::sym::intern("_"), old.unwrap_or(Value::Null));
                r
            }
            "select-object" => {
                if let Some(p) = arg("expandproperty").and_then(|p| p.first().cloned()) {
                    return input.first().and_then(|v| self.sh.get_member(v, &p).ok()).map_or(vec![], |v| v.to_vec());
                }
                let names = arg("property").unwrap_or_else(|| args[0].1.clone());
                if names.is_empty() || names.iter().any(|n| n.contains('*')) {
                    return input;
                }
                let o = PsObject::custom();
                for n in names {
                    let v = input.first().and_then(|v| self.sh.get_member(v, &n).ok()).unwrap_or(Value::Null);
                    o.add(&n, v);
                }
                vec![Value::Obj(Rc::new(o))]
            }
            "group-object" => vec![obj("Microsoft.PowerShell.Commands.GroupInfo", [("Count", Value::Int(1)), ("Group", Value::array(input)), ("Name", Value::str("")), ("Values", Value::array(vec![]))])],
            "measure-object" => vec![obj("Microsoft.PowerShell.Commands.GenericMeasureInfo", ["Average", "Count", "Maximum", "Minimum", "Property", "StandardDeviation", "Sum"].map(|n| (n, Value::Null)))],
            "get-member" => vec![obj("Microsoft.PowerShell.Commands.MemberDefinition", ["Definition", "MemberType", "Name", "TypeName"].map(|n| (n, Value::str(""))))],
            "new-object" => {
                let n = arg("typename").or_else(|| Some(args[0].1.clone())).and_then(|a| a.first().cloned());
                n.and_then(|n| self.instance(&n)).and_then(Inf::val).into_iter().collect()
            }
            "get-childitem" | "get-item" | "new-item" | "copy-item" | "move-item" => {
                let p = arg("path").or_else(|| arg("literalpath")).unwrap_or_else(|| args[0].1.clone()).into_iter().next().unwrap_or_default();
                self.items(&p)
            }
            _ => {
                if let Some((_, s)) = SAMPLES.iter().find(|s| s.0 == lname) {
                    return self.run(s);
                }
                // Functions and other commands: their declared output.
                let meta = match &cmd {
                    CommandRef::Cmdlet(m, _) => Some(m.clone()),
                    CommandRef::Function(f) => self.sh.block_meta(&f.name.clone(), &f.block.ast.clone()).ok(),
                    _ => None,
                };
                meta.map_or(vec![], |m| m.output.clone()).iter().filter_map(|t| self.instance(t).and_then(Inf::val)).collect()
            }
        }
    }

    /// Runs one of the sample commands without leaving traces.
    fn run(&mut self, t: &str) -> Vec<Value> {
        let errors = self.sh.errors.items.borrow().len();
        let ok = self.sh.last_ok;
        let streams = self.sh.streams.clone();
        let mut quiet = (*streams).clone();
        quiet[2] = rsh_core::interp::Target::Null;
        self.sh.streams = Rc::new(quiet);
        let mut out = rsh_core::pipeline::Collect::default();
        let _ = self.sh.run_text(t, None, &mut out);
        self.sh.streams = streams;
        self.sh.last_ok = ok;
        let mut e = self.sh.errors.items.borrow_mut();
        let extra = e.len().saturating_sub(errors);
        e.drain(..extra);
        drop(e);
        out.0
    }

    /// A file and a directory, or the first items of another provider.
    fn items(&mut self, p: &str) -> Vec<Value> {
        let mut o = Vec::new();
        let here = if p.is_empty() { ".".to_string() } else { p.to_string() };
        let fs = self.sh.locate_path(&here).map_or(true, |l| l.is_fs());
        let paths: Vec<String> = if fs {
            let exe = std::env::current_exe().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
            let dir = std::path::Path::new(&exe).parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
            vec![exe, dir]
        } else {
            vec![here]
        };
        for p in paths {
            if let Ok(l) = self.sh.locate_path(&p) {
                let prov = l.prov.clone();
                if fs {
                    o.extend(prov.item(self.sh, &l).ok());
                } else if let Ok(n) = prov.names(self.sh, &l.path) {
                    o.extend(n.first().and_then(|n| prov.item(self.sh, &l.child(&n.0)).ok()));
                }
            }
        }
        o
    }

    /// Something of this type.
    pub fn instance(&mut self, name: &str) -> Option<Inf> {
        let ty = self.sh.resolve_type(name)?;
        self.sample(&ty)
    }
    fn sample(&mut self, ty: &Ty) -> Option<Inf> {
        let v = match ty {
            Ty::Class(c) => return Some(Inf::Instance(c.clone())),
            Ty::String => Value::str(""),
            Ty::Array(t) => {
                let v = self.sample(t).and_then(Inf::val);
                Value::array(v.into_iter().collect())
            }
            Ty::Enum(d) => Value::Enum(d.clone(), d.members.first().map_or(0, |m| m.1)),
            Ty::Hashtable | Ty::Ordered | Ty::Dictionary(_) => Value::hash(PsHash::table()),
            Ty::Object | Ty::PSObject => return None,
            ty => {
                let n = ty.full_name();
                match n.as_str() {
                    "System.IO.FileInfo" => self.items("").into_iter().next()?,
                    "System.IO.DirectoryInfo" => self.items("").into_iter().nth(1)?,
                    "System.Diagnostics.Process" => self.run("Get-Process -Id $PID").into_iter().next()?,
                    "System.ServiceProcess.ServiceController" => self.run("Get-Service -Name Winmgmt").into_iter().next()?,
                    "System.Management.Automation.PathInfo" => self.run("Get-Location").into_iter().next()?,
                    "System.Version" => self.run("[version]'1.0'").into_iter().next()?,
                    "System.Uri" => self.run("[uri]'http://localhost'").into_iter().next()?,
                    "System.Xml.XmlDocument" => self.run("[xml]'<a/>'").into_iter().next()?,
                    "System.Text.RegularExpressions.Regex" => self.run("[regex]'a'").into_iter().next()?,
                    "System.Management.Automation.ErrorRecord" => self.sh.errors.items.borrow().first().cloned()?,
                    _ => match ty.default_value() {
                        Value::Null => self.sh.construct(&Rc::new(ty.clone()), &[]).ok()?,
                        v => v,
                    },
                }
            }
        };
        Some(Inf::Val(v))
    }

    fn variable(&mut self, name: &str) -> Option<Inf> {
        if name == "_" || name.eq_ignore_ascii_case("PSItem") {
            if let Some(v) = self.item() {
                return Some(Inf::Val(v));
            }
            let v = self.sh.global.get(rsh_core::sym::intern("_"));
            return v.filter(|v| !v.is_null()).map(Inf::Val);
        }
        if self.depth < 6 {
            self.depth += 1;
            let r = self.assigned(name);
            self.depth -= 1;
            if r.is_some() {
                return r;
            }
        }
        let e = parser::parse(&format!("${{{name}}}"), None).ok()?;
        match &e.end.as_ref()?.first()?.kind {
            StmtKind::Pipe(p) => match &p.elems[0] {
                PipeElem::Expr(e, _) => self.sh.eval(e).ok().filter(|v| !v.is_null()).map(Inf::Val),
                _ => None,
            },
            _ => None,
        }
    }

    /// A variable that is set in the input itself.
    fn assigned(&mut self, name: &str) -> Option<Inf> {
        let l: Vec<Assign> = self.scan.assigns.iter().filter(|a| a.name.eq_ignore_ascii_case(name)).cloned().collect();
        for a in l.iter().rev() {
            if let Some(t) = &a.ty {
                if let Some(i) = self.instance(t) {
                    return Some(i);
                }
            }
            if let Some((s, e)) = a.value {
                let t: String = self.text[s..e].iter().collect();
                if !a.each {
                    if let Some(i) = self.expr_text(&t) {
                        return Some(i);
                    }
                }
                let v = self.source(&t);
                if !v.is_empty() {
                    let one = a.each || v.len() == 1;
                    return Some(Inf::Val(if one { v[0].clone() } else { Value::array(v) }));
                }
            }
        }
        None
    }

    /// `$_` in the innermost block that is an argument in a pipeline.
    pub fn item(&mut self) -> Option<Value> {
        for i in (1..self.scan.frames.len()).rev() {
            if self.scan.frames[i].open != '{' {
                continue;
            }
            let up = &self.scan.frames[i - 1].seg;
            if let (Some(a), Some(b)) = (up.pipe.first(), up.pipe.last()) {
                let (a, b) = (a.0, b.1);
                return self.range(a, b).into_iter().next();
            }
            let first = up.words.first().map(|w| self.text[w.start..w.end].iter().collect::<String>().to_ascii_lowercase());
            if first.as_deref() == Some("catch") {
                return self.sh.errors.items.borrow().first().cloned();
            }
        }
        None
    }

    pub fn expr(&mut self, e: &Expr) -> Option<Inf> {
        if self.depth > 40 {
            return None;
        }
        self.depth += 1;
        let r = self.expr_(e);
        self.depth -= 1;
        r
    }

    fn value(&mut self, e: &Expr) -> Option<Value> {
        self.expr(e).and_then(Inf::val)
    }

    fn expr_(&mut self, e: &Expr) -> Option<Inf> {
        Some(Inf::Val(match &e.kind {
            ExprKind::Const(v) => v.clone(),
            ExprKind::Expand(_) => Value::str(""),
            ExprKind::Var(v) => match &v.scope {
                Scoped::Drive(_) => self.sh.eval(e).ok().filter(|v| !v.is_null())?,
                _ => return self.variable(&v.name),
            },
            ExprKind::Block(_) => self.sh.eval(e).ok()?,
            ExprKind::Type(t) => return self.sh.resolve_type(&t.name).map(Inf::Static),
            ExprKind::Cast(t, v) => {
                let ty = self.sh.resolve_type(&t.name)?;
                let v = self.value(v);
                if let Some(v) = v {
                    if let Ok(r) = self.sh.convert(&v, &ty) {
                        return Some(Inf::Val(r));
                    }
                }
                return self.sample(&ty);
            }
            ExprKind::Attributed(_, v) => return self.expr(v),
            ExprKind::Hash(l) => {
                let h = PsHash::ordered();
                for (k, v) in l {
                    if let ExprKind::Const(k) = &k.kind {
                        let v = self.stmt(v);
                        h.set(k.clone(), Value::from_output(v));
                    }
                }
                let h = Value::hash(h);
                // The order only matters for `[ordered]` and objects.
                h
            }
            ExprKind::Paren(s) => match &s.kind {
                StmtKind::Pipe(p) if p.elems.len() == 1 => match &p.elems[0] {
                    PipeElem::Expr(e, _) => return self.expr(e),
                    _ => Value::from_output(self.stmt(s)),
                },
                _ => Value::from_output(self.stmt(s)),
            },
            ExprKind::SubExpr(b) => Value::from_output(self.stmt(b.last()?)),
            ExprKind::ArrayExpr(b) => Value::array(b.last().map_or(vec![], |s| self.stmt(s))),
            ExprKind::Comma(l) => Value::array(l.iter().filter_map(|e| self.value(e)).collect()),
            ExprKind::Assign { value, .. } => Value::from_output(self.stmt(value)),
            ExprKind::Ternary(t) => return self.expr(&t.1),
            ExprKind::Coalesce(a, b) => return self.expr(a).or_else(|| self.expr(b)),
            ExprKind::And(..) | ExprKind::Or(..) | ExprKind::Not(_) => Value::Bool(true),
            ExprKind::Binary(op, a, _) => match op {
                BinOp::Cmp(CmpKind::Split, _) => Value::strings([""]),
                BinOp::Cmp(CmpKind::Replace, _) | BinOp::Format | BinOp::Join => Value::str(""),
                BinOp::Cmp(..) | BinOp::Is | BinOp::IsNot | BinOp::Xor => Value::Bool(true),
                BinOp::Range => Value::array(vec![Value::Int(1)]),
                BinOp::As => return None,
                _ => return self.expr(a),
            },
            ExprKind::Index { obj, idx, .. } => {
                let o = self.value(obj)?;
                let i = match &idx.kind {
                    ExprKind::Const(i) => i.clone(),
                    _ => Value::Int(0),
                };
                self.sh.index(&o, &i).ok().filter(|v| !v.is_null()).or_else(|| o.enumerate().and_then(|v| v.first().cloned()))?
            }
            ExprKind::Member { obj, name, is_static, .. } => {
                let MemberName::Const(n) = &**name else { return None };
                if *is_static {
                    return self.sh.eval(e).ok().filter(|v| !v.is_null()).map(Inf::Val);
                }
                match self.expr(obj)? {
                    Inf::Val(o) => self.sh.get_member(&o, n).ok().filter(|v| !v.is_null())?,
                    Inf::Instance(c) => {
                        let ty = c.chain().iter().find_map(|c| c.props.iter().find(|p| p.name.eq_ignore_ascii_case(n)).map(|p| p.ty.clone()))?;
                        return self.sample(&ty);
                    }
                    Inf::Static(_) => return None,
                }
            }
            ExprKind::Call { obj, name, args, is_static, .. } => {
                let MemberName::Const(n) = &**name else { return None };
                let vals: Option<Vec<Value>> = args.iter().map(|a| if let ExprKind::Const(v) = &a.kind { Some(v.clone()) } else { None }).collect();
                if *is_static {
                    let Inf::Static(ty) = self.expr(obj)? else { return None };
                    if n.eq_ignore_ascii_case("new") {
                        return self.sample(&ty);
                    }
                    let full = ty.full_name();
                    const PURE: [&str; 11] = ["System.Math", "System.String", "System.IO.Path", "System.DateTime", "System.TimeSpan", "System.Convert", "System.Guid", "System.Text.RegularExpressions.Regex", "System.Text.Encoding", "System.Version", "System.Char"];
                    if vals.is_some() && PURE.contains(&full.as_str()) || full == "System.Environment" && n.to_ascii_lowercase().starts_with("get") {
                        return self.sh.eval(e).ok().filter(|v| !v.is_null()).map(Inf::Val);
                    }
                    return None;
                }
                match self.expr(obj)? {
                    Inf::Val(o) => {
                        // Methods of simple values change nothing.
                        let pure = matches!(o, Value::Str(_) | Value::Date(_) | Value::Span(_) | Value::Guid(_) | Value::Char(_)) || o.is_number();
                        if n.eq_ignore_ascii_case("GetType") || n.eq_ignore_ascii_case("ToString") || pure {
                            match vals.and_then(|v| self.sh.call_member(&o, n, &v).ok()) {
                                Some(v) => v,
                                None if pure => o,
                                None => return None,
                            }
                        } else {
                            return None;
                        }
                    }
                    Inf::Instance(c) => {
                        let ty = c.chain().iter().find_map(|c| c.methods.iter().find(|m| m.name.eq_ignore_ascii_case(n)).map(|m| m.ret.clone()))?;
                        return self.sample(&ty);
                    }
                    Inf::Static(_) => return None,
                }
            }
            _ => return None,
        }))
    }
}

/// Metadata of the command a name stands for.
pub fn command_meta(sh: &mut Shell, name: &str) -> Option<Rc<rsh_core::binder::CmdMeta>> {
    let c = sh.try_resolve(name).ok()??;
    if let CommandRef::App(_) = c {
        return None;
    }
    CmdInfo { cmd: c, alias: None }.meta(sh).ok()?
}
