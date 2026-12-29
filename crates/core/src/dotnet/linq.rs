//! `[System.Linq.Enumerable]`: the calls that scripts use on plain sequences.

use super::int;
use crate::interp::Shell;
use crate::members::net_err;
use crate::ops::{self, Arith};
use crate::types::Ty;
use crate::value::*;
use std::cmp::Ordering;

fn empty<T>() -> R<T> {
    net_err("System.InvalidOperationException", "Sequence contains no elements")
}

/// Element type of the input, kept by calls that only pick elements.
fn elem(v: &Value) -> Ty {
    match v {
        Value::Array(a) => a.elem.clone(),
        _ => Ty::Object,
    }
}

fn has(list: &[Value], x: &Value) -> bool {
    list.iter().any(|y| ops::equals(x, y, true))
}

pub fn call(sh: &mut Shell, n: &str, a: &[Value]) -> R<Option<Value>> {
    let l = n.to_ascii_lowercase();
    match (l.as_str(), a.len()) {
        ("range", 2) => {
            let (s, c) = (int(sh, a, 0)?, int(sh, a, 1)?);
            if c < 0 {
                return crate::members::range_err("count", "Specified argument was out of the range of valid values.");
            }
            ops::check_size(c as f64, std::mem::size_of::<Value>())?;
            return Ok(Some(Value::typed_array(Ty::Int, (s..s + c).map(|i| Value::Int(i as i32)).collect())));
        }
        ("repeat", 2) => {
            let c = int(sh, a, 1)?.max(0);
            ops::check_size(c as f64, std::mem::size_of::<Value>())?;
            return Ok(Some(Value::array(vec![a[0].clone(); c as usize])));
        }
        ("empty", 0) => return Ok(Some(Value::array(vec![]))),
        _ => {}
    }
    let Some(src) = a.first() else { return Ok(None) };
    if src.is_null() {
        return net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'source')");
    }
    let ty = elem(src);
    let items = src.to_vec();
    let seq = |v: Vec<Value>| Ok(Some(Value::typed_array(ty.clone(), v)));
    let block = match a.get(1) {
        Some(Value::Block(b)) => Some(b.clone()),
        _ => None,
    };
    let test = |sh: &mut Shell, x: &Value| -> R<bool> {
        match &block {
            Some(b) => Ok(sh.call_block(b, std::slice::from_ref(x))?.truthy()),
            None => Ok(true),
        }
    };
    if let (Some(b), 2) = (&block, a.len()) {
        match l.as_str() {
            "select" => {
                let r: R<Vec<Value>> = items.iter().map(|x| sh.call_block(b, std::slice::from_ref(x))).collect();
                return Ok(Some(Value::array(r?)));
            }
            "orderby" | "orderbydescending" => {
                let keys: R<Vec<(Value, Value)>> = items.iter().map(|x| Ok((sh.call_block(b, std::slice::from_ref(x))?, x.clone()))).collect();
                let mut keys = keys?;
                keys.sort_by(|x, y| {
                    let o = ops::compare_loose(&x.0, &y.0, true);
                    if l == "orderby" { o } else { o.reverse() }
                });
                return seq(keys.into_iter().map(|k| k.1).collect());
            }
            "where" | "count" | "any" | "all" | "first" | "last" | "firstordefault" | "lastordefault" | "takewhile" | "skipwhile" => {}
            _ => return Ok(None),
        }
    }
    let mut hits = Vec::new();
    if block.is_some() && !matches!(l.as_str(), "takewhile" | "skipwhile") {
        for x in &items {
            if test(sh, x)? {
                hits.push(x.clone());
            }
        }
    } else if block.is_none() {
        hits.clone_from(&items);
    }
    let plain = a.len() == 1;
    let one = plain || block.is_some();
    let other = |i: usize| a.get(i).map(|v| v.to_vec()).unwrap_or_default();
    match l.as_str() {
        "where" if block.is_some() => seq(hits),
        "count" | "longcount" if one => Ok(Some(Value::Int(hits.len() as i32))),
        "any" if one => Ok(Some(Value::Bool(!hits.is_empty()))),
        "all" if block.is_some() => Ok(Some(Value::Bool(hits.len() == items.len()))),
        "first" if one => hits.first().map_or_else(empty, |v| Ok(Some(v.clone()))),
        "last" if one => hits.last().map_or_else(empty, |v| Ok(Some(v.clone()))),
        "firstordefault" if one => Ok(Some(hits.first().cloned().unwrap_or_else(|| ty.default_value()))),
        "lastordefault" if one => Ok(Some(hits.last().cloned().unwrap_or_else(|| ty.default_value()))),
        "single" if plain => match items.as_slice() {
            [] => empty(),
            [x] => Ok(Some(x.clone())),
            _ => net_err("System.InvalidOperationException", "Sequence contains more than one element"),
        },
        "takewhile" | "skipwhile" if block.is_some() => {
            let mut k = 0;
            while k < items.len() && test(sh, &items[k])? {
                k += 1;
            }
            seq(if l == "takewhile" { items[..k].to_vec() } else { items[k..].to_vec() })
        }
        "toarray" | "asenumerable" if plain => seq(items),
        "tolist" if plain => Ok(Some(Value::list(ArrKind::List, ty, items))),
        "tohashset" if plain => {
            let t = Value::Type(std::rc::Rc::new(Ty::Generic("System.Collections.Generic.HashSet".into(), std::rc::Rc::new(vec![ty]))));
            sh.static_call(&t, "new", std::slice::from_ref(src)).map(Some)
        }
        "cast" | "oftype" if plain => seq(items),
        "reverse" if plain => seq(items.into_iter().rev().collect()),
        "distinct" if plain => {
            let mut o: Vec<Value> = Vec::new();
            for x in items {
                if !has(&o, &x) {
                    o.push(x);
                }
            }
            seq(o)
        }
        "sum" if plain => {
            let mut s = match ty {
                Ty::Int | Ty::Long | Ty::Double | Ty::Single | Ty::Decimal => ty.default_value(),
                _ => Value::Int(0),
            };
            for x in &items {
                s = ops::arith(&s, x, Arith::Add)?;
            }
            Ok(Some(s))
        }
        "average" if plain => {
            if items.is_empty() {
                return empty();
            }
            let mut s = 0.0;
            for i in 0..items.len() {
                s += super::f64_arg(sh, &items, i)?;
            }
            Ok(Some(Value::Double(s / items.len() as f64)))
        }
        "max" | "min" if plain => {
            let want = if l == "max" { Ordering::Greater } else { Ordering::Less };
            let mut it = items.into_iter();
            let Some(mut b) = it.next() else { return empty() };
            for x in it {
                if ops::compare(&x, &b, true)? == want {
                    b = x;
                }
            }
            Ok(Some(b))
        }
        "contains" if a.len() == 2 => Ok(Some(Value::Bool(has(&items, &a[1])))),
        "elementat" if a.len() == 2 => match items.get(int(sh, a, 1)? as usize) {
            Some(v) => Ok(Some(v.clone())),
            None => crate::members::range_err("index", "Specified argument was out of the range of valid values."),
        },
        "take" if a.len() == 2 => {
            let k = int(sh, a, 1)?.max(0) as usize;
            seq(items.into_iter().take(k).collect())
        }
        "skip" if a.len() == 2 => {
            let k = int(sh, a, 1)?.max(0) as usize;
            seq(items.into_iter().skip(k).collect())
        }
        "append" if a.len() == 2 => seq(items.into_iter().chain([a[1].clone()]).collect()),
        "prepend" if a.len() == 2 => seq([a[1].clone()].into_iter().chain(items).collect()),
        "concat" if a.len() == 2 => seq(items.into_iter().chain(other(1)).collect()),
        "union" | "intersect" | "except" if a.len() == 2 => {
            let second = other(1);
            let mut o: Vec<Value> = Vec::new();
            let all = if l == "union" { items.into_iter().chain(second.clone()).collect() } else { items };
            for x in all {
                let keep = match l.as_str() {
                    "union" => true,
                    "intersect" => has(&second, &x),
                    _ => !has(&second, &x),
                };
                if keep && !has(&o, &x) {
                    o.push(x);
                }
            }
            seq(o)
        }
        "sequenceequal" if a.len() >= 2 => {
            let second = other(1);
            Ok(Some(Value::Bool(items.len() == second.len() && items.iter().zip(&second).all(|(x, y)| ops::equals(x, y, true)))))
        }
        _ => Ok(None),
    }
}
