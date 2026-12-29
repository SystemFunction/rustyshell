//! Loops as a flat list of simple steps.
//!
//! A loop that has gone round a few times is translated once: calculations,
//! comparisons, assignments, `if` and inner loops become steps that work on
//! the variables directly. A step that meets something unusual changes
//! nothing; the interpreter then runs the whole statement or condition and the
//! list goes on behind it. Statements that are no candidates at all are run by
//! the interpreter from the start.

use crate::ast::*;
use crate::interp::{has_trap, loop_flow, single, Shell, Var, VarTable};
use crate::pipeline::{NullSink, Sink};
use crate::quick::{self, Content, Limits, Slot, Q};
use crate::value::*;
use std::cell::OnceCell;
use std::rc::Rc;

/// Rounds before a loop is translated.
pub const WARM: u32 = 8;

/// Room for intermediate results of one statement.
const REGS: usize = 8;

/// The translation of a loop, kept with its syntax tree.
#[derive(Default)]
pub struct Plan(OnceCell<Option<Box<Code>>>);

/// Why a list of steps ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Done,
    /// `break` out of the loop around the list.
    Break,
    /// The debugger or an event wants to see every statement: go on with the
    /// interpreter at the start of the next round.
    Watch,
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum Arg {
    Int(i32),
    Const(Q<'static>),
    Var(*const VarRef),
    /// `$i + 1` or `$i - 1`
    Near { var: *const VarRef, by: i32, minus: bool },
    Reg(u8),
}

impl Arg {
    fn of(q: Q<'static>) -> Arg {
        match q {
            Q::Int(n) => Arg::Int(n),
            q => Arg::Const(q),
        }
    }
    fn fixed(self) -> Option<Q<'static>> {
        match self {
            Arg::Int(n) => Some(Q::Int(n)),
            Arg::Const(q) => Some(q),
            _ => None,
        }
    }
}

// Pointers lead into the syntax tree that owns the list. It does not change
// after parsing and lives as long as the loop runs.
#[derive(Clone, Copy)]
#[repr(u8)]
enum Op {
    Bin { op: BinOp, dst: u8, a: Arg, b: Arg },
    BinSet { op: BinOp, var: *const VarRef, a: Arg, b: Arg },
    Set { var: *const VarRef, a: Arg },
    /// `$x = $a[$i]`
    SetIndex { var: *const VarRef, o: Arg, i: Arg },
    Step { var: *const VarRef, delta: i32 },
    /// Changes an element or a property.
    Put { target: *const Expr, op: Option<BinOp>, a: Arg },
    PutItem { target: *const Expr, o: Arg, i: Arg, op: Option<BinOp>, a: Arg },
    PutMember { target: *const Expr, o: Arg, name: *const Rc<str>, op: Option<BinOp>, a: Arg },
    /// `[int]$x`
    Cast { dst: u8, ty: *const TypeName, a: Arg },
    Index { dst: u8, o: Arg, i: Arg },
    Member { dst: u8, o: Arg, name: *const Rc<str> },
    /// Any other expression that `quick` knows.
    Quick { dst: u8, e: *const Expr },
    /// Makes a value of its own from several operands and assigns it.
    Make { how: Make, var: *const VarRef, from: u32, n: u8 },
    /// `[void]$b.Append($x)`
    Append { o: Arg, a: Arg },
    /// Jumps if the comparison gives `when`.
    Test { sign: Sign, k: CmpKind, cs: bool, when: bool, a: Arg, b: Arg, to: u32 },
    Branch { a: Arg, when: bool, to: u32 },
    Jump(u32),
    /// Back to the start of a loop.
    Round { to: u32, top: bool },
    /// The interpreter runs a statement.
    Slow { s: *const Stmt, quiet: bool, at: u32 },
    /// The interpreter runs a `try` from one of its statements on.
    Try { s: *const Stmt, from: u32, at: u32 },
    /// The interpreter decides a condition.
    SlowTest { s: *const Stmt, when: bool, to: u32, at: u32 },
    End(Exit),
}

#[derive(Clone, Copy)]
enum Make {
    /// `1, 2, $x`
    List,
    /// `'{0} {1}' -f $x, $y`; the text comes first.
    Format,
    /// `$a[$i..$j]`
    Slice,
}

/// The comparisons of two numbers for which the outcome of a test makes it
/// jump: bit 0 if the left one is smaller, bit 1 if they are equal, bit 2 if
/// it is larger.
#[derive(Clone, Copy)]
struct Sign(u8);

impl Sign {
    fn new(k: CmpKind, when: bool) -> Sign {
        let n = match k {
            CmpKind::Lt => 1,
            CmpKind::Eq => 2,
            CmpKind::Le => 3,
            CmpKind::Gt => 4,
            CmpKind::Ne => 5,
            _ => 6,
        };
        Sign(if when { n } else { n ^ 7 })
    }
    #[inline(always)]
    fn jumps<T: PartialOrd>(self, x: T, y: T) -> bool {
        self.0 >> (1 + (x > y) as u8 - (x < y) as u8) & 1 != 0
    }
}

/// What a `foreach` still has to go through.
pub struct Each<'a> {
    pub var: &'a VarRef,
    pub rest: Rest,
}

pub enum Rest {
    List(std::vec::IntoIter<Value>),
    Up(std::ops::RangeInclusive<i32>),
    Down(std::iter::Rev<std::ops::RangeInclusive<i32>>),
}

impl Iterator for Rest {
    type Item = Value;
    #[inline]
    fn next(&mut self) -> Option<Value> {
        match self {
            Rest::List(v) => v.next(),
            Rest::Up(r) => r.next().map(Value::Int),
            Rest::Down(r) => r.next().map(Value::Int),
        }
    }
}

/// A loop inside the list, for `break` and `continue` that come out of
/// statements run by the interpreter.
struct Loop {
    label: Option<Rc<str>>,
    brk: u32,
    cont: u32,
    outer: u32,
}

/// Where a step of the interpreter belongs: the loop around it, and the
/// compound statement that fails as a whole with it.
#[derive(Clone, Copy)]
struct Place {
    lp: u32,
    owner: Option<(Span, u32)>,
}

const NONE: u32 = u32::MAX;

pub struct Code {
    ops: Vec<Op>,
    /// For every step the one that takes over after a miss.
    slow: Vec<u32>,
    loops: Vec<Loop>,
    places: Vec<Place>,
    args: Vec<Arg>,
    /// Constants that the translation calculated.
    _texts: Vec<Rc<Value>>,
}

struct Pending {
    from: usize,
    to: usize,
    op: Op,
    resume: u32,
}

#[derive(Default)]
struct Maker {
    ops: Vec<Op>,
    /// Targets of jumps; steps name them by number until the end.
    labels: Vec<u32>,
    pending: Vec<Pending>,
    loops: Vec<Loop>,
    places: Vec<Place>,
    args: Vec<Arg>,
    texts: Vec<Rc<Value>>,
    regs: u8,
    fast: usize,
    /// Blocks with `trap` are left to the interpreter.
    traps: bool,
}

impl Maker {
    fn label(&mut self) -> u32 {
        self.labels.push(NONE);
        self.labels.len() as u32 - 1
    }
    fn here(&mut self, l: u32) {
        self.labels[l as usize] = self.ops.len() as u32;
    }
    fn place(&mut self, p: Place) -> u32 {
        self.places.push(p);
        self.places.len() as u32 - 1
    }
    fn reg(&mut self) -> Option<u8> {
        if self.regs as usize == REGS {
            return None;
        }
        self.regs += 1;
        Some(self.regs - 1)
    }

    /// Calculates with constants right away.
    fn fold(&mut self, op: BinOp, a: Arg, b: Arg) -> Option<Arg> {
        let (a, b) = (a.fixed()?, b.fixed()?);
        if let (BinOp::Add, Q::Ref(Value::Str(s))) = (op, a) {
            let v = Rc::new(quick::join(s, b)?);
            // SAFETY: the list of steps keeps the value.
            let q = Q::Ref(unsafe { &*Rc::as_ptr(&v) });
            self.texts.push(v);
            return Some(Arg::Const(q));
        }
        quick::binary(op, a, b).and_then(Q::scalar).map(Arg::of)
    }

    /// An assignment of a value that needs memory of its own.
    fn make(&mut self, var: *const VarRef, e: &Expr) -> Option<()> {
        let several = |e: &Expr| match &e.kind {
            ExprKind::Comma(v) if v.len() < REGS => Some(v as *const Vec<Expr>),
            _ => None,
        };
        let (how, first, rest): (_, Option<&Expr>, &[Expr]) = match &e.kind {
            ExprKind::Comma(_) => (Make::List, None, unsafe { &*several(e)? }),
            ExprKind::Binary(BinOp::Format, l, r) => (Make::Format, Some(l), several(r).map_or(std::slice::from_ref(&**r), |v| unsafe { &*v })),
            ExprKind::Index { obj, idx, null_cond: false } => {
                let mut i = &**idx;
                while let ExprKind::Paren(s) = &i.kind {
                    i = single(s)?;
                }
                let ExprKind::Binary(BinOp::Range, l, r) = &i.kind else { return None };
                let v = [self.value(obj)?, self.value(l)?, self.value(r)?];
                self.ops.push(Op::Make { how: Make::Slice, var, from: self.args.len() as u32, n: 3 });
                self.args.extend(v);
                return Some(());
            }
            _ => return None,
        };
        let mut v = Vec::with_capacity(rest.len() + 1);
        for e in first.into_iter().chain(rest) {
            v.push(self.value(e)?);
        }
        self.ops.push(Op::Make { how, var, from: self.args.len() as u32, n: v.len() as u8 });
        self.args.extend(v);
        Some(())
    }

    /// Steps for the value of an expression; `None` if it is no candidate.
    fn value(&mut self, e: &Expr) -> Option<Arg> {
        match &e.kind {
            // SAFETY: see `Op`; the constant is part of the syntax tree.
            ExprKind::Const(v) => Q::of(unsafe { &*(v as *const Value) }).map(Arg::of),
            ExprKind::Var(v) if v.scope == Scoped::None => Some(Arg::Var(v)),
            ExprKind::Paren(s) => self.value(single(s)?),
            ExprKind::Binary(op, l, r) if direct(*op) => {
                let first = self.regs;
                let (a, b) = (self.value(l)?, self.value(r)?);
                if let (BinOp::Add | BinOp::Sub, Arg::Var(var), Arg::Int(by)) = (*op, a, b) {
                    return Some(Arg::Near { var, by, minus: *op == BinOp::Sub });
                }
                if let Some(a) = self.fold(*op, a, b) {
                    return Some(a);
                }
                self.regs = first;
                let dst = self.reg()?;
                self.ops.push(Op::Bin { op: *op, dst, a, b });
                Some(Arg::Reg(dst))
            }
            ExprKind::Index { obj, idx, .. } => {
                let first = self.regs;
                let (o, i) = (self.value(obj)?, self.value(idx)?);
                self.regs = first;
                let dst = self.reg()?;
                self.ops.push(Op::Index { dst, o, i });
                Some(Arg::Reg(dst))
            }
            ExprKind::Member { obj, name, is_static: false, .. } => {
                let MemberName::Const(name) = &**name else { return None };
                let first = self.regs;
                let o = self.value(obj)?;
                self.regs = first;
                let dst = self.reg()?;
                self.ops.push(Op::Member { dst, o, name });
                Some(Arg::Reg(dst))
            }
            ExprKind::Member { obj, name, is_static: true, .. } => {
                if let (ExprKind::Type(t), MemberName::Const(n)) = (&obj.kind, &**name) {
                    if let Some(q) = t.cache.borrow().as_deref().and_then(|t| quick::limit(t, n)?.scalar()) {
                        return Some(Arg::of(q));
                    }
                }
                None
            }
            ExprKind::Cast(ty, x) => {
                let first = self.regs;
                let a = self.value(x)?;
                if let Some(q) = a.fixed().and_then(|q| quick::cast_to(ty, q)?.scalar()) {
                    return Some(Arg::of(q));
                }
                self.regs = first;
                let dst = self.reg()?;
                self.ops.push(Op::Cast { dst, ty, a });
                Some(Arg::Reg(dst))
            }
            _ if quick::knows(e) => {
                let dst = self.reg()?;
                self.ops.push(Op::Quick { dst, e });
                Some(Arg::Reg(dst))
            }
            _ => None,
        }
    }

    /// Steps that jump to `to` if the truth of the expression is `when`.
    fn test(&mut self, e: &Expr, when: bool, to: u32) -> Option<()> {
        self.regs = 0;
        match &e.kind {
            ExprKind::Paren(s) => self.test(single(s)?, when, to)?,
            ExprKind::Not(x) => self.test(x, !when, to)?,
            ExprKind::And(l, r) | ExprKind::Or(l, r) => {
                // The value of the left side that settles the outcome.
                let settles = matches!(e.kind, ExprKind::Or(..));
                if settles == when {
                    self.test(l, when, to)?;
                    self.test(r, when, to)?;
                } else {
                    let skip = self.label();
                    self.test(l, settles, skip)?;
                    self.test(r, when, to)?;
                    self.here(skip);
                }
            }
            ExprKind::Binary(BinOp::Cmp(k, cs), l, r) if direct(BinOp::Cmp(*k, *cs)) => {
                let (a, b) = (self.value(l)?, self.value(r)?);
                self.ops.push(Op::Test { sign: Sign::new(*k, when), k: *k, cs: *cs, when, a, b, to });
            }
            _ => match self.value(e)? {
                a if a.fixed().is_some_and(|q| q.truthy() != when) => {}
                a => self.ops.push(Op::Branch { a, when, to }),
            },
        }
        Some(())
    }

    /// Runs `f`, or takes back its steps if it finds no way.
    fn attempt(&mut self, f: impl FnOnce(&mut Self) -> Option<()>) -> bool {
        let n = self.ops.len();
        self.regs = 0;
        if f(self).is_some() {
            return true;
        }
        self.ops.truncate(n);
        false
    }

    /// A condition with the interpreter behind it.
    fn condition(&mut self, s: &Stmt, when: bool, to: u32, at: u32) {
        let from = self.ops.len();
        let slow = Op::SlowTest { s, when, to, at };
        if single(s).is_some_and(|e| self.attempt(|m| m.test(e, when, to))) {
            let resume = self.label();
            self.here(resume);
            self.pending.push(Pending { from, to: self.ops.len(), op: slow, resume });
            self.fast += 1;
        } else {
            self.ops.push(slow);
        }
    }

    fn body(&mut self, b: &Body, lp: u32) {
        self.traps |= has_trap(b);
        for s in b {
            self.statement(s, lp);
        }
    }

    fn statement(&mut self, s: &Stmt, lp: u32) {
        match &s.kind {
            StmtKind::If { clauses, els } => {
                let after = self.label();
                let at = self.place(Place { lp, owner: Some((s.span, after)) });
                for (c, b) in clauses {
                    let next = self.label();
                    self.condition(c, false, next, at);
                    self.body(b, lp);
                    self.ops.push(Op::Jump(after));
                    self.here(next);
                }
                if let Some(b) = els {
                    self.body(b, lp);
                }
                self.here(after);
            }
            StmtKind::For { .. } | StmtKind::While { .. } | StmtKind::DoWhile { .. } => {
                let after = self.label();
                let at = self.place(Place { lp, owner: Some((s.span, after)) });
                if let StmtKind::For { init: Some(i), .. } = &s.kind {
                    self.simple(i, true, at);
                }
                self.cycle(s, after, at, lp, false);
                self.here(after);
            }
            StmtKind::Try { body, finally, .. } => {
                // Simple steps cannot fail, so the handlers only matter once
                // the interpreter takes over.
                let after = self.label();
                let at = self.place(Place { lp, owner: Some((s.span, after)) });
                let mut from = 0;
                for x in body {
                    let (first, slow) = (self.ops.len(), Op::Try { s, from, at });
                    if !single(x).is_some_and(|e| self.attempt(|m| m.change(e))) {
                        break;
                    }
                    self.pending.push(Pending { from: first, to: self.ops.len(), op: slow, resume: after });
                    self.fast += 1;
                    from += 1;
                }
                if from as usize == body.len() {
                    if let Some(b) = finally {
                        self.body(b, lp);
                    }
                } else {
                    self.ops.push(Op::Try { s, from, at });
                }
                self.here(after);
            }
            StmtKind::Break(l) | StmtKind::Continue(l) => {
                let is_break = matches!(s.kind, StmtKind::Break(_));
                let target = match l.as_ref().map(|e| &e.kind) {
                    None => self.loops.get(lp as usize),
                    Some(ExprKind::Const(Value::Str(n))) => self.named(lp, n),
                    _ => None,
                };
                match target {
                    Some(l) => {
                        let to = if is_break { l.brk } else { l.cont };
                        self.ops.push(Op::Jump(to));
                    }
                    None => {
                        let at = self.place(Place { lp, owner: None });
                        self.ops.push(Op::Slow { s, quiet: false, at });
                    }
                }
            }
            _ => {
                let at = self.place(Place { lp, owner: None });
                self.simple(s, false, at);
            }
        }
    }

    fn named(&self, mut lp: u32, n: &str) -> Option<&Loop> {
        while let Some(l) = self.loops.get(lp as usize) {
            if l.label.as_ref().is_some_and(|x| x.eq_ignore_ascii_case(n)) {
                return Some(l);
            }
            lp = l.outer;
        }
        None
    }

    /// The rounds of a loop, without the first part of `for`.
    fn cycle(&mut self, s: &Stmt, after: u32, at: u32, outer: u32, top: bool) {
        let (label, cond, step, body, first, until) = match &s.kind {
            StmtKind::For { label, cond, step, body, .. } => (label, cond.as_deref(), step.as_deref(), body, true, false),
            StmtKind::While { label, cond, body } => (label, Some(&**cond), None, body, true, false),
            StmtKind::DoWhile { label, cond, body, until } => (label, Some(&**cond), None, body, false, *until),
            _ => unreachable!("only loops have rounds"),
        };
        let (start, cont, watch) = (self.label(), self.label(), self.label());
        self.loops.push(Loop { label: label.clone(), brk: after, cont, outer });
        let lp = self.loops.len() as u32 - 1;
        self.here(start);
        self.ops.push(Op::Round { to: watch, top });
        if let (true, Some(c)) = (first, cond) {
            self.condition(c, false, after, at);
        }
        self.body(body, lp);
        self.here(cont);
        if let Some(s) = step {
            self.simple(s, true, at);
        }
        match cond {
            Some(c) if !first => self.condition(c, !until, start, at),
            _ => self.ops.push(Op::Jump(start)),
        }
        if top {
            self.ops.push(Op::Jump(after));
            self.here(watch);
            self.ops.push(Op::End(Exit::Watch));
        } else {
            self.here(watch);
        }
    }

    /// A statement without inner statements.
    fn simple(&mut self, s: &Stmt, quiet: bool, at: u32) {
        let from = self.ops.len();
        let slow = Op::Slow { s, quiet, at };
        if single(s).is_some_and(|e| self.attempt(|m| m.change(e))) {
            let resume = self.label();
            self.here(resume);
            self.pending.push(Pending { from, to: self.ops.len(), op: slow, resume });
            self.fast += 1;
        } else {
            self.ops.push(slow);
        }
    }

    fn change(&mut self, e: &Expr) -> Option<()> {
        let local = |e: &Expr| match &e.kind {
            ExprKind::Var(r) if r.scope == Scoped::None => Some(r as *const VarRef),
            _ => None,
        };
        match &e.kind {
            ExprKind::IncDec { target, delta, .. } => match local(target) {
                Some(var) => self.ops.push(Op::Step { var, delta: *delta }),
                None => self.put(target, Some(BinOp::Add), Arg::Int(*delta))?,
            },
            ExprKind::Assign { target, op, value } => {
                let mut value = single(value)?;
                while let ExprKind::Paren(s) = &value.kind {
                    value = single(s)?;
                }
                let op = match op {
                    AssignOp::Set => None,
                    AssignOp::Op(b) if direct(*b) => Some(*b),
                    _ => return None,
                };
                let Some(var) = local(target) else {
                    let a = self.value(value)?;
                    return self.put(target, op, a);
                };
                match (op, &value.kind) {
                    (None, _) if self.attempt(|m| m.make(var, value)) => {}
                    (Some(op), _) => {
                        let b = self.value(value)?;
                        self.ops.push(Op::BinSet { op, var, a: Arg::Var(var), b });
                    }
                    (None, ExprKind::Binary(op, l, r)) if direct(*op) => {
                        let (a, b) = (self.value(l)?, self.value(r)?);
                        let step = match self.fold(*op, a, b) {
                            Some(a) => Op::Set { var, a },
                            None => Op::BinSet { op: *op, var, a, b },
                        };
                        self.ops.push(step);
                    }
                    _ => {
                        let a = self.value(value)?;
                        let step = match (a, self.ops.last()) {
                            (Arg::Reg(r), Some(&Op::Index { dst, o, i })) if r == dst => {
                                self.ops.pop();
                                Op::SetIndex { var, o, i }
                            }
                            _ => Op::Set { var, a },
                        };
                        self.ops.push(step);
                    }
                }
            }
            ExprKind::Cast(t, x) if t.name.eq_ignore_ascii_case("void") => {
                let ExprKind::Call { obj, name, args, is_static: false, null_cond: false } = &x.kind else { return None };
                match (&**name, &args[..]) {
                    (MemberName::Const(n), [a]) if n.eq_ignore_ascii_case("Append") => {
                        let (o, a) = (self.value(obj)?, self.value(a)?);
                        self.ops.push(Op::Append { o, a });
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }

    /// Assigns to an element or a property.
    fn put(&mut self, target: &Expr, op: Option<BinOp>, a: Arg) -> Option<()> {
        let (n, regs) = (self.ops.len(), self.regs);
        let step = match &target.kind {
            ExprKind::Index { obj, idx, .. } => self.value(obj).zip(self.value(idx)).map(|(o, i)| Op::PutItem { target, o, i, op, a }),
            ExprKind::Member { obj, name, is_static: false, .. } => match &**name {
                MemberName::Const(name) => self.value(obj).map(|o| Op::PutMember { target, o, name, op, a }),
                _ => None,
            },
            _ => return None,
        };
        if step.is_none() {
            self.ops.truncate(n);
            self.regs = regs;
        }
        self.ops.push(step.unwrap_or(Op::Put { target, op, a }));
        Some(())
    }

    fn finish(mut self) -> Option<Box<Code>> {
        if self.fast == 0 || self.traps {
            return None;
        }
        let mut slow = vec![NONE; self.ops.len()];
        for p in std::mem::take(&mut self.pending) {
            slow[p.from..p.to].fill(self.ops.len() as u32);
            self.ops.push(p.op);
            self.ops.push(Op::Jump(p.resume));
        }
        slow.resize(self.ops.len(), NONE);
        let at = |l: &mut u32| *l = self.labels[*l as usize];
        for op in &mut self.ops {
            match op {
                Op::Test { to, .. } | Op::Branch { to, .. } | Op::Jump(to) | Op::Round { to, .. } | Op::SlowTest { to, .. } => at(to),
                _ => {}
            }
        }
        for l in &mut self.loops {
            at(&mut l.brk);
            at(&mut l.cont);
        }
        for p in &mut self.places {
            if let Some((_, l)) = &mut p.owner {
                at(l);
            }
        }
        Some(Box::new(Code { ops: self.ops, slow, loops: self.loops, places: self.places, args: self.args, _texts: self.texts }))
    }
}

/// Operators that `quick` calculates.
fn direct(op: BinOp) -> bool {
    use CmpKind::*;
    match op {
        BinOp::Cmp(k, _) => matches!(k, Eq | Ne | Lt | Le | Gt | Ge),
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem | BinOp::BAnd | BinOp::BOr | BinOp::BXor | BinOp::Shl | BinOp::Shr => true,
        _ => false,
    }
}

impl Plan {
    /// The steps of a whole `for`, `while` or `do` loop from the start of a
    /// round on.
    pub fn of_loop(&self, s: &Stmt) -> Option<&Code> {
        self.0
            .get_or_init(|| {
                let mut m = Maker::default();
                let after = m.label();
                let at = m.place(Place { lp: NONE, owner: None });
                m.cycle(s, after, at, NONE, true);
                m.here(after);
                m.ops.push(Op::End(Exit::Done));
                m.finish()
            })
            .as_deref()
    }

    /// The steps of one round of `foreach`.
    pub fn of_body(&self, label: &Option<Rc<str>>, body: &Body) -> Option<&Code> {
        self.0
            .get_or_init(|| {
                let mut m = Maker::default();
                let (brk, cont) = (m.label(), m.label());
                m.loops.push(Loop { label: label.clone(), brk, cont, outer: NONE });
                m.body(body, 0);
                m.here(cont);
                m.ops.push(Op::End(Exit::Done));
                m.here(brk);
                m.ops.push(Op::End(Exit::Break));
                m.finish()
            })
            .as_deref()
    }
}

/// Puts a value at hand into a variable.
#[inline(always)]
fn set(t: &mut VarTable, r: &VarRef, q: Q) -> bool {
    let Some(q) = q.scalar() else {
        let v = q.value();
        return match t.at_hint_mut(r) {
            Some(Var { value, opts, .. }) => v.change(value, Limits::of(opts), None).is_ok(),
            None => false,
        };
    };
    match t.at_hint_mut(r) {
        Some(Var { value, opts, .. }) => q.change(value, Limits::of(opts), None).is_ok(),
        None => false,
    }
}

/// Puts a new value into a variable.
#[inline(always)]
fn keep(t: &mut VarTable, r: &VarRef, v: Value) -> bool {
    match t.at_hint_mut(r) {
        Some(Var { value, opts, .. }) => v.change(value, Limits::of(opts), None).is_ok(),
        None => false,
    }
}

impl Shell {
    /// Goes through the steps.
    #[inline(never)]
    pub fn run_flat(&mut self, code: &Code, mut each: Option<&mut Each>, out: &mut dyn Sink) -> R<Exit> {
        let ops = code.ops.as_slice();
        let regs = [const { Slot::new() }; REGS];
        let mut pc = 0usize;
        // SAFETY: only this function touches the variables between two steps
        // of the interpreter, and none of its references outlives a step. The
        // operands in `regs` point into variables; every statement fills them
        // anew, and changes something only as its last action.
        let mut vars: *mut VarTable = self.scope.vars.as_ptr();
        'step: loop {
            macro_rules! miss {
                () => {{
                    pc = code.slow[pc] as usize;
                    continue 'step;
                }};
            }
            macro_rules! get {
                ($a:expr) => {
                    match $a {
                        Arg::Int(n) => Q::Int(*n),
                        Arg::Const(q) => *q,
                        Arg::Reg(i) => regs[*i as usize % REGS].get(),
                        Arg::Var(r) => match unsafe { (&*vars).at_hint(&**r) }.and_then(|v| Q::of(&v.value)) {
                            Some(q) => q,
                            None => miss!(),
                        },
                        Arg::Near { var, by, minus } => {
                            let q = unsafe { (&*vars).at_hint(&**var) }.and_then(|v| Q::of(&v.value));
                            match q.and_then(|q| quick::binary(if *minus { BinOp::Sub } else { BinOp::Add }, q, Q::Int(*by))) {
                                Some(q) => q,
                                None => miss!(),
                            }
                        }
                    }
                };
            }
            // Whole numbers are the most frequent operands by far, fractions
            // come next. Both have a way that needs few decisions.
            macro_rules! int {
                ($a:expr) => {
                    match $a {
                        Arg::Var(r) => match unsafe { (&*vars).at_hint(&**r) } {
                            Some(Var { value: Value::Int(n), .. }) => Some(*n),
                            _ => None,
                        },
                        Arg::Int(n) => Some(*n),
                        Arg::Near { var, by, minus } => match unsafe { (&*vars).at_hint(&**var) } {
                            Some(Var { value: Value::Int(n), .. }) => if *minus { n.checked_sub(*by) } else { n.checked_add(*by) },
                            _ => None,
                        },
                        Arg::Reg(i) => regs[*i as usize % REGS].int(),
                        Arg::Const(_) => None,
                    }
                };
            }
            macro_rules! calculate {
                ($op:expr, $a:expr, $b:expr) => {
                    match (int!($a), int!($b)) {
                        (Some(x), Some(y)) => match quick::ints($op, x, y) {
                            None => quick::binary($op, Q::Int(x), Q::Int(y)),
                            q => q,
                        },
                        _ => match (get!($a), get!($b)) {
                            (Q::Double(x), Q::Double(y)) => quick::fractions($op, x, y),
                            (Q::Double(x), Q::Int(y)) => quick::fractions($op, x, y as f64),
                            (Q::Int(x), Q::Double(y)) => quick::fractions($op, x as f64, y),
                            (a, b) => quick::binary($op, a, b),
                        },
                    }
                };
            }
            macro_rules! put {
                ($dst:expr, $q:expr) => {
                    match $q {
                        Some(q) => regs[*$dst as usize % REGS].set(q),
                        None => miss!(),
                    }
                };
            }
            match &ops[pc] {
                Op::Bin { op, dst, a, b } => {
                    let q = calculate!(*op, a, b);
                    put!(dst, q)
                }
                Op::BinSet { op, var, a, b } => {
                    let q = calculate!(*op, a, b);
                    match q {
                        Some(q) if set(unsafe { &mut *vars }, unsafe { &**var }, q) => self.last_ok = true,
                        Some(_) => miss!(),
                        None => {
                            let (BinOp::Add, Q::Ref(Value::Str(s)), b) = (*op, get!(a), get!(b)) else { miss!() };
                            if !quick::join(s, b).is_some_and(|v| keep(unsafe { &mut *vars }, unsafe { &**var }, v)) {
                                miss!()
                            }
                            self.last_ok = true;
                        }
                    }
                }
                Op::Set { var, a } => {
                    let q = get!(a);
                    if !set(unsafe { &mut *vars }, unsafe { &**var }, q) {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::SetIndex { var, o, i } => {
                    let i = match int!(i) {
                        Some(n) => Q::Int(n),
                        None => get!(i),
                    };
                    let o = get!(o);
                    match quick::index(o, i) {
                        Some(q) if set(unsafe { &mut *vars }, unsafe { &**var }, q) => self.last_ok = true,
                        _ => miss!(),
                    }
                }
                Op::Step { var, delta } => match unsafe { (*vars).at_hint_mut(&**var) } {
                    Some(Var { value: Value::Int(n), opts, .. }) if Limits::of(opts).open() => match n.checked_add(*delta) {
                        Some(x) => {
                            *n = x;
                            self.last_ok = true;
                        }
                        None => miss!(),
                    },
                    Some(Var { value, opts, .. }) => {
                        if Q::Int(*delta).change(value, Limits::of(opts), Some(BinOp::Add)).is_err() {
                            miss!()
                        }
                        self.last_ok = true;
                    }
                    None => miss!(),
                },
                Op::Put { target, op, a } => {
                    let q = get!(a);
                    if !quick::put(&self.scope.vars, unsafe { &**target }, *op, q) {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::PutItem { target, o, i, op, a } => {
                    let i = match int!(i) {
                        Some(n) => Q::Int(n),
                        None => get!(i),
                    };
                    let (o, q) = (get!(o), get!(a));
                    if !quick::put_item(o, i, *op, q) && !quick::put(&self.scope.vars, unsafe { &**target }, *op, q) {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::PutMember { target, o, name, op, a } => {
                    let (o, q) = (get!(o), get!(a));
                    if !quick::put_member(o, unsafe { &**name }, *op, q) && !quick::put(&self.scope.vars, unsafe { &**target }, *op, q) {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::Cast { dst, ty, a } => {
                    let q = get!(a);
                    put!(dst, quick::cast_to(unsafe { &**ty }, q))
                }
                Op::Index { dst, o, i } => {
                    let i = match int!(i) {
                        Some(n) => Q::Int(n),
                        None => get!(i),
                    };
                    let o = get!(o);
                    put!(dst, quick::index(o, i))
                }
                Op::Member { dst, o, name } => {
                    let o = get!(o);
                    put!(dst, quick::member(o, unsafe { &**name }))
                }
                Op::Quick { dst, e } => put!(dst, quick::quick(unsafe { &*vars }, unsafe { &**e })),
                Op::Make { how, var, from, n } => {
                    let args = &code.args[*from as usize..][..*n as usize];
                    let mut q = [Q::Int(0); REGS];
                    for (q, a) in q.iter_mut().zip(args) {
                        *q = get!(a);
                    }
                    let q = &q[..args.len()];
                    let (t, var) = (unsafe { &mut *vars }, unsafe { &**var });
                    let done = match how {
                        Make::List => match t.at_hint_mut(var) {
                            Some(Var { value, opts, .. }) => quick::put_list(value, Limits::of(opts), q),
                            None => false,
                        },
                        Make::Format => quick::format(q[0], &q[1..]).is_some_and(|v| keep(t, var, v)),
                        Make::Slice => quick::slice(q[0], q[1], q[2]).is_some_and(|v| keep(t, var, v)),
                    };
                    if !done {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::Append { o, a } => {
                    let (o, a) = (get!(o), get!(a));
                    if !quick::append(o, a) {
                        miss!()
                    }
                    self.last_ok = true;
                }
                Op::Test { sign, k, cs, when, a, b, to } => {
                    if let (Some(x), Some(y)) = (int!(a), int!(b)) {
                        if sign.jumps(x, y) {
                            pc = *to as usize;
                        } else {
                            pc += 1;
                        }
                        continue;
                    }
                    let (a, b) = (get!(a), get!(b));
                    match quick::holds(*k, *cs, a, b) {
                        Some(x) if x == *when => {
                            pc = *to as usize;
                            continue;
                        }
                        Some(_) => {}
                        None => miss!(),
                    }
                }
                Op::Branch { a, when, to } => {
                    if get!(a).truthy() == *when {
                        pc = *to as usize;
                        continue;
                    }
                }
                Op::Jump(to) => {
                    pc = *to as usize;
                    continue;
                }
                Op::Round { to, top } => {
                    self.check_interrupt()?;
                    if self.tracing {
                        if *top {
                            pc = *to as usize;
                            continue;
                        }
                        self.pump()?;
                        vars = self.scope.vars.as_ptr();
                    }
                }
                Op::Slow { s, quiet, at } => {
                    let s = unsafe { &**s };
                    if !self.swift(s) {
                        let r = if *quiet { self.exec_stmt(s, &mut NullSink) } else { self.exec_one(s, out) };
                        vars = self.scope.vars.as_ptr();
                        if let Err(e) = r {
                            pc = self.divert(code, *at, e)?;
                            continue;
                        }
                    }
                }
                Op::Try { s, from, at } => {
                    let StmtKind::Try { body, catches, finally } = &unsafe { &**s }.kind else { unreachable!("not a `try`") };
                    let r = self.exec_try(&body[*from as usize..], catches, finally, out);
                    vars = self.scope.vars.as_ptr();
                    if let Err(e) = r {
                        pc = self.divert(code, *at, e)?;
                        continue;
                    }
                }
                Op::SlowTest { s, when, to, at } => {
                    let r = self.cond(unsafe { &**s });
                    vars = self.scope.vars.as_ptr();
                    match r {
                        Ok(b) if b == *when => {
                            pc = *to as usize;
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            pc = self.divert(code, *at, e)?;
                            continue;
                        }
                    }
                }
                Op::End(x) => {
                    let (Exit::Done, Some(e)) = (x, &mut each) else { return Ok(*x) };
                    if self.tracing {
                        return Ok(Exit::Watch);
                    }
                    let Some(v) = e.rest.next() else { return Ok(Exit::Done) };
                    self.check_interrupt()?;
                    let known = match (unsafe { (*vars).at_hint_mut(e.var) }, &v) {
                        (Some(Var { value: Value::Int(s), opts: None, .. }), Value::Int(n)) => {
                            *s = *n;
                            true
                        }
                        _ => false,
                    };
                    if !known {
                        self.set_var_ref(e.var, v)?;
                    }
                    pc = 0;
                    continue;
                }
            }
            pc += 1;
        }
    }

    /// Where the list goes on after a statement ended early, if it does.
    #[cold]
    fn divert(&mut self, code: &Code, at: u32, e: Flow) -> R<usize> {
        let p = code.places[at as usize];
        if let (Flow::Throw(_), Some((span, after))) = (&e, p.owner) {
            self.statement_failed(e, span)?;
            return Ok(after as usize);
        }
        let (mut e, mut lp) = (e, p.lp);
        while let Some(l) = code.loops.get(lp as usize) {
            match loop_flow(Err(e), &l.label) {
                Ok(true) => return Ok(l.brk as usize),
                Ok(false) => return Ok(l.cont as usize),
                Err(x) => e = x,
            }
            lp = l.outer;
        }
        Err(e)
    }
}
