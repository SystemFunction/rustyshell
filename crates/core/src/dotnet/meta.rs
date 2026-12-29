//! Tuples, assemblies and the table of type accelerators.

use super::*;
use crate::error::throw;
use crate::types::{accelerator_table, add_accelerator, remove_accelerator};

/// `System.Tuple`, readable by item name and by position.
pub struct TupleObj(pub Vec<Value>);

const ITEMS: [&str; 8] = ["Item1", "Item2", "Item3", "Item4", "Item5", "Item6", "Item7", "Rest"];

impl NativeObj for TupleObj {
    fn type_name(&self) -> Rc<str> {
        let a: Vec<String> = self.0.iter().map(|v| if v.is_null() { "System.Object".into() } else { v.ty().full_name() }).collect();
        format!("System.Tuple`{}[[{}]]", a.len(), a.join("],[")).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Tuple".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&ITEMS[..self.0.len().min(8)])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let i = ITEMS.iter().position(|x| x.eq_ignore_ascii_case(n))?;
        self.0.get(i).cloned()
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let i = i.as_i64()?;
        let n = self.0.len() as i64;
        let i = if i < 0 { i + n } else { i };
        Some(usize::try_from(i).ok().and_then(|i| self.0.get(i).cloned()).unwrap_or(Value::Null))
    }
    fn to_str(&self) -> String {
        format!("({})", self.0.iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>().join(", "))
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<TupleObj>().is_some_and(|o| o.0.len() == self.0.len() && o.0.iter().zip(&self.0).all(|(a, b)| crate::ops::equals(a, b, true)))
    }
    fn hash_code(&self) -> Option<u64> {
        Some(self.0.iter().fold(17u64, |h, v| h.wrapping_mul(31).wrapping_add(v.to_str().bytes().fold(7u64, |h, b| h.wrapping_mul(33) ^ b as u64))))
    }
    as_any!();
}

/// `$type.Assembly`. All types of the shell live in one assembly.
pub struct AssemblyObj;

pub const ACCELERATORS: &str = "System.Management.Automation.TypeAccelerators";

impl NativeObj for AssemblyObj {
    fn type_name(&self) -> Rc<str> {
        "System.Reflection.RuntimeAssembly".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.Reflection.RuntimeAssembly", "System.Reflection.Assembly", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["FullName", "Location", "IsDynamic", "GlobalAssemblyCache"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetType", "GetTypes", "GetName", "ToString"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "fullname" => Value::str("rustyshell"),
            "location" => Value::str(""),
            "isdynamic" | "globalassemblycache" => Value::Bool(false),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("GetType") && !a.is_empty() {
            let name = s(a, 0);
            if name.eq_ignore_ascii_case(ACCELERATORS) {
                return Some(Ok(Value::Type(Rc::new(Ty::Named(ACCELERATORS.into())))));
            }
            // Only full names count here, not accelerators.
            let t = if name.contains('.') { sh.resolve_type(&name) } else { None };
            return Some(match t {
                Some(t) => Ok(Value::Type(Rc::new(t))),
                None if a.get(1).is_some_and(|v| v.truthy()) => throw("System.TypeLoadException", format!("Could not load type '{name}'."), "TypeLoadException", "NotSpecified", Value::Null),
                None => Ok(Value::Null),
            });
        }
        if n.eq_ignore_ascii_case("GetName") && a.is_empty() {
            return Some(Ok(obj("System.Reflection.AssemblyName", [("Name", Value::str("rustyshell")), ("Version", Value::native(VersionObj([0, 1, 0, 0]))), ("FullName", Value::str("rustyshell"))])));
        }
        None
    }
    fn to_str(&self) -> String {
        "rustyshell".into()
    }
    as_any!();
}

pub fn accelerators_get() -> Value {
    let h = PsHash { ci: true, ..PsHash::new(HashKind::Dictionary) };
    for (n, t) in accelerator_table() {
        h.set(Value::str(n), Value::Type(Rc::new(t)));
    }
    Value::hash(h)
}

pub fn accelerators_call(sh: &mut Shell, n: &str, a: &[Value]) -> R<Option<Value>> {
    match (n, a.len()) {
        ("add", 2) => {
            let Value::Type(t) = sh.convert(&a[1], &Ty::Type)? else { return Ok(None) };
            add_accelerator(&s(a, 0), (*t).clone());
            Ok(Some(Value::Empty))
        }
        ("remove", 1) => Ok(Some(Value::Bool(remove_accelerator(&s(a, 0))))),
        _ => Ok(None),
    }
}

/// Small number records of the host: positions, sizes and rectangles.
pub struct HostNums {
    kind: &'static (&'static str, &'static [&'static str]),
    v: std::cell::RefCell<Vec<i32>>,
}

const HOST_NUMS: [(&str, &[&str]); 3] = [
    ("System.Management.Automation.Host.Coordinates", &["X", "Y"]),
    ("System.Management.Automation.Host.Size", &["Width", "Height"]),
    ("System.Management.Automation.Host.Rectangle", &["Left", "Top", "Right", "Bottom"]),
];

impl HostNums {
    /// `None` for other types and wrong numbers of arguments.
    pub fn make(ty: &str, v: &[i32]) -> Option<Value> {
        let kind = HOST_NUMS.iter().find(|k| k.0 == ty)?;
        let v = match v.len() {
            0 => vec![0; kind.1.len()],
            n if n == kind.1.len() => v.to_vec(),
            // A rectangle from two corners.
            _ => return None,
        };
        Some(Value::native(HostNums { kind, v: v.into() }))
    }
}

impl NativeObj for HostNums {
    fn type_name(&self) -> Rc<str> {
        self.kind.0.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&[self.kind.0, "System.ValueType", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(self.kind.1)
    }
    fn get(&self, n: &str) -> Option<Value> {
        let i = self.kind.1.iter().position(|x| x.eq_ignore_ascii_case(n))?;
        Some(Value::Int(self.v.borrow()[i]))
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let i = self.kind.1.iter().position(|x| x.eq_ignore_ascii_case(n))?;
        let Some(x) = v.as_i64().and_then(|x| i32::try_from(x).ok()) else {
            return Some(throw("System.Management.Automation.SetValueInvocationException", format!("Exception setting \"{n}\": \"Cannot convert value \"{}\" to type \"System.Int32\".\"", v.to_str()), "ExceptionWhenSetting", "NotSpecified", Value::Null));
        };
        self.v.borrow_mut()[i] = x;
        Some(Ok(()))
    }
    fn to_str(&self) -> String {
        let v = self.v.borrow();
        match &v[..] {
            [a, b, c, d] => format!("{a},{b} ; {c},{d}"),
            v => v.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(","),
        }
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<HostNums>().is_some_and(|o| o.kind.0 == self.kind.0 && *o.v.borrow() == *self.v.borrow())
    }
    as_any!();
}
