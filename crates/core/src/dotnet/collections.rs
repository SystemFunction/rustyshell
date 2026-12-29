//! Sets, queues, stacks and similar containers.

use super::*;
use crate::members::{net_err, Enumerator};
use crate::ops;
use indexmap::IndexSet;
use std::cell::RefCell;
use std::collections::VecDeque;

/// `HashSet<T>` and `SortedSet<T>`
pub struct SetObj {
    pub elem: Ty,
    pub sorted: bool,
    pub ci: bool,
    pub items: RefCell<IndexSet<HKey, rustc_hash::FxBuildHasher>>,
}

impl SetObj {
    pub fn new(elem: Ty, sorted: bool, ci: bool) -> Self {
        SetObj { elem, sorted, ci, items: Default::default() }
    }
    fn key(&self, sh: &mut Shell, v: &Value) -> R<HKey> {
        Ok(HKey { v: if matches!(self.elem, Ty::Object) { v.clone() } else { sh.convert(v, &self.elem)? }, ci: self.ci })
    }
    pub fn extend(&self, sh: &mut Shell, v: &Value) -> R<()> {
        for x in v.to_vec() {
            let k = self.key(sh, &x)?;
            self.items.borrow_mut().insert(k);
        }
        self.sort();
        Ok(())
    }
    fn sort(&self) {
        if self.sorted {
            self.items.borrow_mut().sort_by(|a, b| ops::compare_loose(&a.v, &b.v, !self.ci));
        }
    }
    fn list(&self) -> Vec<Value> {
        self.items.borrow().iter().map(|k| k.v.clone()).collect()
    }
}

impl NativeObj for SetObj {
    fn type_name(&self) -> Rc<str> {
        format!("System.Collections.Generic.{}`1[{}]", if self.sorted { "SortedSet" } else { "HashSet" }, self.elem.full_name()).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Count", "Comparer"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Contains", "CopyTo", "ExceptWith", "GetEnumerator", "IntersectWith", "IsProperSubsetOf", "IsProperSupersetOf", "IsSubsetOf", "IsSupersetOf", "Overlaps", "Remove", "RemoveWhere", "SetEquals", "SymmetricExceptWith", "UnionWith"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(self.items.borrow().len() as i32),
            "comparer" => Value::Null,
            "min" if self.sorted => self.list().first().cloned().unwrap_or(Value::Null),
            "max" if self.sorted => self.list().last().cloned().unwrap_or(Value::Null),
            _ => return None,
        })
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.list())
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        if !matches!((l.as_str(), a.len()), ("clear" | "getenumerator" | "toarray", 0) | (_, 1)) {
            return None;
        }
        let r = (|| -> R<Option<Value>> {
            // The other operand of the set operations.
            let other = |sh: &mut Shell| -> R<IndexSet<HKey, rustc_hash::FxBuildHasher>> {
                let mut o: IndexSet<HKey, rustc_hash::FxBuildHasher> = Default::default();
                for x in a[0].to_vec() {
                    o.insert(self.key(sh, &x)?);
                }
                Ok(o)
            };
            Ok(Some(match l.as_str() {
                "add" => {
                    let k = self.key(sh, &a[0])?;
                    let new = self.items.borrow_mut().insert(k);
                    if new {
                        self.sort();
                    }
                    Value::Bool(new)
                }
                "remove" => {
                    let k = self.key(sh, &a[0])?;
                    Value::Bool(self.items.borrow_mut().shift_remove(&k))
                }
                "contains" => {
                    let k = self.key(sh, &a[0])?;
                    Value::Bool(self.items.borrow().contains(&k))
                }
                "clear" => {
                    self.items.borrow_mut().clear();
                    Value::Empty
                }
                "getenumerator" => Enumerator::new(self.list()),
                "toarray" => Value::typed_array(self.elem.clone(), self.list()),
                "unionwith" => {
                    self.extend(sh, &a[0])?;
                    Value::Empty
                }
                "exceptwith" => {
                    let o = other(sh)?;
                    self.items.borrow_mut().retain(|k| !o.contains(k));
                    Value::Empty
                }
                "intersectwith" => {
                    let o = other(sh)?;
                    self.items.borrow_mut().retain(|k| o.contains(k));
                    Value::Empty
                }
                "symmetricexceptwith" => {
                    for k in other(sh)? {
                        let mut i = self.items.borrow_mut();
                        if !i.shift_remove(&k) {
                            i.insert(k);
                        }
                    }
                    self.sort();
                    Value::Empty
                }
                "overlaps" => {
                    let o = other(sh)?;
                    Value::Bool(self.items.borrow().iter().any(|k| o.contains(k)))
                }
                "setequals" => {
                    let o = other(sh)?;
                    let i = self.items.borrow();
                    Value::Bool(o.len() == i.len() && i.iter().all(|k| o.contains(k)))
                }
                "issubsetof" | "ispropersubsetof" => {
                    let o = other(sh)?;
                    let i = self.items.borrow();
                    Value::Bool(i.iter().all(|k| o.contains(k)) && (l == "issubsetof" || i.len() < o.len()))
                }
                "issupersetof" | "ispropersupersetof" => {
                    let o = other(sh)?;
                    let i = self.items.borrow();
                    Value::Bool(o.iter().all(|k| i.contains(k)) && (l == "issupersetof" || o.len() < i.len()))
                }
                "removewhere" => {
                    let Value::Block(b) = &a[0] else { return Ok(None) };
                    let mut c = 0;
                    for v in self.list() {
                        if sh.call_block_with(b, Some(v.clone()), std::slice::from_ref(&v))?.truthy() {
                            let k = self.key(sh, &v)?;
                            self.items.borrow_mut().shift_remove(&k);
                            c += 1;
                        }
                    }
                    Value::Int(c)
                }
                "copyto" => Value::Empty,
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }
    as_any!();
}

/// `Queue`, `Stack`, `ConcurrentBag` and `LinkedList`, generic or not.
pub struct SeqObj {
    pub ty: Rc<str>,
    pub elem: Ty,
    /// Items leave at the end they were added to.
    pub lifo: bool,
    pub items: RefCell<VecDeque<Value>>,
}

impl SeqObj {
    fn list(&self) -> Vec<Value> {
        let i = self.items.borrow();
        if self.lifo { i.iter().rev().cloned().collect() } else { i.iter().cloned().collect() }
    }
    fn take(&self) -> Option<Value> {
        let mut i = self.items.borrow_mut();
        if self.lifo { i.pop_back() } else { i.pop_front() }
    }
    fn peek(&self) -> Option<Value> {
        let i = self.items.borrow();
        if self.lifo { i.back().cloned() } else { i.front().cloned() }
    }
}

impl NativeObj for SeqObj {
    fn type_name(&self) -> Rc<str> {
        self.ty.clone()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Count", "IsSynchronized", "SyncRoot"])
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.lifo {
            &["Clear", "Contains", "GetEnumerator", "Peek", "Pop", "Push", "ToArray", "TryPeek", "TryPop"]
        } else {
            &["Clear", "Contains", "Dequeue", "Enqueue", "GetEnumerator", "Peek", "ToArray", "TryDequeue", "TryPeek"]
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(self.items.borrow().len() as i32),
            "isempty" => Value::Bool(self.items.borrow().is_empty()),
            "issynchronized" => Value::Bool(false),
            "first" => self.items.borrow().front().cloned().unwrap_or(Value::Null),
            "last" => self.items.borrow().back().cloned().unwrap_or(Value::Null),
            _ => return None,
        })
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.list())
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let empty = || net_err("System.InvalidOperationException", if self.lifo { "Stack empty." } else { "Queue empty." });
        Some(match (l.as_str(), a.len()) {
            ("enqueue" | "push" | "add" | "addlast", 1) => sh.convert(&a[0], &self.elem).map(|v| {
                self.items.borrow_mut().push_back(v);
                Value::Empty
            }),
            ("addfirst", 1) => sh.convert(&a[0], &self.elem).map(|v| {
                self.items.borrow_mut().push_front(v);
                Value::Empty
            }),
            ("removefirst", 0) => {
                self.items.borrow_mut().pop_front();
                Ok(Value::Empty)
            }
            ("removelast", 0) => {
                self.items.borrow_mut().pop_back();
                Ok(Value::Empty)
            }
            ("dequeue" | "pop", 0) => self.take().map_or_else(empty, Ok),
            ("peek", 0) => self.peek().map_or_else(empty, Ok),
            ("trydequeue" | "trypop" | "trytake", 1) => {
                let v = self.take();
                let ok = v.is_some();
                crate::members::set_ref(a.first(), v.unwrap_or(Value::Null));
                Ok(Value::Bool(ok))
            }
            ("trypeek", 1) => {
                let v = self.peek();
                let ok = v.is_some();
                crate::members::set_ref(a.first(), v.unwrap_or(Value::Null));
                Ok(Value::Bool(ok))
            }
            ("contains", 1) => Ok(Value::Bool(self.items.borrow().iter().any(|x| ops::equals(x, &a[0], true)))),
            ("clear", 0) => {
                self.items.borrow_mut().clear();
                Ok(Value::Empty)
            }
            ("toarray", 0) => Ok(Value::typed_array(self.elem.clone(), self.list())),
            ("getenumerator", 0) => Ok(Enumerator::new(self.list())),
            ("trimexcess", 0) => Ok(Value::Empty),
            _ => return None,
        })
    }
    as_any!();
}

/// `System.Random`: the seeded generator reproduces .NET's sequence.
pub struct RandomObj(pub RefCell<Rng>);

pub enum Rng {
    Seeded { arr: Box<[i32; 56]>, next: usize, nextp: usize },
    System,
}

impl Rng {
    pub fn seeded(seed: i32) -> Self {
        let mut a = Box::new([0i32; 56]);
        let sub = if seed == i32::MIN { i32::MAX } else { seed.abs() };
        let mut mj = 161_803_398 - sub;
        a[55] = mj;
        let mut mk = 1;
        let mut ii = 0;
        for _ in 1..55 {
            ii += 21;
            if ii >= 55 {
                ii -= 55;
            }
            a[ii] = mk;
            mk = mj.wrapping_sub(mk);
            if mk < 0 {
                mk = mk.wrapping_add(i32::MAX);
            }
            mj = a[ii];
        }
        for _ in 1..5 {
            for i in 1..56 {
                let mut n = i + 30;
                if n >= 55 {
                    n -= 55;
                }
                a[i] = a[i].wrapping_sub(a[1 + n]);
                if a[i] < 0 {
                    a[i] = a[i].wrapping_add(i32::MAX);
                }
            }
        }
        Rng::Seeded { arr: a, next: 0, nextp: 21 }
    }
    fn sample(&mut self) -> i32 {
        match self {
            Rng::Seeded { arr, next, nextp } => {
                *next = if *next + 1 >= 56 { 1 } else { *next + 1 };
                *nextp = if *nextp + 1 >= 56 { 1 } else { *nextp + 1 };
                let mut r = arr[*next].wrapping_sub(arr[*nextp]);
                if r == i32::MAX {
                    r -= 1;
                }
                if r < 0 {
                    r = r.wrapping_add(i32::MAX);
                }
                arr[*next] = r;
                r
            }
            Rng::System => (random_u64() % i32::MAX as u64) as i32,
        }
    }
    pub fn next_f64(&mut self) -> f64 {
        match self {
            Rng::System => (random_u64() >> 11) as f64 / (1u64 << 53) as f64,
            _ => self.sample() as f64 * (1.0 / i32::MAX as f64),
        }
    }
    /// `min <= n < max`
    pub fn next_range(&mut self, min: i64, max: i64) -> i64 {
        let span = max.wrapping_sub(min) as u64;
        if span <= 1 {
            return min;
        }
        match self {
            Rng::System => {
                // Rejection sampling keeps the distribution even.
                let lim = u64::MAX - u64::MAX % span;
                loop {
                    let r = random_u64();
                    if r < lim {
                        return min.wrapping_add((r % span) as i64);
                    }
                }
            }
            _ if span <= i32::MAX as u64 => min + (self.next_f64() * span as f64) as i64,
            _ => {
                let mut n = self.sample();
                if self.sample() % 2 == 0 {
                    n = -n;
                }
                let d = (n as f64 + (i32::MAX - 1) as f64) / (2 * (i32::MAX as u32) - 1) as f64;
                min.wrapping_add((d * span as f64) as i64)
            }
        }
    }
    pub fn fill(&mut self, b: &mut [u8]) {
        match self {
            Rng::System => random_bytes(b),
            _ => b.iter_mut().for_each(|x| *x = self.sample() as u8),
        }
    }
}

/// Cryptographically strong random bytes from the operating system.
pub fn random_bytes(b: &mut [u8]) {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Security::Cryptography::BCryptGenRandom(std::ptr::null_mut(), b.as_mut_ptr(), b.len() as u32, windows_sys::Win32::Security::Cryptography::BCRYPT_USE_SYSTEM_PREFERRED_RNG);
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(b);
        }
    }
}

pub fn random_u64() -> u64 {
    // Buffer a block: one system call per value would be slow.
    thread_local!(static BUF: RefCell<(Vec<u8>, usize)> = const { RefCell::new((Vec::new(), 0)) });
    BUF.with(|b| {
        let mut b = b.borrow_mut();
        if b.1 + 8 > b.0.len() {
            b.0.resize(4096, 0);
            random_bytes(&mut b.0);
            b.1 = 0;
        }
        let at = b.1;
        b.1 += 8;
        u64::from_le_bytes(b.0[at..at + 8].try_into().unwrap())
    })
}

pub fn new_guid() -> [u8; 16] {
    let mut g = [0u8; 16];
    random_bytes(&mut g);
    // Version 4 in the layout `fmt_guid` prints.
    g[6] = g[6] & 0x0F | 0x40;
    g[8] = g[8] & 0x3F | 0x80;
    g
}

impl NativeObj for RandomObj {
    fn type_name(&self) -> Rc<str> {
        "System.Random".into()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Next", "NextBytes", "NextDouble", "NextInt64", "NextSingle"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let mut r = self.0.borrow_mut();
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("next", 0) => Value::Int(r.sample()),
                ("next" | "nextint64", 1 | 2) => {
                    let (lo, hi) = if a.len() == 1 { (0, int(sh, a, 0)?) } else { (int(sh, a, 0)?, int(sh, a, 1)?) };
                    if lo > hi {
                        return net_err("System.ArgumentOutOfRangeException", "'minValue' cannot be greater than maxValue. (Parameter 'minValue')");
                    }
                    let v = r.next_range(lo, hi);
                    if n.len() > 4 { Value::Long(v) } else { Value::Int(v as i32) }
                }
                ("nextint64", 0) => Value::Long(r.next_range(0, i64::MAX)),
                ("nextdouble", 0) => Value::Double(r.next_f64()),
                ("nextsingle", 0) => Value::Single(r.next_f64() as f32),
                ("nextbytes", 1) => {
                    if let Value::Array(x) = &a[0] {
                        let mut b = vec![0u8; x.items.borrow().len()];
                        r.fill(&mut b);
                        *x.items.borrow_mut() = b.into_iter().map(Value::Byte).collect();
                    }
                    Value::Empty
                }
                _ => return crate::members::no_overload(n, a.len()),
            })
        })())
    }
    as_any!();
}

// ---- arrays with several dimensions -------------------------------------------

/// `[int[,]]::new(2, 3)`: elements in row order.
pub struct MdArray {
    pub elem: Ty,
    pub dims: Vec<usize>,
    pub items: RefCell<Vec<Value>>,
}

impl MdArray {
    pub fn create(sh: &mut Shell, elem: Ty, sizes: &[Value]) -> R<Value> {
        let mut dims = Vec::new();
        for s in sizes {
            let n = sh.convert(s, &Ty::Int)?.as_i64().unwrap_or(0);
            if n < 0 {
                return crate::error::throw("System.OverflowException", "Arithmetic operation resulted in an overflow.", "OverflowException", "NotSpecified", Value::Null);
            }
            dims.push(n as usize);
        }
        let n = dims.iter().try_fold(1usize, |a, b| a.checked_mul(*b)).filter(|n| *n < 1 << 30);
        let Some(n) = n else {
            return crate::error::throw("System.OutOfMemoryException", "Array dimensions exceeded supported range.", "OutOfMemoryException", "NotSpecified", Value::Null);
        };
        let d = elem.default_value();
        Ok(Value::native(MdArray { elem, dims, items: RefCell::new(vec![d; n]) }))
    }
    fn offset(&self, i: &Value) -> R<usize> {
        let ix = i.to_vec();
        if ix.len() != self.dims.len() {
            return crate::error::runtime(format!("Array dimensions do not match: the array has {} and {} were given.", self.dims.len(), ix.len()), "NeedMultidimensionalIndex");
        }
        let mut o = 0;
        for (x, d) in ix.iter().zip(&self.dims) {
            match x.as_i64().map(|n| if n < 0 { n + *d as i64 } else { n }) {
                Some(n) if n >= 0 && (n as usize) < *d => o = o * d + n as usize,
                _ => return crate::error::throw("System.IndexOutOfRangeException", "Index was outside the bounds of the array.", "System.IndexOutOfRangeException", "OperationStopped", Value::Null),
            }
        }
        Ok(o)
    }
    pub fn at(&self, i: &Value) -> R<Value> {
        let o = self.offset(i)?;
        Ok(self.items.borrow()[o].clone())
    }
}

impl NativeObj for MdArray {
    fn type_name(&self) -> Rc<str> {
        format!("{}[{}]", self.elem.full_name(), ",".repeat(self.dims.len() - 1)).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Array".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Length", "LongLength", "Rank", "Count"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetLength", "GetLowerBound", "GetUpperBound", "GetValue", "SetValue", "Clone"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "length" | "count" => Value::Int(self.items.borrow().len() as i32),
            "longlength" => Value::Long(self.items.borrow().len() as i64),
            "rank" => Value::Int(self.dims.len() as i32),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let dim = |f: fn(usize) -> i32| match a.first().and_then(|d| d.as_i64()).and_then(|d| self.dims.get(d as usize)) {
            Some(d) => Ok(Value::Int(f(*d))),
            None => crate::error::throw("System.IndexOutOfRangeException", "Index was outside the bounds of the array.", "System.IndexOutOfRangeException", "OperationStopped", Value::Null),
        };
        Some(match n.to_ascii_lowercase().as_str() {
            "getlength" => dim(|d| d as i32),
            "getlowerbound" => dim(|_| 0),
            "getupperbound" => dim(|d| d as i32 - 1),
            "getvalue" => self.at(&Value::array(a.to_vec())),
            "setvalue" if a.len() > 1 => match sh.convert(&a[0], &self.elem) {
                Ok(v) => self.offset(&Value::array(a[1..].to_vec())).map(|o| {
                    self.items.borrow_mut()[o] = v;
                    Value::Empty
                }),
                Err(e) => Err(e),
            },
            "clone" => Ok(Value::native(MdArray { elem: self.elem.clone(), dims: self.dims.clone(), items: RefCell::new(self.items.borrow().clone()) })),
            _ => return None,
        })
    }
    fn index(&self, i: &Value) -> Option<Value> {
        self.at(i).ok()
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        Some(self.offset(i).map(|o| self.items.borrow_mut()[o] = v.clone()))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.borrow().clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
