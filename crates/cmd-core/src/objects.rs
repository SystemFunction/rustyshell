//! Object pipeline commands: filter, map, select, sort, group, measure.

use crate::add;
use rsh_core::ast::{BinOp, CmpKind};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::num;
use rsh_core::ops;
use rsh_core::pipeline::{emit, Cmdlet, CmdletEntry::*, Cx};
use rsh_core::propexpr::{PropExpr, PropKind};
use rsh_core::script::ScriptBlock;
use rsh_core::text::{self, Wildcard};
use rsh_core::types::{enum_value, ClassDef, Ty};
use rsh_core::value::*;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("where-object", New(|| Box::new(Where::default()))),
        ("foreach-object", New(|| Box::new(ForEach::default()))),
        ("select-object", New(|| Box::new(Select::default()))),
        ("sort-object", All(sort_object)),
        ("group-object", All(group_object)),
        ("measure-object", New(|| Box::new(Measure::default()))),
        ("compare-object", New(|| Box::new(Compare::default()))),
        ("get-unique", New(|| Box::new(Unique::default()))),
        ("new-object", Proc(new_object)),
        ("add-member", Proc(add_member)),
        ("get-member", All(get_member)),
        ("tee-object", New(|| Box::new(Tee::default()))),
        ("write-output", New(|| Box::new(WriteOutput))),
        ("out-null", Proc(|_| Ok(()))),
    ]);
    sh.ext.constructors.push(Rc::new(|_, ty, a| {
        (ty == "System.Management.Automation.PSPropertySet").then(|| {
            let names = a.get(1).map(|v| v.to_vec()).unwrap_or_default();
            let v = obj(ty, [("ReferencedPropertyNames", Value::array(names)), ("Name", a.first().cloned().unwrap_or(Value::Null))]);
            if let Value::Obj(o) = &v {
                *o.types.borrow_mut() = [ty, "System.Management.Automation.PSMemberInfo", "System.Object"].map(Rc::from).to_vec().into();
            }
            Ok(v)
        })
    }));
}

// ---- Where-Object -------------------------------------------------------------

#[derive(Default)]
struct Where {
    block: Option<Rc<ScriptBlock>>,
    prop: Rc<str>,
    op: Option<(CmpKind, bool)>,
    is: Option<bool>,
    not: bool,
    value: Value,
}

const OPS: [(&str, CmpKind); 14] = [
    ("EQ", CmpKind::Eq), ("NE", CmpKind::Ne), ("GT", CmpKind::Gt), ("GE", CmpKind::Ge), ("LT", CmpKind::Lt), ("LE", CmpKind::Le), ("Like", CmpKind::Like), ("NotLike", CmpKind::NotLike),
    ("Match", CmpKind::Match), ("NotMatch", CmpKind::NotMatch), ("Contains", CmpKind::Contains), ("NotContains", CmpKind::NotContains), ("In", CmpKind::In), ("NotIn", CmpKind::NotIn),
];

impl Cmdlet for Where {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(Value::Block(b)) = cx.args.get("FilterScript") {
            self.block = Some(b.clone());
            return Ok(());
        }
        self.prop = cx.str("Property").unwrap_or_else(|| "".into());
        self.value = cx.args.val("Value");
        for (n, k) in OPS {
            if cx.switch(n) {
                self.op = Some((k, false));
            } else if cx.switch(&format!("C{n}")) {
                self.op = Some((k, true));
            }
        }
        if cx.switch("Is") {
            self.is = Some(true);
        } else if cx.switch("IsNot") {
            self.is = Some(false);
        }
        if let (Some(_), Value::Str(s)) = (self.is, &self.value) {
            // `-Is [int]` arrives as text.
            if let Some(n) = s.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                self.value = Value::str(n);
            }
        }
        self.not = cx.switch("Not");
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if !cx.piped {
            let v = cx.args.val("InputObject");
            if !cx.args.has("InputObject") {
                return Ok(());
            }
            cx.input = v;
        }
        let keep = match &self.block {
            Some(b) => cx.sh.call_block_with(b, Some(cx.input.clone()), std::slice::from_ref(&Value::Empty).get(1..).unwrap_or(&[]))?.truthy(),
            None => {
                let v = cx.sh.get_member(&cx.input, &self.prop)?;
                if let Some((k, cs)) = self.op {
                    cx.sh.binary(BinOp::Cmp(k, cs), v, self.value.clone())?.truthy()
                } else if let Some(is) = self.is {
                    cx.sh.binary(if is { BinOp::Is } else { BinOp::IsNot }, v, self.value.clone())?.truthy()
                } else {
                    v.truthy() != self.not
                }
            }
        };
        if keep {
            let v = std::mem::take(&mut cx.input);
            cx.write(v)?;
        }
        Ok(())
    }
}

// ---- ForEach-Object -------------------------------------------------------------

#[derive(Default)]
struct ForEach {
    begin: Option<Rc<ScriptBlock>>,
    process: Vec<Rc<ScriptBlock>>,
    end: Option<Rc<ScriptBlock>>,
    member: Option<Rc<str>>,
    args: Vec<Value>,
    has_args: bool,
    /// Input of `-Parallel`.
    items: Vec<Value>,
    parallel: Option<Rc<ScriptBlock>>,
}

impl ForEach {
    fn one(&mut self, cx: &mut Cx, v: Value) -> R<()> {
        if let Some(m) = &self.member {
            return self.by_name(cx, m.clone(), v);
        }
        for b in &self.process {
            cx.sh.run_block_with(b, Some(v.clone()), &[], cx.out)?;
        }
        Ok(())
    }
    fn by_name(&mut self, cx: &mut Cx, m: Rc<str>, v: Value) -> R<()> {
        // A property wins over a method unless arguments are given.
        let mut names: Vec<Rc<str>> = vec![m.clone()];
        if Wildcard::has_wildcards(&m) {
            let w = Wildcard::new(&m, true);
            names = cx.sh.prop_names(&v)?.into_iter().filter(|n| w.is_match(n)).collect();
            if names.is_empty() {
                names = cx.sh.method_names(&v).into_iter().map(|n| Rc::from(n.0)).filter(|n: &Rc<str>| w.is_match(n)).collect();
            }
            if names.len() > 1 {
                return cx.err("System.ArgumentException", format!("Input name \"{m}\" is ambiguous. It can be resolved to multiple matched members. Possible matches include: {}.", names.join(" ")), "AmbiguousPropertyOrMethodName", "InvalidArgument", v);
            }
        }
        let Some(n) = names.first().cloned() else { return Ok(()) };
        if !self.has_args {
            if let Some(x) = cx.sh.try_member(&v, &n)? {
                return emit(cx.sh, x, cx.out);
            }
        }
        if cx.sh.method_names(&v).iter().any(|x| eq_ci(&x.0, &n)) {
            if !cx.should_process(&format!("InputObject: {}", v.to_string_lossy()), &format!("Invoke method: {n}"))? {
                return Ok(());
            }
            let r = cx.sh.call_member(&v, &n, &self.args);
            return match cx.soften(r)? {
                Some(x) => emit(cx.sh, x, cx.out),
                None => Ok(()),
            };
        }
        if self.has_args {
            return cx.err("System.ArgumentException", format!("Input name \"{m}\" cannot be resolved to a method."), "MethodNotFound", "InvalidArgument", v);
        }
        Ok(())
    }
}

impl Cmdlet for ForEach {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(Value::Block(b)) = cx.args.get("Parallel") {
            self.parallel = Some(b.clone());
            return Ok(());
        }
        if let Some(m) = cx.str("MemberName") {
            self.member = Some(m);
            self.args = cx.args.vec("ArgumentList");
            self.has_args = cx.args.has("ArgumentList");
            return Ok(());
        }
        let blocks = |v: Vec<Value>| v.into_iter().filter_map(|x| if let Value::Block(b) = x { Some(b) } else { None }).collect::<Vec<_>>();
        let mut p = blocks(cx.args.vec("Process"));
        p.extend(blocks(cx.args.vec("RemainingScripts")));
        self.begin = blocks(cx.args.vec("Begin")).pop();
        self.end = blocks(cx.args.vec("End")).pop();
        // `% {begin} {process} {end}`
        if p.len() > 1 && self.begin.is_none() {
            self.begin = Some(p.remove(0));
        }
        if p.len() > 1 && self.end.is_none() {
            self.end = p.pop();
        }
        self.process = p;
        if let Some(b) = &self.begin {
            cx.sh.run_block_with(b, None, &[], cx.out)?;
        }
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if self.parallel.is_some() {
            self.items.push(v);
            return Ok(());
        }
        self.one(cx, v)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(b) = self.parallel.take() {
            return crate::jobs::parallel(cx, &b, std::mem::take(&mut self.items));
        }
        if let Some(b) = &self.end {
            cx.sh.run_block_with(b, None, &[], cx.out)?;
        }
        Ok(())
    }
}

// ---- Select-Object -----------------------------------------------------------------

#[derive(Default)]
struct Select {
    props: Vec<PropExpr>,
    exclude: Vec<Wildcard>,
    expand: Option<Rc<str>>,
    first: Option<usize>,
    last: Option<usize>,
    skip: usize,
    skip_last: usize,
    index: Option<Vec<usize>>,
    skip_index: Option<Vec<usize>>,
    unique: bool,
    unique_ci: bool,
    wait: bool,
    seen: usize,
    written: usize,
    queue: VecDeque<Value>,
    kept: Vec<Value>,
}

impl Select {
    fn build(&self, sh: &mut Shell, v: &Value) -> R<Value> {
        if self.props.is_empty() && self.exclude.is_empty() {
            return Ok(v.clone());
        }
        let o = PsObject::custom();
        let base: Rc<str> = v.type_names().first().cloned().unwrap_or_else(|| "System.Object".into());
        let star;
        let props = if self.props.is_empty() {
            star = [PropExpr::parse(sh, &Value::str("*"))?];
            &star[..]
        } else {
            &self.props[..]
        };
        for p in props {
            let wild = matches!(p.kind, PropKind::Wild(_));
            for q in p.expand(sh, v)? {
                if self.exclude.iter().any(|w| w.is_match(&q.label)) {
                    continue;
                }
                let x = match q.eval(sh, v) {
                    Ok(x) => x.unwrap_or(Value::Null),
                    Err(Flow::Throw(e)) => {
                        // Failing expressions give an empty property.
                        sh.remember_error(&e);
                        Value::Null
                    }
                    Err(e) => return Err(e),
                };
                if o.members.borrow().get(&q.label).is_some() {
                    if wild {
                        continue;
                    }
                    sh.write_error(Rc::new(ErrorRecord::new("System.Management.Automation.PSArgumentException", format!("The property cannot be processed because the property \"{}\" already exists.", q.label), "AlreadyExistingUserSpecifiedPropertyNoExpand", "InvalidOperation", v.clone())))?;
                    continue;
                }
                o.add(&q.label, if let Value::Empty = x { Value::Null } else { x });
            }
        }
        *o.types.borrow_mut() = vec![Rc::from(format!("Selected.{base}")), Rc::from("System.Management.Automation.PSCustomObject"), Rc::from("System.Object")].into();
        Ok(Value::Obj(Rc::new(o)))
    }

    fn put(&mut self, cx: &mut Cx, v: Value) -> R<()> {
        let mut out: Vec<Value> = Vec::new();
        if let Some(e) = &self.expand {
            let p = PropExpr::parse(cx.sh, &Value::Str(e.clone()))?;
            let names = p.expand(cx.sh, &v)?;
            let r = match names.first() {
                Some(n) => n.eval(cx.sh, &v),
                None => Ok(None),
            };
            match cx.soften(r)? {
                Some(Some(x)) => {
                    let items = x.enumerate().unwrap_or_else(|| vec![x]);
                    for i in items {
                        if self.props.is_empty() || i.is_null() {
                            out.push(i);
                            continue;
                        }
                        // Further properties are attached to the expanded value.
                        let mut t = match &i {
                            Value::Obj(o) if o.class.is_none() => {
                                let c = PsObject { types: RefCell::new(o.types.borrow().clone()), members: RefCell::new(o.members.borrow().clone()), class: None, base: RefCell::new(o.base.borrow().clone()) };
                                Value::Obj(Rc::new(c))
                            }
                            i => i.clone(),
                        };
                        for q in &self.props {
                            for q in q.expand(cx.sh, &v)? {
                                let y = q.eval(cx.sh, &v)?.unwrap_or(Value::Null);
                                t = cx.sh.attach_member(&t, &q.label, Member::Note(y));
                            }
                        }
                        out.push(t);
                    }
                }
                Some(None) => {
                    return cx.err("System.Management.Automation.PSArgumentException", format!("Property \"{e}\" cannot be found."), "ExpandPropertyNotFound", "InvalidArgument", v);
                }
                None => return Ok(()),
            }
        } else {
            out.push(self.build(cx.sh, &v)?);
        }
        for x in out {
            if self.unique {
                let same = |a: &Value, b: &Value| equal_objects(a, b, !self.unique_ci);
                if self.kept.iter().any(|k| same(k, &x)) {
                    continue;
                }
                self.kept.push(x.clone());
            }
            cx.write(x)?;
        }
        Ok(())
    }
}

/// `Select-Object -Unique` compares property by property.
pub fn equal_objects(a: &Value, b: &Value, cs: bool) -> bool {
    match (a, b) {
        (Value::Obj(x), Value::Obj(y)) => {
            let (x, y) = (x.members.borrow(), y.members.borrow());
            x.0.len() == y.0.len()
                && x.0.iter().zip(&y.0).all(|(p, q)| {
                    eq_ci(&p.0, &q.0)
                        && match (&p.1, &q.1) {
                            (Member::Note(a) | Member::Prop(a), Member::Note(b) | Member::Prop(b)) => a.is_null() && b.is_null() || ops::equals(a, b, cs),
                            _ => false,
                        }
                })
        }
        _ => a.type_name() == b.type_name() && ops::equals(a, b, cs) || a.is_number() && b.is_number() && ops::equals(a, b, cs),
    }
}

impl Cmdlet for Select {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        let p = cx.args.vec("Property");
        self.props = PropExpr::parse_all(cx.sh, &p)?;
        self.exclude = cx.args.strs("ExcludeProperty").iter().map(|s| Wildcard::new(s, true)).collect();
        self.expand = cx.str("ExpandProperty");
        let n = |k: &str| cx.int(k).map(|n| n.max(0) as usize);
        self.first = n("First");
        self.last = n("Last");
        self.skip = n("Skip").unwrap_or(0);
        self.skip_last = n("SkipLast").unwrap_or(0);
        let list = |k: &str| cx.args.has(k).then(|| cx.args.vec(k).iter().filter_map(|v| v.as_i64()).map(|n| n as usize).collect::<Vec<_>>());
        self.index = list("Index");
        self.skip_index = list("SkipIndex");
        self.unique = cx.switch("Unique");
        self.unique_ci = cx.switch("CaseInsensitive");
        self.wait = cx.switch("Wait");
        if self.first == Some(0) && !self.wait && self.last.is_none() && cx.piped {
            return Err(cx.sh.stop_upstream());
        }
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if v.is_null() {
            return Ok(());
        }
        let i = self.seen;
        self.seen += 1;
        if let Some(x) = &self.index {
            if x.contains(&i) {
                self.put(cx, v)?;
            }
            if cx.piped && !self.wait && self.index.as_ref().unwrap().iter().all(|n| *n <= i) {
                return Err(cx.sh.stop_upstream());
            }
            return Ok(());
        }
        if let Some(x) = &self.skip_index {
            return if x.contains(&i) { Ok(()) } else { self.put(cx, v) };
        }
        if self.last.is_none() && i < self.skip {
            return Ok(());
        }
        if self.skip_last > 0 {
            self.queue.push_back(v);
            if self.queue.len() > self.skip_last {
                let x = self.queue.pop_front().unwrap();
                return self.put(cx, x);
            }
            return Ok(());
        }
        match (self.first, self.last) {
            (Some(f), None) => {
                if self.written < f {
                    self.written += 1;
                    self.put(cx, v)?;
                }
                if self.written >= f && cx.piped && !self.wait {
                    return Err(cx.sh.stop_upstream());
                }
                Ok(())
            }
            (f, Some(l)) => {
                if f.is_some_and(|f| self.written < f) {
                    self.written += 1;
                    return self.put(cx, v);
                }
                self.queue.push_back(v);
                // -Skip counts from the end together with -Last.
                if self.queue.len() > l + self.skip {
                    self.queue.pop_front();
                }
                Ok(())
            }
            _ => self.put(cx, v),
        }
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(l) = self.last {
            let n = self.queue.len().saturating_sub(self.skip).min(l);
            let from = self.queue.len().saturating_sub(self.skip + n);
            let v: Vec<Value> = self.queue.drain(..).skip(from).take(n).collect();
            for x in v {
                self.put(cx, x)?;
            }
        }
        Ok(())
    }
}

// ---- Sort-Object ------------------------------------------------------------------------

fn sort_object(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let p = cx.args.vec("Property");
    let props = PropExpr::parse_all(cx.sh, &p)?;
    let cs = cx.switch("CaseSensitive");
    let desc = cx.switch("Descending");
    let mut keyed: Vec<(Vec<Option<Value>>, Value)> = Vec::with_capacity(items.len());
    if props.is_empty() {
        // Without -Property, objects such as files sort by their text.
        keyed.extend(items.into_iter().filter(|v| !v.is_null()).map(|v| (vec![Some(v.clone())], v)));
    } else {
        for v in items.into_iter().filter(|v| !v.is_null()) {
            let mut k = Vec::with_capacity(props.len());
            for p in &props {
                // Any error in the block ends it.
                cx.sh.in_try += 1;
                let r = p.eval(cx.sh, &v);
                cx.sh.in_try -= 1;
                k.push(match r {
                    Ok(x) => x,
                    Err(Flow::Throw(e)) => {
                        cx.sh.remember_error(&e);
                        cx.sh.write_error(Rc::new(ErrorRecord::from_exception(e.exception.clone(), "ExpressionEvaluation", "InvalidResult", v.clone())))?;
                        None
                    }
                    Err(e) => return Err(e),
                });
            }
            keyed.push((k, v));
        }
    }
    let dirs: Vec<bool> = if props.is_empty() { vec![desc] } else { props.iter().map(|p| p.descending.unwrap_or(desc)).collect() };
    let cmp = |a: &(Vec<Option<Value>>, Value), b: &(Vec<Option<Value>>, Value)| {
        for ((x, y), d) in a.0.iter().zip(&b.0).zip(&dirs) {
            // Objects lacking the property come last in both directions.
            let o = match (x, y) {
                (Some(x), Some(y)) => {
                    let o = ops::compare_loose(x, y, cs);
                    if *d { o.reverse() } else { o }
                }
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Equal,
            };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    };
    if keyed.iter().flat_map(|k| &k.0).any(|k| matches!(k, Some(Value::Obj(o)) if o.class.is_some())) {
        // Class instances order themselves through `CompareTo`.
        let sh = &mut *cx.sh;
        keyed.sort_by(|a, b| {
            for ((x, y), d) in a.0.iter().zip(&b.0).zip(&dirs) {
                if let (Some(x @ Value::Obj(_)), Some(y)) = (x, y) {
                    if let Ok(Some(n)) = sh.call_class_method(x, "CompareTo", std::slice::from_ref(y)) {
                        let o = n.as_i64().unwrap_or(0).cmp(&0);
                        return if *d { o.reverse() } else { o };
                    }
                }
            }
            cmp(a, b)
        });
    } else if cx.switch("Unique") {
        introsort(&mut keyed, &cmp);
    } else {
        keyed.sort_by(cmp);
    }
    if cx.switch("Unique") {
        keyed.dedup_by(|a, b| cmp(a, b) == Ordering::Equal);
    }
    let n = keyed.len();
    let (skip, take) = match (cx.int("Top"), cx.int("Bottom")) {
        (Some(t), _) => (0, t.max(0) as usize),
        (_, Some(b)) => (n.saturating_sub(b.max(0) as usize), n),
        _ => (0, n),
    };
    cx.write_all(keyed.into_iter().skip(skip).take(take).map(|x| x.1))
}

/// Which of several equal objects `-Unique` keeps depends on the sort, so this
/// takes the same steps as the unstable introspective sort of .NET.
fn introsort<T>(v: &mut [T], cmp: &dyn Fn(&T, &T) -> Ordering) {
    fn swap_if<T>(v: &mut [T], cmp: &dyn Fn(&T, &T) -> Ordering, a: usize, b: usize) {
        if cmp(&v[a], &v[b]) == Ordering::Greater {
            v.swap(a, b);
        }
    }
    fn go<T>(mut v: &mut [T], mut depth: u32, cmp: &dyn Fn(&T, &T) -> Ordering) {
        loop {
            let n = v.len();
            match n {
                0 | 1 => return,
                2 => return swap_if(v, cmp, 0, 1),
                3 => {
                    swap_if(v, cmp, 0, 1);
                    swap_if(v, cmp, 0, 2);
                    return swap_if(v, cmp, 1, 2);
                }
                4..=16 => return v.sort_by(cmp),
                _ if depth == 0 => return v.sort_by(cmp),
                _ => {}
            }
            depth -= 1;
            let (hi, mid) = (n - 1, (n - 1) / 2);
            swap_if(v, cmp, 0, mid);
            swap_if(v, cmp, 0, hi);
            swap_if(v, cmp, mid, hi);
            v.swap(mid, hi - 1);
            let pivot = hi - 1;
            let (mut l, mut r) = (0, hi - 1);
            while l < r {
                loop {
                    l += 1;
                    if l >= pivot || cmp(&v[l], &v[pivot]) != Ordering::Less {
                        break;
                    }
                }
                loop {
                    r -= 1;
                    if r == 0 || cmp(&v[pivot], &v[r]) != Ordering::Less {
                        break;
                    }
                }
                if l >= r {
                    break;
                }
                v.swap(l, r);
            }
            if l != pivot {
                v.swap(l, pivot);
            }
            let (left, right) = v.split_at_mut(l);
            go(&mut right[1..], depth, cmp);
            v = left;
        }
    }
    let depth = 2 * (usize::BITS - v.len().leading_zeros());
    go(v, depth, cmp);
}

// ---- Group-Object ------------------------------------------------------------------------

fn group_object(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let p = cx.args.vec("Property");
    let props = PropExpr::parse_all(cx.sh, &p)?;
    let cs = cx.switch("CaseSensitive");
    struct Group {
        keys: Vec<Value>,
        items: Vec<Value>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut index: rustc_hash::FxHashMap<HKey, Vec<usize>> = Default::default();
    for v in items {
        let mut keys = Vec::with_capacity(props.len().max(1));
        if v.is_null() {
            continue;
        }
        if props.is_empty() {
            keys.push(v.clone());
        }
        for p in &props {
            keys.push(match p.eval(cx.sh, &v)? {
                Some(Value::Empty) | None => Value::Null,
                Some(x) => x,
            });
        }
        // Bucket by the text of the keys, then compare properly.
        let h = HKey { v: Value::string(keys.iter().map(|k| k.to_string_lossy()).collect::<Vec<_>>().join("\u{1}")), ci: !cs };
        let b = index.entry(h).or_default();
        let hit = b.iter().copied().find(|i| groups[*i].keys.iter().zip(&keys).all(|(x, y)| x.is_null() && y.is_null() || ops::equals(x, y, cs)));
        match hit {
            Some(i) => groups[i].items.push(v),
            None => {
                b.push(groups.len());
                groups.push(Group { keys, items: vec![v] });
            }
        }
    }
    if cx.switch("AsHashTable") {
        let text = cx.switch("AsString");
        let mut h = PsHash::table();
        h.ci = !cs;
        for g in groups {
            let k = if g.keys.len() == 1 && !text { g.keys[0].unwrap_base() } else { Value::string(g.keys.iter().map(|k| k.to_string_lossy()).collect::<Vec<_>>().join(", ")) };
            if k.is_null() {
                cx.err("System.ArgumentNullException", "The objects grouped by this property cannot be expanded because there is a key duplication or a null key. Provide a valid property value, and then try again.", "HashtableKeyNull", "InvalidArgument", Value::Null)?;
                continue;
            }
            h.set(k, Value::list(ArrKind::List, Ty::PSObject, g.items));
        }
        return cx.write(Value::hash(h));
    }
    // Groups are listed in the order of their keys.
    groups.sort_by(|a, b| {
        for (x, y) in a.keys.iter().zip(&b.keys) {
            let o = ops::compare_loose(x, y, cs);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    let bare = cx.switch("NoElement");
    for g in groups {
        let name = g.keys.iter().map(|k| k.to_string_lossy()).collect::<Vec<_>>().join(", ");
        let n = Value::Int(g.items.len() as i32);
        let vals = Value::list(ArrKind::ArrayList, Ty::Object, g.keys);
        let o = PsObject::typed(if bare { "Microsoft.PowerShell.Commands.GroupInfoNoElement" } else { "Microsoft.PowerShell.Commands.GroupInfo" });
        *o.types.borrow_mut() = if bare { vec![Rc::from("Microsoft.PowerShell.Commands.GroupInfoNoElement"), Rc::from("Microsoft.PowerShell.Commands.GroupInfo"), Rc::from("System.Object")] } else { vec![Rc::from("Microsoft.PowerShell.Commands.GroupInfo"), Rc::from("System.Object")] }.into();
        let mut m = o.members.borrow_mut();
        m.set("Values".into(), Member::Prop(vals));
        m.set("Count".into(), Member::Prop(n));
        if !bare {
            m.set("Group".into(), Member::Prop(Value::list(ArrKind::List, Ty::PSObject, g.items)));
        }
        m.set("Name".into(), Member::Prop(Value::string(name)));
        drop(m);
        cx.write(Value::Obj(Rc::new(o)))?;
    }
    Ok(())
}

// ---- Measure-Object --------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Stat {
    n: u64,
    nums: u64,
    sum: f64,
    // Running mean and squared distance (Welford).
    mean: f64,
    m2: f64,
    max: Option<Value>,
    min: Option<Value>,
    lines: u64,
    words: u64,
    chars: u64,
}

#[derive(Default)]
struct Measure {
    props: Vec<PropExpr>,
    stats: Vec<(Rc<str>, Stat)>,
    text: bool,
    nums: bool,
    range: bool,
    skip_blank: bool,
    /// Some input was no number, so sums are left out.
    not_numeric: bool,
}

impl Measure {
    fn add(&mut self, cx: &mut Cx, i: usize, v: Value) -> R<()> {
        let s = &mut self.stats[i].1;
        s.n += 1;
        if self.text {
            let t = cx.sh.to_str(&v)?;
            s.lines += t.matches('\n').count() as u64 + (!t.is_empty()) as u64 - (t.ends_with('\n') as u64).min(1);
            s.words += t.split_whitespace().count() as u64;
            s.chars += if self.skip_blank { t.chars().filter(|c| !c.is_whitespace()).count() } else { text::utf16_len(&t) } as u64;
            return Ok(());
        }
        if self.nums {
            let d = match num::to_f64(&v) {
                Some(d) if v.is_number() => d,
                _ => match cx.sh.convert(&v, &Ty::Double) {
                    Ok(Value::Double(d)) => d,
                    Err(Flow::Throw(_)) => {
                        self.not_numeric = true;
                        return cx.err("System.Management.Automation.PSInvalidCastException", format!("Input object \"{}\" is not numeric.", v.to_string_lossy()), "NonNumericInputObject", "InvalidType", v);
                    }
                    Err(e) => return Err(e),
                    _ => 0.0,
                },
            };
            s.sum += d;
            s.nums += 1;
            let delta = d - s.mean;
            s.mean += delta / s.nums as f64;
            s.m2 += delta * (d - s.mean);
        }
        if self.range {
            // Text that looks like a number is compared as one.
            let k = match &v {
                Value::Str(t) => num::parse_loose(t).unwrap_or_else(|| v.clone()),
                _ => v.clone(),
            };
            if s.max.as_ref().is_none_or(|m| ops::compare_loose(&k, m, false) == Ordering::Greater) {
                s.max = Some(k.clone());
            }
            if s.min.as_ref().is_none_or(|m| ops::compare_loose(&k, m, false) == Ordering::Less) {
                s.min = Some(k);
            }
        }
        Ok(())
    }
}

impl Cmdlet for Measure {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        let p = cx.args.vec("Property");
        self.props = PropExpr::parse_all(cx.sh, &p)?;
        self.text = ["Line", "Word", "Character"].iter().any(|n| cx.switch(n));
        let all = cx.switch("AllStats");
        self.nums = all || ["Sum", "Average", "StandardDeviation"].iter().any(|n| cx.switch(n));
        self.range = all || cx.switch("Maximum") || cx.switch("Minimum");
        self.skip_blank = cx.switch("IgnoreWhiteSpace");
        if self.props.is_empty() {
            self.stats.push(("".into(), Stat::default()));
        }
        for p in &self.props {
            if !matches!(p.kind, PropKind::Wild(_)) {
                self.stats.push((p.label.clone(), Stat::default()));
            }
        }
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if v.is_null() {
            return Ok(());
        }
        if self.props.is_empty() {
            if !self.text && !self.nums && !self.range {
                self.stats[0].1.n += 1;
                return Ok(());
            }
            return self.add(cx, 0, v);
        }
        for p in self.props.clone() {
            for q in p.expand(cx.sh, &v)? {
                if let Some(x) = q.eval(cx.sh, &v)? {
                    if x.is_null() {
                        continue;
                    }
                    let i = match self.stats.iter().position(|s| eq_ci(&s.0, &q.label)) {
                        Some(i) => i,
                        None => {
                            self.stats.push((q.label.clone(), Stat::default()));
                            self.stats.len() - 1
                        }
                    };
                    self.add(cx, i, x)?;
                }
            }
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let all = cx.switch("AllStats");
        for (name, s) in std::mem::take(&mut self.stats) {
            // Nothing is said about a missing property outside strict mode.
            if s.n == 0 && !name.is_empty() && cx.sh.strict() >= 2 {
                cx.err("System.Management.Automation.PSArgumentException", format!("The property \"{name}\" cannot be found in the input for any objects."), "GenericMeasurePropertyNotFound", "InvalidArgument", Value::Null)?;
                continue;
            }
            let prop = if name.is_empty() { Value::Null } else { Value::Str(name) };
            if self.text {
                let g = |on: bool, n: u64| if on { Value::Int(n as i32) } else { Value::Null };
                let v = obj("Microsoft.PowerShell.Commands.TextMeasureInfo", [("Lines", g(cx.switch("Line"), s.lines)), ("Words", g(cx.switch("Word"), s.words)), ("Characters", g(cx.switch("Character"), s.chars)), ("Property", prop)]);
                cx.write(v)?;
                continue;
            }
            let some = s.n > 0 && !self.not_numeric;
            let g = |on: bool, d: f64| if (on || all) && some { Value::Double(d) } else { Value::Null };
            let r = |on: bool, v: Option<Value>| match v {
                Some(v) if on || all => match num::to_f64(&v) {
                    Some(d) if v.is_number() => Value::Double(d),
                    _ => v,
                },
                _ => Value::Null,
            };
            let text = [&s.max, &s.min].iter().any(|v| v.as_ref().is_some_and(|v| !v.is_number()));
            let v = obj(
                if text { "Microsoft.PowerShell.Commands.GenericObjectMeasureInfo" } else { "Microsoft.PowerShell.Commands.GenericMeasureInfo" },
                [
                    ("Count", Value::Int(s.n as i32)),
                    ("Average", g(cx.switch("Average"), s.sum / s.n as f64)),
                    ("Sum", if cx.switch("Sum") && !self.not_numeric { Value::Double(s.sum) } else { g(false, s.sum) }),
                    ("Maximum", r(cx.switch("Maximum"), s.max.clone())),
                    ("Minimum", r(cx.switch("Minimum"), s.min.clone())),
                    ("StandardDeviation", if s.n > 1 { g(cx.switch("StandardDeviation"), (s.m2 / (s.n - 1) as f64).sqrt()) } else { g(cx.switch("StandardDeviation"), 0.0) }),
                    ("Property", prop),
                ],
            );
            cx.write(v)?;
        }
        Ok(())
    }
}

// ---- Compare-Object ----------------------------------------------------------------------------

#[derive(Default)]
struct Compare {
    diff: Vec<Value>,
}
impl Cmdlet for Compare {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("DifferenceObject") {
            self.diff.extend(cx.args.vec("DifferenceObject"));
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        for n in ["ReferenceObject", "DifferenceObject"] {
            if cx.args.has(n) && cx.args.val(n).is_null() {
                return throw("System.Management.Automation.ParameterBindingValidationException", format!("Cannot bind argument to parameter '{n}' because it is null."), "ParameterArgumentValidationErrorNullNotAllowed", "InvalidData", Value::Null);
            }
        }
        let refs = cx.args.vec("ReferenceObject");
        let p = cx.args.vec("Property");
        let props = PropExpr::parse_all(cx.sh, &p)?;
        let cs = cx.switch("CaseSensitive");
        let window = cx.int("SyncWindow").unwrap_or(i32::MAX as i64).max(0) as usize;
        type Keyed = (Vec<Value>, Value);
        let key = |cx: &mut Cx, v: Value| -> R<Keyed> {
            if props.is_empty() {
                return Ok((vec![v.clone()], v));
            }
            let mut k = Vec::new();
            for p in &props {
                k.push(p.eval(cx.sh, &v)?.unwrap_or(Value::Null));
            }
            Ok((k, v))
        };
        let mut a: Vec<Keyed> = Vec::new();
        for v in refs {
            a.push(key(cx, v)?);
        }
        let mut b: Vec<Keyed> = Vec::new();
        for v in std::mem::take(&mut self.diff) {
            b.push(key(cx, v)?);
        }
        let simple = |v: &Value| !matches!(v, Value::Obj(_) | Value::Native(_));
        let same = |x: &Keyed, y: &Keyed| {
            x.0.iter().zip(&y.0).all(|(p, q)| {
                if simple(p) && simple(q) { p.is_null() && q.is_null() || ops::equals(p, q, cs) } else { p.same(q) || ops::equals(p, q, cs) || p.to_string_lossy() == q.to_string_lossy() }
            })
        };
        // Entries that wait for a partner, found through a hash of their text.
        let text = |k: &Keyed| HKey { v: Value::string(k.0.iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>().join("\u{1}")), ci: !cs };
        #[derive(Default)]
        struct Waiting {
            open: std::collections::BTreeSet<usize>,
            index: rustc_hash::FxHashMap<HKey, VecDeque<usize>>,
        }
        let take = |w: &mut Waiting, all: &[Keyed], k: &Keyed| -> Option<usize> {
            let Waiting { open, index } = w;
            let q = index.get_mut(&text(k))?;
            let at = q.iter().position(|i| open.contains(i) && same(k, &all[*i]))?;
            let i = q.remove(at)?;
            open.remove(&i);
            Some(i)
        };
        let pass = cx.switch("PassThru");
        let equal = cx.switch("IncludeEqual") || cx.switch("ExcludeDifferent");
        let differ = !cx.switch("ExcludeDifferent");
        let give = |cx: &mut Cx, k: &Keyed, side: &str| -> R<()> {
            if !(if side == "==" { equal } else { differ }) {
                return Ok(());
            }
            let ind = Value::str(side);
            if pass {
                let v = cx.sh.attach_member(&k.1, "SideIndicator", Member::Note(ind));
                return cx.write(v);
            }
            let o = PsObject::custom();
            if props.is_empty() {
                o.add("InputObject", k.1.clone());
            } else {
                for (p, v) in props.iter().zip(&k.0) {
                    o.add(&p.label, v.clone());
                }
            }
            o.add("SideIndicator", ind);
            cx.write(Value::Obj(Rc::new(o)))
        };
        // Both sides are walked together, so results come in this order.
        let (mut left, mut right) = (Waiting::default(), Waiting::default());
        for i in 0..a.len().max(b.len()) {
            let (mut x, mut y) = (a.get(i), b.get(i));
            if let (Some(p), Some(q)) = (x, y) {
                if same(p, q) {
                    give(cx, p, "==")?;
                    continue;
                }
            }
            if let Some(j) = y.and_then(|y| take(&mut left, &a, y)) {
                give(cx, &a[j], "==")?;
                y = None;
            }
            if x.is_some_and(|x| take(&mut right, &b, x).is_some()) {
                give(cx, &a[i], "==")?;
                x = None;
            }
            for (k, w, all, side) in [(y, &mut right, &b, "=>"), (x, &mut left, &a, "<=")] {
                let Some(k) = k else { continue };
                if window == 0 {
                    give(cx, k, side)?;
                    continue;
                }
                while w.open.len() >= window {
                    let Some(j) = w.open.pop_first() else { break };
                    give(cx, &all[j], side)?;
                }
                w.open.insert(i);
                w.index.entry(text(k)).or_default().push_back(i);
            }
        }
        for j in right.open {
            give(cx, &b[j], "=>")?;
        }
        for i in left.open {
            give(cx, &a[i], "<=")?;
        }
        Ok(())
    }
}

// ---- small ones ------------------------------------------------------------------------------------

#[derive(Default)]
struct Unique(Option<Value>);
impl Cmdlet for Unique {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        let same = match &self.0 {
            None => false,
            Some(o) if cx.switch("OnType") => o.type_name() == v.type_name(),
            Some(o) if cx.switch("AsString") => {
                let (a, b) = (o.to_string_lossy(), v.to_string_lossy());
                if cx.switch("CaseInsensitive") { eq_ci(&a, &b) } else { a == b }
            }
            Some(o) => ops::equals(o, &v, !cx.switch("CaseInsensitive")),
        };
        if !same {
            self.0 = Some(v.clone());
            cx.write(v)?;
        }
        Ok(())
    }
}

fn new_object(cx: &mut Cx) -> R<()> {
    if let Some(p) = cx.str("ComObject") {
        let v = match cx.sh.ext.com.clone() {
            Some(f) => f(cx.sh, &p)?,
            None => return throw("System.PlatformNotSupportedException", "COM objects are not supported by this shell.", "ComNotSupported", "NotImplemented", Value::Str(p)),
        };
        if let Value::Hash(h) = cx.args.val("Property") {
            for (k, x) in h.entries() {
                cx.sh.set_member(&v, &k.to_str(), x)?;
            }
        }
        return cx.write(v);
    }
    let n = cx.str("TypeName").unwrap_or_else(|| "".into());
    let Some(t) = cx.sh.resolve_type(&n) else {
        return throw("System.Management.Automation.PSArgumentException", format!("Cannot find type [{n}]: verify that the assembly containing this type is loaded."), "TypeNotFound,Microsoft.PowerShell.Commands.NewObjectCommand", "InvalidType", Value::Null);
    };
    let args = cx.args.vec("ArgumentList");
    let v = cx.sh.construct(&Rc::new(t), &args)?;
    if let Value::Hash(h) = cx.args.val("Property") {
        for (k, x) in h.entries() {
            let k = k.to_str();
            match &v {
                Value::Obj(o) if o.is_custom() => o.set(&k, x),
                v => {
                    if cx.sh.try_member(v, &k)?.is_none() {
                        return throw("System.InvalidOperationException", format!("The member \"{k}\" was not found for the specified .NET object."), "InvalidOperationException", "InvalidOperation", Value::Null);
                    }
                    cx.sh.set_member(v, &k, x)?
                }
            }
        }
    }
    cx.write(v)
}

fn add_member(cx: &mut Cx) -> R<()> {
    let mut v = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
    let force = cx.switch("Force");
    let mut new: Vec<(Rc<str>, Member)> = Vec::new();
    if let Value::Hash(h) = cx.args.val("NotePropertyMembers") {
        new.extend(h.entries().into_iter().map(|(k, x)| (k.to_str(), Member::Note(x))));
    } else if let Some(n) = cx.str("NotePropertyName") {
        new.push((n, Member::Note(cx.args.val("NotePropertyValue"))));
    } else if cx.args.has("MemberType") {
        let n = cx.str("Name").unwrap_or_else(|| "".into());
        let x = cx.args.val("Value");
        let block = |x: &Value| if let Value::Block(b) = x { Some(b.clone()) } else { None };
        let kind = cx.args.val("MemberType").to_str();
        let m = match &*kind {
            "NoteProperty" => Member::Note(x),
            "ScriptProperty" => Member::Script { get: block(&x), set: block(&cx.args.val("SecondValue")) },
            "AliasProperty" => Member::Alias(x.to_str()),
            "ScriptMethod" => match block(&x) {
                Some(b) => Member::Method(b),
                None => return throw("System.Management.Automation.PSArgumentException", "The value of a ScriptMethod must be a script block.", "Value1ShouldBeScriptBlock", "InvalidArgument", Value::Null),
            },
            "PropertySet" => Member::PropertySet(Rc::new(x.to_vec().iter().map(|v| v.to_str()).collect())),
            "MemberSet" => {
                // The members of a set belong to the object. `PSStandardMembers` holds
                // the properties shown by default.
                for x in x.to_vec() {
                    let name = cx.sh.get_member(&x, "Name")?.to_str();
                    let m = match &*x.type_name() {
                        "System.Management.Automation.PSPropertySet" => Member::PropertySet(Rc::new(cx.sh.get_member(&x, "ReferencedPropertyNames")?.to_vec().iter().map(|v| v.to_str()).collect())),
                        "System.Management.Automation.PSNoteProperty" => Member::Note(cx.sh.get_member(&x, "Value")?),
                        _ => continue,
                    };
                    v = cx.sh.attach_member(&v, &name, m);
                }
                return if cx.switch("PassThru") { cx.write(v) } else { Ok(()) };
            }
            k => return throw("System.InvalidOperationException", format!("Cannot add a member with type \"{k}\". Specify a different type for the MemberType parameter."), "CannotAddMemberType", "InvalidOperation", Value::Null),
        };
        new.push((n, m));
    }
    if v.is_null() {
        return Ok(());
    }
    for (n, m) in new {
        let exists = match &v {
            Value::Obj(o) => o.members.borrow().get(&n).is_some(),
            Value::Native(x) => x.extra(&n).is_some(),
            _ => false,
        };
        if exists && !force {
            cx.err("System.InvalidOperationException", format!("Cannot add a member with the name \"{n}\" because a member with that name already exists. To overwrite the member anyway, add the Force parameter to your command."), "MemberAlreadyExists", "InvalidOperation", v.clone())?;
            continue;
        }
        v = cx.sh.attach_member(&v, &n, m);
    }
    if let Some(t) = cx.str("TypeName") {
        match &v {
            Value::Obj(o) => o.add_type(&t),
            Value::Native(n) => n.0.tags.borrow_mut().insert(0, t),
            _ => {}
        }
    }
    if cx.switch("PassThru") {
        return cx.write(v);
    }
    Ok(())
}

/// Members of a script class with their declared types.
fn class_members(c: &Rc<ClassDef>, statics: bool, force: bool, rows: &mut Vec<(String, &'static str, String)>) {
    let lead = if statics { "static " } else { "" };
    let mut add = |n: String, k: &'static str, d: String| {
        rows.retain(|r| !(eq_ci(&r.0, &n) && r.1 == k));
        rows.push((n, k, d));
    };
    for d in c.chain().iter().rev() {
        for p in d.props.iter().filter(|p| p.is_static == statics) {
            let t = p.ty.display_name();
            if force {
                add(format!("get_{}", p.name), "Method", format!("{lead}{t} get_{}()", p.name));
                add(format!("set_{}", p.name), "Method", format!("{lead}void set_{}({t} )", p.name));
            }
            if !p.hidden || force {
                add(p.name.to_string(), "Property", format!("{lead}{t} {} {{get;set;}}", p.name));
            }
        }
        for m in d.methods.iter().filter(|m| (force || !m.hidden) && m.is_static == statics && !eq_ci(&m.name, &d.name)) {
            let args: Vec<String> = m.params.iter().map(|p| format!("{} {}", p.2.display_name(), p.0)).collect();
            add(m.name.to_string(), "Method", format!("{lead}{} {}({})", m.ret.display_name(), m.name, args.join(", ")));
        }
    }
    if statics {
        add("Equals".into(), "Method", "static bool Equals(System.Object objA, System.Object objB)".into());
        add("ReferenceEquals".into(), "Method", "static bool ReferenceEquals(System.Object objA, System.Object objB)".into());
    }
    if statics && force {
        let news: Vec<String> = c
            .methods
            .iter()
            .filter(|m| !m.is_static && eq_ci(&m.name, &c.name))
            .map(|m| format!("{} new({})", c.name, m.params.iter().map(|p| format!("{} {}", p.2.display_name(), p.0)).collect::<Vec<_>>().join(", ")))
            .collect();
        add("new".into(), "Method", if news.is_empty() { format!("{} new()", c.name) } else { news.join(", ") });
    }
}

/// The members every object has for scripts that look behind the scenes.
fn hidden_members(rows: &mut Vec<(String, &'static str, String)>) {
    let names = |f: &dyn Fn(&str) -> bool| rows.iter().filter(|r| f(r.1)).map(|r| r.0.clone()).collect::<Vec<_>>().join(", ");
    let own = names(&|k| k == "Property" || k == "Method");
    let ext = names(&|k| !matches!(k, "Property" | "Method" | "ParameterizedProperty"));
    let list = "System.Collections.ObjectModel.Collection`1[[System.String, System.Private.CoreLib, Version=10.0.0.0, Culture=neutral, PublicKeyToken=7cec85d7bea7798e]]";
    rows.push(("pstypenames".into(), "CodeProperty", format!("{list} pstypenames{{get=PSTypeNames;}}")));
    rows.push(("psadapted".into(), "MemberSet", format!("psadapted {{{own}}}")));
    rows.push(("psbase".into(), "MemberSet", format!("psbase {{{own}}}")));
    rows.push(("psextended".into(), "MemberSet", format!("psextended {{{ext}}}")));
    rows.push(("psobject".into(), "MemberSet", "psobject {Members, Properties, Methods, ImmediateBaseObject, BaseObject, TypeNames, get_Members, get_Properties, get_Methods, get_ImmediateBaseObject, get_BaseObject, get_TypeNames, ToString, Copy, CompareTo, Equals, GetHashCode, GetType}".into()));
}

fn get_member(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let pats: Vec<Wildcard> = cx.args.strs("Name").iter().map(|n| Wildcard::new(n, true)).collect();
    let want = cx.args.get("MemberType").map(|v| v.to_string_lossy().to_ascii_lowercase());
    let kinds = |k: &str| match &want {
        None => true,
        Some(w) => w.split(',').any(|w| match w.trim() {
            "all" => true,
            "properties" => k.ends_with("Property") || k == "PropertySet",
            "methods" => k.ends_with("Method"),
            w => k.eq_ignore_ascii_case(w),
        }),
    };
    let fits = |n: &str, k: &str| kinds(k) && (pats.is_empty() || pats.iter().any(|w| w.is_match(n)));
    let mut seen: Vec<Rc<str>> = Vec::new();
    if items.iter().all(|v| v.is_null()) {
        return cx.err("System.InvalidOperationException", "You must specify an object for the Get-Member cmdlet.", "NoObjectInGetMember", "CloseError", Value::Null);
    }
    for v in items {
        if v.is_null() {
            continue;
        }
        let st = cx.switch("Static");
        let tn: Rc<str> = match (&v, st) {
            (Value::Type(t), true) => t.full_name().into(),
            _ => v.type_names().first().cloned().unwrap_or_else(|| v.type_name()),
        };
        if seen.contains(&tn) {
            continue;
        }
        seen.push(tn.clone());
        let mut rows: Vec<(String, &'static str, String)> = Vec::new();
        if st {
            let t = if let Value::Type(t) = &v { (**t).clone() } else { v.ty() };
            if let Ty::Class(c) = &t {
                class_members(c, true, cx.switch("Force"), &mut rows);
            }
            for (n, k) in rsh_core::members::static_names(cx.sh, &t) {
                if matches!(t, Ty::Class(_)) {
                    continue;
                }
                rows.push((n.clone(), k, if k == "Method" { format!("static {n}()") } else { format!("static property {n}") }));
            }
        } else {
            let shown = if let Value::Native(x) = &v { x.shown() } else { None };
            let known = if let Value::Native(x) = &v { x.member_defs() } else { None }.unwrap_or_default();
            for n in cx.sh.prop_names(&v)? {
                let k = cx.sh.member_kind(&v, &n);
                if k == "Property" && shown.as_ref().is_some_and(|s| !s.iter().any(|x| eq_ci(x, &n))) {
                    continue;
                }
                if let Some(d) = known.iter().find(|d| d.1 == "Property" && k == "Property" && eq_ci(&d.0, &n)) {
                    rows.push((n.to_string(), k, d.2.clone()));
                    continue;
                }
                let d = match k {
                    // Adapted properties can be assigned.
                    "Property" if shown.is_some() => {
                        let x = cx.sh.try_member(&v, &n).ok().flatten().unwrap_or(Value::Null);
                        if let Value::Str(_) = x { format!("string {n} {{get;set;}}") } else { format!("{} {n} {{get;}}", x.type_name()) }
                    }
                    "NoteProperty" => {
                        let x = cx.sh.try_member(&v, &n)?.unwrap_or(Value::Null);
                        let t = if x.is_null() { "object".to_string() } else { x.ty().display_name() };
                        format!("{t} {n}={}", x.to_string_lossy())
                    }
                    "AliasProperty" => {
                        let to = match &v {
                            Value::Obj(o) => o.members.borrow().get(&n).and_then(|m| if let Member::Alias(a) = m { Some(a.clone()) } else { None }),
                            Value::Native(x) => x.extra(&n).and_then(|m| if let Member::Alias(a) = m { Some(a) } else { None }),
                            _ => None,
                        };
                        let to = to.or_else(|| if let Some(Member::Alias(a)) = cx.sh.type_member(&v, &n) { Some(a) } else { None });
                        format!("{n} = {}", to.unwrap_or_else(|| "".into()))
                    }
                    "ScriptProperty" => {
                        let own = match &v {
                            Value::Obj(o) => o.members.borrow().get(&n).cloned(),
                            Value::Native(x) => x.extra(&n),
                            _ => None,
                        };
                        match own.or_else(|| cx.sh.type_member(&v, &n)) {
                            Some(Member::Script { get, set }) => {
                                let part = |k: &str, b: Option<Rc<ScriptBlock>>| b.map_or(String::new(), |b| format!("{k}={};", b.text()));
                                format!("System.Object {n} {{{}{}}}", part("get", get), part("set", set))
                            }
                            _ => format!("System.Object {n} {{get;}}"),
                        }
                    }
                    _ => {
                        let x = cx.sh.try_member(&v, &n).ok().flatten().unwrap_or(Value::Null);
                        format!("{} {n} {{get;}}", if x.is_null() { "Object".to_string() } else { x.ty().display_name() })
                    }
                };
                rows.push((n.to_string(), k, d));
            }
            for (n, k, d) in cx.sh.method_names(&v) {
                rows.push((n, k, d));
            }
            let force = cx.switch("Force");
            if let Value::Obj(o) = &v {
                if let Some(c) = &o.class {
                    class_members(c, false, force, &mut rows);
                }
            }
            if force {
                hidden_members(&mut rows);
            }
            for (n, p) in cx.sh.prop_sets(&v) {
                rows.push((n.to_string(), "PropertySet", format!("{n} {{{}}}", p.iter().map(|x| &**x).collect::<Vec<_>>().join(", "))));
            }
        }
        rows.sort_by_key(|r| (r.1, r.0.to_uppercase()));
        // Aliases and methods come before properties in the usual order.
        let rank = |k: &str| ["AliasProperty", "CodeProperty", "MemberSet", "Method", "Event", "NoteProperty", "ParameterizedProperty", "Property", "PropertySet", "ScriptMethod", "ScriptProperty"].iter().position(|x| *x == k).unwrap_or(99);
        rows.sort_by_key(|r| rank(r.1));
        for (n, k, d) in rows {
            if fits(&n, k) {
                let o = obj("Microsoft.PowerShell.Commands.MemberDefinition", [("TypeName", Value::Str(tn.clone())), ("Name", Value::string(n)), ("MemberType", enum_value("System.Management.Automation.PSMemberTypes", k)), ("Definition", Value::string(d))]);
                cx.write(o)?;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Tee(Vec<Value>);
impl Cmdlet for Tee {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
        self.0.push(v.clone());
        cx.write(v)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let v = std::mem::take(&mut self.0);
        if let Some(n) = cx.str("Variable") {
            let old = if cx.switch("Append") { cx.sh.get_var(&n).map(|x| x.to_vec()).unwrap_or_default() } else { vec![] };
            return cx.sh.set_var(&n, Value::from_output(old.into_iter().chain(v).collect()));
        }
        let mut a: Vec<(&str, Value)> = Vec::new();
        for k in ["FilePath", "LiteralPath", "Encoding"] {
            if let Some(x) = cx.args.get(k) {
                a.push((k, x.clone()));
            }
        }
        if cx.switch("Append") {
            a.push(("Append", Value::Bool(true)));
        }
        cx.sh.call_command("Out-File", &a, Some(v))?;
        Ok(())
    }
}

struct WriteOutput;
impl Cmdlet for WriteOutput {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if cx.piped {
            let v = std::mem::take(&mut cx.input);
            return cx.write(v);
        }
        let v = cx.args.val("InputObject");
        if cx.switch("NoEnumerate") {
            // A single argument was wrapped into an array by the binder.
            let v = match &v {
                Value::Array(a) if a.items.borrow().len() == 1 => a.items.borrow()[0].clone(),
                _ => v,
            };
            return cx.write(v);
        }
        match v {
            Value::Array(a) if a.items.borrow().len() == 1 => {
                let x = a.items.borrow()[0].clone();
                emit(cx.sh, x, cx.out)
            }
            v => emit(cx.sh, v, cx.out),
        }
    }
}
