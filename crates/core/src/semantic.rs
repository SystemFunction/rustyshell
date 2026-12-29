//! Checks of classes and enums that PowerShell makes before a script runs:
//! members defined twice, methods that do not return, variables that are never
//! assigned, broken initial values.

use crate::ast::*;
use crate::parser::ParseError;
use crate::types::Ty;
use crate::value::Value;
use std::collections::HashMap;
use std::rc::Rc;

/// Looks up a type by name; `None` when the caller cannot tell.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<Ty>;

struct Checker<'a> {
    src: Rc<Source>,
    errs: Vec<ParseError>,
    /// Errors PowerShell reports only when it creates the types.
    late: Vec<ParseError>,
    find: Option<Lookup<'a>>,
    /// Classes and enums defined so far, in lower case.
    known: Vec<String>,
    /// The class whose members are checked.
    class: Rc<str>,
}

/// Checks all type definitions of a script and its nested blocks of statements.
/// Those that show only when it runs are kept in the block.
pub fn check(b: &BlockAst, find: Option<Lookup>) -> Vec<ParseError> {
    let mut c = Checker { src: b.src.clone(), errs: Vec::new(), late: Vec::new(), find, known: Vec::new(), class: "".into() };
    for body in [&b.dynamic, &b.begin, &b.process, &b.end, &b.clean].into_iter().flatten() {
        c.types(body);
    }
    if let Some(e) = c.late.into_iter().next() {
        let _ = b.late.set(Box::new(e));
    }
    c.errs
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

impl Checker<'_> {
    fn err(&mut self, id: &'static str, span: Span, msg: impl Into<String>) {
        self.errs.push(ParseError { msg: msg.into(), id, span, incomplete: false });
    }
    fn late(&mut self, id: &'static str, span: Span, msg: impl Into<String>) {
        self.late.push(ParseError { msg: msg.into(), id, span, incomplete: false });
    }

    /// Definitions among the statements of one block.
    fn types(&mut self, body: &Body) {
        let mut seen: Vec<String> = Vec::new();
        let enums: Vec<(&EnumAst, Span)> = body.iter().filter_map(|s| if let StmtKind::Enum(e) = &s.kind { Some((&**e, s.span)) } else { None }).collect();
        let classes: Vec<&ClassAst> = body.iter().filter_map(|s| if let StmtKind::Class(c) = &s.kind { Some(&**c) } else { None }).collect();
        for s in body {
            let name = match &s.kind {
                StmtKind::Class(c) => &c.name,
                StmtKind::Enum(e) => &e.name,
                _ => continue,
            };
            let l = lower(name);
            if seen.contains(&l) {
                self.err("MemberAlreadyDefined", s.span, format!("The member '{name}' is already defined."));
            }
            seen.push(l);
        }
        self.cycles(&enums);
        // Types can be used in front of their definition.
        self.known.extend(enums.iter().map(|e| lower(&e.0.name)));
        self.known.extend(classes.iter().map(|c| lower(&c.name)));
        for s in body {
            match &s.kind {
                StmtKind::Class(c) => {
                    self.bases(c, s.span, &classes);
                    self.resource(c, &classes);
                }
                StmtKind::Enum(e) => self.enumeration(e),
                _ => {}
            }
        }
        for c in classes {
            self.class(c);
        }
    }

    // ---- types ---------------------------------------------------------------

    fn exists(&self, name: &str) -> bool {
        let Some(find) = self.find else { return true };
        let base = name.trim_end_matches(['[', ']', ',']);
        let outer = base.split(['[', ',']).next().unwrap_or(base).trim();
        self.known.contains(&lower(outer)) || find(base).is_some() || find(outer).is_some()
            // An argument of a generic type may be a class of this script.
            || base.contains('[') && self.known.iter().any(|k| lower(base).contains(&format!("[{k}")))
    }

    fn type_ref(&mut self, t: &TypeName) {
        if !self.exists(&t.name) {
            // Without the bracket of a type literal.
            let at = t.span.0 + u32::from(self.src.slice(t.span).starts_with('['));
            self.err("TypeNotFound", (at, at + t.name.len() as u32), format!("Unable to find type [{}].", t.name));
        }
    }

    fn bases(&mut self, c: &ClassAst, span: Span, classes: &[&ClassAst]) {
        let class_named = |n: &str| classes.iter().find(|x| x.name.eq_ignore_ascii_case(n)).copied();
        for (i, b) in c.bases.iter().enumerate() {
            if b.name.ends_with(']') && b.name.trim_end_matches(']').ends_with(['[', ',']) {
                self.late("SubtypeArray", b.span, format!("Invalid base type '{}'. Base type cannot be an array.", b.name));
                continue;
            }
            if !self.exists(&b.name) {
                self.err("TypeNotFound", b.span, format!("Unable to find type [{}].", b.name));
                continue;
            }
            let own = self.known.contains(&lower(&b.name));
            if i > 0 && own && class_named(&b.name).is_some() {
                self.late("InterfaceNameExpected", b.span, format!("'{}': Interface name expected.", b.name));
            }
            if !own {
                let n = lower(&b.name);
                let sealed = matches!(n.trim_start_matches("system."), "string" | "int" | "int32" | "long" | "int64" | "double" | "bool" | "boolean" | "char" | "datetime" | "guid" | "version" | "byte" | "decimal" | "timespan");
                if sealed {
                    self.late("SealedBaseClass", b.span, format!("Cannot inherit from sealed class '{}'.", b.name));
                }
            }
            if i == 0 && own {
                if let Some(base) = class_named(&b.name) {
                    let ctors = |x: &ClassAst| -> Vec<usize> { x.methods.iter().filter(|m| !m.is_static && m.name.eq_ignore_ascii_case(&x.name)).map(|m| m.body.params.as_ref().map_or(0, |p| p.params.len())).collect() };
                    let of_base = ctors(base);
                    if ctors(c).is_empty() && !of_base.is_empty() && !of_base.contains(&0) {
                        self.late("BaseClassNoDefaultCtor", span, format!("Base class '{}' does not contain a parameterless constructor.", b.name));
                    }
                }
            }
        }
    }

    /// What a DSC resource must have; its base classes count too.
    fn resource(&mut self, c: &ClassAst, classes: &[&ClassAst]) {
        let is = |a: &Attr, n: &str| {
            let l = lower(a.name.rsplit('.').next().unwrap_or(&a.name));
            l.strip_suffix("attribute").unwrap_or(&l) == n
        };
        let Some(at) = c.attrs.iter().find(|a| is(a, "dscresource")).map(|a| a.span) else { return };
        let (mut get, mut set, mut test, mut key) = (false, false, false, false);
        let mut ctors: Vec<usize> = Vec::new();
        let mut next = Some(c);
        let mut depth = 0;
        while let Some(k) = next.filter(|_| depth < 64) {
            for m in &k.methods {
                let n = m.body.params.as_ref().map_or(0, |p| p.params.len());
                let ret = m.ret.as_ref().map(|t| lower(&t.name));
                if depth == 0 && m.name.eq_ignore_ascii_case(&k.name) {
                    ctors.push(n);
                }
                if n > 0 {
                    continue;
                }
                match &*lower(&m.name) {
                    "set" => set |= matches!(ret.as_deref(), None | Some("void" | "system.void")),
                    "test" => test |= matches!(ret.as_deref(), Some("bool" | "boolean" | "system.boolean")),
                    "get" if !get => {
                        get = true;
                        if ret.as_deref() != Some(&*lower(&k.name)) {
                            self.err("DscResourceInvalidGetMethod", m.span, format!("Invalid Get method. Get method must return [{}] and accepts no parameters.", k.name));
                        }
                    }
                    _ => {}
                }
            }
            key |= k.props.iter().flat_map(|p| &p.attrs).any(|a| is(a, "dscproperty") && a.named.iter().any(|n| n.0.eq_ignore_ascii_case("Key")) || is(a, "dscproperty") && a.args.iter().any(|e| self.src.slice(e.span).eq_ignore_ascii_case("Key")));
            next = k.bases.first().and_then(|b| classes.iter().find(|x| x.name.eq_ignore_ascii_case(&b.name)).copied());
            depth += 1;
        }
        let n = &c.name;
        if !set {
            self.err("DscResourceMissingSetMethod", at, format!("The DSC resource '{n}' is missing a Set method that returns [void] and accepts no parameters."));
        }
        if !get {
            self.err("DscResourceMissingGetMethod", at, format!("The DSC resource '{n}' is missing a Get method that returns [{n}] and accepts no parameters."));
        }
        if !test {
            self.err("DscResourceMissingTestMethod", at, format!("The DSC resource '{n}' is missing a Test method that returns [bool] and accepts no parameters."));
        }
        if !ctors.is_empty() && !ctors.contains(&0) {
            self.err("DscResourceMissingDefaultConstructor", at, format!("The DSC resource '{n}' has no default constructor."));
        }
        if !key {
            self.err("DscResourceMissingKeyProperty", at, format!("The DSC resource '{n}' must have at least one key property (using the syntax [DscProperty(Key)].)"));
        }
    }

    /// Named arguments of `[Cmdlet()]`.
    fn cmdlet_attribute(&mut self, a: &Attr) {
        const PROPS: &str = "DefaultParameterSetName, SupportsShouldProcess, SupportsPaging, SupportsTransactions, ConfirmImpact, HelpUri, RemotingCapability";
        for (n, e) in &a.named {
            let Some(e) = e else { continue };
            let text = lower(&self.src.text[a.span.0 as usize..e.span.0 as usize]);
            let at = a.span.0 + text.rfind(&*lower(n)).unwrap_or(0) as u32;
            if n.eq_ignore_ascii_case("NounName") || n.eq_ignore_ascii_case("VerbName") {
                self.err("ReadOnlyProperty", (at, e.span.1), format!("\"{n}\" is a ReadOnly property."));
            } else if !PROPS.split(", ").any(|p| p.eq_ignore_ascii_case(n)) {
                self.err("PropertyNotFoundForAttribute", (at, e.span.1), format!("Property '{n}' cannot be found for attribute 'System.Management.Automation.CmdletAttribute'. Specify one of the following properties: {PROPS}."));
            } else if is_dynamic(e) {
                self.err("ParameterAttributeArgumentNeedsToBeConstant", e.span, "Attribute argument must be a constant.");
            }
        }
    }

    // ---- enums ---------------------------------------------------------------

    fn cycles(&mut self, enums: &[(&EnumAst, Span)]) {
        fn refs(e: &Expr, out: &mut Vec<String>) {
            match &e.kind {
                ExprKind::Type(t) => out.push(lower(&t.name)),
                ExprKind::Member { obj, .. } => refs(obj, out),
                ExprKind::Binary(_, a, b) => {
                    refs(a, out);
                    refs(b, out);
                }
                ExprKind::Unary(_, a) | ExprKind::Cast(_, a) => refs(a, out),
                _ => {}
            }
        }
        let uses: Vec<Vec<usize>> = enums
            .iter()
            .map(|(e, _)| {
                let mut v = Vec::new();
                e.members.iter().filter_map(|m| m.1.as_ref()).for_each(|x| refs(x, &mut v));
                v.iter().filter_map(|n| enums.iter().position(|x| lower(&x.0.name) == *n && !std::ptr::eq(x.0, *e))).collect()
            })
            .collect();
        for i in 0..enums.len() {
            let (mut open, mut done) = (uses[i].clone(), vec![false; enums.len()]);
            while let Some(j) = open.pop() {
                if j == i {
                    self.late("CycleInEnumInitializers", enums[i].1, "Cannot define enum because of a cycle in the initialization expressions.");
                    break;
                }
                if !std::mem::replace(&mut done[j], true) {
                    open.extend(&uses[j]);
                }
            }
        }
    }

    fn enumeration(&mut self, e: &EnumAst) {
        let (name, lo, hi): (&str, i128, i128) = match e.underlying.as_ref().map(|t| lower(t.name.trim_start_matches("System.").trim_start_matches("system."))).as_deref() {
            None | Some("int" | "int32") => ("int", i32::MIN.into(), i32::MAX.into()),
            Some("byte") => ("byte", 0, 255),
            Some("sbyte") => ("sbyte", -128, 127),
            Some("short" | "int16") => ("short", i16::MIN.into(), i16::MAX.into()),
            Some("ushort" | "uint16") => ("ushort", 0, u16::MAX.into()),
            Some("uint" | "uint32") => ("uint", 0, u32::MAX.into()),
            Some("long" | "int64") => ("long", i64::MIN.into(), i64::MAX.into()),
            Some("ulong" | "uint64") => ("ulong", 0, u64::MAX.into()),
            Some(_) => {
                let t = e.underlying.as_ref().unwrap();
                self.err(
                    "InvalidUnderlyingType",
                    t.span,
                    format!("'{}' is not a valid underlying type for enums. Expected a builtin integral type (one of byte, sbyte, short, ushort, int, uint, long or ulong)", t.name),
                );
                return;
            }
        };
        let mut seen = Vec::new();
        let mut next = Some(0i128);
        for (i, (n, v)) in e.members.iter().enumerate() {
            let at = e.spans.get(i).copied().unwrap_or((0, 0));
            let l = lower(n);
            if seen.contains(&l) {
                self.late("MemberAlreadyDefined", at, format!("The member '{n}' is already defined."));
            }
            seen.push(l);
            let mut pos = at;
            if let Some(x) = v {
                pos = x.span;
                match constant(x) {
                    Const::Num(v) => next = Some(v),
                    Const::Unknown => next = None,
                    Const::Text => {
                        self.late("CannotConvertValue", x.span, format!("Cannot convert value to type \"{name}\"."));
                        next = None;
                    }
                    Const::Dynamic => {
                        self.late("EnumeratorValueMustBeConstant", x.span, "Enumerator value must be a constant value.");
                        next = None;
                    }
                }
            }
            if let Some(x) = next {
                if x < lo || x > hi {
                    self.late("EnumeratorValueOutOfBounds", pos, format!("Enumerator value is either too large or too small for {name}."));
                    next = None;
                }
            }
            // With flags every value without a number is the next bit.
            next = if e.flags { None } else { next.map(|x| x + 1) };
        }
    }

    // ---- classes -------------------------------------------------------------

    fn class(&mut self, c: &ClassAst) {
        self.class = c.name.clone();
        self.attributes(&c.attrs, "Class");
        let mut props: Vec<(String, bool)> = Vec::new();
        for p in &c.props {
            let l = lower(&p.name);
            if props.iter().any(|x| x.0 == l) {
                self.late("MemberAlreadyDefined", p.span, format!("The member '{}' is already defined.", p.name));
            }
            props.push((l, p.is_static));
            if let Some(t) = &p.ty {
                self.type_ref(t);
            }
            self.attributes(&p.attrs, "Property");
            if let (true, Some(e)) = (p.is_static, &p.default) {
                let mut f = Flow::new(self, &props, true);
                f.quiet = true;
                f.expr(e);
            }
        }
        let mut seen: Vec<(String, bool, Vec<String>)> = Vec::new();
        for m in &c.methods {
            let params: &[ParamAst] = m.body.params.as_ref().map_or(&[], |p| &p.params);
            let ctor = m.name.eq_ignore_ascii_case(&c.name);
            let sig = (lower(&m.name), ctor && m.is_static, params.iter().map(|p| p.ty.as_ref().map_or("object".into(), |t| lower(&t.name))).collect());
            if seen.contains(&sig) {
                self.late("MemberAlreadyDefined", m.span, format!("The member '{}' is already defined.", m.name));
            }
            seen.push(sig);
            if ctor {
                if let Some(t) = &m.ret {
                    self.err("ConstructorCantHaveReturnType", (m.span.0, t.span.1), "A constructor cannot specify a return type.");
                    continue;
                }
                if let (true, Some(p)) = (m.is_static, params.first()) {
                    self.late("StaticConstructorCantHaveParameters", p.span, "A static constructor cannot have any parameters.");
                }
            }
            self.attributes(&m.attrs, "Method");
            if let Some(t) = &m.ret {
                self.type_ref(t);
            }
            for p in params {
                if let Some(t) = &p.ty {
                    self.type_ref(t);
                }
                self.attributes(&p.attrs, "Parameter");
            }
            let void = m.ret.as_ref().is_none_or(|t| matches!(&*lower(&t.name), "void" | "system.void"));
            let mut f = Flow::new(self, &props, m.is_static);
            f.void = void;
            for p in params {
                f.set(&p.name);
                f.params.push(lower(&p.name));
            }
            for a in m.base_args.iter().flatten() {
                f.expr(a);
            }
            for body in [&m.body.begin, &m.body.process, &m.body.end].into_iter().flatten() {
                f.body(body);
            }
            if f.live.is_some() && !void {
                let at = m.name_at;
                self.err("MethodHasCodePathNotReturn", (at, at + m.name.len() as u32), "Not all code path returns value within method.");
            }
        }
    }

    fn attributes(&mut self, list: &[Attr], on: &str) {
        for a in list {
            let n = lower(a.name.trim_end_matches("Attribute"));
            let short = n.rsplit('.').next().unwrap_or(&n);
            // Where the attribute may stand.
            let valid = match short {
                "flags" => "Enum",
                "parameter" | "validateset" | "validaterange" | "validatepattern" | "validatelength" | "validatecount" | "validatescript" | "validatenotnull" | "validatenotnullorempty" | "validatenotnullorwhitespace" | "validatedrive" | "validateuserdrive" | "allownull"
                | "allowemptystring" | "allowemptycollection" | "supportswildcards" | "dscproperty" => "Property, Field",
                "cmdlet" | "cmdletbinding" | "dscresource" => "Class",
                _ => {
                    let known = matches!(short, "alias" | "outputtype" | "obsolete" | "hidden" | "serializable" | "experimental" | "noresolvename" | "nonserialized" | "diagnosticattribute" | "suppressmessage");
                    if !known && self.find.is_some() && !self.exists(&a.name) && !self.exists(&format!("{}Attribute", a.name)) {
                        self.err(
                            "CustomAttributeTypeNotFound",
                            (a.span.0 + 1, a.span.0 + 1 + a.name.len() as u32),
                            format!("Cannot find the type for custom attribute '{}'. Make sure that the assembly that contains this type is loaded.", a.name),
                        );
                    }
                    continue;
                }
            };
            if short == "cmdlet" {
                self.cmdlet_attribute(a);
            }
            if !valid.split(", ").any(|v| v == on) {
                let name = if short == "flags" { "System.FlagsAttribute".into() } else { self.find.and_then(|f| f(&a.name).or_else(|| f(&format!("{}Attribute", a.name)))).map_or_else(|| a.name.to_string(), |t| t.full_name()) };
                self.err("AttributeNotAllowedOnDeclaration", a.span, format!("Attribute '{name}' is not valid on this declaration. It is valid on '{valid}' declarations only."));
            }
            for e in &a.args {
                if on == "Property" && matches!(e.kind, ExprKind::Block(_)) {
                    self.err("ParameterAttributeArgumentNeedsToBeConstant", e.span, "Attribute argument must be a constant.");
                }
            }
        }
    }
}

/// Whether the value of an expression is known only when it runs.
pub fn is_dynamic(e: &Expr) -> bool {
    matches!(constant(e), Const::Dynamic)
}

enum Const {
    Num(i128),
    Text,
    /// Constant, but its value is not worked out here.
    Unknown,
    Dynamic,
}

fn constant(e: &Expr) -> Const {
    match &e.kind {
        ExprKind::Const(v) => match v {
            Value::Str(s) => s.trim().parse().map_or(Const::Text, Const::Num),
            Value::Int(i) => Const::Num((*i).into()),
            Value::Long(i) => Const::Num((*i).into()),
            _ => Const::Unknown,
        },
        ExprKind::Var(_) | ExprKind::Expand(_) | ExprKind::Call { .. } | ExprKind::Block(_) | ExprKind::SubExpr(_) => Const::Dynamic,
        ExprKind::Unary(UnOp::Neg, x) => match constant(x) {
            Const::Num(v) => Const::Num(-v),
            x => x,
        },
        ExprKind::Binary(op, a, b) => match (constant(a), constant(b)) {
            (Const::Dynamic, _) | (_, Const::Dynamic) => Const::Dynamic,
            (Const::Num(a), Const::Num(b)) => match op {
                BinOp::Add => Const::Num(a + b),
                BinOp::Sub => Const::Num(a - b),
                BinOp::Mul => a.checked_mul(b).map_or(Const::Unknown, Const::Num),
                BinOp::BOr => Const::Num(a | b),
                BinOp::BAnd => Const::Num(a & b),
                _ => Const::Unknown,
            },
            _ => Const::Unknown,
        },
        ExprKind::Member { obj, name, .. } => {
            let (ExprKind::Type(t), MemberName::Const(n)) = (&obj.kind, &**name) else { return Const::Unknown };
            let max = n.eq_ignore_ascii_case("MaxValue");
            if !max && !n.eq_ignore_ascii_case("MinValue") {
                return Const::Unknown;
            }
            let (lo, hi): (i128, i128) = match &*lower(&t.name) {
                "int" | "int32" | "system.int32" => (i32::MIN.into(), i32::MAX.into()),
                "byte" => (0, 255),
                "uint" | "uint32" => (0, u32::MAX.into()),
                "long" | "int64" => (i64::MIN.into(), i64::MAX.into()),
                _ => return Const::Unknown,
            };
            Const::Num(if max { hi } else { lo })
        }
        _ => Const::Unknown,
    }
}

// ---- variables and returns of a method -----------------------------------------------

/// Assigned variables; one bit for each name of the method.
type Set = Vec<u64>;

fn meet(a: Option<Set>, b: Option<Set>) -> Option<Set> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.iter().zip(&b).map(|(x, y)| x & y).collect()),
        (a, b) => a.or(b),
    }
}

struct Loop {
    label: Option<Rc<str>>,
    breaks: Option<Set>,
    continues: Option<Set>,
}

struct Flow<'c, 'a> {
    c: &'c mut Checker<'a>,
    props: &'c [(String, bool)],
    params: Vec<String>,
    is_static: bool,
    void: bool,
    ids: HashMap<String, usize>,
    /// What is assigned here; `None` after a statement that leaves the method.
    live: Option<Set>,
    loops: Vec<Loop>,
    /// Number of loops around the innermost `finally`.
    fence: Option<usize>,
    /// No reports about variables.
    quiet: bool,
    /// In a script block of the method, where only labels are checked.
    nested: bool,
}

/// Automatic variables that methods may read.
const FREE: &[&str] = &[
    "_", "args", "input", "psitem", "this", "matches", "error", "pscmdlet", "pwd", "psscriptroot", "myinvocation", "null", "true", "false", "lastexitcode", "?", "psboundparameters", "stacktrace", "pscommandpath", "nestedpromptlevel", "outputencoding",
    "psapplicationoutputencoding",
];

impl<'c, 'a> Flow<'c, 'a> {
    fn new(c: &'c mut Checker<'a>, props: &'c [(String, bool)], is_static: bool) -> Self {
        Flow { c, props, params: vec![], is_static, void: true, ids: HashMap::new(), live: Some(vec![]), loops: vec![], fence: None, quiet: false, nested: false }
    }

    fn id(&mut self, name: &str) -> usize {
        let n = self.ids.len();
        *self.ids.entry(lower(name)).or_insert(n)
    }
    fn set(&mut self, name: &str) {
        let i = self.id(name);
        if let Some(s) = &mut self.live {
            if s.len() <= i / 64 {
                s.resize(i / 64 + 1, 0);
            }
            s[i / 64] |= 1 << (i % 64);
        }
    }
    fn read(&mut self, v: &VarRef, span: Span) {
        if v.name.eq_ignore_ascii_case("this") && self.is_static {
            self.c.err("NonStaticMemberAccessInStaticMember", span, "Cannot access the non-static member 'this' in a static method or initializer of a static property.");
        }
        if self.quiet || !matches!(v.scope, Scoped::None | Scoped::Local | Scoped::Private) {
            return;
        }
        let i = self.id(&v.name);
        let Some(s) = &self.live else { return };
        let known = s.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1);
        if !known && !FREE.contains(&&*lower(&v.name)) {
            self.c.err("VariableNotLocal", span, "Variable is not assigned in the method.");
        }
    }

    fn body(&mut self, b: &Body) {
        for s in b {
            self.stmt(s);
        }
    }

    /// Runs a part whose assignments may not happen.
    fn maybe(&mut self, f: impl FnOnce(&mut Self)) {
        let before = self.live.clone();
        f(self);
        self.live = before;
    }

    fn in_loop(&mut self, label: &Option<Rc<str>>, f: impl FnOnce(&mut Self)) -> Loop {
        self.loops.push(Loop { label: label.clone(), breaks: None, continues: None });
        f(self);
        self.loops.pop().unwrap()
    }

    fn pipeline(&mut self, p: &Pipeline) {
        for e in &p.elems {
            let redirs = match e {
                PipeElem::Expr(e, r) => {
                    self.expr(e);
                    r
                }
                PipeElem::Command(c) => {
                    self.expr(&c.target);
                    for a in &c.args {
                        match a {
                            CmdArg::Param { value: Some(e), .. } | CmdArg::Value { expr: e, .. } => self.expr(e),
                            CmdArg::Splat(v) => {
                                let text = self.c.src.slice(c.span);
                                let at = text.find(&format!("@{}", v.name)).map_or(c.span, |i| (c.span.0 + i as u32, c.span.0 + (i + 1 + v.name.len()) as u32));
                                self.read(v, at);
                            }
                            _ => {}
                        }
                    }
                    &c.redirs
                }
            };
            for r in redirs {
                if let RedirTo::File { target, .. } = &r.to {
                    self.expr(target);
                }
            }
        }
    }

    fn opt(&mut self, s: &Option<Box<Stmt>>) {
        if let Some(s) = s {
            self.stmt(s);
        }
    }

    fn leave(&mut self, s: &Stmt, to: &Option<Expr>, brk: bool) {
        let name = to.as_ref().and_then(|e| if let ExprKind::Const(Value::Str(s)) = &e.kind { Some(s.clone()) } else { None });
        let hit = match &name {
            Some(n) => self.loops.iter().rposition(|l| l.label.as_ref().is_some_and(|x| x.eq_ignore_ascii_case(n))),
            None => self.loops.len().checked_sub(1),
        };
        if let (Some(n), None) = (&name, hit) {
            self.c.err("LabelNotFound", s.span, format!("The label '{n}' was not found."));
        } else if to.is_some() && name.is_none() {
            self.expr(to.as_ref().unwrap());
        }
        let live = self.live.take();
        if let Some(h) = hit {
            let l = &mut self.loops[h];
            let slot = if brk { &mut l.breaks } else { &mut l.continues };
            *slot = meet(slot.take(), live);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Pipe(p) => self.pipeline(p),
            StmtKind::Background(x) => self.stmt(x),
            StmtKind::Chain(v) => {
                self.pipeline(&v[0].1);
                self.maybe(|f| v[1..].iter().for_each(|x| f.pipeline(&x.1)));
            }
            StmtKind::If { clauses, els } => {
                let mut end = None;
                for (c, b) in clauses {
                    self.stmt(c);
                    let after = self.live.clone();
                    self.body(b);
                    end = meet(end, self.live.take());
                    self.live = after;
                }
                if let Some(b) = els {
                    self.body(b);
                }
                self.live = meet(end, self.live.take());
            }
            StmtKind::While { label, cond, body } => {
                self.stmt(cond);
                let after = self.live.clone();
                self.in_loop(label, |f| f.body(body));
                self.live = after;
            }
            StmtKind::DoWhile { label, cond, body, .. } => {
                let l = self.in_loop(label, |f| f.body(body));
                self.live = meet(self.live.take(), l.continues);
                self.stmt(cond);
                self.live = meet(self.live.take(), l.breaks);
            }
            StmtKind::For { label, init, cond, step, body } => {
                self.opt(init);
                self.opt(cond);
                let after = self.live.clone();
                let l = self.in_loop(label, |f| f.body(body));
                self.live = meet(self.live.take(), l.continues);
                self.opt(step);
                self.live = if cond.is_some() { after } else { l.breaks };
            }
            StmtKind::ForEach { label, var, expr, body } => {
                self.stmt(expr);
                self.set(&var.name);
                let after = self.live.clone();
                self.in_loop(label, |f| f.body(body));
                self.live = after;
            }
            StmtKind::Switch(w) => {
                if let Some(e) = &w.file {
                    self.expr(e);
                }
                if let Some(s) = &w.input {
                    self.stmt(s);
                }
                let after = self.live.clone();
                self.in_loop(&w.label, |f| {
                    for (e, b) in &w.clauses {
                        f.maybe(|f| {
                            f.expr(e);
                            f.body(b);
                        });
                    }
                    if let Some(b) = &w.default {
                        f.body(b);
                    }
                });
                self.live = after;
            }
            StmtKind::Try { body, catches, finally } => {
                let before = self.live.clone();
                self.body(body);
                let mut end = self.live.take();
                for c in catches {
                    self.live = before.clone();
                    self.body(&c.body);
                    end = meet(end, self.live.take());
                }
                self.live = end;
                if let Some(b) = finally {
                    let goes_on = self.live.is_some();
                    self.live = before;
                    let fence = self.fence.replace(self.loops.len());
                    self.body(b);
                    self.fence = fence;
                    if !goes_on {
                        self.live = None;
                    }
                }
            }
            StmtKind::Trap { body, .. } => self.maybe(|f| f.body(body)),
            StmtKind::Return(x) => {
                self.opt(x);
                if self.nested {
                    self.live = None;
                    return;
                }
                match (self.void, x) {
                    (true, Some(_)) => self.c.err("VoidMethodHasReturn", s.span, "Invalid return statement within void method."),
                    (false, None) => self.c.err("NonVoidMethodMissingReturnValue", s.span, "Invalid return statement within non-void method."),
                    _ => {}
                }
                self.live = None;
            }
            StmtKind::Throw(x) | StmtKind::Exit(x) => {
                self.opt(x);
                self.live = None;
            }
            StmtKind::Break(l) => self.leave(s, l, true),
            StmtKind::Continue(l) => self.leave(s, l, false),
            StmtKind::Data { name, .. } => {
                if let Some(n) = name {
                    self.set(n);
                }
            }
            StmtKind::Function(_) | StmtKind::Class(_) | StmtKind::Enum(_) | StmtKind::Using { .. } | StmtKind::Error(_) => {}
        }
    }

    fn target(&mut self, e: &Expr, plain: bool) {
        match &e.kind {
            ExprKind::Var(v) => {
                if matches!(v.scope, Scoped::None | Scoped::Local | Scoped::Private) {
                    let l = lower(&v.name);
                    let prop = self.props.iter().find(|p| p.0 == l);
                    if let (Some((_, is_static)), true, false) = (prop, plain && !self.nested && matches!(v.scope, Scoped::None), self.params.contains(&l)) {
                        let id = if *is_static { "MissingTypeInStaticPropertyAssignment" } else { "MissingThis" };
                        let what = if *is_static { format!("[{}]::", self.c.class) } else { "$this.".into() };
                        self.c.err(id, e.span, format!("Cannot assign property, use '{what}{}'.", v.name));
                    }
                    self.set(&v.name);
                }
            }
            ExprKind::Comma(v) => v.iter().for_each(|e| self.target(e, plain)),
            ExprKind::Cast(t, x) => {
                self.c.type_ref(t);
                self.target(x, plain);
            }
            ExprKind::Attributed(_, x) => self.target(x, plain),
            ExprKind::Paren(s) => match &s.kind {
                StmtKind::Pipe(p) if matches!(p.elems.as_slice(), [PipeElem::Expr(..)]) => {
                    if let PipeElem::Expr(e, _) = &p.elems[0] {
                        self.target(e, plain);
                    }
                }
                _ => self.stmt(s),
            },
            _ => self.expr(e),
        }
    }

    fn member(&mut self, n: &MemberName) {
        if let MemberName::Dynamic(e) = n {
            self.expr(e);
        }
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Const(_) | ExprKind::Error(_) => {}
            ExprKind::Block(b) => {
                let mut f = Flow::new(self.c, self.props, self.is_static);
                f.quiet = true;
                f.nested = true;
                for body in [&b.begin, &b.process, &b.end].into_iter().flatten() {
                    f.body(body);
                }
            }
            ExprKind::Type(t) => self.c.type_ref(t),
            ExprKind::Expand(p) => {
                for x in p {
                    if let StrPart::Expr(e) = x {
                        self.expr(e);
                    }
                }
            }
            ExprKind::Var(v) | ExprKind::Splat(v) => self.read(v, e.span),
            ExprKind::Binary(_, a, b) => {
                self.expr(a);
                self.expr(b);
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) => {
                self.expr(a);
                self.maybe(|f| f.expr(b));
            }
            ExprKind::Not(x) | ExprKind::Unary(_, x) => self.expr(x),
            ExprKind::Ternary(x) => {
                self.expr(&x.0);
                let start = self.live.clone();
                self.expr(&x.1);
                let one = std::mem::replace(&mut self.live, start);
                self.expr(&x.2);
                self.live = meet(one, self.live.take());
            }
            ExprKind::Assign { target, value, .. } => {
                self.stmt(value);
                self.target(target, true);
            }
            ExprKind::IncDec { target, .. } => {
                self.expr(target);
                self.target(target, false);
            }
            ExprKind::Cast(t, x) => {
                self.c.type_ref(t);
                self.expr(x);
            }
            ExprKind::Attributed(_, x) => self.expr(x),
            ExprKind::Member { obj, name, .. } => {
                self.expr(obj);
                self.member(name);
            }
            ExprKind::Call { obj, name, args, .. } => {
                self.expr(obj);
                self.member(name);
                args.iter().for_each(|a| self.expr(a));
            }
            ExprKind::Index { obj, idx, .. } => {
                self.expr(obj);
                self.expr(idx);
            }
            ExprKind::Comma(v) => v.iter().for_each(|e| self.expr(e)),
            ExprKind::ArrayExpr(b) | ExprKind::SubExpr(b) => self.body(b),
            ExprKind::Paren(s) => self.stmt(s),
            ExprKind::Hash(kv) => {
                for (k, v) in kv {
                    self.expr(k);
                    self.stmt(v);
                }
            }
        }
    }
}
