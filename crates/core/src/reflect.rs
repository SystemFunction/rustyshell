//! What scripts can ask about their own classes: members and attributes.

use crate::ast::Attr;
use crate::interp::Shell;
use crate::types::{ClassDef, Ty};
use crate::value::*;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Prop,
    Method,
}

/// `PropertyInfo` or `MethodInfo` of a script class.
struct Info {
    class: Rc<ClassDef>,
    kind: Kind,
    at: usize,
}

/// Properties of a class and its base classes, base classes first.
pub fn properties(c: &Rc<ClassDef>) -> Vec<Value> {
    c.chain().iter().rev().flat_map(|c| (0..c.props.len()).map(|at| Value::native(Info { class: c.clone(), kind: Kind::Prop, at })).collect::<Vec<_>>()).collect()
}

pub fn methods(c: &Rc<ClassDef>) -> Vec<Value> {
    c.chain()
        .iter()
        .flat_map(|c| (0..c.methods.len()).filter(|i| !c.methods[*i].name.eq_ignore_ascii_case(&c.name)).map(|at| Value::native(Info { class: c.clone(), kind: Kind::Method, at })).collect::<Vec<_>>())
        .collect()
}

pub fn named(list: Vec<Value>, name: &Value) -> Value {
    let n = name.to_str();
    list.into_iter().find(|v| v.as_native::<Info>().is_some_and(|i| **i.name() == *n)).unwrap_or(Value::Null)
}

/// Attributes as objects; `only` limits them to one type.
pub fn attributes(sh: &mut Shell, list: &[Attr], only: Option<&Value>) -> R<Value> {
    let mut v = Vec::new();
    for a in list {
        let x = attribute(sh, a)?;
        let wanted = match only.map(Value::unwrap_base) {
            Some(Value::Type(t)) => t.is_instance(&x),
            _ => true,
        };
        if wanted {
            v.push(x);
        }
    }
    Ok(Value::array(v))
}

fn attribute(sh: &mut Shell, a: &Attr) -> R<Value> {
    let short = a.name.rsplit('.').next().unwrap_or(&a.name);
    let short = short.strip_suffix("Attribute").unwrap_or(short);
    let ty = match sh.resolve_type(&a.name).or_else(|| sh.resolve_type(&format!("{}Attribute", a.name))) {
        Some(Ty::Class(c)) => return class_attribute(sh, &c, a),
        Some(t) => t.full_name(),
        None if matches!(&*short.to_ascii_lowercase(), "obsolete" | "serializable") => format!("System.{short}Attribute").into(),
        None => format!("System.Management.Automation.{short}Attribute").into(),
    };
    let o = PsObject::typed(&ty);
    let mut args = Vec::new();
    for e in &a.args {
        args.push(sh.eval(e)?);
    }
    let names: &[&str] = match &*short.to_ascii_lowercase() {
        "cmdlet" => &["VerbName", "NounName"],
        "obsolete" => &["Message", "IsError"],
        "validaterange" => &["MinRange", "MaxRange"],
        "validatelength" | "validatecount" => &["MinLength", "MaxLength"],
        "validatepattern" => &["RegexPattern"],
        "validatescript" => &["ScriptBlock"],
        "validateset" => {
            o.set("ValidValues", Value::array(std::mem::take(&mut args)));
            &[]
        }
        "alias" => {
            o.set("AliasNames", Value::array(std::mem::take(&mut args)));
            &[]
        }
        _ => &[],
    };
    for (n, v) in names.iter().zip(args) {
        o.set(n, v);
    }
    for (n, e) in &a.named {
        let v = match e {
            Some(e) => sh.eval(e)?,
            None => Value::Bool(true),
        };
        o.set(n, v);
    }
    Ok(Value::Obj(Rc::new(o)))
}

fn class_attribute(sh: &mut Shell, c: &Rc<ClassDef>, a: &Attr) -> R<Value> {
    let mut args = Vec::new();
    for e in &a.args {
        args.push(sh.eval(e)?);
    }
    let o = sh.construct(&Rc::new(Ty::Class(c.clone())), &args)?;
    for (n, e) in &a.named {
        let v = match e {
            Some(e) => sh.eval(e)?,
            None => Value::Bool(true),
        };
        sh.set_member(&o, n, v)?;
    }
    Ok(o)
}

impl Info {
    fn name(&self) -> &Rc<str> {
        match self.kind {
            Kind::Prop => &self.class.props[self.at].name,
            Kind::Method => &self.class.methods[self.at].name,
        }
    }
    fn attrs(&self) -> &[Attr] {
        match self.kind {
            Kind::Prop => &self.class.ast.props[self.class.props[self.at].ast].attrs,
            Kind::Method => &self.class.ast.methods[self.class.methods[self.at].ast].attrs,
        }
    }
}

fn ty(t: &Ty) -> Value {
    Value::Type(Rc::new(t.clone()))
}

impl NativeObj for Info {
    fn type_name(&self) -> Rc<str> {
        if self.kind == Kind::Prop { "System.Reflection.RuntimePropertyInfo" } else { "System.Reflection.RuntimeMethodInfo" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let base = if self.kind == Kind::Prop { "System.Reflection.PropertyInfo" } else { "System.Reflection.MethodInfo" };
        vec![self.type_name(), base.into(), "System.Reflection.MemberInfo".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        match self.kind {
            Kind::Prop => crate::dotnet::names(&["MemberType", "Name", "DeclaringType", "ReflectedType", "PropertyType", "CanRead", "CanWrite"]),
            Kind::Method => crate::dotnet::names(&["Name", "DeclaringType", "ReflectedType", "MemberType", "ReturnType", "IsStatic", "IsPublic"]),
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let prop = self.kind == Kind::Prop;
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(self.name().clone()),
            "declaringtype" | "reflectedtype" => ty(&Ty::Class(self.class.clone())),
            "membertype" => Value::str(if prop { "Property" } else { "Method" }),
            "propertytype" if prop => ty(&self.class.props[self.at].ty),
            "canread" | "canwrite" if prop => Value::Bool(true),
            "returntype" if !prop => ty(&self.class.methods[self.at].ret),
            "isstatic" if !prop => Value::Bool(self.class.methods[self.at].is_static),
            "ispublic" if !prop => Value::Bool(true),
            _ => return None,
        })
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.kind {
            Kind::Prop => &["GetCustomAttributes", "GetValue", "SetValue"],
            Kind::Method => &["GetCustomAttributes", "GetParameters", "Invoke"],
        }
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let prop = self.kind == Kind::Prop;
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("getcustomattributes", _) => attributes(sh, self.attrs(), a.first()),
            ("getvalue", 1 | 2) if prop => sh.get_member(&a[0], self.name()),
            ("setvalue", 2 | 3) if prop => sh.set_member(&a[0], self.name(), a[1].clone()).map(|_| Value::Null),
            ("getparameters", 0) if !prop => Ok(Value::array(
                self.class.methods[self.at]
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| obj("System.Reflection.RuntimeParameterInfo", [("Name", Value::Str(p.0.clone())), ("ParameterType", ty(&p.2)), ("Position", Value::Int(i as i32))]))
                    .collect(),
            )),
            ("invoke", 2) if !prop => {
                let args = a[1].to_vec();
                if self.class.methods[self.at].is_static {
                    sh.static_call(&ty(&Ty::Class(self.class.clone())), self.name(), &args)
                } else {
                    sh.call_member(&a[0], self.name(), &args)
                }
            }
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        match self.kind {
            Kind::Prop => format!("{} {}", self.class.props[self.at].ty.full_name(), self.name()),
            Kind::Method => {
                let m = &self.class.methods[self.at];
                format!("{} {}({})", m.ret.full_name(), m.name, m.params.iter().map(|p| p.2.full_name().to_string()).collect::<Vec<_>>().join(", "))
            }
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
