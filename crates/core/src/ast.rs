//! Syntax tree. Nodes carry small inline caches (`Cell`) so repeated
//! evaluation of the same node skips name lookups.

use crate::types::Ty;
use crate::value::Value;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

pub type Span = (u32, u32);

pub struct Source {
    pub text: Rc<str>,
    pub file: Option<Rc<str>>,
    lines: OnceCell<Vec<u32>>,
}

impl Source {
    pub fn new(text: impl Into<Rc<str>>, file: Option<Rc<str>>) -> Rc<Self> {
        Rc::new(Source { text: text.into(), file, lines: OnceCell::new() })
    }
    fn line_starts(&self) -> &[u32] {
        self.lines.get_or_init(|| {
            let mut v = vec![0];
            v.extend(self.text.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i as u32 + 1));
            v
        })
    }
    /// One-based line and column of a byte offset.
    pub fn line_col(&self, off: u32) -> (usize, usize) {
        let l = self.line_starts();
        let i = l.partition_point(|s| *s <= off) - 1;
        (i + 1, self.text[l[i] as usize..self.clip(off).max(l[i] as usize)].chars().count() + 1 + (off as usize).saturating_sub(self.text.len()))
    }
    pub fn line_text(&self, line: usize) -> &str {
        let l = self.line_starts();
        let st = l[line - 1] as usize;
        let en = l.get(line).map_or(self.text.len(), |e| *e as usize);
        self.text[st..en].trim_end_matches(['\n', '\r'])
    }
    /// The nearest place at or before `off` that lies between two characters.
    pub fn clip(&self, off: u32) -> usize {
        let mut n = (off as usize).min(self.text.len());
        while !self.text.is_char_boundary(n) {
            n -= 1;
        }
        n
    }
    pub fn slice(&self, s: Span) -> &str {
        let a = self.clip(s.0);
        &self.text[a..self.clip(s.1).max(a)]
    }
}

pub type Body = Vec<Stmt>;

pub struct BlockAst {
    pub src: Rc<Source>,
    /// Span including the braces.
    pub span: Span,
    pub params: Option<ParamBlock>,
    pub begin: Option<Body>,
    pub process: Option<Body>,
    pub end: Option<Body>,
    pub clean: Option<Body>,
    pub dynamic: Option<Body>,
    /// Text of the comment-based help attached to the block, if any.
    pub help: Option<Rc<str>>,
    pub requires: Vec<Rc<str>>,
    /// Classes or enums are defined among the statements.
    pub types: bool,
    /// A broken type definition that is reported when the block runs.
    pub late: OnceCell<Box<crate::parser::ParseError>>,
    /// Statement nodes include a `trap`.
    pub has_trap: bool,
    /// Binder metadata, built on first call.
    pub meta: OnceCell<Rc<crate::binder::CmdMeta>>,
    /// The definition this is the body of.
    pub owner: OnceCell<Box<Owner>>,
    /// Where `begin`, `process`, `end`, `clean` and `dynamicparam` stand.
    pub spans: [Span; 5],
}

/// What a block needs to know about the function it belongs to.
pub struct Owner {
    pub name: Rc<str>,
    pub scope: Scoped,
    pub filter: bool,
    pub span: Span,
}

#[derive(Default)]
pub struct ParamBlock {
    pub attrs: Vec<Attr>,
    pub params: Vec<ParamAst>,
    /// From its first attribute or `param` to the closing parenthesis; empty
    /// for parameters in front of a function's block.
    pub span: Span,
}

pub struct ParamAst {
    pub name: Rc<str>,
    pub sym: u32,
    pub ty: Option<TypeName>,
    pub attrs: Vec<Attr>,
    pub default: Option<Expr>,
    pub span: Span,
}

pub struct Attr {
    pub name: Rc<str>,
    pub args: Vec<Expr>,
    pub named: Vec<(Rc<str>, Option<Expr>)>,
    pub span: Span,
}

impl Attr {
    pub fn is(&self, n: &str) -> bool {
        self.name.eq_ignore_ascii_case(n)
    }
    /// The text of a named argument; `$true` when it stands alone.
    pub fn text(&self, n: &str, src: &Source) -> Option<String> {
        self.named.iter().find(|x| x.0.eq_ignore_ascii_case(n)).map(|x| x.1.as_ref().map_or("$true".into(), |e| src.slice(e.span).to_string()))
    }
}

pub struct TypeName {
    pub name: Rc<str>,
    pub span: Span,
    pub cache: RefCell<Option<Rc<Ty>>>,
}

pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
    pub plan: crate::flat::Plan,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChainOp {
    And,
    Or,
}

pub enum StmtKind {
    Pipe(Pipeline),
    /// `a && b || c`; the operator of the first element is ignored.
    Chain(Vec<(ChainOp, Pipeline)>),
    Background(Box<Stmt>),
    If { clauses: Vec<(Stmt, Body)>, els: Option<Body> },
    While { label: Option<Rc<str>>, cond: Box<Stmt>, body: Body },
    DoWhile { label: Option<Rc<str>>, cond: Box<Stmt>, body: Body, until: bool },
    For { label: Option<Rc<str>>, init: Option<Box<Stmt>>, cond: Option<Box<Stmt>>, step: Option<Box<Stmt>>, body: Body },
    ForEach { label: Option<Rc<str>>, var: VarRef, expr: Box<Stmt>, body: Body },
    Switch(Box<SwitchAst>),
    Try { body: Body, catches: Vec<Catch>, finally: Option<Body> },
    Trap { ty: Option<TypeName>, body: Body },
    Function(Rc<FunctionAst>),
    Class(Rc<ClassAst>),
    Enum(Rc<EnumAst>),
    Return(Option<Box<Stmt>>),
    Break(Option<Expr>),
    Continue(Option<Expr>),
    Throw(Option<Box<Stmt>>),
    Exit(Option<Box<Stmt>>),
    Data { name: Option<Rc<str>>, allowed: Vec<Expr>, body: Body },
    Using { kind: Rc<str>, value: Expr },
    /// What could be read of a statement with a syntax error. Never runs.
    Error(Box<ErrorAst>),
}

#[derive(Default)]
pub struct ErrorAst {
    /// Token kind of the statement's keyword, or empty.
    pub kind: &'static str,
    pub flags: Vec<(Rc<str>, Span, Option<Expr>)>,
    pub conditions: Vec<Part>,
    pub bodies: Vec<Part>,
    pub nested: Vec<Part>,
}

/// Part of something with a syntax error.
pub enum Part {
    Stmt(Stmt),
    Expr(Expr),
    /// With the place where the search for its braces starts.
    Body(Body, u32),
    Catch(Catch, u32),
    Type(TypeName),
    Param(ParamAst),
    Attr(Attr),
}

pub struct SwitchAst {
    pub label: Option<Rc<str>>,
    pub regex: bool,
    pub wildcard: bool,
    pub case: bool,
    pub file: Option<Expr>,
    pub input: Option<Stmt>,
    pub clauses: Vec<(Expr, Body)>,
    pub default: Option<Body>,
}

pub struct Catch {
    pub types: Vec<TypeName>,
    pub body: Body,
}

pub struct FunctionAst {
    pub name: Rc<str>,
    pub scope: Scoped,
    pub filter: bool,
    pub body: Rc<BlockAst>,
    pub help: Option<Rc<str>>,
}

pub struct ClassAst {
    pub name: Rc<str>,
    pub attrs: Vec<Attr>,
    pub bases: Vec<TypeName>,
    pub base_args: Vec<Expr>,
    pub props: Vec<PropAst>,
    pub methods: Vec<MethodAst>,
    pub src: Rc<Source>,
}

pub struct PropAst {
    pub name: Rc<str>,
    pub ty: Option<TypeName>,
    pub attrs: Vec<Attr>,
    pub default: Option<Expr>,
    pub is_static: bool,
    pub hidden: bool,
    pub span: Span,
}

pub struct MethodAst {
    pub name: Rc<str>,
    pub ret: Option<TypeName>,
    pub body: Rc<BlockAst>,
    pub is_static: bool,
    pub hidden: bool,
    /// `: base(...)` arguments of a constructor.
    pub base_args: Option<Vec<Expr>>,
    pub attrs: Vec<Attr>,
    pub span: Span,
    pub name_at: u32,
}

pub struct EnumAst {
    pub name: Rc<str>,
    pub flags: bool,
    pub underlying: Option<TypeName>,
    pub members: Vec<(Rc<str>, Option<Expr>)>,
    /// Position of each member.
    pub spans: Vec<Span>,
}

pub struct Pipeline {
    pub elems: Vec<PipeElem>,
}

pub enum PipeElem {
    Expr(Expr, Vec<Redir>),
    Command(Command),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Invoke {
    Name,
    Call,
    Dot,
}

pub struct Command {
    pub invoke: Invoke,
    /// The command name or, after `&`/`.`, the expression to invoke.
    pub target: Expr,
    pub args: Vec<CmdArg>,
    pub redirs: Vec<Redir>,
    pub span: Span,
    /// Lowercased constant name for lookups.
    pub lname: Option<Rc<str>>,
}

pub enum CmdArg {
    Param { name: Rc<str>, value: Option<Expr>, span: Span },
    /// `raw` keeps the source text of numbers for native programs.
    Value { expr: Expr, raw: Option<Rc<str>> },
    Splat(VarRef),
    /// Everything after `--%`.
    Verbatim(Rc<str>),
}

pub struct Redir {
    /// Source stream; 0 means all (`*>`).
    pub from: u8,
    pub to: RedirTo,
}

pub enum RedirTo {
    /// `2>&1`
    Stream(u8),
    File { target: Expr, append: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scoped {
    None,
    Global,
    Script,
    Local,
    Private,
    Using,
    /// `$env:x`, `$function:x`, `$variable:x`, `$alias:x` or another drive.
    Drive(Rc<str>),
}

pub struct VarRef {
    pub name: Rc<str>,
    pub sym: u32,
    pub scope: Scoped,
    pub hint: Cell<u32>,
}

pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    pub luck: crate::quick::Luck,
}

pub enum StrPart {
    Lit(Rc<str>),
    Expr(Expr),
}

pub enum MemberName {
    Const(Rc<str>),
    Dynamic(Expr),
}

pub enum ExprKind {
    Const(Value),
    Expand(Vec<StrPart>),
    Var(VarRef),
    Splat(VarRef),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Unary(UnOp, Box<Expr>),
    Ternary(Box<(Expr, Expr, Expr)>),
    Coalesce(Box<Expr>, Box<Expr>),
    Assign { target: Box<Expr>, op: AssignOp, value: Box<Stmt> },
    IncDec { target: Box<Expr>, delta: i32, prefix: bool },
    Cast(TypeName, Box<Expr>),
    /// A cast whose target is an attribute such as `[ValidateRange(1,5)]$x = 3`.
    Attributed(Box<Attr>, Box<Expr>),
    Type(TypeName),
    Member { obj: Box<Expr>, name: Box<MemberName>, is_static: bool, null_cond: bool },
    Call { obj: Box<Expr>, name: Box<MemberName>, args: Vec<Expr>, is_static: bool, null_cond: bool },
    Index { obj: Box<Expr>, idx: Box<Expr>, null_cond: bool },
    Comma(Vec<Expr>),
    ArrayExpr(Body),
    SubExpr(Body),
    Paren(Box<Stmt>),
    Hash(Vec<(Expr, Stmt)>),
    Block(Rc<BlockAst>),
    /// Stands for an expression with a syntax error. Never runs.
    Error(Vec<Part>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AssignOp {
    Set,
    Op(BinOp),
    Coalesce,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnOp {
    Neg,
    Plus,
    BNot,
    Split(bool),
    Join,
    Comma,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CmpKind {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    Like,
    NotLike,
    Match,
    NotMatch,
    Contains,
    NotContains,
    In,
    NotIn,
    Replace,
    Split,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Format,
    Range,
    Join,
    Is,
    IsNot,
    As,
    Xor,
    BAnd,
    BOr,
    BXor,
    Shl,
    Shr,
    /// Comparison family; the flag is case sensitivity (`-ceq`).
    Cmp(CmpKind, bool),
}
