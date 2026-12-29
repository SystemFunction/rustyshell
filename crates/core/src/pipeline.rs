//! Pipelines. Each stage pushes its output straight into the next one, so
//! objects stream one at a time without threads or intermediate buffers.

use crate::ast::*;
use crate::binder::{self, Arg, Bound, CmdMeta, Common, Pref};
use crate::error::{throw, ErrorRecord};
use crate::interp::*;
use crate::native::NativeStage;
use crate::script::{ScriptBlock, SwitchParam};
use crate::types::Ty;
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Receives pipeline objects.
pub trait Sink {
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()>;
    /// Whether output ends up directly on the console.
    fn is_host(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct Collect(pub Vec<Value>);
impl Sink for Collect {
    #[inline]
    fn write(&mut self, _: &mut Shell, v: Value) -> R<()> {
        self.0.push(v);
        Ok(())
    }
}
pub struct NullSink;
impl Sink for NullSink {
    fn write(&mut self, _: &mut Shell, _: Value) -> R<()> {
        Ok(())
    }
}

/// Writes a value the way a statement does: collections unroll one level.
pub fn emit(sh: &mut Shell, v: Value, out: &mut dyn Sink) -> R<()> {
    match v {
        Value::Empty => Ok(()),
        Value::Array(a) => {
            // Take the elements when nobody else can see the array.
            let items = match Rc::try_unwrap(a) {
                Ok(a) => a.items.into_inner(),
                Err(a) => a.items.borrow().clone(),
            };
            for x in items {
                // Calls without a result leave nothing behind.
                if !matches!(x, Value::Empty) {
                    out.write(sh, x)?;
                }
            }
            Ok(())
        }
        v => match v.enumerate() {
            Some(items) => {
                for x in items {
                    out.write(sh, x)?;
                }
                Ok(())
            }
            None => out.write(sh, v),
        },
    }
}

/// Behaviour of a built-in command.
pub trait Cmdlet {
    fn begin(&mut self, _cx: &mut Cx) -> R<()> {
        Ok(())
    }
    /// Runs once per pipeline object, or once when there is no input.
    fn process(&mut self, _cx: &mut Cx) -> R<()> {
        Ok(())
    }
    fn end(&mut self, _cx: &mut Cx) -> R<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum CmdletEntry {
    /// Stateful cmdlet.
    New(fn() -> Box<dyn Cmdlet>),
    /// Stateless, called per input object.
    Proc(fn(&mut Cx) -> R<()>),
    /// Called once at the end with all input objects.
    All(fn(&mut Cx, Vec<Value>) -> R<()>),
}

struct ProcCmdlet(fn(&mut Cx) -> R<()>);
impl Cmdlet for ProcCmdlet {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        (self.0)(cx)
    }
}
struct AllCmdlet(fn(&mut Cx, Vec<Value>) -> R<()>, Vec<Value>);
impl Cmdlet for AllCmdlet {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if cx.piped {
            self.1.push(cx.input.clone());
        } else if let Some(v) = cx.args.get("InputObject") {
            self.1.push(v.clone());
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        (self.0)(cx, std::mem::take(&mut self.1))
    }
}

/// What a cmdlet sees while it runs.
pub struct Cx<'a> {
    pub sh: &'a mut Shell,
    pub args: &'a mut Bound,
    pub out: &'a mut dyn Sink,
    /// Current pipeline object; `$null` without pipeline input.
    pub input: Value,
    /// The command is fed by a pipeline.
    pub piped: bool,
}

impl Cx<'_> {
    pub fn write(&mut self, v: Value) -> R<()> {
        // "Nothing" never becomes an object of the pipeline.
        if let Value::Empty = v {
            return Ok(());
        }
        self.out.write(self.sh, v)
    }
    pub fn write_all(&mut self, v: impl IntoIterator<Item = Value>) -> R<()> {
        for x in v {
            self.out.write(self.sh, x)?;
        }
        Ok(())
    }
    /// Reports a non-terminating error.
    pub fn error(&mut self, e: ErrorRecord) -> R<()> {
        self.sh.write_error(Rc::new(e))
    }
    pub fn err(&mut self, ty: &str, msg: impl AsRef<str>, id: &str, cat: &str, target: Value) -> R<()> {
        self.error(ErrorRecord::new(ty, msg, id, cat, target))
    }
    /// Turns a failure into a non-terminating error and carries on.
    pub fn soften<T>(&mut self, r: R<T>) -> R<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(Flow::Throw(e)) if !e.fatal.get() => {
                self.sh.write_error(e)?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    pub fn str(&self, n: &str) -> Option<Rc<str>> {
        self.args.str(n)
    }
    pub fn switch(&self, n: &str) -> bool {
        self.args.switch(n)
    }
    pub fn int(&self, n: &str) -> Option<i64> {
        self.args.int(n)
    }
    /// `-WhatIf`/`-Confirm` gate. True when the action should run.
    pub fn should_process(&mut self, target: &str, action: &str) -> R<bool> {
        self.sh.should_process(target, action)
    }
    /// `-Path`/`-LiteralPath` values with a flag for literal ones.
    pub fn paths(&self) -> (Vec<Rc<str>>, bool) {
        if self.args.has("LiteralPath") {
            (self.args.strs("LiteralPath"), true)
        } else {
            (self.args.strs("Path"), false)
        }
    }
}

// ---- stages -----------------------------------------------------------------

pub struct FuncStage {
    block: Rc<ScriptBlock>,
    scope: ScopeRef,
    bound: Bound,
    frame: Option<Rc<Frame>>,
    inputs: Vec<Value>,
    name: Rc<str>,
    is_script: bool,
    /// `. script` runs in the caller's scope.
    dot: bool,
    func: Option<Rc<Function>>,
    piped: bool,
}

enum StageKind {
    Cmdlet(Box<dyn Cmdlet>, Bound),
    Func(Box<FuncStage>),
    Native(Box<NativeStage>),
}

pub struct Stage {
    kind: StageKind,
    begun: bool,
    ctx: Rc<CmdCtx>,
    scope: ScopeRef,
    src: Rc<Source>,
    streams: Rc<[Target; 7]>,
    merge: Option<Rc<RefCell<Vec<Value>>>>,
    file: Option<FileOut>,
    piped: bool,
    out_var: Option<Rc<PsArray>>,
    /// `-PipelineVariable`: symbol and the scope it is set in.
    pipe_var: Option<(u32, ScopeRef)>,
    /// The pipeline stopped feeding this stage.
    stopped: bool,
}

/// Target of `> file`.
pub enum FileOut {
    Null,
    File { path: String, fmt: Box<crate::format::Formatter>, buf: String, append: bool },
    Var(Rc<VarOut>),
}

/// Target of `> variable:name`. The variable changes with every value: nothing
/// is `$null`, one value stays as it is, more become an array.
pub struct VarOut {
    sym: u32,
    scope: ScopeRef,
    items: RefCell<Option<Rc<PsArray>>>,
}
impl VarOut {
    fn open(sh: &mut Shell, name: &str, append: bool) -> R<Rc<VarOut>> {
        let (name, scope) = match name.split_once(':') {
            Some((s, n)) if s.eq_ignore_ascii_case("global") => (n, sh.global.clone()),
            Some((s, n)) if s.eq_ignore_ascii_case("script") => (n, sh.script_scope()),
            Some((s, n)) if s.eq_ignore_ascii_case("local") => (n, sh.scope.clone()),
            _ => (name, sh.scope.clone()),
        };
        let sym = crate::sym::intern(name);
        let old = if append { sh.scope_lookup(sym) } else { None };
        let o = VarOut { sym, items: RefCell::new(None), scope: scope.clone() };
        match old {
            Some(v) if !v.is_null() => {
                let l = v.to_vec();
                if l.len() == 1 {
                    sh.assign(&scope, sym, v, name)?;
                } else {
                    *o.items.borrow_mut() = Some(Rc::new(PsArray::new(l)));
                    let a = o.items.borrow().clone().unwrap();
                    sh.assign(&scope, sym, Value::Array(a), name)?;
                }
            }
            _ => sh.assign(&scope, sym, Value::Null, name)?,
        }
        Ok(Rc::new(o))
    }
    fn put(&self, v: Value) {
        if let Some(a) = &*self.items.borrow() {
            a.items.borrow_mut().push(v);
            return;
        }
        let old = self.scope.get(self.sym).unwrap_or(Value::Null);
        if old.is_null() {
            self.scope.put(self.sym, v);
        } else {
            let a = Rc::new(PsArray::new(vec![old, v]));
            self.scope.put(self.sym, Value::Array(a.clone()));
            *self.items.borrow_mut() = Some(a);
        }
    }
}

/// The part behind `variable:` of a redirection target. Other drives without
/// files are an error.
fn variable_target<'a>(sh: &Shell, p: &'a str) -> R<Option<&'a str>> {
    let Some((d, rest)) = p.split_once(':') else { return Ok(None) };
    if d.len() < 2 || d.contains(['\\', '/']) {
        return Ok(None);
    }
    if d.eq_ignore_ascii_case("variable") {
        return Ok(Some(rest.trim_start_matches(['\\', '/'])));
    }
    match sh.locate_path(p) {
        Ok(l) if !l.is_fs() => throw(
            "System.Management.Automation.PSInvalidOperationException",
            "Cannot perform operation because operation \"ReportWrongProviderType\" is not valid. Remove operation \"ReportWrongProviderType\", or investigate why it is not valid.",
            "ReadWriteFileNotFileSystemProvider,Microsoft.PowerShell.Commands.OutFileCommand",
            "InvalidArgument",
            Value::Null,
        ),
        Ok(_) => Ok(None),
        Err(e) => Err(e),
    }
}

impl FileOut {
    pub fn open(sh: &mut Shell, target: &Value, append: bool) -> R<FileOut> {
        if target.is_null() {
            return Ok(FileOut::Null);
        }
        let p = target.to_str();
        if let Some(n) = variable_target(sh, &p)? {
            return Ok(FileOut::Var(VarOut::open(sh, n, append)?));
        }
        let path = sh.resolve_fs_path(&p);
        if p.eq_ignore_ascii_case("nul") {
            return Ok(FileOut::Null);
        }
        // Create the file up front so that errors surface before the command runs.
        let mut o = std::fs::OpenOptions::new();
        o.create(true).write(true);
        if append {
            o.append(true);
        } else {
            o.truncate(true);
        }
        crate::error::io(o.open(&path), &path)?;
        let width = sh.host.width();
        Ok(FileOut::File { path, fmt: Box::new(crate::format::Formatter::unbounded(width)), buf: String::new(), append })
    }
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        if let FileOut::Var(o) = self {
            if !matches!(v, Value::Empty) {
                o.put(v);
            }
            return Ok(());
        }
        if let FileOut::File { fmt, buf, path, .. } = self {
            if let Value::Str(s) = &v {
                if fmt.is_idle() {
                    buf.push_str(s);
                    buf.push_str("\r\n");
                    return Self::spill(buf, path);
                }
            }
            fmt.write(sh, &v, &mut |l: &str| {
                buf.push_str(&crate::host::style().plain(l));
                buf.push_str("\r\n");
            })?;
            Self::spill(buf, path)?;
        }
        Ok(())
    }
    fn spill(buf: &mut String, path: &str) -> R<()> {
        if buf.len() > 1 << 16 {
            Self::flush(buf, path)?;
        }
        Ok(())
    }
    fn flush(buf: &mut String, path: &str) -> R<()> {
        use std::io::Write;
        if !buf.is_empty() {
            let f = std::fs::OpenOptions::new().append(true).open(path);
            crate::error::io(f.and_then(|mut f| f.write_all(buf.as_bytes())), path)?;
            buf.clear();
        }
        Ok(())
    }
    fn finish(&mut self, sh: &mut Shell) -> R<()> {
        if let FileOut::File { fmt, buf, path, .. } = self {
            fmt.finish(sh, &mut |l: &str| {
                buf.push_str(&crate::host::style().plain(l));
                buf.push_str("\r\n");
            })?;
            Self::flush(buf, path)?;
        }
        Ok(())
    }
}

/// Output side of a running stage.
struct Next<'a> {
    rest: &'a mut [Stage],
    last: &'a mut dyn Sink,
    merge: Option<Rc<RefCell<Vec<Value>>>>,
    file: &'a mut Option<FileOut>,
    out_var: Option<&'a Rc<PsArray>>,
    pipe_var: Option<&'a (u32, ScopeRef)>,
}

impl Next<'_> {
    fn forward(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        if let Some(b) = self.out_var {
            b.items.borrow_mut().push(v.clone());
        }
        if let Some((n, s)) = self.pipe_var {
            s.put(*n, v.clone());
        }
        if let Some(f) = self.file {
            return f.write(sh, v);
        }
        match self.rest.split_first_mut() {
            Some((s, rest)) => s.feed(sh, v, rest, self.last),
            None => self.last.write(sh, v),
        }
    }
    fn drain(&mut self, sh: &mut Shell) -> R<()> {
        if let Some(m) = &self.merge {
            let items = std::mem::take(&mut *m.borrow_mut());
            for x in items {
                self.forward(sh, x)?;
            }
        }
        Ok(())
    }
}

impl Sink for Next<'_> {
    #[inline]
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        if self.merge.is_some() {
            self.drain(sh)?;
            if let Value::Empty = v {
                return Ok(());
            }
        }
        self.forward(sh, v)
    }
    fn is_host(&self) -> bool {
        self.file.is_none() && self.rest.is_empty() && self.last.is_host()
    }
}

enum Phase {
    Begin,
    Process(Value),
    End,
}

impl Stage {
    fn feed(&mut self, sh: &mut Shell, v: Value, rest: &mut [Stage], last: &mut dyn Sink) -> R<()> {
        if !self.begun {
            self.run(sh, Phase::Begin, rest, last)?;
        }
        if self.stopped {
            return Ok(());
        }
        self.run(sh, Phase::Process(v), rest, last)
    }

    fn run(&mut self, sh: &mut Shell, phase: Phase, rest: &mut [Stage], last: &mut dyn Sink) -> R<()> {
        // Every stage runs with the scope, position and streams of its caller.
        let scope = std::mem::replace(&mut sh.scope, self.scope.clone());
        let ctx = std::mem::replace(&mut sh.cmd, self.ctx.clone());
        let src = std::mem::replace(&mut sh.src, self.src.clone());
        let streams = std::mem::replace(&mut sh.streams, self.streams.clone());
        let span = std::mem::replace(&mut sh.span, self.ctx.span);
        let mut out = Next { rest, last, merge: self.merge.clone(), file: &mut self.file, out_var: self.out_var.as_ref(), pipe_var: self.pipe_var.as_ref() };
        let begin = matches!(phase, Phase::Begin);
        if begin {
            self.begun = true;
        }
        // Item commands hand the parameters of a provider over to it.
        let given = match &self.kind {
            StageKind::Cmdlet(_, b) => b.provider_args().map(|a| {
                let slot = sh.ext.get::<RefCell<binder::ProviderArgs>>("provider-args");
                let old = slot.replace(a);
                (slot, old)
            }),
            _ => None,
        };
        let r = match &mut self.kind {
            StageKind::Cmdlet(c, b) => match phase {
                Phase::Begin => c.begin(&mut Cx { sh, args: b, out: &mut out, input: Value::Null, piped: self.piped }),
                Phase::Process(v) => {
                    if self.piped {
                        match binder::bind_pipeline(sh, b, &v) {
                            Ok(true) => c.process(&mut Cx { sh, args: b, out: &mut out, input: v, piped: true }),
                            Ok(false) => sh.write_error(Rc::new(binder::input_error(&v))),
                            Err(Flow::Throw(e)) => sh.write_error(e),
                            Err(e) => Err(e),
                        }
                    } else {
                        c.process(&mut Cx { sh, args: b, out: &mut out, input: Value::Null, piped: false })
                    }
                }
                Phase::End => c.end(&mut Cx { sh, args: b, out: &mut out, input: Value::Null, piped: self.piped }),
            },
            StageKind::Func(f) => match phase {
                Phase::Begin => f.begin(sh, &mut out),
                Phase::Process(v) => f.process(sh, v, &mut out),
                Phase::End => f.end(sh, &mut out),
            },
            StageKind::Native(n) => match phase {
                Phase::Begin => n.begin(sh, &mut out),
                Phase::Process(v) => n.process(sh, v, &mut out),
                Phase::End => n.end(sh, &mut out),
            },
        };
        if let Some((slot, old)) = given {
            slot.replace(old);
        }
        let r = match r {
            Ok(()) => out.drain(sh),
            Err(Flow::Throw(e)) => {
                // Attach the failing command before the stack unwinds.
                let mut e = e;
                if e.pos.borrow().is_none() {
                    sh.locate(&e, self.ctx.span);
                    if !matches!(self.kind, StageKind::Func(_)) {
                        e.command.borrow_mut().get_or_insert(self.ctx.name.clone());
                        if e.activity.borrow().is_empty() {
                            *e.activity.borrow_mut() = self.ctx.name.clone();
                        }
                        e.how.set(e.how.get() | crate::error::WRAPPED);
                    }
                } else if matches!(self.kind, StageKind::Cmdlet(..)) {
                    e = e.leaving(&self.ctx.name, || crate::error::Position { src: self.src.clone(), span: self.ctx.span });
                }
                let _ = out.drain(sh);
                Shell::list_error(&self.ctx, &e);
                Err(Flow::Throw(e))
            }
            Err(e) => Err(e),
        };
        sh.scope = scope;
        sh.cmd = ctx;
        sh.src = src;
        sh.streams = streams;
        sh.span = span;
        r
    }
}

impl FuncStage {
    fn begin(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        sh.enter()?;
        let r = self.begin_inner(sh, out);
        sh.depth -= 1;
        r
    }

    fn begin_inner(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        let caller_src = sh.src.clone();
        let frame = Rc::new(Frame {
            name: self.name.clone(),
            src: caller_src,
            scope: self.scope.clone(),
            from: sh.scope.clone(),
            call_span: sh.cmd.span,
            bound: RefCell::new(None),
            func: self.func.clone(),
            input: RefCell::new(vec![]),
            cursor: RefCell::new(None),
            phase: Cell::new(5),
            is_script: self.is_script,
            common: self.bound.common.clone(),
            block: self.block.clone(),
            expecting_input: self.piped,
            ctx: sh.cmd.clone(),
        });
        self.frame = Some(frame);
        sh.scope = self.scope.clone();
        if !self.dot || !self.bound.rest.is_empty() {
            sh.scope.put(sh.syms.args, Value::array(std::mem::take(&mut self.bound.rest)));
        }
        let c = self.bound.common.clone();
        self.apply_common(sh, &c);
        let old = std::mem::replace(&mut sh.src, self.block.ast.src.clone());
        sh.frames.push(self.frame.clone().unwrap());
        let mut r = self.set_params(sh);
        if r.is_ok() {
            self.publish_bound();
        }
        if r.is_ok() && self.block.ast.late.get().is_some() {
            r = sh.late_error(&self.block.ast);
        }
        if r.is_ok() && (self.is_script || self.block.ast.types) {
            if let Some(b) = self.block.ast.end.as_ref().or(self.block.ast.begin.as_ref()) {
                let d = sh.declare_types(b);
                // In a plain block the definition itself reports the problem.
                if self.is_script {
                    r = d;
                }
            }
        }
        if r.is_ok() && sh.tracing {
            r = sh.debug_event(crate::interp::DebugEvent::Enter);
        }
        if r.is_ok() {
            if let Some(b) = &self.block.ast.begin {
                self.phase(0);
                r = sh.exec_body(b, out, self.block.ast.has_trap);
            }
        }
        sh.frames.pop();
        sh.src = old;
        self.finish_flow(sh, r)
    }

    fn finish_flow(&self, sh: &mut Shell, r: R<()>) -> R<()> {
        match r {
            Err(Flow::Return) => Ok(()),
            // `exit` in a script file ends that script only.
            Err(Flow::Exit(c)) if self.is_script => {
                sh.global.put(sh.syms.lastexit, Value::Int(c));
                sh.state.script_exit = Some(c);
                if c != 0 {
                    sh.mark_failed();
                }
                Err(Flow::StopPipeline(0))
            }
            Err(Flow::Throw(e)) => Err(Flow::Throw(self.leaving(e))),
            r => r,
        }
    }

    /// Errors that end an advanced function carry its name and its call.
    fn leaving(&self, e: Rc<ErrorRecord>) -> Rc<ErrorRecord> {
        let Some(f) = &self.frame else { return e };
        if e.leave.get() == Rc::as_ptr(f) as usize {
            e.leave.set(0);
        }
        if !self.bound.meta.advanced {
            return e;
        }
        e.leaving(&self.name, || crate::error::Position { src: f.src.clone(), span: f.call_span })
    }

    /// `-Verbose` and friends become preference variables in the function.
    fn apply_common(&self, sh: &mut Shell, c: &Common) {
        let pref = |p: Pref| crate::types::enum_value("System.Management.Automation.ActionPreference", &format!("{p:?}"));
        let s = &self.scope;
        if let Some(p) = c.error_action {
            s.put(sh.syms.eap, pref(p));
        }
        if let Some(p) = c.warning_action {
            s.put(sh.syms.warn, pref(p));
        }
        if let Some(p) = c.information_action {
            s.put(sh.syms.info, pref(p));
        }
        if let Some(p) = c.progress_action {
            s.put(sh.syms.progress, pref(p));
        }
        if let Some(v) = c.verbose {
            s.put(sh.syms.verbose, pref(if v { Pref::Continue } else { Pref::SilentlyContinue }));
        }
        if let Some(v) = c.debug {
            s.put(sh.syms.debug, pref(if v { Pref::Continue } else { Pref::SilentlyContinue }));
        }
        if let Some(v) = c.what_if {
            s.put(sh.syms.whatif, Value::Bool(v));
        }
        if let Some(v) = c.confirm {
            s.put(sh.syms.confirm, Value::str(if v { "Low" } else { "None" }));
        }
    }

    fn set_params(&mut self, sh: &mut Shell) -> R<()> {
        let meta = self.bound.meta.clone();
        for i in 0..meta.params.len() {
            self.set_param(sh, &meta, i, true)?;
        }
        Ok(())
    }

    fn set_param(&mut self, sh: &mut Shell, meta: &CmdMeta, i: usize, first: bool) -> R<()> {
        let p = &meta.params[i];
        let v = match &self.bound.vals[i] {
            Some(v) if p.is_switch => Value::native(SwitchParam(v.truthy())),
            Some(v) => v.clone(),
            None if !first => return Ok(()),
            None => {
                let ast = self.block.ast.clone();
                let d = p.ast.and_then(|k| ast.params.as_ref()?.params.get(k)?.default.as_ref());
                match d {
                    Some(e) => {
                        let v = sh.eval(e)?;
                        if matches!(p.ty, Ty::Object) {
                            if let Value::Empty = v { Value::Null } else { v }
                        } else {
                            sh.convert_assign(&v, &p.ty)?
                        }
                    }
                    None => match &p.ty {
                        Ty::String => Value::str(""),
                        t => t.default_value(),
                    },
                }
            }
        };
        let mut t = self.scope.vars.borrow_mut();
        let slot = match t.slot(p.sym) {
            Some(s) => {
                t.vars[s].value = v;
                s
            }
            None => t.push(p.sym, v),
        };
        if first && (!matches!(p.ty, Ty::Object) || !p.validate.is_empty()) {
            t.vars[slot].opts = Some(Box::new(VarOpts { ty: (!matches!(p.ty, Ty::Object)).then(|| p.ty.clone()), validate: p.validate.clone(), ..Default::default() }));
        }
        Ok(())
    }

    fn phase(&self, n: u8) {
        if let Some(f) = &self.frame {
            f.enter(n);
        }
    }
    fn publish_bound(&self) {
        if let Some(f) = &self.frame {
            *f.bound.borrow_mut() = Some(FrameBound { meta: self.bound.meta.clone(), vals: self.bound.vals.clone(), valid: self.bound.valid });
        }
    }

    /// Runs the `dynamicparam` block and returns the parameters it defines.
    fn dynamic_params(&mut self, sh: &mut Shell) -> R<Option<Value>> {
        let block = self.block.clone();
        let Some(d) = &block.ast.dynamic else { return Ok(None) };
        self.frame = Some(Rc::new(Frame {
            name: self.name.clone(),
            src: sh.src.clone(),
            scope: self.scope.clone(),
            from: sh.scope.clone(),
            call_span: sh.cmd.span,
            bound: RefCell::new(None),
            func: self.func.clone(),
            input: RefCell::new(vec![]),
            cursor: RefCell::new(None),
            phase: Cell::new(5),
            is_script: self.is_script,
            common: self.bound.common.clone(),
            block: self.block.clone(),
            expecting_input: self.piped,
            ctx: sh.cmd.clone(),
        }));
        let old = sh.scope.clone();
        let mut c = Collect::default();
        let r = self.within(sh, |me, sh| {
            me.set_params(sh)?;
            me.publish_bound();
            me.phase(4);
            match sh.exec_body(d, &mut c, false) {
                Ok(()) | Err(Flow::Return) => Ok(()),
                e => e,
            }
        });
        sh.scope = old;
        self.frame = None;
        r?;
        Ok(c.0.pop().filter(|v| matches!(v, Value::Hash(_))))
    }

    fn within<T>(&mut self, sh: &mut Shell, f: impl FnOnce(&mut Self, &mut Shell) -> R<T>) -> R<T> {
        sh.enter()?;
        sh.scope = self.scope.clone();
        let old = std::mem::replace(&mut sh.src, self.block.ast.src.clone());
        if let Some(fr) = &self.frame {
            sh.frames.push(fr.clone());
        }
        let r = f(self, sh);
        if self.frame.is_some() {
            sh.frames.pop();
        }
        sh.src = old;
        sh.depth -= 1;
        r
    }

    fn process(&mut self, sh: &mut Shell, v: Value, out: &mut dyn Sink) -> R<()> {
        let ast = self.block.ast.clone();
        let filter = self.block.filter;
        let body = if filter { ast.end.as_ref() } else { ast.process.as_ref() };
        let r = self.within(sh, |me, sh| {
            if me.piped {
                let takes = me.bound.meta.params.iter().any(|p| p.sets.iter().any(|s| s.by_value || s.by_name)) || !me.bound.delayed.is_empty();
                if takes {
                    match binder::bind_pipeline(sh, &mut me.bound, &v) {
                        Ok(true) => {}
                        Ok(false) => {
                            if me.bound.meta.advanced {
                                return sh.write_error(Rc::new(binder::input_error(&v)));
                            }
                        }
                        Err(Flow::Throw(e)) => return sh.write_error(e),
                        Err(e) => return Err(e),
                    }
                    let meta = me.bound.meta.clone();
                    for (i, p) in meta.params.iter().enumerate() {
                        if p.sets.iter().any(|s| s.by_value || s.by_name) && !me.bound.explicit[i] || me.bound.delayed.iter().any(|d| d.0 == i) {
                            if me.bound.vals[i].is_some() {
                                me.set_param(sh, &meta, i, false)?;
                            } else {
                                me.set_param(sh, &meta, i, true)?;
                            }
                        }
                    }
                    me.publish_bound();
                } else if me.bound.meta.advanced && !me.bound.meta.params.is_empty() && body.is_none() {
                    return sh.write_error(Rc::new(binder::input_error(&v)));
                }
            }
            let Some(b) = body else {
                me.inputs.push(v);
                return Ok(());
            };
            if me.piped {
                me.scope.put(sh.syms.under, v.clone());
                if let Some(f) = &me.frame {
                    *f.input.borrow_mut() = vec![v];
                    *f.cursor.borrow_mut() = None;
                }
            }
            me.phase(1);
            sh.exec_body(b, out, ast.has_trap)
        });
        self.finish_flow(sh, r)
    }

    fn end(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        let ast = self.block.ast.clone();
        let mut r = Ok(());
        if !self.block.filter {
            if let Some(b) = &ast.end {
                r = self.within(sh, |me, sh| {
                    if ast.process.is_none() {
                        if let Some(x) = me.inputs.last() {
                            if me.piped && me.bound.meta.params.is_empty() {
                                me.scope.put(sh.syms.under, x.clone());
                            }
                        }
                        if let Some(f) = &me.frame {
                            *f.input.borrow_mut() = std::mem::take(&mut me.inputs);
                            *f.cursor.borrow_mut() = None;
                        }
                    }
                    me.phase(2);
                    let r = sh.exec_body(b, out, ast.has_trap);
                    if sh.tracing && matches!(r, Ok(()) | Err(Flow::Return)) {
                        sh.debug_event(crate::interp::DebugEvent::Leave)?;
                    }
                    r
                });
            }
        }
        self.clean(sh);
        self.finish_flow(sh, r)
    }

    fn clean(&mut self, sh: &mut Shell) {
        let ast = self.block.ast.clone();
        if let Some(b) = &ast.clean {
            let r = self.within(sh, |me, sh| {
                me.phase(3);
                sh.exec_body(b, &mut NullSink, false)
            });
            if let Err(Flow::Throw(e)) = r {
                sh.report_error(&self.leaving(e));
            }
        }
    }
}

/// A pipeline that a script feeds step by step.
pub struct Stepper {
    block: Rc<ScriptBlock>,
    scope: ScopeRef,
    stages: Vec<Stage>,
    id: u64,
    stopped: bool,
}

impl Stepper {
    /// `None` unless the statement is a pipeline of commands.
    pub fn new(sh: &Shell, b: &Rc<ScriptBlock>, s: &Stmt) -> Option<Stepper> {
        match &s.kind {
            StmtKind::Pipe(p) if p.elems.iter().all(|e| matches!(e, PipeElem::Command(_))) => {}
            _ => return None,
        }
        Some(Stepper { block: b.clone(), scope: sh.home_of(b), stages: vec![], id: next_id(), stopped: false })
    }

    /// Runs `f` where the pipeline is at home.
    fn inside(&mut self, sh: &mut Shell, f: impl FnOnce(&mut Self, &mut Shell) -> R<()>) -> R<()> {
        let scope = std::mem::replace(&mut sh.scope, self.scope.clone());
        let src = std::mem::replace(&mut sh.src, self.block.ast.src.clone());
        sh.state.pipelines.push(self.id);
        let r = f(self, sh);
        sh.state.pipelines.pop();
        sh.src = src;
        sh.scope = scope;
        if r.is_err() {
            self.clean(sh);
        }
        r
    }

    pub fn begin(&mut self, sh: &mut Shell, expects: bool, out: &mut dyn Sink) -> R<()> {
        let block = self.block.clone();
        self.inside(sh, |me, sh| {
            if let Some(StmtKind::Pipe(p)) = block.ast.end.as_ref().and_then(|b| b.first()).map(|s| &s.kind) {
                for (i, e) in p.elems.iter().enumerate() {
                    if let PipeElem::Command(c) = e {
                        let st = sh.build_stage(c, i > 0 || expects)?;
                        me.stages.push(st);
                    }
                }
            }
            for i in 0..me.stages.len() {
                let (a, rest) = me.stages[i..].split_first_mut().unwrap();
                if !a.begun {
                    sh.stage_guard(a, Phase::Begin, rest, out, me.id)?;
                }
            }
            Ok(())
        })
    }

    pub fn process(&mut self, sh: &mut Shell, v: Option<Value>, out: &mut dyn Sink) -> R<()> {
        if self.stopped {
            return Ok(());
        }
        self.inside(sh, |me, sh| {
            if let Some((a, rest)) = me.stages.split_first_mut() {
                me.stopped = sh.stage_guard(a, Phase::Process(v.unwrap_or(Value::Null)), rest, out, me.id)?;
            }
            Ok(())
        })
    }

    pub fn end(&mut self, sh: &mut Shell, out: &mut dyn Sink) -> R<()> {
        self.inside(sh, |me, sh| sh.end_stages(&mut me.stages, me.stopped, out, me.id))?;
        self.stages.clear();
        Ok(())
    }

    pub fn clean(&mut self, sh: &mut Shell) {
        for mut s in std::mem::take(&mut self.stages) {
            match &mut s.kind {
                StageKind::Func(f) => f.clean(sh),
                StageKind::Native(n) => n.abandon(true),
                _ => {}
            }
        }
    }
}

/// Whether `$?` is true after an expression. Parentheses around a command and
/// assignments pass on how the command went.
fn settles(e: &Expr) -> bool {
    let stmt = |s: &Stmt| match &s.kind {
        StmtKind::Pipe(p) => matches!(p.elems.as_slice(), [PipeElem::Expr(e, r)] if r.is_empty() && settles(e)),
        _ => false,
    };
    match &e.kind {
        ExprKind::Paren(s) => stmt(s),
        ExprKind::Assign { value, .. } => stmt(value),
        ExprKind::SubExpr(b) | ExprKind::ArrayExpr(b) => b.last().is_none_or(stmt),
        _ => true,
    }
}

/// A resolved command.
#[derive(Clone)]
pub enum CommandRef {
    Cmdlet(Rc<CmdMeta>, CmdletEntry),
    Function(Rc<Function>),
    Script(Rc<str>),
    App(Rc<str>),
}

impl Shell {
    /// The running command failed.
    pub fn mark_failed(&mut self) {
        self.last_ok = false;
        self.state.failures += 1;
        self.cmd.failed.set(true);
    }

    pub fn exec_pipeline(&mut self, p: &Pipeline, out: &mut dyn Sink) -> R<()> {
        if let [PipeElem::Expr(e, r)] = p.elems.as_slice() {
            if r.is_empty() {
                // Assignments and bare increments produce no output.
                let v = match &e.kind {
                    ExprKind::Assign { target, op, value } => {
                        self.run_assign(target, *op, value)?;
                        None
                    }
                    ExprKind::IncDec { target, delta, prefix } => {
                        self.run_step(target, *delta, *prefix)?;
                        None
                    }
                    _ => Some(self.eval(e)?),
                };
                if settles(e) {
                    self.last_ok = true;
                }
                return match v {
                    Some(v) => emit(self, v, out),
                    None => Ok(()),
                };
            }
        }
        self.state.stage_failed = false;
        let r = self.run_pipeline(p, out);
        self.last_ok = r.is_ok() && !std::mem::take(&mut self.state.stage_failed);
        r
    }

    fn run_pipeline(&mut self, p: &Pipeline, out: &mut dyn Sink) -> R<()> {
        let mut first: Option<Value> = None;
        let mut span: Option<(i32, i32)> = None;
        let mut stages: Vec<Stage> = Vec::with_capacity(p.elems.len());
        let mut expr_redirs: Option<&Vec<Redir>> = None;
        let mut i = 0;
        while i < p.elems.len() {
            match &p.elems[i] {
                PipeElem::Expr(e, redirs) => {
                    if i > 0 {
                        return throw(
                            "System.Management.Automation.ParseException",
                            "Expressions are only allowed as the first element of a pipeline.",
                            "ExpressionsMustBeFirstInPipeline",
                            "ParserError",
                            Value::Null,
                        );
                    }
                    if !redirs.is_empty() {
                        expr_redirs = Some(redirs);
                    }
                    if redirs.is_empty() && p.elems.len() > 1 {
                        match self.eval_or_range(e)? {
                            Ok(v) => first = Some(v),
                            Err(r) => span = Some(r),
                        }
                    } else {
                        first = Some(self.eval_redirected(e, redirs)?);
                    }
                }
                PipeElem::Command(c) => {
                    let st = self.build_stage(c, i > 0)?;
                    // Adjacent programs are joined by an OS pipe.
                    if let StageKind::Native(n) = &st.kind {
                        if let Some(Stage { kind: StageKind::Native(prev), file: None, merge: None, .. }) = stages.last_mut() {
                            if prev.can_chain(n) {
                                let Stage { kind: StageKind::Native(n), file, merge, streams, .. } = st else { unreachable!() };
                                prev.chain(*n);
                                let l = stages.last_mut().unwrap();
                                l.file = file;
                                l.merge = merge;
                                l.streams = streams;
                                i += 1;
                                continue;
                            }
                        }
                    }
                    stages.push(st);
                }
            }
            i += 1;
        }
        let mut file = None;
        if let Some(r) = expr_redirs {
            for x in r {
                if let (0 | 1, RedirTo::File { target, append }) = (x.from, &x.to) {
                    if file.is_some() {
                        continue;
                    }
                    let t = self.eval(target)?;
                    file = Some(FileOut::open(self, &t, *append)?);
                }
            }
        }
        if let Some(mut f) = file {
            struct S<'a>(&'a mut FileOut);
            impl Sink for S<'_> {
                fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
                    self.0.write(sh, v)
                }
            }
            emit(self, first.unwrap_or(Value::Empty), &mut S(&mut f))?;
            return f.finish(self);
        }
        self.drive_from(first, span, stages, out)
    }

    fn eval_redirected(&mut self, e: &Expr, redirs: &[Redir]) -> R<Value> {
        if redirs.iter().all(|r| r.from == 1) {
            return self.eval(e);
        }
        let (streams, merge, _) = self.redirect(redirs, true)?;
        let old = std::mem::replace(&mut self.streams, streams);
        let r = self.eval(e);
        self.streams = old;
        let v = r?;
        Ok(match merge {
            Some(m) if !m.borrow().is_empty() => {
                let mut items = v.to_vec();
                let mut all = std::mem::take(&mut *m.borrow_mut());
                all.append(&mut items);
                Value::array(all)
            }
            _ => v,
        })
    }

    /// Runs prepared stages, feeding them `first` if there is any input.
    fn drive(&mut self, first: Option<Value>, stages: Vec<Stage>, out: &mut dyn Sink) -> R<()> {
        self.drive_from(first, None, stages, out)
    }

    /// `span` feeds an integer range instead of `first`.
    fn drive_from(&mut self, first: Option<Value>, span: Option<(i32, i32)>, mut stages: Vec<Stage>, out: &mut dyn Sink) -> R<()> {
        let id = next_id();
        self.state.pipelines.push(id);
        let mut r = self.drive_inner(first, span, &mut stages, out);
        self.state.pipelines.pop();
        if let Err(Flow::StopPipeline(x)) = &r {
            if *x == id || *x == 0 {
                r = Ok(());
            }
        }
        self.state.stage_failed = stages.iter().any(|s| s.ctx.failed.get());
        for s in &mut stages {
            if let Some((n, s)) = s.pipe_var.take() {
                s.vars.borrow_mut().remove(n);
            }
            if let StageKind::Native(n) = &mut s.kind {
                n.abandon(r.is_err());
            }
        }
        r
    }

    /// Puts the list for `-OutVariable` and its relatives into the variable;
    /// `+name` goes on with the list that is there.
    fn open_list(&mut self, n: &str) -> R<Rc<PsArray>> {
        let (n, append) = match n.strip_prefix('+') {
            Some(n) => (n, true),
            None => (n, false),
        };
        let (scope, n) = match n.split_once(':') {
            Some((s, n)) if s.eq_ignore_ascii_case("global") => (self.global.clone(), n),
            Some((s, n)) if s.eq_ignore_ascii_case("script") => (self.script_scope(), n),
            Some((s, n)) if s.eq_ignore_ascii_case("local") => (self.scope.clone(), n),
            _ => (self.scope.clone(), n),
        };
        let sym = crate::sym::intern(n);
        let old = if append { scope.get(sym).or_else(|| self.get_var(n)) } else { None };
        let list = match old {
            Some(Value::Array(a)) if a.kind == ArrKind::ArrayList => a,
            v => Rc::new(PsArray { kind: ArrKind::ArrayList, elem: Ty::Object, items: RefCell::new(v.map(|v| v.to_vec()).unwrap_or_default()) }),
        };
        self.assign(&scope, sym, Value::Array(list.clone()), n)?;
        Ok(list)
    }

    /// Adds an error to the lists of the running command and those around it.
    fn list_error(ctx: &CmdCtx, e: &Rc<ErrorRecord>) {
        let mut l = ctx.lists.as_ref();
        while let Some(x) = l {
            if let Some(a) = &x.error {
                let mut a = a.items.borrow_mut();
                // The same record passes several commands on its way out.
                let known = a.iter().rev().take(4).any(|v| v.as_native::<ErrorRecord>().is_some_and(|x| x.serial == e.serial));
                if !known {
                    a.push(Value::Native(NativeRef::new((**e).clone())));
                }
            }
            l = x.up.as_ref();
        }
    }

    fn list_record(&self, of: fn(&Lists) -> &Option<Rc<PsArray>>, make: impl Fn() -> Value) {
        let mut l = self.cmd.lists.as_ref();
        while let Some(x) = l {
            if let Some(a) = of(x) {
                a.items.borrow_mut().push(make());
            }
            l = x.up.as_ref();
        }
    }

    fn drive_inner(&mut self, first: Option<Value>, span: Option<(i32, i32)>, stages: &mut [Stage], out: &mut dyn Sink) -> R<()> {
        let id = *self.state.pipelines.last().unwrap();
        for i in 0..stages.len() {
            let (a, rest) = stages[i..].split_first_mut().unwrap();
            if !a.begun {
                self.stage_guard(a, Phase::Begin, rest, out, id)?;
            }
        }
        let Some((s0, rest)) = stages.split_first_mut() else {
            return emit(self, first.unwrap_or(Value::Empty), out);
        };
        let mut stop = false;
        if let Some((a, b)) = span {
            let step = if a <= b { 1 } else { -1 };
            let mut i = a;
            loop {
                self.check_interrupt()?;
                if self.stage_guard(s0, Phase::Process(Value::Int(i)), rest, out, id)? {
                    stop = true;
                    break;
                }
                if i == b {
                    break;
                }
                i += step;
            }
        }
        match first {
            None if span.is_some() => {}
            Some(v) => {
                let items = match v {
                    Value::Array(a) => match Rc::try_unwrap(a) {
                        Ok(a) => a.items.into_inner(),
                        Err(a) => a.items.borrow().clone(),
                    },
                    v => v.enumerate().unwrap_or_else(|| vec![v]),
                };
                for x in items {
                    if let Value::Empty = x {
                        continue;
                    }
                    self.check_interrupt()?;
                    if self.stage_guard(s0, Phase::Process(x), rest, out, id)? {
                        stop = true;
                        break;
                    }
                }
            }
            None => stop = self.stage_guard(s0, Phase::Process(Value::Null), rest, out, id)?,
        }
        self.end_stages(stages, stop, out, id)
    }

    fn end_stages(&mut self, stages: &mut [Stage], stop: bool, out: &mut dyn Sink, id: u64) -> R<()> {
        // After an early stop only the stages behind the stopping one finish.
        let from = if stop { stages.iter().position(|s| !s.stopped).unwrap_or(stages.len()) } else { 0 };
        for s in &mut stages[..from] {
            if let StageKind::Func(f) = &mut s.kind {
                f.clean(self);
            }
        }
        let mut i = from;
        while i < stages.len() {
            let (a, rest) = stages[i..].split_first_mut().unwrap();
            let stopped = self.stage_guard(a, Phase::End, rest, out, id)?;
            if a.file.is_some() {
                let mut f = a.file.take().unwrap();
                f.finish(self)?;
            }
            if stopped {
                let n = stages.iter().skip(i).position(|s| !s.stopped).map_or(stages.len(), |n| n + i);
                i = n.max(i + 1);
                continue;
            }
            i += 1;
        }
        Ok(())
    }

    /// Runs one phase. `Ok(true)` when a downstream stage stopped the pipeline.
    fn stage_guard(&mut self, s: &mut Stage, ph: Phase, rest: &mut [Stage], out: &mut dyn Sink, id: u64) -> R<bool> {
        match s.run(self, ph, rest, out) {
            Ok(()) => Ok(false),
            Err(Flow::StopPipeline(x)) if x == id => {
                // Everything up to the stage that asked for the stop is done.
                let at = self.state.stop_depth.take();
                s.stopped = true;
                let mut n = rest.len();
                if let Some(name) = at {
                    if let Some(k) = rest.iter().position(|r| Rc::ptr_eq(&r.ctx, &name)) {
                        n = k;
                    } else if Rc::ptr_eq(&s.ctx, &name) {
                        s.stopped = false;
                        n = 0;
                    }
                }
                for r in &mut rest[..n] {
                    r.stopped = true;
                }
                Ok(true)
            }
            Err(Flow::StopPipeline(0)) => {
                s.stopped = true;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// Ends the current pipeline early; its remaining stages still finish.
    pub fn stop_upstream(&mut self) -> Flow {
        self.state.stop_depth = Some(self.cmd.clone());
        Flow::StopPipeline(self.state.pipelines.last().copied().unwrap_or(0))
    }

    // ---- redirection -------------------------------------------------------

    #[allow(clippy::type_complexity)]
    fn redirect(&mut self, redirs: &[Redir], expr: bool) -> R<(Rc<[Target; 7]>, Option<Rc<RefCell<Vec<Value>>>>, Option<FileOut>)> {
        if redirs.is_empty() {
            return Ok((self.streams.clone(), None, None));
        }
        let mut s = (*self.streams).clone();
        let mut merge = None;
        let mut file = None;
        let mut main = false;
        for r in redirs {
            match &r.to {
                RedirTo::Stream(1) => {
                    let m = merge.get_or_insert_with(|| Rc::new(RefCell::new(Vec::new()))).clone();
                    for i in 2..7 {
                        if r.from == 0 || r.from == i as u8 {
                            s[i] = Target::Merge(m.clone());
                        }
                    }
                }
                RedirTo::Stream(_) => {}
                RedirTo::File { target, append } => {
                    // The first target of the success stream stays.
                    let taken = main;
                    main |= r.from <= 1;
                    if expr && r.from == 1 {
                        continue;
                    }
                    if r.from == 0 && !taken {
                        // One target for everything keeps the order.
                        if !expr {
                            let t = self.eval(target)?;
                            file = Some(FileOut::open(self, &t, *append)?);
                        }
                        let m = merge.get_or_insert_with(|| Rc::new(RefCell::new(Vec::new()))).clone();
                        for x in &mut s[2..7] {
                            *x = Target::Merge(m.clone());
                        }
                        continue;
                    }
                    let t = self.eval(target)?;
                    if r.from <= 1 && !taken {
                        file = Some(FileOut::open(self, &t, *append)?);
                    }
                    if r.from != 1 {
                        let tgt = if t.is_null() {
                            Target::Null
                        } else if let Some(n) = variable_target(self, &t.to_str())? {
                            let o = VarOut::open(self, n, *append)?;
                            Target::Call(Rc::new(move |_, v| o.put(v)))
                        } else {
                            let p = t.to_str();
                            let path = self.resolve_fs_path(&p);
                            let f = std::fs::OpenOptions::new().create(true).write(true).append(true).open(&path);
                            let f = crate::error::io(f, &path)?;
                            if !append {
                                let _ = f.set_len(0);
                            }
                            Target::File(Rc::new(RefCell::new(f)))
                        };
                        for i in 2..7 {
                            if r.from == 0 || r.from == i as u8 {
                                s[i] = tgt.clone();
                            }
                        }
                    }
                }
            }
        }
        Ok((Rc::new(s), merge, file))
    }

    // ---- building stages ---------------------------------------------------

    /// Evaluates command arguments into binder input. Native programs get
    /// the raw source text of numbers.
    pub fn eval_args(&mut self, args: &[CmdArg], native: bool) -> R<Vec<Arg>> {
        let mut v = Vec::with_capacity(args.len());
        for a in args {
            match a {
                CmdArg::Param { name, value, .. } => {
                    let value = match value {
                        Some(e) => Some(self.eval(e)?),
                        None => None,
                    };
                    v.push(Arg::Named { name: name.clone(), value });
                }
                CmdArg::Value { expr, .. } if expr.span.1 - expr.span.0 == 2 && matches!(&expr.kind, ExprKind::Const(Value::Str(s)) if &**s == "--") => v.push(Arg::Named { name: "-".into(), value: None }),
                CmdArg::Value { expr, raw } => match (native, raw) {
                    (true, Some(r)) => v.push(Arg::Pos(Value::Str(r.clone()))),
                    (_, Some(r)) if !r.bytes().all(|c| c.is_ascii_digit()) => {
                        let x = self.eval(expr)?;
                        v.push(Arg::Num(x, r.clone()));
                    }
                    _ => {
                        let x = self.eval(expr)?;
                        v.push(Arg::Pos(if let Value::Empty = x { Value::Null } else { x }));
                    }
                },
                CmdArg::Splat(r) => {
                    let x = match r.scope {
                        Scoped::None => self.get_var(&r.name),
                        Scoped::Using => self.state.using_vars.as_ref().and_then(|u| u.get_str(&r.name)).or_else(|| self.get_var(&r.name)),
                        _ => self.script_scope().get(r.sym).or_else(|| self.global.get(r.sym)),
                    };
                    match x {
                        Some(Value::Hash(h)) => {
                            for (k, x) in h.entries() {
                                // Parameters written out win over splatted ones.
                                let k = k.to_str();
                                if args.iter().any(|a| matches!(a, CmdArg::Param { name, .. } if eq_ci(name, &k))) {
                                    continue;
                                }
                                v.push(Arg::Named { name: k, value: Some(x) });
                            }
                        }
                        Some(x) => {
                            // `@args` keeps `-Name value` pairs intact.
                            let items = x.to_vec();
                            let named = r.name.eq_ignore_ascii_case("args");
                            for x in items {
                                match &x {
                                    Value::Str(s) if named && s.len() > 1 && s.starts_with('-') && s.as_bytes()[1].is_ascii_alphabetic() => {
                                        let n = s[1..].trim_end_matches(':');
                                        v.push(Arg::Named { name: n.into(), value: None });
                                    }
                                    _ => v.push(Arg::Pos(x)),
                                }
                            }
                        }
                        None => {}
                    }
                }
                CmdArg::Verbatim(t) => v.push(Arg::Named { name: "--%".into(), value: Some(Value::Str(t.clone())) }),
            }
        }
        Ok(v)
    }

    fn build_stage(&mut self, c: &Command, piped: bool) -> R<Stage> {
        let mut dot = c.invoke == Invoke::Dot;
        let mut scope_override = None;
        let mut target = match (&c.lname, c.invoke) {
            (Some(n), Invoke::Name) => match self.resolve_cached(n) {
                Ok(c) => Ok(c),
                Err(e) => {
                    // The lookup used the lower-case name; report it as written.
                    let e = match (&e, &c.target.kind) {
                        (Flow::Throw(r), ExprKind::Const(Value::Str(s))) if &*r.id == "CommandNotFoundException" && **s != **n => match self.not_found::<()>(s) {
                            Err(e) => e,
                            Ok(()) => e,
                        },
                        _ => e,
                    };
                    // Only the name is marked, not its arguments.
                    if let Flow::Throw(r) = &e {
                        self.locate(r, c.target.span);
                    }
                    return Err(e);
                }
            },
            _ => match self.eval(&c.target)? {
                Value::Block(b) => Err(b),
                // `& $module { ... }` runs inside the module.
                Value::Native(n) if n.downcast::<crate::members::ModuleObj>().is_some() => {
                    let m = n.downcast::<crate::members::ModuleObj>().unwrap().0.clone();
                    let mut args = self.eval_args(&c.args, false)?;
                    if args.is_empty() {
                        return self.not_found("");
                    }
                    let Arg::Pos(Value::Block(b)) = args.remove(0) else { return self.not_found(&m.name) };
                    scope_override = Some(self.home(Some(&m)));
                    return self.func_stage(c, b, "".into(), args, piped, false, None, scope_override, false);
                }
                // A command object is that command, whatever has its name by now.
                Value::Native(n) if n.downcast::<crate::provider::CmdInfo>().is_some() => Ok(n.downcast::<crate::provider::CmdInfo>().unwrap().cmd.clone()),
                Value::Obj(o) if o.note("ScriptBlock").is_some() && o.note("Name").is_some() => match o.note("ScriptBlock") {
                    Some(Value::Block(b)) => Err(b),
                    _ => {
                        let n = o.note("Name").unwrap().to_str();
                        Ok(self.resolve_command(&n)?)
                    }
                },
                Value::Obj(o) if o.note("Name").is_some() => {
                    let n = o.note("Source").filter(|_| o.note("CommandType").is_some_and(|t| &*t.to_str() == "Application")).or_else(|| o.note("Name")).unwrap().to_str();
                    Ok(self.resolve_command(&n)?)
                }
                v if v.is_null() => {
                    return throw(
                        "System.Management.Automation.RuntimeException",
                        "The expression after '&' in a pipeline element produced an object that was not valid. It must result in a command name, a script block, or a CommandInfo object.",
                        "BadExpression",
                        "InvalidOperation",
                        Value::Null,
                    )
                }
                v => {
                    let n = self.to_str(&v)?;
                    Ok(self.resolve_command(&n)?)
                }
            },
        };
        if c.invoke == Invoke::Call {
            dot = false;
        }
        // Bare names of functions resolve to their block.
        let (func, name) = match &target {
            Ok(CommandRef::Function(f)) => (Some(f.clone()), f.name.clone()),
            Ok(CommandRef::Cmdlet(m, _)) => (None, m.name.clone()),
            Ok(CommandRef::Script(p) | CommandRef::App(p)) => (None, p.clone()),
            Err(_) => (None, "<ScriptBlock>".into()),
        };
        if let Some(f) = &func {
            target = Err(f.block.clone());
        }
        if self.tracing {
            let written = c.lname.clone().unwrap_or_else(|| name.clone());
            self.debug_event(crate::interp::DebugEvent::Command(&written, &name))?;
        }
        match target {
            Ok(CommandRef::Cmdlet(meta, entry)) => {
                let args = self.eval_args(&c.args, false)?;
                let (streams, merge, file) = self.redirect(&c.redirs, false)?;
                let up = self.cmd.lists.clone();
                let ctx0 = std::mem::replace(&mut self.cmd, Rc::new(CmdCtx { name: name.clone(), common: binder::no_common(), span: c.span, lists: up, failed: Cell::new(false) }));
                let r = binder::bind(self, &meta, args, piped).and_then(|mut b| binder::finish(self, &mut b, piped).map(|_| b));
                let b = match r {
                    Ok(b) => b,
                    Err(e) => {
                        if let Flow::Throw(r) = &e {
                            let span = self.arg_span(r, c);
                            self.blame(r, &name, span);
                        }
                        self.cmd = ctx0;
                        return Err(e);
                    }
                };
                self.cmd = ctx0;
                let imp: Box<dyn Cmdlet> = match entry {
                    CmdletEntry::New(f) => f(),
                    CmdletEntry::Proc(f) => Box::new(ProcCmdlet(f)),
                    CmdletEntry::All(f) => Box::new(AllCmdlet(f, vec![])),
                };
                let common = b.common.clone();
                self.stage(StageKind::Cmdlet(imp, b), name, common, c.span, streams, merge, file, piped)
            }
            Ok(CommandRef::App(path)) => {
                let args = self.eval_args(&c.args, true)?;
                let (streams, merge, file) = self.redirect(&c.redirs, false)?;
                let n = NativeStage::new(path, args, piped, merge.is_some(), &streams);
                let base: Rc<str> = std::path::Path::new(&*name).file_name().map_or(name.clone(), |f| f.to_string_lossy().into());
                self.stage(StageKind::Native(Box::new(n)), base, binder::no_common(), c.span, streams, merge, file, piped)
            }
            Ok(CommandRef::Script(path)) => {
                let text = self.load_script(&path)?;
                let b = self.parse(&text, Some(path.clone()))?;
                self.check_requires(&b)?;
                let args = self.eval_args(&c.args, false)?;
                let sb = ScriptBlock::new(b);
                let n: Rc<str> = std::path::Path::new(&*path).file_name().map_or(path.clone(), |f| f.to_string_lossy().into());
                self.func_stage(c, sb, n, args, piped, dot, None, scope_override, true)
            }
            Ok(CommandRef::Function(_)) => unreachable!(),
            Err(b) => {
                let args = self.eval_args(&c.args, false)?;
                self.func_stage(c, b, name, args, piped, dot, func, scope_override, false)
            }
        }
    }

    /// The argument a binding error is about, or the whole command.
    fn arg_span(&self, r: &ErrorRecord, c: &Command) -> Span {
        let n = self.state.bind_at as usize;
        if n >= c.args.len() || r.id.starts_with("PositionalParameterNotFound") || !r.exception.type_name().contains("ParameterBinding") || c.args.iter().take(n + 1).any(|a| matches!(a, CmdArg::Splat(_))) {
            return c.span;
        }
        match &c.args[n] {
            CmdArg::Param { value: Some(e), span, .. } if r.id.starts_with("NamedParameterNotFound") => (span.0, e.span.1),
            CmdArg::Param { value: Some(e), .. } => e.span,
            CmdArg::Param { span, .. } => *span,
            CmdArg::Value { expr, .. } => expr.span,
            _ => c.span,
        }
    }

    /// Names the command in a record raised while binding it.
    fn blame(&self, r: &ErrorRecord, name: &Rc<str>, span: Span) {
        self.locate(r, span);
        r.command.borrow_mut().get_or_insert(name.clone());
        if r.activity.borrow().is_empty() {
            *r.activity.borrow_mut() = name.clone();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage(&mut self, kind: StageKind, name: Rc<str>, common: Rc<Common>, span: Span, streams: Rc<[Target; 7]>, merge: Option<Rc<RefCell<Vec<Value>>>>, file: Option<FileOut>, piped: bool) -> R<Stage> {
        let mut lists = self.cmd.lists.clone();
        let mut out_var = None;
        if common.error_var.is_some() || common.out_var.is_some() || common.warning_var.is_some() || common.information_var.is_some() {
            let mut open = |n: &Option<Rc<str>>| n.as_ref().map(|n| self.open_list(n)).transpose();
            out_var = open(&common.out_var)?;
            lists = Some(Rc::new(Lists { error: open(&common.error_var)?, warning: open(&common.warning_var)?, info: open(&common.information_var)?, up: lists }));
        }
        Ok(Stage {
            kind,
            begun: false,
            out_var,
            pipe_var: common.pipeline_var.as_ref().map(|n| (crate::sym::intern(n), self.scope.clone())),
            ctx: Rc::new(CmdCtx { name, common, span, lists, failed: Cell::new(false) }),
            scope: self.scope.clone(),
            src: self.src.clone(),
            streams,
            merge,
            file,
            piped,
            stopped: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn func_stage(&mut self, c: &Command, b: Rc<ScriptBlock>, name: Rc<str>, args: Vec<Arg>, piped: bool, dot: bool, func: Option<Rc<Function>>, scope: Option<ScopeRef>, script: bool) -> R<Stage> {
        let (streams, merge, file) = self.redirect(&c.redirs, false)?;
        let f = self.make_func(b, name.clone(), args, piped, dot, func, scope, script).inspect_err(|e| {
            if let Flow::Throw(r) = e {
                let span = self.arg_span(r, c);
                self.blame(r, &name, span);
            }
        });
        let f = f?;
        let common = f.bound.common.clone();
        self.stage(StageKind::Func(Box::new(f)), name, common, c.span, streams, merge, file, piped)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_func(&mut self, b: Rc<ScriptBlock>, name: Rc<str>, args: Vec<Arg>, piped: bool, dot: bool, func: Option<Rc<Function>>, scope: Option<ScopeRef>, script: bool) -> R<FuncStage> {
        let mut meta = self.block_meta(&name, &b.ast)?;
        if b.ast.dynamic.is_some() {
            // The block sees what is bound so far, then everything is bound
            // again with the parameters it adds.
            let known = binder::known_args(&meta, &args);
            let first = binder::bind(self, &meta, known, piped).unwrap_or_else(|_| Bound::empty(meta.clone()));
            let parent = scope.clone().unwrap_or_else(|| self.home_of(&b));
            let sc = Scope::new(ScopeKind::Function, Some(parent));
            let mut f = FuncStage { block: b.clone(), scope: sc, bound: first, frame: None, inputs: vec![], name: name.clone(), is_script: script, dot, func: func.clone(), piped };
            if let Some(Value::Hash(h)) = f.dynamic_params(self)? {
                let mut m = (*meta).clone();
                m.advanced = true;
                for (k, d) in h.entries() {
                    binder::dynamic_param(self, &mut m, &k.to_str(), &d)?;
                }
                meta = Rc::new(m);
            }
        }
        let mut bound = binder::bind(self, &meta, args, piped)?;
        if !meta.params.is_empty() {
            binder::finish(self, &mut bound, piped)?;
        }
        let parent = scope.unwrap_or_else(|| if script { self.scope.clone() } else { self.home_of(&b) });
        let sc = if dot { parent } else { Scope::new(if script { ScopeKind::Script } else { ScopeKind::Function }, Some(parent)) };
        Ok(FuncStage { block: b, scope: sc, bound, frame: None, inputs: vec![], name, is_script: script, dot, func, piped })
    }

    /// Runs a script block as a command: child scope, bound parameters.
    pub fn invoke_block(&mut self, sb: &Rc<ScriptBlock>, args: Vec<Arg>, input: Option<Vec<Value>>, out: &mut dyn Sink) -> R<()> {
        self.invoke_block_ex(sb, args, input, false, out)
    }

    pub fn invoke_block_ex(&mut self, sb: &Rc<ScriptBlock>, args: Vec<Arg>, input: Option<Vec<Value>>, dot: bool, out: &mut dyn Sink) -> R<()> {
        let f = self.make_func(sb.clone(), "<ScriptBlock>".into(), args, input.is_some(), dot, None, None, false)?;
        let common = f.bound.common.clone();
        let streams = self.streams.clone();
        let span = self.cmd.span;
        let st = self.stage(StageKind::Func(Box::new(f)), "<ScriptBlock>".into(), common, span, streams, None, None, input.is_some())?;
        self.drive(input.map(Value::array), vec![st], out)
    }

    /// Calls a command by name with already evaluated arguments.
    pub fn invoke_command(&mut self, name: &str, args: Vec<Arg>, input: Option<Vec<Value>>, out: &mut dyn Sink) -> R<()> {
        let st = match self.resolve_command(name)? {
            CommandRef::Cmdlet(meta, entry) => {
                let mut b = binder::bind(self, &meta, args, input.is_some())?;
                binder::finish(self, &mut b, input.is_some())?;
                let imp: Box<dyn Cmdlet> = match entry {
                    CmdletEntry::New(f) => f(),
                    CmdletEntry::Proc(f) => Box::new(ProcCmdlet(f)),
                    CmdletEntry::All(f) => Box::new(AllCmdlet(f, vec![])),
                };
                let common = b.common.clone();
                let (span, streams) = (self.cmd.span, self.streams.clone());
                self.stage(StageKind::Cmdlet(imp, b), meta.name.clone(), common, span, streams, None, None, input.is_some())?
            }
            CommandRef::Function(f) => {
                let fs = self.make_func(f.block.clone(), f.name.clone(), args, input.is_some(), false, Some(f.clone()), None, false)?;
                let common = fs.bound.common.clone();
                let (span, streams) = (self.cmd.span, self.streams.clone());
                self.stage(StageKind::Func(Box::new(fs)), f.name.clone(), common, span, streams, None, None, input.is_some())?
            }
            CommandRef::Script(p) => {
                let text = self.load_script(&p)?;
                let b = self.parse(&text, Some(p.clone()))?;
                self.check_requires(&b)?;
                let fs = self.make_func(ScriptBlock::new(b), p.clone(), args, input.is_some(), false, None, None, true)?;
                let common = fs.bound.common.clone();
                let (span, streams) = (self.cmd.span, self.streams.clone());
                self.stage(StageKind::Func(Box::new(fs)), p, common, span, streams, None, None, input.is_some())?
            }
            CommandRef::App(p) => {
                let streams = self.streams.clone();
                let n = NativeStage::new(p.clone(), args, input.is_some(), false, &streams);
                let span = self.cmd.span;
                self.stage(StageKind::Native(Box::new(n)), p, binder::no_common(), span, streams, None, None, input.is_some())?
            }
        };
        self.drive(input.map(Value::array), vec![st], out)
    }

    /// Convenience wrapper returning the collected output.
    pub fn call_command(&mut self, name: &str, named: &[(&str, Value)], input: Option<Vec<Value>>) -> R<Vec<Value>> {
        let mut c = Collect::default();
        let args = named.iter().map(|(k, v)| Arg::Named { name: Rc::from(*k), value: Some(v.clone()) }).collect();
        self.invoke_command(name, args, input, &mut c)?;
        Ok(c.0)
    }

    /// Text of a script file that the execution policy allows.
    pub fn load_script(&mut self, path: &str) -> R<String> {
        if let Some(f) = self.ext.script_gate.clone() {
            f(self, path)?;
        }
        crate::error::io(read_script(path), path)
    }

    /// Runs a script file as `& file args` or dot-sourced.
    pub fn run_file(&mut self, path: &str, args: Vec<Arg>, dot: bool, out: &mut dyn Sink) -> R<()> {
        let text = self.load_script(path)?;
        let b = self.parse(&text, Some(path.into()))?;
        self.check_requires(&b)?;
        let name: Rc<str> = std::path::Path::new(path).file_name().map_or(path.into(), |f| f.to_string_lossy().into());
        let f = self.make_func(ScriptBlock::new(b), name.clone(), args, false, dot, None, None, true)?;
        let common = f.bound.common.clone();
        let streams = self.streams.clone();
        let st = self.stage(StageKind::Func(Box::new(f)), name, common, (0, 0), streams, None, None, false)?;
        self.drive(None, vec![st], out)
    }

    fn check_requires(&mut self, b: &BlockAst) -> R<()> {
        for r in &b.requires {
            let w: Vec<&str> = r.split_whitespace().collect();
            let mut i = 0;
            while i < w.len() {
                match w[i].to_ascii_lowercase().as_str() {
                    "-version" => {
                        let v = w.get(i + 1).copied().unwrap_or("1").trim_matches(['"', '\'']);
                        let major: u32 = v.split('.').next().and_then(|x| x.parse().ok()).unwrap_or(0);
                        if major > crate::PS_VERSION.0 {
                            return throw("System.Management.Automation.ScriptRequiresException", format!("The script cannot be run because it contained a \"#requires\" statement for PowerShell {v}, which this shell does not provide."), "ScriptRequiresUnmatchedPSVersion", "ResourceUnavailable", Value::Null);
                        }
                        i += 1;
                    }
                    "-runasadministrator" if !crate::state::is_admin() => {
                        return throw(
                            "System.Management.Automation.ScriptRequiresException",
                            "The script cannot be run because it contains a \"#requires\" statement for running as Administrator. The current session is not running as Administrator.",
                            "ScriptRequiresElevation",
                            "PermissionDenied",
                            Value::Null,
                        )
                    }
                    "-modules" => {
                        while let Some(m) = w.get(i + 1).filter(|m| !m.starts_with('-')) {
                            for m in m.split(',').filter(|m| !m.is_empty()) {
                                let m = m.trim_matches(['"', '\'']);
                                if !m.starts_with('@') && !m.contains('=') && !m.contains('}') {
                                    self.import_module_value(&Value::str(m))?;
                                }
                            }
                            i += 1;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        Ok(())
    }

    // ---- command lookup ----------------------------------------------------

    pub fn find_function(&self, name: &str) -> Option<Rc<Function>> {
        let k = name.to_ascii_lowercase();
        let mut s = Some(&self.scope);
        while let Some(c) = s {
            if let Some(f) = c.funcs.borrow().as_ref().and_then(|f| f.get(&*k).cloned()) {
                return Some(f);
            }
            s = c.parent.as_ref();
        }
        self.global.funcs.borrow().as_ref().and_then(|f| f.get(&*k).cloned())
    }
    pub fn find_alias(&self, name: &str) -> Option<Alias> {
        let k = name.to_ascii_lowercase();
        let mut s = Some(&self.scope);
        while let Some(c) = s {
            if let Some(f) = c.aliases.borrow().as_ref().and_then(|f| f.get(&*k).cloned()) {
                return Some(f);
            }
            s = c.parent.as_ref();
        }
        self.global.aliases.borrow().as_ref().and_then(|f| f.get(&*k).cloned())
    }
    pub fn set_alias(&mut self, name: &str, target: &str) {
        let s = self.scope.clone();
        self.set_alias_in(&s, Alias { name: name.into(), target: target.into(), readonly: false, constant: false, description: "".into(), module: "".into() });
    }
    pub fn set_alias_in(&mut self, scope: &ScopeRef, a: Alias) {
        scope.aliases.borrow_mut().get_or_insert_with(Default::default).insert(a.name.to_ascii_lowercase().into(), a);
        self.state.command_epoch += 1;
    }

    fn resolve_cached(&mut self, lname: &Rc<str>) -> R<CommandRef> {
        // Functions are looked up through scopes; everything else is stable
        // until an alias, module or PATH change bumps the epoch.
        if let Some(f) = self.find_function(lname) {
            if self.find_alias(lname).is_none() {
                return Ok(CommandRef::Function(f));
            }
        }
        if let Some((e, c)) = self.state.command_cache.get(lname) {
            if *e == self.state.command_epoch {
                return Ok(c.clone());
            }
        }
        let c = self.resolve_command(lname)?;
        if !matches!(c, CommandRef::Function(_) | CommandRef::Script(_)) {
            let e = self.state.command_epoch;
            self.state.command_cache.insert(lname.clone(), (e, c.clone()));
        }
        Ok(c)
    }

    pub fn try_resolve(&mut self, name: &str) -> R<Option<CommandRef>> {
        let mut n: Rc<str> = name.into();
        for _ in 0..16 {
            match self.find_alias(&n) {
                Some(a) if !a.target.eq_ignore_ascii_case(&n) => n = a.target,
                _ => break,
            }
        }
        if let Some(f) = self.find_function(&n) {
            return Ok(Some(CommandRef::Function(f)));
        }
        let l = n.to_ascii_lowercase();
        if let Some(c) = self.builtin(&l) {
            return Ok(Some(c));
        }
        // Module\Command
        if let Some((m, c)) = n.split_once('\\') {
            if !m.trim_matches('.').is_empty() && !m.contains([':', '/']) {
                if let Some(md) = self.modules.iter().rev().find(|x| x.name.eq_ignore_ascii_case(m)).cloned() {
                    if let Some((_, f)) = md.functions.borrow().iter().find(|(n, _)| n.eq_ignore_ascii_case(c)) {
                        return Ok(Some(CommandRef::Function(f.clone())));
                    }
                }
                let lc = c.to_ascii_lowercase();
                if let Some(meta) = binder::cmdlet_meta(&lc) {
                    if meta.module.eq_ignore_ascii_case(m) {
                        return Ok(self.builtin(&lc));
                    }
                }
            }
        }
        if let Some(p) = self.find_external(&n) {
            return Ok(Some(p));
        }
        if let Some(f) = self.ext.autoload.clone() {
            if f(self, &n)? {
                let c = n.split_once('\\').map_or(&*n, |x| x.1);
                if let Some(f) = self.find_function(c) {
                    return Ok(Some(CommandRef::Function(f)));
                }
                if let Some(a) = self.find_alias(c) {
                    return self.try_resolve(&a.target);
                }
            }
        }
        // `ChildItem` finds Get-ChildItem.
        if !l.contains('-') && !l.contains(['\\', '/', '.', ':']) {
            if let Some(c) = self.builtin(&format!("get-{l}")) {
                return Ok(Some(c));
            }
        }
        Ok(None)
    }

    pub fn builtin(&self, lname: &str) -> Option<CommandRef> {
        let e = *self.cmdlets.get(lname)?;
        Some(CommandRef::Cmdlet(binder::cmdlet_meta(lname)?, e))
    }

    pub fn resolve_command(&mut self, name: &str) -> R<CommandRef> {
        match self.try_resolve(name)? {
            Some(c) => Ok(c),
            None => self.not_found(name),
        }
    }

    fn not_found<T>(&mut self, name: &str) -> R<T> {
        // A known command without a native implementation gets a clear message.
        if let Some(m) = binder::cmdlet_meta(&name.to_ascii_lowercase()) {
            return throw(
                "System.PlatformNotSupportedException",
                format!("'{}' is a PowerShell command that this shell does not implement.", m.name),
                "CommandNotImplemented",
                "NotImplemented",
                Value::str(name),
            );
        }
        throw(
            "System.Management.Automation.CommandNotFoundException",
            format!(
                "The term '{name}' is not recognized as a name of a cmdlet, function, script file, or executable program.\nCheck the spelling of the name, or if a path was included, verify that the path is correct and try again."
            ),
            "CommandNotFoundException",
            "ObjectNotFound",
            Value::str(name),
        )
    }

    // ---- streams -----------------------------------------------------------

    pub fn remember_error(&mut self, e: &Rc<ErrorRecord>) {
        let max = 256;
        let mut v = self.errors.items.borrow_mut();
        // The same record can pass several handlers on its way out.
        if let Some(Value::Native(n)) = v.first() {
            if let Some(x) = n.downcast::<ErrorRecord>() {
                if x.serial == e.serial {
                    return;
                }
            }
        }
        v.insert(0, Value::Native(NativeRef::new((**e).clone())));
        v.truncate(max);
        Self::list_error(&self.cmd, e);
    }

    /// Records and prints an error.
    pub fn report_error(&mut self, e: &Rc<ErrorRecord>) {
        self.remember_error(e);
        self.mark_failed();
        self.display_error(e);
    }

    pub fn display_error(&mut self, e: &Rc<ErrorRecord>) {
        match &self.streams[2].clone() {
            Target::Host => {
                let t = crate::format::error_view(self, e);
                self.host.write_error(&t);
            }
            Target::Null => {}
            Target::Merge(m) => m.borrow_mut().push(Value::Native(NativeRef::new((**e).clone()))),
            Target::Call(f) => f(2, Value::Native(NativeRef::new((**e).clone()))),
            Target::File(f) => {
                use std::io::Write;
                let t = crate::format::error_view(self, e);
                let _ = writeln!(f.borrow_mut(), "{}\r", crate::host::style().plain(&t));
            }
        }
    }

    /// Non-terminating error, subject to `-ErrorAction`.
    pub fn write_error(&mut self, e: Rc<ErrorRecord>) -> R<()> {
        if e.fatal.get() {
            return Err(Flow::Throw(e));
        }
        let c = self.cmd.clone();
        // Records of other sessions have an empty name and stay as they are.
        if e.command.borrow().as_ref().is_none_or(|n| !n.is_empty()) {
            self.locate(&e, c.span);
            e.command.borrow_mut().get_or_insert(c.name.clone());
            if e.activity.borrow().is_empty() {
                *e.activity.borrow_mut() = c.name.clone();
            }
        }
        let act = c.common.error_action.unwrap_or_else(|| self.pref(self.syms.eap));
        match act {
            Pref::Stop => {
                e.harden(crate::error::STOPPED);
                Err(Flow::Throw(e))
            }
            Pref::SilentlyContinue => {
                self.remember_error(&e);
                self.mark_failed();
                Ok(())
            }
            Pref::Ignore => {
                self.mark_failed();
                Ok(())
            }
            Pref::Inquire => {
                self.report_error(&e);
                match self.host.choice("Confirm", &e.message(), &["&Yes", "Yes to &All", "&Halt Command"], 0) {
                    2 => {
                        e.harden(crate::error::STOPPED);
                        Err(Flow::Throw(e))
                    }
                    _ => Ok(()),
                }
            }
            _ => {
                self.report_error(&e);
                Ok(())
            }
        }
    }

    /// Writes to one of the message streams (3 warning .. 6 information).
    pub fn write_stream(&mut self, n: usize, msg: &str, rec: Value) -> R<()> {
        let c = self.cmd.common.clone();
        let on = |b: Option<bool>| b.map(|b| if b { Pref::Continue } else { Pref::SilentlyContinue });
        let (act, sym) = match n {
            3 => (c.warning_action, self.syms.warn),
            4 => (on(c.verbose), self.syms.verbose),
            5 => (on(c.debug), self.syms.debug),
            _ => (c.information_action, self.syms.info),
        };
        match n {
            3 => self.list_record(|l| &l.warning, || rec.clone()),
            6 => self.list_record(|l| &l.info, || rec.clone()),
            _ => {}
        }
        let act = act.unwrap_or_else(|| self.pref(sym));
        match act {
            // Redirected information is delivered even when it is not shown.
            Pref::SilentlyContinue if n == 6 && !matches!(self.streams[6], Target::Host) => {}
            Pref::SilentlyContinue | Pref::Ignore => return Ok(()),
            _ => {}
        }
        match &self.streams[n].clone() {
            Target::Host => self.host.write_message(n, msg),
            Target::Null => {}
            Target::Merge(m) => {
                if n < 6 {
                    // Shown with the prefix of its stream later on.
                    if let Value::Obj(o) = &rec {
                        o.members.borrow_mut().set("WriteStream".into(), Member::Note(Value::Bool(true)));
                    }
                }
                m.borrow_mut().push(rec)
            }
            Target::Call(f) => f(n as u8, rec),
            Target::File(f) => {
                use std::io::Write;
                let _ = writeln!(f.borrow_mut(), "{msg}\r");
            }
        }
        if act == Pref::Stop {
            let what = ["", "", "", "Warning", "Verbose", "Debug", "Information"][n];
            let r = throw::<()>(
                "System.Management.Automation.ActionPreferenceStopException",
                format!("The running command stopped because the preference variable \"{what}Preference\" or common parameter is set to Stop: {msg}"),
                "ActionPreferenceStop",
                "OperationStopped",
                Value::Null,
            );
            if let Err(Flow::Throw(e)) = &r {
                e.harden(crate::error::STOPPED);
            }
            return r;
        }
        Ok(())
    }
    /// `Write-Host`: shown even when the information stream is silent.
    pub fn write_host_text(&mut self, ansi: &str, plain: &str) -> R<()> {
        let c = self.cmd.common.clone();
        let rec = |plain: &str| {
            obj("System.Management.Automation.InformationRecord", [
                ("MessageData", Value::str(plain)),
                ("Source", Value::str("Write-Host")),
                ("TimeGenerated", Value::Date(crate::datetime::DateTime::now())),
                ("Tags", Value::strings(["PSHOST"])),
                ("ToString", Value::str(plain)),
            ])
        };
        self.list_record(|l| &l.info, || rec(plain));
        if matches!(c.information_action, Some(Pref::SilentlyContinue | Pref::Ignore)) {
            return Ok(());
        }
        match &self.streams[6].clone() {
            Target::Host => self.host.write(ansi),
            Target::Null => {}
            Target::Merge(m) => m.borrow_mut().push(rec(plain)),
            Target::Call(f) => f(6, rec(plain)),
            Target::File(f) => {
                use std::io::Write;
                let _ = write!(f.borrow_mut(), "{plain}\r\n");
            }
        }
        Ok(())
    }
    pub fn warn(&mut self, msg: &str) -> R<()> {
        self.write_stream(3, msg, message_record("Warning", msg))
    }
    pub fn verbose(&mut self, msg: &str) -> R<()> {
        self.write_stream(4, msg, message_record("Verbose", msg))
    }
    pub fn debug(&mut self, msg: &str) -> R<()> {
        self.write_stream(5, msg, message_record("Debug", msg))
    }

    /// `-WhatIf` or `$WhatIfPreference` is on.
    pub fn what_if(&self) -> bool {
        self.cmd.common.what_if.unwrap_or_else(|| self.scope_lookup(self.syms.whatif).is_some_and(|v| v.truthy()))
    }
    pub fn should_process(&mut self, target: &str, action: &str) -> R<bool> {
        let c = self.cmd.common.clone();
        if self.what_if() {
            let m = format!("What if: Performing the operation \"{action}\" on target \"{target}\".");
            self.host.write_line(&m);
            return Ok(false);
        }
        let confirm = match c.confirm {
            Some(b) => b,
            None => {
                // `$ConfirmPreference` against the impact of the command.
                let level = self.scope_lookup(self.syms.confirm).map_or(3, |v| match &*v.to_str().to_ascii_lowercase() {
                    "none" => 9,
                    "low" => 1,
                    "medium" => 2,
                    _ => 3,
                });
                let impact = match &*self.cmd.name.to_ascii_lowercase() {
                    "clear-recyclebin" => 3,
                    "new-psdrive" | "new-alias" | "new-temporaryfile" | "new-variable" | "update-typedata" | "update-formatdata" | "new-modulemanifest" | "foreach-object" | "receive-pssession" => 1,
                    _ => 2,
                };
                impact >= level
            }
        };
        if confirm && !self.state.confirm_all.get() {
            let m = format!("Performing the operation \"{action}\" on target \"{target}\".");
            // Nobody can answer: failing is safer than acting unasked.
            if self.host.noninteractive || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return throw("System.Management.Automation.PSInvalidOperationException", "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.", "InvalidOperation", "InvalidOperation", Value::Null);
            }
            return Ok(match self.host.choice("Confirm\nAre you sure you want to perform this action?", &m, &["&Yes", "Yes to &All", "&No", "No to A&ll"], 0) {
                0 => true,
                1 => {
                    self.state.confirm_all.set(true);
                    true
                }
                2 => false,
                _ => return Err(self.stop_upstream()),
            });
        }
        if c.verbose == Some(true) || self.pref_on(self.syms.verbose) {
            self.verbose(&format!("Performing the operation \"{action}\" on target \"{target}\"."))?;
        }
        Ok(true)
    }
    fn pref_on(&self, sym: u32) -> bool {
        self.scope_lookup(sym).and_then(|v| Pref::parse(&v)).is_some_and(|p| p == Pref::Continue)
    }
}

/// Reads a script, honouring UTF-8 and UTF-16 byte order marks.
pub fn read_script(path: &str) -> std::io::Result<String> {
    Ok(crate::encoding::decode_auto(&std::fs::read(path)?))
}

thread_local! {
    static SERIAL: Cell<u64> = const { Cell::new(0) };
}
/// Identity of an error record, preserved by clones.
pub fn next_serial() -> u64 {
    SERIAL.with(|s| {
        s.set(s.get() + 1);
        s.get()
    })
}

/// Record of a warning, verbose or debug message.
pub fn message_record(kind: &str, msg: &str) -> Value {
    obj(&format!("System.Management.Automation.{kind}Record"), [("Message", Value::str(msg)), ("ToString", Value::str(msg))])
}
