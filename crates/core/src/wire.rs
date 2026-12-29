//! Copies values between threads. Each session is single threaded, so jobs
//! and parallel blocks exchange detached copies.

use crate::ast::{Source, Span};
use crate::error::{ErrorRecord, Exception, Position};
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::types::Ty;
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone)]
pub enum Wire {
    Null,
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
    Decimal(rust_decimal::Decimal),
    Big(Box<num_bigint::BigInt>),
    Str(Box<str>),
    Date(crate::datetime::DateTime),
    Span(i64),
    Guid([u8; 16]),
    Enum(Box<str>, i64),
    Type(Box<str>),
    Array(ArrKind, Box<str>, Vec<Wire>),
    Hash(HashKind, bool, Vec<(Wire, Wire)>),
    Block(Box<str>),
    Obj { types: Vec<Box<str>>, members: Vec<(Box<str>, WMember)>, base: Box<Wire> },
    Error(Box<WError>),
    Exception(Box<WException>),
    /// Objects that can be rebuilt or shared.
    Make(Arc<dyn Fn() -> Value + Send + Sync>),
}

#[derive(Clone)]
pub enum WMember {
    Note(Wire),
    Prop(Wire),
    Script(Option<Box<str>>, Option<Box<str>>),
    Alias(Box<str>),
    Method(Box<str>),
    Set(Vec<Box<str>>),
}

#[derive(Clone)]
pub struct WException {
    ty: Box<str>,
    msg: Box<str>,
    inner: Option<Wire>,
    props: Vec<(Box<str>, Wire)>,
}

#[derive(Clone)]
pub struct WError {
    exception: Wire,
    id: Box<str>,
    category: Box<str>,
    activity: Box<str>,
    reason: Box<str>,
    target: Wire,
    details: Option<Box<str>>,
    command: Option<Box<str>>,
    pos: Option<(Box<str>, Option<Box<str>>, Span)>,
    stack: Box<str>,
    parse: bool,
    thrown: bool,
}

const DEPTH: u32 = 12;

fn b(s: &str) -> Box<str> {
    s.into()
}

impl Wire {
    pub fn pack(sh: &mut Shell, v: &Value) -> Wire {
        pack(sh, v, 0)
    }

    /// Rewrites objects as property snapshots, the way results of a process
    /// job arrive: type names get a prefix and methods are gone.
    pub fn deserialized(self) -> Wire {
        match self {
            Wire::Obj { types, members, base } => {
                let types = types.into_iter().map(|t| if t.starts_with("Deserialized.") { t } else { format!("Deserialized.{t}").into() }).collect();
                let members = members
                    .into_iter()
                    .filter_map(|(n, m)| match m {
                        WMember::Note(w) => Some((n, WMember::Note(w.deserialized()))),
                        WMember::Prop(w) => Some((n, WMember::Prop(w.deserialized()))),
                        WMember::Method(_) => None,
                        m => Some((n, m)),
                    })
                    .collect();
                Wire::Obj { types, members, base }
            }
            Wire::Array(k, t, v) => Wire::Array(k, t, v.into_iter().map(Wire::deserialized).collect()),
            Wire::Hash(k, ci, v) => Wire::Hash(k, ci, v.into_iter().map(|(a, b)| (a, b.deserialized())).collect()),
            w => w,
        }
    }

    pub fn unpack(&self, sh: &Shell) -> Value {
        match self {
            Wire::Null => Value::Null,
            Wire::Bool(x) => Value::Bool(*x),
            Wire::Char(x) => Value::Char(*x),
            Wire::Byte(x) => Value::Byte(*x),
            Wire::SByte(x) => Value::SByte(*x),
            Wire::Short(x) => Value::Short(*x),
            Wire::UShort(x) => Value::UShort(*x),
            Wire::Int(x) => Value::Int(*x),
            Wire::UInt(x) => Value::UInt(*x),
            Wire::Long(x) => Value::Long(*x),
            Wire::ULong(x) => Value::ULong(*x),
            Wire::Single(x) => Value::Single(*x),
            Wire::Double(x) => Value::Double(*x),
            Wire::Decimal(x) => Value::Decimal(*x),
            Wire::Big(x) => Value::Big(Rc::new((**x).clone())),
            Wire::Str(x) => Value::str(x),
            Wire::Date(x) => Value::Date(*x),
            Wire::Span(x) => Value::Span(*x),
            Wire::Guid(x) => Value::Guid(*x),
            Wire::Enum(t, n) => match crate::types::enum_def(t) {
                Some(d) => Value::Enum(d, *n),
                None => match sh.resolve_type(t) {
                    Some(Ty::Enum(d)) => Value::Enum(d, *n),
                    _ => Value::Long(*n),
                },
            },
            Wire::Type(t) => Value::Type(Rc::new(sh.resolve_type(t).unwrap_or_else(|| Ty::Named((**t).into())))),
            Wire::Array(k, t, items) => Value::list(*k, sh.resolve_type(t).unwrap_or(Ty::Object), items.iter().map(|x| x.unpack(sh)).collect()),
            Wire::Hash(k, ci, items) => {
                let mut h = PsHash::new(*k);
                h.ci = *ci;
                for (k, v) in items {
                    h.set(k.unpack(sh), v.unpack(sh));
                }
                Value::hash(h)
            }
            Wire::Block(t) => block(sh, t).map_or(Value::Null, Value::Block),
            Wire::Obj { types, members, base } => {
                let o = PsObject::custom();
                *o.types.borrow_mut() = types.iter().map(|t| Rc::from(&**t)).collect::<Vec<Rc<str>>>().into();
                for (n, m) in members {
                    let m = match m {
                        WMember::Note(v) => Member::Note(v.unpack(sh)),
                        WMember::Prop(v) => Member::Prop(v.unpack(sh)),
                        WMember::Script(g, s) => Member::Script { get: g.as_ref().and_then(|g| block(sh, g)), set: s.as_ref().and_then(|g| block(sh, g)) },
                        WMember::Alias(a) => Member::Alias((**a).into()),
                        WMember::Method(t) => match block(sh, t) {
                            Some(b) => Member::Method(b),
                            None => continue,
                        },
                        WMember::Set(p) => Member::PropertySet(Rc::new(p.iter().map(|x| Rc::from(&**x)).collect())),
                    };
                    o.members.borrow_mut().0.push((Rc::from(&**n), m));
                }
                *o.base.borrow_mut() = base.unpack(sh);
                Value::Obj(Rc::new(o))
            }
            Wire::Exception(e) => {
                let mut x = Exception::new(&e.ty, &e.msg);
                x.inner = e.inner.as_ref().map(|i| i.unpack(sh));
                x.props = e.props.iter().map(|(n, v)| (Rc::from(&**n), v.unpack(sh))).collect();
                Value::native(x)
            }
            Wire::Error(e) => Value::native(e.unpack(sh)),
            Wire::Make(f) => f(),
        }
    }
}

impl WError {
    pub fn pack(sh: &mut Shell, e: &ErrorRecord) -> WError {
        WError {
            exception: pack(sh, &e.exception, DEPTH - 2),
            id: b(&e.id),
            category: b(&e.category),
            activity: b(&e.activity.borrow()),
            reason: b(&e.reason),
            target: pack(sh, &e.target, DEPTH - 1),
            details: e.details.borrow().as_deref().map(b),
            command: e.command.borrow().as_deref().map(b),
            pos: e.pos.borrow().as_ref().map(|p| (b(&p.src.text), p.src.file.as_deref().map(b), p.span)),
            stack: b(&e.stack.borrow()),
            parse: e.parse,
            thrown: e.is(crate::error::THROWN),
        }
    }
    pub fn unpack(&self, sh: &Shell) -> ErrorRecord {
        let mut e = ErrorRecord::from_exception(self.exception.unpack(sh), &self.id, &self.category, self.target.unpack(sh));
        e.activity = RefCell::new((*self.activity).into());
        e.reason = (*self.reason).into();
        e.details = RefCell::new(self.details.as_deref().map(Rc::from));
        e.command = RefCell::new(self.command.as_deref().map(Rc::from));
        e.pos = RefCell::new(self.pos.as_ref().map(|(t, f, s)| Position { src: Source::new(&**t, f.as_deref().map(Rc::from)), span: *s }));
        e.stack = RefCell::new((*self.stack).into());
        e.parse = self.parse;
        e.fatal = Cell::new(false);
        e.how = Cell::new(if self.thrown { crate::error::THROWN } else { 0 });
        e
    }
}

fn block(sh: &Shell, t: &str) -> Option<Rc<ScriptBlock>> {
    sh.parse(t, None).ok().map(ScriptBlock::new)
}

fn pack(sh: &mut Shell, v: &Value, d: u32) -> Wire {
    if d > DEPTH {
        return Wire::Str(b(&v.to_string_lossy()));
    }
    match v {
        Value::Null | Value::Empty => Wire::Null,
        Value::Bool(x) => Wire::Bool(*x),
        Value::Char(x) => Wire::Char(*x),
        Value::Byte(x) => Wire::Byte(*x),
        Value::SByte(x) => Wire::SByte(*x),
        Value::Short(x) => Wire::Short(*x),
        Value::UShort(x) => Wire::UShort(*x),
        Value::Int(x) => Wire::Int(*x),
        Value::UInt(x) => Wire::UInt(*x),
        Value::Long(x) => Wire::Long(*x),
        Value::ULong(x) => Wire::ULong(*x),
        Value::Single(x) => Wire::Single(*x),
        Value::Double(x) => Wire::Double(*x),
        Value::Decimal(x) => Wire::Decimal(*x),
        Value::Big(x) => Wire::Big(Box::new((**x).clone())),
        Value::Str(x) => Wire::Str(b(x)),
        Value::Date(x) => Wire::Date(*x),
        Value::Span(x) => Wire::Span(*x),
        Value::Guid(x) => Wire::Guid(*x),
        Value::Enum(t, n) => Wire::Enum(b(&t.name), *n),
        Value::Type(t) => Wire::Type(b(&t.full_name())),
        Value::Array(a) => {
            let items = a.items.borrow().clone();
            Wire::Array(a.kind, b(&a.elem.full_name()), items.iter().map(|x| pack(sh, x, d + 1)).collect())
        }
        Value::Hash(h) => Wire::Hash(h.kind, h.ci, h.entries().iter().map(|(k, x)| (pack(sh, k, d + 1), pack(sh, x, d + 1))).collect()),
        Value::Block(x) => Wire::Block(b(x.text())),
        Value::Obj(o) => {
            let types = o.types.borrow().iter().map(|t| b(t)).collect();
            let ms = o.members.borrow().clone();
            let members = ms.0.iter().map(|(n, m)| (b(n), member(sh, m, d))).collect();
            let base = o.base.borrow().clone();
            Wire::Obj { types, members, base: Box::new(pack(sh, &base, d + 1)) }
        }
        Value::Native(n) => {
            let live = matches!(&*v.type_name(), "System.Diagnostics.Process" | "System.ServiceProcess.ServiceController");
            if let Some(f) = n.transfer().filter(|_| !live || !sh.state.by_value) {
                return Wire::Make(Arc::from(f));
            }
            if let Some(e) = n.downcast::<ErrorRecord>() {
                return Wire::Error(Box::new(WError::pack(sh, e)));
            }
            if let Some(e) = n.downcast::<Exception>() {
                return Wire::Exception(Box::new(WException {
                    ty: b(&e.ty),
                    msg: b(&e.message.borrow()),
                    inner: e.inner.as_ref().map(|i| pack(sh, i, d + 1)),
                    props: e.props.iter().map(|(n, v)| (b(n), pack(sh, v, d + 1))).collect(),
                }));
            }
            if let Some(items) = n.enumerate() {
                return Wire::Array(ArrKind::ArrayList, b("System.Object"), items.iter().map(|x| pack(sh, x, d + 1)).collect());
            }
            // Only the first levels of host objects are copied.
            let mut members = Vec::new();
            for p in sh.prop_names(v).unwrap_or_default() {
                let x = sh.try_member(v, &p).ok().flatten().unwrap_or(Value::Null);
                members.push((b(&p), WMember::Prop(pack(sh, &x, d.max(DEPTH - 3) + 1))));
            }
            members.push((b("ToString"), WMember::Note(Wire::Str(b(&n.to_str())))));
            Wire::Obj { types: v.type_names().iter().map(|t| b(t)).collect(), members, base: Box::new(Wire::Null) }
        }
    }
}

fn member(sh: &mut Shell, m: &Member, d: u32) -> WMember {
    match m {
        Member::Note(v) => WMember::Note(pack(sh, v, d + 1)),
        Member::Prop(v) => WMember::Prop(pack(sh, v, d + 1)),
        Member::Script { get, set } => WMember::Script(get.as_ref().map(|g| b(g.text())), set.as_ref().map(|g| b(g.text()))),
        Member::Alias(a) => WMember::Alias(b(a)),
        Member::Method(x) => WMember::Method(b(x.text())),
        Member::PropertySet(p) => WMember::Set(p.iter().map(|x| b(x)).collect()),
    }
}
