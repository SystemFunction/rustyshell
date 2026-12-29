//! Objects that threads share: synchronized and concurrent collections,
//! locks, events and cancellation tokens.

use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::members::{dict_entry, set_ref, Enumerator, PsRef};
use rsh_core::ops;
use rsh_core::types::Ty;
use rsh_core::value::*;
use rsh_core::wire::Wire;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

pub fn register(sh: &mut Shell) {
    sh.ext.statics.push(Rc::new(statics));
    sh.ext.constructors.push(Rc::new(construct));
}

fn next_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    /// Session that converts values where the engine gives access to none.
    static HELPER: RefCell<Option<Shell>> = const { RefCell::new(None) };
}

pub fn helper<T>(factory: Option<fn() -> Shell>, f: impl FnOnce(&mut Shell) -> T) -> T {
    let mut sh = HELPER.with(|h| h.borrow_mut().take()).unwrap_or_else(factory.unwrap_or(Shell::new));
    let r = f(&mut sh);
    HELPER.with(|h| *h.borrow_mut() = Some(sh));
    r
}

// ---- shared collections -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Table,
    Dict,
    Object,
    List,
    Bag,
    Queue,
    Stack,
    Blocking,
}

/// Text form of a key: strings fold case in hashtables.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Text(Box<str>),
    Num(i64),
    Other(Box<str>),
}

struct Slot {
    /// Changes with every store, so that copies held by a thread can be reused.
    ver: u64,
    key: Wire,
    val: Wire,
}

#[derive(Default)]
struct Data {
    map: indexmap::IndexMap<Key, Slot, rustc_hash::FxBuildHasher>,
    list: Vec<Slot>,
    /// `CompleteAdding` was called.
    closed: bool,
}

struct Store {
    id: u64,
    kind: Kind,
    /// Type names, most specific first.
    types: Vec<Box<str>>,
    ci: bool,
    /// Declared types of keys and values.
    key_ty: Box<str>,
    val_ty: Box<str>,
    sync: bool,
    data: Mutex<Data>,
    more: Condvar,
}

/// The view one thread has of a shared collection.
pub struct Shared {
    s: Arc<Store>,
    /// Objects as this thread got to know them.
    seen: RefCell<FxHashMap<u64, Value>>,
}

fn wrap(s: Arc<Store>) -> Value {
    Value::native(Shared { s, seen: RefCell::default() })
}

fn store(kind: Kind, types: &[&str], ci: bool, key: &Ty, val: &Ty, sync: bool) -> Store {
    Store {
        id: next_id(),
        kind,
        types: types.iter().map(|t| Box::from(*t)).collect(),
        ci,
        key_ty: key.full_name().into(),
        val_ty: val.full_name().into(),
        sync,
        data: Mutex::default(),
        more: Condvar::new(),
    }
}

/// Packs a value. Tables, lists and plain objects become shared themselves,
/// so changes made through the collection reach every thread.
fn pack(sh: &mut Shell, v: &Value) -> Wire {
    match v {
        Value::Hash(h) => {
            let types: Vec<Rc<str>> = v.type_names();
            let l: Vec<&str> = types.iter().map(|t| &**t).collect();
            let s = store(Kind::Table, &l, h.ci, &Ty::Object, &Ty::Object, false);
            let o = Shared { s: Arc::new(s), seen: RefCell::default() };
            for (k, x) in h.entries() {
                o.put(sh, &k, &x);
            }
            share(o.s)
        }
        Value::Array(a) if a.kind != ArrKind::Array => {
            let types: Vec<Rc<str>> = v.type_names();
            let l: Vec<&str> = types.iter().map(|t| &**t).collect();
            let o = Shared { s: Arc::new(store(Kind::List, &l, true, &Ty::Object, &a.elem, false)), seen: RefCell::default() };
            let items = a.items.borrow().clone();
            for x in &items {
                o.push(sh, x);
            }
            share(o.s)
        }
        Value::Obj(p) if p.is_custom() && p.members.borrow().0.iter().all(|m| matches!(m.1, Member::Note(_))) => {
            let types = p.types.borrow().clone();
            let l: Vec<&str> = types.iter().map(|t| &**t).collect();
            let o = Shared { s: Arc::new(store(Kind::Object, &l, true, &Ty::String, &Ty::Object, false)), seen: RefCell::default() };
            let m = p.members.borrow().clone();
            for (n, x) in &m.0 {
                if let Member::Note(x) = x {
                    o.put(sh, &Value::Str(n.clone()), x);
                }
            }
            share(o.s)
        }
        v => Wire::pack(sh, v),
    }
}

/// The same object, or an equal simple value.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Native(x), Value::Native(y)) => x.addr() == y.addr(),
        (Value::Obj(x), Value::Obj(y)) => Rc::ptr_eq(x, y),
        (Value::Hash(x), Value::Hash(y)) => Rc::ptr_eq(x, y),
        (Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
        (Value::Null, Value::Null) => true,
        _ => a.type_name() == b.type_name() && ops::equals(a, b, true),
    }
}

/// Adds to an integer and keeps its type; it wraps like the CPU does.
fn add_int(v: &Value, n: i64) -> Value {
    match v {
        Value::Long(x) => Value::Long(x.wrapping_add(n)),
        v => Value::Int((v.as_i64().unwrap_or(0) as i32).wrapping_add(n as i32)),
    }
}

fn share(s: Arc<Store>) -> Wire {
    Wire::Make(Arc::new(move || wrap(s.clone())))
}

impl Shared {
    fn key(&self, k: &Value) -> Key {
        match k {
            Value::Str(s) if self.s.ci => Key::Text(s.chars().map(fold).collect::<String>().into()),
            Value::Str(s) => Key::Text((**s).into()),
            k if k.is_integer() => Key::Num(k.as_i64().unwrap_or(0)),
            k => Key::Other(format!("{}:{}", k.type_name(), k.to_string_lossy()).into()),
        }
    }

    /// Remembers the value itself for this thread, a packed copy for the others.
    fn slot(&self, sh: &mut Shell, k: &Value, v: &Value) -> Slot {
        let ver = next_id();
        let val = pack(sh, v);
        let live = match (&val, v) {
            // Shared from now on: this thread uses the shared form as well.
            (Wire::Make(f), Value::Hash(_) | Value::Array(_) | Value::Obj(_)) => Some(f()),
            (_, Value::Obj(_) | Value::Native(_) | Value::Array(_) | Value::Block(_)) => Some(v.clone()),
            _ => None,
        };
        if let Some(x) = live {
            self.keep(ver, x);
        }
        Slot { ver, key: Wire::pack(sh, k), val }
    }

    fn keep(&self, ver: u64, v: Value) {
        let mut seen = self.seen.borrow_mut();
        if seen.len() > 64 {
            // Drop what the collection no longer holds.
            let d = self.s.data.lock().unwrap();
            if seen.len() > 2 * (d.map.len() + d.list.len()) {
                let live: std::collections::HashSet<u64> = d.map.values().chain(&d.list).map(|s| s.ver).collect();
                seen.retain(|k, _| live.contains(k));
            }
        }
        seen.insert(ver, v);
    }

    fn open(&self, ver: u64, w: &Wire) -> Value {
        if let Some(v) = self.seen.borrow().get(&ver) {
            return v.clone();
        }
        let v = helper(None, |sh| w.unpack(sh));
        if matches!(v, Value::Obj(_) | Value::Native(_) | Value::Hash(_) | Value::Array(_) | Value::Block(_)) {
            self.keep(ver, v.clone());
        }
        v
    }

    fn put(&self, sh: &mut Shell, k: &Value, v: &Value) {
        let s = self.slot(sh, k, v);
        let key = self.key(k);
        self.s.data.lock().unwrap().map.insert(key, s);
        self.s.more.notify_all();
    }

    fn push(&self, sh: &mut Shell, v: &Value) {
        let s = self.slot(sh, &Value::Null, v);
        self.s.data.lock().unwrap().list.push(s);
        self.s.more.notify_all();
    }

    fn find(&self, k: &Value) -> Option<Value> {
        let key = self.key(k);
        let (ver, w) = {
            let d = self.s.data.lock().unwrap();
            let s = d.map.get(&key)?;
            (s.ver, s.val.clone())
        };
        Some(self.open(ver, &w))
    }

    fn is_map(&self) -> bool {
        matches!(self.s.kind, Kind::Table | Kind::Dict | Kind::Object)
    }

    fn pairs(&self) -> Vec<(Value, Value)> {
        let l: Vec<(Wire, u64, Wire)> = self.s.data.lock().unwrap().map.values().map(|s| (s.key.clone(), s.ver, s.val.clone())).collect();
        l.iter().map(|(k, n, v)| (helper(None, |sh| k.unpack(sh)), self.open(*n, v))).collect()
    }

    fn list(&self) -> Vec<Value> {
        let l: Vec<(u64, Wire)> = self.s.data.lock().unwrap().list.iter().map(|s| (s.ver, s.val.clone())).collect();
        let mut v: Vec<Value> = l.iter().map(|(n, w)| self.open(*n, w)).collect();
        if matches!(self.s.kind, Kind::Stack | Kind::Bag) {
            v.reverse();
        }
        v
    }

    fn len(&self) -> usize {
        let d = self.s.data.lock().unwrap();
        if self.is_map() { d.map.len() } else { d.list.len() }
    }

    /// Removes the next item of a queue, stack or bag.
    fn take(&self, remove: bool) -> Option<Value> {
        let (ver, w) = {
            let mut d = self.s.data.lock().unwrap();
            let i = match self.s.kind {
                Kind::Stack | Kind::Bag => d.list.len().checked_sub(1)?,
                _ => 0,
            };
            let s = d.list.get(i)?;
            let r = (s.ver, s.val.clone());
            if remove {
                d.list.remove(i);
            }
            r
        };
        let v = self.open(ver, &w);
        if remove {
            self.seen.borrow_mut().remove(&ver);
            self.s.more.notify_all();
        }
        Some(v)
    }

    fn typed(&self, sh: &mut Shell, v: &Value, ty: &str) -> R<Value> {
        if ty == "System.Object" {
            return Ok(v.clone());
        }
        match sh.resolve_type(ty) {
            Some(t) => sh.convert(v, &t),
            None => Ok(v.clone()),
        }
    }

    /// Runs a method the plain collection has and stores what it left.
    fn through(&self, sh: &mut Shell, n: &str, a: &[Value]) -> R<Value> {
        if self.is_map() {
            let mut h = PsHash::table();
            h.ci = self.s.ci;
            for (k, v) in self.pairs() {
                h.set(k, v);
            }
            return sh.call_member(&Value::hash(h), n, a);
        }
        let before = self.list();
        let t = Value::list(ArrKind::List, Ty::Object, before.clone());
        let r = sh.call_member(&t, n, a)?;
        let after = t.to_vec();
        let same = before.len() == after.len() && before.iter().zip(&after).all(|(a, b)| same(a, b));
        if !same {
            let slots: Vec<Slot> = after.iter().map(|v| self.slot(sh, &Value::Null, v)).collect();
            self.s.data.lock().unwrap().list = slots;
        }
        Ok(r)
    }

    fn map_call(&self, sh: &mut Shell, l: &str, a: &[Value]) -> Option<R<Value>> {
        let dict = self.s.kind == Kind::Dict;
        let key = |sh: &mut Shell| -> R<Value> {
            if a[0].is_null() {
                return throw("System.ArgumentNullException", "Key cannot be null. (Parameter 'key')", "ArgumentNullException", "NotSpecified", Value::Null);
            }
            self.typed(sh, &a[0], &self.s.key_ty)
        };
        let val = |sh: &mut Shell, i: usize| self.typed(sh, &a[i], &self.s.val_ty);
        Some((|| {
            Ok(match (l, a.len()) {
                ("add", 2) if !dict => {
                    let (k, v) = (key(sh)?, val(sh, 1)?);
                    let s = self.slot(sh, &k, &v);
                    let hk = self.key(&k);
                    let mut d = self.s.data.lock().unwrap();
                    if d.map.contains_key(&hk) {
                        drop(d);
                        let t = k.to_string_lossy();
                        return throw("System.ArgumentException", format!("Item has already been added. Key in dictionary: '{t}'  Key being added: '{t}'"), "ArgumentException", "NotSpecified", Value::Null);
                    }
                    d.map.insert(hk, s);
                    Value::Empty
                }
                ("set_item", 2) => {
                    let (k, v) = (key(sh)?, val(sh, 1)?);
                    self.put(sh, &k, &v);
                    Value::Empty
                }
                ("tryadd", 2) => {
                    let (k, v) = (key(sh)?, val(sh, 1)?);
                    let s = self.slot(sh, &k, &v);
                    let hk = self.key(&k);
                    let mut d = self.s.data.lock().unwrap();
                    let new = !d.map.contains_key(&hk);
                    if new {
                        d.map.insert(hk, s);
                    }
                    Value::Bool(new)
                }
                ("item" | "get_item", 1) => {
                    let k = key(sh)?;
                    match self.find(&k) {
                        Some(v) => v,
                        None if dict => return throw("System.Collections.Generic.KeyNotFoundException", format!("The given key '{}' was not present in the dictionary.", k.to_string_lossy()), "KeyNotFoundException", "NotSpecified", Value::Null),
                        None => Value::Null,
                    }
                }
                ("containskey", 1) | ("contains", 1) => {
                    let k = key(sh)?;
                    let k = self.key(&k);
                    Value::Bool(self.s.data.lock().unwrap().map.contains_key(&k))
                }
                ("trygetvalue", 2) => {
                    let k = key(sh)?;
                    let v = self.find(&k);
                    let ok = v.is_some();
                    set_ref(a.get(1), v.unwrap_or(Value::Null));
                    Value::Bool(ok)
                }
                ("remove", 1) | ("tryremove", 2) => {
                    let k = key(sh)?;
                    let old = if l == "tryremove" { self.find(&k) } else { None };
                    let hk = self.key(&k);
                    let ok = self.s.data.lock().unwrap().map.shift_remove(&hk).is_some();
                    if l == "remove" {
                        return Ok(if dict { Value::Bool(ok) } else { Value::Empty });
                    }
                    if ok {
                        set_ref(a.get(1), old.unwrap_or(Value::Null));
                    }
                    Value::Bool(ok)
                }
                ("tryupdate", 3) => {
                    let (k, v) = (key(sh)?, val(sh, 1)?);
                    let ok = self.find(&k).is_some_and(|old| ops::equals(&old, &a[2], false));
                    if ok {
                        self.put(sh, &k, &v);
                    }
                    Value::Bool(ok)
                }
                ("getoradd", 2) => {
                    let k = key(sh)?;
                    if let Some(v) = self.find(&k) {
                        return Ok(v);
                    }
                    let v = match &a[1] {
                        Value::Block(b) => Value::from_output(sh.block_output(b, None, std::slice::from_ref(&k))?),
                        v => v.clone(),
                    };
                    let v = self.typed(sh, &v, &self.s.val_ty)?;
                    let s = self.slot(sh, &k, &v);
                    let hk = self.key(&k);
                    let mut d = self.s.data.lock().unwrap();
                    d.map.entry(hk).or_insert(s);
                    drop(d);
                    self.find(&k).unwrap_or(v)
                }
                ("addorupdate", 3) => {
                    let k = key(sh)?;
                    loop {
                        let old = {
                            let hk = self.key(&k);
                            self.s.data.lock().unwrap().map.get(&hk).map(|s| s.ver)
                        };
                        let v = match (old.and_then(|_| self.find(&k)), &a[1], &a[2]) {
                            (Some(o), _, Value::Block(b)) => Value::from_output(sh.block_output(b, None, &[k.clone(), o])?),
                            (Some(_), _, v) => v.clone(),
                            (None, Value::Block(b), _) => Value::from_output(sh.block_output(b, None, std::slice::from_ref(&k))?),
                            (None, v, _) => v.clone(),
                        };
                        let v = self.typed(sh, &v, &self.s.val_ty)?;
                        let s = self.slot(sh, &k, &v);
                        let hk = self.key(&k);
                        let mut d = self.s.data.lock().unwrap();
                        // Another thread was faster: compute the value again.
                        if d.map.get(&hk).map(|s| s.ver) != old {
                            continue;
                        }
                        d.map.insert(hk, s);
                        return Ok(v);
                    }
                }
                ("clear", 0) => {
                    self.s.data.lock().unwrap().map.clear();
                    Value::Empty
                }
                ("toarray", 0) | ("getenumerator", 0) => {
                    let l = self.pairs().into_iter().map(|(k, v)| if dict { obj("System.Collections.Generic.KeyValuePair`2", [("Key", k), ("Value", v)]) } else { dict_entry(k, v) }).collect();
                    Enumerator::new(l)
                }
                _ => return self.through(sh, l, a),
            })
        })())
    }

    fn list_call(&self, sh: &mut Shell, l: &str, a: &[Value]) -> Option<R<Value>> {
        let val = |sh: &mut Shell, i: usize| self.typed(sh, &a[i], &self.s.val_ty);
        Some((|| {
            Ok(match (l, a.len()) {
                ("add" | "enqueue" | "push", 1) | ("tryadd", 1..=2) => {
                    if self.s.data.lock().unwrap().closed {
                        return throw("System.InvalidOperationException", "The collection has been marked as complete with regards to additions.", "InvalidOperationException", "NotSpecified", Value::Null);
                    }
                    let v = val(sh, 0)?;
                    let n = self.len();
                    self.push(sh, &v);
                    match (l, self.s.kind) {
                        ("tryadd", _) => Value::Bool(true),
                        // ArrayList.Add returns the index.
                        ("add", Kind::List) if &*self.s.val_ty == "System.Object" && self.s.types[0].contains("ArrayList") => Value::Int(n as i32),
                        _ => Value::Empty,
                    }
                }
                ("trydequeue" | "trypop" | "trytake" | "trypeek", 1..=2) if self.s.kind != Kind::List => {
                    let limit = a.get(1).and_then(|t| t.as_i64()).unwrap_or(0);
                    let start = Instant::now();
                    loop {
                        if let Some(v) = self.take(l != "trypeek") {
                            set_ref(a.first(), v);
                            return Ok(Value::Bool(true));
                        }
                        if limit >= 0 && start.elapsed() >= Duration::from_millis(limit as u64) || self.s.data.lock().unwrap().closed {
                            return Ok(Value::Bool(false));
                        }
                        self.nap(sh)?;
                    }
                }
                ("dequeue" | "pop" | "peek", 0) if self.s.kind != Kind::List => match self.take(l != "peek") {
                    Some(v) => v,
                    None => return throw("System.InvalidOperationException", "Queue empty.", "InvalidOperationException", "NotSpecified", Value::Null),
                },
                // BlockingCollection waits for the next item.
                ("take", 0) => loop {
                    if let Some(v) = self.take(true) {
                        return Ok(v);
                    }
                    if self.s.data.lock().unwrap().closed {
                        return throw("System.InvalidOperationException", "The collection argument is empty and has been marked as complete with regards to additions.", "InvalidOperationException", "NotSpecified", Value::Null);
                    }
                    self.nap(sh)?;
                },
                ("completeadding", 0) => {
                    self.s.data.lock().unwrap().closed = true;
                    self.s.more.notify_all();
                    Value::Empty
                }
                ("getconsumingenumerable", 0) => {
                    // The items are collected until no more can come.
                    let mut o = Vec::new();
                    loop {
                        while let Some(v) = self.take(true) {
                            o.push(v);
                        }
                        if self.s.data.lock().unwrap().closed && self.len() == 0 {
                            return Ok(Value::array(o));
                        }
                        self.nap(sh)?;
                    }
                }
                ("clear", 0) => {
                    self.s.data.lock().unwrap().list.clear();
                    Value::Empty
                }
                ("toarray", 0) => {
                    let t = sh.resolve_type(&self.s.val_ty).unwrap_or(Ty::Object);
                    Value::typed_array(t, self.list())
                }
                ("getenumerator", 0) => Enumerator::new(self.list()),
                ("item" | "get_item", 1) => self.index(&a[0]).unwrap_or(Value::Null),
                ("dispose" | "close", 0) => Value::Empty,
                ("pushrange", 1) => {
                    for v in a[0].to_vec() {
                        self.push(sh, &v);
                    }
                    Value::Empty
                }
                _ => return self.through(sh, l, a),
            })
        })())
    }

    /// Waits a moment for another thread to add something.
    fn nap(&self, sh: &mut Shell) -> R<()> {
        sh.check_interrupt()?;
        let g = self.s.data.lock().unwrap();
        drop(self.s.more.wait_timeout(g, Duration::from_millis(30)));
        Ok(())
    }
}

impl NativeObj for Shared {
    fn type_name(&self) -> Rc<str> {
        (*self.s.types[0]).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        self.s.types.iter().map(|t| Rc::from(&**t)).collect()
    }
    fn props(&self) -> Vec<Rc<str>> {
        if self.s.kind == Kind::Object {
            return self.pairs().iter().map(|p| p.0.to_str()).collect();
        }
        let l: &[&str] = match self.s.kind {
            Kind::Table => &["IsReadOnly", "IsFixedSize", "IsSynchronized", "Keys", "Values", "SyncRoot", "Count"],
            Kind::Dict => &["Count", "IsEmpty", "Keys", "Values"],
            Kind::Blocking => &["BoundedCapacity", "IsAddingCompleted", "IsCompleted", "Count"],
            Kind::List => &["Capacity", "Count", "IsFixedSize", "IsReadOnly", "IsSynchronized", "SyncRoot"],
            _ => &["Count", "IsEmpty"],
        };
        l.iter().map(|x| Rc::from(*x)).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.s.kind {
            Kind::Object => &[],
            Kind::Table => &["Add", "Clear", "Clone", "Contains", "ContainsKey", "ContainsValue", "CopyTo", "GetEnumerator", "Remove"],
            Kind::Dict => &["AddOrUpdate", "Clear", "ContainsKey", "GetEnumerator", "GetOrAdd", "ToArray", "TryAdd", "TryGetValue", "TryRemove", "TryUpdate"],
            Kind::List => &["Add", "AddRange", "Clear", "Contains", "GetEnumerator", "GetRange", "IndexOf", "Insert", "Remove", "RemoveAt", "Reverse", "Sort", "ToArray"],
            Kind::Bag => &["Add", "Clear", "GetEnumerator", "ToArray", "TryPeek", "TryTake"],
            Kind::Queue => &["Clear", "Enqueue", "GetEnumerator", "ToArray", "TryDequeue", "TryPeek"],
            Kind::Stack => &["Clear", "GetEnumerator", "Push", "PushRange", "ToArray", "TryPeek", "TryPop"],
            Kind::Blocking => &["Add", "CompleteAdding", "GetConsumingEnumerable", "Take", "ToArray", "TryAdd", "TryTake"],
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        if self.is_map() {
            if let Some(v) = self.find(&Value::str(n)) {
                return Some(v);
            }
            if self.s.kind == Kind::Object {
                return None;
            }
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(self.len() as i32),
            "isempty" => Value::Bool(self.len() == 0),
            "keys" if self.is_map() => Value::array(self.pairs().into_iter().map(|p| p.0).collect()),
            "values" if self.is_map() => Value::array(self.pairs().into_iter().map(|p| p.1).collect()),
            "syncroot" => Value::native(Root(self.s.id)),
            "issynchronized" => Value::Bool(self.s.sync),
            "isreadonly" | "isfixedsize" => Value::Bool(false),
            "isaddingcompleted" => Value::Bool(self.s.data.lock().unwrap().closed),
            "iscompleted" => Value::Bool(self.s.data.lock().unwrap().closed && self.len() == 0),
            "boundedcapacity" => Value::Int(-1),
            "capacity" => Value::Int(self.len().next_power_of_two().max(4) as i32),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if !self.is_map() || self.s.kind == Kind::Object && self.find(&Value::str(n)).is_none() {
            return None;
        }
        self.set_index(&Value::str(n), v)
    }
    fn index(&self, i: &Value) -> Option<Value> {
        if self.is_map() {
            return Some(self.find(i).unwrap_or(Value::Null));
        }
        let n = i.as_i64()?;
        let l = self.len() as i64;
        let k = if n < 0 { n + l } else { n };
        if k < 0 || k >= l {
            return Some(Value::Null);
        }
        let (ver, w) = {
            let d = self.s.data.lock().unwrap();
            let s = d.list.get(k as usize)?;
            (s.ver, s.val.clone())
        };
        Some(self.open(ver, &w))
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        if self.is_map() {
            return Some(helper(None, |sh| {
                let k = self.typed(sh, i, &self.s.key_ty)?;
                let v = self.typed(sh, v, &self.s.val_ty)?;
                self.put(sh, &k, &v);
                Ok(())
            }));
        }
        let n = i.as_i64()?;
        Some(helper(None, |sh| {
            let v = self.typed(sh, v, &self.s.val_ty)?;
            let s = self.slot(sh, &Value::Null, &v);
            let mut d = self.s.data.lock().unwrap();
            let l = d.list.len() as i64;
            let k = if n < 0 { n + l } else { n };
            match usize::try_from(k).ok().and_then(|k| d.list.get_mut(k)) {
                Some(x) => {
                    *x = s;
                    Ok(())
                }
                None => throw("System.ArgumentOutOfRangeException", "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null),
            }
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        (!self.is_map()).then(|| self.list())
    }
    fn entries(&self) -> Option<Vec<(Value, Value)>> {
        matches!(self.s.kind, Kind::Table | Kind::Dict).then(|| self.pairs())
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        if matches!(l.as_str(), "gettype" | "tostring" | "equals" | "gethashcode") || l.starts_with("get_") && l != "get_item" {
            return None;
        }
        match self.s.kind {
            Kind::Object => None,
            _ if self.is_map() => self.map_call(sh, &l, a),
            _ => self.list_call(sh, &l, a),
        }
    }
    fn to_str(&self) -> String {
        match self.s.kind {
            Kind::Object => format!("@{{{}}}", self.pairs().iter().map(|(k, v)| format!("{}={}", k.to_str(), v.to_str())).collect::<Vec<_>>().join("; ")),
            _ => self.s.types[0].to_string(),
        }
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Shared>().is_some_and(|x| x.s.id == self.s.id)
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let s = self.s.clone();
        Some(Box::new(move || wrap(s.clone())))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `SyncRoot`: only good for locking.
struct Root(u64);
impl NativeObj for Root {
    fn type_name(&self) -> Rc<str> {
        "System.Object".into()
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let n = self.0;
        Some(Box::new(move || Value::native(Root(n))))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- locks ------------------------------------------------------------------------------------

/// Owner and depth of every lock taken with `Monitor`.
struct Locks {
    held: Mutex<FxHashMap<u64, (ThreadId, u32)>>,
    free: Condvar,
}
fn locks() -> &'static Locks {
    static L: OnceLock<Locks> = OnceLock::new();
    L.get_or_init(|| Locks { held: Mutex::default(), free: Condvar::new() })
}

fn lock_id(v: &Value) -> u64 {
    if let Some(x) = v.as_native::<Shared>() {
        return x.s.id;
    }
    if let Some(x) = v.as_native::<Root>() {
        return x.0;
    }
    // Other objects never leave their thread.
    match v {
        Value::Native(n) => n.addr() as u64 | 1 << 63,
        Value::Obj(o) => Rc::as_ptr(o) as *const () as u64 | 1 << 63,
        Value::Hash(h) => Rc::as_ptr(h) as *const () as u64 | 1 << 63,
        Value::Array(a) => Rc::as_ptr(a) as *const () as u64 | 1 << 63,
        v => rsh_core::members::hash_code(v) as u64 | 1 << 62,
    }
}

fn enter(sh: &mut Shell, id: u64, limit: Option<Duration>) -> R<bool> {
    let me = std::thread::current().id();
    let start = Instant::now();
    loop {
        sh.check_interrupt()?;
        let mut h = locks().held.lock().unwrap();
        match h.get_mut(&id) {
            Some((t, n)) if *t == me => {
                *n += 1;
                return Ok(true);
            }
            None => {
                h.insert(id, (me, 1));
                return Ok(true);
            }
            _ => {}
        }
        let wait = match limit {
            Some(l) if start.elapsed() >= l => return Ok(false),
            Some(l) => (l - start.elapsed()).min(Duration::from_millis(50)),
            None => Duration::from_millis(50),
        };
        drop(locks().free.wait_timeout(h, wait));
    }
}

fn leave(id: u64) -> R<()> {
    let me = std::thread::current().id();
    let mut h = locks().held.lock().unwrap();
    match h.get_mut(&id) {
        Some((t, n)) if *t == me => {
            *n -= 1;
            if *n == 0 {
                h.remove(&id);
                locks().free.notify_all();
            }
            Ok(())
        }
        _ => {
            drop(h);
            throw("System.Threading.SynchronizationLockException", "Object synchronization method was called from an unsynchronized block of code.", "SynchronizationLockException", "NotSpecified", Value::Null)
        }
    }
}

// ---- events, semaphores and tokens ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Signal {
    Manual,
    Auto,
    Count,
    Countdown,
}

struct Gate {
    kind: Signal,
    n: Mutex<i64>,
    changed: Condvar,
}

/// Events, semaphores and countdowns.
pub struct GateObj {
    ty: &'static str,
    g: Arc<Gate>,
}

fn gate(ty: &'static str, kind: Signal, n: i64) -> Value {
    Value::native(GateObj { ty, g: Arc::new(Gate { kind, n: Mutex::new(n), changed: Condvar::new() }) })
}

impl GateObj {
    fn wait(&self, sh: &mut Shell, limit: Option<Duration>) -> R<bool> {
        let start = Instant::now();
        loop {
            sh.check_interrupt()?;
            let mut n = self.g.n.lock().unwrap();
            let open = if self.g.kind == Signal::Countdown { *n <= 0 } else { *n > 0 };
            if open {
                if matches!(self.g.kind, Signal::Auto | Signal::Count) {
                    *n -= 1;
                }
                return Ok(true);
            }
            let w = match limit {
                Some(l) if start.elapsed() >= l => return Ok(false),
                Some(l) => (l - start.elapsed()).min(Duration::from_millis(50)),
                None => Duration::from_millis(50),
            };
            drop(self.g.changed.wait_timeout(n, w));
        }
    }
}

/// Milliseconds or a time span; negative waits forever.
fn limit(v: Option<&Value>) -> Option<Duration> {
    match v {
        Some(Value::Span(t)) if *t >= 0 => Some(Duration::from_nanos(*t as u64 * 100)),
        Some(v) if v.is_number() => u64::try_from(v.as_i64()?).ok().map(Duration::from_millis),
        _ => None,
    }
}

impl NativeObj for GateObj {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = vec![self.ty.into()];
        if self.ty.ends_with("ResetEvent") {
            v.push("System.Threading.EventWaitHandle".into());
        }
        v.extend(["System.Threading.WaitHandle".into(), "System.Object".into()]);
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        match self.g.kind {
            Signal::Count => vec!["CurrentCount".into()],
            Signal::Countdown => vec!["CurrentCount".into(), "IsSet".into()],
            _ => vec!["IsSet".into()],
        }
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.g.kind {
            Signal::Count => &["Dispose", "Release", "Wait", "WaitOne"],
            Signal::Countdown => &["AddCount", "Dispose", "Signal", "Wait"],
            _ => &["Close", "Dispose", "Reset", "Set", "Wait", "WaitOne"],
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let x = *self.g.n.lock().unwrap();
        Some(match n.to_ascii_lowercase().as_str() {
            "isset" => Value::Bool(if self.g.kind == Signal::Countdown { x <= 0 } else { x > 0 }),
            "currentcount" => Value::Int(x as i32),
            "waithandle" | "asyncwaithandle" => Value::native(GateObj { ty: self.ty, g: self.g.clone() }),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let change = |d: i64| {
            let mut n = self.g.n.lock().unwrap();
            let old = *n;
            *n = match self.g.kind {
                Signal::Manual | Signal::Auto => d,
                _ => *n + d,
            };
            self.g.changed.notify_all();
            old
        };
        let amount = a.first().and_then(|v| v.as_i64()).unwrap_or(1);
        Some(match (n.to_ascii_lowercase().as_str(), self.g.kind) {
            ("wait" | "waitone", _) => self.wait(sh, limit(a.first())).map(Value::Bool),
            ("set", Signal::Manual | Signal::Auto) => {
                change(1);
                Ok(Value::Bool(true))
            }
            ("reset", Signal::Manual | Signal::Auto) => {
                change(0);
                Ok(Value::Bool(true))
            }
            ("release", Signal::Count) => Ok(Value::Int(change(amount) as i32)),
            ("signal", Signal::Countdown) => Ok(Value::Bool(change(-amount) - amount <= 0)),
            ("addcount", Signal::Countdown) => {
                change(amount);
                Ok(Value::Empty)
            }
            ("dispose" | "close", _) => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let (ty, g) = (self.ty, self.g.clone());
        Some(Box::new(move || Value::native(GateObj { ty, g: g.clone() })))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `CancellationTokenSource` and its token.
struct Cancel {
    source: bool,
    flag: Arc<(AtomicBool, Mutex<Option<Instant>>)>,
}
impl Cancel {
    fn on(&self) -> bool {
        self.flag.0.load(Ordering::Acquire) || self.flag.1.lock().unwrap().is_some_and(|t| Instant::now() >= t)
    }
}
impl NativeObj for Cancel {
    fn type_name(&self) -> Rc<str> {
        if self.source { "System.Threading.CancellationTokenSource" } else { "System.Threading.CancellationToken" }.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        if self.source { vec!["IsCancellationRequested".into(), "Token".into()] } else { vec!["IsCancellationRequested".into(), "CanBeCanceled".into()] }
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.source { &["Cancel", "CancelAfter", "Dispose"] } else { &["ThrowIfCancellationRequested"] }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "iscancellationrequested" => Value::Bool(self.on()),
            "canbecanceled" if !self.source => Value::Bool(true),
            "token" if self.source => Value::native(Cancel { source: false, flag: self.flag.clone() }),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "cancel" if self.source => {
                self.flag.0.store(true, Ordering::Release);
                Ok(Value::Empty)
            }
            "cancelafter" if self.source => {
                *self.flag.1.lock().unwrap() = limit(a.first()).map(|d| Instant::now() + d);
                Ok(Value::Empty)
            }
            "throwifcancellationrequested" if !self.source => {
                if self.on() {
                    return Some(throw("System.OperationCanceledException", "The operation was canceled.", "OperationCanceledException", "NotSpecified", Value::Null));
                }
                Ok(Value::Empty)
            }
            "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let (source, flag) = (self.source, self.flag.clone());
        Some(Box::new(move || Value::native(Cancel { source, flag: flag.clone() })))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `System.Threading.Mutex`, named ones being visible to other programs.
struct MutexObj {
    name: Option<String>,
    id: u64,
    #[cfg(windows)]
    handle: Arc<os::Handle>,
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

    /// A kernel mutex. The handle is only used through thread-safe calls.
    pub struct Handle(HANDLE);
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}
    impl Handle {
        pub fn new(name: &str) -> Option<(Handle, bool)> {
            let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let h = unsafe { CreateMutexW(std::ptr::null(), 0, w.as_ptr()) };
            let existed = std::io::Error::last_os_error().raw_os_error() == Some(183);
            (!h.is_null()).then_some((Handle(h), !existed))
        }
        /// `None` while another owner holds it.
        pub fn wait(&self, ms: u32) -> Option<()> {
            matches!(unsafe { WaitForSingleObject(self.0, ms) }, WAIT_OBJECT_0 | WAIT_ABANDONED).then_some(())
        }
        pub fn release(&self) -> bool {
            unsafe { ReleaseMutex(self.0) != 0 }
        }
    }
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
}

impl NativeObj for MutexObj {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.Mutex".into()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "ReleaseMutex", "WaitOne"]
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let not_owner = || throw("System.ApplicationException", "Object synchronization method was called from an unsynchronized block of code.", "ApplicationException", "NotSpecified", Value::Null);
        Some(match n.to_ascii_lowercase().as_str() {
            "waitone" => {
                let l = limit(a.first());
                #[cfg(windows)]
                if self.name.is_some() {
                    let start = Instant::now();
                    return Some((|| loop {
                        sh.check_interrupt()?;
                        let w = match l {
                            Some(l) => l.saturating_sub(start.elapsed()).min(Duration::from_millis(50)),
                            None => Duration::from_millis(50),
                        };
                        if self.handle.wait(w.as_millis() as u32).is_some() {
                            return Ok(Value::Bool(true));
                        }
                        if l.is_some_and(|l| start.elapsed() >= l) {
                            return Ok(Value::Bool(false));
                        }
                    })());
                }
                enter(sh, self.id, l).map(Value::Bool)
            }
            "releasemutex" => {
                #[cfg(windows)]
                if self.name.is_some() {
                    return Some(if self.handle.release() { Ok(Value::Empty) } else { not_owner() });
                }
                leave(self.id).map(|_| Value::Empty).or_else(|_| not_owner())
            }
            "close" | "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let (name, id) = (self.name.clone(), self.id);
        #[cfg(windows)]
        let h = self.handle.clone();
        Some(Box::new(move || {
            Value::native(MutexObj {
                name: name.clone(),
                id,
                #[cfg(windows)]
                handle: h.clone(),
            })
        }))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- constructors and static members ----------------------------------------------------------------------

fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let int = |i: usize| a.get(i).and_then(|v| v.as_i64()).unwrap_or(0);
    let on = |i: usize| a.get(i).is_some_and(|v| v.truthy()) as i64;
    if let Some(r) = ty.strip_prefix("System.Collections.Concurrent.") {
        let args: Vec<Ty> = match sh.resolve_type(ty) {
            Some(Ty::Generic(_, e)) => e.to_vec(),
            _ => vec![Ty::Object, Ty::Object],
        };
        let e0 = args.first().cloned().unwrap_or(Ty::Object);
        let e1 = args.get(1).cloned().unwrap_or(Ty::Object);
        let (kind, val) = match r.split('`').next()? {
            "ConcurrentDictionary" => (Kind::Dict, e1),
            "ConcurrentBag" => (Kind::Bag, e0.clone()),
            "ConcurrentQueue" => (Kind::Queue, e0.clone()),
            "ConcurrentStack" => (Kind::Stack, e0.clone()),
            "BlockingCollection" => (Kind::Blocking, e0.clone()),
            _ => return None,
        };
        // A comparer that ignores case makes the keys do so as well.
        let ci = a.iter().any(|v| &*v.type_name() == "System.StringComparer" && v.to_string_lossy().contains("IgnoreCase"));
        let o = Shared { s: Arc::new(store(kind, &[ty, "System.Object"], ci, &e0, &val, false)), seen: RefCell::default() };
        for v in a {
            match v {
                Value::Hash(h) if kind == Kind::Dict => h.entries().iter().for_each(|(k, x)| o.put(sh, k, x)),
                Value::Array(_) if kind != Kind::Dict => v.to_vec().iter().for_each(|x| o.push(sh, x)),
                _ => {}
            }
        }
        return Some(Ok(wrap(o.s)));
    }
    Some(Ok(match ty.strip_prefix("System.Threading.")? {
        "ManualResetEvent" => gate("System.Threading.ManualResetEvent", Signal::Manual, on(0)),
        "ManualResetEventSlim" => gate("System.Threading.ManualResetEventSlim", Signal::Manual, on(0)),
        "AutoResetEvent" => gate("System.Threading.AutoResetEvent", Signal::Auto, on(0)),
        "EventWaitHandle" => gate("System.Threading.EventWaitHandle", if a.get(1).is_some_and(|m| m.to_string_lossy().contains("Manual")) { Signal::Manual } else { Signal::Auto }, on(0)),
        "Semaphore" => gate("System.Threading.Semaphore", Signal::Count, int(0)),
        "SemaphoreSlim" => gate("System.Threading.SemaphoreSlim", Signal::Count, int(0)),
        "CountdownEvent" => gate("System.Threading.CountdownEvent", Signal::Countdown, int(0)),
        "CancellationTokenSource" => {
            let t = limit(a.first()).map(|d| Instant::now() + d);
            Value::native(Cancel { source: true, flag: Arc::new((AtomicBool::new(false), Mutex::new(t))) })
        }
        "CancellationToken" => Value::native(Cancel { source: false, flag: Arc::new((AtomicBool::new(on(0) == 1), Mutex::new(None))) }),
        "Mutex" => {
            let name = a.get(1).filter(|v| !v.is_null()).map(|v| v.to_string_lossy()).filter(|n| !n.is_empty());
            let key = name.clone().unwrap_or_default();
            #[cfg(windows)]
            let (handle, new) = if name.is_some() {
                match os::Handle::new(&key) {
                    Some((h, n)) => (h, n),
                    None => return Some(throw("System.UnauthorizedAccessException", format!("Access to the path '{key}' is denied."), "UnauthorizedAccessException", "NotSpecified", Value::Null)),
                }
            } else {
                match os::Handle::new(&format!("Local\\rustyshell-{}-{}", std::process::id(), next_id())) {
                    Some((h, _)) => (h, true),
                    None => return None,
                }
            };
            #[cfg(not(windows))]
            let new = true;
            let id = if key.is_empty() { next_id() } else { rsh_core::members::hash_code(&Value::str(&key)) as u32 as u64 | 1 << 61 };
            let m = MutexObj {
                name,
                id,
                #[cfg(windows)]
                handle: Arc::new(handle),
            };
            set_ref(a.get(2), Value::Bool(new));
            if on(0) == 1 && new {
                if let Some(Err(e)) = m.call(sh, &Value::Null, "WaitOne", &[]) {
                    return Some(Err(e));
                }
            }
            Value::native(m)
        }
        _ => return None,
    }))
}

fn statics(sh: &mut Shell, ty: &str, n: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let l = n.to_ascii_lowercase();
    match (ty, l.as_str(), a) {
        ("System.Collections.Hashtable", "synchronized", Some([v])) => Some(Ok(synchronized(sh, v))),
        ("System.Collections.ArrayList" | "System.Collections.Queue" | "System.Collections.SortedList" | "System.Collections.Stack", "synchronized", Some([v])) => Some(Ok(synchronized(sh, v))),
        ("System.Threading.Monitor", _, Some(a)) => {
            let id = lock_id(a.first()?);
            Some(match (l.as_str(), a.len()) {
                ("enter", 1 | 2) => enter(sh, id, None).map(|ok| {
                    set_ref(a.get(1), Value::Bool(ok));
                    Value::Empty
                }),
                ("tryenter", 1..=3) => {
                    let t = a.get(1).filter(|v| v.as_native::<PsRef>().is_none());
                    enter(sh, id, if a.len() == 1 { Some(Duration::ZERO) } else { limit(t) }).map(|ok| {
                        set_ref(a.last(), Value::Bool(ok));
                        Value::Bool(ok)
                    })
                }
                ("exit", 1) => leave(id).map(|_| Value::Empty),
                ("isentered", 1) => Ok(Value::Bool(locks().held.lock().unwrap().get(&id).is_some_and(|x| x.0 == std::thread::current().id()))),
                ("pulse" | "pulseall", 1) => {
                    locks().free.notify_all();
                    Ok(Value::Empty)
                }
                _ => return None,
            })
        }
        ("System.Threading.Interlocked", _, Some(a)) => {
            let r = a.first()?.as_native::<PsRef>()?;
            let old = r.read();
            let new = match (l.as_str(), a.len()) {
                ("increment", 1) => add_int(&old, 1),
                ("decrement", 1) => add_int(&old, -1),
                ("add", 2) => add_int(&old, a[1].as_i64()?),
                ("exchange", 2) => {
                    r.write(a[1].clone());
                    return Some(Ok(old));
                }
                ("compareexchange", 3) => {
                    if ops::equals(&old, &a[2], false) {
                        r.write(a[1].clone());
                    }
                    return Some(Ok(old));
                }
                _ => return None,
            };
            r.write(new.clone());
            Some(Ok(new))
        }
        ("System.Threading.CancellationToken", "none", None) => Some(Ok(Value::native(Cancel { source: false, flag: Arc::default() }))),
        ("System.Threading.WaitHandle", "waitall" | "waitany", Some(a)) => {
            let l2 = limit(a.get(1));
            let start = Instant::now();
            let items = a.first()?.to_vec();
            Some((|| {
                let mut done = vec![false; items.len()];
                loop {
                    for (i, x) in items.iter().enumerate() {
                        if !done[i] && sh.call_member(x, "WaitOne", &[Value::Int(0)])?.truthy() {
                            done[i] = true;
                            if l == "waitany" {
                                return Ok(Value::Int(i as i32));
                            }
                        }
                    }
                    if l == "waitall" && done.iter().all(|d| *d) {
                        return Ok(Value::Bool(true));
                    }
                    if l2.is_some_and(|x| start.elapsed() >= x) {
                        return Ok(if l == "waitall" { Value::Bool(false) } else { Value::Int(258) });
                    }
                    sh.sleep(5)?;
                }
            })())
        }
        _ => None,
    }
}

/// A synchronized wrapper. The contents move into the shared form.
fn synchronized(sh: &mut Shell, v: &Value) -> Value {
    match v {
        Value::Hash(h) => {
            let o = Shared { s: Arc::new(store(Kind::Table, &["System.Collections.Hashtable+SyncHashtable", "System.Collections.Hashtable", "System.Object"], h.ci, &Ty::Object, &Ty::Object, true)), seen: RefCell::default() };
            for (k, x) in h.entries() {
                o.put(sh, &k, &x);
            }
            wrap(o.s)
        }
        v => {
            let t = v.type_name();
            let kind = if t.ends_with("Queue") {
                Kind::Queue
            } else if t.ends_with("Stack") {
                Kind::Stack
            } else {
                Kind::List
            };
            let name = match kind {
                Kind::List => "System.Collections.ArrayList+SyncArrayList",
                Kind::Queue => "System.Collections.Queue+SynchronizedQueue",
                _ => "System.Collections.Stack+SyncStack",
            };
            let o = Shared { s: Arc::new(store(kind, &[name, &t, "System.Object"], true, &Ty::Object, &Ty::Object, true)), seen: RefCell::default() };
            let mut l = v.to_vec();
            if kind == Kind::Stack {
                l.reverse();
            }
            for x in &l {
                o.push(sh, x);
            }
            wrap(o.s)
        }
    }
}
