//! Comparison and arithmetic on dynamic values.

use crate::error::{runtime, throw};
use crate::num;
use crate::text;
use crate::value::*;
use num_bigint::BigInt;
use num_traits::{ToPrimitive, Zero};
use rust_decimal::Decimal;
use std::cmp::Ordering;
use std::rc::Rc;

fn num_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    use Value::*;
    if let (Int(x), Int(y)) = (a, b) {
        return Some(x.cmp(y));
    }
    if matches!(a, Decimal(_)) || matches!(b, Decimal(_)) {
        if let (Some(x), Some(y)) = (num::to_decimal(a), num::to_decimal(b)) {
            return Some(x.cmp(&y));
        }
        return num::to_f64(a)?.partial_cmp(&num::to_f64(b)?);
    }
    if matches!(a, Double(_) | Single(_)) || matches!(b, Double(_) | Single(_)) {
        return num::to_f64(a)?.partial_cmp(&num::to_f64(b)?);
    }
    if matches!(a, Big(_)) || matches!(b, Big(_)) {
        return Some(num::to_big(a)?.cmp(&num::to_big(b)?));
    }
    match (a.as_i64(), b.as_i64()) {
        (Some(x), Some(y)) => Some(x.cmp(&y)),
        _ => Some(num::to_big(a)?.cmp(&num::to_big(b)?)),
    }
}

/// Converts the right operand to a number for a numeric left operand.
fn as_num(v: &Value) -> Option<Value> {
    match v {
        v if v.is_number() => Some(v.clone()),
        Value::Bool(b) => Some(Value::Int(*b as i32)),
        Value::Char(c) => Some(Value::Int(*c as i32)),
        Value::Enum(_, n) => Some(Value::int(*n)),
        Value::Null | Value::Empty => Some(Value::Int(0)),
        Value::Str(s) => num::parse_loose(s),
        Value::Obj(_) => as_num_base(v),
        _ => None,
    }
}
fn as_num_base(v: &Value) -> Option<Value> {
    let b = v.unwrap_base();
    if matches!(b, Value::Obj(_)) {
        None
    } else {
        as_num(&b)
    }
}

/// `-eq` on two scalars.
pub fn equals(a: &Value, b: &Value, cs: bool) -> bool {
    use Value::*;
    match (a, b) {
        (Int(x), Int(y)) => x == y,
        (Str(x), Str(y)) => {
            if cs {
                x == y
            } else {
                eq_ci(x, y)
            }
        }
        (Null | Empty, b) => b.is_null(),
        (_, Null | Empty) => false,
        (Str(x), b) => {
            let y = b.to_ps_str();
            if cs {
                **x == *y
            } else {
                eq_ci(x, &y)
            }
        }
        (a, Obj(_)) if !matches!(a, Obj(_)) && !matches!(b.unwrap_base(), Obj(_)) => equals(a, &b.unwrap_base(), cs),
        (Char(x), Char(y)) => x == y || !cs && fold(*x) == fold(*y),
        (Char(x), Str(y)) => equals(&Value::string(x.to_string()), &Str(y.clone()), cs),
        (Char(x), b) => as_num(b).is_some_and(|n| num_cmp(&Int(*x as i32), &n) == Some(Ordering::Equal)),
        (Bool(x), b) => *x == b.truthy(),
        (Enum(d, x), Str(s)) => d.parse(s) == Some(*x),
        (Enum(_, x), b) => as_num(b).is_some_and(|n| num_cmp(&Value::Long(*x), &n) == Some(Ordering::Equal)),
        (Date(x), b) => match b {
            Date(y) => x.ticks == y.ticks,
            Str(s) => crate::datetime::parse(s, &crate::culture::invariant()).is_some_and(|y| x.ticks == y.ticks),
            _ => false,
        },
        (Span(x), b) => match b {
            Span(y) => x == y,
            Str(s) => crate::datetime::parse_span(s) == Some(*x),
            b => b.as_i64() == Some(*x),
        },
        (Guid(x), Str(s)) => num::parse_guid(s).is_some_and(|g| g == *x),
        (Type(_), Str(_)) => false,
        (Obj(_), _) | (_, Obj(_)) => {
            if a.same(b) {
                return true;
            }
            let (x, y) = (a.unwrap_base(), b.unwrap_base());
            if matches!((&x, &y), (Obj(_), _) | (_, Obj(_))) {
                if let (Obj(o), Obj(p)) = (&x, &y) {
                    // `[version]`-like records compare by value elsewhere.
                    let _ = (o, p);
                }
                return false;
            }
            equals(&x, &y, cs)
        }
        (Native(x), Native(y)) => a.same(b) || x.compare(&**y) == Some(Ordering::Equal),
        (Native(_), Bool(y)) => a.truthy() == *y,
        (Native(_), Str(s)) => {
            // Compare through the left type's string parser.
            let t = a.to_str();
            eq_ci(&t, s) || crate::types::parse_like(a, s).is_some_and(|v| a.same(&v))
        }
        (a, b) if a.is_number() => as_num(b).is_some_and(|n| num_cmp(a, &n) == Some(Ordering::Equal)),
        _ => a.same(b),
    }
}

/// Whether "not a number" takes part, which is neither smaller nor larger than
/// any other number.
pub fn unordered(a: &Value, b: &Value) -> bool {
    let nan = |v: &Value| match v {
        Value::Double(x) => x.is_nan(),
        Value::Single(x) => x.is_nan(),
        _ => false,
    };
    (nan(a) && as_num(b).is_some()) || (nan(b) && a.is_number())
}

/// Ordering for `-lt`/`-gt`; the left operand decides the comparison type.
pub fn compare(a: &Value, b: &Value, cs: bool) -> R<Ordering> {
    use Value::*;
    let fail = |a: &Value, b: &Value| {
        runtime(
            format!("Could not compare \"{}\" to \"{}\". Error: \"Cannot convert value \"{}\" to type \"{}\".\"", a.to_str(), b.to_str(), b.to_str(), a.type_name()),
            "ComparisonFailure",
        )
    };
    Ok(match (a, b) {
        (Int(x), Int(y)) => x.cmp(y),
        (Str(x), Str(y)) => text::compare(x, y, !cs),
        (Null | Empty, Null | Empty) => Ordering::Equal,
        (Null | Empty, b) => {
            // $null sorts below everything except negative numbers.
            if b.is_number() && num_cmp(b, &Int(0)) == Some(Ordering::Less) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (a, Null | Empty) => {
            if a.is_number() && num_cmp(a, &Int(0)) == Some(Ordering::Less) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Str(x), b) => text::compare(x, &b.to_ps_str(), !cs),
        // A value that only carries extra members counts as the value itself.
        (a, Obj(_)) if !matches!(b.unwrap_base(), Obj(_)) => compare(a, &b.unwrap_base(), cs)?,
        (Bool(x), b) => x.cmp(&b.truthy()),
        (Char(x), Char(y)) => text::compare(&x.to_string(), &y.to_string(), !cs),
        (Char(x), Str(y)) => text::compare(&x.to_string(), y, !cs),
        (Enum(d, x), Str(s)) => match d.parse(s) {
            Some(y) => x.cmp(&y),
            None => return fail(a, b),
        },
        (Enum(_, x), b) => match b.as_i64() {
            Some(y) => x.cmp(&y),
            None => return fail(a, b),
        },
        (Date(x), Date(y)) => x.ticks.cmp(&y.ticks),
        (Date(x), Str(s)) => match crate::datetime::parse(s, &crate::culture::invariant()) {
            Some(y) => x.ticks.cmp(&y.ticks),
            None => return fail(a, b),
        },
        (Span(x), Span(y)) => x.cmp(y),
        (Span(x), Str(s)) => match crate::datetime::parse_span(s) {
            Some(y) => x.cmp(&y),
            None => return fail(a, b),
        },
        // A whole number counts as ticks.
        (Date(crate::datetime::DateTime { ticks: x, .. }) | Span(x), Int(_) | Long(_) | UInt(_)) => x.cmp(&b.as_i64().unwrap_or(0)),
        (Guid(x), Guid(y)) => x.cmp(y),
        (Native(x), Native(y)) => match x.compare(&**y) {
            Some(o) => o,
            None if a.same(b) => Ordering::Equal,
            None => return not_comparable(a),
        },
        (Native(x), Str(s)) => match crate::types::parse_like(a, s) {
            Some(Native(y)) => match x.compare(&*y) {
                Some(o) => o,
                None => return not_comparable(a),
            },
            _ => return not_comparable(a),
        },
        (a, b) if a.is_number() => match as_num(b).and_then(|n| num_cmp(a, &n)) {
            Some(o) => o,
            None => return fail(a, b),
        },
        (Obj(_), _) => {
            let x = a.unwrap_base();
            if matches!(x, Obj(_)) {
                return not_comparable(a);
            }
            compare(&x, &b.unwrap_base(), cs)?
        }
        _ => return not_comparable(a),
    })
}

fn not_comparable<T>(a: &Value) -> R<T> {
    runtime(format!("Cannot compare \"{}\" because it is not IComparable.", a.to_str()), "NotIcomparable")
}

/// Total ordering for sorting: never fails, mixed types fall back to text.
pub fn compare_loose(a: &Value, b: &Value, cs: bool) -> Ordering {
    match (a, b) {
        (Value::Null | Value::Empty, Value::Null | Value::Empty) => Ordering::Equal,
        (Value::Null | Value::Empty, _) => Ordering::Less,
        (_, Value::Null | Value::Empty) => Ordering::Greater,
        _ if unordered(a, b) => {
            // "Not a number" comes before all numbers.
            let nan = |v: &Value| unordered(v, v);
            nan(b).cmp(&nan(a))
        }
        _ => {
            // Numbers and strings mixed: compare as text, as Sort-Object does.
            if a.is_number() != b.is_number() || matches!(a, Value::Str(_)) != matches!(b, Value::Str(_)) {
                return text::compare(&a.to_str(), &b.to_str(), !cs);
            }
            compare(a, b, cs).unwrap_or_else(|_| text::compare(&a.to_str(), &b.to_str(), !cs))
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Rank {
    Int,
    Long,
    ULong,
    Big,
    Double,
    Decimal,
}
fn rank(v: &Value) -> Rank {
    match v {
        Value::Long(_) | Value::UInt(_) => Rank::Long,
        Value::ULong(_) => Rank::ULong,
        Value::Big(_) => Rank::Big,
        Value::Decimal(_) => Rank::Decimal,
        Value::Double(_) | Value::Single(_) => Rank::Double,
        _ => Rank::Int,
    }
}

fn op_name(op: Arith) -> (&'static str, &'static str) {
    match op {
        Arith::Add => ("op_Addition", "+"),
        Arith::Sub => ("op_Subtraction", "-"),
        Arith::Mul => ("op_Multiply", "*"),
        Arith::Div => ("op_Division", "/"),
        Arith::Rem => ("op_Modulus", "%"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

fn no_op<T>(a: &Value, op: Arith) -> R<T> {
    let (n, _) = op_name(op);
    let t = match a {
        Value::Obj(o) if o.is_custom() => "System.Management.Automation.PSObject".into(),
        a => a.type_name(),
    };
    runtime(format!("Method invocation failed because [{t}] does not contain a method named '{n}'."), "MethodNotFound")
}

fn div_zero<T>() -> R<T> {
    let mut e = crate::error::Exception::new("System.Management.Automation.RuntimeException", "Attempted to divide by zero.");
    let mut i = crate::error::Exception::new("System.DivideByZeroException", "Attempted to divide by zero.");
    i.props.push(("HResult".into(), Value::Int(-2147352558)));
    e.inner = Some(Value::native(i));
    Err(Flow::Throw(Rc::new(crate::error::ErrorRecord::from_exception(Value::native(e), "RuntimeException", "NotSpecified", Value::Null))))
}

pub fn numeric(a: &Value, b: &Value, op: Arith) -> R<Value> {
    use Arith::*;
    if let (Value::Int(x), Value::Int(y)) = (a, b) {
        let r = match op {
            Add => x.checked_add(*y),
            Sub => x.checked_sub(*y),
            Mul => x.checked_mul(*y),
            Div => {
                if *y == 0 {
                    return div_zero();
                }
                if x % y != 0 {
                    return Ok(Value::Double(*x as f64 / *y as f64));
                }
                x.checked_div(*y)
            }
            Rem => {
                if *y == 0 {
                    return div_zero();
                }
                x.checked_rem(*y).or(Some(0))
            }
        };
        return Ok(match r {
            Some(v) => Value::Int(v),
            None => int_overflow(*x as i64, *y as i64, op),
        });
    }
    let k = rank(a).max(rank(b));
    match k {
        Rank::Int | Rank::Long => {
            let (x, y) = (a.as_i64().unwrap(), b.as_i64().unwrap());
            if matches!(op, Div | Rem) && y == 0 {
                return div_zero();
            }
            let r = match op {
                Add => x.checked_add(y),
                Sub => x.checked_sub(y),
                Mul => x.checked_mul(y),
                Div if x % y != 0 => return Ok(Value::Double(x as f64 / y as f64)),
                Div => x.checked_div(y),
                Rem => x.checked_rem(y).or(Some(0)),
            };
            Ok(match r {
                Some(v) if k == Rank::Int => i32::try_from(v).map_or(Value::Double(v as f64), Value::Int),
                Some(v) => Value::Long(v),
                None => Value::Double(match op {
                    Add => x as f64 + y as f64,
                    Sub => x as f64 - y as f64,
                    Mul => x as f64 * y as f64,
                    _ => x as f64 / y as f64,
                }),
            })
        }
        Rank::ULong => {
            let (x, y) = (num::to_big(a).unwrap(), num::to_big(b).unwrap());
            if matches!(op, Div | Rem) && y.is_zero() {
                return div_zero();
            }
            let r = match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div if !(&x % &y).is_zero() => return Ok(Value::Double(x.to_f64().unwrap() / y.to_f64().unwrap())),
                Div => x / y,
                Rem => x % y,
            };
            Ok(match r.to_u64() {
                Some(u) => Value::ULong(u),
                None => Value::Double(r.to_f64().unwrap()),
            })
        }
        Rank::Big => {
            let (x, y) = (num::to_big(a).unwrap(), num::to_big(b).unwrap());
            if matches!(op, Div | Rem) && y.is_zero() {
                return div_zero();
            }
            let r: BigInt = match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div => x / y,
                Rem => x % y,
            };
            Ok(Value::Big(Rc::new(r)))
        }
        Rank::Decimal => {
            let of = || throw("System.Management.Automation.RuntimeException", "Value was either too large or too small for a Decimal.", "RuntimeException", "NotSpecified", Value::Null);
            let (Some(x), Some(y)) = (num::to_decimal(a), num::to_decimal(b)) else { return of() };
            if matches!(op, Div | Rem) && y.is_zero() {
                return div_zero();
            }
            let r: Option<Decimal> = match op {
                Add => x.checked_add(y),
                Sub => x.checked_sub(y),
                Mul => x.checked_mul(y),
                Div => x.checked_div(y).map(|d| d.normalize()),
                Rem => x.checked_rem(y),
            };
            match r {
                Some(d) => Ok(Value::Decimal(d)),
                None => of(),
            }
        }
        Rank::Double => {
            let (x, y) = (num::to_f64(a).unwrap(), num::to_f64(b).unwrap());
            let r = match op {
                Add => x + y,
                Sub => x - y,
                Mul => x * y,
                Div => x / y,
                Rem => x % y,
            };
            Ok(Value::Double(r))
        }
    }
}

#[cold]
fn int_overflow(x: i64, y: i64, op: Arith) -> Value {
    let r = match op {
        Arith::Add => x + y,
        Arith::Sub => x - y,
        Arith::Mul => x * y,
        _ => x / y,
    };
    Value::Double(r as f64)
}

/// Refuses results that would not fit: .NET limits text and arrays to about a
/// billion elements, and the memory must be there.
pub fn check_size(count: f64, each: usize) -> R<()> {
    let bytes = count * each as f64;
    if bytes < 268_435_456.0 || count < 1_073_741_791.0 && bytes < crate::native::free_memory() as f64 * 0.8 {
        return Ok(());
    }
    throw("System.OutOfMemoryException", "Exception of type 'System.OutOfMemoryException' was thrown.", "System.OutOfMemoryException", "OperationStopped", Value::Null)
}

pub fn arith(a: &Value, b: &Value, op: Arith) -> R<Value> {
    // Enum values stay what they are; names are fine on the right.
    if let Value::Enum(d, x) = a {
        let y = match b {
            Value::Enum(_, y) => Some(*y),
            Value::Str(s) => d.parse(s),
            Value::Int(y) => Some(*y as i64),
            _ => None,
        };
        let r = y.and_then(|y| match op {
            Arith::Add => x.checked_add(y),
            Arith::Sub => x.checked_sub(y),
            Arith::Mul => x.checked_mul(y),
            _ => None,
        });
        if let Some(r) = r {
            return Ok(Value::Enum(d.clone(), r));
        }
    }
    if a.is_number() && b.is_number() {
        return numeric(a, b, op);
    }
    match (a, op) {
        (Value::Null | Value::Empty, Arith::Add) => return Ok(if matches!(b, Value::Empty) { Value::Null } else { b.clone() }),
        (Value::Null | Value::Empty, Arith::Mul) => return Ok(Value::Null),
        (Value::Null | Value::Empty, _) => return arith(&Value::Int(0), b, op),
        (Value::Str(s), Arith::Add) => {
            let t = b.to_ps_str();
            let mut o = String::with_capacity(s.len() + t.len());
            o.push_str(s);
            o.push_str(&t);
            return Ok(Value::string(o));
        }
        (Value::Str(s), Arith::Mul) => {
            let Some(n) = as_num(b).and_then(|n| num::to_f64(&n)).map(num::round_even) else { return convert_fail(b) };
            if n > i32::MAX as f64 {
                return crate::error::throw_cast(&format!("Cannot convert value \"{n}\" to type \"System.Int32\". Error: \"Value was either too large or too small for an Int32.\""), "Value was either too large or too small for an Int32.", "InvalidCastIConvertible");
            }
            if n < 0.0 {
                return throw("System.ArgumentOutOfRangeException", format!("times ('{n}') must be a non-negative value. (Parameter 'times')\nActual value was {n}."), "System.ArgumentOutOfRangeException", "OperationStopped", Value::Null);
            }
            check_size(n * s.len() as f64, 1)?;
            return Ok(Value::string(s.repeat(n as usize)));
        }
        (Value::Char(c), Arith::Add) => return Ok(Value::string(format!("{c}{}", b.to_str()))),
        (Value::Array(x), Arith::Add) => {
            let mut v = x.items.borrow().clone();
            match b {
                Value::Empty => {}
                Value::Hash(_) => v.push(b.clone()),
                b => match b.enumerate() {
                    Some(e) => v.extend(e),
                    None => v.push(b.clone()),
                },
            }
            return Ok(Value::array(v));
        }
        (Value::Array(x), Arith::Mul) => {
            let v = x.items.borrow();
            let Some(n) = as_num(b).and_then(|n| n.as_i64()).filter(|n| *n >= 0) else { return convert_fail(b) };
            check_size(v.len() as f64 * n as f64, std::mem::size_of::<Value>())?;
            let mut o = Vec::with_capacity(v.len() * n as usize);
            for _ in 0..n {
                o.extend(v.iter().cloned());
            }
            return Ok(Value::typed_array(x.elem.clone(), o));
        }
        (Value::Hash(x), Arith::Add) => {
            let Value::Hash(y) = b else {
                if b.is_null() {
                    return Ok(a.clone());
                }
                return throw("System.Management.Automation.RuntimeException", "A hash table can only be added to another hash table.", "AddHashTableToNonHashTable", "InvalidOperation", Value::Null);
            };
            let n = PsHash::new(x.kind);
            for (k, v) in x.entries().into_iter().chain(y.entries()) {
                if n.contains(&k) {
                    return throw(
                        "System.ArgumentException",
                        format!("Item has already been added. Key in dictionary: '{0}'  Key being added: '{0}'", k.to_str()),
                        "System.ArgumentException",
                        "OperationStopped",
                        Value::Null,
                    );
                }
                n.set(k, v);
            }
            return Ok(Value::hash(n));
        }
        (Value::Date(d), Arith::Add | Arith::Sub) => {
            let sign = if op == Arith::Add { 1 } else { -1 };
            let t = match b {
                Value::Span(t) => *t,
                Value::Date(o) if op == Arith::Sub => return Ok(Value::Span(d.ticks - o.ticks)),
                Value::Str(s) => match crate::datetime::parse_span(s) {
                    Some(t) => t,
                    None => match crate::datetime::parse(s, &crate::culture::invariant()) {
                        Some(o) if op == Arith::Sub => return Ok(Value::Span(d.ticks - o.ticks)),
                        _ => return span_fail(b, op),
                    },
                },
                b => match b.as_i64() {
                    Some(t) => t,
                    None => return span_fail(b, op),
                },
            };
            return match d.add_ticks(sign * t) {
                Some(d) => Ok(Value::Date(d)),
                None => throw("System.ArgumentOutOfRangeException", "The added or subtracted value results in an un-representable DateTime.", "ArgumentOutOfRangeException", "InvalidOperation", Value::Null),
            };
        }
        (Value::Span(x), _) => {
            let y = match b {
                Value::Span(y) => Some(*y),
                Value::Str(s) => crate::datetime::parse_span(s),
                Value::Null | Value::Empty | Value::Double(_) | Value::Single(_) | Value::Decimal(_) => None,
                // A whole number counts as ticks.
                b if matches!(op, Arith::Add | Arith::Sub) => b.as_i64(),
                _ => None,
            };
            if y.is_none() && matches!(op, Arith::Add | Arith::Sub) {
                return no_span(b, op);
            }
            match (op, y) {
                (Arith::Add, Some(y)) => return Ok(Value::Span(x + y)),
                (Arith::Sub, Some(y)) => return Ok(Value::Span(x - y)),
                (Arith::Div, Some(y)) => return Ok(Value::Double(*x as f64 / y as f64)),
                (Arith::Mul | Arith::Div, None) => {
                    if let Some(f) = as_num(b).and_then(|n| num::to_f64(&n)) {
                        return Ok(Value::Span(if op == Arith::Mul { (*x as f64 * f) as i64 } else { (*x as f64 / f) as i64 }));
                    }
                }
                _ => {}
            }
            return no_op(a, op);
        }
        (Value::Obj(_), _) => {
            let base = a.unwrap_base();
            if !matches!(base, Value::Obj(_)) {
                return arith(&base, b, op);
            }
            return no_op(a, op);
        }
        (Value::Native(n), Arith::Add) if n.enumerate().is_some() => {
            let mut v = n.enumerate().unwrap();
            v.extend(b.enumerate().unwrap_or_else(|| vec![b.clone()]));
            return Ok(Value::array(v));
        }
        (Value::Hash(_) | Value::Array(_) | Value::Native(_) | Value::Block(_) | Value::Type(_) | Value::Guid(_), _) => return no_op(a, op),
        _ => {}
    }
    if let Value::Span(y) = b.unwrap_base() {
        match op {
            Arith::Add if a.is_null() => return Ok(b.clone()),
            Arith::Add | Arith::Sub if a.is_null() || a.is_number() && a.as_i64().is_some() => {
                let x = a.as_i64().unwrap_or(0);
                return Ok(Value::Span(if op == Arith::Add { x + y } else { x - y }));
            }
            Arith::Mul if a.is_number() => return arith(b, a, op),
            _ => {}
        }
    }
    let x = match as_num(a) {
        Some(x) => x,
        None => return convert_fail(a),
    };
    let y = match as_num(b) {
        Some(y) => y,
        None => match b {
            Value::Array(_) | Value::Hash(_) => return no_op(b, op),
            _ => return convert_fail(b),
        },
    };
    numeric(&x, &y, op)
}

fn convert_fail<T>(v: &Value) -> R<T> {
    let s = v.to_str();
    let why = format!("The input string '{s}' was not in a correct format.");
    crate::error::throw_cast(&format!("Cannot convert value \"{s}\" to type \"System.Int32\". Error: \"{why}\""), &why, "InvalidCastFromStringToInteger")
}

/// The second operand of date arithmetic is no time span.
fn span_fail<T>(v: &Value, op: Arith) -> R<T> {
    let (n, _) = op_name(op);
    if op == Arith::Sub {
        return throw("System.Management.Automation.MethodException", format!("Multiple ambiguous overloads found for \"{n}\" and the argument count: \"2\"."), "MethodCountCouldNotFindBest", "NotSpecified", Value::Null);
    }
    no_span(v, op)
}

fn no_span<T>(v: &Value, op: Arith) -> R<T> {
    let (n, _) = op_name(op);
    let s = v.to_str();
    let why = if v.is_null() { "Cannot convert null to type \"System.TimeSpan\".".to_string() } else { format!("Cannot convert value \"{s}\" to type \"System.TimeSpan\". Error: \"String '{s}' was not recognized as a valid TimeSpan.\"") };
    throw("System.Management.Automation.MethodException", format!("Cannot convert argument \"1\", with value: \"{s}\", for \"{n}\" to type \"System.TimeSpan\": \"{why}\""), "MethodArgumentConversionInvalidCastArgument", "NotSpecified", Value::Null)
}

/// Integer operands for the bitwise operators.
pub fn bits(a: &Value, b: &Value, f: fn(i64, i64) -> i64) -> R<Value> {
    if let (Value::Enum(d, x), y) = (a, b) {
        let y = match y {
            Value::Str(s) => d.parse(s),
            y => y.as_i64(),
        };
        if let Some(y) = y {
            return Ok(Value::Enum(d.clone(), f(*x, y)));
        }
    }
    let conv = |v: &Value| -> R<Value> {
        match as_num(v) {
            Some(n @ (Value::Double(_) | Value::Single(_) | Value::Decimal(_))) => Ok(Value::int(num::round_even(num::to_f64(&n).unwrap()) as i64)),
            Some(n) => Ok(n),
            None => convert_fail(v),
        }
    };
    let (x, y) = (conv(a)?, conv(b)?);
    if matches!(x, Value::ULong(_)) || matches!(y, Value::ULong(_)) {
        let g = |v: &Value| if let Value::ULong(u) = v { *u as i64 } else { v.as_i64().unwrap_or(0) };
        return Ok(Value::ULong(f(g(&x), g(&y)) as u64));
    }
    let r = f(x.as_i64().unwrap_or(0), y.as_i64().unwrap_or(0));
    Ok(match (rank(&x).max(rank(&y)), &x, &y) {
        (Rank::Int, ..) => Value::Int(r as i32),
        (_, Value::UInt(_), Value::UInt(_)) => Value::UInt(r as u32),
        _ => Value::Long(r),
    })
}

pub fn shift(a: &Value, b: &Value, left: bool) -> R<Value> {
    let Some(n) = as_num(b).and_then(|n| n.as_i64()) else { return convert_fail(b) };
    let Some(x) = as_num(a) else { return convert_fail(a) };
    Ok(match x {
        Value::Long(v) => Value::Long(if left { v.wrapping_shl(n as u32) } else { v.wrapping_shr(n as u32) }),
        Value::ULong(v) => Value::ULong(if left { v.wrapping_shl(n as u32) } else { v.wrapping_shr(n as u32) }),
        Value::UInt(v) => Value::UInt(if left { v.wrapping_shl(n as u32) } else { v.wrapping_shr(n as u32) }),
        v => {
            let v = v.as_i64().unwrap_or(0) as i32;
            Value::Int(if left { v.wrapping_shl(n as u32) } else { v.wrapping_shr(n as u32) })
        }
    })
}
