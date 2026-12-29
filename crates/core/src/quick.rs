//! The short way through frequent expressions: numbers, truth values, text
//! and elements that are at hand in variables of the current scope.
//!
//! Nothing here runs script code, reports an error or changes anything. When
//! an operand is not at hand or a case is unusual, the answer is `None` and
//! the interpreter evaluates the same expression from the start.

use crate::ast::*;
use crate::interp::{single, Var, VarOpts, VarTable};
use crate::num;
use crate::types::Ty;
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::marker::PhantomData;
use std::rc::Rc;

/// An operand without ownership. `Ref` never stands for a value that has a
/// variant of its own, nor for `Value::Empty`.
#[derive(Clone, Copy)]
pub enum Q<'a> {
    Int(i32),
    Long(i64),
    Double(f64),
    Bool(bool),
    Char(char),
    Ref(&'a Value),
}

#[derive(Clone, Copy)]
enum Tag {
    Int,
    Long,
    Double,
    Bool,
    Char,
    Ref,
}

/// A `Q` as two plain words, which functions hand over in registers. A value
/// that travels through memory costs more than most calculations.
#[derive(Clone, Copy)]
struct Packed<'a>(Tag, u64, PhantomData<&'a Value>);

impl<'a> Packed<'a> {
    #[inline(always)]
    fn new(q: Q<'a>) -> Self {
        let (t, n) = match q {
            Q::Int(n) => (Tag::Int, n as u32 as u64),
            Q::Long(n) => (Tag::Long, n as u64),
            Q::Double(n) => (Tag::Double, n.to_bits()),
            Q::Bool(b) => (Tag::Bool, b as u64),
            Q::Char(c) => (Tag::Char, c as u64),
            Q::Ref(v) => (Tag::Ref, v as *const Value as usize as u64),
        };
        Packed(t, n, PhantomData)
    }
    #[inline(always)]
    fn open(self) -> Q<'a> {
        match self.0 {
            Tag::Int => Q::Int(self.1 as u32 as i32),
            Tag::Long => Q::Long(self.1 as i64),
            Tag::Double => Q::Double(f64::from_bits(self.1)),
            Tag::Bool => Q::Bool(self.1 != 0),
            Tag::Char => Q::Char(char::from_u32(self.1 as u32).unwrap_or('\0')),
            // SAFETY: `new` made the address from a reference that lives for 'a.
            Tag::Ref => Q::Ref(unsafe { &*(self.1 as usize as *const Value) }),
        }
    }
}

/// A place for an intermediate result. Its two halves are written and read one
/// by one: reading both at once has to wait until the writes are through.
pub struct Slot<'a>(Cell<Tag>, Cell<u64>, PhantomData<&'a Value>);

impl<'a> Slot<'a> {
    pub const fn new() -> Self {
        Slot(Cell::new(Tag::Int), Cell::new(0), PhantomData)
    }
    #[inline(always)]
    pub fn set(&self, q: Q<'a>) {
        let p = Packed::new(q);
        self.0.set(p.0);
        self.1.set(p.1);
    }
    #[inline(always)]
    pub fn get(&self) -> Q<'a> {
        Packed(self.0.get(), self.1.get(), PhantomData).open()
    }
    #[inline(always)]
    pub fn int(&self) -> Option<i32> {
        matches!(self.0.get(), Tag::Int).then(|| self.1.get() as u32 as i32)
    }
}

/// How often an expression may miss before the short way is left out for the
/// rest of 256 evaluations.
const PATIENCE: u8 = 8;

/// Counts the misses of one expression.
#[derive(Default)]
pub struct Luck(Cell<u8>);

impl Luck {
    /// Whether the short way is worth a try.
    #[inline(always)]
    pub fn good(&self) -> bool {
        let n = self.0.get();
        if n < PATIENCE {
            return true;
        }
        self.0.set(n.wrapping_add(1));
        false
    }
    #[inline(always)]
    pub fn hit(&self) {
        self.0.set(0);
    }
    #[inline(always)]
    pub fn miss(&self) {
        self.0.set(self.0.get().wrapping_add(1));
    }
}

/// Looks into a cell without marking it as borrowed.
///
/// SAFETY of the callers: evaluation in this module changes no value, and its
/// results are copied or dropped before the interpreter goes on.
#[inline(always)]
unsafe fn peek<T>(c: &RefCell<T>) -> Option<&T> {
    c.try_borrow_unguarded().ok()
}

impl<'a> Q<'a> {
    #[inline(always)]
    pub fn of(v: &'a Value) -> Option<Q<'a>> {
        Some(match v {
            Value::Int(n) => Q::Int(*n),
            Value::Long(n) => Q::Long(*n),
            Value::Double(n) => Q::Double(*n),
            Value::Bool(b) => Q::Bool(*b),
            Value::Char(c) => Q::Char(*c),
            Value::Empty => return None,
            v => Q::Ref(v),
        })
    }
    #[inline(always)]
    pub fn value(self) -> Value {
        match self {
            Q::Int(n) => Value::Int(n),
            Q::Long(n) => Value::Long(n),
            Q::Double(n) => Value::Double(n),
            Q::Bool(b) => Value::Bool(b),
            Q::Char(c) => Value::Char(c),
            Q::Ref(v) => v.clone(),
        }
    }
    /// The value itself, unless it is a reference.
    #[inline(always)]
    pub fn scalar(self) -> Option<Q<'static>> {
        Some(match self {
            Q::Int(n) => Q::Int(n),
            Q::Long(n) => Q::Long(n),
            Q::Double(n) => Q::Double(n),
            Q::Bool(n) => Q::Bool(n),
            Q::Char(n) => Q::Char(n),
            Q::Ref(_) => return None,
        })
    }
    /// Replaces a value by one of the same kind. A place that holds a number
    /// of some kind always takes another one, whatever its declared type.
    #[inline(always)]
    fn fill(self, slot: &mut Value) -> bool {
        match (slot, self) {
            (Value::Int(s), Q::Int(n)) => *s = n,
            (Value::Long(s), Q::Long(n)) => *s = n,
            (Value::Double(s), Q::Double(n)) => *s = n,
            (Value::Bool(s), Q::Bool(n)) => *s = n,
            (Value::Char(s), Q::Char(n)) => *s = n,
            _ => return false,
        }
        true
    }
    #[inline(always)]
    pub fn truthy(self) -> bool {
        match self {
            Q::Int(n) => n != 0,
            Q::Long(n) => n != 0,
            Q::Double(n) => n != 0.0,
            Q::Bool(b) => b,
            Q::Char(c) => c != '\0',
            Q::Ref(v) => v.truthy(),
        }
    }
    /// Small whole numbers count as `int` in calculations.
    #[inline(always)]
    fn widen(self) -> Q<'a> {
        match self {
            Q::Ref(Value::Byte(n)) => Q::Int(*n as i32),
            Q::Ref(Value::SByte(n)) => Q::Int(*n as i32),
            Q::Ref(Value::Short(n)) => Q::Int(*n as i32),
            Q::Ref(Value::UShort(n)) => Q::Int(*n as i32),
            q => q,
        }
    }
}

/// The value of an expression, if everything it needs is at hand.
///
/// Saving registers at the start of a function takes longer than adding two
/// numbers. So the frequent case of each kind has a small function that calls
/// nothing and leaves the rest to a second one as its last step.
#[inline(always)]
pub fn quick<'a>(t: &'a VarTable, e: &'a Expr) -> Option<Q<'a>> {
    match &e.kind {
        ExprKind::Const(v) => Q::of(v),
        ExprKind::Var(v) => var(t, v),
        ExprKind::Binary(op, l, r) => binary_node(t, *op, l, r).map(Packed::open),
        _ => other_node(t, e).map(Packed::open),
    }
}

/// A constant or a variable.
#[inline(always)]
fn leaf<'a>(t: &'a VarTable, e: &'a Expr) -> Option<Q<'a>> {
    match &e.kind {
        ExprKind::Const(v) => Q::of(v),
        ExprKind::Var(v) => var(t, v),
        _ => None,
    }
}

fn binary_node<'a>(t: &'a VarTable, op: BinOp, l: &'a Expr, r: &'a Expr) -> Option<Packed<'a>> {
    if let (Some(Q::Int(x)), Some(Q::Int(y))) = (leaf(t, l), leaf(t, r)) {
        if let Some(q) = ints(op, x, y) {
            return Some(Packed::new(q));
        }
    }
    binary_deep(t, op, l, r)
}

#[inline(never)]
fn binary_deep<'a>(t: &'a VarTable, op: BinOp, l: &'a Expr, r: &'a Expr) -> Option<Packed<'a>> {
    if let BinOp::Is | BinOp::IsNot = op {
        let ExprKind::Type(n) = &r.kind else { return None };
        let hit = is(quick(t, l)?, unsafe { peek(&n.cache) }?.as_deref()?);
        return Some(Packed::new(Q::Bool(hit == (op == BinOp::Is))));
    }
    let a = quick(t, l)?;
    binary(op, a, quick(t, r)?).map(Packed::new)
}

fn other_node<'a>(t: &'a VarTable, e: &'a Expr) -> Option<Packed<'a>> {
    match &e.kind {
        ExprKind::Index { obj, idx, .. } => {
            if let (Some(Q::Ref(Value::Array(a))), Some(Q::Int(i))) = (leaf(t, obj), leaf(t, idx)) {
                if let Some(v) = unsafe { peek(&a.items) }?.get(i as usize) {
                    if i >= 0 {
                        return Q::of(v).map(Packed::new);
                    }
                }
            }
            index_deep(t, obj, idx)
        }
        ExprKind::Member { obj, name, is_static, .. } => member_deep(t, obj, name, *is_static),
        ExprKind::Paren(s) => match single(s) {
            Some(e) => match &e.kind {
                ExprKind::Binary(op, l, r) => binary_node(t, *op, l, r),
                _ => logic(t, e),
            },
            None => None,
        },
        ExprKind::Cast(n, x) => cast_deep(t, n, x),
        ExprKind::Call { obj, name, args, is_static: true, .. } => math(t, obj, name, args),
        ExprKind::SubExpr(b) => match b.as_slice() {
            [s] => inner(t, s),
            _ => None,
        },
        ExprKind::Not(_) | ExprKind::And(..) | ExprKind::Or(..) | ExprKind::Ternary(_) | ExprKind::Unary(UnOp::Neg, _) => logic(t, e),
        _ => None,
    }
}

#[inline(never)]
fn index_deep<'a>(t: &'a VarTable, obj: &'a Expr, idx: &'a Expr) -> Option<Packed<'a>> {
    let o = quick(t, obj)?;
    index(o, quick(t, idx)?).map(Packed::new)
}

#[inline(never)]
fn member_deep<'a>(t: &'a VarTable, obj: &'a Expr, name: &'a MemberName, is_static: bool) -> Option<Packed<'a>> {
    let MemberName::Const(n) = name else { return None };
    if is_static {
        let ExprKind::Type(ty) = &obj.kind else { return None };
        return limit(unsafe { peek(&ty.cache) }?.as_deref()?, n).map(Packed::new);
    }
    member(quick(t, obj)?, n).map(Packed::new)
}

#[inline(never)]
fn cast_deep<'a>(t: &'a VarTable, n: &'a TypeName, x: &'a Expr) -> Option<Packed<'a>> {
    let ty = unsafe { peek(&n.cache) }?.as_deref()?;
    match (ty, quick(t, x)?) {
        (Ty::Int, q @ Q::Int(_)) => Some(Packed::new(q)),
        (ty, q) => cast(ty, q).map(Packed::new),
    }
}

/// `[int]$x` for a value at hand.
#[inline(always)]
pub fn cast_to<'a>(n: &'a TypeName, q: Q<'a>) -> Option<Q<'a>> {
    match (unsafe { peek(&n.cache) }?.as_deref()?, q) {
        (Ty::Int, q @ Q::Int(_)) => Some(q),
        (ty, q) => cast(ty, q),
    }
}

/// `$(...)` around a single value. Collections are left out: they pass a
/// pipeline there.
#[inline(never)]
fn inner<'a>(t: &'a VarTable, s: &'a Stmt) -> Option<Packed<'a>> {
    match quick(t, single(s)?)? {
        Q::Ref(v) if !matches!(v, Value::Null | Value::Str(_)) => None,
        q => Some(Packed::new(q)),
    }
}

/// `[math]::Max($a, $b)` and other functions of numbers.
#[inline(never)]
fn math<'a>(t: &'a VarTable, obj: &'a Expr, name: &'a MemberName, args: &'a [Expr]) -> Option<Packed<'a>> {
    let (ExprKind::Type(ty), MemberName::Const(n)) = (&obj.kind, name) else { return None };
    match unsafe { peek(&ty.cache) }?.as_deref()? {
        Ty::Named(c) if &**c == "System.Math" => {}
        _ => return None,
    }
    let is = |x: &str| n.eq_ignore_ascii_case(x);
    let q = match args {
        [x] => {
            let x = quick(t, x)?;
            if is("Abs") {
                return Some(Packed::new(match x {
                    Q::Int(x) => Q::Int(x.checked_abs()?),
                    Q::Double(x) => Q::Double(x.abs()),
                    _ => return None,
                }));
            }
            let x = fraction(x)?;
            if is("Sqrt") {
                x.sqrt()
            } else if is("Floor") {
                x.floor()
            } else if is("Ceiling") {
                x.ceil()
            } else if is("Truncate") {
                x.trunc()
            } else if is("Round") && x.abs() < 1e15 {
                num::round_even(x)
            } else {
                return None;
            }
        }
        [x, y] => {
            let (x, y) = (quick(t, x)?, quick(t, y)?);
            let max = is("Max");
            if max || is("Min") {
                if let (Q::Int(x), Q::Int(y)) = (x, y) {
                    return Some(Packed::new(Q::Int(if max { x.max(y) } else { x.min(y) })));
                }
                let (Q::Double(x), Q::Double(y)) = (x, y) else { return None };
                if x.is_nan() || y.is_nan() {
                    return None;
                }
                if max { x.max(y) } else { x.min(y) }
            } else if is("Pow") {
                fraction(x)?.powf(fraction(y)?)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(Packed::new(Q::Double(q)))
}

#[inline(always)]
fn fraction(q: Q) -> Option<f64> {
    match q {
        Q::Int(n) => Some(n as f64),
        Q::Double(n) => Some(n),
        _ => None,
    }
}

#[inline(never)]
fn logic<'a>(t: &'a VarTable, e: &'a Expr) -> Option<Packed<'a>> {
    let q = match &e.kind {
        ExprKind::Not(x) => Q::Bool(!quick(t, x)?.truthy()),
        ExprKind::And(l, r) => Q::Bool(quick(t, l)?.truthy() && quick(t, r)?.truthy()),
        ExprKind::Or(l, r) => Q::Bool(quick(t, l)?.truthy() || quick(t, r)?.truthy()),
        ExprKind::Ternary(x) => {
            let c = quick(t, &x.0)?.truthy();
            quick(t, if c { &x.1 } else { &x.2 })?
        }
        ExprKind::Unary(UnOp::Neg, x) => match quick(t, x)? {
            Q::Int(n) => Q::Int(n.checked_neg()?),
            Q::Double(n) => Q::Double(-n),
            _ => return None,
        },
        _ => quick(t, e)?,
    };
    Some(Packed::new(q))
}

/// Operators on two fractions. Whether they are equal or which one is larger
/// is left to `compare`.
#[inline(always)]
pub fn fractions<'a>(op: BinOp, x: f64, y: f64) -> Option<Q<'a>> {
    Some(match op {
        BinOp::Add => Q::Double(x + y),
        BinOp::Sub => Q::Double(x - y),
        BinOp::Mul => Q::Double(x * y),
        BinOp::Div => Q::Double(x / y),
        BinOp::Rem => Q::Double(x % y),
        BinOp::Cmp(k, cs) => Q::Bool(compare(k, cs, Packed::new(Q::Double(x)), Packed::new(Q::Double(y)))?),
        _ => return None,
    })
}

/// Operators on two whole numbers whose result is one, too, or a truth value.
#[inline(always)]
pub fn ints<'a>(op: BinOp, x: i32, y: i32) -> Option<Q<'a>> {
    use CmpKind::*;
    Some(match op {
        BinOp::Add => Q::Int(x.checked_add(y)?),
        BinOp::Sub => Q::Int(x.checked_sub(y)?),
        BinOp::Mul => Q::Int(x.checked_mul(y)?),
        BinOp::Rem if y > 0 => Q::Int(x % y),
        BinOp::BAnd => Q::Int(x & y),
        BinOp::BOr => Q::Int(x | y),
        BinOp::BXor => Q::Int(x ^ y),
        BinOp::Cmp(k, _) => Q::Bool(match k {
            Eq => x == y,
            Ne => x != y,
            Lt => x < y,
            Le => x <= y,
            Gt => x > y,
            Ge => x >= y,
            _ => return None,
        }),
        _ => return None,
    })
}

#[inline(never)]
fn is(q: Q, ty: &Ty) -> bool {
    match (q, ty) {
        (Q::Int(_), Ty::Int) | (Q::Double(_), Ty::Double) | (Q::Ref(Value::Str(_)), Ty::String) => true,
        (Q::Ref(v), ty) => ty.is_instance(v),
        (q, ty) => ty.is_instance(&q.value()),
    }
}

#[inline(always)]
fn var<'a>(t: &'a VarTable, v: &VarRef) -> Option<Q<'a>> {
    if !matches!(v.scope, Scoped::None) {
        return None;
    }
    Q::of(&t.at_hint(v)?.value)
}

#[inline(always)]
pub fn binary<'a>(op: BinOp, a: Q<'a>, b: Q<'a>) -> Option<Q<'a>> {
    if let (Q::Int(x), Q::Int(y)) = (a, b) {
        if let Some(q) = ints(op, x, y) {
            return Some(q);
        }
    }
    match op {
        BinOp::Cmp(k, cs) => compare(k, cs, Packed::new(a), Packed::new(b)).map(Q::Bool),
        _ => arith(op, Packed::new(a), Packed::new(b)).map(Packed::open),
    }
}

fn arith<'a>(op: BinOp, a: Packed<'a>, b: Packed<'a>) -> Option<Packed<'a>> {
    calculate(op, a.open().widen(), b.open().widen()).map(Packed::new)
}

#[inline(always)]
fn calculate<'a>(op: BinOp, a: Q<'a>, b: Q<'a>) -> Option<Q<'a>> {
    use Q::*;
    // One fraction makes the whole calculation one.
    let f = |q| match q {
        Int(n) => Some(n as f64),
        Long(n) => Some(n as f64),
        Double(n) => Some(n),
        _ => None,
    };
    if let (Double(_), _) | (_, Double(_)) = (a, b) {
        let (x, y) = (f(a)?, f(b)?);
        return Some(Double(match op {
            BinOp::Add => x + y,
            BinOp::Sub => x - y,
            BinOp::Mul => x * y,
            BinOp::Div => x / y,
            BinOp::Rem => x % y,
            _ => return None,
        }));
    }
    match (a, b) {
        (Int(x), Int(y)) => match op {
            BinOp::Div if y != 0 => match x.checked_rem(y)? {
                0 => Some(Int(x / y)),
                _ => Some(Double(x as f64 / y as f64)),
            },
            BinOp::Shl => Some(Int(x.wrapping_shl(y as u32))),
            BinOp::Shr => Some(Int(x.wrapping_shr(y as u32))),
            BinOp::Xor => None,
            // Small operands arrive here after they have been widened.
            _ => ints(op, x, y),
        },
        (Long(_), Int(_)) | (Int(_), Long(_)) | (Long(_), Long(_)) => {
            let n = |q| match q {
                Int(n) => n as i64,
                Long(n) => n,
                _ => 0,
            };
            let (x, y) = (n(a), n(b));
            Some(Long(match op {
                BinOp::Add => x.checked_add(y)?,
                BinOp::Sub => x.checked_sub(y)?,
                BinOp::Mul => x.checked_mul(y)?,
                BinOp::Rem if y > 0 => x % y,
                BinOp::Div if y > 0 && x % y == 0 => x / y,
                BinOp::BAnd => x & y,
                BinOp::BOr => x | y,
                BinOp::BXor => x ^ y,
                _ => return None,
            }))
        }
        _ => None,
    }
}

/// A comparison with a truth value as its result.
#[inline(always)]
pub fn holds(k: CmpKind, cs: bool, a: Q, b: Q) -> Option<bool> {
    if let (Q::Int(x), Q::Int(y)) = (a, b) {
        if let Some(Q::Bool(b)) = ints(BinOp::Cmp(k, cs), x, y) {
            return Some(b);
        }
    }
    compare(k, cs, Packed::new(a), Packed::new(b))
}

fn compare(k: CmpKind, cs: bool, a: Packed, b: Packed) -> Option<bool> {
    let (a, b) = (a.open(), b.open());
    use std::cmp::Ordering::*;
    use CmpKind::*;
    if !matches!(k, Eq | Ne | Lt | Le | Gt | Ge) {
        return None;
    }
    let same = matches!(k, Eq | Ne);
    let null = |q: Q| matches!(q, Q::Ref(Value::Null));
    if same && (null(a) || null(b)) {
        let hit = match (a, b) {
            (Q::Ref(Value::Null), b) => null(b),
            // Collections are filtered and classes may define `Equals`.
            (Q::Ref(Value::Array(_) | Value::Native(_) | Value::Obj(_)), _) => return None,
            _ => false,
        };
        return Some(hit == (k == Eq));
    }
    if let (true, Q::Ref(Value::Str(x)), Q::Ref(Value::Str(y))) = (same, a, b) {
        return Some((if cs { x == y } else { eq_ci(x, y) }) == (k == Eq));
    }
    // "Not a number" is only unequal.
    let nan = Some(k == Ne);
    let o = match (a.widen(), b.widen()) {
        (Q::Int(x), Q::Int(y)) => x.cmp(&y),
        (Q::Bool(x), Q::Bool(y)) => x.cmp(&y),
        (Q::Long(x), Q::Long(y)) => x.cmp(&y),
        (Q::Long(x), Q::Int(y)) => x.cmp(&(y as i64)),
        (Q::Int(x), Q::Long(y)) => (x as i64).cmp(&y),
        (Q::Double(x), Q::Double(y)) => match x.partial_cmp(&y) {
            Some(o) => o,
            None => return nan,
        },
        (Q::Double(x), Q::Int(y)) => match x.partial_cmp(&(y as f64)) {
            Some(o) => o,
            None => return nan,
        },
        (Q::Int(x), Q::Double(y)) => match (x as f64).partial_cmp(&y) {
            Some(o) => o,
            None => return nan,
        },
        // Letters sort by language, so only their equality is simple.
        (Q::Char(x), Q::Char(y)) if same => letters(x, y, cs),
        (Q::Char(x), Q::Ref(Value::Str(y))) if same => {
            let mut c = y.chars();
            match (c.next(), c.next()) {
                (Some(y), None) => letters(x, y, cs),
                _ => Less,
            }
        }
        (Q::Ref(Value::Str(x)), Q::Ref(Value::Str(y))) => crate::text::compare(x, y, !cs),
        _ => return None,
    };
    Some(match k {
        Eq => o == Equal,
        Ne => o != Equal,
        Lt => o == Less,
        Le => o != Greater,
        Gt => o == Greater,
        _ => o != Less,
    })
}

fn letters(x: char, y: char, cs: bool) -> std::cmp::Ordering {
    if x == y || !cs && fold(x) == fold(y) {
        std::cmp::Ordering::Equal
    } else {
        std::cmp::Ordering::Less
    }
}

#[inline]
pub fn index<'a>(o: Q<'a>, i: Q<'a>) -> Option<Q<'a>> {
    let Q::Ref(o) = o else { return None };
    match (o, i) {
        (Value::Array(a), Q::Int(i)) => {
            let v = unsafe { peek(&a.items) }?;
            let k = if i < 0 { i as i64 + v.len() as i64 } else { i as i64 };
            Q::of(v.get(usize::try_from(k).ok()?)?)
        }
        (Value::Str(s), Q::Int(i)) => {
            let head = s.as_bytes().get(..=usize::try_from(i).ok()?)?;
            head.is_ascii().then(|| Q::Char(head[i as usize] as char))
        }
        (Value::Hash(h), Q::Ref(Value::Str(k))) => Q::of(unsafe { peek(&h.map) }?.get(&StrKey(k, h.ci))?),
        (Value::Hash(h), Q::Int(k)) if h.kind == HashKind::Hashtable => Q::of(unsafe { peek(&h.map) }?.get(&HKey { v: Value::Int(k), ci: h.ci })?),
        _ => None,
    }
}

#[inline]
pub fn member<'a>(o: Q<'a>, n: &str) -> Option<Q<'a>> {
    let Q::Ref(o) = o else { return None };
    match o {
        Value::Obj(x) => match unsafe { peek(&x.members) }?.get(n)? {
            Member::Note(v) | Member::Prop(v) => Q::of(v),
            _ => None,
        },
        Value::Array(a) if n.eq_ignore_ascii_case("Count") || a.kind == ArrKind::Array && n.eq_ignore_ascii_case("Length") => Some(Q::Int(unsafe { peek(&a.items) }?.len() as i32)),
        Value::Str(s) if n.eq_ignore_ascii_case("Length") => Some(Q::Int(crate::text::utf16_len(s) as i32)),
        Value::Hash(h) => Q::of(unsafe { peek(&h.map) }?.get(&StrKey(n, h.ci))?),
        _ => None,
    }
}

/// The ends of the number types, as in `[int]::MaxValue`, and `[math]::PI`.
pub fn limit<'a>(t: &Ty, n: &str) -> Option<Q<'a>> {
    if let Ty::Named(c) = t {
        return (n.eq_ignore_ascii_case("PI") && &**c == "System.Math").then_some(Q::Double(std::f64::consts::PI));
    }
    let max = n.eq_ignore_ascii_case("MaxValue");
    if !max && !n.eq_ignore_ascii_case("MinValue") {
        return None;
    }
    Some(match t {
        Ty::Int => Q::Int(if max { i32::MAX } else { i32::MIN }),
        Ty::Long => Q::Long(if max { i64::MAX } else { i64::MIN }),
        Ty::Double => Q::Double(if max { f64::MAX } else { f64::MIN }),
        _ => return None,
    })
}

fn cast<'a>(t: &Ty, q: Q<'a>) -> Option<Q<'a>> {
    Some(match (t, q.widen()) {
        (Ty::Int, q @ Q::Int(_)) | (Ty::Long, q @ Q::Long(_)) | (Ty::Double, q @ Q::Double(_)) | (Ty::Char, q @ Q::Char(_)) => q,
        (Ty::String, q @ Q::Ref(Value::Str(_))) => q,
        (Ty::Bool, q) => match q {
            Q::Ref(Value::Str(_) | Value::Null) | Q::Int(_) | Q::Bool(_) => Q::Bool(q.truthy()),
            _ => return None,
        },
        (Ty::Int, Q::Double(d)) => {
            let r = num::round_even(d);
            if !(r >= i32::MIN as f64 && r <= i32::MAX as f64) {
                return None;
            }
            Q::Int(r as i32)
        }
        (Ty::Int, Q::Long(n)) => Q::Int(i32::try_from(n).ok()?),
        (Ty::Int, Q::Char(c)) => Q::Int(c as i32),
        (Ty::Int, Q::Ref(Value::Str(s))) => {
            let b = s.as_bytes();
            if b.is_empty() || b.len() > 9 || !b.iter().all(u8::is_ascii_digit) {
                return None;
            }
            Q::Int(b.iter().fold(0, |n, c| n * 10 + (c - b'0') as i32))
        }
        (Ty::Long, Q::Int(n)) => Q::Long(n as i64),
        (Ty::Double, Q::Int(n)) => Q::Double(n as f64),
        (Ty::Char, Q::Int(n)) => Q::Char(char::from_u32(u32::try_from(n).ok()?).filter(|c| (*c as u32) < 0xffff)?),
        _ => return None,
    })
}

/// Like `quick`, with ownership and with joined text.
#[inline]
pub fn quick_value(t: &RefCell<VarTable>, e: &Expr) -> Option<Value> {
    let t = unsafe { peek(t) }?;
    if let ExprKind::Binary(op @ BinOp::Add, l, r) = &e.kind {
        let (a, b) = (quick(t, l)?, quick(t, r)?);
        return match a {
            Q::Ref(Value::Str(s)) => join(s, b),
            a => binary(*op, a, b).map(Q::value),
        };
    }
    match &e.kind {
        ExprKind::Expand(p) => expand(t, p),
        ExprKind::Comma(v) => list(t, v),
        _ => quick(t, e).map(Q::value),
    }
}

/// The truth of an expression that is at hand.
#[inline]
pub fn quick_bool(t: &RefCell<VarTable>, e: &Expr) -> Option<bool> {
    quick(unsafe { peek(t) }?, e).map(Q::truthy)
}

#[inline(never)]
pub fn join(a: &str, b: Q) -> Option<Value> {
    let mut buf = [0; 12];
    let b = match b {
        Q::Ref(Value::Str(s)) => &**s,
        Q::Int(n) => digits(n, &mut buf),
        _ => return None,
    };
    let n = a.len() + b.len();
    if n >= 1 << 28 {
        return None;
    }
    let mut o: Rc<[u8]> = std::iter::repeat_n(0, n).collect();
    let (x, y) = Rc::get_mut(&mut o)?.split_at_mut(a.len());
    x.copy_from_slice(a.as_bytes());
    y.copy_from_slice(b.as_bytes());
    // SAFETY: two pieces of valid text one after the other; `str` and `[u8]`
    // have the same layout.
    Some(Value::Str(unsafe { Rc::from_raw(Rc::into_raw(o) as *const str) }))
}

/// `"text $a"`
#[inline(never)]
fn expand(t: &VarTable, parts: &[StrPart]) -> Option<Value> {
    let mut o = Text::new();
    for p in parts {
        match p {
            StrPart::Lit(l) => o.push(l),
            StrPart::Expr(e) => o.add(quick(t, e)?)?,
        }
    }
    Some(o.value())
}

/// Text under construction. As long as it is short it needs no memory of its
/// own, only that of the result.
struct Text {
    small: [u8; 120],
    len: usize,
    big: String,
}

impl Text {
    #[inline(always)]
    fn new() -> Self {
        Text { small: [0; 120], len: 0, big: String::new() }
    }
    #[inline]
    fn push(&mut self, s: &str) {
        let end = self.len + s.len();
        if self.big.is_empty() {
            if let Some(d) = self.small.get_mut(self.len..end) {
                d.copy_from_slice(s.as_bytes());
                self.len = end;
                return;
            }
            self.big = String::with_capacity(end * 2);
            self.big.push_str(std::str::from_utf8(&self.small[..self.len]).unwrap_or_default());
        }
        self.big.push_str(s);
    }
    #[inline]
    fn add(&mut self, q: Q) -> Option<()> {
        match q {
            Q::Ref(Value::Str(s)) => self.push(s),
            Q::Int(n) => self.push(digits(n, &mut [0; 12])),
            _ => return None,
        }
        Some(())
    }
    fn value(self) -> Value {
        if self.big.is_empty() {
            Value::str(std::str::from_utf8(&self.small[..self.len]).unwrap_or_default())
        } else {
            Value::string(self.big)
        }
    }
}

/// The decimal digits of a number.
pub fn digits(n: i32, buf: &mut [u8; 12]) -> &str {
    let mut u = n.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if n < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    std::str::from_utf8(&buf[i..]).unwrap_or_default()
}

/// The value as a variable or element of the declared type takes it, if that
/// needs no real conversion. The value comes back otherwise.
#[inline]
pub fn suit(t: &Ty, v: Value) -> Result<Value, Value> {
    match (t, &v) {
        (_, Value::Empty) => Err(v),
        (Ty::Object, _) | (Ty::Int, Value::Int(_)) | (Ty::Bool, Value::Bool(_)) | (Ty::Double, Value::Double(_)) | (Ty::String, Value::Str(_)) | (Ty::Long, Value::Long(_)) | (Ty::Byte, Value::Byte(_)) | (Ty::Char, Value::Char(_)) => Ok(v),
        (Ty::Long, Value::Int(n)) => Ok(Value::Long(*n as i64)),
        (Ty::Double, Value::Int(n)) => Ok(Value::Double(*n as f64)),
        (Ty::Byte, Value::Int(n)) => match u8::try_from(*n) {
            Ok(n) => Ok(Value::Byte(n)),
            Err(_) => Err(v),
        },
        _ => Err(v),
    }
}

/// What a place accepts.
#[derive(Clone, Copy)]
pub enum Limits<'a> {
    None,
    Var(&'a VarOpts),
    Type(&'a Ty),
}

impl<'a> Limits<'a> {
    #[inline(always)]
    pub fn of(o: &'a Option<Box<VarOpts>>) -> Self {
        match o {
            None => Limits::None,
            Some(o) => Limits::Var(o),
        }
    }
    /// Whether nothing but the type matters.
    #[inline(always)]
    pub fn open(self) -> bool {
        match self {
            Limits::Var(o) => !o.readonly && !o.constant && o.validate.is_empty(),
            _ => true,
        }
    }
    /// The declared type, `None` for a place that takes nothing the short way.
    #[inline(always)]
    fn ty(self) -> Option<&'a Ty> {
        match self {
            Limits::None => Some(&Ty::Object),
            Limits::Type(t) => Some(t),
            Limits::Var(_) if !self.open() => None,
            Limits::Var(o) => Some(o.ty.as_ref().unwrap_or(&Ty::Object)),
        }
    }
}

/// The new content of a place: something at hand or a value of its own.
pub trait Content: Sized {
    fn change(self, slot: &mut Value, limits: Limits, op: Option<BinOp>) -> Result<(), Self>;
    /// Replaces a number by one of the same kind.
    fn refill(&self, _slot: &mut Value) -> bool {
        false
    }
}

impl Content for Q<'static> {
    #[inline(always)]
    fn refill(&self, slot: &mut Value) -> bool {
        self.fill(slot)
    }
    #[inline(always)]
    fn change(self, slot: &mut Value, limits: Limits, op: Option<BinOp>) -> Result<(), Self> {
        let n = match op {
            None => self,
            Some(op) => {
                if let (Value::Str(s), BinOp::Add) = (&*slot, op) {
                    return join(s, self).ok_or(self)?.change(slot, limits, None).map_err(|_| self);
                }
                match Q::of(slot).and_then(|x| binary(op, x, self)).and_then(Q::scalar) {
                    Some(n) => n,
                    None => return Err(self),
                }
            }
        };
        if limits.open() && n.fill(slot) {
            return Ok(());
        }
        let Some(t) = limits.ty() else { return Err(self) };
        *slot = match t {
            Ty::Object => n.value(),
            t => suit(t, n.value()).map_err(|_| self)?,
        };
        Ok(())
    }
}

impl Content for Value {
    #[inline]
    fn change(self, slot: &mut Value, limits: Limits, op: Option<BinOp>) -> Result<(), Self> {
        let v = match (op, &*slot, Q::of(&self)) {
            (None, ..) => self,
            (Some(BinOp::Add), Value::Str(s), Some(b)) => match join(s, b) {
                Some(n) => return n.change(slot, limits, None).map_err(|_| self),
                None => return Err(self),
            },
            _ => return Err(self),
        };
        if let Limits::None = limits {
            *slot = v;
            return Ok(());
        }
        match limits.ty() {
            Some(t) => *slot = suit(t, v)?,
            None => return Err(v),
        }
        Ok(())
    }
}

/// What an element or property belongs to.
enum Whole {
    Array(Rc<PsArray>, usize),
    Text(Rc<PsHash>, Rc<str>),
    Number(Rc<PsHash>, i32),
    Object(Rc<PsObject>, Rc<str>),
}

fn whole(t: &VarTable, e: &Expr) -> Option<Whole> {
    let plain = |h: &PsHash| h.kv.is_none();
    match &e.kind {
        ExprKind::Index { obj, idx, .. } => {
            let Q::Ref(o) = quick(t, obj)? else { return None };
            match (o, quick(t, idx)?) {
                (Value::Array(a), Q::Int(i)) => Some(Whole::Array(a.clone(), usize::try_from(i).ok()?)),
                (Value::Hash(h), Q::Ref(Value::Str(k))) if plain(h) => Some(Whole::Text(h.clone(), k.clone())),
                (Value::Hash(h), Q::Int(k)) if plain(h) && h.kind == HashKind::Hashtable => Some(Whole::Number(h.clone(), k)),
                _ => None,
            }
        }
        ExprKind::Member { obj, name, is_static: false, .. } => {
            let MemberName::Const(n) = &**name else { return None };
            let Q::Ref(o) = quick(t, obj)? else { return None };
            match o {
                Value::Obj(x) => Some(Whole::Object(x.clone(), n.clone())),
                Value::Hash(h) if plain(h) => Some(Whole::Text(h.clone(), n.clone())),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Changes a property that an object has already.
#[inline]
fn change_member<C: Content>(x: &PsObject, n: &str, op: Option<BinOp>, v: C) -> Result<(), C> {
    let Ok(mut m) = x.members.try_borrow_mut() else { return Err(v) };
    let Some(i) = m.find(n) else { return Err(v) };
    match (&mut m.0[i].1, &x.class) {
        (Member::Note(slot), _) | (Member::Prop(slot), None) => v.change(slot, Limits::None, op),
        (Member::Prop(slot), Some(c)) => {
            if op.is_none() && !c.checked && v.refill(slot) {
                return Ok(());
            }
            let mut c = Some(c);
            while let Some(d) = c {
                if let Some(p) = d.props.iter().find(|p| eq_ci(&p.name, n)) {
                    return if p.validate.is_empty() { v.change(slot, Limits::Type(&p.ty), op) } else { Err(v) };
                }
                c = d.base.as_ref();
            }
            Err(v)
        }
        _ => Err(v),
    }
}

/// `$o.n = 1` for an object at hand.
#[inline]
pub fn put_member(o: Q, n: &str, op: Option<BinOp>, q: Q) -> bool {
    match (o, q.scalar()) {
        (Q::Ref(Value::Obj(x)), Some(q)) => change_member(x, n, op, q).is_ok(),
        _ => false,
    }
}

/// Changes an element or a property in place. New keys, conversions and
/// everything that might fail are left to the interpreter.
pub fn change_part<C: Content>(t: &RefCell<VarTable>, target: &Expr, op: Option<BinOp>, v: C) -> Result<(), C> {
    // Own the container: from here on nothing points into the variables.
    let Some(w) = unsafe { peek(t) }.and_then(|t| whole(t, target)) else { return Err(v) };
    match w {
        Whole::Array(a, i) => match a.items.try_borrow_mut() {
            Ok(mut items) => match items.get_mut(i) {
                Some(slot) => v.change(slot, Limits::Type(&a.elem), op),
                None => Err(v),
            },
            Err(_) => Err(v),
        },
        Whole::Text(h, k) => match h.map.try_borrow_mut() {
            Ok(mut m) => match m.get_mut(&StrKey(&k, h.ci)) {
                Some(slot) => v.change(slot, Limits::None, op),
                None => Err(v),
            },
            Err(_) => Err(v),
        },
        Whole::Number(h, k) => match h.map.try_borrow_mut() {
            Ok(mut m) => match m.get_mut(&HKey { v: Value::Int(k), ci: h.ci }) {
                Some(slot) => v.change(slot, Limits::None, op),
                None => Err(v),
            },
            Err(_) => Err(v),
        },
        Whole::Object(x, n) => change_member(&x, &n, op, v),
    }
}

/// Runs a frequent statement in one go: a step or an assignment of a number,
/// letter or truth value. `false` means that nothing has happened yet.
#[inline(always)]
pub fn run(t: &RefCell<VarTable>, s: &Stmt) -> bool {
    match single(s) {
        Some(e) => match &e.kind {
            ExprKind::IncDec { target, delta, .. } => step(t, target, *delta),
            ExprKind::Assign { target, op, value } => assign(t, target, *op, value),
            _ => false,
        },
        None => false,
    }
}

fn step(t: &RefCell<VarTable>, target: &Expr, delta: i32) -> bool {
    if let (ExprKind::Var(r), Ok(mut t)) = (&target.kind, t.try_borrow_mut()) {
        if let (Scoped::None, Some(Var { value: Value::Int(n), opts, .. })) = (&r.scope, t.at_hint_mut(r)) {
            if let (Some(x), true) = (n.checked_add(delta), Limits::of(opts).open()) {
                *n = x;
                return true;
            }
        }
    }
    step_deep(t, target, delta)
}

#[inline(never)]
fn step_deep(t: &RefCell<VarTable>, target: &Expr, delta: i32) -> bool {
    change_place(t, target, Some(BinOp::Add), Q::Int(delta)).is_ok()
}

fn assign(t: &RefCell<VarTable>, target: &Expr, op: AssignOp, value: &Stmt) -> bool {
    // `$x = 1`, `$x = $y`
    if let (ExprKind::Var(r), AssignOp::Set, Some(e), Ok(mut t)) = (&target.kind, op, single(value), t.try_borrow_mut()) {
        if let (Some(q), Scoped::None) = (leaf(&t, e).and_then(Q::scalar), &r.scope) {
            if let Some(Var { value, opts, .. }) = t.at_hint_mut(r) {
                if Limits::of(opts).open() && q.fill(value) {
                    return true;
                }
            }
        }
    }
    assign_deep(t, target, op, value)
}

#[inline(never)]
fn assign_deep(t: &RefCell<VarTable>, target: &Expr, op: AssignOp, value: &Stmt) -> bool {
    let op = match op {
        AssignOp::Set => None,
        AssignOp::Op(b) => Some(b),
        AssignOp::Coalesce => return false,
    };
    let Some(e) = single(value) else { return false };
    if !e.luck.good() {
        return false;
    }
    let Some(vars) = (unsafe { peek(t) }) else { return false };
    let done = match quick(vars, e) {
        Some(Q::Ref(v)) => {
            let v = v.clone();
            change_place(t, target, op, v).is_ok()
        }
        Some(q) => match (q.scalar(), &target.kind) {
            (Some(q), ExprKind::Var(r)) => change_var(t, r, op, q).is_ok(),
            (Some(q), ExprKind::Index { obj, idx, .. }) => item(t, obj, idx, op, q) || change_place(t, target, op, q).is_ok(),
            (Some(q), _) => change_place(t, target, op, q).is_ok(),
            _ => false,
        },
        None => match &e.kind {
            ExprKind::Expand(p) => match expand(vars, p) {
                Some(v) => change_place(t, target, op, v).is_ok(),
                None => return missed(e),
            },
            ExprKind::Comma(v) => match list(vars, v) {
                Some(v) => change_place(t, target, op, v).is_ok(),
                None => return missed(e),
            },
            ExprKind::Binary(BinOp::Add, l, r) => match text(vars, l, r) {
                Some(v) => change_place(t, target, op, v).is_ok(),
                None => return missed(e),
            },
            _ => return missed(e),
        },
    };
    e.luck.hit();
    done
}

/// Puts a number into an array that a variable holds.
#[inline(never)]
fn item(t: &RefCell<VarTable>, obj: &Expr, idx: &Expr, op: Option<BinOp>, q: Q<'static>) -> bool {
    let Some(t) = (unsafe { peek(t) }) else { return false };
    let (Some(o), Some(i)) = (leaf(t, obj), quick(t, idx)) else { return false };
    put_item(o, i, op, q)
}

/// `$a[1] = 2` for an array at hand.
#[inline(always)]
pub fn put_item(o: Q, i: Q, op: Option<BinOp>, q: Q) -> bool {
    match o {
        Q::Ref(Value::Array(a)) => put_element(a, i, op, q),
        Q::Ref(Value::Hash(h)) => put_entry(h, i, op, q),
        _ => false,
    }
}

/// `$h['a'] = 1` for a key that exists.
#[inline(never)]
fn put_entry(h: &PsHash, k: Q, op: Option<BinOp>, q: Q) -> bool {
    let (Some(q), true, Ok(mut m)) = (q.scalar(), h.kv.is_none(), h.map.try_borrow_mut()) else { return false };
    let slot = match k {
        Q::Ref(Value::Str(k)) => m.get_mut(&StrKey(k, h.ci)),
        Q::Int(k) if h.kind == HashKind::Hashtable => m.get_mut(&HKey { v: Value::Int(k), ci: h.ci }),
        _ => None,
    };
    slot.is_some_and(|s| q.change(s, Limits::None, op).is_ok())
}

#[inline(always)]
fn put_element(a: &PsArray, i: Q, op: Option<BinOp>, q: Q) -> bool {
    let (Q::Int(i), Some(q)) = (i, q.scalar()) else { return false };
    let Ok(mut items) = a.items.try_borrow_mut() else { return false };
    let Some(slot) = items.get_mut(i as usize).filter(|_| i >= 0) else { return false };
    let n = match op {
        None => q,
        Some(op) => match Q::of(slot).and_then(|x| binary(op, x, q)).and_then(Q::scalar) {
            Some(n) => n,
            None => return false,
        },
    };
    if n.fill(slot) {
        return true;
    }
    if !matches!(a.elem, Ty::Object) || !matches!(slot, Value::Null | Value::Int(_) | Value::Long(_) | Value::Double(_) | Value::Bool(_) | Value::Char(_) | Value::Str(_)) {
        return false;
    }
    *slot = n.value();
    true
}

/// `1, 2, $x`
#[inline(never)]
fn list(t: &VarTable, v: &[Expr]) -> Option<Value> {
    let mut o = Vec::with_capacity(v.len());
    for e in v {
        o.push(quick(t, e)?.value());
    }
    Some(Value::array(o))
}

#[inline(always)]
fn missed(e: &Expr) -> bool {
    e.luck.miss();
    false
}

#[inline(never)]
fn text(t: &VarTable, l: &Expr, r: &Expr) -> Option<Value> {
    match quick(t, l)? {
        Q::Ref(Value::Str(s)) => join(s, quick(t, r)?),
        _ => None,
    }
}

/// Changes a variable, element or property in place, if it is at hand and
/// takes the value as it is. Gives the operand back otherwise.
#[inline]
pub fn change_place<C: Content>(t: &RefCell<VarTable>, target: &Expr, op: Option<BinOp>, v: C) -> Result<(), C> {
    if let ExprKind::Var(r) = &target.kind {
        return change_var(t, r, op, v);
    }
    if !target.luck.good() {
        return Err(v);
    }
    let r = change_part(t, target, op, v);
    if r.is_ok() {
        target.luck.hit();
    } else {
        target.luck.miss();
    }
    r
}

#[inline(always)]
pub fn change_var<C: Content>(t: &RefCell<VarTable>, r: &VarRef, op: Option<BinOp>, v: C) -> Result<(), C> {
    if !matches!(r.scope, Scoped::None) {
        return Err(v);
    }
    let Ok(mut t) = t.try_borrow_mut() else { return Err(v) };
    match t.at_hint_mut(r) {
        Some(Var { value, opts, .. }) => v.change(value, Limits::of(opts), op),
        None => Err(v),
    }
}

/// Kinds of expressions that `quick` can evaluate.
pub fn knows(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Cast(..) | ExprKind::Not(_) | ExprKind::And(..) | ExprKind::Or(..) | ExprKind::Ternary(_) | ExprKind::Unary(UnOp::Neg, _) | ExprKind::Member { is_static: true, .. } | ExprKind::Call { is_static: true, .. } => true,
        ExprKind::Binary(op, ..) => matches!(op, BinOp::Is | BinOp::IsNot),
        ExprKind::SubExpr(b) => b.len() == 1,
        _ => false,
    }
}

/// Changes an element or a property to a value at hand.
#[inline]
pub fn put(t: &RefCell<VarTable>, target: &Expr, op: Option<BinOp>, q: Q) -> bool {
    match (q.scalar(), &target.kind) {
        (Some(q), ExprKind::Index { obj, idx, .. }) => item(t, obj, idx, op, q) || change_part(t, target, op, q).is_ok(),
        (Some(q), _) => change_part(t, target, op, q).is_ok(),
        (None, _) => {
            let v = q.value();
            change_part(t, target, op, v).is_ok()
        }
    }
}

/// Puts a new list into a variable. An old one of the same length that nobody
/// else holds is used again.
#[inline]
pub fn put_list(slot: &mut Value, limits: Limits, v: &[Q]) -> bool {
    // Something that is no plain number may be part of the old list.
    if let (Limits::None, Value::Array(a), true) = (limits, &mut *slot, v.iter().all(|q| !matches!(q, Q::Ref(_)))) {
        if let Some(PsArray { kind: ArrKind::Array, elem: Ty::Object, items }) = Rc::get_mut(a) {
            let items = items.get_mut();
            if items.len() == v.len() {
                for (o, q) in items.iter_mut().zip(v) {
                    if !q.fill(o) {
                        *o = q.value();
                    }
                }
                return true;
            }
        }
    }
    Value::array(v.iter().map(|q| q.value()).collect()).change(slot, limits, None).is_ok()
}

/// `'{0:d3}-{1}' -f $i, 'a'` for text and whole numbers without a width.
pub fn format(f: Q, args: &[Q]) -> Option<Value> {
    let Q::Ref(Value::Str(f)) = f else { return None };
    let c = f.as_bytes();
    let mut o = Text::new();
    let mut i = 0;
    while i < c.len() {
        let n = c[i..].iter().position(|b| matches!(b, b'{' | b'}')).unwrap_or(c.len() - i);
        if n > 0 {
            o.push(&f[i..i + n]);
            i += n;
            continue;
        }
        let (a, min, len) = match c[i..] {
            [b'{', b'{', ..] | [b'}', b'}', ..] => {
                o.push(&f[i..i + 1]);
                i += 2;
                continue;
            }
            [b'{', a, b'}', ..] => (a, 0, 3),
            [b'{', a, b':', b'd' | b'D', b'}', ..] => (a, 0, 5),
            [b'{', a, b':', b'd' | b'D', m @ b'0'..=b'9', b'}', ..] => (a, (m - b'0') as usize, 6),
            _ => return None,
        };
        match *args.get(a.checked_sub(b'0')? as usize)? {
            Q::Int(n) if n >= 0 || min == 0 => {
                let mut buf = [0; 12];
                let t = digits(n, &mut buf);
                o.push(&"000000000"[..min.saturating_sub(t.len())]);
                o.push(t);
            }
            q @ Q::Ref(Value::Str(_)) => o.add(q)?,
            _ => return None,
        }
        i += len;
    }
    Some(o.value())
}

/// `$a[$i..$j]` for elements that all exist.
pub fn slice(o: Q, from: Q, to: Q) -> Option<Value> {
    let (Q::Ref(Value::Array(a)), Q::Int(x), Q::Int(y)) = (o, from, to) else { return None };
    let items = a.items.try_borrow().ok()?;
    let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
    Some(Value::array(if x <= y { items.get(x..=y)?.to_vec() } else { items.get(y..=x)?.iter().rev().cloned().collect() }))
}

/// `$b.Append($x)` of a `StringBuilder`.
pub fn append(o: Q, q: Q) -> bool {
    let Q::Ref(Value::Native(n)) = o else { return false };
    let Some(b) = n.downcast::<crate::dotnet::text::StringBuilder>() else { return false };
    if n.0.extra.borrow().is_some() {
        return false;
    }
    let Ok(mut b) = b.0.try_borrow_mut() else { return false };
    match q {
        Q::Ref(Value::Str(s)) => b.push_str(s),
        Q::Char(c) => b.push(c),
        Q::Int(n) => b.push_str(digits(n, &mut [0; 12])),
        _ => return false,
    }
    true
}
