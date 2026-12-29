//! Property and method access on every kind of value, class instances and
//! the reflection-like `PSObject` view.

use crate::culture::{current, invariant};
use crate::datetime::{self, DateTime, Kind, TICKS_DAY, TICKS_HOUR, TICKS_MIN, TICKS_SEC};
use crate::error::{runtime, throw, ErrorRecord, Exception};
use crate::fmtstr::format_value;
use crate::interp::*;
use crate::num;
use crate::ops;
use crate::pipeline::Sink;
use crate::script::ScriptBlock;
use crate::text;
use crate::types::{ClassDef, MethodDef, Ty};
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// `[ref]`
pub struct PsRef {
    pub var: Option<(ScopeRef, u32)>,
    pub value: RefCell<Value>,
}
impl PsRef {
    pub fn read(&self) -> Value {
        match &self.var {
            Some((s, v)) => s.get(*v).unwrap_or(Value::Null),
            None => self.value.borrow().clone(),
        }
    }
    pub fn write(&self, v: Value) {
        match &self.var {
            Some((s, n)) => s.put(*n, v),
            None => *self.value.borrow_mut() = v,
        }
    }
}
impl NativeObj for PsRef {
    fn type_name(&self) -> Rc<str> {
        format!("System.Management.Automation.PSReference`1[{}]", self.read().type_name()).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Value".into()]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Value").then(|| self.read())
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        n.eq_ignore_ascii_case("Value").then(|| {
            self.write(v.clone());
            Ok(())
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
/// Stores into an `out`/`[ref]` argument.
pub fn set_ref(arg: Option<&Value>, v: Value) {
    if let Some(r) = arg.and_then(|a| a.as_native::<PsRef>()) {
        r.write(v);
    }
}

pub struct ModuleObj(pub Rc<crate::module::Module>);
impl NativeObj for ModuleObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSModuleInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Name", "Path", "Description", "Guid", "ModuleBase", "PrivateData", "Version", "ModuleType", "Author", "CompanyName", "ExportedFunctions", "ExportedAliases", "ExportedVariables", "ExportedCmdlets", "ExportedCommands"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let m = &self.0;
        let man = |k: &str| match &*m.manifest.borrow() {
            Value::Hash(h) => h.get_str(k).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        let psdata = |k: &str| match man("PrivateData") {
            Value::Hash(h) => match h.get_str("PSData") {
                Some(Value::Hash(d)) => d.get_str(k).unwrap_or(Value::Null),
                _ => Value::Null,
            },
            _ => Value::Null,
        };
        let table = |v: Vec<Rc<str>>| {
            let h = PsHash::new(HashKind::Dictionary);
            for x in v {
                h.set_str(&x, Value::Str(x.clone()));
            }
            Value::hash(h)
        };
        let funcs = || m.functions.borrow().iter().map(|f| f.0.clone()).collect::<Vec<_>>();
        let aliases = || m.aliases.borrow().iter().map(|f| f.0.clone()).collect::<Vec<_>>();
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(m.name.clone()),
            "path" => Value::Str(m.path.clone()),
            "modulebase" => Value::string(std::path::Path::new(&*m.path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()),
            "version" => crate::dotnet::parse_native("System.Version", &m.version.borrow()).unwrap_or(Value::Null),
            "moduletype" => crate::types::enum_value("System.Management.Automation.ModuleType", m.kind),
            "description" => man("Description"),
            "author" => man("Author"),
            "companyname" => man("CompanyName"),
            "guid" => match man("GUID") {
                Value::Str(s) => num::parse_guid(&s).map_or(Value::Null, Value::Guid),
                _ => Value::Guid([0; 16]),
            },
            "prerelease" => Value::str(psdata("Prerelease").to_str()),
            "tags" => Value::array(psdata("Tags").to_vec()),
            "projecturi" | "licenseuri" | "iconuri" | "releasenotes" => psdata(n),
            "copyright" | "powershellversion" | "helpinfouri" | "rootmodule" | "compatiblepseditions" | "requiredmodules" | "nestedmodules" | "filelist" | "scripts" | "requiredassemblies" => man(n),
            "privatedata" => m.private_data.borrow().clone(),
            "onremove" => m.on_remove.borrow().clone(),
            "exportedfunctions" => table(funcs()),
            "exportedaliases" => table(aliases()),
            "exportedvariables" => table(m.variables.borrow().clone()),
            "exportedcmdlets" => table(m.cmdlets.borrow().clone()),
            "exportedcommands" => table(m.cmdlets.borrow().iter().cloned().chain(funcs()).chain(aliases()).collect()),
            "sessionstate" => Value::native(crate::shellobj::SessionState(Some(m.clone()))),
            "definition" => Value::str(""),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("OnRemove") {
            *self.0.on_remove.borrow_mut() = v.clone();
            return Some(Ok(()));
        }
        if n.eq_ignore_ascii_case("PrivateData") {
            *self.0.private_data.borrow_mut() = v.clone();
            return Some(Ok(()));
        }
        None
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("Invoke") {
            let Some(Value::Block(b)) = a.first() else { return None };
            let sb = Rc::new(ScriptBlock { ast: b.ast.clone(), bound: RefCell::new(Some(self.0.scope.clone())), module: RefCell::new(Some(self.0.clone())), free: std::cell::Cell::new(false), filter: b.filter, this: RefCell::new(None), delegate: None });
            return Some(sh.call_block(&sb, &a[1..]));
        }
        if n.eq_ignore_ascii_case("NewBoundScriptBlock") {
            let Some(Value::Block(b)) = a.first() else { return None };
            return Some(Ok(Value::Block(Rc::new(ScriptBlock { ast: b.ast.clone(), bound: RefCell::new(Some(self.0.scope.clone())), module: RefCell::new(Some(self.0.clone())), free: std::cell::Cell::new(false), filter: b.filter, this: RefCell::new(None), delegate: None }))));
        }
        None
    }
    fn to_str(&self) -> String {
        self.0.name.to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `$x.GetEnumerator()`
pub struct Enumerator {
    items: Vec<Value>,
    pos: Cell<isize>,
}
impl Enumerator {
    pub fn new(items: Vec<Value>) -> Value {
        Value::native(Enumerator { items, pos: Cell::new(-1) })
    }
}
impl NativeObj for Enumerator {
    fn type_name(&self) -> Rc<str> {
        "System.Collections.ArrayList+ArrayListEnumeratorSimple".into()
    }
    /// Text is made of the elements that are left.
    fn to_str(&self) -> String {
        self.enumerate().unwrap_or_default().iter().map(|v| v.to_ps_str().to_string()).collect::<Vec<_>>().join(" ")
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Current".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["MoveNext", "Reset", "Dispose"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let cur = usize::try_from(self.pos.get()).ok().and_then(|i| self.items.get(i));
        match n.to_ascii_lowercase().as_str() {
            "current" => Some(cur.cloned().unwrap_or(Value::Null)),
            // Dictionary enumerators expose the current entry directly.
            "key" | "value" | "name" => match cur {
                Some(Value::Obj(o)) => o.note(n),
                _ => None,
            },
            _ => None,
        }
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "movenext" => {
                self.pos.set((self.pos.get() + 1).min(self.items.len() as isize));
                Value::Bool((self.pos.get() as usize) < self.items.len())
            }
            "reset" => {
                self.pos.set(-1);
                Value::Empty
            }
            "dispose" => Value::Empty,
            _ => return None,
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        let from = (self.pos.get() + 1).max(0) as usize;
        self.pos.set(self.items.len() as isize);
        Some(self.items.get(from.min(self.items.len())..).unwrap_or(&[]).to_vec())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn dict_entry(k: Value, v: Value) -> Value {
    obj("System.Collections.DictionaryEntry", [("Name", k.clone()), ("Key", k), ("Value", v)])
}

// ---- PSObject view ------------------------------------------------------------

/// `$x.PSObject`
struct PsView(Value);
impl NativeObj for PsView {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSObject".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Members", "Properties", "Methods", "ImmediateBaseObject", "BaseObject", "TypeNames"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "properties" => Value::native(MemberSet { of: self.0.clone(), kind: 1 }),
            "methods" => Value::native(MemberSet { of: self.0.clone(), kind: 2 }),
            "members" => Value::native(MemberSet { of: self.0.clone(), kind: 3 }),
            "baseobject" | "immediatebaseobject" => self.0.unwrap_base(),
            "typenames" => Value::native(TypeNames(self.0.clone())),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("Copy").then(|| Ok(copy_object(sh, &self.0)))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn copy_object(_: &mut Shell, v: &Value) -> Value {
    match v {
        Value::Obj(o) => Value::Obj(Rc::new(PsObject {
            types: RefCell::new(o.types.borrow().clone()),
            members: RefCell::new(o.members.borrow().clone()),
            class: o.class.clone(),
            base: RefCell::new(o.base.borrow().clone()),
        })),
        v => v.clone(),
    }
}

struct TypeNames(Value);
impl NativeObj for TypeNames {
    fn type_name(&self) -> Rc<str> {
        "System.Collections.ObjectModel.Collection`1[System.String]".into()
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.type_names().into_iter().map(Value::Str).collect())
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Count").then(|| Value::Int(self.0.type_names().len() as i32))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let t = self.0.type_names();
        let i = i.as_i64()?;
        t.get(if i < 0 { i + t.len() as i64 } else { i } as usize).cloned().map(Value::Str)
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let edit = |f: &mut dyn FnMut(&mut Vec<Rc<str>>)| match &self.0 {
            Value::Obj(o) => {
                let mut t = o.types.borrow().to_vec();
                f(&mut t);
                *o.types.borrow_mut() = t.into();
            }
            Value::Native(x) => f(&mut x.0.tags.borrow_mut()),
            _ => {}
        };
        match n.to_ascii_lowercase().as_str() {
            "insert" => {
                let (i, s) = (a.first()?.as_i64()? as usize, a.get(1)?.to_str());
                edit(&mut |t| {
                    let i = i.min(t.len());
                    t.insert(i, s.clone())
                });
            }
            "add" => {
                let s = a.first()?.to_str();
                edit(&mut |t| t.push(s.clone()));
            }
            "clear" => edit(&mut |t| t.clear()),
            "remove" => {
                let s = a.first()?.to_str();
                edit(&mut |t| t.retain(|x| !x.eq_ignore_ascii_case(&s)));
            }
            "contains" => {
                let s = a.first()?.to_str();
                return Some(Ok(Value::Bool(self.0.type_names().contains(&s))));
            }
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `.PSObject.Properties` and friends.
struct MemberSet {
    of: Value,
    kind: u8,
}
impl MemberSet {
    fn items(&self, sh: &mut Shell) -> R<Vec<Value>> {
        let mut v = Vec::new();
        if self.kind & 1 != 0 {
            for n in sh.prop_names(&self.of)? {
                v.push(Value::native(PropInfo { of: self.of.clone(), kind: sh.member_kind(&self.of, &n), name: n }));
            }
        }
        if self.kind & 2 != 0 {
            for (n, k, d) in sh.method_names(&self.of) {
                v.push(obj("System.Management.Automation.PSMethod", [("OverloadDefinitions", Value::array(vec![Value::string(d)])), ("MemberType", crate::types::enum_value("System.Management.Automation.PSMemberTypes", k)), ("Name", Value::string(n))]));
            }
        }
        Ok(v)
    }
}
impl NativeObj for MemberSet {
    fn type_name(&self) -> Rc<str> {
        match self.kind {
            1 => "System.Management.Automation.PSMemberInfoIntegratingCollection`1[System.Management.Automation.PSPropertyInfo]",
            2 => "System.Management.Automation.PSMemberInfoIntegratingCollection`1[System.Management.Automation.PSMethodInfo]",
            _ => "System.Management.Automation.PSMemberInfoIntegratingCollection`1[System.Management.Automation.PSMemberInfo]",
        }
        .into()
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        // Only listed here for values whose names need no script code.
        let mut v = Vec::new();
        if self.kind & 1 != 0 {
            for (n, k) in static_props(&self.of) {
                v.push(Value::native(PropInfo { of: self.of.clone(), name: n, kind: k }));
            }
        }
        Some(v)
    }
    fn index(&self, i: &Value) -> Option<Value> {
        if let Some(i) = i.as_i64() {
            return self.enumerate()?.get(i as usize).cloned();
        }
        let n = i.to_str();
        let p = static_props(&self.of);
        match p.into_iter().find(|p| eq_ci(&p.0, &n)) {
            Some((n, k)) => Some(Value::native(PropInfo { of: self.of.clone(), name: n, kind: k })),
            None => Some(Value::Null),
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        // `.Properties.Count` counts; names are enumerated by the caller.
        n.eq_ignore_ascii_case("Count").then(|| Value::Int(static_props(&self.of).len() as i32))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "add" => {
                let m = a.first()?;
                Some(sh.add_member_info(&self.of, m).map(|_| Value::Empty))
            }
            "remove" => {
                let k = a.first()?.to_str();
                if let Value::Obj(o) = &self.of {
                    o.members.borrow_mut().remove(&k);
                }
                if let Value::Native(x) = &self.of {
                    if let Some(m) = x.0.extra.borrow_mut().as_mut() {
                        m.remove(&k);
                    }
                }
                Some(Ok(Value::Empty))
            }
            "match" => {
                let p = a.first()?.to_str();
                Some(self.items(sh).map(|v| Value::array(v.into_iter().filter(|x| sh_name(x).is_some_and(|n| text::wild_match(&p, &n))).collect())))
            }
            _ => None,
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
fn sh_name(v: &Value) -> Option<Rc<str>> {
    match v {
        Value::Native(n) => n.get("Name").map(|n| n.to_str()),
        Value::Obj(o) => o.note("Name").map(|n| n.to_str()),
        _ => None,
    }
}

/// One entry of `.PSObject.Properties`.
pub struct PropInfo {
    pub of: Value,
    pub name: Rc<str>,
    pub kind: &'static str,
}
impl NativeObj for PropInfo {
    fn type_name(&self) -> Rc<str> {
        format!("System.Management.Automation.PS{}", if self.kind == "Property" { "Property" } else { self.kind }).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Value", "MemberType", "IsSettable", "IsGettable", "TypeNameOfValue", "Name", "IsInstance"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(self.name.clone()),
            "membertype" => crate::types::enum_value("System.Management.Automation.PSMemberTypes", self.kind),
            "issettable" => Value::Bool(matches!(&self.of, Value::Obj(_)) || self.kind == "NoteProperty"),
            "isgettable" => Value::Bool(true),
            "isinstance" => Value::Bool(!matches!(self.of, Value::Obj(_))),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        let v = match simple_get(&self.of, &self.name) {
            Some(v) => v.to_string_lossy(),
            None => String::new(),
        };
        format!("{}={v}", self.name)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Reads properties that do not run script code.
pub fn simple_get(o: &Value, n: &str) -> Option<Value> {
    match o {
        Value::Obj(x) => x.note(n).or_else(|| {
            let b = x.base.borrow();
            if b.is_null() { None } else { simple_get(&b, n) }
        }),
        Value::Native(x) => match x.extra(n) {
            Some(Member::Note(v) | Member::Prop(v)) => Some(v),
            _ => x.get(n),
        },
        v => core_prop(v, n),
    }
}

/// Property names with their member type.
fn static_props(v: &Value) -> Vec<(Rc<str>, &'static str)> {
    fn listed(m: &Members, out: &mut Vec<(Rc<str>, &'static str)>) {
        for (n, m) in &m.0 {
            if &**n == "ToString" {
                continue;
            }
            out.push((n.clone(), match m {
                Member::Note(_) => "NoteProperty",
                Member::Prop(_) => "Property",
                Member::Script { .. } => "ScriptProperty",
                Member::Alias(_) => "AliasProperty",
                _ => continue,
            }));
        }
    }
    let mut o = Vec::new();
    match v {
        Value::Obj(x) => {
            listed(&x.members.borrow(), &mut o);
            if let Some(c) = &x.class {
                let hidden: Vec<Rc<str>> = c.chain().iter().flat_map(|c| c.props.iter().filter(|p| p.hidden).map(|p| p.name.clone()).collect::<Vec<_>>()).collect();
                o.retain(|p| !hidden.iter().any(|h| eq_ci(h, &p.0)));
            }
            let b = x.base.borrow();
            if !b.is_null() {
                for p in static_props(&b) {
                    if !o.iter().any(|q| eq_ci(&q.0, &p.0)) {
                        o.push(p);
                    }
                }
            }
        }
        Value::Native(x) => {
            // Members added to an object come before its own.
            if let Some(m) = &*x.0.extra.borrow() {
                listed(m, &mut o);
            }
            let (added, notes) = (o.len(), x.notes());
            for n in x.props() {
                if added == 0 || !o[..added].iter().any(|p| eq_ci(&p.0, &n)) {
                    let k = if notes.contains(&&*n) { "NoteProperty" } else { "Property" };
                    o.push((n, k));
                }
            }
        }
        v => o.extend(core_prop_names(v).iter().map(|n| (Rc::from(*n), "Property"))),
    }
    o
}

/// Number of properties that were added to a host object.
pub fn added_props(v: &Value) -> usize {
    match v {
        Value::Native(x) => x.0.extra.borrow().as_ref().map_or(0, |m| m.0.iter().filter(|m| !matches!(m.1, Member::Method(_) | Member::PropertySet(_))).count()),
        _ => 0,
    }
}

/// True when members from type data come before the object's own, as they do
/// for everything but objects made of notes.
pub fn type_first(v: &Value) -> bool {
    match v {
        Value::Native(_) => true,
        Value::Obj(o) => !o.is_custom() && o.base.borrow().is_null(),
        _ => false,
    }
}

fn core_prop_names(v: &Value) -> &'static [&'static str] {
    match v {
        Value::Str(_) => &["Length"],
        Value::Array(a) if a.kind == ArrKind::Array => &["Length", "LongLength", "Rank", "SyncRoot", "IsReadOnly", "IsFixedSize", "IsSynchronized", "Count"],
        Value::Array(_) => &["Capacity", "Count", "IsReadOnly", "IsFixedSize", "SyncRoot", "IsSynchronized"],
        Value::Hash(_) => &["IsReadOnly", "IsFixedSize", "IsSynchronized", "Keys", "Values", "SyncRoot", "Count"],
        Value::Date(_) => &["Date", "Day", "DayOfWeek", "DayOfYear", "Hour", "Kind", "Millisecond", "Microsecond", "Nanosecond", "Minute", "Month", "Second", "Ticks", "TimeOfDay", "Year", "DateTime"],
        Value::Span(_) => &["Ticks", "Days", "Hours", "Milliseconds", "Microseconds", "Nanoseconds", "Minutes", "Seconds", "TotalDays", "TotalHours", "TotalMilliseconds", "TotalMicroseconds", "TotalNanoseconds", "TotalMinutes", "TotalSeconds"],
        Value::Guid(_) => &["Guid", "Variant", "Version"],
        Value::Type(_) => &["Name", "FullName", "Namespace", "BaseType", "IsPublic", "IsSerial", "IsEnum", "IsArray", "IsClass", "IsValueType", "IsGenericType", "IsInterface", "IsAbstract", "UnderlyingSystemType", "AssemblyQualifiedName", "ImplementedInterfaces"],
        Value::Block(_) => &["Attributes", "File", "IsFilter", "IsConfiguration", "Module", "StartPosition", "DebuggerHidden", "Id", "Ast"],
        Value::Enum(..) => &["value__"],
        Value::Big(_) => &["IsPowerOfTwo", "IsZero", "IsOne", "IsEven", "Sign"],
        Value::Decimal(_) => &["Scale"],
        _ => &[],
    }
}

fn str_len(s: &str) -> usize {
    text::utf16_len(s)
}

/// Built-in properties of primitive values.
pub fn core_prop(o: &Value, n: &str) -> Option<Value> {
    let is = |x: &str| n.eq_ignore_ascii_case(x);
    match o {
        Value::Str(s) => is("Length").then(|| Value::Int(str_len(s) as i32)),
        Value::Array(a) => {
            let len = a.items.borrow().len();
            if is("Count") || is("Length") && a.kind == ArrKind::Array {
                Some(Value::Int(len as i32))
            } else if is("LongLength") && a.kind == ArrKind::Array {
                Some(Value::Long(len as i64))
            } else if is("Rank") && a.kind == ArrKind::Array {
                Some(Value::Int(1))
            } else if is("Capacity") && a.kind != ArrKind::Array {
                Some(Value::Int(a.items.borrow().capacity().max(4) as i32))
            } else if is("IsReadOnly") || is("IsSynchronized") {
                Some(Value::Bool(false))
            } else if is("IsFixedSize") {
                Some(Value::Bool(a.kind == ArrKind::Array))
            } else if is("SyncRoot") {
                Some(o.clone())
            } else {
                None
            }
        }
        Value::Hash(h) => {
            if is("Count") {
                Some(Value::Int(h.len() as i32))
            } else if is("Keys") {
                Some(Value::list(ArrKind::List, Ty::Object, h.keys()))
            } else if is("Values") {
                Some(Value::list(ArrKind::List, Ty::Object, h.values()))
            } else if is("IsReadOnly") || is("IsFixedSize") || is("IsSynchronized") {
                Some(Value::Bool(false))
            } else if is("SyncRoot") {
                Some(o.clone())
            } else {
                None
            }
        }
        Value::Date(d) => Some(match n.to_ascii_lowercase().as_str() {
            "year" => Value::Int(d.year() as i32),
            "month" => Value::Int(d.month() as i32),
            "day" => Value::Int(d.day() as i32),
            "hour" => Value::Int(d.hour() as i32),
            "minute" => Value::Int(d.minute() as i32),
            "second" => Value::Int(d.second() as i32),
            "millisecond" => Value::Int(d.millisecond() as i32),
            "microsecond" => Value::Int((d.ticks / 10 % 1000) as i32),
            "nanosecond" => Value::Int((d.ticks % 10 * 100) as i32),
            "ticks" => Value::Long(d.ticks),
            "date" => Value::Date(DateTime::new(d.ticks - d.time_of_day(), d.kind)),
            "timeofday" => Value::Span(d.time_of_day()),
            "dayofweek" => crate::types::enum_int("System.DayOfWeek", d.day_of_week()),
            "dayofyear" => Value::Int(d.day_of_year() as i32),
            "kind" => crate::types::enum_int("System.DateTimeKind", match d.kind {
                Kind::Unspecified => 0,
                Kind::Utc => 1,
                Kind::Local => 2,
            }),
            "datetime" => Value::string(datetime::format(d, "F", &current())),
            _ => return None,
        }),
        Value::Span(t) => {
            let f = |u: i64| Value::Double(*t as f64 / u as f64);
            Some(match n.to_ascii_lowercase().as_str() {
                "ticks" => Value::Long(*t),
                "days" => Value::Int((t / TICKS_DAY) as i32),
                "hours" => Value::Int((t / TICKS_HOUR % 24) as i32),
                "minutes" => Value::Int((t / TICKS_MIN % 60) as i32),
                "seconds" => Value::Int((t / TICKS_SEC % 60) as i32),
                "milliseconds" => Value::Int((t / 10_000 % 1000) as i32),
                "microseconds" => Value::Int((t / 10 % 1000) as i32),
                "nanoseconds" => Value::Int((t % 10 * 100) as i32),
                "totaldays" => f(TICKS_DAY),
                "totalhours" => f(TICKS_HOUR),
                "totalminutes" => f(TICKS_MIN),
                "totalseconds" => f(TICKS_SEC),
                "totalmilliseconds" => f(10_000),
                "totalmicroseconds" => f(10),
                "totalnanoseconds" => Value::Double(*t as f64 * 100.0),
                _ => return None,
            })
        }
        Value::Guid(g) => match n.to_ascii_lowercase().as_str() {
            "guid" => Some(Value::string(o.to_string_lossy())),
            // The digits after the second and the third hyphen.
            "variant" => Some(Value::Int(i32::from(g[8] >> 4))),
            "version" => Some(Value::Int(i32::from(g[6] >> 4))),
            _ => None,
        },
        Value::Enum(d, v) => is("value__").then(|| d.number(*v)),
        Value::Decimal(d) => is("Scale").then(|| Value::Byte(d.scale() as u8)),
        Value::Big(b) => {
            use num_traits::{One, Zero};
            Some(if is("IsZero") {
                Value::Bool(b.is_zero())
            } else if is("IsOne") {
                Value::Bool(b.is_one())
            } else if is("IsEven") {
                Value::Bool(!b.bit(0))
            } else if is("Sign") {
                Value::Int(match b.sign() {
                    num_bigint::Sign::Minus => -1,
                    num_bigint::Sign::NoSign => 0,
                    num_bigint::Sign::Plus => 1,
                })
            } else if is("IsPowerOfTwo") {
                Value::Bool(b.magnitude().count_ones() == 1)
            } else {
                return None;
            })
        }
        Value::Type(t) => type_prop(t, n),
        Value::Block(b) => Some(match n.to_ascii_lowercase().as_str() {
            "file" => Value::opt_str(b.source().file.clone()),
            "isfilter" => Value::Bool(b.filter),
            "isconfiguration" | "debuggerhidden" => Value::Bool(false),
            "module" => b.module.borrow().clone().map_or(Value::Null, |m| Value::native(ModuleObj(m))),
            // Unique while the block lives.
            "id" => {
                let mut g = [0x5b; 16];
                g[8..].copy_from_slice(&(Rc::as_ptr(b) as usize as u64).to_be_bytes());
                g[6] = 0x40;
                g[8] = 0x80;
                Value::Guid(g)
            }
            "attributes" => Value::array(vec![]),
            "startposition" => {
                let (l, c) = b.source().line_col(b.ast.span.0);
                obj("System.Management.Automation.PSToken", [("Content", Value::str(b.source().slice(b.ast.span))), ("StartLine", Value::Int(l as i32)), ("StartColumn", Value::Int(c as i32)), ("Start", Value::Int(b.ast.span.0 as i32)), ("Length", Value::Int((b.ast.span.1 - b.ast.span.0) as i32))])
            }
            "ast" => crate::astobj::block_ast(&b.ast),
            _ => return None,
        }),
        _ => None,
    }
}

fn type_prop(t: &Rc<Ty>, n: &str) -> Option<Value> {
    let full = t.full_name();
    let kind = |c: char| crate::types::type_info(full.split('`').next().unwrap()).is_some_and(|i| i.kind.contains(c));
    Some(match n.to_ascii_lowercase().as_str() {
        "name" => Value::string(t.short_name()),
        "fullname" => Value::string(full),
        "namespace" => match full.split(['`', '[']).next().unwrap().rsplit_once('.') {
            Some((n, _)) => Value::str(n),
            None => Value::Null,
        },
        "basetype" => match t.base_name() {
            Some(b) => {
                let ty = match &**t {
                    Ty::Class(c) if c.base.is_some() => Ty::Class(c.base.clone().unwrap()),
                    _ => Ty::Named(b.into()),
                };
                Value::Type(Rc::new(ty))
            }
            None => Value::Null,
        },
        "ispublic" | "isserial" | "isserializable" | "isvisible" => Value::Bool(true),
        "isenum" => Value::Bool(matches!(**t, Ty::Enum(_))),
        "isarray" => Value::Bool(matches!(**t, Ty::Array(_))),
        "isvaluetype" => Value::Bool(t.is_value_type() || kind('v')),
        "isprimitive" => Value::Bool(matches!(**t, Ty::Bool | Ty::Char | Ty::Byte | Ty::SByte | Ty::Short | Ty::UShort | Ty::Int | Ty::UInt | Ty::Long | Ty::ULong | Ty::Single | Ty::Double)),
        "isclass" => Value::Bool(!t.is_value_type() && !kind('v') && !kind('i')),
        "isgenerictype" => Value::Bool(matches!(**t, Ty::List(_) | Ty::Dictionary(_) | Ty::Nullable(_) | Ty::Generic(..))),
        "isinterface" => Value::Bool(kind('i')),
        "isabstract" => Value::Bool(kind('a') || kind('i')),
        "issealed" => Value::Bool(t.is_value_type() || matches!(**t, Ty::String) || kind('s') || kind('v')),
        "underlyingsystemtype" => Value::Type(t.clone()),
        "generictypearguments" => Value::array(match &**t {
            Ty::List(x) | Ty::Nullable(x) => vec![Value::Type(x.clone())],
            Ty::Dictionary(kv) => vec![Value::Type(Rc::new(kv.0.clone())), Value::Type(Rc::new(kv.1.clone()))],
            Ty::Generic(_, a) => a.iter().map(|x| Value::Type(Rc::new(x.clone()))).collect(),
            _ => vec![],
        }),
        "assemblyqualifiedname" => Value::string(format!("{full}, rustyshell")),
        "assembly" => Value::native(crate::dotnet::AssemblyObj),
        "implementedinterfaces" => match &**t {
            Ty::Class(c) => Value::array(c.interfaces.iter().map(|i| Value::Type(Rc::new(Ty::Named(i.clone())))).collect()),
            _ => Value::array(vec![]),
        },
        _ => return None,
    })
}

/// One object acts as a list with itself as the only element.
fn index_single(o: &Value, i: &Value) -> R<Value> {
    if i.is_null() {
        return throw("System.Management.Automation.RuntimeException", "Index operation failed; the array index evaluated to null.", "NullArrayIndex", "InvalidOperation", Value::Null);
    }
    Ok(if matches!(i.as_i64(), Some(0 | -1)) { o.clone() } else { Value::Null })
}

// ---- errors ---------------------------------------------------------------------

/// Error raised by a .NET-style method; the caller adds the method name.
pub fn net_err<T>(ty: &str, msg: impl AsRef<str>) -> R<T> {
    throw(ty, msg, ty.rsplit('.').next().unwrap(), "NotSpecified", Value::Null)
}
pub fn range_err<T>(name: &str, what: &str) -> R<T> {
    net_err("System.ArgumentOutOfRangeException", format!("{what} (Parameter '{name}')"))
}

/// Wraps host failures the way method calls report them.
fn wrap_call(r: R<Value>, name: &str, args: &[Value]) -> R<Value> {
    let argc = args.len();
    let Err(Flow::Throw(e)) = &r else { return r };
    if let Some(x) = argument_error(e, name, args) {
        return Err(x);
    }
    let tn = e.exception.type_name();
    if e.fatal.get() || e.leave.get() != 0 || &*tn != "System.Management.Automation.PSInvalidOperationException" && tn.starts_with("System.Management.Automation.") || e.pos.borrow().is_some() {
        return r;
    }
    Err(invocation_error(e, name, argc))
}

/// The error of a method that threw `e`.
pub fn invocation_error(e: &ErrorRecord, name: &str, argc: usize) -> Flow {
    let tn = e.exception.type_name();
    let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"{name}\" with \"{argc}\" argument(s): \"{}\"", e.exception_message()));
    x.inner = Some(e.exception.clone());
    Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), tn.rsplit('.').next().unwrap(), "NotSpecified", Value::Null)))
}

/// A failed conversion of an argument names the parameter.
fn argument_error(e: &ErrorRecord, name: &str, args: &[Value]) -> Option<Flow> {
    if e.fatal.get() || e.pos.borrow().is_some() || !e.id.starts_with("InvalidCast") {
        return None;
    }
    let msg = e.exception_message();
    let (shown, rest) = msg.strip_prefix("Cannot convert value \"")?.split_once("\" to type \"")?;
    let (ty, _) = rest.split_once('"')?;
    let i = args.iter().position(|a| *a.to_string_lossy() == *shown)?;
    let l = name.to_ascii_lowercase();
    let param = match (l.as_str(), i) {
        ("substring" | "remove" | "insert", 0) => "startIndex",
        ("substring", 1) => "length",
        ("remove", 1) => "count",
        ("padleft" | "padright", 0) => "totalWidth",
        ("round" | "abs" | "floor" | "ceiling" | "truncate", 0) => "a",
        ("sqrt" | "exp" | "log" | "log10", 0) => "d",
        ("round", 1) => "digits",
        ("pow", 0) => "x",
        ("pow", 1) => "y",
        ("max" | "min", 0) => "val1",
        ("max" | "min", 1) => "val2",
        ("tostring", 0) => "format",
        ("removeat" | "insertrange" | "getrange", 0) => "index",
        (".ctor", 0) if ty == "System.Int64" => "ticks",
        _ => "value",
    };
    // Integers are read as Int64 here, where .NET mostly takes Int32.
    let (msg, ty) = if ty == "System.Int64" && !l.ends_with("ticks") && param != "ticks" { (msg.replace("System.Int64", "System.Int32"), "System.Int32") } else { (msg.to_string(), ty) };
    let mut x = Exception::new("System.Management.Automation.MethodException", &format!("Cannot convert argument \"{param}\", with value: \"{shown}\", for \"{name}\" to type \"{ty}\": \"{msg}\""));
    x.inner = crate::error::cast_cause(e);
    Some(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "MethodArgumentConversionInvalidCastArgument", "NotSpecified", Value::Null))))
}

/// Errors of a script block that a method called.
fn callback_error(e: Flow, name: &str, argc: usize) -> Flow {
    match e {
        Flow::Throw(e) => invocation_error(&e, name, argc),
        e => e,
    }
}

fn no_method<T>(ty: &str, name: &str) -> R<T> {
    throw(
        "System.Management.Automation.RuntimeException",
        format!("Method invocation failed because [{ty}] does not contain a method named '{name}'."),
        "MethodNotFound",
        "InvalidOperation",
        Value::Null,
    )
}
pub fn no_overload<T>(name: &str, argc: usize) -> R<T> {
    throw(
        "System.Management.Automation.MethodException",
        format!("Cannot find an overload for \"{name}\" and the argument count: \"{argc}\"."),
        "MethodCountCouldNotFindBest",
        "NotSpecified",
        Value::Null,
    )
}

/// Collects method output: only `return` values pass.
struct MethodSink(Vec<Value>);
impl Sink for MethodSink {
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        if sh.state.returning {
            self.0.push(v);
        }
        Ok(())
    }
}

impl Shell {
    // ---- properties ---------------------------------------------------------

    pub fn get_member(&mut self, o: &Value, n: &str) -> R<Value> {
        // Notes on custom objects are by far the most common case.
        if let Value::Obj(x) = o {
            if let Some(Member::Note(v) | Member::Prop(v)) = x.members.borrow().get(n) {
                return Ok(v.clone());
            }
        }
        if let Some(v) = self.try_member(o, n)? {
            return Ok(v);
        }
        if o.is_null() {
            if self.strict() >= 2 {
                return throw("System.Management.Automation.PropertyNotFoundException", format!("The property '{n}' cannot be found on this object. Verify that the property exists."), "PropertyNotFoundStrict", "NotSpecified", Value::Null);
            }
            return Ok(if n.eq_ignore_ascii_case("Count") || n.eq_ignore_ascii_case("Length") { Value::Int(0) } else { Value::Null });
        }
        // `$list.Name` collects the property of every element.
        if let Some(items) = o.enumerate() {
            let mut found = false;
            let mut out = Vec::new();
            for x in &items {
                let r = match x.enumerate() {
                    Some(_) => Some(self.get_member(x, n)?).filter(|v| !v.is_null()),
                    None => self.try_member(x, n)?,
                };
                if let Some(v) = r {
                    found = true;
                    match v {
                        Value::Array(a) => out.extend(a.items.borrow().iter().cloned()),
                        v => out.push(v),
                    }
                }
            }
            if found {
                return Ok(match out.len() {
                    1 => out.pop().unwrap(),
                    _ => Value::array(out),
                });
            }
            if self.strict() >= 2 {
                return throw("System.Management.Automation.PropertyNotFoundException", format!("The property '{n}' cannot be found on this object. Verify that the property exists."), "PropertyNotFoundStrict", "NotSpecified", Value::Null);
            }
            return Ok(Value::Null);
        }
        if n.eq_ignore_ascii_case("Count") || n.eq_ignore_ascii_case("Length") {
            return Ok(Value::Int(1));
        }
        if self.strict() >= 2 {
            return throw("System.Management.Automation.PropertyNotFoundException", format!("The property '{n}' cannot be found on this object. Verify that the property exists."), "PropertyNotFoundStrict", "NotSpecified", Value::Null);
        }
        Ok(Value::Null)
    }

    fn eval_member(&mut self, me: &Value, m: Member) -> R<Option<Value>> {
        Ok(Some(match m {
            Member::Note(v) | Member::Prop(v) => v,
            Member::Alias(a) => return self.try_member(me, &a),
            Member::Script { get: Some(g), .. } => self.call_script_method(&g, me, &[])?,
            Member::Script { .. } => Value::Null,
            Member::PropertySet(p) => Value::array(p.iter().cloned().map(Value::Str).collect()),
            Member::Method(b) => Value::Block(b),
        }))
    }

    /// Property lookup without member enumeration. `None` if there is none.
    pub fn try_member(&mut self, o: &Value, n: &str) -> R<Option<Value>> {
        match o {
            Value::Null | Value::Empty => return Ok(None),
            Value::Obj(x) => {
                let m = x.members.borrow().get(n).cloned();
                if let Some(m) = m {
                    return self.eval_member(o, m);
                }
                let b = x.base.borrow().clone();
                // Views of the object itself, not of what it wraps.
                let own = n.len() > 5 && n.as_bytes()[..2].eq_ignore_ascii_case(b"ps") && (n.eq_ignore_ascii_case("PSObject") || n.eq_ignore_ascii_case("PSTypeNames"));
                if !b.is_null() && !own {
                    if let Some(v) = self.try_member(&b, n)? {
                        return Ok(Some(v));
                    }
                }
            }
            Value::Hash(h) => {
                if let Some(v) = h.get_str(n) {
                    return Ok(Some(v));
                }
            }
            Value::Native(x) => {
                if let Some(m) = x.extra(n) {
                    return self.eval_member(o, m);
                }
                if let Some(v) = x.get(n) {
                    return Ok(Some(v));
                }
                if let Some(p) = x.downcast::<PropInfo>() {
                    if n.eq_ignore_ascii_case("Value") {
                        return self.try_member(&p.of.clone(), &p.name.clone()).map(|v| Some(v.unwrap_or(Value::Null)));
                    }
                    if n.eq_ignore_ascii_case("TypeNameOfValue") {
                        let v = self.try_member(&p.of.clone(), &p.name.clone())?.unwrap_or(Value::Null);
                        return Ok(Some(Value::Str(if v.is_null() { "System.Object".into() } else { v.type_name() })));
                    }
                }
                // Properties that need the interpreter are `get_` methods.
                match x.call(self, o, &format!("get_{n}"), &[]) {
                    Some(Ok(v)) => return Ok(Some(v)),
                    Some(Err(e)) if x.foreign() => return Err(e),
                    _ => {}
                }
            }
            _ => {}
        }
        if let Some(v) = core_prop(o, n) {
            return Ok(Some(v));
        }
        if n.len() > 5 && n.as_bytes()[0] | 32 == b'p' && n.as_bytes()[1] | 32 == b's' {
            match n.to_ascii_lowercase().as_str() {
                "psobject" => return Ok(Some(Value::native(PsView(o.clone())))),
                "pstypenames" => return Ok(Some(Value::native(TypeNames(o.clone())))),
                "psbase" | "psadapted" | "psextended" => return Ok(Some(o.unwrap_base())),
                _ => {}
            }
        }
        // Members added with Update-TypeData.
        if !self.state.type_data.is_empty() {
            for t in o.type_names() {
                let m = self.state.type_data.get(&t.to_ascii_lowercase()).and_then(|m| m.get(n).cloned());
                if let Some(m) = m {
                    return self.eval_member(o, m);
                }
            }
        }
        Ok(None)
    }

    /// Names for the default display: members of the type come last.
    pub fn shown_names(&mut self, v: &Value) -> R<Vec<Rc<str>>> {
        let mut n = self.prop_names(v)?;
        if type_first(v) && !self.state.type_data.is_empty() {
            let k = n.len().saturating_sub(static_props(v).len());
            let at = added_props(v).min(n.len() - k);
            n[at..].rotate_left(k);
        }
        Ok(n)
    }

    pub fn prop_names(&mut self, v: &Value) -> R<Vec<Rc<str>>> {
        let mut p: Vec<Rc<str>> = static_props(v).into_iter().map(|p| p.0).collect();
        if !self.state.type_data.is_empty() {
            let mut extra: Vec<Rc<str>> = Vec::new();
            for t in v.type_names().into_iter().rev() {
                if let Some(m) = self.state.type_data.get(&t.to_ascii_lowercase()) {
                    for (n, m) in &m.0 {
                        if !matches!(m, Member::Method(_) | Member::PropertySet(_)) && !p.iter().chain(&extra).any(|x| eq_ci(x, n)) {
                            extra.push(n.clone());
                        }
                    }
                }
            }
            if type_first(v) {
                let mut own = p.split_off(added_props(v).min(p.len()));
                p.append(&mut extra);
                p.append(&mut own);
                return Ok(p);
            }
            p.append(&mut extra);
        }
        Ok(p)
    }

    /// Names from type data that `w` matches: base types first, and in each
    /// type the properties of its sets before the others.
    pub fn type_props(&self, v: &Value, w: &crate::text::Wildcard) -> Vec<Rc<str>> {
        let mut o: Vec<Rc<str>> = Vec::new();
        if self.state.type_data.is_empty() {
            return o;
        }
        for t in v.type_names().into_iter().rev() {
            let Some(m) = self.state.type_data.get(&t.to_ascii_lowercase()) else { continue };
            for (n, m) in &m.0 {
                if let (Member::PropertySet(p), true) = (m, w.is_match(n)) {
                    o.extend(p.iter().cloned());
                }
            }
            o.extend(m.0.iter().filter(|(n, m)| !matches!(m, Member::Method(_) | Member::PropertySet(_)) && w.is_match(n)).map(|(n, _)| n.clone()));
        }
        o
    }

    /// Property sets that type data defines for `v`.
    pub fn prop_sets(&self, v: &Value) -> Vec<(Rc<str>, Rc<Vec<Rc<str>>>)> {
        let mut o: Vec<(Rc<str>, Rc<Vec<Rc<str>>>)> = Vec::new();
        if !self.state.type_data.is_empty() {
            for t in v.type_names() {
                if let Some(m) = self.state.type_data.get(&t.to_ascii_lowercase()) {
                    for (n, m) in &m.0 {
                        if let (Member::PropertySet(p), false) = (m, o.iter().any(|x| eq_ci(&x.0, n))) {
                            o.push((n.clone(), p.clone()));
                        }
                    }
                }
            }
        }
        o
    }

    /// Target of an alias property.
    pub fn alias_target(&self, v: &Value, n: &str) -> Option<Rc<str>> {
        let own = match v {
            Value::Obj(o) => o.members.borrow().get(n).cloned(),
            Value::Native(x) => x.extra(n),
            _ => None,
        };
        match own.or_else(|| self.type_member(v, n)) {
            Some(Member::Alias(a)) => Some(a),
            _ => None,
        }
    }

    pub fn member_kind(&self, v: &Value, n: &str) -> &'static str {
        if let Some(p) = static_props(v).into_iter().find(|p| eq_ci(&p.0, n)) {
            return p.1;
        }
        match self.type_member(v, n) {
            Some(Member::Note(_)) => "NoteProperty",
            Some(Member::Alias(_)) => "AliasProperty",
            Some(Member::PropertySet(_)) => "PropertySet",
            _ => "ScriptProperty",
        }
    }

    /// Member added to the type of a value with `Update-TypeData`.
    pub fn type_member(&self, v: &Value, n: &str) -> Option<Member> {
        if self.state.type_data.is_empty() {
            return None;
        }
        v.type_names().iter().find_map(|t| self.state.type_data.get(&t.to_ascii_lowercase()).and_then(|m| m.get(n).cloned()))
    }

    /// Method names, their member type and a signature.
    pub fn method_names(&self, v: &Value) -> Vec<(String, &'static str, String)> {
        let mut o: Vec<(String, &'static str, String)> = Vec::new();
        let mut add = |n: &str, k: &'static str, d: String| {
            if !o.iter().any(|x| x.0.eq_ignore_ascii_case(n)) {
                o.push((n.to_string(), k, d));
            }
        };
        if let Value::Obj(x) = v {
            for (n, m) in &x.members.borrow().0 {
                if let Member::Method(_) = m {
                    add(n, "ScriptMethod", format!("System.Object {n}();"));
                }
            }
            if let Some(c) = &x.class {
                for d in c.chain() {
                    for m in d.methods.iter().filter(|m| !m.hidden && !m.is_static && !m.name.eq_ignore_ascii_case(&d.name)) {
                        let p: Vec<String> = m.params.iter().map(|p| format!("{} {}", p.2.display_name(), p.0)).collect();
                        add(&m.name, "Method", format!("{} {}({})", m.ret.display_name(), m.name, p.join(", ")));
                    }
                }
            }
        }
        if !self.state.type_data.is_empty() {
            for t in v.type_names() {
                for (n, m) in self.state.type_data.get(&t.to_ascii_lowercase()).iter().flat_map(|m| &m.0) {
                    if let Member::Method(_) = m {
                        add(n, "ScriptMethod", format!("System.Object {n}();"));
                    }
                }
            }
        }
        if let Value::Native(x) = v {
            if let Some(m) = &*x.0.extra.borrow() {
                for (n, m) in &m.0 {
                    if let Member::Method(_) = m {
                        add(n, "ScriptMethod", format!("System.Object {n}();"));
                    }
                }
            }
            for (n, k, d) in x.member_defs().unwrap_or_default() {
                if k != "Property" {
                    add(&n, k, d);
                }
            }
            for n in x.methods() {
                add(n, "Method", format!("{n}()"));
            }
        }
        for n in core_methods(v) {
            add(n, "Method", format!("{n}()"));
        }
        if matches!(v, Value::Native(x) if x.foreign()) {
            return o;
        }
        for n in ["Equals", "GetHashCode", "GetType", "ToString"] {
            add(n, "Method", match n {
                "Equals" => "bool Equals(System.Object obj)".into(),
                "GetHashCode" => "int GetHashCode()".into(),
                "GetType" => "type GetType()".into(),
                _ => "string ToString()".into(),
            });
        }
        o
    }

    fn add_member_info(&mut self, of: &Value, m: &Value) -> R<()> {
        let (n, member) = match m {
            Value::Native(x) if x.downcast::<PropInfo>().is_some() => {
                let p = x.downcast::<PropInfo>().unwrap();
                (p.name.clone(), Member::Note(self.get_member(&p.of.clone(), &p.name.clone())?))
            }
            Value::Obj(x) => {
                let n = x.note("Name").map(|v| v.to_str()).unwrap_or_default_str();
                let block = |k: &str| match x.note(k) {
                    Some(Value::Block(b)) => Some(b),
                    _ => None,
                };
                let t = m.type_name();
                let mb = if t.ends_with("PSScriptProperty") {
                    Member::Script { get: block("GetterScript"), set: block("SetterScript") }
                } else if t.ends_with("PSScriptMethod") {
                    match block("Script") {
                        Some(b) => Member::Method(b),
                        None => return Ok(()),
                    }
                } else if t.ends_with("PSAliasProperty") {
                    Member::Alias(x.note("ReferencedMemberName").map(|v| v.to_str()).unwrap_or_default_str())
                } else {
                    Member::Note(x.note("Value").unwrap_or(Value::Null))
                };
                (n, mb)
            }
            _ => return Ok(()),
        };
        self.attach_member(of, &n, member);
        Ok(())
    }

    /// Adds a member to an object. Values that cannot carry members are
    /// returned wrapped.
    pub fn attach_member(&mut self, of: &Value, n: &str, m: Member) -> Value {
        match of {
            Value::Obj(o) => {
                o.members.borrow_mut().set(n.into(), m);
                of.clone()
            }
            Value::Native(x) => {
                x.set_extra(n, m);
                of.clone()
            }
            v => {
                let o = PsObject::custom();
                *o.base.borrow_mut() = v.clone();
                o.members.borrow_mut().set(n.into(), m);
                Value::Obj(Rc::new(o))
            }
        }
    }

    pub fn set_member(&mut self, o: &Value, n: &str, v: Value) -> R<()> {
        match o {
            Value::Obj(x) => {
                let m = x.members.borrow().get(n).cloned();
                match m {
                    Some(Member::Note(_)) => {
                        x.members.borrow_mut().set(n.into(), Member::Note(v));
                        return Ok(());
                    }
                    Some(Member::Prop(_)) => {
                        let v = match &x.class {
                            Some(c) => self.check_prop(c, n, v)?,
                            None => v,
                        };
                        x.members.borrow_mut().set(n.into(), Member::Prop(v));
                        return Ok(());
                    }
                    Some(Member::Alias(a)) => return self.set_member(o, &a, v),
                    Some(Member::Script { set: Some(s), .. }) => {
                        self.call_script_method(&s, o, &[v])?;
                        return Ok(());
                    }
                    Some(Member::Script { set: None, .. }) => {
                        return throw("System.Management.Automation.SetValueException", format!("Set accessor for property \"{n}\" is unavailable."), "SetWithoutSetterFromScriptBlock", "InvalidOperation", Value::Null)
                    }
                    _ => {}
                }
                let b = x.base.borrow().clone();
                if !b.is_null() {
                    return self.set_member(&b, n, v);
                }
            }
            Value::Hash(h) => {
                h.set(Value::str(n), v);
                return Ok(());
            }
            Value::Native(x) => {
                match x.extra(n) {
                    Some(Member::Note(_)) => {
                        x.set_extra(n, Member::Note(v));
                        return Ok(());
                    }
                    Some(Member::Script { set: Some(s), .. }) => {
                        self.call_script_method(&s, o, &[v])?;
                        return Ok(());
                    }
                    Some(Member::Alias(a)) => return self.set_member(o, &a, v),
                    _ => {}
                }
                if let Some(p) = x.downcast::<PropInfo>() {
                    if n.eq_ignore_ascii_case("Value") {
                        return self.set_member(&p.of.clone(), &p.name.clone(), v);
                    }
                }
                if let Some(r) = x.set(n, &v) {
                    return r.or_else(|e| match e {
                        Flow::Throw(e) if !x.foreign() && (!e.exception.type_name().starts_with("System.Management.Automation.") || &*e.exception.type_name() == "System.Management.Automation.PSInvalidCastException") => {
                            let mut w = Exception::new("System.Management.Automation.SetValueInvocationException", &format!("Exception setting \"{n}\": \"{}\"", e.exception_message()));
                            w.inner = Some(e.exception.clone());
                            Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(w), "ExceptionWhenSetting", "NotSpecified", Value::Null))))
                        }
                        e => Err(e),
                    });
                }
                if x.get(n).is_some() {
                    return throw("System.Management.Automation.SetValueException", format!("'{n}' is a ReadOnly property."), "PropertyAssignmentException", "InvalidOperation", Value::Null);
                }
            }
            Value::Array(a) => {
                if n.eq_ignore_ascii_case("Capacity") {
                    return Ok(());
                }
                // Assignment reaches every element that has the property.
                let items = a.items.borrow().clone();
                let mut any = false;
                for x in &items {
                    if self.try_member(x, n)?.is_some() {
                        self.set_member(x, n, v.clone())?;
                        any = true;
                    }
                }
                if any {
                    return Ok(());
                }
            }
            Value::Null | Value::Empty => {
                return throw("System.Management.Automation.RuntimeException", format!("The property '{n}' cannot be found on this object. Verify that the property exists and can be set."), "PropertyNotFound", "InvalidOperation", Value::Null);
            }
            _ => {}
        }
        if !self.state.type_data.is_empty() {
            for t in o.type_names() {
                if let Some(Member::Script { set: Some(s), .. }) = self.state.type_data.get(&t.to_ascii_lowercase()).and_then(|m| m.get(n).cloned()) {
                    self.call_script_method(&s, o, &[v])?;
                    return Ok(());
                }
            }
        }
        if core_prop(o, n).is_some() {
            return throw("System.Management.Automation.RuntimeException", format!("'{n}' is a ReadOnly property."), "PropertyAssignmentException", "InvalidOperation", Value::Null);
        }
        let m = format!("The property '{n}' cannot be found on this object. Verify that the property exists and can be set.");
        if matches!(o, Value::Obj(x) if x.class.is_none() && matches!(o.unwrap_base(), Value::Obj(_))) {
            return throw("System.Management.Automation.SetValueInvocationException", format!("Exception setting \"{n}\": \"{m}\""), "ExceptionWhenSetting", "NotSpecified", Value::Null);
        }
        throw("System.Management.Automation.RuntimeException", m, "PropertyAssignmentException", "InvalidOperation", Value::Null)
    }

    /// Converts and validates a value for a class property.
    fn check_prop(&mut self, c: &Rc<ClassDef>, n: &str, v: Value) -> R<Value> {
        for d in c.chain() {
            if let Some(i) = d.props.iter().position(|p| eq_ci(&p.name, n)) {
                let p = &d.props[i];
                let v = match self.convert_assign(&v, &p.ty) {
                    Ok(v) => v,
                    Err(Flow::Throw(e)) => {
                        let mut w = Exception::new("System.Management.Automation.SetValueInvocationException", &format!("Exception setting \"{}\": \"{}\"", p.name, e.exception_message()));
                        w.inner = Some(e.exception.clone());
                        return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(w), "ExceptionWhenSetting", "NotSpecified", Value::Null))));
                    }
                    Err(e) => return Err(e),
                };
                if !p.validate.is_empty() {
                    if let Err(e) = self.run_validate("", &v, &p.validate, true) {
                        let Flow::Throw(e) = e else { return Err(e) };
                        let m = e.exception_message();
                        let m = m.strip_prefix("Cannot validate argument on parameter ''. ").unwrap_or(&m);
                        let mut w = Exception::new("System.Management.Automation.SetValueInvocationException", &format!("Exception setting \"{}\": \"{m}\"", p.name));
                        w.inner = Some(e.exception.clone());
                        return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(w), "ExceptionWhenSetting", "NotSpecified", Value::Null))));
                    }
                }
                return Ok(v);
            }
        }
        Ok(v)
    }

    // ---- indexing -------------------------------------------------------------

    pub fn index(&mut self, o: &Value, i: &Value) -> R<Value> {
        if let (Value::Native(x), Value::Array(ix)) = (o, i) {
            if let Some(r) = x.index_many(&ix.items.borrow()) {
                return r;
            }
        }
        if let (Value::Array(a), Value::Array(ix)) = (o, i) {
            let (items, ix) = (a.items.borrow(), ix.items.borrow());
            let picked: Option<Vec<Value>> = ix.iter().map(|k| if let Value::Int(k) = k { usize::try_from(*k).ok().and_then(|k| items.get(k)).cloned() } else { None }).collect();
            if let Some(v) = picked {
                return Ok(Value::array(v));
            }
        }
        // Several indexes select several elements.
        if let Value::Array(ix) = i {
            if let Some(v) = o.as_native::<crate::dotnet::MdArray>() {
                return v.at(i);
            }
            if !matches!(o, Value::Array(_) | Value::Str(_) | Value::Hash(_) | Value::Obj(_) | Value::Native(_) | Value::Null | Value::Empty) {
                return Ok(Value::Null);
            }
            if !matches!(o, Value::Hash(h) if h.contains(i)) {
                let ix = ix.items.borrow().clone();
                let mut out = Vec::with_capacity(ix.len());
                for x in &ix {
                    let v = self.index(o, x)?;
                    // Out-of-range elements are skipped for arrays.
                    if !(v.is_null() && matches!(o, Value::Array(_) | Value::Str(_)) && self.out_of_range(o, x)) {
                        out.push(v);
                    }
                }
                return Ok(Value::array(out));
            }
        }
        match o {
            Value::Array(a) => {
                let n = match i {
                    Value::Int(n) => *n as i64,
                    // Text that is no number selects nothing.
                    v => match self.convert(v, &Ty::Int) {
                        Ok(Value::Int(n)) => n as i64,
                        _ => return Ok(Value::Null),
                    },
                };
                let items = a.items.borrow();
                let k = if n < 0 { n + items.len() as i64 } else { n };
                if let Some(v) = usize::try_from(k).ok().and_then(|k| items.get(k)) {
                    return Ok(v.clone());
                }
                if self.strict() >= 3 || a.kind != ArrKind::Array {
                    return if a.kind == ArrKind::Array {
                        throw("System.IndexOutOfRangeException", "Index was outside the bounds of the array.", "System.IndexOutOfRangeException", "OperationStopped", Value::Null)
                    } else if self.strict() >= 3 {
                        throw("System.ArgumentOutOfRangeException", "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')", "System.ArgumentOutOfRangeException", "OperationStopped", Value::Null)
                    } else {
                        Ok(Value::Null)
                    };
                }
                Ok(Value::Null)
            }
            Value::Hash(h) => {
                // An integer is a position in an ordered dictionary.
                if !(h.kind == HashKind::Ordered && matches!(i, Value::Int(_))) {
                    if let Some(v) = h.get(i) {
                        return Ok(v);
                    }
                }
                if h.kind == HashKind::Ordered {
                    if let Value::Int(n) = i {
                        let m = h.map.borrow();
                        let k = if *n < 0 { *n as i64 + m.len() as i64 } else { *n as i64 };
                        return Ok(usize::try_from(k).ok().and_then(|k| m.get_index(k).map(|e| e.1.clone())).unwrap_or(Value::Null));
                    }
                }
                if let Some(kv) = &h.kv {
                    // Typed dictionaries convert the key first.
                    if let Ok(k) = self.convert(i, &kv.0.clone()) {
                        if let Some(v) = h.get(&k) {
                            return Ok(v);
                        }
                    }
                }
                Ok(Value::Null)
            }
            Value::Str(s) => {
                let Value::Int(n) = self.convert(i, &Ty::Int)? else { return Ok(Value::Null) };
                let len = str_len(s) as i64;
                let k = if n < 0 { n as i64 + len } else { n as i64 };
                if k < 0 || k >= len {
                    return Ok(Value::Null);
                }
                if s.is_ascii() {
                    return Ok(Value::Char(s.as_bytes()[k as usize] as char));
                }
                Ok(s.encode_utf16().nth(k as usize).and_then(|u| char::from_u32(u as u32)).map_or(Value::Char('\u{fffd}'), Value::Char))
            }
            Value::Null | Value::Empty => throw("System.Management.Automation.RuntimeException", "Cannot index into a null array.", "NullArray", "InvalidOperation", Value::Null),
            Value::Native(x) => {
                if let Some(v) = x.index(i) {
                    return Ok(v);
                }
                if let Some(items) = x.enumerate() {
                    return self.index(&Value::array(items), i);
                }
                index_single(o, i)
            }
            Value::Obj(x) => {
                let b = x.base.borrow().clone();
                if x.class.is_none() && !b.is_null() || b.enumerate().is_some() || matches!(b, Value::Hash(_)) {
                    return self.index(&b, i);
                }
                index_single(o, i)
            }
            v => index_single(v, i),
        }
    }

    fn out_of_range(&self, o: &Value, i: &Value) -> bool {
        let len = match o {
            Value::Array(a) => a.items.borrow().len() as i64,
            Value::Str(s) => str_len(s) as i64,
            _ => return false,
        };
        i.as_i64().is_some_and(|i| i >= len || i < -len)
    }

    pub fn set_index(&mut self, o: &Value, i: &Value, v: Value) -> R<()> {
        match o {
            Value::Array(a) => {
                let v = if matches!(a.elem, Ty::Object) { v } else { self.convert(&v, &a.elem.clone())? };
                if let Value::Array(x) = i {
                    let t: Vec<String> = x.items.borrow().iter().map(|v| v.to_string_lossy()).collect();
                    return runtime(format!("Array assignment to [{}] failed because assignment to slices is not supported.", t.join(",")), "ArraySliceAssignmentFailed");
                }
                let Value::Int(n) = self.convert(i, &Ty::Int)? else { return Ok(()) };
                let mut items = a.items.borrow_mut();
                let len = items.len();
                let k = if n < 0 { n as i64 + len as i64 } else { n as i64 };
                match usize::try_from(k).ok().filter(|k| *k < len) {
                    Some(k) => {
                        items[k] = v;
                        Ok(())
                    }
                    None if a.kind == ArrKind::Array => throw("System.IndexOutOfRangeException", "Index was outside the bounds of the array.", "System.IndexOutOfRangeException", "OperationStopped", Value::Null),
                    None => throw("System.ArgumentOutOfRangeException", "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')", "System.ArgumentOutOfRangeException", "OperationStopped", Value::Null),
                }
            }
            Value::Hash(h) => {
                if i.is_null() {
                    return throw("System.Management.Automation.RuntimeException", "Index operation failed; the array index evaluated to null.", "NullArrayIndex", "InvalidOperation", Value::Null);
                }
                if h.kind == HashKind::Ordered {
                    if let Value::Int(n) = i {
                        if !h.contains(i) {
                            let mut m = h.map.borrow_mut();
                            if let Some((_, x)) = m.get_index_mut(*n as usize) {
                                *x = v;
                                return Ok(());
                            }
                            return throw("System.ArgumentOutOfRangeException", "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')", "System.ArgumentOutOfRangeException", "OperationStopped", Value::Null);
                        }
                    }
                }
                let (k, v) = match &h.kv {
                    Some(kv) => (self.convert(i, &kv.0.clone())?, self.convert(&v, &kv.1.clone())?),
                    None => (i.clone(), v),
                };
                h.set(k, v);
                if h.kind == HashKind::SortedDictionary {
                    sort_keys(h);
                }
                Ok(())
            }
            Value::Native(x) => match (if let Value::Array(ix) = i { x.set_index_many(&ix.items.borrow(), &v) } else { None }).or_else(|| x.set_index(i, &v)) {
                Some(r) => r,
                None => runtime(format!("Unable to index into an object of type \"{}\".", o.type_name()), "CannotIndex"),
            },
            Value::Obj(x) if !x.base.borrow().is_null() => {
                let b = x.base.borrow().clone();
                self.set_index(&b, i, v)
            }
            Value::Null | Value::Empty => runtime("Cannot index into a null array.", "NullArray"),
            _ => runtime(format!("Unable to index into an object of type \"{}\".", o.type_name()), "CannotIndex"),
        }
    }

    // ---- methods ----------------------------------------------------------------

    /// Runs a script method or property accessor with `$this` set.
    pub fn call_script_method(&mut self, sb: &Rc<ScriptBlock>, this: &Value, args: &[Value]) -> R<Value> {
        self.enter()?;
        let parent = self.home_of(sb);
        let old = std::mem::replace(&mut self.scope, Scope::new(ScopeKind::Function, Some(parent)));
        self.scope.put(self.syms.this, this.clone());
        self.scope.put(self.syms.under, this.clone());
        self.scope.put(self.syms.args, Value::array(args.to_vec()));
        let r = self.call_block_with(sb, None, args);
        self.scope = old;
        self.depth -= 1;
        r
    }

    pub fn call_member(&mut self, o: &Value, n: &str, a: &[Value]) -> R<Value> {
        if o.is_null() {
            if matches!((n.to_ascii_lowercase().as_str(), a.first()), ("foreach" | "where" | "psforeach" | "pswhere", Some(Value::Block(_)))) {
                return Ok(Value::array(vec![]));
            }
            return runtime("You cannot call a method on a null-valued expression.", "InvokeMethodOnNull");
        }
        match self.dispatch(o, n, a)? {
            Some(v) => Ok(v),
            None => {
                // Methods apply to the elements of a collection.
                if let Some(items) = o.enumerate() {
                    if !items.is_empty() {
                        let mut out = Vec::new();
                        for x in &items {
                            match self.call_member(x, n, a)? {
                                Value::Empty => {}
                                v => out.extend(v.enumerate().unwrap_or_else(|| vec![v])),
                            }
                        }
                        return Ok(Value::from_output(out));
                    }
                }
                let known = self.method_names(o).iter().any(|m| m.0.eq_ignore_ascii_case(n));
                if known {
                    no_overload(n, a.len())
                } else {
                    no_method(&o.type_name(), n)
                }
            }
        }
    }

    /// Runs a method if the value has one with that name.
    fn dispatch(&mut self, o: &Value, n: &str, a: &[Value]) -> R<Option<Value>> {
        match o {
            Value::Obj(x) => {
                let m = x.members.borrow().get(n).cloned();
                if let Some(Member::Method(sb)) = m {
                    return self.call_script_method(&sb, o, a).map(Some);
                }
                if x.class.is_some() {
                    if let Some(v) = self.call_class_method(o, n, a)? {
                        return Ok(Some(v));
                    }
                }
                let b = x.base.borrow().clone();
                if !b.is_null() {
                    if let Some(v) = self.dispatch(&b, n, a)? {
                        return Ok(Some(v));
                    }
                }
            }
            Value::Native(x) => {
                if let Some(Member::Method(sb)) = x.extra(n) {
                    return self.call_script_method(&sb, o, a).map(Some);
                }
                if let Some(r) = x.call(self, o, n, a) {
                    return if x.foreign() { r } else { wrap_call(r, n, a) }.map(Some);
                }
            }
            Value::Hash(h) => {
                // `$h.block.Invoke()` is parsed as a member first, so only
                // real methods reach this point.
                if let Some(r) = self.hash_method(h, o, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Array(v) => {
                if let Some(r) = self.array_method(v, o, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Str(s) => {
                if let Some(r) = self.string_method(s, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Date(d) => {
                if let Some(r) = self.date_method(d, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Span(t) => {
                if let Some(r) = self.span_method(*t, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Block(b) => {
                if let Some(r) = self.block_method(b, o, n, a) {
                    return r.map(Some);
                }
            }
            Value::Type(t) => {
                if let Some(r) = self.type_method(t, n, a) {
                    return wrap_call(r, n, a).map(Some);
                }
            }
            Value::Enum(d, v) => {
                if n.eq_ignore_ascii_case("HasFlag") && a.len() == 1 {
                    let f = self.convert(&a[0], &Ty::Enum(d.clone()))?.as_i64().unwrap_or(0);
                    return Ok(Some(Value::Bool(v & f == f)));
                }
            }
            Value::Char(c) => {
                if n.eq_ignore_ascii_case("ToString") {
                    return Ok(Some(Value::string(c.to_string())));
                }
            }
            _ => {}
        }
        if !self.state.type_data.is_empty() {
            for t in o.type_names() {
                if let Some(Member::Method(sb)) = self.state.type_data.get(&t.to_ascii_lowercase()).and_then(|m| m.get(n).cloned()) {
                    return self.call_script_method(&sb, o, a).map(Some);
                }
            }
        }
        self.common_method(o, n, a)
    }

    fn common_method(&mut self, o: &Value, n: &str, a: &[Value]) -> R<Option<Value>> {
        let l = n.to_ascii_lowercase();
        Ok(Some(match (l.as_str(), a.len()) {
            ("gettype", 0) => Value::Type(Rc::new(match o.ty() {
                Ty::PSObject => Ty::Named("System.Management.Automation.PSCustomObject".into()),
                Ty::Type => Ty::Named("System.RuntimeType".into()),
                t => t,
            })),
            ("tostring", 0) => match o {
                Value::Double(d) => Value::string(crate::num::fmt_double(*d)),
                Value::Single(d) => Value::string(crate::num::fmt_single(*d)),
                Value::Obj(x) if x.is_plain() => Value::str(""),
                o => Value::Str(self.to_str(o)?),
            },
            ("tostring", 1 | 2) => {
                let c = a.iter().find_map(culture_arg).unwrap_or_else(current);
                let f = if culture_arg(&a[0]).is_some() || a[0].is_null() { "".into() } else { a[0].to_str() };
                match format_value(o, &f, &c) {
                    Some(Ok(s)) => Value::string(s),
                    Some(Err(e)) => return wrap_call(net_err("System.FormatException", e), n, a).map(Some),
                    None if f.is_empty() => Value::Str(self.to_str(o)?),
                    None => return Ok(None),
                }
            }
            ("equals", 1) => Value::Bool(match (o, &a[0]) {
                (Value::Str(x), Value::Str(y)) => x == y,
                (x, y) => x.type_name() == y.type_name() && ops::equals(x, y, true),
            }),
            ("gethashcode", 0) => Value::Int(hash_code(o)),
            ("compareto", 1) => {
                if a[0].is_null() {
                    return Ok(Some(Value::Int(1)));
                }
                let r = match (o, &a[0]) {
                    (Value::Str(x), y) => text::compare(x, &y.to_str(), false),
                    (x, y) => ops::compare(x, y, true)?,
                };
                Value::Int(r as i32)
            }
            // `IConvertible`, as in `(65).ToChar($null)`.
            ("toboolean" | "tochar" | "tosbyte" | "tobyte" | "toint16" | "touint16" | "toint32" | "touint32" | "toint64" | "touint64" | "tosingle" | "todouble" | "todecimal", 1) if o.is_number() || matches!(o, Value::Bool(_) | Value::Char(_)) => {
                let t = match &n[2..].to_ascii_lowercase()[..] {
                    "boolean" => Ty::Bool,
                    "char" => Ty::Char,
                    "sbyte" => Ty::SByte,
                    "byte" => Ty::Byte,
                    "int16" => Ty::Short,
                    "uint16" => Ty::UShort,
                    "int32" => Ty::Int,
                    "uint32" => Ty::UInt,
                    "int64" => Ty::Long,
                    "uint64" => Ty::ULong,
                    "single" => Ty::Single,
                    "double" => Ty::Double,
                    _ => Ty::Decimal,
                };
                self.convert(o, &t)?
            }
            ("gettypecode", 0) => crate::types::enum_value("System.TypeCode", o.type_name().rsplit('.').next().unwrap()),
            ("foreach", 1..) => return self.magic_foreach(o, a).map(Some),
            ("where", 1..) => return self.magic_where(o, a).map(Some),
            ("dispose" | "close", 0) if matches!(o, Value::Obj(_)) => Value::Empty,
            _ => return Ok(None),
        }))
    }

    /// `.ForEach({ ... })`, `.ForEach([type])`, `.ForEach('Prop')`
    fn magic_foreach(&mut self, o: &Value, a: &[Value]) -> R<Value> {
        let items = o.to_vec();
        let mut out = crate::pipeline::Collect::default();
        match &a[0] {
            Value::Block(b) => {
                for x in items {
                    self.run_block_with(b, Some(x), &a[1..], &mut out)?;
                }
            }
            Value::Type(t) => {
                for x in items {
                    out.0.push(self.convert(&x, t)?);
                }
            }
            n => {
                let n = self.to_str(n)?;
                for x in items {
                    let is_method = self.method_names(&x).iter().any(|m| m.0.eq_ignore_ascii_case(&n));
                    if a.len() > 1 && self.try_member(&x, &n)?.is_some() {
                        self.set_member(&x, &n, a[1].clone())?;
                    } else if is_method {
                        out.0.push(self.call_member(&x, &n, &a[1..])?);
                    } else {
                        out.0.push(self.get_member(&x, &n)?);
                    }
                }
            }
        }
        out.0.retain(|v| !matches!(v, Value::Empty));
        Ok(Value::list(ArrKind::List, Ty::PSObject, out.0))
    }

    /// `.Where({ ... }, 'First', 2)`
    fn magic_where(&mut self, o: &Value, a: &[Value]) -> R<Value> {
        let items = o.to_vec();
        let mode = a.get(1).map(|m| m.to_str().to_ascii_lowercase()).unwrap_or_else(|| "default".into());
        let mode = match mode.as_str() {
            "1" => "first".to_string(),
            "2" => "last".into(),
            "3" => "skipuntil".into(),
            "4" => "until".into(),
            "5" => "split".into(),
            m => m.to_string(),
        };
        let max = a.get(2).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
        let Value::Block(b) = &a[0] else { return no_overload("Where", a.len()) };
        let mut hit = Vec::new();
        let mut miss = Vec::new();
        let mut on = false;
        for x in items {
            if mode == "skipuntil" && on {
                if max == 0 || hit.len() < max {
                    hit.push(x);
                }
                continue;
            }
            let t = self.call_block_with(b, Some(x.clone()), &[])?.truthy();
            match mode.as_str() {
                "first" => {
                    if t {
                        hit.push(x);
                        if hit.len() >= max.max(1) {
                            break;
                        }
                    }
                }
                "skipuntil" => {
                    if t {
                        on = true;
                        hit.push(x);
                    }
                }
                "until" => {
                    if t || max > 0 && hit.len() >= max {
                        break;
                    }
                    hit.push(x);
                }
                "split" => {
                    if t && (max == 0 || hit.len() < max) {
                        hit.push(x)
                    } else {
                        miss.push(x)
                    }
                }
                _ => {
                    if t {
                        hit.push(x);
                        if max > 0 && hit.len() >= max && mode == "default" {
                            break;
                        }
                    }
                }
            }
        }
        if mode == "last" {
            let n = hit.len().saturating_sub(max.max(1));
            hit.drain(..n);
        }
        let list = |v| Value::list(ArrKind::List, Ty::PSObject, v);
        if mode == "split" {
            return Ok(Value::array(vec![list(hit), list(miss)]));
        }
        Ok(list(hit))
    }

    fn arg_int(&mut self, a: &[Value], i: usize) -> R<i64> {
        match a.get(i) {
            Some(Value::Int(n)) => Ok(*n as i64),
            Some(v) => Ok(self.convert(v, &Ty::Long)?.as_i64().unwrap_or(0)),
            None => Ok(0),
        }
    }
    fn arg_f64(&mut self, a: &[Value], i: usize) -> R<f64> {
        match a.get(i) {
            Some(v) => match self.convert(v, &Ty::Double)? {
                Value::Double(d) => Ok(d),
                _ => Ok(0.0),
            },
            None => Ok(0.0),
        }
    }

    // ---- strings ----------------------------------------------------------------

    fn string_method(&mut self, s: &Rc<str>, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let r: R<Option<Value>> = (|| {
            // `StringComparison` arguments ending in IgnoreCase.
            let ci = a.iter().any(|v| matches!(v, Value::Enum(d, _) if d.name.ends_with("StringComparison")) && v.to_str().ends_with("IgnoreCase")) || a.len() > 1 && a.last().is_some_and(|v| matches!(v, Value::Str(x) if x.ends_with("IgnoreCase") && x.len() > 10));
            let strs = |v: &Value| -> Vec<Rc<str>> {
                match v {
                    Value::Array(_) => v.to_vec().iter().map(|x| x.to_str()).collect(),
                    v => vec![v.to_str()],
                }
            };
            let chars = |a: &[Value]| -> Vec<char> { a.iter().flat_map(|v| strs(v)).flat_map(|s| s.chars().collect::<Vec<_>>()).collect() };
            let find = |hay: &str, pat: &str, from: usize, ci: bool| -> Option<usize> {
                if ci {
                    let (h, p) = (hay[from..].to_lowercase(), pat.to_lowercase());
                    h.find(&p).map(|i| i + from)
                } else {
                    hay[from..].find(pat).map(|i| i + from)
                }
            };
            Ok(Some(match (l.as_str(), a.len()) {
                ("substring", 1 | 2) => {
                    let len = str_len(s) as i64;
                    let st = self.arg_int(a, 0)?;
                    if st < 0 {
                        return range_err("startIndex", "startIndex cannot be less than zero.");
                    }
                    if st > len {
                        return range_err("startIndex", "startIndex cannot be larger than length of string.");
                    }
                    let n = if a.len() == 2 { self.arg_int(a, 1)? } else { len - st };
                    if n < 0 {
                        return range_err("length", "length ('-1') must be a non-negative value.");
                    }
                    if st + n > len {
                        return range_err("length", "Index and length must refer to a location within the string.");
                    }
                    if s.is_ascii() {
                        Value::str(&s[st as usize..(st + n) as usize])
                    } else {
                        Value::string(text::utf16_slice(s, st as usize, n as usize).unwrap_or_default())
                    }
                }
                ("contains", 1 | 2) => Value::Bool(find(s, &a[0].to_str(), 0, ci).is_some()),
                ("startswith", 1..=3) => {
                    let p = a[0].to_str();
                    let ci = ci || a.get(1).is_some_and(|v| v.truthy() && matches!(v, Value::Bool(_)));
                    Value::Bool(if ci { s.to_lowercase().starts_with(&p.to_lowercase()) } else { s.starts_with(&*p) })
                }
                ("endswith", 1..=3) => {
                    let p = a[0].to_str();
                    let ci = ci || a.get(1).is_some_and(|v| v.truthy() && matches!(v, Value::Bool(_)));
                    Value::Bool(if ci { s.to_lowercase().ends_with(&p.to_lowercase()) } else { s.ends_with(&*p) })
                }
                ("indexof" | "lastindexof", 1..=4) => {
                    let p = a[0].to_str();
                    let from = match a.get(1) {
                        Some(v) if v.is_number() => Some(self.arg_int(a, 1)?),
                        _ => None,
                    };
                    let len = str_len(s) as i64;
                    if from.is_some_and(|f| f < 0 || f > len) {
                        return range_err("startIndex", "Index was out of range. Must be non-negative and less than or equal to the size of the collection.");
                    }
                    let byte = |u: i64| if s.is_ascii() { u as usize } else { text::utf16_slice(s, 0, u as usize).map_or(s.len(), |x| x.len()) };
                    let hit = if l == "indexof" {
                        let st = byte(from.unwrap_or(0));
                        let end = match a.get(2) {
                            Some(v) if v.is_number() => byte((from.unwrap_or(0) + v.as_i64().unwrap_or(0)).min(len)),
                            _ => s.len(),
                        };
                        find(&s[..end], &p, st, ci)
                    } else {
                        let end = from.map_or(s.len(), |f| byte((f + 1).min(len)));
                        if ci { s[..end].to_lowercase().rfind(&p.to_lowercase()) } else { s[..end].rfind(&*p) }
                    };
                    Value::Int(hit.map_or(-1, |i| text::utf16_offset(s, i) as i32))
                }
                ("indexofany" | "lastindexofany", 1..=3) => {
                    let c = chars(&a[..1]);
                    let hit = if l == "indexofany" { s.find(|x| c.contains(&x)) } else { s.rfind(|x| c.contains(&x)) };
                    Value::Int(hit.map_or(-1, |i| text::utf16_offset(s, i) as i32))
                }
                ("replace", 2..=4) => {
                    let (p, r) = (a[0].to_str(), a[1].to_str());
                    if p.is_empty() {
                        return net_err("System.ArgumentException", "The value cannot be an empty string. (Parameter 'oldValue')");
                    }
                    if ci {
                        let mut o = String::new();
                        let mut at = 0;
                        while let Some(i) = find(s, &p, at, true) {
                            o.push_str(&s[at..i]);
                            o.push_str(&r);
                            at = i + p.len();
                        }
                        o.push_str(&s[at..]);
                        Value::string(o)
                    } else {
                        Value::string(s.replace(&*p, &r))
                    }
                }
                ("split", _) => {
                    let mut opts = 0;
                    let mut count = usize::MAX;
                    let mut seps: Vec<Rc<str>> = Vec::new();
                    for (i, v) in a.iter().enumerate() {
                        match v {
                            Value::Enum(d, n) if d.name.ends_with("StringSplitOptions") => opts = *n,
                            Value::Int(n) if i > 0 => count = (*n).max(0) as usize,
                            Value::Str(x) if i > 0 && ["RemoveEmptyEntries", "TrimEntries", "None"].iter().any(|k| k.eq_ignore_ascii_case(x)) => {
                                opts = if x.eq_ignore_ascii_case("None") { 0 } else if x.len() == 11 { 2 } else { 1 }
                            }
                            // A char array splits at any of its characters.
                            Value::Array(_) => seps.extend(strs(v)),
                            v => seps.push(v.to_str()),
                        }
                    }
                    let mut parts: Vec<&str> = Vec::new();
                    let ws = seps.is_empty() || seps.iter().all(|s| s.is_empty());
                    let mut rest: &str = s;
                    let mut out: Vec<String> = Vec::new();
                    let keep = |p: &str| -> Option<String> {
                        let p = if opts & 2 != 0 { p.trim() } else { p };
                        (opts & 1 == 0 || !p.is_empty()).then(|| p.to_string())
                    };
                    if count == 0 {
                        return Ok(Some(Value::typed_array(Ty::String, vec![])));
                    }
                    loop {
                        if out.len() + 1 >= count {
                            break;
                        }
                        let hit = if ws {
                            rest.char_indices().find(|c| c.1.is_whitespace()).map(|(i, c)| (i, c.len_utf8()))
                        } else {
                            seps.iter().filter(|x| !x.is_empty()).filter_map(|x| rest.find(&**x).map(|i| (i, x.len()))).min_by_key(|h| (h.0, usize::MAX - h.1))
                        };
                        let Some((i, n)) = hit else { break };
                        if let Some(p) = keep(&rest[..i]) {
                            out.push(p);
                        }
                        rest = &rest[i + n..];
                    }
                    parts.push(rest);
                    out.extend(parts.into_iter().filter_map(keep));
                    Value::typed_array(Ty::String, out.into_iter().map(Value::string).collect())
                }
                ("trim", 0) => Value::str(s.trim()),
                ("trimstart", 0) => Value::str(s.trim_start()),
                ("trimend", 0) => Value::str(s.trim_end()),
                ("trim" | "trimstart" | "trimend", _) => {
                    let c = chars(a);
                    let f = |x: char| c.contains(&x);
                    Value::str(match l.as_str() {
                        "trim" => s.trim_matches(f),
                        "trimstart" => s.trim_start_matches(f),
                        _ => s.trim_end_matches(f),
                    })
                }
                ("toupper" | "toupperinvariant", _) => Value::string(s.to_uppercase()),
                ("tolower" | "tolowerinvariant", _) => Value::string(s.to_lowercase()),
                ("padleft" | "padright", 1 | 2) => {
                    let w = self.arg_int(a, 0)?;
                    if w < 0 {
                        return range_err("totalWidth", "Non-negative number required.");
                    }
                    let c = a.get(1).and_then(|c| c.to_str().chars().next()).unwrap_or(' ');
                    let p: String = std::iter::repeat_n(c, (w as usize).saturating_sub(str_len(s))).collect();
                    Value::string(if l == "padleft" { format!("{p}{s}") } else { format!("{s}{p}") })
                }
                ("insert", 2) => {
                    let i = self.arg_int(a, 0)?;
                    let len = str_len(s) as i64;
                    if i < 0 || i > len {
                        return range_err("startIndex", "Specified argument was out of the range of valid values.");
                    }
                    let (x, y) = (text::utf16_slice(s, 0, i as usize).unwrap_or_default(), text::utf16_slice(s, i as usize, (len - i) as usize).unwrap_or_default());
                    Value::string(format!("{x}{}{y}", a[1].to_str()))
                }
                ("remove", 1 | 2) => {
                    let i = self.arg_int(a, 0)?;
                    let len = str_len(s) as i64;
                    if i < 0 || i > len {
                        return range_err("startIndex", "StartIndex cannot be less than zero.");
                    }
                    let c = if a.len() == 2 { self.arg_int(a, 1)? } else { len - i };
                    if c < 0 || i + c > len {
                        return range_err("count", "Index and count must refer to a location within the string.");
                    }
                    Value::string(format!("{}{}", text::utf16_slice(s, 0, i as usize).unwrap_or_default(), text::utf16_slice(s, (i + c) as usize, (len - i - c) as usize).unwrap_or_default()))
                }
                ("tochararray", 0) => Value::typed_array(Ty::Char, s.chars().map(Value::Char).collect()),
                ("tochararray", 2) => {
                    let (i, c) = (self.arg_int(a, 0)? as usize, self.arg_int(a, 1)? as usize);
                    Value::typed_array(Ty::Char, s.chars().skip(i).take(c).map(Value::Char).collect())
                }
                ("chars" | "get_chars", 1) => {
                    let i = self.arg_int(a, 0)?;
                    match self.index(&Value::Str(s.clone()), &Value::int(i))? {
                        Value::Null => return net_err("System.IndexOutOfRangeException", "Index was outside the bounds of the array."),
                        v => v,
                    }
                }
                ("getenumerator", 0) => Enumerator::new(s.chars().map(Value::Char).collect()),
                ("equals", 2) => Value::Bool(if ci { eq_ci(s, &a[0].to_str()) } else { **s == *a[0].to_str() }),
                ("clone" | "normalize" | "trimentries", _) => Value::Str(s.clone()),
                ("isnormalized", _) => Value::Bool(true),
                ("tostring", _) => Value::Str(s.clone()),
                ("replacelineendings", 0 | 1) => {
                    let e = a.first().map(|v| v.to_str()).unwrap_or_else(|| "\r\n".into());
                    Value::string(s.replace("\r\n", "\n").replace('\r', "\n").replace('\n', &e))
                }
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }

    // ---- arrays and lists ---------------------------------------------------------

    fn predicate(&mut self, p: &Value, x: &Value) -> R<bool> {
        match p {
            Value::Block(b) => Ok(self.call_block_with(b, Some(x.clone()), std::slice::from_ref(x))?.truthy()),
            _ => Ok(false),
        }
    }

    fn array_method(&mut self, v: &Rc<PsArray>, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let fixed = v.kind == ArrKind::Array;
        let r: R<Option<Value>> = (|| {
            let same = |x: &Value, y: &Value| match (x, y) {
                (Value::Str(x), Value::Str(y)) => x == y,
                (x, y) => (x.is_null() && y.is_null()) || x.same(y) || x.type_name() == y.type_name() && ops::equals(x, y, true),
            };
            if fixed && matches!(l.as_str(), "add" | "remove" | "removeat" | "insert" | "clear" | "addrange" | "removerange") {
                return if l == "clear" {
                    let d = v.elem.default_value();
                    v.items.borrow_mut().iter_mut().for_each(|x| *x = d.clone());
                    Ok(Some(Value::Empty))
                } else if matches!(l.as_str(), "add" | "remove" | "removeat" | "insert") {
                    net_err("System.NotSupportedException", "Collection was of a fixed size.")
                } else {
                    Ok(None)
                };
            }
            let conv = |sh: &mut Shell, x: &Value| if matches!(v.elem, Ty::Object) { Ok(x.clone()) } else { sh.convert(x, &v.elem) };
            let check = |i: i64, max: usize| -> R<usize> {
                if i < 0 || i as usize > max {
                    return range_err("index", "Index was out of range. Must be non-negative and less than the size of the collection.");
                }
                Ok(i as usize)
            };
            Ok(Some(match (l.as_str(), a.len()) {
                ("add", 1) => {
                    let x = conv(self, &a[0])?;
                    let mut i = v.items.borrow_mut();
                    i.push(x);
                    if v.kind == ArrKind::ArrayList { Value::Int(i.len() as i32 - 1) } else { Value::Empty }
                }
                ("addrange", 1) => {
                    let mut xs = a[0].to_vec();
                    if !matches!(v.elem, Ty::Object) {
                        xs = self.convert_all(xs, &v.elem.clone())?;
                    }
                    v.items.borrow_mut().extend(xs);
                    Value::Empty
                }
                ("insert", 2) => {
                    let x = conv(self, &a[1])?;
                    let i = self.arg_int(a, 0)?;
                    let i = check(i, v.items.borrow().len())?;
                    v.items.borrow_mut().insert(i, x);
                    Value::Empty
                }
                ("insertrange", 2) => {
                    let i = self.arg_int(a, 0)?;
                    let i = check(i, v.items.borrow().len())?;
                    let xs = a[1].to_vec();
                    v.items.borrow_mut().splice(i..i, xs);
                    Value::Empty
                }
                ("remove", 1) => {
                    let x = conv(self, &a[0]).unwrap_or_else(|_| a[0].clone());
                    let p = v.items.borrow().iter().position(|y| same(&x, y));
                    if let Some(p) = p {
                        v.items.borrow_mut().remove(p);
                    }
                    if v.kind == ArrKind::ArrayList { Value::Empty } else { Value::Bool(p.is_some()) }
                }
                ("removeat", 1) => {
                    let i = self.arg_int(a, 0)?;
                    let len = v.items.borrow().len();
                    if i < 0 || i as usize >= len {
                        return range_err("index", "Index was out of range. Must be non-negative and less than the size of the collection.");
                    }
                    v.items.borrow_mut().remove(i as usize);
                    Value::Empty
                }
                ("removerange", 2) => {
                    let (i, c) = (self.arg_int(a, 0)?, self.arg_int(a, 1)?);
                    let len = v.items.borrow().len() as i64;
                    if i < 0 || c < 0 || i + c > len {
                        return net_err("System.ArgumentException", "Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection.");
                    }
                    v.items.borrow_mut().drain(i as usize..(i + c) as usize);
                    Value::Empty
                }
                ("removeall", 1) if !fixed => {
                    let items = v.items.borrow().clone();
                    let mut keep = Vec::new();
                    let total = items.len();
                    for x in items {
                        if !self.predicate(&a[0], &x)? {
                            keep.push(x);
                        }
                    }
                    let k = total - keep.len();
                    *v.items.borrow_mut() = keep;
                    Value::Int(k as i32)
                }
                ("clear", 0) => {
                    v.items.borrow_mut().clear();
                    Value::Empty
                }
                ("contains", 1) => {
                    let x = &a[0];
                    Value::Bool(v.items.borrow().iter().any(|y| same(x, y)))
                }
                ("indexof", 1 | 2) => {
                    let st = self.arg_int(a, 1)? as usize;
                    Value::Int(v.items.borrow().iter().skip(st).position(|y| same(&a[0], y)).map_or(-1, |i| (i + st) as i32))
                }
                ("lastindexof", 1) => Value::Int(v.items.borrow().iter().rposition(|y| same(&a[0], y)).map_or(-1, |i| i as i32)),
                ("toarray", 0) => Value::typed_array(v.elem.clone(), v.items.borrow().clone()),
                ("clone", 0) => Value::list(v.kind, v.elem.clone(), v.items.borrow().clone()),
                ("reverse", 0) => {
                    v.items.borrow_mut().reverse();
                    Value::Empty
                }
                ("sort", 0) if !fixed => {
                    v.items.borrow_mut().sort_by(|x, y| ops::compare_loose(x, y, true));
                    Value::Empty
                }
                ("sort", 1) if !fixed => {
                    let mut items = v.items.borrow().clone();
                    let mut err = None;
                    let c = a[0].clone();
                    items.sort_by(|x, y| {
                        if err.is_some() {
                            return std::cmp::Ordering::Equal;
                        }
                        let r = match &c {
                            Value::Block(b) => self.call_block(b, &[x.clone(), y.clone()]),
                            c => self.call_member(c, "Compare", &[x.clone(), y.clone()]),
                        };
                        match r {
                            Ok(v) => v.as_i64().unwrap_or(0).cmp(&0),
                            Err(e) => {
                                err = Some(e);
                                std::cmp::Ordering::Equal
                            }
                        }
                    });
                    if let Some(e) = err {
                        return Err(e);
                    }
                    *v.items.borrow_mut() = items;
                    Value::Empty
                }
                ("getrange" | "slice", 2) if !fixed => {
                    let (i, c) = (self.arg_int(a, 0)?, self.arg_int(a, 1)?);
                    let it = v.items.borrow();
                    if i < 0 || c < 0 || (i + c) as usize > it.len() {
                        return net_err("System.ArgumentException", "Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection.");
                    }
                    Value::list(v.kind, v.elem.clone(), it[i as usize..(i + c) as usize].to_vec())
                }
                ("copyto", 1..=4) => {
                    let dst = a.iter().find_map(|x| if let Value::Array(d) = x { Some(d.clone()) } else { None });
                    let at = a.get(1).and_then(|x| x.as_i64()).unwrap_or(0) as usize;
                    if let Some(d) = dst {
                        let src = v.items.borrow().clone();
                        let mut o = d.items.borrow_mut();
                        if at + src.len() > o.len() {
                            return net_err("System.ArgumentException", "Destination array was not long enough. Check the destination index, length, and the array's lower bounds. (Parameter 'destinationArray')");
                        }
                        for (i, x) in src.into_iter().enumerate() {
                            o[at + i] = x;
                        }
                    }
                    Value::Empty
                }
                ("getlength" | "getlonglength", 1) if fixed => Value::Int(v.items.borrow().len() as i32),
                ("getupperbound", 1) if fixed => Value::Int(v.items.borrow().len() as i32 - 1),
                ("getlowerbound", 1) if fixed => Value::Int(0),
                ("getvalue" | "get", 1) => return self.index(me, &a[0]).map(Some),
                ("item" | "get_item", 1) if !fixed => return self.index(me, &a[0]).map(Some),
                ("setvalue", 2) if fixed => {
                    self.set_index(me, &a[1], a[0].clone())?;
                    Value::Empty
                }
                ("set" | "set_item", 2) => {
                    self.set_index(me, &a[0], a[1].clone())?;
                    Value::Empty
                }
                ("getenumerator", 0) => Enumerator::new(v.items.borrow().clone()),
                ("find" | "findall" | "findindex" | "exists" | "trueforall" | "findlast", 1) if !fixed => {
                    let items = v.items.borrow().clone();
                    let mut hits = Vec::new();
                    let mut first = None;
                    let mut last = None;
                    let mut all = true;
                    for (i, x) in items.into_iter().enumerate() {
                        if self.predicate(&a[0], &x).map_err(|e| callback_error(e, n, 1))? {
                            first.get_or_insert((i, x.clone()));
                            last = Some(x.clone());
                            hits.push(x);
                            if matches!(l.as_str(), "find" | "findindex" | "exists") {
                                break;
                            }
                        } else {
                            all = false;
                        }
                    }
                    match l.as_str() {
                        "find" => first.map_or(v.elem.default_value(), |f| f.1),
                        "findlast" => last.unwrap_or(v.elem.default_value()),
                        "findindex" => Value::Int(first.map_or(-1, |f| f.0 as i32)),
                        "exists" => Value::Bool(first.is_some()),
                        "trueforall" => Value::Bool(all),
                        _ => Value::list(v.kind, v.elem.clone(), hits),
                    }
                }
                // The method of the list class, not the one PowerShell adds to
                // arrays: no `$_` and no output.
                ("foreach" | "convertall", 1) if v.kind == ArrKind::List => {
                    let Value::Block(b) = &a[0] else {
                        let (kind, param) = if l == "foreach" { ("System.Action", "action") } else { ("System.Converter", "converter") };
                        let ty = Ty::Generic(kind.into(), Rc::new(vec![v.elem.clone()]));
                        let Err(Flow::Throw(e)) = self.convert(&a[0], &ty) else { return Ok(None) };
                        let msg = format!("Cannot convert argument \"{param}\", with value: \"{}\", for \"{n}\" to type \"{}\": \"{}\"", a[0].to_string_lossy(), ty.full_name(), e.exception_message());
                        return throw("System.Management.Automation.MethodException", msg, "MethodArgumentConversionInvalidCastArgument", "NotSpecified", Value::Null);
                    };
                    let items = v.items.borrow().clone();
                    let mut out = Vec::new();
                    for x in items {
                        let r = self.call_block(b, &[x]).map_err(|e| callback_error(e, n, 1))?;
                        if l == "convertall" {
                            out.push(match b.delegate.as_deref() {
                                Some(Ty::Generic(_, p)) if p.len() == 2 => self.convert(&r, &p[1])?,
                                _ => r,
                            });
                        }
                    }
                    if l == "foreach" {
                        return Ok(Some(Value::Empty));
                    }
                    let elem = match b.delegate.as_deref() {
                        Some(Ty::Generic(_, p)) if p.len() == 2 => p[1].clone(),
                        _ => Ty::Object,
                    };
                    Value::list(ArrKind::List, elem, out)
                }
                ("binarysearch", 1) => Value::Int(match v.items.borrow().binary_search_by(|x| ops::compare_loose(x, &a[0], true)) {
                    Ok(i) => i as i32,
                    Err(i) => !(i as i32),
                }),
                ("trimtosize" | "trimexcess" | "ensurecapacity", _) if !fixed => Value::Empty,
                ("asreadonly", 0) => me.clone(),
                ("initialize", 0) => Value::Empty,
                ("tostring", 0) => Value::Str(me.type_name()),
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }

    // ---- dictionaries ------------------------------------------------------------

    fn hash_method(&mut self, h: &Rc<PsHash>, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let r: R<Option<Value>> = (|| {
            let key = |sh: &mut Shell, k: &Value| match &h.kv {
                Some(kv) => sh.convert(k, &kv.0),
                None => Ok(k.clone()),
            };
            Ok(Some(match (l.as_str(), a.len()) {
                ("add", 2) => {
                    let k = key(self, &a[0])?;
                    if k.is_null() {
                        return net_err("System.ArgumentNullException", "Key cannot be null. (Parameter 'key')");
                    }
                    if h.contains(&k) {
                        return net_err(
                            "System.ArgumentException",
                            if h.kind == HashKind::Dictionary {
                                format!("An item with the same key has already been added. Key: {}", k.to_str())
                            } else {
                                format!("Item has already been added. Key in dictionary: '{}'  Key being added: '{}'", h.keys().iter().find(|x| ops::equals(x, &k, false)).unwrap_or(&k).to_str(), k.to_str())
                            },
                        );
                    }
                    let v = match &h.kv {
                        Some(kv) => self.convert(&a[1], &kv.1.clone())?,
                        None => a[1].clone(),
                    };
                    h.set(k, v);
                    if h.kind == HashKind::SortedDictionary {
                        sort_keys(h);
                    }
                    Value::Empty
                }
                ("tryadd", 2) => {
                    let k = key(self, &a[0])?;
                    let new = !h.contains(&k);
                    if new {
                        h.set(k, a[1].clone());
                    }
                    Value::Bool(new)
                }
                ("remove", 1) => {
                    let k = key(self, &a[0])?;
                    let r = h.remove(&k).is_some();
                    if matches!(h.kind, HashKind::Dictionary | HashKind::SortedDictionary) { Value::Bool(r) } else { Value::Empty }
                }
                ("containskey" | "contains", 1) => {
                    let k = key(self, &a[0])?;
                    Value::Bool(h.contains(&k))
                }
                ("containsvalue", 1) => Value::Bool(h.values().iter().any(|v| ops::equals(v, &a[0], true))),
                ("clear", 0) => {
                    h.map.borrow_mut().clear();
                    Value::Empty
                }
                ("clone", 0) => Value::hash(PsHash { kind: h.kind, ci: h.ci, kv: h.kv.clone(), map: RefCell::new(h.map.borrow().clone()) }),
                ("getenumerator", 0) => {
                    let pair = matches!(h.kind, HashKind::Dictionary | HashKind::SortedDictionary);
                    Enumerator::new(
                        h.entries()
                            .into_iter()
                            .map(|(k, v)| if pair { obj("System.Collections.Generic.KeyValuePair`2", [("Key", k), ("Value", v)]) } else { dict_entry(k, v) })
                            .collect(),
                    )
                }
                ("trygetvalue", 2) => {
                    let k = key(self, &a[0])?;
                    let v = h.get(&k);
                    let hit = v.is_some();
                    set_ref(a.get(1), v.unwrap_or(Value::Null));
                    Value::Bool(hit)
                }
                ("getvalueordefault", 1 | 2) => h.get(&a[0]).unwrap_or_else(|| a.get(1).cloned().unwrap_or(Value::Null)),
                ("item" | "get_item", 1) => return self.index(me, &a[0]).map(Some),
                ("set_item", 2) => {
                    self.set_index(me, &a[0], a[1].clone())?;
                    Value::Empty
                }
                ("insert", 3) if h.kind == HashKind::Ordered => {
                    let i = self.arg_int(a, 0)? as usize;
                    let mut m = h.map.borrow_mut();
                    let i = i.min(m.len());
                    m.shift_insert(i, HKey { v: a[1].clone(), ci: h.ci }, a[2].clone());
                    Value::Empty
                }
                ("removeat", 1) if h.kind == HashKind::Ordered => {
                    let i = self.arg_int(a, 0)? as usize;
                    h.map.borrow_mut().shift_remove_index(i);
                    Value::Empty
                }
                ("copyto", 2) => Value::Empty,
                ("tostring", 0) => Value::Str(me.to_str()),
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }

    // ---- dates and times ------------------------------------------------------------

    fn date_method(&mut self, d: &DateTime, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let r: R<Option<Value>> = (|| {
            let over = || net_err::<Option<Value>>("System.ArgumentOutOfRangeException", "The added or subtracted value results in an un-representable DateTime. (Parameter 'value')");
            let date = |x: Option<DateTime>| x.map(|x| Some(Value::Date(x)));
            let c = a.iter().find_map(culture_arg).unwrap_or_else(current);
            let unit = match l.as_str() {
                "adddays" => TICKS_DAY,
                "addhours" => TICKS_HOUR,
                "addminutes" => TICKS_MIN,
                "addseconds" => TICKS_SEC,
                "addmilliseconds" => 10_000,
                "addmicroseconds" => 10,
                "addticks" => 1,
                _ => 0,
            };
            if unit > 0 && a.len() == 1 {
                let f = self.arg_f64(a, 0)?;
                let t = if unit == 1 { self.arg_int(a, 0)? } else { (f * unit as f64).round() as i64 };
                return date(d.add_ticks(t)).map_or_else(over, Ok);
            }
            Ok(Some(match (l.as_str(), a.len()) {
                ("addmonths", 1) => return date(d.add_months(self.arg_int(a, 0)?)).map_or_else(over, Ok),
                ("addyears", 1) => return date(d.add_months(self.arg_int(a, 0)? * 12)).map_or_else(over, Ok),
                ("add", 1) => {
                    let Value::Span(t) = self.convert(&a[0], &Ty::TimeSpan)? else { return Ok(None) };
                    return date(d.add_ticks(t)).map_or_else(over, Ok);
                }
                ("subtract", 1) => match &a[0] {
                    Value::Date(o) => Value::Span(d.ticks - o.ticks),
                    v => {
                        let v = if let Value::Str(s) = v { if datetime::parse_span(s).is_some() { self.convert(v, &Ty::TimeSpan)? } else { self.convert(v, &Ty::DateTime)? } } else { v.clone() };
                        match v {
                            Value::Date(o) => Value::Span(d.ticks - o.ticks),
                            v => {
                                let Value::Span(t) = self.convert(&v, &Ty::TimeSpan)? else { return Ok(None) };
                                return date(d.add_ticks(-t)).map_or_else(over, Ok);
                            }
                        }
                    }
                },
                ("tostring", 0) => Value::string(datetime::format(d, "G", &c)),
                ("tostring", 1 | 2) => {
                    let f = if culture_arg(&a[0]).is_some() || a[0].is_null() { "G".into() } else { a[0].to_str() };
                    match format_value(&Value::Date(*d), &f, &c) {
                        Some(Ok(s)) => Value::string(s),
                        Some(Err(e)) => return net_err("System.FormatException", e),
                        None => Value::string(datetime::format(d, &f, &c)),
                    }
                }
                ("touniversaltime", 0) => Value::Date(d.to_utc()),
                ("tolocaltime", 0) => Value::Date(d.to_local()),
                ("toshortdatestring", 0) => Value::string(datetime::format(d, "d", &c)),
                ("tolongdatestring", 0) => Value::string(datetime::format(d, "D", &c)),
                ("toshorttimestring", 0) => Value::string(datetime::format(d, "t", &c)),
                ("tolongtimestring", 0) => Value::string(datetime::format(d, "T", &c)),
                ("tofiletime", 0) => Value::Long(d.to_utc().ticks - datetime::FILETIME_EPOCH),
                ("tofiletimeutc", 0) => Value::Long(if d.kind == Kind::Local { d.to_utc().ticks } else { d.ticks } - datetime::FILETIME_EPOCH),
                ("tooadate", 0) => Value::Double((d.ticks - 599_264_352_000_000_000) as f64 / TICKS_DAY as f64),
                ("tobinary", 0) => Value::Long(match d.kind {
                    Kind::Unspecified => d.ticks,
                    Kind::Utc => d.ticks | (1 << 62),
                    Kind::Local => (d.to_utc().ticks & 0x3FFF_FFFF_FFFF_FFFF) | i64::MIN,
                }),
                ("isdaylightsavingtime", 0) => {
                    let jan = DateTime::ymd(d.year(), 1, 1).unwrap_or(*d);
                    let jul = DateTime::ymd(d.year(), 7, 1).unwrap_or(*d);
                    let std = jan.local_offset().min(jul.local_offset());
                    Value::Bool(d.kind != Kind::Utc && d.local_offset() > std)
                }
                ("getdatetimeformats", _) => Value::strings(["d", "D", "f", "F", "g", "G", "m", "o", "r", "s", "t", "T", "u", "U", "y"].iter().map(|f| datetime::format(d, f, &c))),
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }

    fn span_method(&mut self, t: i64, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let r: R<Option<Value>> = (|| {
            let arg = |sh: &mut Shell| -> R<i64> {
                match sh.convert(&a[0], &Ty::TimeSpan)? {
                    Value::Span(x) => Ok(x),
                    _ => Ok(0),
                }
            };
            Ok(Some(match (l.as_str(), a.len()) {
                ("add", 1) => Value::Span(t.saturating_add(arg(self)?)),
                ("subtract", 1) => Value::Span(t.saturating_sub(arg(self)?)),
                ("negate", 0) => Value::Span(-t),
                ("duration", 0) => Value::Span(t.abs()),
                ("multiply", 1) => Value::Span((t as f64 * self.arg_f64(a, 0)?).round() as i64),
                ("divide", 1) => match &a[0] {
                    Value::Span(o) => Value::Double(t as f64 / *o as f64),
                    _ => Value::Span((t as f64 / self.arg_f64(a, 0)?).round() as i64),
                },
                ("tostring", 0) => Value::string(datetime::format_span(t, "c")),
                ("tostring", 1 | 2) => Value::string(datetime::format_span(t, &a[0].to_str())),
                _ => return Ok(None),
            }))
        })();
        r.transpose()
    }

    // ---- script blocks -----------------------------------------------------------------

    /// Runs a block that was converted to a delegate and converts its result.
    fn call_delegate(&mut self, b: &Rc<ScriptBlock>, t: &Ty, n: &str, a: &[Value]) -> R<Value> {
        let takes: Option<Vec<Ty>> = match t {
            Ty::Generic(n, p) if &**n == "System.Func" || &**n == "System.Converter" => Some(p[..p.len() - 1].to_vec()),
            Ty::Generic(n, p) if &**n == "System.Action" || &**n == "System.Predicate" => Some(p.to_vec()),
            Ty::Generic(n, p) if &**n == "System.Comparison" => Some(vec![p[0].clone(), p[0].clone()]),
            Ty::Named(n) if &**n == "System.Action" => Some(vec![]),
            _ => None,
        };
        let mut args = a.to_vec();
        if let Some(p) = takes {
            if p.len() != a.len() {
                return no_overload(n, a.len());
            }
            for (x, t) in args.iter_mut().zip(&p).filter(|x| *x.1 != Ty::Object) {
                *x = self.convert(x, t)?;
            }
        }
        let r = self.call_block(b, &args).map_err(|e| callback_error(e, n, a.len()))?;
        let to = match t {
            Ty::Generic(n, p) if &**n == "System.Func" || &**n == "System.Converter" => p.last().cloned(),
            Ty::Generic(n, _) if &**n == "System.Predicate" => Some(Ty::Bool),
            Ty::Generic(n, _) if &**n == "System.Comparison" => Some(Ty::Int),
            Ty::Named(n) if &**n == "System.Text.RegularExpressions.MatchEvaluator" => Some(Ty::String),
            _ => None,
        };
        match to {
            Some(Ty::Object) => Ok(r),
            Some(t) => self.convert(&r, &t).map_err(|e| callback_error(e, n, a.len())),
            None => Ok(Value::Empty),
        }
    }

    fn block_method(&mut self, b: &Rc<ScriptBlock>, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if let Some(t) = &b.delegate {
            let dynamic = n.eq_ignore_ascii_case("DynamicInvoke");
            if dynamic || n.eq_ignore_ascii_case("Invoke") {
                let args = match a {
                    [Value::Array(x)] if dynamic => x.items.borrow().clone(),
                    [Value::Null] if dynamic => vec![],
                    _ => a.to_vec(),
                };
                return Some(self.call_delegate(b, &t.clone(), n, &args));
            }
        }
        match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("invoke", _) => Some((|| {
                let mut c = crate::pipeline::Collect::default();
                let r = self.invoke_block(b, a.iter().cloned().map(crate::binder::Arg::Pos).collect(), None, &mut c);
                if let Err(Flow::Throw(e)) = &r {
                    let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"Invoke\" with \"{}\" argument(s): \"{}\"", a.len(), e.exception_message()));
                    x.inner = Some(e.exception.clone());
                    return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), &e.exception.type_name().rsplit('.').next().unwrap().to_string(), "NotSpecified", Value::Null))));
                }
                r?;
                Ok(Value::list(ArrKind::List, Ty::PSObject, c.0))
            })()),
            ("invokereturnasis", _) => Some(self.call_block(b, a)),
            ("invokewithcontext", 1..=3) => Some((|| {
                self.enter()?;
                let old = self.scope.clone();
                self.scope = Scope::new(ScopeKind::Function, Some(old.clone()));
                if let Value::Hash(h) = &a[0] {
                    for (k, v) in h.entries() {
                        if let Value::Block(f) = v {
                            let name = k.to_str();
                            self.scope.def_func(Rc::new(Function { name, block: f, help: None, module: None, readonly: Cell::new(false), description: RefCell::new("".into()) }));
                        }
                    }
                }
                for v in a.get(1).map(|v| v.to_vec()).unwrap_or_default() {
                    let (k, x) = (self.get_member(&v, "Name")?.to_str(), self.get_member(&v, "Value")?);
                    self.scope.put(crate::sym::intern(&k), x);
                }
                let args = a.get(2).map(|v| v.to_vec()).unwrap_or_default();
                let r = self.call_block(b, &args);
                self.scope = old;
                self.depth -= 1;
                r.map(|v| Value::list(ArrKind::List, Ty::PSObject, v.to_vec()))
            })()),
            ("getnewclosure", 0) => {
                let m = self.closure_module();
                Some(Ok(Value::Block(Rc::new(ScriptBlock { ast: b.ast.clone(), bound: RefCell::new(Some(m.scope.clone())), module: RefCell::new(Some(m)), free: std::cell::Cell::new(false), filter: b.filter, this: RefCell::new(b.this.borrow().clone()), delegate: None }))))
            }
            ("getsteppablepipeline", 0..=2) => Some(crate::proxy::Steppable::new(self, b)),
            ("tostring", 0) => Some(Ok(Value::Str(me.to_str()))),
            ("checkrestrictedlanguage", _) => Some(Ok(Value::Empty)),
            _ => None,
        }
    }

    // ---- types ------------------------------------------------------------------------

    fn type_method(&mut self, t: &Rc<Ty>, n: &str, a: &[Value]) -> Option<R<Value>> {
        let ty_arg = |v: Option<&Value>| match v {
            Some(Value::Type(t)) => Some(t.clone()),
            _ => None,
        };
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("isinstanceoftype", 1) => Value::Bool(t.is_instance(&a[0])),
            ("makegenerictype", _) if !a.is_empty() => {
                let args = if let [Value::Array(x)] = a { x.items.borrow().clone() } else { a.to_vec() };
                let args: Vec<String> = args.iter().map(|v| ty_arg(Some(v)).map(|t| t.full_name())).collect::<Option<_>>()?;
                let base = t.full_name();
                let base = base.split(['`', '[']).next().unwrap();
                match self.resolve_type(&format!("{base}[{}]", args.join(","))) {
                    Some(t) => Value::Type(Rc::new(t)),
                    None => return None,
                }
            }
            ("isassignablefrom", 1) => {
                let o = ty_arg(a.first())?;
                Value::Bool(matches!(**t, Ty::Object) || **t == *o || is_subclass(&o, &t.full_name()))
            }
            ("issubclassof" | "isassignableto", 1) => {
                let o = ty_arg(a.first())?;
                Value::Bool(is_subclass(t, &o.full_name()) || n.eq_ignore_ascii_case("IsAssignableTo") && **t == *o)
            }
            ("getproperty" | "getfield", 1..=3) if crate::internals::member(&t.full_name(), &a[0].to_str(), n.eq_ignore_ascii_case("GetField")).is_some() => {
                crate::internals::member(&t.full_name(), &a[0].to_str(), n.eq_ignore_ascii_case("GetField"))?
            }
            ("getconstructor", _) if t.full_name() == "System.Management.Automation.ScriptBlock" => Value::native(crate::internals::BlockMaker),
            ("getproperty", _) if !a.is_empty() && matches!(**t, Ty::Class(_)) => match &**t {
                Ty::Class(c) => crate::reflect::named(crate::reflect::properties(c), &a[0]),
                _ => return None,
            },
            ("getmethod", _) if !a.is_empty() && matches!(**t, Ty::Class(_)) => match &**t {
                Ty::Class(c) => crate::reflect::named(crate::reflect::methods(c), &a[0]),
                _ => return None,
            },
            ("getproperty" | "getmethod", 1 | 2) => {
                let list = if n.eq_ignore_ascii_case("GetProperty") { "GetProperties" } else { "GetMethods" };
                let all = match self.type_method(t, list, &[])? {
                    Ok(v) => v.to_vec(),
                    Err(e) => return Some(Err(e)),
                };
                let want = a[0].to_str();
                all.into_iter().find(|p| matches!(p, Value::Obj(o) if o.note("Name").is_some_and(|x| *x.to_str() == *want))).unwrap_or(Value::Null)
            }
            ("getinterface", 1 | 2) => {
                let want = a[0].to_str();
                let ci = a.get(1).is_some_and(|v| v.truthy());
                let same = |n: &str| if ci { n.eq_ignore_ascii_case(&want) } else { *n == *want };
                let all = type_prop(t, "ImplementedInterfaces")?.to_vec();
                all.into_iter().find(|i| matches!(i, Value::Type(i) if same(&i.full_name()) || same(&i.short_name()))).unwrap_or(Value::Null)
            }
            ("getcustomattributes", _) => match &**t {
                Ty::Class(c) => return Some(crate::reflect::attributes(self, &c.ast.attrs, a.first())),
                _ => Value::array(vec![]),
            },
            ("getenumunderlyingtype", 0) => match &**t {
                Ty::Enum(d) => Value::Type(Rc::new(d.underlying.clone())),
                _ => return None,
            },
            ("getenumnames", 0) => match &**t {
                Ty::Enum(d) => Value::strings(d.members.iter().map(|m| m.0.clone())),
                _ => return None,
            },
            ("getenumvalues", 0) => match &**t {
                Ty::Enum(d) => Value::typed_array(Ty::Enum(d.clone()), d.members.iter().map(|m| Value::Enum(d.clone(), m.1)).collect()),
                _ => return None,
            },
            ("getelementtype", 0) => match &**t {
                Ty::Array(e) => Value::Type(e.clone()),
                _ => Value::Null,
            },
            ("getinterfaces", 0) => type_prop(t, "ImplementedInterfaces")?,
            ("getgenericarguments", 0) => type_prop(t, "GenericTypeArguments")?,
            ("getproperties", _) => match &**t {
                Ty::Class(c) => Value::array(crate::reflect::properties(c)),
                t => {
                    let v = t.default_value();
                    Value::array(static_props(&v).into_iter().map(|p| obj("System.Reflection.RuntimePropertyInfo", [("Name", Value::Str(p.0))])).collect())
                }
            },
            ("getmethods", _) => match &**t {
                Ty::Class(c) => Value::array(crate::reflect::methods(c)),
                t => {
                    let v = t.default_value();
                    Value::array(self.method_names(&v).into_iter().map(|m| obj("System.Reflection.RuntimeMethodInfo", [("Name", Value::string(m.0))])).collect())
                }
            },
            ("tostring", 0) => Value::string(t.full_name()),
            _ => return None,
        }))
    }

    /// `[type]::Name`
    pub fn static_member(&mut self, obj: &crate::ast::Expr, n: &str) -> R<Value> {
        let o = self.eval(obj)?;
        let t = match &o {
            Value::Type(t) => t.clone(),
            Value::Null | Value::Empty => return runtime("You cannot call a method on a null-valued expression.", "InvokeMethodOnNull"),
            Value::Str(s) => match self.resolve_type(s) {
                Some(t) => Rc::new(t),
                None => Rc::new(o.ty()),
            },
            v => Rc::new(v.ty()),
        };
        match &*t {
            Ty::Enum(d) => {
                if let Some((_, v)) = d.members.iter().find(|m| m.0.eq_ignore_ascii_case(n)) {
                    return Ok(Value::Enum(d.clone(), *v));
                }
            }
            Ty::Class(c) => {
                self.init_class(c)?;
                for d in c.chain() {
                    if let Some(Member::Prop(v)) = d.statics.borrow().get(n) {
                        return Ok(v.clone());
                    }
                }
            }
            _ => {}
        }
        if let Some(r) = crate::dotnet::static_prop(self, &t, n) {
            return r;
        }
        let name = t.full_name();
        for f in self.ext.statics.clone() {
            if let Some(r) = f(self, &name, n, None) {
                return r;
            }
        }
        if self.strict() >= 2 {
            return throw("System.Management.Automation.PropertyNotFoundException", format!("The property '{n}' cannot be found on this object. Verify that the property exists."), "PropertyNotFoundStrict", "NotSpecified", Value::Null);
        }
        Ok(Value::Null)
    }

    pub fn set_static(&mut self, o: &Value, n: &str, v: Value) -> R<()> {
        // `$this::name` means the class of the object.
        let class = if let Value::Obj(x) = o { x.class.as_ref().map(|c| Value::Type(Rc::new(Ty::Class(c.clone())))) } else { None };
        let o = class.as_ref().unwrap_or(o);
        if let Value::Type(t) = o {
            if let Ty::Class(c) = &**t {
                self.init_class(c)?;
                for d in c.chain() {
                    if d.statics.borrow().get(n).is_some() {
                        let v = self.check_prop(&d, n, v)?;
                        d.statics.borrow_mut().set(n.into(), Member::Prop(v));
                        return Ok(());
                    }
                }
            }
            if let Some(r) = crate::dotnet::set_static_prop(self, t, n, &v) {
                return r;
            }
        }
        runtime(format!("The property '{n}' cannot be found on this object. Verify that the property exists and can be set."), "PropertyAssignmentException")
    }

    /// `[type]::Name(args)`
    pub fn static_call(&mut self, o: &Value, n: &str, a: &[Value]) -> R<Value> {
        let t = match o {
            Value::Type(t) => t.clone(),
            Value::Null | Value::Empty => return runtime("You cannot call a method on a null-valued expression.", "InvokeMethodOnNull"),
            Value::Str(s) => match self.resolve_type(s) {
                Some(t) => Rc::new(t),
                None => Rc::new(o.ty()),
            },
            v => Rc::new(v.ty()),
        };
        if n.eq_ignore_ascii_case("new") {
            return self.construct(&t, a);
        }
        if let Ty::Class(c) = &*t {
            self.init_class(c)?;
            for d in c.chain() {
                if let Some(m) = self.pick(&d, n, a, true) {
                    return self.run_method(&d, m, None, a);
                }
            }
        }
        if let Some(r) = crate::dotnet::static_method(self, &t, n, a) {
            return wrap_call(r, n, a);
        }
        let name = t.full_name();
        for f in self.ext.statics.clone() {
            if let Some(r) = f(self, &name, n, Some(a)) {
                return wrap_call(r, n, a);
            }
        }
        no_method(&name, n)
    }

    /// Creates an instance: `[type]::new(...)` and `New-Object`.
    pub fn construct(&mut self, t: &Rc<Ty>, a: &[Value]) -> R<Value> {
        if let Ty::Class(c) = &**t {
            return self.new_instance(c, a);
        }
        if let Some(r) = crate::dotnet::construct(self, t, a) {
            return wrap_call(r, ".ctor", a);
        }
        let name = t.full_name();
        for f in self.ext.constructors.clone() {
            if let Some(r) = f(self, &name, a) {
                return wrap_call(r, ".ctor", a);
            }
        }
        if a.is_empty() {
            if let Some(v) = crate::internals::cmdlet_object(&name) {
                return Ok(v);
            }
        }
        no_overload("new", a.len())
    }

    // ---- classes -----------------------------------------------------------------------

    /// Best overload of a method for the given arguments.
    fn pick(&mut self, c: &Rc<ClassDef>, n: &str, a: &[Value], is_static: bool) -> Option<usize> {
        let mut best: Option<(u32, usize)> = None;
        for (i, m) in c.methods.iter().enumerate() {
            if !m.name.eq_ignore_ascii_case(n) || m.is_static != is_static || m.params.len() != a.len() {
                continue;
            }
            let mut score = 0;
            let mut ok = true;
            for (p, v) in m.params.iter().zip(a) {
                score += if matches!(p.2, Ty::Object) {
                    3
                } else if p.2.is_instance(v) {
                    0
                } else if v.is_null() {
                    if p.2.is_value_type() { 6 } else { 1 }
                } else if v.is_number() && matches!(p.2, Ty::Long | Ty::Double | Ty::Decimal | Ty::Single | Ty::Int) {
                    2
                } else if self.convert(v, &p.2).is_ok() {
                    5
                } else {
                    ok = false;
                    break;
                };
            }
            if ok && best.is_none_or(|b| score < b.0) {
                best = Some((score, i));
            }
        }
        best.map(|b| b.1)
    }

    pub(crate) fn run_method(&mut self, c: &Rc<ClassDef>, i: usize, this: Option<&Value>, a: &[Value]) -> R<Value> {
        self.enter()?;
        let m: &MethodDef = &c.methods[i];
        let scope = Scope::new(ScopeKind::Function, Some(c.scope.clone()));
        let mut r = Ok(());
        for ((_, sym, ty), v) in m.params.iter().zip(a) {
            match self.convert_assign(v, ty) {
                Ok(v) => {
                    let mut t = scope.vars.borrow_mut();
                    let s = t.push(*sym, v);
                    if !matches!(ty, Ty::Object) {
                        t.vars[s].opts = Some(Box::new(VarOpts { ty: Some(ty.clone()), ..Default::default() }));
                    }
                }
                Err(e) => {
                    r = Err(e);
                    break;
                }
            }
        }
        if let Some(t) = this {
            scope.put(self.syms.this, t.clone());
        }
        scope.types.borrow_mut().get_or_insert_with(Default::default).insert(c.name.to_ascii_lowercase().into(), Ty::Class(c.clone()));
        let old = std::mem::replace(&mut self.scope, scope.clone());
        let src = std::mem::replace(&mut self.src, m.body.src.clone());
        let ret = std::mem::replace(&mut self.state.returning, false);
        let span = self.span;
        self.frames.push(Rc::new(Frame {
            name: m.name.clone(),
            src: src.clone(),
            scope,
            from: old.clone(),
            call_span: span,
            bound: RefCell::new(None),
            func: None,
            input: RefCell::new(vec![]),
            cursor: RefCell::new(None),
            phase: Cell::new(5),
            is_script: false,
            common: crate::binder::no_common(),
            block: ScriptBlock::new(m.body.clone()),
            expecting_input: false,
            ctx: self.cmd.clone(),
        }));
        let mut out = MethodSink(vec![]);
        if r.is_ok() {
            // Constructor chaining: `: base(...)`.
            if m.name.eq_ignore_ascii_case(&c.name) && !m.is_static {
                if let (Some(b), Some(t)) = (&c.base, this) {
                    let mut args = Vec::new();
                    for e in c.ast.methods[m.ast].base_args.iter().flatten() {
                        match self.eval(e) {
                            Ok(v) => args.push(v),
                            Err(e) => {
                                r = Err(e);
                                break;
                            }
                        }
                    }
                    if r.is_ok() {
                        r = self.run_ctor(b, t, &args);
                    }
                } else if let (Some(Ty::Named(n)), Some(Value::Obj(o))) = (&c.base_native, this) {
                    let mut args = Vec::new();
                    for e in c.ast.methods[m.ast].base_args.iter().flatten() {
                        match self.eval(e) {
                            Ok(v) => args.push(v),
                            Err(e) => {
                                r = Err(e);
                                break;
                            }
                        }
                    }
                    if r.is_ok() && !args.is_empty() {
                        match self.construct(&Rc::new(Ty::Named(n.clone())), &args) {
                            Ok(b) => *o.base.borrow_mut() = b,
                            Err(e) => r = Err(e),
                        }
                    }
                }
            }
            if r.is_ok() {
                if let Some(b) = &m.body.end {
                    r = self.exec_body(b, &mut out, m.body.has_trap);
                }
            }
        }
        self.frames.pop();
        self.scope = old;
        self.src = src;
        self.span = span;
        self.state.returning = ret;
        self.depth -= 1;
        match r {
            Ok(()) | Err(Flow::Return) => {}
            Err(e) => {
                // The preference of the method ends with it.
                if let Flow::Throw(e) = &e {
                    if !e.is(crate::error::STOPPED | crate::error::THROWN) {
                        e.how.set(e.how.get() & !crate::error::HARD);
                        e.fatal.set(false);
                    }
                }
                return Err(e);
            }
        }
        if matches!(m.ret, Ty::Void) {
            return Ok(Value::Empty);
        }
        let v = match Value::from_output(out.0) {
            Value::Empty => Value::Null,
            v => v,
        };
        self.convert_assign(&v, &m.ret.clone())
    }

    fn run_ctor(&mut self, c: &Rc<ClassDef>, this: &Value, a: &[Value]) -> R<()> {
        match self.pick(c, &c.name.clone(), a, false) {
            Some(i) => self.run_method(c, i, Some(this), a).map(|_| ()),
            None => {
                let has = c.methods.iter().any(|m| !m.is_static && m.name.eq_ignore_ascii_case(&c.name));
                if has || !a.is_empty() {
                    return no_overload("new", a.len());
                }
                // Implicit default constructor.
                match &c.base {
                    Some(b) => self.run_ctor(b, this, &[]),
                    None => Ok(()),
                }
            }
        }
    }

    pub fn new_instance(&mut self, c: &Rc<ClassDef>, a: &[Value]) -> R<Value> {
        self.init_class(c)?;
        let chain = c.chain();
        let mut names: Vec<Rc<str>> = chain.iter().map(|c| c.name.clone()).collect();
        let native = c.root_native();
        let base = match &native {
            Some(t) => {
                let full = t.full_name();
                if full.ends_with("Exception") {
                    let e = Exception::new(&full, &format!("Exception of type '{}' was thrown.", c.name));
                    names.extend(e.type_names());
                    Value::native(e)
                } else {
                    let v = match t {
                        Ty::Named(n) if &**n == "System.Attribute" || n.contains("ArgumentCompleter") || n.contains("ValidateArguments") => Value::Null,
                        t => self.construct(&Rc::new(t.clone()), &[]).unwrap_or(Value::Null),
                    };
                    names.extend(if v.is_null() { vec![Rc::from(full), "System.Object".into()] } else { v.type_names() });
                    v
                }
            }
            None => {
                names.push("System.Object".into());
                Value::Null
            }
        };
        let me = Value::Obj(Rc::new(PsObject { types: RefCell::new(names.into()), members: Default::default(), class: Some(c.clone()), base: RefCell::new(base) }));
        let Value::Obj(o) = &me else { unreachable!() };
        // Listed with the most derived class first.
        for d in chain.iter() {
            for p in d.props.iter().filter(|p| !p.is_static && o.members.borrow().get(&p.name).is_none()) {
                o.members.borrow_mut().set(p.name.clone(), Member::Prop(p.ty.default_value()));
            }
        }
        // Default expressions may use `$this`.
        for d in chain.iter().rev() {
            for p in d.props.iter().filter(|p| !p.is_static) {
                if let Some(e) = d.default_expr(p) {
                    let r = self.eval_initializer(d, e, &p.ty, Some(&me), d.ast.props[p.ast].span);
                    o.members.borrow_mut().set(p.name.clone(), Member::Prop(r?));
                }
            }
        }
        self.run_ctor(c, &me, a)?;
        Ok(me)
    }

    /// Instance method lookup through the class hierarchy.
    pub fn call_class_method(&mut self, o: &Value, n: &str, a: &[Value]) -> R<Option<Value>> {
        let Value::Obj(x) = o else { return Ok(None) };
        let Some(c) = &x.class else { return Ok(None) };
        for d in c.chain() {
            if let Some(i) = self.pick(&d, n, a, false) {
                return self.run_method(&d, i, Some(o), a).map(Some);
            }
        }
        Ok(None)
    }

    /// `([Base]$this).Method()`
    pub fn call_from_class(&mut self, o: &Value, c: &Rc<ClassDef>, n: &str, a: &[Value]) -> R<Value> {
        for d in c.chain() {
            if let Some(i) = self.pick(&d, n, a, false) {
                return self.run_method(&d, i, Some(o), a);
            }
        }
        if n.eq_ignore_ascii_case("ToString") && a.is_empty() {
            return Ok(Value::Str(c.name.clone()));
        }
        self.call_member(o, n, a)
    }
}

trait OrEmpty {
    fn unwrap_or_default_str(self) -> Rc<str>;
}
impl OrEmpty for Option<Rc<str>> {
    fn unwrap_or_default_str(self) -> Rc<str> {
        self.unwrap_or_else(|| "".into())
    }
}

fn is_subclass(t: &Ty, base: &str) -> bool {
    if base == "System.Object" {
        return !matches!(t, Ty::Object);
    }
    match t {
        Ty::Class(c) => c.base.as_ref().is_some_and(|b| b.derives_from(base)) || c.interfaces.iter().any(|i| i.eq_ignore_ascii_case(base)) || c.base_native.as_ref().is_some_and(|n| n.full_name() == base),
        Ty::Named(n) if n.ends_with("Exception") => Exception::new(n, "").is_a(base) && &**n != base,
        t => t.base_name().is_some_and(|b| b == base),
    }
}

/// Culture passed to `ToString(format, culture)`.
pub fn culture_arg(v: &Value) -> Option<Rc<crate::culture::Culture>> {
    match v {
        Value::Native(n) => n.downcast::<crate::dotnet::CultureObj>().map(|c| c.0.clone()),
        _ => None,
    }
}

pub fn hash_code(v: &Value) -> i32 {
    use std::hash::{Hash, Hasher};
    match v {
        Value::Int(n) => *n,
        Value::Bool(b) => *b as i32,
        Value::Char(c) => (*c as i32) | ((*c as i32) << 16),
        Value::Byte(b) => *b as i32,
        Value::Long(n) => (*n as i32) ^ ((*n >> 32) as i32),
        Value::Native(n) if n.hash_code().is_some() => n.hash_code().unwrap() as i32,
        v => {
            let mut h = rustc_hash::FxHasher::default();
            HKey { v: v.clone(), ci: false }.hash(&mut h);
            let x = h.finish();
            (x ^ (x >> 32)) as i32
        }
    }
}

/// Keeps a sorted dictionary in key order.
pub fn sort_keys(h: &PsHash) {
    h.map.borrow_mut().sort_by(|a, _, b, _| ops::compare_loose(&a.v, &b.v, true));
}

fn core_methods(v: &Value) -> &'static [&'static str] {
    match v {
        Value::Str(_) => &[
            "Clone", "CompareTo", "Contains", "CopyTo", "EndsWith", "GetEnumerator", "GetTypeCode", "IndexOf", "IndexOfAny", "Insert", "IsNormalized", "LastIndexOf", "LastIndexOfAny", "Normalize", "PadLeft", "PadRight",
            "Remove", "Replace", "ReplaceLineEndings", "Split", "StartsWith", "Substring", "ToCharArray", "ToLower", "ToLowerInvariant", "ToUpper", "ToUpperInvariant", "Trim", "TrimEnd", "TrimStart",
        ],
        Value::Array(a) if a.kind == ArrKind::Array => &["Clone", "CopyTo", "GetEnumerator", "GetLength", "GetLongLength", "GetLowerBound", "GetUpperBound", "GetValue", "Initialize", "SetValue", "Contains", "IndexOf"],
        Value::Array(_) => &[
            "Add", "AddRange", "BinarySearch", "Clear", "Clone", "Contains", "CopyTo", "Exists", "Find", "FindAll", "FindIndex", "FindLast", "GetEnumerator", "GetRange", "IndexOf", "Insert", "InsertRange", "LastIndexOf", "Remove",
            "RemoveAll", "RemoveAt", "RemoveRange", "Reverse", "Sort", "ToArray", "TrimToSize", "TrueForAll",
        ],
        Value::Hash(_) => &["Add", "Clear", "Clone", "Contains", "ContainsKey", "ContainsValue", "CopyTo", "GetEnumerator", "Remove", "TryGetValue"],
        Value::Date(_) => &[
            "Add", "AddDays", "AddHours", "AddMicroseconds", "AddMilliseconds", "AddMinutes", "AddMonths", "AddSeconds", "AddTicks", "AddYears", "CompareTo", "GetDateTimeFormats", "GetTypeCode", "IsDaylightSavingTime",
            "Subtract", "ToBinary", "ToFileTime", "ToFileTimeUtc", "ToLocalTime", "ToLongDateString", "ToLongTimeString", "ToOADate", "ToShortDateString", "ToShortTimeString", "ToUniversalTime",
        ],
        Value::Span(_) => &["Add", "CompareTo", "Divide", "Duration", "Multiply", "Negate", "Subtract"],
        Value::Block(_) => &["CheckRestrictedLanguage", "GetNewClosure", "GetSteppablePipeline", "Invoke", "InvokeReturnAsIs", "InvokeWithContext"],
        Value::Type(_) => &["GetElementType", "GetEnumNames", "GetEnumValues", "GetGenericArguments", "GetInterfaces", "GetMethods", "GetProperties", "IsAssignableFrom", "IsAssignableTo", "IsInstanceOfType", "IsSubclassOf"],
        Value::Enum(..) => &["CompareTo", "HasFlag", "GetTypeCode"],
        v if v.is_number() || matches!(v, Value::Bool(_) | Value::Char(_)) => &["CompareTo", "GetTypeCode"],
        _ => &[],
    }
}

/// Invariant text used for keys and comparisons.
pub fn invariant_text(v: &Value) -> String {
    match format_value(v, "", &invariant()) {
        Some(Ok(s)) => s,
        _ => v.to_string_lossy(),
    }
}

/// Static members listed by `Get-Member -Static`.
pub fn static_names(sh: &mut Shell, t: &Ty) -> Vec<(String, &'static str)> {
    let mut o: Vec<(String, &'static str)> = Vec::new();
    match t {
        Ty::Enum(d) => o.extend(d.members.iter().map(|m| (m.0.to_string(), "Property"))),
        Ty::Class(c) => {
            for c in c.chain() {
                o.extend(c.props.iter().filter(|p| p.is_static).map(|p| (p.name.to_string(), "Property")));
                o.extend(c.methods.iter().filter(|m| m.is_static).map(|m| (m.name.to_string(), "Method")));
            }
        }
        _ => {
            const KNOWN: &[(&str, &str, &str)] = &[
                ("System.Math", "E PI Tau", "Abs Acos Acosh Asin Asinh Atan Atan2 Atanh BigMul Cbrt Ceiling Clamp Cos Cosh DivRem Exp Floor Log Log10 Log2 Max Min Pow Round Sign Sin Sinh Sqrt Tan Tanh Truncate"),
                ("System.String", "Empty", "Compare CompareOrdinal Concat Format IsNullOrEmpty IsNullOrWhiteSpace Join"),
                ("System.DateTime", "MaxValue MinValue Now Today UnixEpoch UtcNow", "Compare DaysInMonth FromBinary FromFileTime FromFileTimeUtc FromOADate IsLeapYear Parse ParseExact SpecifyKind TryParse TryParseExact"),
                ("System.TimeSpan", "MaxValue MinValue TicksPerDay TicksPerHour TicksPerMillisecond TicksPerMinute TicksPerSecond Zero", "Compare FromDays FromHours FromMilliseconds FromMinutes FromSeconds FromTicks Parse ParseExact TryParse"),
                ("System.Guid", "Empty", "NewGuid Parse TryParse"),
                ("System.IO.Path", "AltDirectorySeparatorChar DirectorySeparatorChar PathSeparator VolumeSeparatorChar", "ChangeExtension Combine GetDirectoryName GetExtension GetFileName GetFileNameWithoutExtension GetFullPath GetInvalidFileNameChars GetInvalidPathChars GetPathRoot GetRandomFileName GetRelativePath GetTempFileName GetTempPath HasExtension IsPathRooted Join"),
                ("System.IO.File", "", "AppendAllLines AppendAllText Copy Create Delete Exists GetAttributes GetCreationTime GetLastAccessTime GetLastWriteTime Move Open OpenRead OpenText OpenWrite ReadAllBytes ReadAllLines ReadAllText ReadLines SetAttributes SetCreationTime SetLastWriteTime WriteAllBytes WriteAllLines WriteAllText"),
                ("System.IO.Directory", "", "CreateDirectory Delete EnumerateDirectories EnumerateFiles EnumerateFileSystemEntries Exists GetCreationTime GetCurrentDirectory GetDirectories GetFiles GetFileSystemEntries GetLastWriteTime GetLogicalDrives GetParent Move SetCurrentDirectory"),
                ("System.Convert", "DBNull", "ChangeType FromBase64String FromHexString ToBase64String ToBoolean ToByte ToChar ToDateTime ToDecimal ToDouble ToHexString ToInt16 ToInt32 ToInt64 ToSByte ToSingle ToString ToUInt16 ToUInt32 ToUInt64"),
                ("System.Environment", "CommandLine CurrentDirectory ExitCode Is64BitOperatingSystem Is64BitProcess MachineName NewLine OSVersion ProcessId ProcessorCount ProcessPath SystemDirectory SystemPageSize TickCount TickCount64 UserDomainName UserInteractive UserName Version WorkingSet", "Exit ExpandEnvironmentVariables GetCommandLineArgs GetEnvironmentVariable GetEnvironmentVariables GetFolderPath GetLogicalDrives SetEnvironmentVariable"),
                ("System.Char", "MaxValue MinValue", "ConvertFromUtf32 ConvertToUtf32 GetNumericValue IsControl IsDigit IsLetter IsLetterOrDigit IsLower IsNumber IsPunctuation IsSeparator IsSymbol IsUpper IsWhiteSpace ToLower ToLowerInvariant ToString ToUpper ToUpperInvariant"),
                ("System.Array", "", "BinarySearch Clear ConstrainedCopy Copy CreateInstance Empty IndexOf LastIndexOf Resize Reverse Sort"),
                ("System.Text.RegularExpressions.Regex", "", "Count Escape IsMatch Match Matches Replace Split Unescape"),
                ("System.Text.Encoding", "ASCII BigEndianUnicode Default Latin1 Unicode UTF32 UTF7 UTF8", "Convert GetEncoding GetEncodings"),
                ("System.Console", "BackgroundColor BufferHeight BufferWidth CapsLock CursorLeft CursorTop CursorVisible Error ForegroundColor In InputEncoding IsErrorRedirected IsInputRedirected IsOutputRedirected KeyAvailable NumberLock Out OutputEncoding Title WindowHeight WindowWidth", "Beep Clear ReadKey ReadLine ResetColor SetCursorPosition Write WriteLine"),
            ];
            let n = t.full_name();
            if let Some((_, p, m)) = KNOWN.iter().find(|k| k.0 == n) {
                o.extend(p.split_whitespace().map(|x| (x.to_string(), "Property")));
                o.extend(m.split_whitespace().map(|x| (x.to_string(), "Method")));
            } else {
                for (p, k) in [("MaxValue", "Property"), ("MinValue", "Property")] {
                    if let Some(Ok(_)) = crate::dotnet::static_prop(sh, &Rc::new(t.clone()), p) {
                        o.push((p.into(), k));
                    }
                }
                if !o.is_empty() {
                    o.extend(["Parse", "TryParse"].map(|x| (x.to_string(), "Method")));
                }
            }
            o.extend(["Equals", "ReferenceEquals"].map(|x| (x.to_string(), "Method")));
        }
    }
    o
}
