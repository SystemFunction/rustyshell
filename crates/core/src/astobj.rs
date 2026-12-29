//! The syntax tree as objects: `$block.Ast`, `[Parser]::ParseInput` and what
//! scripts do with it, such as `FindAll`. The nodes live in one table per
//! script and are made from the interpreter's own tree on request.

use crate::ast::*;
use crate::interp::Shell;
use crate::parser::Tok;
use crate::types::{enum_value, Ty};
use crate::value::*;
use std::rc::Rc;

const NS: &str = "System.Management.Automation.Language.";
const KIND: &str = "System.Management.Automation.Language.TokenKind";

/// Every node type with its base type.
pub const TYPES: &[(&str, &str)] = &[
    ("Ast", ""),
    ("ScriptBlockAst", "Ast"),
    ("ParamBlockAst", "Ast"),
    ("NamedBlockAst", "Ast"),
    ("AttributeBaseAst", "Ast"),
    ("AttributeAst", "AttributeBaseAst"),
    ("TypeConstraintAst", "AttributeBaseAst"),
    ("NamedAttributeArgumentAst", "Ast"),
    ("ParameterAst", "Ast"),
    ("StatementBlockAst", "Ast"),
    ("CatchClauseAst", "Ast"),
    ("MemberAst", "Ast"),
    ("PropertyMemberAst", "MemberAst"),
    ("FunctionMemberAst", "MemberAst"),
    ("RedirectionAst", "Ast"),
    ("MergingRedirectionAst", "RedirectionAst"),
    ("FileRedirectionAst", "RedirectionAst"),
    ("StatementAst", "Ast"),
    ("TypeDefinitionAst", "StatementAst"),
    ("UsingStatementAst", "StatementAst"),
    ("FunctionDefinitionAst", "StatementAst"),
    ("IfStatementAst", "StatementAst"),
    ("DataStatementAst", "StatementAst"),
    ("TryStatementAst", "StatementAst"),
    ("TrapStatementAst", "StatementAst"),
    ("BreakStatementAst", "StatementAst"),
    ("ContinueStatementAst", "StatementAst"),
    ("ReturnStatementAst", "StatementAst"),
    ("ExitStatementAst", "StatementAst"),
    ("ThrowStatementAst", "StatementAst"),
    ("LabeledStatementAst", "StatementAst"),
    ("SwitchStatementAst", "LabeledStatementAst"),
    ("LoopStatementAst", "LabeledStatementAst"),
    ("ForEachStatementAst", "LoopStatementAst"),
    ("ForStatementAst", "LoopStatementAst"),
    ("DoWhileStatementAst", "LoopStatementAst"),
    ("DoUntilStatementAst", "LoopStatementAst"),
    ("WhileStatementAst", "LoopStatementAst"),
    ("PipelineBaseAst", "StatementAst"),
    ("ErrorStatementAst", "PipelineBaseAst"),
    ("ChainableAst", "PipelineBaseAst"),
    ("PipelineChainAst", "ChainableAst"),
    ("PipelineAst", "ChainableAst"),
    ("AssignmentStatementAst", "PipelineBaseAst"),
    ("CommandBaseAst", "StatementAst"),
    ("CommandAst", "CommandBaseAst"),
    ("CommandExpressionAst", "CommandBaseAst"),
    ("CommandElementAst", "Ast"),
    ("CommandParameterAst", "CommandElementAst"),
    ("ExpressionAst", "CommandElementAst"),
    ("ErrorExpressionAst", "ExpressionAst"),
    ("TernaryExpressionAst", "ExpressionAst"),
    ("BinaryExpressionAst", "ExpressionAst"),
    ("UnaryExpressionAst", "ExpressionAst"),
    ("AttributedExpressionAst", "ExpressionAst"),
    ("ConvertExpressionAst", "AttributedExpressionAst"),
    ("MemberExpressionAst", "ExpressionAst"),
    ("InvokeMemberExpressionAst", "MemberExpressionAst"),
    ("BaseCtorInvokeMemberExpressionAst", "InvokeMemberExpressionAst"),
    ("TypeExpressionAst", "ExpressionAst"),
    ("VariableExpressionAst", "ExpressionAst"),
    ("ConstantExpressionAst", "ExpressionAst"),
    ("StringConstantExpressionAst", "ConstantExpressionAst"),
    ("ExpandableStringExpressionAst", "ExpressionAst"),
    ("ScriptBlockExpressionAst", "ExpressionAst"),
    ("ArrayLiteralAst", "ExpressionAst"),
    ("HashtableAst", "ExpressionAst"),
    ("ArrayExpressionAst", "ExpressionAst"),
    ("ParenExpressionAst", "ExpressionAst"),
    ("SubExpressionAst", "ExpressionAst"),
    ("UsingExpressionAst", "ExpressionAst"),
    ("IndexExpressionAst", "ExpressionAst"),
];

/// Property of a node.
enum P {
    Val(Value),
    One(Option<usize>),
    Many(Vec<usize>),
    /// Nodes that belong to another node and are not visited here.
    Ref(Option<usize>),
    Refs(Vec<usize>),
    /// Tuples such as the clauses of `if` and the pairs of a hashtable.
    Pairs(Vec<(usize, usize)>),
    /// Flags of a broken statement: name, token and argument.
    Flags(Vec<(Rc<str>, Value, Option<usize>)>),
    /// Visited, but not a property.
    Hidden(usize),
}

struct Node {
    kind: &'static str,
    span: Span,
    parent: Option<usize>,
    props: Vec<(&'static str, P)>,
    /// Block to evaluate for `GetScriptBlock` and `SafeGetValue`.
    block: Option<Rc<BlockAst>>,
}

struct Tree {
    src: Rc<Source>,
    nodes: Vec<Node>,
}

impl Tree {
    fn children(&self, i: usize) -> Vec<usize> {
        let mut v = Vec::new();
        let node = &self.nodes[i];
        // Visited in source order, which is not the order of the properties.
        let rank = |n: &str| match (node.kind, n) {
            ("InvokeMemberExpressionAst", "Arguments") => 1,
            ("SwitchStatementAst", "Clauses") => 1,
            ("SwitchStatementAst", "Default") => 2,
            ("DoUntilStatementAst" | "DoWhileStatementAst", "Body") => 1,
            ("ForStatementAst", "Condition") => 1,
            ("ForStatementAst", "Iterator") => 2,
            ("ForStatementAst", "Body") => 3,
            ("WhileStatementAst" | "ForEachStatementAst", "Body") => 1,
            ("TrapStatementAst", "Body") => 1,
            _ => 0,
        };
        let mut props: Vec<_> = node.props.iter().collect();
        props.sort_by_key(|p| rank(p.0));
        for (_, p) in props {
            match p {
                P::One(Some(x)) => v.push(*x),
                P::Many(x) => v.extend(x),
                P::Pairs(x) => v.extend(x.iter().flat_map(|(a, b)| [*a, *b])),
                P::Flags(x) => v.extend(x.iter().filter_map(|f| f.2)),
                P::Hidden(x) => v.push(*x),
                _ => {}
            }
        }
        v
    }
}

struct Builder {
    src: Rc<Source>,
    nodes: Vec<Node>,
}

fn b(v: bool) -> P {
    P::Val(Value::Bool(v))
}
fn t(s: &str) -> P {
    P::Val(Value::str(s))
}
fn label(l: &Option<Rc<str>>) -> P {
    P::Val(Value::opt_str(l.clone()))
}
fn kind(k: &str) -> P {
    P::Val(enum_value(KIND, k))
}

impl Builder {
    fn add(&mut self, kind: &'static str, span: Span, props: Vec<(&'static str, P)>) -> usize {
        self.nodes.push(Node { kind, span, parent: None, props, block: None });
        self.nodes.len() - 1
    }

    /// Finds `$name` in the source from `at` on.
    fn var_at(&mut self, name: &str, at: u32, scope: Option<&Scoped>) -> usize {
        let text = self.src.text.clone();
        let rest = &text[at as usize..];
        let low = rest.to_ascii_lowercase();
        let n = name.to_ascii_lowercase();
        let hit = ["$", "${", "@"].iter().filter_map(|p| low.find(&format!("{p}{n}")).map(|i| (i, p.len() + n.len() + usize::from(*p == "${")))).min();
        let span = hit.map_or((at, at), |(i, l)| (at + i as u32, (at + (i + l) as u32).min(text.len() as u32)));
        self.variable(name, scope, span, false)
    }

    fn variable(&mut self, name: &str, scope: Option<&Scoped>, span: Span, splat: bool) -> usize {
        let full = match scope {
            Some(Scoped::Global) => format!("global:{name}"),
            Some(Scoped::Script) => format!("script:{name}"),
            Some(Scoped::Local) => format!("local:{name}"),
            Some(Scoped::Private) => format!("private:{name}"),
            Some(Scoped::Drive(d)) => format!("{d}:{name}"),
            _ => name.to_string(),
        };
        let drive = match scope {
            Some(Scoped::Drive(d)) => Value::Str(d.clone()),
            _ => Value::Null,
        };
        let path = obj(
            "System.Management.Automation.VariablePath",
            [
                ("UserPath", Value::str(&full)),
                ("IsGlobal", Value::Bool(matches!(scope, Some(Scoped::Global)))),
                ("IsLocal", Value::Bool(matches!(scope, Some(Scoped::Local)))),
                ("IsPrivate", Value::Bool(matches!(scope, Some(Scoped::Private)))),
                ("IsScript", Value::Bool(matches!(scope, Some(Scoped::Script)))),
                ("IsUnqualified", Value::Bool(matches!(scope, None | Some(Scoped::None)))),
                ("IsUnscopedVariable", Value::Bool(matches!(scope, None | Some(Scoped::None)))),
                ("IsVariable", Value::Bool(!matches!(scope, Some(Scoped::Drive(_))))),
                ("IsDriveQualified", Value::Bool(!drive.is_null())),
                ("DriveName", drive),
            ],
        );
        if let Value::Obj(o) = &path {
            o.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(&full)));
        }
        let v = self.add("VariableExpressionAst", span, vec![("VariablePath", P::Val(path)), ("Splatted", b(splat)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Object))))]);
        if matches!(scope, Some(Scoped::Using)) {
            return self.add("UsingExpressionAst", span, vec![("SubExpression", P::One(Some(v)))]);
        }
        v
    }

    fn type_name(&self, n: &TypeName) -> Value {
        let name: &str = &n.name;
        let base = name.split('[').next().unwrap_or(name);
        let array = name.ends_with(']') && name.rfind('[').is_some_and(|i| name[i + 1..name.len() - 1].bytes().all(|c| c == b','));
        let o = obj(
            "System.Management.Automation.Language.TypeName",
            [
                ("FullName", Value::str(name)),
                ("Name", Value::str(if array { name } else { base.rsplit_once('.').map_or(name, |_| name) })),
                ("AssemblyName", Value::Null),
                ("IsArray", Value::Bool(array)),
                ("IsGeneric", Value::Bool(!array && name.contains('['))),
                ("Extent", extent(&self.src, n.span)),
            ],
        );
        if let Value::Obj(x) = &o {
            x.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(name)));
        }
        o
    }

    fn constraint(&mut self, n: &TypeName) -> usize {
        let v = self.type_name(n);
        self.add("TypeConstraintAst", n.span, vec![("TypeName", P::Val(v))])
    }

    fn attr(&mut self, a: &Attr) -> usize {
        let args = a.args.iter().map(|e| self.expr(e)).collect();
        let named = a
            .named
            .iter()
            .map(|(n, v)| {
                let text = &self.src.text[a.span.0 as usize..a.span.1 as usize];
                let st = a.span.0 + text.find(&format!("({n}")).or_else(|| text.find(&format!(" {n}"))).or_else(|| text.find(&format!(",{n}"))).map_or(0, |i| i as u32 + 1);
                let word = (st, st + n.len() as u32);
                let (e, span) = match v {
                    Some(e) => (self.expr(e), (st, e.span.1)),
                    // `[Parameter(Mandatory)]` stands for `Mandatory=$true`.
                    None => (self.add("ConstantExpressionAst", word, vec![("Value", P::Val(Value::Bool(true))), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Bool))))]), word),
                };
                self.add("NamedAttributeArgumentAst", span, vec![("ArgumentName", t(n)), ("Argument", P::One(Some(e))), ("ExpressionOmitted", b(v.is_none()))])
            })
            .collect();
        let name = self.type_name(&TypeName { name: a.name.clone(), span: (a.span.0 + 1, a.span.0 + 1 + a.name.len() as u32), cache: Default::default() });
        self.add("AttributeAst", a.span, vec![("TypeName", P::Val(name)), ("PositionalArguments", P::Many(args)), ("NamedArguments", P::Many(named))])
    }

    fn param(&mut self, p: &ParamAst) -> usize {
        let mut attrs: Vec<usize> = p.attrs.iter().map(|a| self.attr(a)).collect();
        if let Some(ty) = &p.ty {
            attrs.push(self.constraint(ty));
        }
        attrs.sort_by_key(|i| self.nodes[*i].span.0);
        let from = attrs.last().map_or(p.span.0, |i| self.nodes[*i].span.1);
        let name = self.var_at(&p.name, from, None);
        let default = p.default.as_ref().map(|e| self.expr(e));
        let ty = p.ty.as_ref().and_then(|t| t.cache.borrow().clone()).unwrap_or(Rc::new(Ty::Object));
        self.add("ParameterAst", p.span, vec![("Attributes", P::Many(attrs)), ("Name", P::One(Some(name))), ("DefaultValue", P::One(default)), ("StaticType", P::Val(Value::Type(ty)))])
    }

    /// Every constructor starts with a call of the one of its base class.
    fn base_call(&mut self, f: &MethodAst, body: usize) {
        let args: Vec<usize> = f.base_args.iter().flatten().map(|e| self.expr(e)).collect();
        let at = self.nodes[body].span.0;
        let text = &self.src.text[f.name_at as usize..at as usize];
        // Without a written call it takes no room.
        let (span, name) = match (&f.base_args, text.to_ascii_lowercase().rfind("base")) {
            (Some(_), Some(i)) => {
                let st = f.name_at + i as u32;
                ((st, f.name_at + text.trim_end().len() as u32), (st, st + 4))
            }
            _ => ((at, at), (at, at)),
        };
        let this = self.variable("this", None, (name.0, name.0), false);
        let ctor = self.string(".ctor", "BareWord", name);
        let call = self.add(
            "BaseCtorInvokeMemberExpressionAst",
            span,
            vec![("Arguments", if args.is_empty() { P::Val(Value::Null) } else { P::Many(args) }), ("Expression", P::One(Some(this))), ("Member", P::One(Some(ctor))), ("Static", b(false)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Object))))],
        );
        let s = self.add("CommandExpressionAst", span, vec![("Expression", P::One(Some(call))), ("Redirections", P::Many(vec![]))]);
        let end = self.nodes[body].props.iter().find_map(|p| if let ("EndBlock", P::One(Some(i))) = (p.0, &p.1) { Some(*i) } else { None });
        if let Some(P::Many(v)) = end.and_then(|e| self.nodes[e].props.iter_mut().find(|p| p.0 == "Statements")).map(|p| &mut p.1) {
            v.insert(0, s);
        }
    }

    /// A semicolon right after a class member belongs to it.
    fn member_span(&self, s: Span) -> Span {
        let s = (s.0, s.0 + self.src.slice(s).trim_end().len() as u32);
        (s.0, s.1 + u32::from(self.src.text[s.1 as usize..].starts_with(';')))
    }

    /// Widens the span of statements to the braces or parentheses around them.
    fn around(&self, body: &Body, or: u32) -> Span {
        let text = self.src.text.as_bytes();
        let (Some(a), Some(z)) = (body.first(), body.last()) else {
            // Nothing inside: the next pair of braces.
            let st = text[or as usize..].iter().position(|c| *c == b'{').map_or(or, |i| or + i as u32);
            let en = text[st as usize..].iter().position(|c| *c == b'}').map_or(st + u32::from(text.get(st as usize) == Some(&b'{')), |i| st + i as u32 + 1);
            return (st, en);
        };
        let (mut st, mut en) = (a.span.0 as usize, z.span.1 as usize);
        while st > 0 && !matches!(text[st - 1], b'{' | b'(') {
            st -= 1;
        }
        while en < text.len() && !matches!(text[en], b'}' | b')') {
            en += 1;
        }
        (st.saturating_sub(1) as u32, (en + 1).min(text.len()) as u32)
    }

    fn body(&mut self, body: &Body, from: u32) -> usize {
        let span = self.around(body, from);
        let (traps, rest): (Vec<&Stmt>, Vec<&Stmt>) = body.iter().partition(|s| matches!(s.kind, StmtKind::Trap { .. }));
        let st = rest.into_iter().map(|s| self.stmt(s)).collect();
        let tr = traps.into_iter().map(|s| self.stmt(s)).collect();
        self.add("StatementBlockAst", span, vec![("Statements", P::Many(st)), ("Traps", P::Many(tr))])
    }

    fn block(&mut self, a: &Rc<BlockAst>) -> usize {
        let mut attrs = Vec::new();
        let (mut param_start, mut param_end): (Option<u32>, Option<u32>) = (None, None);
        // A method without parameters has no parameter block.
        let params = a.params.as_ref().filter(|p| !p.params.is_empty() || !p.attrs.is_empty() || p.span != (0, 0)).map(|p| {
            attrs = p.attrs.iter().map(|x| self.attr(x)).collect();
            let v: Vec<usize> = p.params.iter().map(|x| self.param(x)).collect();
            if p.span == (0, 0) {
                // `function f($a) {}` declares them in front of the block.
                let span = (p.params.first().map_or(a.span.0, |x| x.span.0), p.params.last().map_or(a.span.0, |x| x.span.1));
                return self.add("ParamBlockAst", span, vec![("Attributes", P::Many(std::mem::take(&mut attrs))), ("Parameters", P::Many(v))]);
            }
            param_start = Some(p.span.0);
            param_end = Some(p.span.1);
            self.add("ParamBlockAst", p.span, vec![("Attributes", P::Many(std::mem::take(&mut attrs))), ("Parameters", P::Many(v))])
        });
        let mut using = Vec::new();
        let mut named = |me: &mut Self, body: &Option<Body>, kind_name: &str, span: Span| {
            let body = body.as_ref()?;
            let unnamed = span == (0, 0);
            let (mut st, mut tr) = (Vec::new(), Vec::new());
            for s in body {
                let i = me.stmt(s);
                match s.kind {
                    StmtKind::Trap { .. } => tr.push(i),
                    StmtKind::Using { .. } => using.push(i),
                    _ => st.push(i),
                }
            }
            // An `end` block without its keyword covers its statements.
            let span = match body.iter().find(|s| !matches!(s.kind, StmtKind::Using { .. })) {
                _ if !unnamed => span,
                Some(s) => (param_start.unwrap_or(s.span.0).min(s.span.0), body[body.len() - 1].span.1),
                None => {
                    let at = param_start.unwrap_or(a.span.0 + u32::from(me.src.text[a.span.0 as usize..].starts_with('{')));
                    (at, param_end.unwrap_or(at))
                }
            };
            Some(me.add("NamedBlockAst", span, vec![("Unnamed", b(unnamed)), ("BlockKind", kind(kind_name)), ("Statements", P::Many(st)), ("Traps", P::Many(tr))]))
        };
        let dynamic = named(self, &a.dynamic, "Dynamicparam", a.spans[4]);
        let begin = named(self, &a.begin, "Begin", a.spans[0]);
        let process = named(self, &a.process, "Process", a.spans[1]);
        let end = named(self, &a.end, "End", a.spans[2]);
        let clean = named(self, &a.clean, "Clean", a.spans[3]);
        let requires = if a.requires.is_empty() { Value::Null } else { obj("System.Management.Automation.Language.ScriptRequirements", [("Text", Value::strings(a.requires.iter()))]) };
        let i = self.add(
            "ScriptBlockAst",
            a.span,
            vec![
                ("Attributes", P::Many(vec![])),
                ("UsingStatements", P::Many(using)),
                ("ParamBlock", P::One(params)),
                ("BeginBlock", P::One(begin)),
                ("ProcessBlock", P::One(process)),
                ("EndBlock", P::One(end)),
                ("CleanBlock", P::One(clean)),
                ("DynamicParamBlock", P::One(dynamic)),
                ("ScriptRequirements", P::Val(requires)),
            ],
        );
        self.nodes[i].block = Some(a.clone());
        i
    }

    fn redirs(&mut self, r: &[Redir], span: Span) -> Vec<usize> {
        let stream = |n: u8| enum_value("System.Management.Automation.Language.RedirectionStream", ["All", "Output", "Error", "Warning", "Verbose", "Debug", "Information"][n.min(6) as usize]);
        let mut r: Vec<&Redir> = r.iter().collect();
        r.sort_by_key(|r| r.from);
        r.into_iter()
            .map(|r| match &r.to {
                RedirTo::Stream(to) => self.add("MergingRedirectionAst", {
                    let text = self.src.slice(span);
                    let from = if r.from == 0 { "*".to_string() } else { r.from.to_string() };
                    text.find(&format!("{from}>&{to}")).map_or(span, |i| (span.0 + i as u32, span.0 + i as u32 + 4))
                }, vec![("ToStream", P::Val(stream(*to))), ("FromStream", P::Val(stream(r.from)))]),
                RedirTo::File { target, append } => {
                    let e = self.expr(target);
                    let sp = (self.src.text[..target.span.0 as usize].rfind('>').map_or(target.span.0, |i| i as u32), target.span.1);
                    self.add("FileRedirectionAst", sp, vec![("Location", P::One(Some(e))), ("Append", b(*append)), ("FromStream", P::Val(stream(r.from)))])
                }
            })
            .collect()
    }

    fn command(&mut self, c: &Command) -> usize {
        let mut el = vec![self.expr(&c.target)];
        for a in &c.args {
            let i = match a {
                CmdArg::Param { name, value, span } => {
                    let v = value.as_ref().map(|e| self.expr(e));
                    self.add("CommandParameterAst", *span, vec![("ParameterName", t(name)), ("Argument", P::One(v)), ("ErrorPosition", P::Val(extent(&self.src, *span)))])
                }
                CmdArg::Value { expr, .. } => self.expr(expr),
                CmdArg::Splat(v) => {
                    let from = self.nodes[*el.last().unwrap()].span.1;
                    let i = self.var_at(&v.name, from, Some(&v.scope));
                    if let Some(p) = self.nodes[i].props.iter_mut().find(|p| p.0 == "Splatted") {
                        p.1 = b(true);
                    }
                    i
                }
                CmdArg::Verbatim(s) => {
                    let from = self.nodes[*el.last().unwrap()].span.1;
                    let st = self.src.text[from as usize..].find(&**s).map_or(from, |i| from + i as u32);
                    self.string(s, "BareWord", (st, st + s.len() as u32))
                }
            };
            el.push(i);
        }
        let r = self.redirs(&c.redirs, c.span);
        let op = match c.invoke {
            Invoke::Name => "Unknown",
            Invoke::Call => "Ampersand",
            Invoke::Dot => "Dot",
        };
        self.add("CommandAst", c.span, vec![("CommandElements", P::Many(el)), ("InvocationOperator", kind(op)), ("DefiningKeyword", P::Val(Value::Null)), ("Redirections", P::Many(r))])
    }

    fn pipeline(&mut self, p: &Pipeline, background: bool) -> usize {
        let mut el = Vec::new();
        for e in &p.elems {
            el.push(match e {
                PipeElem::Command(c) => self.command(c),
                PipeElem::Expr(e, r) => {
                    let x = self.expr(e);
                    let r = self.redirs(r, e.span);
                    self.add("CommandExpressionAst", e.span, vec![("Expression", P::One(Some(x))), ("Redirections", P::Many(r))])
                }
            });
        }
        let span = (self.nodes[el[0]].span.0, self.nodes[*el.last().unwrap()].span.1);
        self.add("PipelineAst", span, vec![("PipelineElements", P::Many(el)), ("Background", b(background))])
    }

    fn opt_stmt(&mut self, s: &Option<Box<Stmt>>) -> P {
        P::One(s.as_ref().map(|s| self.stmt(s)))
    }

    fn function(&mut self, body: &Rc<BlockAst>) -> usize {
        let f = body.owner.get().unwrap();
        let (params, x) = self.definition(body);
        let name = match &f.scope {
            Scoped::Global => format!("global:{}", f.name),
            Scoped::Script => format!("script:{}", f.name),
            Scoped::Local => format!("local:{}", f.name),
            Scoped::Private => format!("private:{}", f.name),
            _ => f.name.to_string(),
        };
        self.add("FunctionDefinitionAst", f.span, vec![("IsFilter", b(f.filter)), ("IsWorkflow", b(false)), ("Name", t(&name)), ("Parameters", params), ("Body", P::One(Some(x)))])
    }
    fn assign(&mut self, target: &Expr, op: AssignOp, value: &Stmt, span: Span) -> usize {
        let l = self.expr(target);
        // A plain expression on the right side has no pipeline around it.
        let r = match &value.kind {
            StmtKind::Pipe(p) if matches!(p.elems.as_slice(), [PipeElem::Expr(e, _)] if !matches!(e.kind, ExprKind::Assign { .. })) => {
                let [PipeElem::Expr(e, r)] = p.elems.as_slice() else { unreachable!() };
                let x = self.expr(e);
                let r = self.redirs(r, e.span);
                self.add("CommandExpressionAst", e.span, vec![("Expression", P::One(Some(x))), ("Redirections", P::Many(r))])
            }
            _ => self.stmt(value),
        };
        let k = match op {
            AssignOp::Set => "Equals",
            AssignOp::Coalesce => "QuestionQuestionEquals",
            AssignOp::Op(BinOp::Add) => "PlusEquals",
            AssignOp::Op(BinOp::Sub) => "MinusEquals",
            AssignOp::Op(BinOp::Mul) => "MultiplyEquals",
            AssignOp::Op(BinOp::Div) => "DivideEquals",
            AssignOp::Op(_) => "RemainderEquals",
        };
        let gap = (self.nodes[l].span.1, self.nodes[r].span.0);
        let text = &self.src.text[gap.0 as usize..gap.1.max(gap.0) as usize];
        let lead = (text.len() - text.trim_start().len()) as u32;
        let pos = (gap.0 + lead, gap.0 + text.trim_end().len().max(lead as usize) as u32);
        let e = extent(&self.src, pos);
        self.add("AssignmentStatementAst", span, vec![("Left", P::One(Some(l))), ("Operator", kind(k)), ("Right", P::One(Some(r))), ("ErrorPosition", P::Val(e))])
    }

    /// The body of a function and the parameters declared in front of it.
    fn definition(&mut self, body: &Rc<BlockAst>) -> (P, usize) {
        let x = self.block(body);
        let outside = body.params.as_ref().and_then(|p| p.params.first()).is_some_and(|p| p.span.0 < body.span.0);
        if outside {
            let slot = self.nodes[x].props.iter_mut().find(|p| p.0 == "ParamBlock").and_then(|p| if let P::One(i) = &mut p.1 { i.take() } else { None });
            if let Some(q) = slot.and_then(|i| self.nodes[i].props.iter_mut().find(|p| p.0 == "Parameters")) {
                return (std::mem::replace(&mut q.1, P::Many(vec![])), x);
            }
        }
        (P::Val(Value::Null), x)
    }

    fn stmt(&mut self, s: &Stmt) -> usize {
        let sp = (s.span.0, s.span.0 + self.src.slice(s.span).trim_end().len() as u32);
        let end = |me: &Self, i: usize| me.nodes[i].span.1;
        match &s.kind {
            StmtKind::Pipe(p) => match p.elems.as_slice() {
                [PipeElem::Expr(e, r)] if r.is_empty() => match &e.kind {
                    ExprKind::Assign { target, op, value } => self.assign(target, *op, value, sp),
                    _ => self.pipeline(p, false),
                },
                _ => self.pipeline(p, false),
            },
            StmtKind::Background(x) => match &x.kind {
                StmtKind::Pipe(p) => self.pipeline(p, true),
                _ => self.stmt(x),
            },
            StmtKind::Chain(v) => {
                let mut l = self.pipeline(&v[0].1, false);
                for (op, p) in &v[1..] {
                    let r = self.pipeline(p, false);
                    let span = (self.nodes[l].span.0, self.nodes[r].span.1);
                    l = self.add("PipelineChainAst", span, vec![("LhsPipelineChain", P::One(Some(l))), ("RhsPipeline", P::One(Some(r))), ("Operator", kind(if *op == ChainOp::And { "AndAnd" } else { "OrOr" })), ("Background", b(false))]);
                }
                l
            }
            StmtKind::If { clauses, els } => {
                let mut v = Vec::new();
                let mut at = sp.0;
                for (c, x) in clauses {
                    let c = self.stmt(c);
                    let x = self.body(x, end(self, c));
                    at = end(self, x);
                    v.push((c, x));
                }
                let els = els.as_ref().map(|x| self.body(x, at));
                self.add("IfStatementAst", sp, vec![("Clauses", P::Pairs(v)), ("ElseClause", P::One(els))])
            }
            StmtKind::While { label: l, cond, body } => {
                let c = self.stmt(cond);
                let x = self.body(body, end(self, c));
                self.add("WhileStatementAst", sp, vec![("Body", P::One(Some(x))), ("Label", label(l)), ("Condition", P::One(Some(c)))])
            }
            StmtKind::DoWhile { label: l, cond, body, until } => {
                let x = self.body(body, sp.0);
                let c = self.stmt(cond);
                self.add(if *until { "DoUntilStatementAst" } else { "DoWhileStatementAst" }, sp, vec![("Body", P::One(Some(x))), ("Label", label(l)), ("Condition", P::One(Some(c)))])
            }
            StmtKind::For { label: l, init, cond, step, body } => {
                let (i, c, n) = (self.opt_stmt(init), self.opt_stmt(cond), self.opt_stmt(step));
                let at = [&n, &c, &i].iter().find_map(|p| if let P::One(Some(x)) = p { Some(end(self, *x)) } else { None }).unwrap_or(sp.0);
                let x = self.body(body, at);
                self.add("ForStatementAst", sp, vec![("Initializer", i), ("Iterator", n), ("Body", P::One(Some(x))), ("Label", label(l)), ("Condition", c)])
            }
            StmtKind::ForEach { label: l, var, expr, body } => {
                let v = self.var_at(&var.name, sp.0, Some(&var.scope));
                let e = self.stmt(expr);
                let x = self.body(body, end(self, e));
                self.add("ForEachStatementAst", sp, vec![("Variable", P::One(Some(v))), ("ThrottleLimit", P::Val(Value::Null)), ("Flags", t("None")), ("Body", P::One(Some(x))), ("Label", label(l)), ("Condition", P::One(Some(e)))])
            }
            StmtKind::Switch(w) => {
                let c = match (&w.input, &w.file) {
                    (Some(s), _) => Some(self.stmt(s)),
                    (_, Some(e)) => Some(self.expr(e)),
                    _ => None,
                };
                let mut at = c.map_or(sp.0, |c| end(self, c));
                let mut v = Vec::new();
                for (e, x) in &w.clauses {
                    let e = self.expr(e);
                    let x = self.body(x, end(self, e));
                    at = end(self, x);
                    v.push((e, x));
                }
                let d = w.default.as_ref().map(|x| self.body(x, at));
                let f: Vec<&str> = [(w.file.is_some(), "File"), (w.regex, "Regex"), (w.wildcard, "Wildcard"), (w.case, "CaseSensitive")].iter().filter(|x| x.0).map(|x| x.1).collect();
                let flags = if f.is_empty() { "None".to_string() } else { f.join(", ") };
                self.add("SwitchStatementAst", sp, vec![("Flags", t(&flags)), ("Clauses", P::Pairs(v)), ("Default", P::One(d)), ("Label", label(&w.label)), ("Condition", P::One(c))])
            }
            StmtKind::Try { body, catches, finally } => {
                let x = self.body(body, sp.0);
                let mut at = end(self, x);
                let mut v = Vec::new();
                for c in catches {
                    let x = self.catch(c, at);
                    at = end(self, x);
                    v.push(x);
                }
                let f = finally.as_ref().map(|x| self.body(x, at));
                self.add("TryStatementAst", sp, vec![("Body", P::One(Some(x))), ("CatchClauses", P::Many(v)), ("Finally", P::One(f))])
            }
            StmtKind::Trap { ty, body } => {
                let c = ty.as_ref().map(|n| self.constraint(n));
                let x = self.body(body, c.map_or(sp.0, |c| end(self, c)));
                self.add("TrapStatementAst", sp, vec![("TrapType", P::One(c)), ("Body", P::One(Some(x)))])
            }
            StmtKind::Function(f) => self.function(&f.body),
            StmtKind::Class(c) => {
                let attrs = c.attrs.iter().map(|a| self.attr(a)).collect();
                let bases = c.bases.iter().map(|n| self.constraint(n)).collect();
                let mut m = Vec::new();
                for p in &c.props {
                    let at = p.attrs.iter().map(|a| self.attr(a)).collect();
                    let ty = p.ty.as_ref().map(|n| self.constraint(n));
                    let v = p.default.as_ref().map(|e| self.expr(e));
                    m.push(self.add("PropertyMemberAst", self.member_span(p.span), vec![("Name", t(&p.name)), ("PropertyType", P::One(ty)), ("Attributes", P::Many(at)), ("InitialValue", P::One(v)), ("IsPublic", b(true)), ("IsPrivate", b(false)), ("IsHidden", b(p.hidden)), ("IsStatic", b(p.is_static))]));
                }
                for f in &c.methods {
                    let at = f.attrs.iter().map(|a| self.attr(a)).collect();
                    let ty = f.ret.as_ref().map(|n| self.constraint(n));
                    let (params, x) = self.definition(&f.body);
                    let ctor = f.name.eq_ignore_ascii_case(&c.name);
                    if ctor && !f.is_static {
                        self.base_call(f, x);
                    }
                    let list = if let P::Many(v) = &params { v.clone() } else { vec![] };
                    let st = self.src.text[..f.body.span.0 as usize].rfind(')').map_or(f.span.0, |_| {
                        let from = f.span.0 as usize;
                        self.src.text[from..].find(&*f.name).map_or(f.span.0, |i| (from + i) as u32)
                    });
                    let d = self.add("FunctionDefinitionAst", (st, f.body.span.1), vec![("IsFilter", b(false)), ("IsWorkflow", b(false)), ("Name", t(&f.name)), ("Parameters", params), ("Body", P::One(Some(x)))]);
                    m.push(self.add("FunctionMemberAst", f.span, vec![("Name", t(&f.name)), ("Attributes", P::Many(at)), ("ReturnType", P::One(ty)), ("Function", P::Hidden(d)), ("Parameters", P::Refs(list)), ("Body", P::Ref(Some(x))), ("IsPublic", b(true)), ("IsPrivate", b(false)), ("IsHidden", b(f.hidden)), ("IsStatic", b(f.is_static)), ("IsConstructor", b(ctor))]));
                }
                m.sort_by_key(|i| self.nodes[*i].span.0);
                self.add("TypeDefinitionAst", sp, vec![("Name", t(&c.name)), ("Attributes", P::Many(attrs)), ("BaseTypes", P::Many(bases)), ("Members", P::Many(m)), ("TypeAttributes", t("Class")), ("IsEnum", b(false)), ("IsClass", b(true)), ("IsInterface", b(false))])
            }
            StmtKind::Enum(e) => {
                let bases = e.underlying.iter().map(|n| self.constraint(n)).collect();
                let mut m = Vec::new();
                for (i, (n, v)) in e.members.iter().enumerate() {
                    let v = v.as_ref().map(|e| self.expr(e));
                    let span = self.member_span(e.spans.get(i).copied().unwrap_or(sp));
                    m.push(self.add("PropertyMemberAst", span, vec![("Name", t(n)), ("PropertyType", P::One(None)), ("Attributes", P::Many(vec![])), ("InitialValue", P::One(v)), ("IsPublic", b(true)), ("IsPrivate", b(false)), ("IsHidden", b(false)), ("IsStatic", b(true))]));
                }
                self.add("TypeDefinitionAst", sp, vec![("Name", t(&e.name)), ("Attributes", P::Many(vec![])), ("BaseTypes", P::Many(bases)), ("Members", P::Many(m)), ("TypeAttributes", t("Enum")), ("IsEnum", b(true)), ("IsClass", b(false)), ("IsInterface", b(false))])
            }
            StmtKind::Return(x) => {
                let x = self.opt_stmt(x);
                self.add("ReturnStatementAst", sp, vec![("Pipeline", x)])
            }
            StmtKind::Throw(x) => {
                let x = self.opt_stmt(x);
                self.add("ThrowStatementAst", sp, vec![("Pipeline", x), ("IsRethrow", b(false))])
            }
            StmtKind::Exit(x) => {
                let x = self.opt_stmt(x);
                self.add("ExitStatementAst", sp, vec![("Pipeline", x)])
            }
            StmtKind::Break(l) | StmtKind::Continue(l) => {
                let l = l.as_ref().map(|e| self.expr(e));
                self.add(if matches!(s.kind, StmtKind::Break(_)) { "BreakStatementAst" } else { "ContinueStatementAst" }, sp, vec![("Label", P::One(l))])
            }
            StmtKind::Data { name, allowed, body } => {
                let c: Vec<usize> = allowed.iter().map(|e| self.expr(e)).collect();
                let x = self.body(body, c.last().map_or(sp.0, |i| end(self, *i)));
                self.add("DataStatementAst", sp, vec![("Variable", label(name)), ("CommandsAllowed", P::Many(c)), ("Body", P::One(Some(x)))])
            }
            StmtKind::Error(e) => {
                let flags = e
                    .flags
                    .iter()
                    .map(|(n, span, a)| (n.clone(), token(n, &self.src, *span, enum_value(KIND, "Parameter"), Value::Null), a.as_ref().map(|a| self.expr(a))))
                    .collect();
                let k = if e.kind.is_empty() { Value::Null } else { token(&e.kind.to_lowercase(), &self.src, (sp.0, sp.0 + e.kind.len() as u32), enum_value(KIND, e.kind), Value::Null) };
                let (c, b, n) = (self.parts(&e.conditions), self.parts(&e.bodies), self.parts(&e.nested));
                self.add("ErrorStatementAst", s.span, vec![("Kind", P::Val(k)), ("Flags", P::Flags(flags)), ("Conditions", c), ("Bodies", b), ("NestedAst", n)])
            }
            StmtKind::Using { kind: k, value } => {
                let v = self.expr(value);
                let k = match &**k {
                    "namespace" => "Namespace",
                    "module" => "Module",
                    "assembly" => "Assembly",
                    x => x,
                };
                self.add("UsingStatementAst", sp, vec![("UsingStatementKind", P::Val(enum_value("System.Management.Automation.Language.UsingStatementKind", k))), ("Name", P::One(Some(v))), ("Alias", P::Val(Value::Null)), ("ModuleSpecification", P::Val(Value::Null))])
            }
        }
    }

    /// What could be read of something with a syntax error.
    fn parts(&mut self, v: &[Part]) -> P {
        if v.is_empty() {
            return P::Val(Value::Null);
        }
        let v = v.iter().map(|p| match p {
            Part::Stmt(s) => self.stmt(s),
            Part::Expr(e) => self.expr(e),
            Part::Body(b, at) => self.body(b, *at),
            Part::Type(t) => self.constraint(t),
            Part::Param(p) => self.param(p),
            Part::Attr(a) => self.attr(a),
            Part::Catch(c, at) => self.catch(c, *at),
        });
        P::Many(v.collect())
    }

    fn catch(&mut self, c: &Catch, at: u32) -> usize {
        let ty: Vec<usize> = c.types.iter().map(|n| self.constraint(n)).collect();
        let x = self.body(&c.body, ty.last().map_or(at, |i| self.nodes[*i].span.1));
        let st = self.src.text[at as usize..].to_ascii_lowercase().find("catch").map_or(at, |i| at + i as u32);
        let end = self.nodes[x].span.1;
        self.add("CatchClauseAst", (st, end), vec![("CatchTypes", P::Many(ty)), ("IsCatchAll", b(c.types.is_empty())), ("Body", P::One(Some(x)))])
    }

    fn string(&mut self, s: &str, kind: &str, span: Span) -> usize {
        let k = enum_value("System.Management.Automation.Language.StringConstantType", kind);
        self.add("StringConstantExpressionAst", span, vec![("StringConstantType", P::Val(k)), ("Value", t(s)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::String))))])
    }

    fn quoting(&self, span: Span) -> &'static str {
        let s = self.src.slice(span);
        let c = s.chars().next().unwrap_or(' ');
        match (c, s.chars().nth(1)) {
            ('@', Some('\'' | '\u{2018}'..='\u{201b}')) => "SingleQuotedHereString",
            ('@', Some('"' | '\u{201c}'..='\u{201e}')) => "DoubleQuotedHereString",
            ('\'' | '\u{2018}'..='\u{201b}', _) => "SingleQuoted",
            ('"' | '\u{201c}'..='\u{201e}', _) => "DoubleQuoted",
            _ => "BareWord",
        }
    }

    fn member(&mut self, n: &MemberName, after: u32) -> usize {
        match n {
            MemberName::Dynamic(e) => self.expr(e),
            MemberName::Const(s) => {
                let text = &self.src.text[after as usize..];
                let st = text.find(&**s).map_or(after, |i| after + i as u32);
                self.string(s, "BareWord", (st, st + s.len() as u32))
            }
        }
    }

    fn expr(&mut self, e: &Expr) -> usize {
        let sp = e.span;
        let end = |me: &Self, i: usize| me.nodes[i].span.1;
        match &e.kind {
            ExprKind::Const(Value::Str(s)) => {
                let k = self.quoting(sp);
                self.string(s, k, sp)
            }
            ExprKind::Const(v) => {
                let text = self.src.slice(sp);
                if text.starts_with('$') {
                    let n = text.trim_start_matches('$').trim_matches(['{', '}']).to_string();
                    return self.variable(&n, None, sp, false);
                }
                self.add("ConstantExpressionAst", sp, vec![("Value", P::Val(v.clone())), ("StaticType", P::Val(Value::Type(Rc::new(v.ty()))))])
            }
            ExprKind::Expand(parts) => {
                let mut v = Vec::new();
                for p in parts {
                    if let StrPart::Expr(e) = p {
                        v.push(self.expr(e));
                    }
                }
                let raw = self.src.slice(sp).to_string();
                let k = self.quoting(sp);
                let text = match k {
                    "BareWord" => &raw[..],
                    "DoubleQuotedHereString" => raw.trim_start_matches("@\"").trim_start_matches(['\r', '\n']).trim_end_matches("\"@").trim_end_matches(['\r', '\n']),
                    _ => raw.trim_start_matches('"').trim_end_matches('"'),
                };
                self.add("ExpandableStringExpressionAst", sp, vec![("Value", t(text)), ("StringConstantType", P::Val(enum_value("System.Management.Automation.Language.StringConstantType", k))), ("NestedExpressions", P::Many(v)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::String))))])
            }
            ExprKind::Var(v) => self.variable(&v.name, Some(&v.scope), sp, false),
            ExprKind::Splat(v) => self.variable(&v.name, Some(&v.scope), sp, true),
            ExprKind::Binary(op, l, r) => self.binary(binary_kind(*op), l, r, sp),
            ExprKind::And(l, r) => self.binary("And", l, r, sp),
            ExprKind::Or(l, r) => self.binary("Or", l, r, sp),
            ExprKind::Coalesce(l, r) => self.binary("QuestionQuestion", l, r, sp),
            ExprKind::Not(x) => {
                let k = if self.src.slice(sp).starts_with('!') { "Exclaim" } else { "Not" };
                self.unary(k, x, sp)
            }
            ExprKind::Unary(op, x) => {
                let k = match op {
                    UnOp::Neg => "Minus",
                    UnOp::Plus => "Plus",
                    UnOp::BNot => "Bnot",
                    UnOp::Split(cs) => {
                        if *cs {
                            "Csplit"
                        } else {
                            "Isplit"
                        }
                    }
                    UnOp::Join => "Join",
                    UnOp::Comma => {
                        let x = self.expr(x);
                        return self.add("ArrayLiteralAst", sp, vec![("Elements", P::Many(vec![x])), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Array(Rc::new(Ty::Object))))))]);
                    }
                };
                self.unary(k, x, sp)
            }
            ExprKind::Ternary(x) => {
                let (c, a, z) = (self.expr(&x.0), self.expr(&x.1), self.expr(&x.2));
                self.add("TernaryExpressionAst", sp, vec![("Condition", P::One(Some(c))), ("IfTrue", P::One(Some(a))), ("IfFalse", P::One(Some(z)))])
            }
            ExprKind::Assign { target, op, value } => self.assign(target, *op, value, sp),
            ExprKind::IncDec { target, delta, prefix } => {
                let k = match (*delta > 0, prefix) {
                    (true, true) => "PlusPlus",
                    (true, false) => "PostfixPlusPlus",
                    (false, true) => "MinusMinus",
                    (false, false) => "PostfixMinusMinus",
                };
                self.unary(k, target, sp)
            }
            ExprKind::Cast(n, x) => {
                let (a, x) = (self.constraint(n), self.expr(x));
                self.add("ConvertExpressionAst", sp, vec![("Type", P::One(Some(a))), ("Child", P::One(Some(x)))])
            }
            ExprKind::Attributed(a, x) => {
                let (a, x) = (self.attr(a), self.expr(x));
                self.add("AttributedExpressionAst", sp, vec![("Attribute", P::One(Some(a))), ("Child", P::One(Some(x)))])
            }
            ExprKind::Type(n) => {
                let v = self.type_name(n);
                self.add("TypeExpressionAst", sp, vec![("TypeName", P::Val(v))])
            }
            ExprKind::Member { obj, name, is_static, null_cond } => {
                let o = self.expr(obj);
                let m = self.member(name, end(self, o));
                self.add("MemberExpressionAst", sp, vec![("Expression", P::One(Some(o))), ("Member", P::One(Some(m))), ("Static", b(*is_static)), ("NullConditional", b(*null_cond))])
            }
            ExprKind::Call { obj, name, args, is_static, null_cond } => {
                let o = self.expr(obj);
                let m = self.member(name, end(self, o));
                let v: Vec<usize> = args.iter().map(|a| self.expr(a)).collect();
                let v = if v.is_empty() { P::Val(Value::Null) } else { P::Many(v) };
                self.add("InvokeMemberExpressionAst", sp, vec![("GenericTypeArguments", P::Val(Value::Null)), ("Arguments", v), ("Expression", P::One(Some(o))), ("Member", P::One(Some(m))), ("Static", b(*is_static)), ("NullConditional", b(*null_cond))])
            }
            ExprKind::Index { obj, idx, null_cond } => {
                let (o, i) = (self.expr(obj), self.expr(idx));
                self.add("IndexExpressionAst", sp, vec![("Target", P::One(Some(o))), ("Index", P::One(Some(i))), ("NullConditional", b(*null_cond))])
            }
            ExprKind::Comma(v) => {
                let v = v.iter().map(|e| self.expr(e)).collect();
                self.add("ArrayLiteralAst", sp, vec![("Elements", P::Many(v)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Array(Rc::new(Ty::Object))))))])
            }
            ExprKind::ArrayExpr(x) | ExprKind::SubExpr(x) => {
                let i = self.body(x, sp.0);
                self.nodes[i].span = (sp.0 + 2, sp.1 - 1);
                self.add(if matches!(e.kind, ExprKind::ArrayExpr(_)) { "ArrayExpressionAst" } else { "SubExpressionAst" }, sp, vec![("SubExpression", P::One(Some(i)))])
            }
            ExprKind::Paren(s) => {
                let s = self.stmt(s);
                self.add("ParenExpressionAst", sp, vec![("Pipeline", P::One(Some(s)))])
            }
            ExprKind::Hash(kv) => {
                let v = kv.iter().map(|(k, x)| (self.expr(k), self.stmt(x))).collect();
                self.add("HashtableAst", sp, vec![("KeyValuePairs", P::Pairs(v)), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Hashtable))))])
            }
            ExprKind::Error(v) => {
                let n = self.parts(v);
                self.add("ErrorExpressionAst", sp, vec![("NestedAst", n), ("StaticType", P::Val(Value::Type(Rc::new(Ty::Object))))])
            }
            ExprKind::Block(x) => {
                let i = self.block(x);
                self.add("ScriptBlockExpressionAst", sp, vec![("ScriptBlock", P::One(Some(i))), ("StaticType", P::Val(Value::Type(Rc::new(Ty::ScriptBlock))))])
            }
        }
    }

    fn unary(&mut self, k: &str, x: &Expr, sp: Span) -> usize {
        let x = self.expr(x);
        self.add("UnaryExpressionAst", sp, vec![("TokenKind", kind(k)), ("Child", P::One(Some(x)))])
    }

    fn binary(&mut self, k: &str, l: &Expr, r: &Expr, sp: Span) -> usize {
        let (l, r) = (self.expr(l), self.expr(r));
        self.add("BinaryExpressionAst", sp, vec![("Operator", kind(k)), ("Left", P::One(Some(l))), ("Right", P::One(Some(r)))])
    }
}

fn binary_kind(op: BinOp) -> &'static str {
    use CmpKind::*;
    match op {
        BinOp::Add => "Plus",
        BinOp::Sub => "Minus",
        BinOp::Mul => "Multiply",
        BinOp::Div => "Divide",
        BinOp::Rem => "Rem",
        BinOp::Format => "Format",
        BinOp::Range => "DotDot",
        BinOp::Join => "Join",
        BinOp::Is => "Is",
        BinOp::IsNot => "IsNot",
        BinOp::As => "As",
        BinOp::Xor => "Xor",
        BinOp::BAnd => "Band",
        BinOp::BOr => "Bor",
        BinOp::BXor => "Bxor",
        BinOp::Shl => "Shl",
        BinOp::Shr => "Shr",
        BinOp::Cmp(k, cs) => {
            let (i, c) = match k {
                Eq => ("Ieq", "Ceq"),
                Ne => ("Ine", "Cne"),
                Gt => ("Igt", "Cgt"),
                Ge => ("Ige", "Cge"),
                Lt => ("Ilt", "Clt"),
                Le => ("Ile", "Cle"),
                Like => ("Ilike", "Clike"),
                NotLike => ("Inotlike", "Cnotlike"),
                Match => ("Imatch", "Cmatch"),
                NotMatch => ("Inotmatch", "Cnotmatch"),
                Contains => ("Icontains", "Ccontains"),
                NotContains => ("Inotcontains", "Cnotcontains"),
                In => ("Iin", "Cin"),
                NotIn => ("Inotin", "Cnotin"),
                Replace => ("Ireplace", "Creplace"),
                Split => ("Isplit", "Csplit"),
            };
            if cs {
                c
            } else {
                i
            }
        }
    }
}

// ---- positions -------------------------------------------------------------------

/// Position in UTF-16 units, as .NET counts them.
fn units(src: &Source, at: u32) -> i32 {
    // The end of the input can count as a token of its own.
    let n = src.clip(at);
    let s = &src.text[..n];
    (at as usize).saturating_sub(src.text.len()) as i32 + if s.is_ascii() { n as i32 } else { s.encode_utf16().count() as i32 }
}

struct Extent {
    src: Rc<Source>,
    span: Span,
}
pub fn extent(src: &Rc<Source>, span: Span) -> Value {
    Value::native(Extent { src: src.clone(), span })
}

fn position(src: &Rc<Source>, at: u32) -> Value {
    let (l, c) = src.line_col(at);
    let file = Value::opt_str(src.file.clone());
    obj("System.Management.Automation.Language.InternalScriptPosition", [("File", file), ("LineNumber", Value::Int(l as i32)), ("ColumnNumber", Value::Int(c as i32)), ("Line", Value::str(src.line_text(l))), ("Offset", Value::Int(units(src, at)))])
}

impl NativeObj for Extent {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Language.InternalScriptExtent".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), format!("{NS}IScriptExtent").into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        crate::dotnet::names(&["File", "StartScriptPosition", "EndScriptPosition", "StartLineNumber", "StartColumnNumber", "EndLineNumber", "EndColumnNumber", "Text", "StartOffset", "EndOffset"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let (a, z) = self.span;
        Some(match n.to_ascii_lowercase().as_str() {
            "file" => Value::opt_str(self.src.file.clone()),
            "startscriptposition" => position(&self.src, a),
            "endscriptposition" => position(&self.src, z),
            "startlinenumber" => Value::Int(self.src.line_col(a).0 as i32),
            "startcolumnnumber" => Value::Int(self.src.line_col(a).1 as i32),
            "endlinenumber" => Value::Int(self.src.line_col(z).0 as i32),
            "endcolumnnumber" => Value::Int(self.src.line_col(z).1 as i32),
            "text" => Value::str(self.src.slice(self.span)),
            "startoffset" => Value::Int(units(&self.src, a)),
            "endoffset" => Value::Int(units(&self.src, z)),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.src.slice(self.span).to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- nodes -----------------------------------------------------------------------

struct AstObj {
    tree: Rc<Tree>,
    id: usize,
}

/// Length of the text of all nodes, for tests.
pub fn measure(block: &Rc<BlockAst>) -> usize {
    let mut bl = Builder { src: block.src.clone(), nodes: Vec::new() };
    bl.block(block);
    bl.nodes.iter().map(|n| bl.src.slice(n.span).len()).sum()
}

/// The tree of a script block; for the body of a function that of its definition.
pub fn block_ast(block: &Rc<BlockAst>) -> Value {
    let mut bl = Builder { src: block.src.clone(), nodes: Vec::new() };
    let root = if block.owner.get().is_some() { bl.function(block) } else { bl.block(block) };
    let mut tree = Tree { src: bl.src, nodes: bl.nodes };
    for i in 0..tree.nodes.len() {
        for c in tree.children(i) {
            tree.nodes[c].parent = Some(i);
        }
    }
    Value::native(AstObj { tree: Rc::new(tree), id: root })
}

impl AstObj {
    fn node(&self) -> &Node {
        &self.tree.nodes[self.id]
    }
    fn at(&self, id: usize) -> Value {
        Value::native(AstObj { tree: self.tree.clone(), id })
    }
    fn prop(&self, p: &P) -> Value {
        match p {
            P::Val(v) => v.clone(),
            P::One(i) | P::Ref(i) => i.map_or(Value::Null, |i| self.at(i)),
            P::Many(v) | P::Refs(v) => Value::list(ArrKind::List, Ty::Object, v.iter().map(|i| self.at(*i)).collect()),
            P::Hidden(_) => Value::Null,
            P::Flags(v) if v.is_empty() => Value::Null,
            P::Flags(v) => {
                let h = PsHash { ci: true, ..PsHash::new(HashKind::Dictionary) };
                for (n, token, arg) in v {
                    h.set(Value::Str(n.clone()), Value::native(crate::dotnet::TupleObj(vec![token.clone(), arg.map_or(Value::Null, |i| self.at(i))])));
                }
                Value::hash(h)
            }
            P::Pairs(v) => Value::list(ArrKind::List, Ty::Object, v.iter().map(|(a, z)| Value::native(crate::dotnet::TupleObj(vec![self.at(*a), self.at(*z)]))).collect()),
        }
    }

    /// Visits the nodes in source order until `f` returns false.
    fn walk(&self, id: usize, nested: bool, f: &mut dyn FnMut(usize) -> R<bool>) -> R<bool> {
        let mut open = vec![id];
        while let Some(i) = open.pop() {
            if !f(i)? {
                return Ok(false);
            }
            let k = self.tree.nodes[i].kind;
            if !nested && i != id && matches!(k, "ScriptBlockExpressionAst" | "FunctionDefinitionAst" | "TypeDefinitionAst") {
                continue;
            }
            let mut c = self.tree.children(i);
            c.reverse();
            open.extend(c);
        }
        Ok(true)
    }
}

impl NativeObj for AstObj {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}{}", self.node().kind).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = Vec::new();
        let mut k = self.node().kind;
        while !k.is_empty() {
            v.push(format!("{NS}{k}").into());
            k = TYPES.iter().find(|t| t.0 == k).map_or("", |t| t.1);
        }
        v.push("System.Object".into());
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.node().props.iter().filter(|p| !matches!(p.1, P::Hidden(_))).map(|p| Rc::from(p.0)).chain(["Extent".into(), "Parent".into()]).collect()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let me = self.node();
        if n.eq_ignore_ascii_case("Extent") {
            return Some(extent(&self.tree.src, me.span));
        }
        if n.eq_ignore_ascii_case("Parent") {
            return Some(me.parent.map_or(Value::Null, |p| self.at(p)));
        }
        me.props.iter().find(|p| p.0.eq_ignore_ascii_case(n)).map(|p| self.prop(&p.1))
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Copy", "Find", "FindAll", "GetCommandName", "GetHelpContent", "GetScriptBlock", "SafeGetValue", "Visit"]
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        Some(match (l.as_str(), a.len()) {
            ("find" | "findall", 1 | 2) => {
                let Value::Block(p) = a[0].unwrap_base() else {
                    return Some(crate::members::net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'predicate')"));
                };
                let nested = a.get(1).is_some_and(|v| v.truthy());
                let mut hits = Vec::new();
                let first = l == "find";
                let r = self.walk(self.id, nested, &mut |i| {
                    let v = self.at(i);
                    if sh.call_block(&p, std::slice::from_ref(&v))?.truthy() {
                        hits.push(v);
                    }
                    Ok(!(first && !hits.is_empty()))
                });
                match r {
                    Err(e) => Err(e),
                    Ok(_) if first => Ok(hits.into_iter().next().unwrap_or(Value::Null)),
                    Ok(_) => Ok(Value::list(ArrKind::List, Ty::Object, hits)),
                }
            }
            ("getcommandname", 0) if self.node().kind == "CommandAst" => {
                let Some(P::Many(v)) = self.node().props.iter().find(|p| p.0 == "CommandElements").map(|p| &p.1) else { return None };
                let e = &self.tree.nodes[v[0]];
                Ok(if e.kind == "StringConstantExpressionAst" { self.at(v[0]).as_native::<AstObj>().and_then(|x| x.get("Value")).unwrap_or(Value::Null) } else { Value::Null })
            }
            ("getscriptblock", 0) => match &self.node().block {
                Some(x) => Ok(Value::Block(crate::script::ScriptBlock::new(x.clone()))),
                None => return None,
            },
            ("safegetvalue", 0 | 1) => {
                let text = self.tree.src.slice(self.node().span);
                let bad = self.tree.nodes.len() > 1 && {
                    let mut bad = false;
                    let _ = self.walk(self.id, true, &mut |i| {
                        bad |= matches!(self.tree.nodes[i].kind, "CommandAst" | "InvokeMemberExpressionAst" | "AssignmentStatementAst" | "ScriptBlockExpressionAst");
                        Ok(!bad)
                    });
                    bad
                };
                if bad {
                    return Some(crate::members::net_err("System.InvalidOperationException", "Cannot generate a PowerShell object for a ScriptBlock evaluating dynamic expressions."));
                }
                let mut c = crate::pipeline::Collect::default();
                sh.run_text(text, None, &mut c).map(|_| Value::from_output(c.0))
            }
            ("gethelpcontent", 0) => Ok(Value::Null),
            ("copy", 0) => Ok(me.clone()),
            ("tostring", 0) => Ok(Value::string(self.to_str())),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.tree.src.slice(self.node().span).to_string()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<AstObj>().is_some_and(|o| Rc::ptr_eq(&o.tree, &self.tree) && o.id == self.id)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- tokens ----------------------------------------------------------------------

/// Tokens of a script in the form of `[Parser]::ParseInput`.
pub fn tokens(src: &Rc<Source>, list: &[(Span, Tok)]) -> Vec<Value> {
    let mut list: Vec<_> = list.to_vec();
    list.sort_by_key(|t| t.0 .0);
    list.iter()
        .map(|(sp, k)| {
            let text = src.slice(*sp);
            let mut name = "Token";
            let mut value = Value::Null;
            let kind = match k {
                Tok::Comment => "Comment",
                Tok::Var => {
                    name = "VariableToken";
                    value = Value::str(text.trim_start_matches(['$', '@']).trim_matches(['{', '}']));
                    if text.starts_with('@') { "SplattedVariable" } else { "Variable" }
                }
                Tok::Number => {
                    name = "NumberToken";
                    value = crate::num::parse_literal(text).unwrap_or(Value::Null);
                    "Number"
                }
                Tok::Str => {
                    let single = text.starts_with('\'') || text.starts_with("@'");
                    name = if single { "StringLiteralToken" } else { "StringExpandableToken" };
                    value = Value::str(text.trim_start_matches('@').trim_matches(['"', '\'']));
                    match (text.starts_with('@'), single) {
                        (true, true) => "HereStringLiteral",
                        (true, false) => "HereStringExpandable",
                        (_, true) => "StringLiteral",
                        _ => "StringExpandable",
                    }
                }
                Tok::Param => {
                    name = "ParameterToken";
                    value = Value::str(text.trim_start_matches('-').trim_end_matches(':'));
                    "Parameter"
                }
                Tok::Keyword => {
                    let mut c = text.chars();
                    let cap: String = c.next().into_iter().flat_map(char::to_uppercase).chain(c.flat_map(char::to_lowercase)).collect();
                    return token(name, src, *sp, enum_value(KIND, &cap), value);
                }
                Tok::Operator => operator_kind(text),
                Tok::Command | Tok::Arg => {
                    name = "StringLiteralToken";
                    value = Value::str(text);
                    "Generic"
                }
                Tok::Type | Tok::Member => {
                    name = "StringLiteralToken";
                    value = Value::str(text);
                    "Identifier"
                }
            };
            token(name, src, *sp, enum_value(KIND, kind), value)
        })
        .chain([token("Token", src, (src.text.len() as u32, src.text.len() as u32), enum_value(KIND, "EndOfInput"), Value::Null)])
        .collect()
}

fn token(name: &str, src: &Rc<Source>, sp: Span, kind: Value, value: Value) -> Value {
    let mut v: Vec<(&str, Value)> = Vec::new();
    match name {
        "VariableToken" | "ParameterToken" => v.push((if name == "VariableToken" { "Name" } else { "ParameterName" }, value)),
        "Token" => {}
        _ => v.push(("Value", value)),
    }
    v.extend([("Text", Value::str(src.slice(sp))), ("TokenFlags", Value::str("None")), ("Kind", kind), ("HasError", Value::Bool(false)), ("Extent", extent(src, sp))]);
    let o = PsObject::typed(&format!("{NS}{name}"));
    for (k, x) in v {
        o.set(k, x);
    }
    o.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(src.slice(sp))));
    Value::Obj(Rc::new(o))
}

fn operator_kind(s: &str) -> &'static str {
    match s.to_ascii_lowercase().as_str() {
        "|" => "Pipe",
        "||" => "OrOr",
        "&&" => "AndAnd",
        "&" => "Ampersand",
        "=" => "Equals",
        "+=" => "PlusEquals",
        "-=" => "MinusEquals",
        "*=" => "MultiplyEquals",
        "/=" => "DivideEquals",
        "%=" => "RemainderEquals",
        "??=" => "QuestionQuestionEquals",
        "??" => "QuestionQuestion",
        "+" => "Plus",
        "-" => "Minus",
        "*" => "Multiply",
        "/" => "Divide",
        "%" => "Rem",
        ".." => "DotDot",
        "++" => "PlusPlus",
        "--" => "MinusMinus",
        "!" => "Exclaim",
        "," => "Comma",
        "-and" => "And",
        "-or" => "Or",
        "-xor" => "Xor",
        "-not" => "Not",
        "-band" => "Band",
        "-bor" => "Bor",
        "-bxor" => "Bxor",
        "-bnot" => "Bnot",
        "-f" => "Format",
        "-is" => "Is",
        "-isnot" => "IsNot",
        "-as" => "As",
        "-join" => "Join",
        "-shl" => "Shl",
        "-shr" => "Shr",
        "-eq" | "-ieq" => "Ieq",
        "-ne" | "-ine" => "Ine",
        "-gt" | "-igt" => "Igt",
        "-ge" | "-ige" => "Ige",
        "-lt" | "-ilt" => "Ilt",
        "-le" | "-ile" => "Ile",
        "-like" | "-ilike" => "Ilike",
        "-notlike" | "-inotlike" => "Inotlike",
        "-match" | "-imatch" => "Imatch",
        "-notmatch" | "-inotmatch" => "Inotmatch",
        "-contains" | "-icontains" => "Icontains",
        "-notcontains" | "-inotcontains" => "Inotcontains",
        "-in" | "-iin" => "Iin",
        "-notin" | "-inotin" => "Inotin",
        "-replace" | "-ireplace" => "Ireplace",
        "-split" | "-isplit" => "Isplit",
        "-ceq" => "Ceq",
        "-cne" => "Cne",
        "-clike" => "Clike",
        "-cmatch" => "Cmatch",
        "-creplace" => "Creplace",
        "-csplit" => "Csplit",
        _ => "Unknown",
    }
}
