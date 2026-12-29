//! The interpreter: scopes, statements and expressions.

use crate::ast::*;
use crate::binder::{Common, Pref, Validate};
use crate::error::{runtime, throw, ErrorRecord, Position};
use crate::flat::{Each, Exit, Rest, WARM};
use crate::host::Host;
use crate::module::Module;
use crate::ops::{self, Arith};
use crate::pipeline::{Collect, NullSink, Sink};
use crate::quick::{self, Content, Limits, Q};
use crate::script::ScriptBlock;
use crate::sym::intern;
use crate::text;
use crate::types::{ClassDef, EnumDef, MethodDef, PropDef, Ty};
use crate::value::*;
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering as AO};

/// Set by the Ctrl+C handler, polled by loops and pipelines.
pub static INTERRUPT: AtomicBool = AtomicBool::new(false);

pub const MAX_DEPTH: u32 = 4000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScopeKind {
    Global,
    Script,
    Module,
    Function,
    Block,
}

#[derive(Default, Clone)]
pub struct VarOpts {
    pub ty: Option<Ty>,
    pub validate: Vec<Validate>,
    pub readonly: bool,
    pub constant: bool,
    pub private: bool,
    pub all_scope: bool,
    pub description: Rc<str>,
}

pub struct Var {
    pub sym: u32,
    pub value: Value,
    pub opts: Option<Box<VarOpts>>,
}

const DEAD: u32 = u32::MAX;

/// Variables of one scope. Slots never move, so AST nodes can remember the
/// slot they used last and verify it with one comparison.
#[derive(Default)]
pub struct VarTable {
    pub vars: Vec<Var>,
    index: Option<FxHashMap<u32, u32>>,
}

impl VarTable {
    /// The variable in the slot that was used last, if it is still there.
    #[inline(always)]
    pub(crate) fn at_hint(&self, v: &VarRef) -> Option<&Var> {
        self.vars.get(v.hint.get() as usize).filter(|x| x.sym == v.sym)
    }
    #[inline(always)]
    pub(crate) fn at_hint_mut(&mut self, v: &VarRef) -> Option<&mut Var> {
        self.vars.get_mut(v.hint.get() as usize).filter(|x| x.sym == v.sym)
    }
    #[inline]
    pub fn find(&self, sym: u32, hint: &Cell<u32>) -> Option<usize> {
        let h = hint.get() as usize;
        if let Some(v) = self.vars.get(h) {
            if v.sym == sym {
                return Some(h);
            }
        }
        let i = self.slot(sym)?;
        hint.set(i as u32);
        Some(i)
    }
    #[inline]
    pub fn slot(&self, sym: u32) -> Option<usize> {
        match &self.index {
            Some(ix) => ix.get(&sym).map(|i| *i as usize),
            None => self.vars.iter().position(|v| v.sym == sym),
        }
    }
    pub fn push(&mut self, sym: u32, value: Value) -> usize {
        let i = self.vars.len();
        self.vars.push(Var { sym, value, opts: None });
        match &mut self.index {
            Some(ix) => {
                ix.insert(sym, i as u32);
            }
            None if i >= 16 => {
                self.index = Some(self.vars.iter().enumerate().filter(|(_, v)| v.sym != DEAD).map(|(i, v)| (v.sym, i as u32)).collect());
            }
            None => {}
        }
        i
    }
    pub fn remove(&mut self, sym: u32) -> bool {
        match self.slot(sym) {
            Some(i) => {
                self.vars[i] = Var { sym: DEAD, value: Value::Null, opts: None };
                if let Some(ix) = &mut self.index {
                    ix.remove(&sym);
                }
                true
            }
            None => false,
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = &Var> {
        self.vars.iter().filter(|v| v.sym != DEAD)
    }
}

pub struct Function {
    pub name: Rc<str>,
    pub block: Rc<ScriptBlock>,
    pub help: Option<Rc<str>>,
    pub module: Option<Rc<Module>>,
    pub readonly: Cell<bool>,
    pub description: RefCell<Rc<str>>,
}

#[derive(Clone)]
pub struct Alias {
    pub name: Rc<str>,
    pub target: Rc<str>,
    pub readonly: bool,
    pub constant: bool,
    pub description: Rc<str>,
    pub module: Rc<str>,
}

pub struct Scope {
    pub kind: ScopeKind,
    pub parent: Option<ScopeRef>,
    pub vars: RefCell<VarTable>,
    pub funcs: RefCell<Option<Box<FxHashMap<Rc<str>, Rc<Function>>>>>,
    pub aliases: RefCell<Option<Box<FxHashMap<Rc<str>, Alias>>>>,
    pub types: RefCell<Option<Box<FxHashMap<Rc<str>, Ty>>>>,
    /// The module this scope belongs to, passed on to the scopes below.
    module: RefCell<Weak<Module>>,
    pub strict: Cell<Option<u8>>,
}
pub type ScopeRef = Rc<Scope>;

impl Frame {
    /// The function in a stack trace: `Get-Thing<Process>`.
    pub fn label(&self) -> String {
        let name = if self.is_script { "<ScriptBlock>" } else { &*self.name };
        let part = match self.block.ast.spans.get(self.phase.get() as usize) {
            Some(s) if *s != (0, 0) => ["<Begin>", "<Process>", "<End>", "<Clean>", "<DynamicParam>"][self.phase.get() as usize],
            _ => "",
        };
        format!("{name}{part}")
    }
    /// Notes which of the named blocks is running.
    pub fn enter(&self, phase: u8) {
        self.phase.set(phase);
    }
}

impl Scope {
    /// The module this scope belongs to.
    pub fn owner(&self) -> Option<Rc<Module>> {
        self.module.borrow().upgrade()
    }
    pub fn set_owner(&self, m: Weak<Module>) {
        *self.module.borrow_mut() = m;
    }
    /// Whether `inner` is this scope or one below it.
    pub fn reaches(self: &Rc<Self>, inner: &ScopeRef) -> bool {
        let mut s = Some(inner);
        while let Some(x) = s {
            if Rc::ptr_eq(x, self) {
                return true;
            }
            s = x.parent.as_ref();
        }
        false
    }
    pub fn new(kind: ScopeKind, parent: Option<ScopeRef>) -> ScopeRef {
        let module = RefCell::new(parent.as_ref().map_or_else(Weak::new, |p| p.module.borrow().clone()));
        Rc::new(Scope {
            kind,
            strict: Cell::new(None),
            parent,
            vars: RefCell::default(),
            funcs: RefCell::new(None),
            aliases: RefCell::new(None),
            types: RefCell::new(None),
            module,
        })
    }
    pub fn get(&self, sym: u32) -> Option<Value> {
        let v = self.vars.borrow();
        v.slot(sym).map(|i| v.vars[i].value.clone())
    }
    /// Plain assignment without type constraints.
    pub fn put(&self, sym: u32, value: Value) {
        let mut v = self.vars.borrow_mut();
        match v.slot(sym) {
            Some(i) => v.vars[i].value = value,
            None => {
                v.push(sym, value);
            }
        }
    }
    pub fn def_func(&self, f: Rc<Function>) {
        self.funcs.borrow_mut().get_or_insert_with(Default::default).insert(f.name.to_ascii_lowercase().into(), f);
    }
}

/// One entry of the call stack.
pub struct Frame {
    pub name: Rc<str>,
    /// Source of the caller.
    pub src: Rc<Source>,
    pub scope: ScopeRef,
    /// Scope of the caller.
    pub from: ScopeRef,
    /// Call site in the parent frame.
    pub call_span: Span,
    pub bound: RefCell<Option<FrameBound>>,
    pub func: Option<Rc<Function>>,
    pub block: Rc<ScriptBlock>,
    pub input: RefCell<Vec<Value>>,
    /// Named block that is running: an index into `BlockAst::spans`, or 5.
    pub phase: Cell<u8>,
    /// `$input`: one cursor for the whole block.
    pub cursor: RefCell<Option<Value>>,
    pub is_script: bool,
    pub common: Rc<Common>,
    pub expecting_input: bool,
    pub ctx: Rc<CmdCtx>,
}

pub struct FrameBound {
    pub meta: Rc<crate::binder::CmdMeta>,
    pub vals: Vec<Option<Value>>,
    pub valid: crate::binder::SetMask,
}

/// Where a non-output stream goes.
#[derive(Clone)]
pub enum Target {
    Host,
    Null,
    /// Into the success stream of the redirected command.
    Merge(Rc<RefCell<Vec<Value>>>),
    File(Rc<RefCell<std::fs::File>>),
    /// Handed over with the stream number (jobs).
    Call(Rc<dyn Fn(u8, Value)>),
}

/// The running command: its name and common parameters.
pub struct CmdCtx {
    pub name: Rc<str>,
    pub common: Rc<Common>,
    pub span: Span,
    pub lists: Option<Rc<Lists>>,
    /// The command reported an error, so `$?` is false after its pipeline.
    pub failed: Cell<bool>,
}

/// The lists behind `-ErrorVariable`, `-WarningVariable` and
/// `-InformationVariable`. What a nested command reports is added to the
/// lists of the commands around it, too.
#[derive(Default)]
pub struct Lists {
    pub error: Option<Rc<PsArray>>,
    pub warning: Option<Rc<PsArray>>,
    pub info: Option<Rc<PsArray>>,
    pub up: Option<Rc<Lists>>,
}

pub struct Syms {
    pub under: u32,
    pub psitem: u32,
    pub args: u32,
    pub this: u32,
    pub input: u32,
    pub question: u32,
    pub matches: u32,
    pub lastexit: u32,
    pub eap: u32,
    pub warn: u32,
    pub verbose: u32,
    pub debug: u32,
    pub info: u32,
    pub progress: u32,
    pub whatif: u32,
    pub confirm: u32,
    pub ofs: u32,
    pub foreach: u32,
    pub switch: u32,
    pub defaults: u32,
}

/// What the debugger hears about.
pub enum DebugEvent<'a> {
    /// A statement or condition is about to run.
    Statement(Span),
    /// The innermost frame has just been entered.
    Enter,
    /// The innermost frame ends.
    Leave,
    /// A command is about to run: name as written and as found.
    Command(&'a str, &'a str),
    /// A variable gets a value.
    Set(&'a str, &'a Value),
}

pub struct Shell {
    pub scope: ScopeRef,
    pub global: ScopeRef,
    pub syms: Syms,
    pub namespaces: RefCell<Vec<Rc<str>>>,
    pub last_ok: bool,
    /// Newest first (`$Error`).
    pub errors: Rc<PsArray>,
    pub frames: Vec<Rc<Frame>>,
    /// Source and position of the statement being executed.
    pub src: Rc<Source>,
    pub span: Span,
    pub in_try: u32,
    pub depth: u32,
    pub cmd: Rc<CmdCtx>,
    /// Targets of streams 2..=6, indexed by stream number.
    pub streams: Rc<[Target; 7]>,
    pub host: Host,
    pub modules: Vec<Rc<Module>>,
    pub cmdlets: FxHashMap<&'static str, crate::pipeline::CmdletEntry>,
    /// Reports every step to `ext.debugger` and handles events in between.
    pub tracing: bool,
    pub state: crate::state::State,
    pub ext: crate::state::Extensions,
}

impl Shell {
    pub fn sym_init() -> Syms {
        Syms {
            under: intern("_"),
            psitem: intern("PSItem"),
            args: intern("args"),
            this: intern("this"),
            input: intern("input"),
            question: intern("?"),
            matches: intern("Matches"),
            lastexit: intern("LASTEXITCODE"),
            eap: intern("ErrorActionPreference"),
            warn: intern("WarningPreference"),
            verbose: intern("VerbosePreference"),
            debug: intern("DebugPreference"),
            info: intern("InformationPreference"),
            progress: intern("ProgressPreference"),
            whatif: intern("WhatIfPreference"),
            confirm: intern("ConfirmPreference"),
            ofs: intern("OFS"),
            foreach: intern("foreach"),
            switch: intern("switch"),
            defaults: intern("PSDefaultParameterValues"),
        }
    }

    // ---- parsing and running source ----------------------------------------

    pub fn parse(&self, text: &str, file: Option<Rc<str>>) -> R<Rc<BlockAst>> {
        crate::parser::parse(text, file.clone()).map_err(|e| parse_failure(&e, &e.msg, &Source::new(text, file)))
    }

    /// Parses text made at run time; the error names the place in that text.
    pub fn parse_snippet(&self, text: &str) -> R<Rc<BlockAst>> {
        crate::parser::parse(text, None).map_err(|e| {
            let src = Source::new(text, None);
            let m = located(&e, &src);
            let f = parse_failure(&e, &m, &src);
            if let Flow::Throw(r) = &f {
                r.pos.take();
            }
            f
        })
    }

    /// Runs source text in the current scope.
    pub fn run_text(&mut self, text: &str, file: Option<Rc<str>>, out: &mut dyn Sink) -> R<()> {
        let b = self.parse(text, file)?;
        self.run_block_here(&b, out)
    }

    /// Executes a parsed block in the current scope, declaring types first.
    pub fn run_block_here(&mut self, b: &Rc<BlockAst>, out: &mut dyn Sink) -> R<()> {
        let old = std::mem::replace(&mut self.src, b.src.clone());
        let span = self.span;
        let mut r = self.late_error(b);
        for body in [&b.begin, &b.process, &b.end].into_iter().filter(|_| r.is_ok()).flatten().collect::<Vec<_>>() {
            r = self.declare_types(body).and_then(|_| self.exec_body(body, out, b.has_trap));
            if r.is_err() {
                break;
            }
        }
        self.src = old;
        self.span = span;
        r
    }

    /// Reports a type definition that cannot be created.
    pub fn late_error(&self, b: &BlockAst) -> R<()> {
        match b.late.get() {
            None => Ok(()),
            Some(e) => {
                let f = parse_failure(e, &located(e, &b.src), &b.src);
                if let Flow::Throw(r) = &f {
                    r.pos.take();
                }
                Err(f)
            }
        }
    }

    /// Classes and enums are visible before their definition runs.
    pub fn declare_types(&mut self, body: &Body) -> R<()> {
        for s in body {
            if let StmtKind::Using { .. } = &s.kind {
                self.exec_stmt(s, &mut NullSink)?;
            }
        }
        // Initial values may use enums that follow.
        let mut open: Vec<&Rc<EnumAst>> = body.iter().filter_map(|s| if let StmtKind::Enum(e) = &s.kind { Some(e) } else { None }).collect();
        while !open.is_empty() {
            let n = open.len();
            let mut last = None;
            open.retain(|e| match self.define_enum(e) {
                Ok(()) => false,
                Err(e) => {
                    last = Some(e);
                    true
                }
            });
            if open.len() == n {
                return Err(last.unwrap());
            }
        }
        // Classes may refer to each other, so retry until no progress is made.
        let mut open: Vec<&Rc<ClassAst>> = body.iter().filter_map(|s| if let StmtKind::Class(c) = &s.kind { Some(c) } else { None }).collect();
        while !open.is_empty() {
            let n = open.len();
            let mut last = None;
            let mut left = Vec::new();
            for c in open {
                let known = c.bases.iter().all(|b| self.resolve_type(&b.name).is_some());
                match if known { self.define_class(c) } else { runtime(format!("Unable to find type [{}].", c.bases[0].name), "TypeNotFound") } {
                    Ok(()) => {}
                    Err(e) => {
                        last = Some(e);
                        left.push(c);
                    }
                }
            }
            if left.len() == n {
                return Err(last.unwrap());
            }
            open = left;
        }
        Ok(())
    }

    pub fn check_interrupt(&self) -> R<()> {
        let stop = match &self.state.cancel {
            Some(c) => c.load(AO::Relaxed),
            None => INTERRUPT.load(AO::Relaxed),
        };
        if stop { Err(Flow::Interrupt) } else { Ok(()) }
    }

    // ---- statements --------------------------------------------------------

    pub fn exec_body(&mut self, body: &Body, out: &mut dyn Sink, trap: bool) -> R<()> {
        if trap {
            return self.exec_trapped(body, out);
        }
        for s in body {
            if self.swift(s) {
                continue;
            }
            self.step(s)?;
            match self.exec_stmt(s, out) {
                Ok(()) => {}
                Err(e) => self.statement_failed(e, s.span)?,
            }
        }
        Ok(())
    }

    /// Tells the debugger that a statement is about to run.
    #[inline]
    fn step(&mut self, s: &Stmt) -> R<()> {
        if self.tracing { self.step_slow(s) } else { Ok(()) }
    }

    #[cold]
    fn step_slow(&mut self, s: &Stmt) -> R<()> {
        use StmtKind::*;
        self.pump()?;
        if !self.state.debug_on {
            return Ok(());
        }
        // Their conditions and bodies are steps of their own.
        if matches!(s.kind, If { .. } | While { .. } | DoWhile { .. } | For { .. } | ForEach { .. } | Switch(_) | Try { .. } | Trap { .. } | Function(_) | Class(_) | Enum(_)) {
            return Ok(());
        }
        self.debug_event(DebugEvent::Statement(s.span))
    }

    /// Calls the debugger, which does not trace itself.
    #[cold]
    pub fn debug_event(&mut self, e: DebugEvent) -> R<()> {
        let Some(f) = self.ext.debugger.clone() else { return Ok(()) };
        let (span, ok) = (self.span, self.last_ok);
        self.tracing = false;
        let r = f(self, e);
        self.tracing = self.state.debug_on || self.state.events_on;
        self.span = span;
        self.last_ok = ok;
        r
    }

    /// Handles events that arrived since the last statement.
    #[cold]
    pub fn pump(&mut self) -> R<()> {
        if !self.state.events_on {
            return Ok(());
        }
        let Some(f) = self.ext.pump.clone() else { return Ok(()) };
        let (span, ok) = (self.span, self.last_ok);
        let r = f(self);
        self.span = span;
        self.last_ok = ok;
        r
    }

    /// Start of the next round of a loop.
    #[inline]
    fn next_round(&mut self) -> R<()> {
        self.check_interrupt()?;
        if self.tracing { self.pump() } else { Ok(()) }
    }

    /// Reports a statement-terminating error and lets the script go on, or
    /// hands the error to an enclosing handler.
    #[cold]
    pub(crate) fn statement_failed(&mut self, e: Flow, span: Span) -> R<()> {
        let Flow::Throw(rec) = e else { return Err(e) };
        self.locate(&rec, span);
        if self.in_try > 0 {
            return Err(Flow::Throw(rec));
        }
        if rec.is(crate::error::HARD) || rec.leave.get() != 0 {
            return Err(Flow::Throw(rec));
        }
        self.state.failures += 1;
        let fatal = rec.fatal.get();
        match self.pref(self.syms.eap) {
            Pref::Stop | Pref::Break if !fatal => {
                rec.harden(0);
                Err(Flow::Throw(rec))
            }
            Pref::SilentlyContinue | Pref::Ignore => {
                self.remember_error(&rec);
                self.last_ok = false;
                Ok(())
            }
            _ if fatal => Err(Flow::Throw(rec)),
            _ => {
                self.remember_error(&rec);
                self.display_error(&rec);
                self.last_ok = false;
                Ok(())
            }
        }
    }

    /// Fills in the script position if the raiser did not know it.
    pub fn locate(&self, rec: &ErrorRecord, span: Span) {
        let mut p = rec.pos.borrow_mut();
        if p.is_none() {
            let (mut src, mut at) = (self.src.clone(), span);
            for f in self.frames.iter().rev() {
                if src.file.as_deref() != Some(crate::provider::BUILTIN) {
                    break;
                }
                (src, at) = (f.src.clone(), f.call_span);
            }
            *p = Some(Position { src, span: at });
            if rec.stack.borrow().is_empty() {
                *rec.stack.borrow_mut() = self.stack_trace(span).into();
            }
        }
    }

    fn locate_flow(&self, e: &Flow, span: Span) {
        if let Flow::Throw(e) = e {
            self.locate(e, span);
        }
    }

    pub fn stack_trace(&self, span: Span) -> String {
        let mut v = Vec::new();
        let mut src = self.src.clone();
        let mut sp = span;
        for f in self.frames.iter().rev() {
            let (l, _) = src.line_col(sp.0);
            v.push(format!("at {}, {}: line {l}", f.label(), src.file.as_deref().unwrap_or("<No file>")));
            sp = f.call_span;
            src = f.src.clone();
        }
        if src.text.is_empty() && !v.is_empty() {
            return v.join("\n");
        }
        let (l, _) = src.line_col(sp.0.min(src.text.len() as u32));
        v.push(format!("at <ScriptBlock>, {}: line {l}", src.file.as_deref().unwrap_or("<No file>")));
        v.join("\n")
    }

    fn exec_trapped(&mut self, body: &Body, out: &mut dyn Sink) -> R<()> {
        let traps: Vec<(&Option<TypeName>, &Body)> = body.iter().filter_map(|s| if let StmtKind::Trap { ty, body } = &s.kind { Some((ty, body)) } else { None }).collect();
        if traps.is_empty() {
            return self.exec_body(body, out, false);
        }
        for s in body {
            self.step(s)?;
            self.in_try += 1;
            let r = self.exec_stmt(s, out);
            self.in_try -= 1;
            let Err(Flow::Throw(rec)) = r else {
                r?;
                continue;
            };
            self.locate(&rec, s.span);
            let types: Vec<Vec<&TypeName>> = traps.iter().map(|t| t.0.iter().collect()).collect();
            let Some((i, x)) = self.pick_catch(&rec, &types) else {
                rec.harden(0);
                return Err(Flow::Throw(rec));
            };
            let h = traps[i].1;
            self.remember_error(&rec);
            let old = self.scope.get(self.syms.under);
            let mut shown = (*rec).clone();
            shown.exception = x;
            self.scope.put(self.syms.under, Value::Native(NativeRef::new(shown)));
            self.in_try += 1;
            let r = self.exec_body(h, out, false);
            self.in_try -= 1;
            self.scope.put(self.syms.under, old.unwrap_or(Value::Null));
            match r {
                Err(Flow::Continue(None)) => {
                    self.last_ok = false;
                }
                Err(Flow::Break(None)) => {
                    self.last_ok = false;
                    rec.harden(0);
                    return Err(Flow::Throw(rec));
                }
                Ok(()) => {
                    self.last_ok = false;
                    match self.pref(self.syms.eap) {
                        Pref::Stop => {
                            rec.harden(0);
                            return Err(Flow::Throw(rec));
                        }
                        Pref::SilentlyContinue | Pref::Ignore => {}
                        _ => self.display_error(&rec),
                    }
                }
                e => return e,
            }
        }
        Ok(())
    }

    /// Picks the `catch` block for an error: the most specific type wins, and
    /// the cause of a runtime error is tried before the error itself. Returns
    /// the exception that `$_` shows in the block.
    fn pick_catch(&mut self, rec: &ErrorRecord, blocks: &[Vec<&TypeName>]) -> Option<(usize, Value)> {
        // (block, type name); the empty name takes everything.
        let mut types: Vec<(usize, String, Option<Ty>)> = Vec::new();
        for (i, c) in blocks.iter().enumerate() {
            if c.is_empty() {
                types.push((i, String::new(), None));
            }
            for t in c {
                match self.resolve_type_name(t) {
                    Ok(ty) => types.push((i, ty.full_name(), Some(ty))),
                    // Unknown exception types still match by name.
                    Err(_) => types.push((i, t.name.to_string(), None)),
                }
            }
        }
        let below = |a: &(usize, String, Option<Ty>), b: &(usize, String, Option<Ty>)| {
            b.1.is_empty() && !a.1.is_empty()
                || crate::error::Exception::chain(&a.1).iter().any(|t| t.eq_ignore_ascii_case(&b.1))
                || matches!((&a.2, &b.2), (Some(Ty::Class(x)), Some(Ty::Class(y))) if x.derives_from(&y.name) && x.name != y.name)
                || matches!((&a.2, &b.2), (Some(Ty::Class(_)), Some(Ty::Named(n))) if &**n == "System.Exception")
        };
        let rank = |i: usize| (0..types.len()).filter(|j| *j != i && below(&types[*j], &types[i])).count();
        let find = |x: &Value| {
            let is = |t: &(usize, String, Option<Ty>)| {
                t.1 == "System.Exception"
                    || t.2.as_ref().is_some_and(|ty| ty.is_instance(x))
                    || x.type_names().iter().any(|n| n.eq_ignore_ascii_case(&t.1))
                    || x.as_native::<crate::error::Exception>().is_some_and(|e| e.is_a(&t.1))
            };
            let own = x.type_name();
            types.iter().position(|t| t.1.eq_ignore_ascii_case(&own)).or_else(|| types.iter().position(|t| !t.1.is_empty() && is(t))).or_else(|| types.iter().position(|t| t.1.is_empty()))
        };
        let outer = &rec.exception;
        let runtime = outer.as_native::<crate::error::Exception>().is_some_and(|e| e.is_a("System.Management.Automation.RuntimeException"));
        let mut best: Option<(usize, usize, Value)> = None;
        for x in runtime.then(|| crate::error::inner_of(outer)).flatten().into_iter().chain([outer.clone()]) {
            if matches!(best, Some((0, i, _)) if !types[i].1.is_empty()) {
                break;
            }
            if let Some(i) = find(&x) {
                let r = rank(i);
                if best.as_ref().is_none_or(|b| r < b.0 || r == b.0 && types[b.1].1.is_empty()) {
                    best = Some((r, i, x));
                }
            }
        }
        best.map(|(_, i, x)| (types[i].0, x))
    }

    pub fn exec_stmt(&mut self, s: &Stmt, out: &mut dyn Sink) -> R<()> {
        self.span = s.span;
        match &s.kind {
            StmtKind::Pipe(p) => self.exec_pipeline(p, out),
            StmtKind::If { clauses, els } => {
                for (c, b) in clauses {
                    if match self.swift_cond(c) {
                        Some(b) => b,
                        None => self.cond(c)?,
                    } {
                        return self.exec_body_fast(b, out);
                    }
                }
                match els {
                    Some(b) => self.exec_body_fast(b, out),
                    None => Ok(()),
                }
            }
            _ => self.exec_other(s, out),
        }
    }

    #[inline(never)]
    fn exec_for(&mut self, s: &Stmt, (label, init, cond, step, body): (&Option<Rc<str>>, Option<&Stmt>, Option<&Stmt>, Option<&Stmt>, &Body), out: &mut dyn Sink) -> R<()> {
        if let Some(i) = init {
            self.exec_stmt(i, &mut NullSink)?;
        }
        let mut n = 0;
        loop {
            n += 1;
            if n == WARM && self.run_plan(s, out)? {
                return Ok(());
            }
            self.next_round()?;
            if let Some(c) = cond {
                let go = match self.swift_cond(c) {
                    Some(b) => b,
                    None => self.cond(c)?,
                };
                if !go {
                    return Ok(());
                }
            }
            if let r @ Err(_) = self.exec_body_fast(body, out) {
                if loop_flow(r, label)? {
                    return Ok(());
                }
            }
            if let Some(s) = step {
                if !self.swift(s) {
                    self.exec_stmt(s, &mut NullSink)?;
                }
            }
        }
    }

    /// Runs the remaining rounds of a loop as a flat list, if there is one.
    /// `false`: the interpreter goes on with the next round.
    #[inline(never)]
    fn run_plan(&mut self, s: &Stmt, out: &mut dyn Sink) -> R<bool> {
        if self.tracing {
            return Ok(false);
        }
        match s.plan.of_loop(s) {
            Some(c) => Ok(self.run_flat(c, None, out)? == Exit::Done),
            None => Ok(false),
        }
    }

    /// The rounds of `foreach`.
    #[inline(never)]
    fn exec_each(&mut self, s: &Stmt, label: &Option<Rc<str>>, var: &VarRef, rest: Rest, body: &Body, out: &mut dyn Sink) -> R<()> {
        let mut each = Each { var, rest };
        let mut n = 0;
        while let Some(x) = each.rest.next() {
            self.check_interrupt()?;
            self.set_var_ref(var, x)?;
            n += 1;
            if n >= WARM && !self.tracing {
                n = WARM;
                if let Some(c) = s.plan.of_body(label, body) {
                    if self.run_flat(c, Some(&mut each), out)? != Exit::Watch {
                        return Ok(());
                    }
                    continue;
                }
            }
            if loop_flow(self.exec_body_fast(body, out), label)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// `while`, `do ... while` and `do ... until`.
    #[inline(never)]
    fn exec_while(&mut self, s: &Stmt, label: &Option<Rc<str>>, cond: &Stmt, body: &Body, test_first: bool, until: bool, out: &mut dyn Sink) -> R<()> {
        let mut n = 0;
        loop {
            n += 1;
            if n == WARM && self.run_plan(s, out)? {
                return Ok(());
            }
            self.next_round()?;
            if test_first {
                let go = match self.swift_cond(cond) {
                    Some(b) => b,
                    None => self.cond(cond)?,
                };
                if !go {
                    return Ok(());
                }
            }
            if let r @ Err(_) = self.exec_body_fast(body, out) {
                if loop_flow(r, label)? {
                    return Ok(());
                }
            }
            if !test_first {
                let b = match self.swift_cond(cond) {
                    Some(b) => b,
                    None => self.cond(cond)?,
                };
                if b == until {
                    return Ok(());
                }
            }
        }
    }

    #[inline(never)]
    fn exec_other(&mut self, s: &Stmt, out: &mut dyn Sink) -> R<()> {
        match &s.kind {
            StmtKind::Pipe(_) | StmtKind::If { .. } => self.exec_stmt(s, out),
            StmtKind::For { label, init, cond, step, body } => self.exec_for(s, (label, init.as_deref(), cond.as_deref(), step.as_deref(), body), out),
            StmtKind::ForEach { label, var, expr, body } => {
                self.step(expr)?;
                let v = match &expr.kind {
                    StmtKind::Pipe(p) => match p.elems.as_slice() {
                        [PipeElem::Expr(e, r)] if r.is_empty() => match self.eval_or_range(e).inspect_err(|x| self.locate_flow(x, expr.span))? {
                            Ok(v) => v,
                            Err((a, b)) => {
                                let rest = if a <= b { Rest::Up(a..=b) } else { Rest::Down((b..=a).rev()) };
                                return self.exec_each(s, label, var, rest, body, out);
                            }
                        },
                        _ => self.stmt_value(expr).inspect_err(|x| self.locate_flow(x, expr.span))?,
                    },
                    _ => self.stmt_value(expr)?,
                };
                let items = match &v {
                    Value::Null | Value::Empty => return Ok(()),
                    // Iterate over a snapshot without copying large arrays when
                    // nothing else holds them.
                    v => v.to_vec(),
                };
                self.exec_each(s, label, var, Rest::List(items.into_iter()), body, out)
            }
            StmtKind::While { label, cond, body } => self.exec_while(s, label, cond, body, true, false, out),
            StmtKind::DoWhile { label, cond, body, until } => self.exec_while(s, label, cond, body, false, *until, out),
            StmtKind::Chain(v) => {
                let mut ok = true;
                for (i, (op, p)) in v.iter().enumerate() {
                    let run = i == 0 || (*op == ChainOp::And) == ok;
                    if run {
                        self.last_ok = true;
                        match self.exec_pipeline(p, out) {
                            Ok(()) => {}
                            Err(Flow::Throw(e)) if self.in_try == 0 => self.statement_failed(Flow::Throw(e), s.span)?,
                            Err(e) => return Err(e),
                        }
                        ok = self.last_ok;
                    }
                }
                Ok(())
            }
            StmtKind::Switch(sw) => self.exec_switch(sw, out),
            StmtKind::Try { body, catches, finally } => self.exec_try(body, catches, finally, out),
            StmtKind::Trap { .. } => Ok(()),
            StmtKind::Function(f) => {
                self.declare_function(f);
                Ok(())
            }
            StmtKind::Class(c) => {
                if self.find_user_type(&c.name).is_none_or(|t| !matches!(&t, Ty::Class(d) if Rc::ptr_eq(&d.ast, c))) {
                    self.define_class(c)?;
                }
                Ok(())
            }
            StmtKind::Enum(e) => {
                // Usually defined already when the block began.
                if self.scope.types.borrow().as_ref().is_none_or(|t| !t.contains_key(&*e.name.to_ascii_lowercase())) {
                    self.define_enum(e)?;
                }
                Ok(())
            }
            StmtKind::Return(v) => {
                if let Some(v) = v {
                    // Class methods output only what `return` hands back.
                    let old = std::mem::replace(&mut self.state.returning, true);
                    let r = self.exec_stmt(v, out);
                    self.state.returning = old;
                    r?;
                }
                Err(Flow::Return)
            }
            StmtKind::Break(l) => {
                let l = l.as_ref().map(|e| self.eval(e)).transpose()?;
                Err(Flow::Break(l.map(|v| v.to_str())))
            }
            StmtKind::Continue(l) => {
                let l = l.as_ref().map(|e| self.eval(e)).transpose()?;
                Err(Flow::Continue(l.map(|v| v.to_str())))
            }
            StmtKind::Exit(v) => {
                let code = match v {
                    Some(v) => {
                        let v = self.stmt_value(v)?;
                        self.convert(&v, &Ty::Int).ok().and_then(|v| v.as_i64()).unwrap_or(0) as i32
                    }
                    None => 0,
                };
                Err(Flow::Exit(code))
            }
            StmtKind::Throw(v) => {
                let v = match v {
                    Some(v) => self.stmt_value(v)?,
                    None => match self.scope_lookup(self.syms.under) {
                        Some(v) if v.as_native::<ErrorRecord>().is_some() => v,
                        _ => Value::Null,
                    },
                };
                let v = if v.is_null() { Value::str("ScriptHalted") } else { v };
                Err(self.make_throw(v, s.span))
            }
            StmtKind::Background(b) => {
                let text = self.src.slice(b.span).to_string();
                match self.ext.start_background.clone() {
                    Some(f) => {
                        let j = f(self, &text)?;
                        out.write(self, j)
                    }
                    None => self.exec_stmt(b, out),
                }
            }
            StmtKind::Error(_) => crate::error::throw("System.Management.Automation.ParseException", "The statement has a syntax error.", "ParserError", "ParserError", Value::Null),
            StmtKind::Data { name, body, .. } => {
                let mut c = Collect::default();
                self.exec_body(body, &mut c, false)?;
                let v = Value::from_output(c.0);
                match name {
                    Some(n) => self.set_var(n, v),
                    None => out.write(self, v),
                }
            }
            StmtKind::Using { kind, value } => {
                match &**kind {
                    "namespace" => {
                        let ns = self.eval(value)?.to_str();
                        self.namespaces.borrow_mut().push(ns);
                    }
                    "module" => {
                        let v = self.eval(value)?;
                        self.import_module_value(&v)?;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
    }

    /// Runs a statement that only changes numbers at hand, or nothing at all.
    #[inline(always)]
    pub(crate) fn swift(&mut self, s: &Stmt) -> bool {
        if self.tracing || !quick::run(&self.scope.vars, s) {
            return false;
        }
        self.last_ok = true;
        true
    }

    /// The outcome of a condition that is at hand.
    #[inline(always)]
    fn swift_cond(&self, s: &Stmt) -> Option<bool> {
        let e = single(s).filter(|e| !self.tracing && e.luck.good())?;
        let b = quick::quick_bool(&self.scope.vars, e)?;
        e.luck.hit();
        Some(b)
    }

    /// Body of a control statement: no trap support needed.
    #[inline(always)]
    fn exec_body_fast(&mut self, body: &Body, out: &mut dyn Sink) -> R<()> {
        if has_trap(body) {
            return self.exec_trapped(body, out);
        }
        for s in body {
            if !self.swift(s) {
                self.exec_one(s, out)?;
            }
        }
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn exec_one(&mut self, s: &Stmt, out: &mut dyn Sink) -> R<()> {
        self.step(s)?;
        match self.exec_stmt(s, out) {
            Err(e @ Flow::Throw(_)) => self.statement_failed(e, s.span),
            r => r,
        }
    }

    #[inline(never)]
    pub(crate) fn cond(&mut self, s: &Stmt) -> R<bool> {
        let r = self.cond_inner(s);
        if let Err(Flow::Throw(e)) = &r {
            self.locate(e, s.span);
        }
        r
    }

    #[inline]
    fn cond_inner(&mut self, s: &Stmt) -> R<bool> {
        self.step(s)?;
        if let Some(e) = single(s) {
            self.span = s.span;
            if e.luck.good() {
                if let Some(b) = quick::quick_bool(&self.scope.vars, e) {
                    e.luck.hit();
                    return Ok(b);
                }
                e.luck.miss();
            }
            return Ok(self.eval_rest(e)?.truthy());
        }
        Ok(self.stmt_value(s)?.truthy())
    }

    /// Value of a statement used as an operand: `(...)`, `$x = ...`.
    pub fn stmt_value(&mut self, s: &Stmt) -> R<Value> {
        if let Some(e) = single(s) {
            self.span = s.span;
            return self.eval(e);
        }
        let mut c = Collect::default();
        self.exec_stmt(s, &mut c)?;
        Ok(Value::from_output(c.0))
    }

    pub fn make_throw(&mut self, v: Value, span: Span) -> Flow {
        let rec = if let Some(e) = v.as_native::<ErrorRecord>() {
            e.clone()
        } else if is_exception(&v) {
            let msg = ErrorRecord::from_exception(v.clone(), "", "", Value::Null).message();
            ErrorRecord::from_exception(v, &msg, "OperationStopped", Value::Null)
        } else {
            let s = self.to_str(&v).unwrap_or_else(|_| "ScriptHalted".into());
            let r = ErrorRecord::new("System.Management.Automation.RuntimeException", &s, &s, "OperationStopped", v);
            r
        };
        let rec = Rc::new(rec);
        rec.fatal.set(true);
        let stopped = if rec.is(crate::error::STOPPED) { crate::error::STOPPED | crate::error::HARD } else { 0 };
        rec.how.set(crate::error::THROWN | stopped);
        rec.leave.set(0);
        self.locate(&rec, span);
        Flow::Throw(rec)
    }

    pub(crate) fn exec_try(&mut self, body: &[Stmt], catches: &[Catch], finally: &Option<Body>, out: &mut dyn Sink) -> R<()> {
        self.in_try += 1;
        let mut r = Ok(());
        for s in body {
            if self.swift(s) {
                continue;
            }
            r = self.step(s).and_then(|_| self.exec_stmt(s, out));
            if let Err(Flow::Throw(rec)) = &r {
                self.locate(rec, s.span);
            }
            if r.is_err() {
                break;
            }
        }
        self.in_try -= 1;
        // `ThrowTerminatingError()` goes past the handlers of its own command.
        if let Some(rec) = r.as_ref().err().and_then(|e| if let Flow::Throw(e) = e { Some(e.clone()) } else { None }).filter(|e| !catches.is_empty() && e.leave.get() == 0) {
            let types: Vec<Vec<&TypeName>> = catches.iter().map(|c| c.types.iter().collect()).collect();
            if let Some((i, x)) = self.pick_catch(&rec, &types) {
                let c = &catches[i];
                self.remember_error(&rec);
                self.last_ok = false;
                let old = self.scope.get(self.syms.under);
                let mut shown = (*rec).clone();
                shown.exception = x;
                self.scope.put(self.syms.under, Value::Native(NativeRef::new(shown)));
                r = self.exec_body(&c.body, out, false);
                self.scope.put(self.syms.under, old.unwrap_or(Value::Null));
            }
        }
        if let Some(f) = finally {
            // `finally` runs even while an interrupt is unwinding.
            let pending = INTERRUPT.swap(false, AO::Relaxed);
            let fr = self.exec_body(f, out, false);
            if pending {
                INTERRUPT.store(true, AO::Relaxed);
            }
            fr?;
        }
        r
    }

    fn exec_switch(&mut self, sw: &SwitchAst, out: &mut dyn Sink) -> R<()> {
        let items = if let Some(f) = &sw.file {
            let p = self.eval(f)?.to_str();
            let path = self.resolve_fs_path(&p);
            let t = crate::error::io(std::fs::read_to_string(&path), &path)?;
            t.lines().map(Value::str).collect()
        } else {
            let i = sw.input.as_ref().unwrap();
            match self.stmt_value(i).inspect_err(|x| self.locate_flow(x, i.span))? {
                Value::Empty => vec![],
                v => v.enumerate().unwrap_or_else(|| vec![v]),
            }
        };
        let old = self.scope.get(self.syms.under);
        let r = self.switch_items(sw, items, out);
        self.scope.put(self.syms.under, old.unwrap_or(Value::Null));
        r
    }

    fn switch_items(&mut self, sw: &SwitchAst, items: Vec<Value>, out: &mut dyn Sink) -> R<()> {
        'items: for x in items {
            self.check_interrupt()?;
            self.scope.put(self.syms.under, x.clone());
            let mut hit = false;
            for (c, body) in &sw.clauses {
                let m = match &c.kind {
                    ExprKind::Block(b) => {
                        let mut o = Collect::default();
                        match self.exec_body(b.end.as_ref().unwrap(), &mut o, false) {
                            Ok(()) | Err(Flow::Return) => {}
                            Err(e) => return Err(e),
                        }
                        Value::from_output(o.0).truthy()
                    }
                    _ => {
                        let p = self.eval(c)?;
                        if sw.regex {
                            let s = self.to_str(&x)?;
                            // A regex object is built again when its case rule differs
                            // from that of the switch.
                            let keep = p.as_native::<crate::dotnet::RegexObj>().is_some_and(|r| (r.opts & text::RX_IGNORECASE != 0) != sw.case);
                            let p = if keep { p } else { Value::Str(self.to_str(&p)?) };
                            if !keep && text::regex_for(&p.to_str(), 0, "").is_err() {
                                return runtime(format!("The regular expression pattern {} is not valid.", p.to_str()), "InvalidRegularExpression");
                            }
                            self.regex_match(&s, &p, sw.case)?
                        } else if sw.wildcard {
                            text::Wildcard::new(&p.to_str(), !sw.case).is_match(&self.to_str(&x)?)
                        } else if matches!(x, Value::Str(_)) && !matches!(p, Value::Str(_)) {
                            ops::equals(&x, &Value::Str(p.to_ps_str()), sw.case)
                        } else if let (Value::Type(_), Value::Str(_)) = (&x, &p) {
                            ops::equals(&Value::Str(x.to_ps_str()), &p, sw.case)
                        } else {
                            ops::equals(&x, &p, sw.case)
                        }
                    }
                };
                if m {
                    hit = true;
                    match self.exec_body_fast(body, out) {
                        Err(Flow::Break(l)) if l.is_none() || l.as_deref() == sw.label.as_deref() => return Ok(()),
                        Err(Flow::Continue(l)) if l.is_none() || l.as_deref() == sw.label.as_deref() => continue 'items,
                        r => r?,
                    }
                    self.scope.put(self.syms.under, x.clone());
                }
            }
            if !hit {
                if let Some(d) = &sw.default {
                    match self.exec_body_fast(d, out) {
                        Err(Flow::Break(l)) if l.is_none() || l.as_deref() == sw.label.as_deref() => return Ok(()),
                        Err(Flow::Continue(l)) if l.is_none() || l.as_deref() == sw.label.as_deref() => continue 'items,
                        r => r?,
                    }
                }
            }
        }
        Ok(())
    }

    // ---- definitions -------------------------------------------------------

    fn declare_function(&mut self, f: &Rc<FunctionAst>) {
        let module = self.current_module();
        let mut sb = ScriptBlock {
            ast: f.body.clone(),
            bound: RefCell::new(None),
            module: RefCell::new(module.clone()),
            free: std::cell::Cell::new(false), filter: f.filter,
            this: RefCell::new(None),
            delegate: None,
        };
        if let Some(m) = &module {
            sb.bound = RefCell::new(Some(m.scope.clone()));
        }
        let func = Rc::new(Function {
            name: f.name.clone(),
            block: Rc::new(sb),
            help: f.help.clone(),
            module,
            readonly: Cell::new(false),
            description: RefCell::new("".into()),
        });
        let scope = match f.scope {
            Scoped::Global => self.global.clone(),
            Scoped::Script => self.script_scope(),
            _ => self.scope.clone(),
        };
        scope.def_func(func);
        self.state.command_epoch += 1;
    }

    fn define_enum(&mut self, e: &Rc<EnumAst>) -> R<()> {
        let underlying = match &e.underlying {
            Some(t) => self.resolve_type_name(t)?,
            None => Ty::Int,
        };
        let mut members = Vec::new();
        let mut next = if e.flags { 1 } else { 0 };
        for (n, v) in &e.members {
            if let Some(x) = v {
                // Earlier members can be used in later values.
                let x = self.eval(x)?;
                let wide = if matches!(underlying, Ty::ULong) { Ty::ULong } else { Ty::Long };
                next = match self.convert(&x, &wide)? {
                    Value::Long(l) => l,
                    Value::ULong(l) => l as i64,
                    _ => 0,
                };
            }
            members.push((n.clone(), next));
            next = if e.flags && v.is_none() { (next * 2).max(1) } else { next.wrapping_add(1) };
        }
        let d = Rc::new(EnumDef { name: e.name.clone(), flags: e.flags, members, underlying });
        self.declare_type(&e.name, Ty::Enum(d));
        Ok(())
    }

    fn declare_type(&mut self, name: &str, t: Ty) {
        self.scope.types.borrow_mut().get_or_insert_with(Default::default).insert(name.to_ascii_lowercase().into(), t);
    }

    fn define_class(&mut self, c: &Rc<ClassAst>) -> R<()> {
        let mut base = None;
        let mut base_native = None;
        let mut interfaces = Vec::new();
        for b in &c.bases {
            match self.resolve_type(&b.name) {
                Some(Ty::Class(d)) => base = Some(d),
                Some(t) => {
                    let n = t.full_name();
                    let short = n.rsplit('.').next().unwrap();
                    if short.starts_with('I') && short.chars().nth(1).is_some_and(|c| c.is_uppercase()) {
                        interfaces.push(Rc::from(n.split('`').next().unwrap()));
                    } else {
                        base_native = Some(t);
                    }
                }
                None if b.name.to_ascii_lowercase().contains("ivalidatesetvaluesgenerator") => interfaces.push(b.name.clone()),
                None => return throw("System.Management.Automation.ParseException", format!("Unable to find type [{}].", b.name), "TypeNotFound", "ParserError", Value::Null),
            }
        }
        // Declare first so that members can use the class itself.
        let shell_ty = |props, methods| {
            Rc::new(ClassDef {
                name: c.name.clone(),
                base: base.clone(),
                base_native: base_native.clone(),
                interfaces: interfaces.clone(),
                props,
                methods,
                checked: false,
                statics: RefCell::default(),
                ready: Cell::new(true),
                broken: RefCell::default(),
                ast: c.clone(),
                scope: self.scope.clone(),
            })
        };
        let stub = shell_ty(vec![], vec![]);
        let prev = self.find_user_type(&c.name);
        self.declare_type(&c.name, Ty::Class(stub));
        let mut build = || -> R<(Vec<PropDef>, Vec<MethodDef>)> {
            let mut props = Vec::new();
            for (i, p) in c.props.iter().enumerate() {
                let ty = match &p.ty {
                    Some(t) => self.type_or_throw(&t.name)?,
                    None => Ty::Object,
                };
                let mut pm = blank_param(&p.name);
                for a in &p.attrs {
                    self.validate_attr(a, &mut pm)?;
                }
                props.push(PropDef { name: p.name.clone(), ty, hidden: p.hidden, is_static: p.is_static, ast: i, validate: pm.validate });
            }
            let mut methods = Vec::new();
            for (i, m) in c.methods.iter().enumerate() {
                let mut params = Vec::new();
                for p in m.body.params.iter().flat_map(|b| &b.params) {
                    let t = match &p.ty {
                        Some(t) => self.type_or_throw(&t.name)?,
                        None => Ty::Object,
                    };
                    params.push((p.name.clone(), p.sym, t));
                }
                let ret = match &m.ret {
                    Some(t) => self.type_or_throw(&t.name)?,
                    None if m.name.eq_ignore_ascii_case(&c.name) => Ty::Void,
                    None => Ty::Void,
                };
                methods.push(MethodDef { name: m.name.clone(), params, ret, is_static: m.is_static, hidden: m.hidden, body: m.body.clone(), ast: i });
            }
            Ok((props, methods))
        };
        let built = build();
        let (props, methods) = match built {
            Ok(x) => x,
            Err(e) => {
                if let Some(p) = prev {
                    self.declare_type(&c.name, p);
                }
                return Err(e);
            }
        };
        let checked = base.as_ref().is_some_and(|b| b.checked) || props.iter().any(|p| !p.validate.is_empty());
        let def = Rc::new(ClassDef {
            name: c.name.clone(),
            base,
            base_native,
            interfaces,
            props,
            methods,
            checked,
            statics: RefCell::default(),
            ready: Cell::new(false),
            broken: RefCell::default(),
            ast: c.clone(),
            scope: self.scope.clone(),
        });
        self.declare_type(&c.name, Ty::Class(def.clone()));
        Ok(())
    }

    /// Gives static members their values when a class is first used.
    pub fn init_class(&mut self, c: &Rc<ClassDef>) -> R<()> {
        for d in c.chain() {
            if !d.ready.replace(true) {
                for p in d.props.iter().filter(|p| p.is_static) {
                    d.statics.borrow_mut().set(p.name.clone(), Member::Prop(p.ty.default_value()));
                }
                if let Err(e) = self.run_static_init(&d) {
                    let Flow::Throw(e) = e else { return Err(e) };
                    *d.broken.borrow_mut() = Some(e.exception.clone());
                }
            }
            if let Some(inner) = &*d.broken.borrow() {
                let mut x = crate::error::Exception::new("System.TypeInitializationException", &format!("The type initializer for '{}' threw an exception.", d.name));
                x.inner = Some(inner.clone());
                return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "System.TypeInitializationException", "OperationStopped", Value::Null))));
            }
        }
        Ok(())
    }

    fn run_static_init(&mut self, d: &Rc<ClassDef>) -> R<()> {
        for p in d.props.iter().filter(|p| p.is_static) {
            if let Some(e) = d.default_expr(p) {
                let v = self.eval_initializer(d, e, &p.ty, None, d.ast.props[p.ast].span)?;
                d.statics.borrow_mut().set(p.name.clone(), Member::Prop(v));
            }
        }
        if let Some(i) = d.methods.iter().position(|m| m.is_static && m.name.eq_ignore_ascii_case(&d.name)) {
            self.run_method(d, i, None, &[])?;
        }
        Ok(())
    }

    /// Value of a property initializer; it may use `$this`.
    pub fn eval_initializer(&mut self, d: &Rc<ClassDef>, e: &Expr, ty: &Ty, this: Option<&Value>, span: Span) -> R<Value> {
        self.enter()?;
        let sc = Scope::new(ScopeKind::Function, Some(d.scope.clone()));
        if let Some(t) = this {
            sc.put(self.syms.this, t.clone());
        }
        let old = std::mem::replace(&mut self.scope, sc);
        let src = std::mem::replace(&mut self.src, d.source().clone());
        let r = self.eval(e).and_then(|v| self.convert_assign(&v, ty));
        self.scope = old;
        self.src = src;
        self.depth -= 1;
        if let Err(Flow::Throw(e)) = &r {
            e.pos.borrow_mut().get_or_insert_with(|| Position { src: d.source().clone(), span });
        }
        r
    }

    pub fn find_user_type(&self, name: &str) -> Option<Ty> {
        let mut k: Option<Rc<str>> = None;
        let mut s = Some(self.scope.clone());
        while let Some(c) = s {
            if let Some(t) = &*c.types.borrow() {
                let k = k.get_or_insert_with(|| name.to_ascii_lowercase().into());
                if let Some(t) = t.get(k) {
                    return Some(t.clone());
                }
            }
            s = c.parent.clone();
        }
        None
    }

    pub fn resolve_type_name(&mut self, t: &TypeName) -> R<Ty> {
        self.shared_type(t).map(|t| (*t).clone())
    }

    /// The type a name stands for, looked up once where possible.
    pub fn shared_type(&mut self, t: &TypeName) -> R<Rc<Ty>> {
        if let Some(c) = &*t.cache.borrow() {
            return Ok(c.clone());
        }
        let ty = Rc::new(self.type_or_throw(&t.name)?);
        // User types can be redefined, so only cache built-in ones.
        fn stable(t: &Ty) -> bool {
            match t {
                Ty::Class(_) => false,
                Ty::Enum(d) => d.name.contains('.'),
                Ty::Array(t) | Ty::List(t) | Ty::Nullable(t) => stable(t),
                Ty::Dictionary(kv) => stable(&kv.0) && stable(&kv.1),
                Ty::Generic(_, a) => a.iter().all(stable),
                _ => true,
            }
        }
        if stable(&ty) {
            *t.cache.borrow_mut() = Some(ty.clone());
        }
        Ok(ty)
    }

    // ---- variables ---------------------------------------------------------

    pub fn script_scope(&self) -> ScopeRef {
        let mut s = self.scope.clone();
        loop {
            if matches!(s.kind, ScopeKind::Script | ScopeKind::Global | ScopeKind::Module) {
                return s;
            }
            s = match &s.parent {
                Some(p) => p.clone(),
                None => return s,
            };
        }
    }
    pub fn current_module(&self) -> Option<Rc<Module>> {
        self.scope.owner()
    }

    /// Looks a name up through the dynamic scope chain.
    pub fn scope_lookup(&self, sym: u32) -> Option<Value> {
        let mut s = &self.scope;
        loop {
            {
                let t = s.vars.borrow();
                if let Some(i) = t.slot(sym) {
                    let v = &t.vars[i];
                    if Rc::ptr_eq(s, &self.scope) || !v.opts.as_ref().is_some_and(|o| o.private) {
                        return Some(v.value.clone());
                    }
                }
            }
            s = s.parent.as_ref()?;
        }
    }

    pub fn get_var(&mut self, name: &str) -> Option<Value> {
        let sym = intern(name);
        self.scope_lookup(sym).or_else(|| self.auto_var(sym, name))
    }

    #[inline]
    fn var(&mut self, v: &VarRef) -> R<Value> {
        if v.scope == Scoped::None {
            let t = self.scope.vars.borrow();
            if let Some(i) = t.find(v.sym, &v.hint) {
                return Ok(t.vars[i].value.clone());
            }
        }
        self.var_slow(v)
    }

    fn var_slow(&mut self, v: &VarRef) -> R<Value> {
        let r = match &v.scope {
            Scoped::None | Scoped::Private => {
                if v.sym == self.syms.psitem {
                    return Ok(self.scope_lookup(self.syms.under).unwrap_or(Value::Null));
                }
                self.scope_lookup(v.sym).or_else(|| self.auto_var(v.sym, &v.name))
            }
            Scoped::Global => self.global.get(v.sym).or_else(|| self.auto_var(v.sym, &v.name)),
            Scoped::Script => self.script_scope().get(v.sym).or_else(|| self.global.get(v.sym).filter(|_| self.script_scope().kind != ScopeKind::Module)),
            Scoped::Local => self.scope.get(v.sym),
            Scoped::Using => match self.state.using_vars.as_ref().and_then(|u| u.get_str(&v.name)) {
                Some(v) => Some(v),
                None => self.scope_lookup(v.sym).or_else(|| self.auto_var(v.sym, &v.name)),
            },
            Scoped::Drive(d) => return self.drive_var(d, &v.name),
        };
        match r {
            Some(Value::Empty) => Ok(Value::Empty),
            Some(v) => Ok(v),
            None => {
                if self.strict() >= 1 {
                    return throw(
                        "System.Management.Automation.RuntimeException",
                        format!("The variable '${}' cannot be retrieved because it has not been set.", v.name),
                        "VariableIsUndefined",
                        "InvalidOperation",
                        Value::Str(v.name.clone()),
                    );
                }
                Ok(Value::Null)
            }
        }
    }

    pub fn strict(&self) -> u8 {
        let mut s = &self.scope;
        loop {
            if let Some(v) = s.strict.get() {
                return v;
            }
            match &s.parent {
                Some(p) => s = p,
                None => return 0,
            }
        }
    }

    fn drive_var(&mut self, d: &str, name: &str) -> R<Value> {
        match d {
            "env" => Ok(std::env::var(name).map_or(Value::Null, Value::string)),
            "variable" => Ok(self.at_scope(name, |sh, n| sh.get_var(n)).unwrap_or(Value::Null)),
            "function" => Ok(self.at_scope(name, |sh, n| sh.find_function(n)).map_or(Value::Null, |f| Value::Block(f.block.clone()))),
            "alias" => Ok(self.at_scope(name, |sh, n| sh.find_alias(n)).map_or(Value::Null, |a| Value::Str(a.target))),
            _ => {
                // `${C:\file.txt}` reads a file; other drives use providers.
                let p = format!("{d}:{name}");
                match self.ext.provider_get.clone() {
                    Some(f) => f(self, &p),
                    None => Ok(Value::Null),
                }
            }
        }
    }

    pub fn set_var(&mut self, name: &str, v: Value) -> R<()> {
        let sym = intern(name);
        self.assign(&self.scope.clone(), sym, v, name)
    }

    /// Assigns through type constraints, read-only flags and validation.
    pub fn assign(&mut self, scope: &ScopeRef, sym: u32, v: Value, name: &str) -> R<()> {
        let slot = {
            let mut t = scope.vars.borrow_mut();
            match t.slot(sym) {
                Some(i) if t.vars[i].opts.is_none() => {
                    t.vars[i].value = v;
                    return Ok(());
                }
                Some(i) => i,
                None => {
                    drop(t);
                    return self.assign_new(scope, sym, v, name);
                }
            }
        };
        let (ty, validate) = {
            let t = scope.vars.borrow();
            let o = t.vars[slot].opts.as_ref().unwrap();
            if o.readonly || o.constant {
                return throw(
                    "System.Management.Automation.SessionStateUnauthorizedAccessException",
                    format!("Cannot overwrite variable {name} because it is read-only or constant."),
                    "VariableNotWritable",
                    "WriteError",
                    Value::str(name),
                );
            }
            (o.ty.clone(), o.validate.clone())
        };
        let v = match ty {
            Some(t) => self.convert_var(&v, &t)?,
            None => v,
        };
        if !validate.is_empty() {
            self.run_validate(name, &v, &validate, false)?;
        }
        scope.vars.borrow_mut().vars[slot].value = v;
        Ok(())
    }

    fn assign_new(&mut self, scope: &ScopeRef, sym: u32, v: Value, name: &str) -> R<()> {
        // `AllScope` and read-only variables of outer scopes stay in charge.
        let mut p = scope.parent.clone();
        while let Some(s) = p {
            let hit = {
                let t = s.vars.borrow();
                t.slot(sym).map(|i| t.vars[i].opts.as_ref().map_or((false, false), |o| (o.all_scope, o.constant)))
            };
            match hit {
                Some((true, _)) => return self.assign(&s, sym, v, name),
                Some((_, true)) if s.kind == ScopeKind::Global && scope.kind == ScopeKind::Global => {}
                _ => {}
            }
            p = s.parent.clone();
        }
        scope.vars.borrow_mut().push(sym, v);
        Ok(())
    }

    /// `$null` into a value type becomes that type's default.
    pub fn convert_assign(&mut self, v: &Value, t: &Ty) -> R<Value> {
        if v.is_null() && t.is_value_type() && !matches!(t, Ty::Nullable(_) | Ty::DateTime | Ty::Enum(_)) {
            return Ok(t.default_value());
        }
        self.convert(v, t)
    }

    /// Conversion to the declared type of a variable.
    fn convert_var(&mut self, v: &Value, t: &Ty) -> R<Value> {
        let r = self.convert_assign(v, t);
        let r = match r {
            Ok(Value::Enum(d, 5)) if d.name.ends_with(".ActionPreference") => throw("System.Management.Automation.PSInvalidCastException", crate::binder::SUSPEND, "ActionPreferenceSuspend", "InvalidArgument", Value::Null),
            r => r,
        };
        r.map_err(|e| match e {
            Flow::Throw(e) => {
                let x = crate::error::caused("System.Management.Automation.ArgumentTransformationMetadataException", &e.message(), crate::error::cast_cause(&e));
                Flow::Throw(Rc::new(ErrorRecord::from_exception(x, "RuntimeException", "MetadataError", Value::Null)))
            }
            e => e,
        })
    }

    pub fn set_var_ref(&mut self, r: &VarRef, mut v: Value) -> R<()> {
        if self.tracing {
            self.debug_event(DebugEvent::Set(&r.name, &v))?;
        }
        match &r.scope {
            Scoped::None => {
                {
                    let mut t = self.scope.vars.borrow_mut();
                    if let Some(i) = t.find(r.sym, &r.hint) {
                        let Var { value, opts, .. } = &mut t.vars[i];
                        match v.change(value, Limits::of(opts), None) {
                            Ok(()) => return Ok(()),
                            Err(x) => v = x,
                        }
                    }
                }
                let s = self.scope.clone();
                self.assign(&s, r.sym, v, &r.name)
            }
            Scoped::Global => self.assign(&self.global.clone(), r.sym, v, &r.name),
            Scoped::Script => self.assign(&self.script_scope(), r.sym, v, &r.name),
            Scoped::Local => self.assign(&self.scope.clone(), r.sym, v, &r.name),
            Scoped::Private => {
                let s = self.scope.clone();
                self.assign(&s, r.sym, v, &r.name)?;
                let mut t = s.vars.borrow_mut();
                if let Some(i) = t.slot(r.sym) {
                    t.vars[i].opts.get_or_insert_with(Default::default).private = true;
                }
                Ok(())
            }
            Scoped::Using => runtime("A Using variable cannot be assigned.", "UsingNotAssignable"),
            Scoped::Drive(d) => match &**d {
                "env" => {
                    let s = self.to_str(&v)?;
                    if s.is_empty() {
                        std::env::remove_var(&*r.name);
                    } else {
                        std::env::set_var(&*r.name, &*s);
                    }
                    self.state.command_epoch += 1;
                    Ok(())
                }
                "variable" => self.at_scope(&r.name, |sh, n| sh.set_var(n, v)),
                "function" => self.at_scope(&r.name, |sh, n| sh.define_function(n, &v)),
                "alias" => {
                    let t = v.to_str();
                    self.at_scope(&r.name, |sh, n| sh.set_alias(n, &t));
                    Ok(())
                }
                d => match self.ext.provider_set.clone() {
                    Some(f) => f(self, &format!("{d}:{}", r.name), &v),
                    None => Ok(()),
                },
            },
        }
    }

    pub fn default_params(&self) -> Option<Value> {
        self.scope_lookup(self.syms.defaults)
    }

    pub fn pref(&self, sym: u32) -> Pref {
        self.scope_lookup(sym).and_then(|v| Pref::parse(&v)).unwrap_or(Pref::Continue)
    }

    // ---- expressions -------------------------------------------------------

    /// The value of an expression. The frequent forms are decided here in a
    /// small function; everything else has its own.
    pub fn eval(&mut self, e: &Expr) -> R<Value> {
        match &e.kind {
            ExprKind::Const(v) => Ok(v.clone()),
            ExprKind::Var(v) => {
                if let Scoped::None = v.scope {
                    let t = self.scope.vars.borrow();
                    if let Some(x) = t.at_hint(v) {
                        return Ok(x.value.clone());
                    }
                }
                self.eval_other(e)
            }
            ExprKind::Binary(..) | ExprKind::Expand(_) | ExprKind::Comma(_) | ExprKind::Call { is_static: true, .. } | ExprKind::SubExpr(_) | ExprKind::Index { .. } | ExprKind::Member { .. } | ExprKind::Cast(..) | ExprKind::Not(_) | ExprKind::And(..) | ExprKind::Or(..) | ExprKind::Ternary(_) | ExprKind::Unary(..) if e.luck.good() => {
                if let Some(v) = quick::quick_value(&self.scope.vars, e) {
                    e.luck.hit();
                    return Ok(v);
                }
                e.luck.miss();
                self.eval_rest(e)
            }
            ExprKind::Call { .. } | ExprKind::Expand(_) | ExprKind::Comma(_) => self.eval_rest(e),
            ExprKind::Assign { target, op, value } => self.eval_assign(target, *op, value),
            ExprKind::IncDec { target, delta, prefix } => self.inc_dec(target, *delta, *prefix),
            ExprKind::Paren(s) => match single(s) {
                Some(e) => self.eval(e),
                None => self.eval_other(e),
            },
            _ => self.eval_other(e),
        }
    }

    /// `eval` after the short way has been tried.
    #[inline(always)]
    fn eval_rest(&mut self, e: &Expr) -> R<Value> {
        match &e.kind {
            ExprKind::Binary(op, l, r) => self.eval_binary(*op, l, r),
            ExprKind::Call { obj, name, args, is_static, null_cond } => self.eval_call(obj, name, args, *is_static, *null_cond),
            ExprKind::Member { obj, name, is_static, null_cond } => self.eval_prop(obj, name, *is_static, *null_cond),
            ExprKind::Index { obj, idx, null_cond } => self.eval_index(obj, idx, *null_cond),
            ExprKind::Cast(t, x) => self.eval_cast(t, x),
            ExprKind::Expand(parts) => self.eval_expand(parts),
            ExprKind::Comma(v) => self.eval_list(v),
            ExprKind::Paren(_) | ExprKind::Assign { .. } | ExprKind::IncDec { .. } => self.eval(e),
            _ => self.eval_other(e),
        }
    }

    #[inline(never)]
    fn eval_binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> R<Value> {
        let a = self.eval(l)?;
        let b = self.eval(r)?;
        self.binary(op, a, b)
    }

    #[inline(never)]
    fn eval_other(&mut self, e: &Expr) -> R<Value> {
        match &e.kind {
            ExprKind::Const(v) => Ok(v.clone()),
            ExprKind::Error(_) => crate::error::throw("System.Management.Automation.ParseException", "The expression has a syntax error.", "ParserError", "ParserError", Value::Null),
            ExprKind::Var(v) => match self.var(v) {
                Err(x) => {
                    self.locate_flow(&x, e.span);
                    Err(x)
                }
                r => r,
            },
            ExprKind::Binary(op, l, r) => self.eval_binary(*op, l, r),
            ExprKind::Expand(parts) => self.eval_expand(parts),
            ExprKind::Member { obj, name, is_static, null_cond } => self.eval_prop(obj, name, *is_static, *null_cond),
            ExprKind::Call { obj, name, args, is_static, null_cond } => self.eval_call(obj, name, args, *is_static, *null_cond),
            ExprKind::Index { obj, idx, null_cond } => self.eval_index(obj, idx, *null_cond),
            ExprKind::And(l, r) => {
                if !self.eval(l)?.truthy() {
                    return Ok(Value::Bool(false));
                }
                Ok(Value::Bool(self.eval(r)?.truthy()))
            }
            ExprKind::Or(l, r) => {
                if self.eval(l)?.truthy() {
                    return Ok(Value::Bool(true));
                }
                Ok(Value::Bool(self.eval(r)?.truthy()))
            }
            ExprKind::Not(x) => Ok(Value::Bool(!self.eval(x)?.truthy())),
            ExprKind::Assign { target, op, value } => self.eval_assign(target, *op, value),
            ExprKind::IncDec { target, delta, prefix } => self.inc_dec(target, *delta, *prefix),
            ExprKind::Paren(s) => {
                let span = self.span;
                let v = self.stmt_value(s)?;
                self.span = span;
                Ok(v)
            }
            ExprKind::SubExpr(b) => self.eval_sub(b),
            ExprKind::ArrayExpr(b) => {
                // `@(1,2)` keeps the literal without a trip through a pipeline.
                if let [Stmt { kind: StmtKind::Pipe(p), .. }] = b.as_slice() {
                    if let [PipeElem::Expr(e, r)] = p.elems.as_slice() {
                        if r.is_empty() && !matches!(e.kind, ExprKind::Assign { .. } | ExprKind::IncDec { .. }) {
                            return Ok(match self.eval(e)? {
                                Value::Empty => Value::array(vec![]),
                                Value::Array(a) if a.kind == ArrKind::Array && matches!(e.kind, ExprKind::Comma(_)) => Value::Array(a),
                                v => Value::array(v.enumerate().unwrap_or_else(|| vec![v])),
                            });
                        }
                    }
                }
                let mut c = Collect::default();
                let span = self.span;
                self.exec_body(b, &mut c, false)?;
                self.span = span;
                Ok(Value::array(c.0))
            }
            ExprKind::Comma(v) => self.eval_list(v),
            ExprKind::Hash(kv) => Ok(Value::hash(self.eval_hash(kv, HashKind::Hashtable)?)),
            ExprKind::Block(b) => {
                let mut sb = ScriptBlock { ast: b.clone(), bound: RefCell::new(None), module: RefCell::new(None), free: std::cell::Cell::new(false), filter: false, this: RefCell::new(None), delegate: None };
                if self.state.modules_active > 0 {
                    if let Some(m) = self.current_module() {
                        sb.bound = RefCell::new(Some(m.scope.clone()));
                        sb.module = RefCell::new(Some(m));
                    }
                }
                Ok(Value::Block(Rc::new(sb)))
            }
            ExprKind::Cast(t, x) => self.eval_cast(t, x),
            ExprKind::Attributed(_, x) => self.eval(x),
            ExprKind::Type(t) => self.shared_type(t).map(Value::Type),
            ExprKind::Ternary(t) => {
                let c = self.eval(&t.0)?.truthy();
                self.eval(if c { &t.1 } else { &t.2 })
            }
            ExprKind::Coalesce(l, r) => {
                let v = self.eval_lenient(l)?;
                if v.is_null() {
                    self.eval(r)
                } else {
                    Ok(v)
                }
            }
            ExprKind::Unary(op, x) => {
                let v = self.eval(x)?;
                self.unary(*op, v)
            }
            ExprKind::Splat(_) => runtime("The splatting operator '@' cannot be used to reference variables in an expression.", "SplattingNotPermitted"),
        }
    }

    #[inline(never)]
    fn eval_expand(&mut self, parts: &[StrPart]) -> R<Value> {
        let mut s = String::new();
        for p in parts {
            match p {
                StrPart::Lit(l) => s.push_str(l),
                StrPart::Expr(e) => {
                    let v = self.eval(e)?;
                    match &v {
                        Value::Str(x) => s.push_str(x),
                        Value::Int(i) => {
                            use std::fmt::Write;
                            let _ = write!(s, "{i}");
                        }
                        v => s.push_str(&*self.to_str(v)?),
                    }
                }
            }
        }
        Ok(Value::string(s))
    }

    #[inline(never)]
    fn eval_prop(&mut self, obj: &Expr, name: &MemberName, is_static: bool, null_cond: bool) -> R<Value> {
        if is_static {
            let n = self.member_name(name)?;
            return self.static_member(obj, &n);
        }
        let o = self.eval(obj)?;
        if null_cond && o.is_null() {
            return Ok(Value::Null);
        }
        match name {
            MemberName::Const(n) => self.get_member(&o, n),
            MemberName::Dynamic(d) => {
                let n = self.eval(d)?;
                if let Value::Block(b) = &n {
                    return self.call_block_with(b, Some(o), &[]);
                }
                let n = self.to_str(&n)?;
                self.get_member(&o, &n)
            }
        }
    }

    #[inline(never)]
    fn eval_index(&mut self, obj: &Expr, idx: &Expr, null_cond: bool) -> R<Value> {
        let o = self.eval(obj)?;
        if null_cond && o.is_null() {
            return Ok(Value::Null);
        }
        let i = self.eval(idx)?;
        if let (Value::Array(a), Value::Int(i)) = (&o, &i) {
            let v = a.items.borrow();
            let n = v.len() as i64;
            let k = if *i < 0 { n + *i as i64 } else { *i as i64 };
            if k >= 0 && k < n {
                return Ok(v[k as usize].clone());
            }
        }
        self.index(&o, &i)
    }

    #[inline(never)]
    fn eval_sub(&mut self, b: &Body) -> R<Value> {
        let mut c = Collect::default();
        let span = self.span;
        self.exec_body(b, &mut c, false)?;
        self.span = span;
        Ok(Value::from_output(c.0))
    }

    #[inline(never)]
    fn eval_list(&mut self, v: &[Expr]) -> R<Value> {
        let mut o = Vec::with_capacity(v.len());
        for e in v {
            o.push(self.eval(e)?);
        }
        Ok(Value::array(o))
    }

    #[inline(never)]
    fn eval_cast(&mut self, t: &TypeName, x: &Expr) -> R<Value> {
        // `[ordered]@{}` and `[pscustomobject]@{}` keep literal order.
        if let ExprKind::Hash(kv) = &x.kind {
            let n = t.name.to_ascii_lowercase();
            if n == "ordered" {
                return Ok(Value::hash(self.eval_hash(kv, HashKind::Ordered)?));
            }
        }
        let v = self.eval(x)?;
        let ty = self.resolve_type_name(t)?;
        if let Ty::Named(n) = &ty {
            if &**n == "System.Management.Automation.PSReference" {
                return self.make_ref(x, v);
            }
        }
        if let Value::Empty = v {
            return self.convert(&Value::Null, &ty);
        }
        self.convert(&v, &ty)
    }

    /// Left side of `??`: unset variables are fine even in strict mode.
    fn eval_lenient(&mut self, e: &Expr) -> R<Value> {
        if let ExprKind::Var(v) = &e.kind {
            if v.scope == Scoped::None {
                return Ok(self.scope_lookup(v.sym).or_else(|| self.auto_var(v.sym, &v.name)).unwrap_or(Value::Null));
            }
        }
        self.eval(e)
    }

    fn make_ref(&mut self, e: &Expr, v: Value) -> R<Value> {
        let target = match &e.kind {
            ExprKind::Var(r) => {
                // The variable must exist so that the reference can write to it.
                if self.scope_lookup(r.sym).is_none() {
                    self.set_var_ref(r, Value::Null)?;
                }
                let mut s = Some(self.scope.clone());
                let mut found = self.scope.clone();
                while let Some(c) = s {
                    if c.vars.borrow().slot(r.sym).is_some() {
                        found = c;
                        break;
                    }
                    s = c.parent.clone();
                }
                Some((found, r.sym))
            }
            _ => None,
        };
        Ok(Value::native(crate::members::PsRef { var: target, value: RefCell::new(v) }))
    }

    fn eval_hash(&mut self, kv: &[(Expr, Stmt)], kind: HashKind) -> R<PsHash> {
        let h = PsHash::new(kind);
        h.map.borrow_mut().reserve(kv.len());
        for (k, v) in kv {
            let k = self.eval(k)?;
            if k.is_null() {
                return runtime("A null key is not allowed in a hash literal.", "InvalidNullKey");
            }
            let v = self.stmt_value(v)?;
            if h.contains(&k) {
                return runtime(format!("Duplicate keys '{}' are not allowed in hash literals.", k.to_str()), "DuplicateKeyInHashLiteral");
            }
            h.set(k, if let Value::Empty = v { Value::Null } else { v });
        }
        Ok(h)
    }

    pub fn member_name(&mut self, n: &MemberName) -> R<Rc<str>> {
        match n {
            MemberName::Const(n) => Ok(n.clone()),
            MemberName::Dynamic(e) => {
                let v = self.eval(e)?;
                self.to_str(&v)
            }
        }
    }

    #[inline(never)]
    fn eval_call(&mut self, obj: &Expr, name: &MemberName, args: &[Expr], is_static: bool, null_cond: bool) -> R<Value> {
        if is_static {
            let n = self.member_name(name)?;
            let t = self.eval(obj)?;
            let mut a = Vec::with_capacity(args.len());
            for x in args {
                a.push(self.eval_arg(x)?);
            }
            return self.static_call(&t, &n, &a);
        }
        if let ExprKind::Paren(_) = obj.kind {
            if let Some(r) = self.base_call(obj, name, args) {
                return r;
            }
        }
        let o = self.eval(obj)?;
        if null_cond && o.is_null() {
            return Ok(Value::Null);
        }
        let mut a = Vec::with_capacity(args.len());
        for x in args {
            a.push(self.eval_arg(x)?);
        }
        match name {
            MemberName::Const(n) => self.call_member(&o, n, &a),
            n => {
                let n = self.member_name(n)?;
                self.call_member(&o, &n, &a)
            }
        }
    }

    /// `([Base]$this).Method()` calls the base implementation.
    #[inline(never)]
    fn base_call(&mut self, obj: &Expr, name: &MemberName, args: &[Expr]) -> Option<R<Value>> {
        let ExprKind::Paren(s) = &obj.kind else { return None };
        let ExprKind::Cast(t, x) = &single(s)?.kind else { return None };
        let ty = self.resolve_type(&t.name);
        if let (Some(Ty::Object), true, MemberName::Const(n)) = (&ty, args.is_empty(), name) {
            if n.eq_ignore_ascii_case("ToString") {
                // The base implementation gives the type name.
                return Some(self.eval(x).and_then(|o| match &o {
                    Value::Obj(c) if c.class.is_some() => Ok(Value::string(o.ty().full_name())),
                    Value::Str(_) => Ok(Value::str("System.String")),
                    o => self.call_member(o, n, &[]),
                }));
            }
        }
        let Some(Ty::Class(c)) = ty else { return None };
        Some((|| {
            let o = self.eval(x)?;
            let n = self.member_name(name)?;
            let mut a = Vec::with_capacity(args.len());
            for x in args {
                a.push(self.eval_arg(x)?);
            }
            self.call_from_class(&o, &c, &n, &a)
        })())
    }

    #[inline]
    fn eval_arg(&mut self, e: &Expr) -> R<Value> {
        Ok(match self.eval(e)? {
            Value::Empty => Value::Null,
            v => v,
        })
    }

    fn unary(&mut self, op: UnOp, v: Value) -> R<Value> {
        match op {
            UnOp::Neg => match &v {
                Value::Int(i) if *i != i32::MIN => Ok(Value::Int(-i)),
                Value::Double(d) => Ok(Value::Double(-d)),
                v => ops::arith(&Value::Int(0), v, Arith::Sub),
            },
            UnOp::Plus => ops::arith(&Value::Int(0), &v, Arith::Add),
            UnOp::BNot => Ok(match self.numeric_operand(&v)? {
                Value::Long(l) => Value::Long(!l),
                Value::UInt(l) => Value::UInt(!l),
                Value::ULong(l) => Value::ULong(!l),
                Value::Enum(d, n) => {
                    let n = d.fit(!n);
                    Value::Enum(d, n)
                }
                v => Value::Int(!(v.as_i64().unwrap_or(0) as i32)),
            }),
            UnOp::Comma => Ok(Value::array(vec![v])),
            UnOp::Join => {
                let mut s = String::new();
                for x in v.to_vec() {
                    s.push_str(&*self.to_str(&x)?);
                }
                Ok(Value::string(s))
            }
            UnOp::Split(_) => {
                let mut o = Vec::new();
                for x in v.to_vec() {
                    o.extend(self.to_str(&x)?.split_whitespace().map(Value::str));
                }
                Ok(Value::typed_array(Ty::String, o))
            }
        }
    }

    fn numeric_operand(&mut self, v: &Value) -> R<Value> {
        match v {
            Value::Enum(..) => Ok(v.clone()),
            v if v.is_integer() => Ok(v.clone()),
            v => match crate::num::parse_loose(&v.to_str()) {
                Some(n) if n.is_integer() => Ok(n),
                _ => self.convert(v, &Ty::Int),
            },
        }
    }

    pub fn binary(&mut self, op: BinOp, a: Value, b: Value) -> R<Value> {
        if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
            if let Some(q) = quick::ints(op, *x, *y) {
                return Ok(q.value());
            }
        }
        match op {
            BinOp::Add => self.arith_op(a, b, Arith::Add, "op_Addition"),
            BinOp::Sub => self.arith_op(a, b, Arith::Sub, "op_Subtraction"),
            BinOp::Mul => self.arith_op(a, b, Arith::Mul, "op_Multiply"),
            BinOp::Div => self.arith_op(a, b, Arith::Div, "op_Division"),
            BinOp::Rem => self.arith_op(a, b, Arith::Rem, "op_Modulus"),
            BinOp::Range => self.range(&a, &b),
            BinOp::Format => {
                let f = self.to_str(&a)?;
                let args = match &b {
                    Value::Array(x) => x.items.borrow().clone(),
                    v => vec![v.clone()],
                };
                let mut fail = None;
                let r = crate::fmtstr::composite(&f, &args, &mut |v| match self.to_text(v) {
                    Ok(s) => s.to_string(),
                    Err(e) => {
                        fail = Some(e);
                        String::new()
                    }
                });
                if let Some(e) = fail {
                    return Err(e);
                }
                r.map(Value::string).or_else(|m| throw("System.Management.Automation.RuntimeException", format!("Error formatting a string: {m}."), "FormatError", "InvalidOperation", a))
            }
            BinOp::Join => {
                let sep = self.to_str(&b)?;
                let mut s = String::new();
                let list = a.enumerate();
                let many = list.is_some();
                for (i, x) in list.unwrap_or_else(|| vec![a.clone()]).iter().enumerate() {
                    if i > 0 {
                        s.push_str(&sep);
                    }
                    if let (true, Value::Type(t)) = (many, x) {
                        s.push_str(&t.full_name());
                        continue;
                    }
                    if !matches!(x, Value::Obj(o) if o.is_plain()) {
                        s.push_str(&*self.to_str(x)?);
                    }
                }
                Ok(Value::string(s))
            }
            BinOp::Is | BinOp::IsNot => {
                let t = match &b {
                    Value::Type(t) => (**t).clone(),
                    v => {
                        let n = v.to_str();
                        self.type_or_throw(&n)?
                    }
                };
                Ok(Value::Bool(t.is_instance(&a) == (op == BinOp::Is)))
            }
            BinOp::As => {
                let t = match &b {
                    Value::Type(t) => (**t).clone(),
                    v => {
                        let n = v.to_str();
                        self.type_or_throw(&n)?
                    }
                };
                // Numbers, text and flags have a value for nothing.
                let simple = matches!(t, Ty::String | Ty::Bool | Ty::Char | Ty::Switch | Ty::BigInt | Ty::Byte | Ty::SByte | Ty::Short | Ty::UShort | Ty::Int | Ty::UInt | Ty::Long | Ty::ULong | Ty::Single | Ty::Double | Ty::Decimal);
                if a.is_null() && !simple {
                    return Ok(Value::Null);
                }
                match self.convert(&a, &t) {
                    Ok(v) => Ok(v),
                    Err(Flow::Throw(_)) => Ok(Value::Null),
                    Err(e) => Err(e),
                }
            }
            BinOp::Xor => Ok(Value::Bool(a.truthy() != b.truthy())),
            BinOp::BAnd => ops::bits(&a, &b, |x, y| x & y),
            BinOp::BOr => ops::bits(&a, &b, |x, y| x | y),
            BinOp::BXor => ops::bits(&a, &b, |x, y| x ^ y),
            BinOp::Shl => ops::shift(&a, &b, true),
            BinOp::Shr => ops::shift(&a, &b, false),
            BinOp::Cmp(k, cs) => self.compare_op(k, cs, a, b),
        }
    }

    fn arith_op(&mut self, a: Value, b: Value, op: Arith, name: &str) -> R<Value> {
        // Operator overloads defined by classes.
        for x in [&a, &b] {
            if let Value::Obj(o) = x {
                if let Some(c) = o.class.clone() {
                    if c.chain().iter().any(|c| c.methods.iter().any(|m| m.is_static && m.name.eq_ignore_ascii_case(name))) {
                        return self.static_call(&Value::Type(Rc::new(Ty::Class(c))), name, &[a.clone(), b.clone()]);
                    }
                }
            }
        }
        if op == Arith::Add {
            if let (Value::Str(s), v) = (&a, &b) {
                if !matches!(v, Value::Str(_)) {
                    let t = self.to_str(v)?;
                    return Ok(Value::string(format!("{s}{t}")));
                }
            }
        }
        ops::arith(&a, &b, op)
    }

    /// Bounds of an integer range expression (`1..$n`), so that long ranges can
    /// be walked without building an array. Other expressions give their value.
    pub fn eval_or_range(&mut self, e: &Expr) -> R<Result<Value, (i32, i32)>> {
        let mut x = e;
        while let ExprKind::Paren(s) = &x.kind {
            let StmtKind::Pipe(p) = &s.kind else { break };
            let [PipeElem::Expr(i, r)] = p.elems.as_slice() else { break };
            if !r.is_empty() {
                break;
            }
            x = i;
        }
        let ExprKind::Binary(BinOp::Range, a, b) = &x.kind else { return self.eval(e).map(Ok) };
        let (a, b) = (self.eval(a)?, self.eval(b)?);
        if let (Value::Int(a), Value::Int(b)) = (&a, &b) {
            return Ok(Err((*a, *b)));
        }
        self.range(&a, &b).map(Ok)
    }

    fn range(&mut self, a: &Value, b: &Value) -> R<Value> {
        if let (Value::Int(x), Value::Int(y)) = (a, b) {
            if x <= y && (*y as i64 - *x as i64) < 1 << 20 {
                return Ok(Value::array((*x..=*y).map(Value::Int).collect()));
            }
        }
        // 'a'..'e'
        let ch = |v: &Value| match v {
            Value::Char(c) => Some(*c),
            Value::Str(s) if s.chars().count() == 1 && !s.as_bytes()[0].is_ascii_digit() => s.chars().next(),
            _ => None,
        };
        if let (Some(x), Some(y)) = (ch(a), ch(b)) {
            let (x, y) = (x as u32, y as u32);
            let f = |c| char::from_u32(c).map(Value::Char);
            return Ok(Value::array(if x <= y { (x..=y).filter_map(f).collect() } else { (y..=x).rev().filter_map(f).collect() }));
        }
        let mut bound = |v: &Value| match self.convert(v, &Ty::Int) {
            Ok(n) => Ok(n.as_i64().unwrap_or(0) as i32),
            Err(_) if matches!(v, Value::Str(_)) => throw("System.FormatException", format!("The input string '{}' was not in a correct format.", v.to_str()), "System.FormatException", "OperationStopped", Value::Null),
            Err(e) => Err(e),
        };
        let (x, y) = (bound(a)?, bound(b)?);
        ops::check_size(x.abs_diff(y) as f64, std::mem::size_of::<Value>())?;
        Ok(Value::array(if x <= y { (x..=y).map(Value::Int).collect() } else { (y..=x).rev().map(Value::Int).collect() }))
    }

    fn compare_op(&mut self, k: CmpKind, cs: bool, a: Value, b: Value) -> R<Value> {
        use CmpKind::*;
        // A command without output compares as `$null`, not as an empty list.
        let null = |v: Value| if let Value::Empty = v { Value::Null } else { v };
        let (a, b) = (null(a), null(b));
        match k {
            Contains | NotContains | In | NotIn => {
                let (set, x) = if matches!(k, Contains | NotContains) { (&a, &b) } else { (&b, &a) };
                let hit = match set {
                    Value::Array(v) => v.items.borrow().iter().any(|y| if matches!(k, Contains | NotContains) { ops::equals(y, x, cs) } else { ops::equals(x, y, cs) }),
                    v => match v.enumerate() {
                        Some(e) => e.iter().any(|y| ops::equals(y, x, cs)),
                        None => ops::equals(v, x, cs),
                    },
                };
                return Ok(Value::Bool(hit == matches!(k, Contains | In)));
            }
            Split => return self.split_op(&a, &b, cs),
            Replace => {
                if let Some(items) = a.enumerate() {
                    let mut o = Vec::with_capacity(items.len());
                    for x in items {
                        o.push(self.replace_op(&x, &b, cs)?);
                    }
                    return Ok(Value::array(o));
                }
                return self.replace_op(&a, &b, cs);
            }
            _ => {}
        }
        // A collection on the left filters instead of returning a boolean.
        if let Some(items) = a.enumerate() {
            let rx = if matches!(k, Match | NotMatch) { Some(b.clone()) } else { None };
            let mut o = Vec::new();
            for x in items {
                let hit = match &rx {
                    Some(p) => {
                        let s = self.to_str(&x)?;
                        self.regex_test(&s, p, cs)? == (k == Match)
                    }
                    None => self.cmp_scalar(k, cs, &x, &b)?,
                };
                if hit {
                    o.push(x);
                }
            }
            return Ok(Value::array(o));
        }
        Ok(Value::Bool(self.cmp_scalar(k, cs, &a, &b)?))
    }

    fn cmp_scalar(&mut self, k: CmpKind, cs: bool, a: &Value, b: &Value) -> R<bool> {
        use CmpKind::*;
        // Class instances may define Equals() and CompareTo().
        if let Value::Obj(o) = a {
            if o.class.is_some() {
                if matches!(k, Eq | Ne) {
                    if let Some(r) = self.call_class_method(a, "Equals", std::slice::from_ref(b))? {
                        return Ok(r.truthy() == (k == Eq));
                    }
                } else if matches!(k, Lt | Le | Gt | Ge) {
                    if let Some(r) = self.call_class_method(a, "CompareTo", std::slice::from_ref(b))? {
                        let n = r.as_i64().unwrap_or(0);
                        return Ok(match k {
                            Lt => n < 0,
                            Le => n <= 0,
                            Gt => n > 0,
                            _ => n >= 0,
                        });
                    }
                }
            }
        }
        Ok(match k {
            Eq => ops::equals(a, b, cs),
            Ne => !ops::equals(a, b, cs),
            Lt | Le | Gt | Ge if ops::unordered(a, b) => false,
            Lt => ops::compare(a, b, cs)?.is_lt(),
            Le => ops::compare(a, b, cs)?.is_le(),
            Gt => ops::compare(a, b, cs)?.is_gt(),
            Ge => ops::compare(a, b, cs)?.is_ge(),
            Like | NotLike => {
                let p = self.to_str(b)?;
                let s = self.to_str(a)?;
                self.state.wildcard(&p, !cs).is_match(&s) == (k == Like)
            }
            Match => {
                let s = self.to_str(a)?;
                self.regex_match(&s, b, cs)?
            }
            NotMatch => {
                let s = self.to_str(a)?;
                !self.regex_match(&s, b, cs)?
            }
            _ => unreachable!(),
        })
    }

    pub fn get_regex(&mut self, p: &Value, cs: bool, subject: &str) -> R<Rc<fancy_regex::Regex>> {
        let (pat, opts) = match p.as_native::<crate::dotnet::RegexObj>() {
            Some(r) => (r.pattern.clone(), r.opts),
            None => (self.to_str(p)?, if cs { 0 } else { text::RX_IGNORECASE }),
        };
        text::regex_for(&pat, opts, subject).or_else(text::bad_regex)
    }

    fn regex_test(&mut self, s: &str, p: &Value, cs: bool) -> R<bool> {
        let r = self.get_regex(p, cs, s)?;
        r.is_match(s).or_else(|e| runtime(e.to_string(), "RegexError"))
    }

    /// `-match` on a scalar; fills `$Matches` on success.
    pub fn regex_match(&mut self, s: &str, p: &Value, cs: bool) -> R<bool> {
        let r = self.get_regex(p, cs, s)?;
        let caps = r.captures(s).or_else(|e| runtime(e.to_string(), "RegexError"))?;
        let Some(c) = caps else { return Ok(false) };
        let h = PsHash::table();
        let names: Vec<Option<&str>> = r.capture_names().collect();
        // Unnamed groups are numbered first, as in .NET.
        let mut n = 0;
        for (i, name) in names.iter().enumerate() {
            let key = match name {
                Some(k) => Value::str(k),
                None => {
                    n += 1;
                    Value::Int(n - 1)
                }
            };
            if let Some(m) = c.get(i) {
                h.set(key, Value::str(m.as_str()));
            }
        }
        self.scope.put(self.syms.matches, Value::hash(h));
        Ok(true)
    }

    fn replace_op(&mut self, a: &Value, b: &Value, cs: bool) -> R<Value> {
        let s = self.to_str(a)?;
        let (p, rep) = match b {
            Value::Array(v) => {
                let v = v.items.borrow();
                if v.len() > 2 {
                    return runtime("The -replace operator only accepts two elements to follow the operator.", "BadReplaceArgument");
                }
                (v.first().cloned().unwrap_or(Value::Null), v.get(1).cloned().unwrap_or(Value::Null))
            }
            v => (v.clone(), Value::Null),
        };
        let r = match self.get_regex(&p, cs, &s) {
            Err(Flow::Throw(e)) => {
                let p = p.to_str();
                let x = crate::error::caused("System.Management.Automation.RuntimeException", &format!("The regular expression pattern {p} is not valid."), Some(e.exception.clone()));
                return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(x, "InvalidRegularExpression", "InvalidOperation", Value::Str(p)))));
            }
            r => r?,
        };
        let block = if let Value::Block(b) = &rep { Some(b.clone()) } else { None };
        let rep = if block.is_some() { "".into() } else { self.to_str(&rep)? };
        let mut out = String::new();
        let mut last = 0;
        for c in r.captures_iter(&s) {
            let c = c.or_else(|e| runtime(e.to_string(), "RegexError"))?;
            let m = c.get(0).unwrap();
            out.push_str(&s[last..m.start()]);
            match &block {
                Some(sb) => {
                    let mv = Value::native(crate::dotnet::MatchObj::new(&s, &c, &r));
                    let v = self.call_block_with(sb, Some(mv), &[])?;
                    out.push_str(&*self.to_str(&v)?);
                }
                None => text::expand(&rep, &c, &s, &mut out),
            }
            last = m.end();
        }
        if last == 0 && out.is_empty() {
            return Ok(Value::Str(s));
        }
        out.push_str(&s[last..]);
        Ok(Value::string(out))
    }

    fn split_op(&mut self, a: &Value, b: &Value, cs: bool) -> R<Value> {
        let args = match b {
            Value::Array(v) => v.items.borrow().clone(),
            v => vec![v.clone()],
        };
        let max = args.get(1).map(|v| self.convert(v, &Ty::Int)).transpose()?.and_then(|v| v.as_i64()).unwrap_or(0);
        let mut simple = false;
        let mut opts = if cs { 0 } else { text::RX_IGNORECASE };
        for o in args.iter().skip(2) {
            for w in o.to_str().split(',') {
                match w.trim().to_ascii_lowercase().as_str() {
                    "simplematch" => simple = true,
                    "multiline" => opts |= text::RX_MULTILINE,
                    "singleline" => opts |= text::RX_SINGLELINE,
                    "ignorecase" => opts |= text::RX_IGNORECASE,
                    "ignorepatternwhitespace" => opts |= text::RX_VERBOSE,
                    _ => {}
                }
            }
        }
        let mut out: Vec<Value> = Vec::new();
        for x in a.enumerate().unwrap_or_else(|| vec![a.clone()]) {
            let s = self.to_str(&x)?;
            // Pieces as (start, end) plus captured separators.
            let mut parts: Vec<String> = Vec::new();
            if let Some(Value::Block(sb)) = args.first() {
                let mut cur = String::new();
                for c in s.chars() {
                    if self.call_block_with(sb, Some(Value::string(c.to_string())), &[])?.truthy() && (max <= 0 || (parts.len() as i64) < max - 1) {
                        parts.push(std::mem::take(&mut cur));
                    } else {
                        cur.push(c);
                    }
                }
                parts.push(cur);
            } else {
                let p = args.first().cloned().unwrap_or(Value::Null).to_str();
                let r = if simple { text::regex(&fancy_regex::escape(&p), opts) } else { text::regex_for(&p, opts, &s) };
                let r = r.or_else(text::bad_regex)?;
                let mut hits = Vec::new();
                for c in r.captures_iter(&s) {
                    let c = c.or_else(|e| runtime(e.to_string(), "RegexError"))?;
                    let m = c.get(0).unwrap();
                    // An empty match at the very start or end still splits.
                    hits.push((m.start(), m.end(), (1..c.len()).filter_map(|i| c.get(i).map(|g| g.as_str().to_string())).collect::<Vec<_>>()));
                }
                let mut pos = 0;
                if max < 0 {
                    // Negative limits count from the right.
                    let keep = (-max) as usize - 1;
                    let skip = hits.len().saturating_sub(keep);
                    hits.drain(..skip);
                }
                for (n, (st, en, g)) in hits.into_iter().enumerate() {
                    if max > 0 && n as i64 >= max - 1 {
                        break;
                    }
                    parts.push(s[pos..st].to_string());
                    parts.extend(g);
                    pos = en;
                }
                parts.push(s[pos..].to_string());
            }
            out.extend(parts.into_iter().map(Value::string));
        }
        Ok(Value::typed_array(Ty::String, out))
    }

    // ---- assignment --------------------------------------------------------

    /// An assignment whose value nobody reads.
    pub fn run_assign(&mut self, target: &Expr, op: AssignOp, value: &Stmt) -> R<()> {
        if self.tracing || op == AssignOp::Coalesce {
            return self.eval_assign(target, op, value).map(|_| ());
        }
        let b = match op {
            AssignOp::Op(b) => Some(b),
            _ => None,
        };
        let span = self.span;
        let v = self.stmt_value(value)?;
        self.span = span;
        // An empty result turns into `$null` in elements and properties.
        if matches!(v, Value::Empty) && !matches!(target.kind, ExprKind::Var(_)) {
            return self.finish_assign(target, b, v);
        }
        match quick::change_place(&self.scope.vars, target, b, v) {
            Ok(()) => Ok(()),
            Err(v) => self.finish_assign(target, b, v),
        }
    }

    #[inline(never)]
    fn finish_assign(&mut self, target: &Expr, op: Option<BinOp>, v: Value) -> R<()> {
        match (op, &target.kind) {
            (None, _) => self.assign_to(target, v),
            (Some(b), ExprKind::Var(r)) => self.compound_var(r, b, v).map(|_| ()),
            (Some(b), _) => {
                let cur = self.eval(target)?;
                let v = self.binary(b, cur, v)?;
                self.assign_to(target, v)
            }
        }
    }

    /// `++` and `--` whose value nobody reads.
    pub fn run_step(&mut self, target: &Expr, delta: i32, prefix: bool) -> R<()> {
        if !self.tracing && quick::change_place(&self.scope.vars, target, Some(BinOp::Add), Q::Int(delta)).is_ok() {
            return Ok(());
        }
        self.inc_dec(target, delta, prefix).map(|_| ())
    }

    fn eval_assign(&mut self, target: &Expr, op: AssignOp, value: &Stmt) -> R<Value> {
        let span = self.span;
        if op == AssignOp::Coalesce {
            let cur = self.eval_lenient(target)?;
            if !cur.is_null() {
                return Ok(cur);
            }
        }
        // Collecting pipelines run with the target variable visible.
        let v = self.stmt_value(value)?;
        self.span = span;
        if let (AssignOp::Op(b), ExprKind::Var(r)) = (op, &target.kind) {
            return self.compound_var(r, b, v);
        }
        let v = match op {
            AssignOp::Op(b) => {
                let cur = self.eval(target)?;
                self.binary(b, cur, v)?
            }
            _ => v,
        };
        self.assign_to(target, v.clone())?;
        // `[int]$x = '5'` hands on the converted value.
        match &target.kind {
            ExprKind::Cast(_, x) if matches!(x.kind, ExprKind::Var(_)) => self.eval(x),
            _ => Ok(v),
        }
    }

    /// `$x += ...` with in-place growth when `$x` holds the only reference.
    fn compound_var(&mut self, r: &VarRef, op: BinOp, v: Value) -> R<Value> {
        if r.scope == Scoped::None && op == BinOp::Add {
            let mut t = self.scope.vars.borrow_mut();
            if let Some(i) = t.find(r.sym, &r.hint) {
                let slot = &mut t.vars[i];
                if slot.opts.is_none() {
                    if let Value::Array(a) = &mut slot.value {
                        if a.kind == ArrKind::Array && Rc::strong_count(a) == 1 && matches!(a.elem, Ty::Object) {
                            let same = matches!(&v, Value::Array(b) if Rc::ptr_eq(a, b));
                            if !same {
                                let mut items = a.items.borrow_mut();
                                match &v {
                                    Value::Empty => {}
                                    Value::Array(b) => items.extend(b.items.borrow().iter().cloned()),
                                    v => match v.enumerate() {
                                        Some(e) => items.extend(e),
                                        None => items.push(v.clone()),
                                    },
                                }
                                return Ok(Value::Empty);
                            }
                        }
                    }
                }
            }
        }
        let cur = self.var(r)?;
        let n = self.binary(op, cur, v)?;
        self.set_var_ref(r, n.clone())?;
        Ok(n)
    }

    pub fn assign_to(&mut self, target: &Expr, v: Value) -> R<()> {
        match &target.kind {
            ExprKind::Var(r) => self.set_var_ref(r, v),
            // `$null = ...` discards the value.
            ExprKind::Const(Value::Bool(b)) => {
                let n = if *b { "true" } else { "false" };
                throw("System.Management.Automation.SessionStateUnauthorizedAccessException", format!("Cannot overwrite variable {n} because it is read-only or constant."), "VariableNotWritable", "WriteError", Value::str(n))
            }
            ExprKind::Const(_) => Ok(()),
            ExprKind::Cast(t, x) => {
                let ty = self.resolve_type_name(t)?;
                let v = if let ExprKind::Var(_) = &x.kind { self.convert_var(&v, &ty)? } else { self.convert_assign(&v, &ty)? };
                self.assign_to(x, v)?;
                if let ExprKind::Var(r) = &x.kind {
                    self.constrain(r, |o| o.ty = Some(ty));
                }
                Ok(())
            }
            ExprKind::Attributed(a, x) => {
                let mut pm = blank_param("value");
                self.validate_attr(a, &mut pm)?;
                let name = if let ExprKind::Var(r) = innermost(x) { r.name.clone() } else { "value".into() };
                self.run_validate(&name, &v, &pm.validate, false)?;
                self.assign_to(x, v)?;
                if let ExprKind::Var(r) = innermost(x) {
                    self.constrain(r, |o| o.validate.extend(pm.validate));
                }
                Ok(())
            }
            ExprKind::Paren(s) => match &s.kind {
                StmtKind::Pipe(p) => match p.elems.as_slice() {
                    [PipeElem::Expr(e, _)] => self.assign_to(e, v),
                    _ => runtime("The assignment expression is not valid.", "InvalidLeftHandSide"),
                },
                _ => runtime("The assignment expression is not valid.", "InvalidLeftHandSide"),
            },
            ExprKind::Comma(ts) => {
                let items = v.enumerate().unwrap_or_else(|| vec![v]);
                for (i, t) in ts.iter().enumerate() {
                    let x = if i + 1 == ts.len() && items.len() > ts.len() { Value::array(items[i..].to_vec()) } else { items.get(i).cloned().unwrap_or(Value::Null) };
                    self.assign_to(t, x)?;
                }
                Ok(())
            }
            ExprKind::Member { obj, name, is_static, .. } => {
                let n = self.member_name(name)?;
                let o = self.eval(obj)?;
                let v = if let Value::Empty = v { Value::Null } else { v };
                if *is_static {
                    return self.set_static(&o, &n, v);
                }
                self.set_member(&o, &n, v)
            }
            ExprKind::Index { obj, idx, .. } => {
                let o = self.eval(obj)?;
                let i = self.eval(idx)?;
                if let (Value::Array(a), Value::Int(k)) = (&o, &i) {
                    if fits(&a.elem, &v) {
                        if let Some(x) = a.items.borrow_mut().get_mut(*k as usize).filter(|_| *k >= 0) {
                            *x = v;
                            return Ok(());
                        }
                    }
                }
                self.set_index(&o, &i, if let Value::Empty = v { Value::Null } else { v })
            }
            // Parameterized properties: `$dictionary.Item('key') = 1`
            ExprKind::Call { obj, name, args, is_static, .. } => {
                let o = self.eval(obj)?;
                let n = self.member_name(name)?;
                let mut a = Vec::with_capacity(args.len() + 1);
                for x in args {
                    a.push(self.eval_arg(x)?);
                }
                let v = if let Value::Empty = v { Value::Null } else { v };
                if n.eq_ignore_ascii_case("Item") && a.len() == 1 && matches!(o, Value::Hash(_) | Value::Array(_)) {
                    return self.set_index(&o, &a[0], v);
                }
                if !*is_static && matches!(o, Value::Native(_)) {
                    a.push(v);
                    return self.call_member(&o, &format!("set_{n}"), &a).map(|_| ());
                }
                let t = if *is_static { "System.RuntimeType".into() } else { o.type_name() };
                runtime(format!("Method invocation failed because [{t}] does not contain a method named '{n}'."), "MethodNotFound")
            }
            _ => runtime("The assignment expression is not valid. The input to an assignment operator must be an object that is able to accept assignments, such as a variable or a property.", "InvalidLeftHandSide"),
        }
    }

    fn constrain(&mut self, r: &VarRef, f: impl FnOnce(&mut VarOpts)) {
        let s = match r.scope {
            Scoped::Global => self.global.clone(),
            Scoped::Script => self.script_scope(),
            _ => self.scope.clone(),
        };
        let mut t = s.vars.borrow_mut();
        if let Some(i) = t.slot(r.sym) {
            f(t.vars[i].opts.get_or_insert_with(Default::default));
        }
    }

    pub fn inc_dec(&mut self, target: &Expr, delta: i32, prefix: bool) -> R<Value> {
        if let ExprKind::Var(r) = &target.kind {
            if r.scope == Scoped::None {
                let mut t = self.scope.vars.borrow_mut();
                if let Some(i) = t.find(r.sym, &r.hint).filter(|i| t.vars[*i].opts.is_none()) {
                    if let Value::Int(n) = &mut t.vars[i].value {
                        if let Some(x) = n.checked_add(delta) {
                            let old = std::mem::replace(n, x);
                            return Ok(Value::Int(if prefix { x } else { old }));
                        }
                    }
                }
            }
        }
        let cur = match self.eval(target)? {
            Value::Null | Value::Empty => Value::Int(0),
            v => v,
        };
        if !cur.is_number() {
            return runtime(format!("The '{}' operator works only on numbers. The operand is a '{}'.", if delta > 0 { "++" } else { "--" }, cur.type_name()), "OperatorRequiresNumber");
        }
        let n = ops::arith(&cur, &Value::Int(delta), Arith::Add)?;
        self.assign_to(target, n.clone())?;
        Ok(if prefix { n } else { cur })
    }

    // ---- script blocks -----------------------------------------------------

    /// Runs a block in a child scope with positional arguments.
    pub fn call_block(&mut self, sb: &Rc<ScriptBlock>, args: &[Value]) -> R<Value> {
        let mut c = Collect::default();
        self.invoke_block(sb, args.iter().cloned().map(crate::binder::Arg::Pos).collect(), None, &mut c)?;
        Ok(Value::from_output(c.0))
    }

    /// Runs a block in the current scope with `$_` set.
    pub fn call_block_with(&mut self, sb: &Rc<ScriptBlock>, item: Option<Value>, args: &[Value]) -> R<Value> {
        let mut c = Collect::default();
        self.run_block_with(sb, item, args, &mut c)?;
        Ok(Value::from_output(c.0))
    }

    /// Like `call_block_with`, streaming the output.
    pub fn run_block_with(&mut self, sb: &Rc<ScriptBlock>, item: Option<Value>, args: &[Value], out: &mut dyn Sink) -> R<()> {
        self.enter()?;
        let home = self.home_of(sb);
        let old_scope = (!Rc::ptr_eq(&home, &self.scope) && !self.in_scope_of(&home)).then(|| std::mem::replace(&mut self.scope, home));
        let old_src = std::mem::replace(&mut self.src, sb.ast.src.clone());
        let old_span = self.span;
        let under = self.syms.under;
        let saved = item.map(|v| {
            let old = self.scope.get(under);
            self.scope.put(under, v);
            old
        });
        let saved_args = (!args.is_empty()).then(|| {
            let old = self.scope.get(self.syms.args);
            self.scope.put(self.syms.args, Value::array(args.to_vec()));
            old
        });
        let mut r = Ok(());
        if let Some(p) = &sb.ast.params {
            for (i, x) in p.params.iter().enumerate() {
                let v = match args.get(i) {
                    Some(v) => v.clone(),
                    None => match &x.default {
                        Some(d) => self.eval(d)?,
                        None => Value::Null,
                    },
                };
                self.scope.put(x.sym, v);
            }
        }
        for b in [&sb.ast.begin, &sb.ast.process, &sb.ast.end].into_iter().flatten() {
            r = self.exec_body(b, out, sb.ast.has_trap);
            if r.is_err() {
                break;
            }
        }
        if let Some(old) = saved {
            self.scope.put(under, old.unwrap_or(Value::Null));
        }
        if let Some(old) = saved_args {
            self.scope.put(self.syms.args, old.unwrap_or(Value::Null));
        }
        if let Some(s) = old_scope {
            self.scope = s;
        }
        self.src = old_src;
        self.span = old_span;
        self.depth -= 1;
        match r {
            Err(Flow::Return) => Ok(()),
            r => r,
        }
    }

    /// The innermost running scope of a module, or of the code outside of
    /// modules. Functions and blocks continue there when they are called from
    /// somewhere else, so they see the variables of their own callers.
    pub fn home(&self, m: Option<&Rc<Module>>) -> ScopeRef {
        let own = |s: &ScopeRef| match (s.owner(), m) {
            (None, None) => true,
            (Some(a), Some(b)) => Rc::ptr_eq(&a, b),
            _ => false,
        };
        if own(&self.scope) {
            return self.scope.clone();
        }
        match self.frames.iter().rev().find(|f| own(&f.scope)) {
            Some(f) => f.scope.clone(),
            None => m.map_or_else(|| self.global.clone(), |m| m.scope.clone()),
        }
    }

    /// Where a script block runs.
    pub fn home_of(&self, b: &ScriptBlock) -> ScopeRef {
        match (&*b.bound.borrow(), &*b.module.borrow()) {
            (Some(s), Some(m)) if Rc::ptr_eq(s, &m.scope) => self.home(Some(m)),
            (Some(s), _) => s.clone(),
            _ if self.state.modules_active > 0 && !b.free.get() => self.home(None),
            _ => self.scope.clone(),
        }
    }

    fn in_scope_of(&self, s: &ScopeRef) -> bool {
        let mut c = Some(&self.scope);
        while let Some(x) = c {
            if Rc::ptr_eq(x, s) {
                return true;
            }
            c = x.parent.as_ref();
        }
        false
    }

    pub fn enter(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return throw(
                "System.Management.Automation.ScriptCallDepthException",
                "The script failed due to call depth overflow.",
                "CallDepthOverflow",
                "InvalidOperation",
                Value::Int(MAX_DEPTH as i32),
            );
        }
        Ok(())
    }

    /// Text of a block with `$using:` variables captured by value.
    pub fn capture_using(&mut self, b: &BlockAst) -> R<PsHash> {
        let h = PsHash::table();
        let t = b.src.slice(b.span).to_string();
        let low = t.to_ascii_lowercase();
        let mut at = 0;
        while let Some(i) = low[at..].find("$using:") {
            let st = at + i + 7;
            let n: String = t[st..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if !n.is_empty() {
                let v = self.get_var(&n).unwrap_or(Value::Null);
                h.set_str(&n, v);
            }
            at = st;
        }
        Ok(h)
    }
}

fn innermost(e: &Expr) -> &ExprKind {
    match &e.kind {
        ExprKind::Cast(_, x) | ExprKind::Attributed(_, x) => innermost(x),
        k => k,
    }
}

pub fn blank_param(name: &str) -> crate::binder::ParamMeta {
    crate::binder::ParamMeta {
        name: name.into(),
        sym: 0,
        ty: Ty::Object,
        aliases: vec![],
        sets: vec![],
        mask: 0,
        validate: vec![],
        allow_null: false,
        allow_empty: false,
        allow_empty_collection: false,
        is_switch: false,
        ast: None,
        hidden: false,
        dynamic: false,
        help: None,
        completions: vec![],
        completer: None,
    }
}

pub fn is_exception(v: &Value) -> bool {
    match v {
        Value::Native(n) => n.downcast::<crate::error::Exception>().is_some(),
        Value::Obj(o) => o.class.as_ref().is_some_and(|c| c.derives_from("System.Exception")),
        _ => false,
    }
}

/// The expression a statement consists of, without redirections.
#[inline(always)]
pub fn single(s: &Stmt) -> Option<&Expr> {
    match &s.kind {
        StmtKind::Pipe(p) => match p.elems.as_slice() {
            [PipeElem::Expr(e, r)] if r.is_empty() => Some(e),
            _ => None,
        },
        _ => None,
    }
}

/// Whether an array takes the value without a conversion.
#[inline]
fn fits(elem: &Ty, v: &Value) -> bool {
    match (elem, v) {
        (_, Value::Empty) => false,
        (Ty::Object, _) | (Ty::Int, Value::Int(_)) | (Ty::Bool, Value::Bool(_)) | (Ty::Double, Value::Double(_)) | (Ty::String, Value::Str(_)) => true,
        _ => false,
    }
}

/// Whether a block handles its errors with `trap`.
#[inline]
pub(crate) fn has_trap(b: &Body) -> bool {
    b.iter().any(|s| matches!(s.kind, StmtKind::Trap { .. }))
}

/// Resolves `break`/`continue` for a loop. `Ok(true)` leaves the loop.
#[inline]
pub(crate) fn loop_flow(r: R<()>, label: &Option<Rc<str>>) -> R<bool> {
    let mine = |l: &Option<Rc<str>>| match (l, label) {
        (None, _) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    match r {
        Ok(()) => Ok(false),
        Err(Flow::Break(l)) if mine(&l) => Ok(true),
        Err(Flow::Continue(l)) if mine(&l) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Message of a parse error with the place in front.
fn located(e: &crate::parser::ParseError, src: &Source) -> String {
    let (line, col) = src.line_col(e.span.0);
    let t = src.line_text(line).trim_end();
    let n = ((e.span.1.max(e.span.0) - e.span.0) as usize).clamp(1, (t.len() + 2).saturating_sub(col).max(1));
    format!("At line:{line} char:{col}\r\n+ {t}\r\n+ {}{}\r\n{}", " ".repeat(col.saturating_sub(1)), "~".repeat(n), e.msg)
}

/// Parse error as an object of `[Parser]` and `ParseException.Errors`.
pub fn parse_error_object(e: &crate::parser::ParseError, src: &Rc<Source>) -> Value {
    obj(
        "System.Management.Automation.Language.ParseError",
        [("Extent", crate::astobj::extent(src, e.span)), ("ErrorId", Value::str(e.id)), ("Message", Value::str(&e.msg)), ("IncompleteInput", Value::Bool(e.incomplete))],
    )
}

fn parse_failure(e: &crate::parser::ParseError, msg: &str, src: &Rc<Source>) -> Flow {
    let mut x = crate::error::Exception::new("System.Management.Automation.ParseException", msg);
    x.props.push(("Errors".into(), Value::array(vec![parse_error_object(e, src)])));
    let mut r = ErrorRecord::from_exception(Value::native(x), e.id, "ParserError", Value::Null);
    r.parse = true;
    *r.pos.borrow_mut() = Some(Position { src: src.clone(), span: e.span });
    Flow::Throw(Rc::new(r))
}
