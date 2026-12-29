//! The dynamic object model. A `Value` is 24 bytes; scalars live inline and
//! everything else is reference counted, so passing objects down a pipeline
//! never copies their contents.

use crate::datetime::DateTime;
use crate::error::ErrorRecord;
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::types::{ClassDef, EnumDef, Ty};
use indexmap::{Equivalent, IndexMap};
use num_bigint::BigInt;
use rust_decimal::Decimal;
use rustc_hash::FxBuildHasher;
use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// Non-local control flow, carried in the error position of `Result`.
#[derive(Clone)]
pub enum Flow {
    Break(Option<Rc<str>>),
    Continue(Option<Rc<str>>),
    Return,
    Exit(i32),
    Throw(Rc<ErrorRecord>),
    /// Unwinds to the pipeline with this id (`Select-Object -First`).
    StopPipeline(u64),
    /// Ctrl+C
    Interrupt,
}

pub type R<T> = Result<T, Flow>;

#[derive(Clone, Default)]
pub enum Value {
    #[default]
    Null,
    /// The result of a pipeline that produced nothing. Behaves like `$null`
    /// in expressions but enumerates to zero objects.
    Empty,
    Bool(bool),
    Char(char),
    Byte(u8),
    SByte(i8),
    Short(i16),
    UShort(u16),
    Int(i32),
    UInt(u32),
    Long(i64),
    ULong(u64),
    Single(f32),
    Double(f64),
    Decimal(Decimal),
    Big(Rc<BigInt>),
    Str(Rc<str>),
    Date(DateTime),
    /// 100 ns ticks
    Span(i64),
    Guid([u8; 16]),
    Enum(Rc<EnumDef>, i64),
    Type(Rc<Ty>),
    Array(Rc<PsArray>),
    Hash(Rc<PsHash>),
    Block(Rc<ScriptBlock>),
    Obj(Rc<PsObject>),
    Native(NativeRef),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArrKind {
    /// Fixed size `T[]`
    Array,
    ArrayList,
    /// `List<T>`, `Collection<T>`
    List,
}

pub struct PsArray {
    pub kind: ArrKind,
    pub elem: Ty,
    pub items: RefCell<Vec<Value>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HashKind {
    Hashtable,
    Ordered,
    Dictionary,
    SortedDictionary,
    /// A hashtable that keeps the order of insertion, as made from JSON.
    OrderedTable,
}

pub struct PsHash {
    pub kind: HashKind,
    pub ci: bool,
    /// Key and value types of a generic dictionary.
    pub kv: Option<Box<(Ty, Ty)>>,
    pub map: RefCell<IndexMap<HKey, Value, FxBuildHasher>>,
}

/// Dictionary key: strings compare case-insensitively when `ci` is set.
#[derive(Clone)]
pub struct HKey {
    pub v: Value,
    pub ci: bool,
}

pub struct StrKey<'a>(pub &'a str, pub bool);

fn hash_str<H: Hasher>(s: &str, ci: bool, h: &mut H) {
    if ci {
        if s.is_ascii() {
            // Eight bytes at a time; OR 0x20 folds letters. The fold also merges a
            // few punctuation pairs, which only costs an extra equality check.
            let mut chunks = s.as_bytes().chunks_exact(8);
            for c in &mut chunks {
                h.write_u64(u64::from_le_bytes(c.try_into().unwrap()) | 0x2020202020202020);
            }
            let mut last = 0u64;
            for &b in chunks.remainder() {
                last = (last << 8) | (b | 0x20) as u64;
            }
            h.write_u64(last);
        } else {
            for c in s.chars() {
                h.write_u32(fold(c) as u32);
            }
        }
    } else {
        h.write(s.as_bytes());
    }
}

#[inline]
pub fn fold(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

pub fn eq_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.chars().map(fold).eq(b.chars().map(fold))
    }
}

impl Hash for HKey {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match &self.v {
            Value::Str(s) => hash_str(s, self.ci, h),
            Value::Int(i) => h.write_i64(*i as i64),
            Value::Long(i) => h.write_i64(!*i),
            Value::Char(c) => h.write_u32(*c as u32),
            Value::Bool(b) => h.write_u8(*b as u8),
            Value::Byte(b) => h.write_u16(*b as u16 + 7),
            Value::Double(d) => h.write_u64(d.to_bits()),
            Value::Guid(g) => h.write(g),
            Value::Date(d) => h.write_i64(d.ticks),
            Value::Span(t) => h.write_i64(*t),
            Value::Enum(_, v) => h.write_i64(*v),
            Value::Array(a) => h.write_usize(Rc::as_ptr(a) as usize),
            Value::Hash(a) => h.write_usize(Rc::as_ptr(a) as usize),
            Value::Obj(a) => h.write_usize(Rc::as_ptr(a) as usize),
            Value::Native(n) => match n.hash_code() {
                Some(c) => h.write_u64(c),
                None => h.write_usize(n.addr()),
            },
            Value::Null | Value::Empty => h.write_u8(255),
            v => hash_str(&v.to_str(), false, h),
        }
    }
}

impl PartialEq for HKey {
    fn eq(&self, o: &HKey) -> bool {
        match (&self.v, &o.v) {
            (Value::Str(a), Value::Str(b)) => {
                if self.ci {
                    eq_ci(a, b)
                } else {
                    a == b
                }
            }
            (a, b) => a.same(b),
        }
    }
}
impl Eq for HKey {}

impl Hash for StrKey<'_> {
    fn hash<H: Hasher>(&self, h: &mut H) {
        hash_str(self.0, self.1, h)
    }
}
impl Equivalent<HKey> for StrKey<'_> {
    fn equivalent(&self, k: &HKey) -> bool {
        match &k.v {
            Value::Str(s) => {
                if self.1 {
                    eq_ci(s, self.0)
                } else {
                    &**s == self.0
                }
            }
            _ => false,
        }
    }
}

impl PsHash {
    pub fn new(kind: HashKind) -> Self {
        PsHash {
            kind,
            ci: !matches!(kind, HashKind::Dictionary | HashKind::SortedDictionary),
            kv: None,
            map: RefCell::new(IndexMap::with_hasher(FxBuildHasher)),
        }
    }
    pub fn table() -> Self {
        Self::new(HashKind::Hashtable)
    }
    pub fn ordered() -> Self {
        Self::new(HashKind::Ordered)
    }
    pub fn get_str(&self, k: &str) -> Option<Value> {
        self.map.borrow().get(&StrKey(k, self.ci)).cloned()
    }
    pub fn get(&self, k: &Value) -> Option<Value> {
        match k {
            Value::Str(s) => self.get_str(s),
            _ => self.map.borrow().get(&HKey { v: k.clone(), ci: self.ci }).cloned(),
        }
    }
    pub fn contains(&self, k: &Value) -> bool {
        match k {
            Value::Str(s) => self.map.borrow().contains_key(&StrKey(s, self.ci)),
            _ => self.map.borrow().contains_key(&HKey { v: k.clone(), ci: self.ci }),
        }
    }
    pub fn set(&self, k: Value, v: Value) {
        let mut m = self.map.borrow_mut();
        let n = m.len();
        m.insert(HKey { v: k, ci: self.ci }, v);
        if self.kind == HashKind::SortedDictionary && m.len() > n {
            m.sort_by(|a, _, b, _| crate::ops::compare_loose(&a.v, &b.v, false));
        }
    }
    pub fn set_str(&self, k: &str, v: Value) {
        self.set(Value::str(k), v)
    }
    pub fn remove(&self, k: &Value) -> Option<Value> {
        let key = HKey { v: k.clone(), ci: self.ci };
        let mut m = self.map.borrow_mut();
        match self.kind {
            // Dictionary order is unspecified, so removal can be O(1).
            HashKind::Hashtable | HashKind::Dictionary if m.len() > 64 => m.swap_remove(&key),
            _ => m.shift_remove(&key),
        }
    }
    pub fn len(&self) -> usize {
        self.map.borrow().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn entries(&self) -> Vec<(Value, Value)> {
        self.map.borrow().iter().map(|(k, v)| (k.v.clone(), v.clone())).collect()
    }
    pub fn keys(&self) -> Vec<Value> {
        self.map.borrow().keys().map(|k| k.v.clone()).collect()
    }
    pub fn values(&self) -> Vec<Value> {
        self.map.borrow().values().cloned().collect()
    }
}

/// How a member of an object is computed.
#[derive(Clone)]
pub enum Member {
    Note(Value),
    /// A property declared by a class or type rather than added as a note.
    Prop(Value),
    Script { get: Option<Rc<ScriptBlock>>, set: Option<Rc<ScriptBlock>> },
    Alias(Rc<str>),
    Method(Rc<ScriptBlock>),
    PropertySet(Rc<Vec<Rc<str>>>),
}

#[derive(Clone, Default)]
pub struct Members(pub Vec<(Rc<str>, Member)>);

impl Members {
    pub fn find(&self, name: &str) -> Option<usize> {
        // Interned names usually share the pointer or at least the case.
        self.0
            .iter()
            .position(|(n, _)| n.len() == name.len() && n.eq_ignore_ascii_case(name))
            .or_else(|| if name.is_ascii() { None } else { self.0.iter().position(|(n, _)| eq_ci(n, name)) })
    }
    pub fn get(&self, name: &str) -> Option<&Member> {
        self.find(name).map(|i| &self.0[i].1)
    }
    pub fn set(&mut self, name: Rc<str>, m: Member) {
        match self.find(&name) {
            Some(i) => self.0[i].1 = m,
            None => self.0.push((name, m)),
        }
    }
    pub fn remove(&mut self, name: &str) -> bool {
        match self.find(name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }
}

/// `[pscustomobject]`, class instances and records produced by cmdlets.
pub struct PsObject {
    /// Most specific type name first.
    pub types: RefCell<Rc<[Rc<str>]>>,
    pub members: RefCell<Members>,
    pub class: Option<Rc<ClassDef>>,
    /// The wrapped object when members were attached to a scalar or array,
    /// or the native base object of a class instance.
    pub base: RefCell<Value>,
}

thread_local! {
    static CUSTOM_TYPES: Rc<[Rc<str>]> = Rc::from(vec![
        Rc::<str>::from("System.Management.Automation.PSCustomObject"),
        Rc::<str>::from("System.Object"),
    ]);
}

impl PsObject {
    pub fn custom() -> Self {
        PsObject {
            types: RefCell::new(CUSTOM_TYPES.with(|t| t.clone())),
            members: Default::default(),
            class: None,
            base: RefCell::new(Value::Null),
        }
    }
    pub fn typed(ty: &str) -> Self {
        PsObject {
            types: RefCell::new(Rc::from(vec![Rc::<str>::from(ty), Rc::<str>::from("System.Object")])),
            ..Self::custom()
        }
    }
    /// A custom object without a text form of its own.
    pub fn is_plain(&self) -> bool {
        self.is_custom()
            && self.types.borrow().iter().any(|t| &**t == "System.Management.Automation.PSCustomObject" || t.starts_with("Selected."))
            && self.members.borrow().get("ToString").is_none()
    }
    pub fn is_custom(&self) -> bool {
        self.class.is_none() && matches!(*self.base.borrow(), Value::Null)
    }
    /// Whether the text form lists the members.
    pub fn lists_members(&self) -> bool {
        let t = self.types.borrow();
        t[0].starts_with("Selected.") || t[0].starts_with("Deserialized.") || t.iter().any(|t| &**t == "System.Management.Automation.PSCustomObject")
    }
    /// `@{a=1; b=2}`; `text` makes the text of the values.
    pub fn custom_text(&self, text: impl Fn(&Value) -> String) -> String {
        let mut s = String::from("@{");
        let mut first = true;
        for (k, v) in &self.members.borrow().0 {
            let t = match v {
                Member::Note(v) | Member::Prop(v) => match v {
                    Value::Array(_) => v.type_name().to_string(),
                    // Inner custom objects have no text of their own, which
                    // also ends cycles.
                    Value::Obj(o) if o.is_plain() => String::new(),
                    v => text(v),
                },
                Member::Alias(a) => a.to_string(),
                _ => continue,
            };
            if !first {
                s.push_str("; ");
            }
            first = false;
            s.push_str(k);
            s.push('=');
            s.push_str(&t);
        }
        if first {
            return String::new();
        }
        s.push('}');
        s
    }
    pub fn add(&self, name: &str, v: Value) {
        self.members.borrow_mut().0.push((Rc::from(name), Member::Note(v)));
    }
    pub fn set(&self, name: &str, v: Value) {
        self.members.borrow_mut().set(Rc::from(name), Member::Note(v));
    }
    pub fn note(&self, name: &str) -> Option<Value> {
        match self.members.borrow().get(name) {
            Some(Member::Note(v) | Member::Prop(v)) => Some(v.clone()),
            _ => None,
        }
    }
    pub fn add_type(&self, name: &str) {
        let old = self.types.borrow().clone();
        if old.first().is_some_and(|t| &**t == name) {
            return;
        }
        let mut v: Vec<Rc<str>> = vec![Rc::from(name)];
        v.extend(old.iter().cloned());
        *self.types.borrow_mut() = Rc::from(v);
    }
}

/// Builds an object from name/value pairs: `obj("My.Type", [("A", v), ...])`.
pub fn obj<const N: usize>(ty: &str, props: [(&str, Value); N]) -> Value {
    let o = if ty.is_empty() { PsObject::custom() } else { PsObject::typed(ty) };
    {
        let mut m = o.members.borrow_mut();
        m.0.reserve(N);
        for (k, v) in props {
            m.0.push((Rc::from(k), if ty.is_empty() || k == "ToString" { Member::Note(v) } else { Member::Prop(v) }));
        }
    }
    Value::Obj(Rc::new(o))
}

/// A host-implemented object with .NET-like members.
pub trait NativeObj: std::any::Any {
    fn type_name(&self) -> Rc<str>;
    /// Full type hierarchy, most specific first.
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), Rc::from("System.Object")]
    }
    /// Property names in display order.
    fn props(&self) -> Vec<Rc<str>> {
        Vec::new()
    }
    /// Properties shown by default and by Get-Member, when these are fewer
    /// than all `props`.
    fn shown(&self) -> Option<Vec<Rc<str>>> {
        None
    }
    /// Those of `props` that a command added as note properties.
    fn notes(&self) -> &'static [&'static str] {
        &[]
    }
    fn methods(&self) -> &'static [&'static str] {
        &[]
    }
    fn get(&self, _name: &str) -> Option<Value> {
        None
    }
    /// `None` when there is no such property.
    fn set(&self, _name: &str, _v: &Value) -> Option<R<()>> {
        None
    }
    /// `None` when there is no such method (or no such overload).
    fn call(&self, _sh: &mut Shell, _me: &Value, _name: &str, _args: &[Value]) -> Option<R<Value>> {
        None
    }
    fn index(&self, _i: &Value) -> Option<Value> {
        None
    }
    fn set_index(&self, _i: &Value, _v: &Value) -> Option<R<()>> {
        None
    }
    /// Element of an array with several dimensions (`$a[1, 2]`).
    fn index_many(&self, _i: &[Value]) -> Option<R<Value>> {
        None
    }
    fn set_index_many(&self, _i: &[Value], _v: &Value) -> Option<R<()>> {
        None
    }
    /// Belongs to another runtime (COM): failures of members reach the script
    /// unchanged, property getters (`get_<name>` in `call`) may fail, and
    /// collections are not expanded inside table cells.
    fn foreign(&self) -> bool {
        false
    }
    /// Names, member types and definitions for `Get-Member`.
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        None
    }
    /// `Some` when the object unrolls in a pipeline.
    fn enumerate(&self) -> Option<Vec<Value>> {
        None
    }
    /// Keys and values of an object that shows itself like a hashtable.
    fn entries(&self) -> Option<Vec<(Value, Value)>> {
        None
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    /// Text in table and list cells, when it differs from `to_str`.
    fn cell_text(&self) -> Option<String> {
        None
    }
    fn equals(&self, _o: &dyn NativeObj) -> bool {
        false
    }
    fn hash_code(&self) -> Option<u64> {
        None
    }
    fn compare(&self, _o: &dyn NativeObj) -> Option<std::cmp::Ordering> {
        None
    }
    /// Recreates the object on another thread. Without it, jobs receive a
    /// copy of the properties.
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        None
    }
    fn as_any(&self) -> &dyn std::any::Any;
}

pub struct NativeCell<T: ?Sized> {
    /// Members attached with Add-Member.
    pub extra: RefCell<Option<Box<Members>>>,
    /// Extra type names inserted in front of the native ones.
    pub tags: RefCell<Vec<Rc<str>>>,
    pub obj: T,
}

#[derive(Clone)]
pub struct NativeRef(pub Rc<NativeCell<dyn NativeObj>>);

impl NativeRef {
    pub fn new<T: NativeObj + 'static>(obj: T) -> Self {
        NativeRef(Rc::new(NativeCell { extra: RefCell::new(None), tags: RefCell::default(), obj }))
    }
    pub fn addr(&self) -> usize {
        Rc::as_ptr(&self.0) as *const () as usize
    }
    pub fn downcast<T: 'static>(&self) -> Option<&T> {
        self.0.obj.as_any().downcast_ref::<T>()
    }
    pub fn extra(&self, name: &str) -> Option<Member> {
        self.0.extra.borrow().as_ref().and_then(|m| m.get(name).cloned())
    }
    pub fn set_extra(&self, name: &str, m: Member) {
        self.0.extra.borrow_mut().get_or_insert_with(Default::default).set(Rc::from(name), m);
    }
    pub fn all_type_names(&self) -> Vec<Rc<str>> {
        let mut t = self.0.tags.borrow().clone();
        t.extend(self.0.obj.type_names());
        t
    }
}

impl std::ops::Deref for NativeRef {
    type Target = dyn NativeObj;
    fn deref(&self) -> &Self::Target {
        &self.0.obj
    }
}

impl PsArray {
    pub fn new(items: Vec<Value>) -> Self {
        PsArray { kind: ArrKind::Array, elem: Ty::Object, items: RefCell::new(items) }
    }
}

impl Value {
    /// Entries of dictionary-like host objects.
    pub fn as_entries(&self) -> Option<Vec<(Value, Value)>> {
        match self {
            Value::Native(n) => n.entries(),
            _ => None,
        }
    }
    #[inline]
    pub fn str(s: impl AsRef<str>) -> Value {
        Value::Str(Rc::from(s.as_ref()))
    }
    pub fn string(s: String) -> Value {
        Value::Str(Rc::from(s))
    }
    pub fn opt_str(s: Option<impl AsRef<str>>) -> Value {
        s.map_or(Value::Null, Value::str)
    }
    pub fn array(v: Vec<Value>) -> Value {
        Value::Array(Rc::new(PsArray::new(v)))
    }
    pub fn typed_array(elem: Ty, v: Vec<Value>) -> Value {
        Value::Array(Rc::new(PsArray { kind: ArrKind::Array, elem, items: RefCell::new(v) }))
    }
    pub fn strings<S: AsRef<str>>(v: impl IntoIterator<Item = S>) -> Value {
        Value::typed_array(Ty::String, v.into_iter().map(Value::str).collect())
    }
    pub fn bytes(v: &[u8]) -> Value {
        Value::typed_array(Ty::Byte, v.iter().map(|b| Value::Byte(*b)).collect())
    }
    pub fn list(kind: ArrKind, elem: Ty, v: Vec<Value>) -> Value {
        Value::Array(Rc::new(PsArray { kind, elem, items: RefCell::new(v) }))
    }
    pub fn hash(h: PsHash) -> Value {
        Value::Hash(Rc::new(h))
    }
    pub fn native<T: NativeObj + 'static>(o: T) -> Value {
        Value::Native(NativeRef::new(o))
    }
    /// Smallest of Int/Long that fits, the way integer literals are typed.
    pub fn int(i: i64) -> Value {
        match i32::try_from(i) {
            Ok(i) => Value::Int(i),
            Err(_) => Value::Long(i),
        }
    }
    /// Wraps pipeline output: nothing, the single object, or an array.
    pub fn from_output(mut v: Vec<Value>) -> Value {
        match v.len() {
            0 => Value::Empty,
            1 => v.pop().unwrap(),
            _ => Value::array(v),
        }
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null | Value::Empty)
    }
    pub fn as_native<T: 'static>(&self) -> Option<&T> {
        match self {
            Value::Native(n) => n.downcast::<T>(),
            _ => None,
        }
    }
    /// Unwraps an object that only exists to carry extra members.
    pub fn unwrap_base(&self) -> Value {
        if let Value::Obj(o) = self {
            if o.class.is_none() {
                let b = o.base.borrow();
                if !matches!(*b, Value::Null) {
                    return b.clone();
                }
            }
        }
        self.clone()
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Null | Value::Empty => false,
            Value::Bool(b) => *b,
            Value::Char(c) => *c != '\0',
            Value::Byte(n) => *n != 0,
            Value::SByte(n) => *n != 0,
            Value::Short(n) => *n != 0,
            Value::UShort(n) => *n != 0,
            Value::Int(n) => *n != 0,
            Value::UInt(n) => *n != 0,
            Value::Long(n) => *n != 0,
            Value::ULong(n) => *n != 0,
            Value::Single(n) => *n != 0.0,
            Value::Double(n) => *n != 0.0,
            Value::Decimal(n) => !n.is_zero(),
            Value::Big(n) => n.sign() != num_bigint::Sign::NoSign,
            Value::Str(s) => !s.is_empty(),
            Value::Enum(_, v) => *v != 0,
            Value::Array(a) => {
                let v = a.items.borrow();
                match v.len() {
                    0 => false,
                    1 => match &v[0] {
                        // A nested list counts by its length, not its content.
                        Value::Array(i) => i.items.borrow().len() > 0,
                        x => x.truthy(),
                    },
                    _ => true,
                }
            }
            Value::Obj(o) if o.class.is_none() && !o.base.borrow().is_null() => o.base.borrow().truthy(),
            Value::Native(n) => match n.downcast::<crate::script::SwitchParam>() {
                Some(s) => s.0,
                None => true,
            },
            _ => true,
        }
    }

    /// Reference or value identity, without conversions. Used for keys.
    pub fn same(&self, o: &Value) -> bool {
        use Value::*;
        match (self, o) {
            (Null | Empty, Null | Empty) => true,
            (Bool(a), Bool(b)) => a == b,
            (Char(a), Char(b)) => a == b,
            (Byte(a), Byte(b)) => a == b,
            (SByte(a), SByte(b)) => a == b,
            (Short(a), Short(b)) => a == b,
            (UShort(a), UShort(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            (UInt(a), UInt(b)) => a == b,
            (Long(a), Long(b)) => a == b,
            (ULong(a), ULong(b)) => a == b,
            (Single(a), Single(b)) => a == b,
            (Double(a), Double(b)) => a == b || (a.is_nan() && b.is_nan()),
            (Decimal(a), Decimal(b)) => a == b,
            (Big(a), Big(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (Date(a), Date(b)) => a.ticks == b.ticks,
            (Span(a), Span(b)) => a == b,
            (Guid(a), Guid(b)) => a == b,
            (Enum(d, a), Enum(e, b)) => a == b && d.name == e.name,
            (Type(a), Type(b)) => a == b,
            (Array(a), Array(b)) => Rc::ptr_eq(a, b),
            (Hash(a), Hash(b)) => Rc::ptr_eq(a, b),
            (Block(a), Block(b)) => Rc::ptr_eq(a, b),
            (Obj(a), Obj(b)) => {
                Rc::ptr_eq(a, b) || (a.class.is_none() && !a.base.borrow().is_null() && a.base.borrow().same(&b.base.borrow()))
            }
            (Native(a), Native(b)) => a.addr() == b.addr() || a.equals(&**b),
            _ => false,
        }
    }

    /// Culture-invariant string conversion, as used by `"$x"` and `[string]`.
    /// Class instances that override ToString() go through `Shell::to_str`.
    pub fn to_str(&self) -> Rc<str> {
        match self {
            Value::Str(s) => s.clone(),
            Value::Null | Value::Empty => Rc::from(""),
            v => Rc::from(v.to_string_lossy()),
        }
    }

    /// Converted by the shell instead of through `ToString()`: types get the
    /// names that scripts use.
    pub fn to_ps_str(&self) -> Rc<str> {
        match self {
            Value::Type(t) => t.display_name().into(),
            v => v.to_str(),
        }
    }

    pub fn to_string_lossy(&self) -> String {
        match self {
            Value::Null | Value::Empty => String::new(),
            Value::Bool(b) => if *b { "True" } else { "False" }.into(),
            Value::Char(c) => c.to_string(),
            Value::Byte(n) => n.to_string(),
            Value::SByte(n) => n.to_string(),
            Value::Short(n) => n.to_string(),
            Value::UShort(n) => n.to_string(),
            Value::Int(n) => n.to_string(),
            Value::UInt(n) => n.to_string(),
            Value::Long(n) => n.to_string(),
            Value::ULong(n) => n.to_string(),
            Value::Single(n) => crate::num::show_single(*n),
            Value::Double(n) => crate::num::show_double(*n),
            Value::Decimal(n) => n.to_string(),
            Value::Big(n) => n.to_string(),
            Value::Str(s) => s.to_string(),
            Value::Date(d) => crate::datetime::format(d, "MM/dd/yyyy HH:mm:ss", &crate::culture::invariant()),
            Value::Span(t) => crate::datetime::format_span(*t, "c"),
            Value::Guid(g) => crate::num::fmt_guid(g),
            Value::Enum(d, v) => d.to_name(*v),
            Value::Type(t) => t.full_name(),
            Value::Array(a) => {
                let v = a.items.borrow();
                let mut s = String::new();
                for (i, x) in v.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    match x {
                        Value::Array(_) => s.push_str(&x.type_name()),
                        Value::Obj(o) if o.is_plain() => {}
                        x => s.push_str(&x.to_str()),
                    }
                }
                s
            }
            Value::Hash(h) => match h.kind {
                HashKind::Hashtable => "System.Collections.Hashtable".into(),
                HashKind::Ordered => "System.Collections.Specialized.OrderedDictionary".into(),
                HashKind::OrderedTable => "System.Management.Automation.OrderedHashtable".into(),
                _ => self.type_name().to_string(),
            },
            Value::Block(b) => match &b.delegate {
                Some(t) => t.full_name(),
                None => b.text().to_string(),
            },
            Value::Obj(o) => {
                if let Some(c) = &o.class {
                    let b = o.base.borrow();
                    return if b.is_null() { c.name.to_string() } else { b.to_string_lossy() };
                }
                if !o.base.borrow().is_null() {
                    return o.base.borrow().to_string_lossy();
                }
                // Records can carry their own text form.
                if let Some(Member::Note(t) | Member::Prop(t)) = o.members.borrow().get("ToString") {
                    return t.to_string_lossy();
                }
                if !o.lists_members() {
                    return o.types.borrow()[0].to_string();
                }
                o.custom_text(Value::to_string_lossy)
            }
            Value::Native(n) => n.to_str(),
        }
    }

    /// Full .NET-style type name.
    pub fn type_name(&self) -> Rc<str> {
        let s = match self {
            Value::Null | Value::Empty => "",
            Value::Bool(_) => "System.Boolean",
            Value::Char(_) => "System.Char",
            Value::Byte(_) => "System.Byte",
            Value::SByte(_) => "System.SByte",
            Value::Short(_) => "System.Int16",
            Value::UShort(_) => "System.UInt16",
            Value::Int(_) => "System.Int32",
            Value::UInt(_) => "System.UInt32",
            Value::Long(_) => "System.Int64",
            Value::ULong(_) => "System.UInt64",
            Value::Single(_) => "System.Single",
            Value::Double(_) => "System.Double",
            Value::Decimal(_) => "System.Decimal",
            Value::Big(_) => "System.Numerics.BigInteger",
            Value::Str(_) => "System.String",
            Value::Date(_) => "System.DateTime",
            Value::Span(_) => "System.TimeSpan",
            Value::Guid(_) => "System.Guid",
            Value::Type(_) => "System.RuntimeType",
            Value::Block(b) => match &b.delegate {
                Some(t) => return t.full_name().into(),
                None => "System.Management.Automation.ScriptBlock",
            },
            Value::Enum(d, _) => return d.name.clone(),
            Value::Array(_) | Value::Hash(_) => return Rc::from(self.ty().full_name()),
            Value::Obj(o) => {
                if o.class.is_none() && !o.base.borrow().is_null() {
                    return o.base.borrow().type_name();
                }
                let t = o.types.borrow()[0].clone();
                // Snapshots of objects are property bags.
                return if t.starts_with("Deserialized.") { "System.Management.Automation.PSCustomObject".into() } else { t };
            }
            Value::Native(n) => return n.type_name(),
        };
        Rc::from(s)
    }

    pub fn ty(&self) -> Ty {
        match self {
            Value::Null | Value::Empty => Ty::Object,
            Value::Bool(_) => Ty::Bool,
            Value::Char(_) => Ty::Char,
            Value::Byte(_) => Ty::Byte,
            Value::SByte(_) => Ty::SByte,
            Value::Short(_) => Ty::Short,
            Value::UShort(_) => Ty::UShort,
            Value::Int(_) => Ty::Int,
            Value::UInt(_) => Ty::UInt,
            Value::Long(_) => Ty::Long,
            Value::ULong(_) => Ty::ULong,
            Value::Single(_) => Ty::Single,
            Value::Double(_) => Ty::Double,
            Value::Decimal(_) => Ty::Decimal,
            Value::Big(_) => Ty::BigInt,
            Value::Str(_) => Ty::String,
            Value::Date(_) => Ty::DateTime,
            Value::Span(_) => Ty::TimeSpan,
            Value::Guid(_) => Ty::Guid,
            Value::Enum(d, _) => Ty::Enum(d.clone()),
            Value::Type(_) => Ty::Type,
            Value::Array(a) => match a.kind {
                ArrKind::Array => Ty::Array(Rc::new(a.elem.clone())),
                ArrKind::ArrayList => Ty::ArrayList,
                ArrKind::List => Ty::List(Rc::new(a.elem.clone())),
            },
            Value::Hash(h) => match (h.kind, &h.kv) {
                (HashKind::Hashtable, _) => Ty::Hashtable,
                (HashKind::Ordered, _) => Ty::Ordered,
                (HashKind::OrderedTable, _) => Ty::Named(Rc::from("System.Management.Automation.OrderedHashtable")),
                (HashKind::Dictionary, Some(kv)) => Ty::Dictionary(Rc::new((**kv).clone())),
                (HashKind::Dictionary, None) => Ty::Dictionary(Rc::new((Ty::Object, Ty::Object))),
                (HashKind::SortedDictionary, _) => Ty::Named(Rc::from("System.Collections.Generic.SortedDictionary")),
            },
            Value::Block(b) => b.delegate.as_ref().map_or(Ty::ScriptBlock, |t| (**t).clone()),
            Value::Obj(o) => match &o.class {
                Some(c) => Ty::Class(c.clone()),
                None if !o.base.borrow().is_null() => o.base.borrow().ty(),
                None if &*o.types.borrow()[0] == "System.Management.Automation.PSCustomObject" || o.types.borrow()[0].starts_with("Deserialized.") => Ty::PSObject,
                None => Ty::Named(o.types.borrow()[0].clone()),
            },
            Value::Native(n) => Ty::Named(n.type_name()),
        }
    }

    /// `PSTypeNames`: the type hierarchy used to pick views and type data.
    pub fn type_names(&self) -> Vec<Rc<str>> {
        match self {
            Value::Obj(o) => {
                if o.class.is_none() && !o.base.borrow().is_null() {
                    if o.types.borrow().first().is_some_and(|t| t.starts_with("Deserialized.")) {
                        return o.types.borrow().to_vec();
                    }
                    let mut own: Vec<Rc<str>> = o.types.borrow().iter().filter(|t| !t.starts_with("System.Management.Automation.PSCustomObject") && &***t != "System.Object").cloned().collect();
                    own.extend(o.base.borrow().type_names());
                    return own;
                }
                o.types.borrow().to_vec()
            }
            Value::Native(n) => n.all_type_names(),
            Value::Null | Value::Empty => vec![],
            Value::Array(a) if a.kind == ArrKind::Array => vec![self.type_name(), Rc::from("System.Array"), Rc::from("System.Object")],
            Value::Enum(..) => vec![self.type_name(), Rc::from("System.Enum"), Rc::from("System.ValueType"), Rc::from("System.Object")],
            Value::Block(b) if b.delegate.is_some() => vec![self.type_name(), "System.MulticastDelegate".into(), "System.Delegate".into(), "System.Object".into()],
            Value::Str(_) | Value::Array(_) | Value::Hash(_) | Value::Block(_) => vec![self.type_name(), Rc::from("System.Object")],
            _ => vec![self.type_name(), Rc::from("System.ValueType"), Rc::from("System.Object")],
        }
    }

    pub fn is_number(&self) -> bool {
        use Value::*;
        matches!(self, Byte(_) | SByte(_) | Short(_) | UShort(_) | Int(_) | UInt(_) | Long(_) | ULong(_) | Single(_) | Double(_) | Decimal(_) | Big(_))
    }
    pub fn is_integer(&self) -> bool {
        use Value::*;
        matches!(self, Byte(_) | SByte(_) | Short(_) | UShort(_) | Int(_) | UInt(_) | Long(_) | ULong(_))
    }
    /// Lossless widening of the integer types.
    pub fn as_i64(&self) -> Option<i64> {
        Some(match self {
            Value::Byte(n) => *n as i64,
            Value::SByte(n) => *n as i64,
            Value::Short(n) => *n as i64,
            Value::UShort(n) => *n as i64,
            Value::Int(n) => *n as i64,
            Value::UInt(n) => *n as i64,
            Value::Long(n) => *n,
            Value::ULong(n) => i64::try_from(*n).ok()?,
            Value::Enum(_, v) => *v,
            Value::Char(c) => *c as i64,
            Value::Bool(b) => *b as i64,
            _ => return None,
        })
    }

    /// Elements when the value unrolls in a pipeline; `None` for scalars.
    /// Strings and dictionaries are scalars.
    pub fn enumerate(&self) -> Option<Vec<Value>> {
        match self {
            Value::Array(a) => Some(a.items.borrow().clone()),
            Value::Empty => Some(vec![]),
            Value::Native(n) => n.enumerate(),
            Value::Obj(o) => {
                let b = o.base.borrow();
                if b.is_null() {
                    None
                } else {
                    b.enumerate()
                }
            }
            _ => None,
        }
    }
    /// Elements of a collection, or the value itself; `$null` gives nothing.
    pub fn to_vec(&self) -> Vec<Value> {
        match self {
            Value::Null | Value::Empty => vec![],
            v => v.enumerate().unwrap_or_else(|| vec![v.clone()]),
        }
    }
}

/// Stable id generator for pipelines, jobs and similar.
pub fn next_id() -> u64 {
    thread_local!(static N: Cell<u64> = const { Cell::new(1) });
    N.with(|n| {
        n.set(n.get() + 1);
        n.get()
    })
}
