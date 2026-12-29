//! The classic WMI objects behind `[wmi]`, `[wmiclass]` and `[wmisearcher]`.

use crate::com::{self, ComObj};
use crate::wmi::*;
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::format::{col, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::members::no_overload;
use rsh_core::types::{enum_int, Ty};
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;
use windows::core::{IUnknown, Interface, BSTR, HSTRING};
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::*;
use windows::Win32::System::Wmi::*;

const NET: &str = "System.Management.";
const DEFAULT_NS: &str = "root\\cimv2";
const SYSTEM: [&str; 10] = ["__GENUS", "__CLASS", "__SUPERCLASS", "__DYNASTY", "__RELPATH", "__PROPERTY_COUNT", "__DERIVATION", "__SERVER", "__NAMESPACE", "__PATH"];

// ---- errors --------------------------------------------------------------------

fn wmi_text(hr: i32) -> String {
    status_text(hr).unwrap_or_else(|| com::message(hr))
}

fn fail<T>(hr: i32) -> R<T> {
    throw("System.Management.ManagementException", wmi_text(hr), "ManagementException", "NotSpecified", Value::Null)
}

fn ok<T>(r: windows::core::Result<T>) -> R<T> {
    r.or_else(|e| fail(e.code().0))
}

fn message(f: &Flow) -> String {
    match f {
        Flow::Throw(e) => e.exception_message().to_string(),
        _ => String::new(),
    }
}

const NO_STATE: &str = "Operation is not valid due to the current state of the object.";

fn no_state<T>() -> R<T> {
    throw("System.InvalidOperationException", NO_STATE, "InvalidOperationException", "NotSpecified", Value::Null)
}

/// Failure of a method of the WMI class, in the words of the shell.
fn method_failed<T>(name: &str, inner: &str, text: &str) -> R<T> {
    let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"{name}\" : \"{text}\""));
    x.inner = Some(Value::native(Exception::new(inner, text)));
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "WMIMethodException", "NotSpecified", Value::Null))))
}

/// Failure of a .NET method.
fn net_failed(r: R<Value>, name: &str, argc: usize) -> R<Value> {
    let Err(Flow::Throw(e)) = &r else { return r };
    let ty = e.exception.type_name();
    if e.fatal.get() || ty.starts_with("System.Management.Automation.") {
        return r;
    }
    let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"{name}\" with \"{argc}\" argument(s): \"{}\"", e.exception_message()));
    x.inner = Some(e.exception.clone());
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "DotNetMethodException", "NotSpecified", Value::Null))))
}

// ---- paths ---------------------------------------------------------------------

/// `\\server\namespace:relative` in its parts.
#[derive(Clone, Default)]
struct MPath {
    server: String,
    ns: String,
    rel: String,
}

impl MPath {
    fn parse(p: &str) -> MPath {
        let p = p.trim();
        let slash = p.starts_with("\\\\") || p.starts_with("//");
        // A colon inside a key value does not end the namespace.
        let (head, rel) = match p.find([':', '=', '"', '\'']) {
            Some(i) if p.as_bytes()[i] == b':' => (&p[..i], &p[i + 1..]),
            _ if slash || (p.contains(['\\', '/']) && !p.contains(['=', '"'])) || p.eq_ignore_ascii_case("root") => (p, ""),
            _ => ("", p),
        };
        let head = head.replace('/', "\\");
        let (server, ns) = match head.strip_prefix("\\\\") {
            Some(r) => r.split_once('\\').map_or((r.to_string(), String::new()), |x| (x.0.to_string(), x.1.to_string())),
            None => (String::new(), head.trim_start_matches('\\').to_string()),
        };
        MPath { server, ns, rel: rel.to_string() }
    }
    fn server(&self) -> &str {
        if self.server.is_empty() {
            "."
        } else {
            &self.server
        }
    }
    fn ns(&self) -> &str {
        if self.ns.is_empty() {
            DEFAULT_NS
        } else {
            &self.ns
        }
    }
    fn class(&self) -> &str {
        &self.rel[..self.rel.find(['.', '=']).unwrap_or(self.rel.len())]
    }
    fn has_keys(&self) -> bool {
        self.rel.contains(['.', '='])
    }
    fn singleton(&self) -> bool {
        self.rel.ends_with("=@")
    }
    fn text(&self) -> String {
        if self.server.is_empty() && self.ns.is_empty() {
            return self.rel.clone();
        }
        let base = format!("\\\\{}\\{}", self.server(), self.ns());
        if self.rel.is_empty() {
            base
        } else {
            format!("{base}:{}", self.rel)
        }
    }
}

/// `System.Management.ManagementPath`.
struct PathObj(RefCell<MPath>);

fn path_value(p: MPath) -> Value {
    Value::native(PathObj(RefCell::new(p)))
}

impl NativeObj for PathObj {
    fn type_name(&self) -> Rc<str> {
        "System.Management.ManagementPath".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Path", "RelativePath", "Server", "NamespacePath", "ClassName", "IsClass", "IsInstance", "IsSingleton"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Clone", "SetAsClass", "SetAsSingleton"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = self.0.borrow();
        let bare = p.server.is_empty() && p.ns.is_empty();
        Some(match n.to_ascii_lowercase().as_str() {
            "path" => Value::string(p.text()),
            "relativepath" => Value::str(&p.rel),
            "server" => Value::str(if bare { "" } else { p.server() }),
            "namespacepath" => Value::str(if bare { "" } else { p.ns() }),
            "classname" => Value::str(p.class()),
            "isclass" => Value::Bool(!p.rel.is_empty() && !p.has_keys()),
            "isinstance" => Value::Bool(p.has_keys()),
            "issingleton" => Value::Bool(p.singleton()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let v = v.to_string_lossy();
        let mut p = self.0.borrow_mut();
        match n.to_ascii_lowercase().as_str() {
            "path" => *p = MPath::parse(&v),
            "relativepath" => p.rel = v,
            "classname" => p.rel = v + &p.rel[p.class().len()..],
            "server" => p.server = v,
            "namespacepath" => p.ns = v.replace('/', "\\"),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !a.is_empty() {
            return None;
        }
        let mut p = self.0.borrow_mut();
        match n.to_ascii_lowercase().as_str() {
            "clone" => return Some(Ok(path_value(p.clone()))),
            "setasclass" => p.rel = p.class().to_string(),
            "setassingleton" => p.rel = format!("{}=@", p.class()),
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    fn to_str(&self) -> String {
        self.0.borrow().text()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- options and scopes -----------------------------------------------------------

/// Option objects are plain records that scripts fill in.
fn options(ty: &str) -> Option<Value> {
    let en = |t: &str, n: i64| enum_int(&format!("{NET}{t}"), n);
    let o = obj(&format!("{NET}{ty}"), []);
    let Value::Obj(p) = &o else { return None };
    let props: Vec<(&str, Value)> = match ty {
        "ConnectionOptions" => vec![
            ("Locale", Value::Null),
            ("Username", Value::Null),
            ("Password", Value::Null),
            ("SecurePassword", Value::Null),
            ("Authority", Value::Null),
            ("Impersonation", en("ImpersonationLevel", 3)),
            ("Authentication", en("AuthenticationLevel", -1)),
            ("EnablePrivileges", Value::Bool(false)),
        ],
        "EnumerationOptions" => vec![
            ("ReturnImmediately", Value::Bool(true)),
            ("BlockSize", Value::Int(1)),
            ("Rewindable", Value::Bool(true)),
            ("UseAmendedQualifiers", Value::Bool(false)),
            ("EnsureLocatable", Value::Bool(false)),
            ("PrototypeOnly", Value::Bool(false)),
            ("DirectRead", Value::Bool(false)),
            ("EnumerateDeep", Value::Bool(false)),
        ],
        "ObjectGetOptions" => vec![("UseAmendedQualifiers", Value::Bool(false))],
        "PutOptions" => vec![("UseAmendedQualifiers", Value::Bool(false)), ("Type", en("PutType", 3))],
        "EventWatcherOptions" => vec![("BlockSize", Value::Int(1))],
        "DeleteOptions" | "InvokeMethodOptions" => vec![],
        _ => return None,
    };
    let mut m = p.members.borrow_mut();
    for (k, v) in props {
        m.set(k.into(), Member::Prop(v));
    }
    m.set("Context".into(), Member::Prop(Value::array(vec![])));
    m.set("Timeout".into(), Member::Prop(Value::Span(i64::MAX)));
    drop(m);
    Some(o)
}

fn option(sh: &mut Shell, o: &Value, n: &str) -> Value {
    sh.try_member(o, n).ok().flatten().unwrap_or(Value::Null)
}

/// Seconds of a `Timeout` option, when it was set.
fn timeout(sh: &mut Shell, o: &Value) -> Option<u64> {
    match option(sh, o, "Timeout") {
        Value::Span(t) if t < i64::MAX && t >= 0 => Some((t / rsh_core::datetime::TICKS_SEC).max(1) as u64),
        _ => None,
    }
}

/// `System.Management.ManagementScope`.
struct Scope {
    path: RefCell<Value>,
    options: RefCell<Value>,
    conn: RefCell<Option<Rc<Conn>>>,
}

fn scope_value(p: MPath, options_: Option<Value>, conn: Option<Rc<Conn>>) -> Value {
    let p = MPath { server: p.server().into(), ns: p.ns().into(), rel: String::new() };
    Value::native(Scope { path: RefCell::new(path_value(p)), options: RefCell::new(options_.unwrap_or_else(|| options("ConnectionOptions").unwrap())), conn: RefCell::new(conn) })
}

/// A scope from a scope, a path or text.
fn to_scope(v: &Value) -> Value {
    let v = v.unwrap_base();
    if v.as_native::<Scope>().is_some() {
        return v;
    }
    scope_value(to_path(&v), None, None)
}

fn to_path(v: &Value) -> MPath {
    let v = v.unwrap_base();
    match v.as_native::<PathObj>() {
        Some(p) => p.0.borrow().clone(),
        None => MPath::parse(&v.to_string_lossy()),
    }
}

impl Scope {
    fn target(&self, sh: &mut Shell, p: &MPath) -> Rc<Target> {
        let o = self.options.borrow().clone();
        let user = option(sh, &o, "Username").to_string_lossy();
        let pass = match option(sh, &o, "SecurePassword") {
            Value::Native(n) if n.downcast::<rsh_core::dotnet::text::Secure>().is_some() => n.downcast::<rsh_core::dotnet::text::Secure>().unwrap().reveal(),
            _ => option(sh, &o, "Password").to_string_lossy(),
        };
        let imp = option(sh, &o, "Impersonation").as_i64().unwrap_or(3);
        let auth = option(sh, &o, "Authentication").as_i64().unwrap_or(-1);
        let base = Target::host(p.server(), (!user.is_empty()).then(|| Auth::new(&user, &pass)));
        if (imp == 3 || imp == 0) && auth < 0 {
            return base;
        }
        Rc::new(Target {
            host: base.host.clone(),
            cred: (!user.is_empty()).then(|| Auth::new(&user, &pass)),
            auth_level: if auth < 0 { base.auth_level } else { auth as u32 },
            imp_level: if imp == 0 { base.imp_level } else { imp as u32 },
        })
    }
    fn connect(&self, sh: &mut Shell) -> R<Rc<Conn>> {
        if let Some(c) = &*self.conn.borrow() {
            return Ok(c.clone());
        }
        let p = to_path(&self.path.borrow());
        let t = self.target(sh, &p);
        let c = ok(Conn::open(&t, p.ns()))?;
        *self.conn.borrow_mut() = Some(c.clone());
        Ok(c)
    }
}

impl NativeObj for Scope {
    fn type_name(&self) -> Rc<str> {
        "System.Management.ManagementScope".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["IsConnected", "Options", "Path"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Clone", "Connect"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "isconnected" => Value::Bool(self.conn.borrow().is_some()),
            "options" => self.options.borrow().clone(),
            "path" => self.path.borrow().clone(),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "options" => *self.options.borrow_mut() = v.clone(),
            "path" => *self.path.borrow_mut() = path_value(to_path(v)),
            _ => return None,
        }
        *self.conn.borrow_mut() = None;
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("connect", []) => Some(self.connect(sh).map(|_| Value::Empty)),
            ("clone", []) => Some(Ok(scope_value(to_path(&self.path.borrow()), Some(self.options.borrow().clone()), None))),
            _ => None,
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- values ----------------------------------------------------------------------

/// Classic objects keep dates and references as text.
fn raw_type(t: CimTy) -> CimTy {
    match t.elem() {
        CimTy::DATETIME | CimTy::REFERENCE if t.is_array() => CimTy::STRING.array(),
        CimTy::DATETIME | CimTy::REFERENCE => CimTy::STRING,
        _ => t,
    }
}

fn embedded(conn: &Rc<Conn>, u: Option<IUnknown>) -> Value {
    match u.and_then(|u| u.cast::<IWbemClassObject>().ok()) {
        Some(o) => Mo::wrap(Kind::Base, conn, o),
        None => Value::Null,
    }
}

fn read(conn: &Rc<Conn>, v: &VARIANT, wbem: i32) -> Value {
    let t = CimTy::from_wbem(wbem);
    if t.elem() != CimTy::INSTANCE {
        return from_wbem(conn, v, raw_type(t));
    }
    if t.is_array() {
        let list = com::from_variant(v);
        if list.is_null() {
            return Value::Null;
        }
        let items = list.to_vec().iter().map(|x| embedded(conn, x.as_native::<ComObj>().and_then(|c| c.unknown()))).collect();
        return Value::typed_array(Ty::Named("System.Management.ManagementBaseObject".into()), items);
    }
    unsafe {
        let h = &v.Anonymous.Anonymous;
        embedded(conn, if h.vt == VT_UNKNOWN { (*h.Anonymous.punkVal).clone() } else { None })
    }
}

fn unknown_of(v: &Value) -> Option<IUnknown> {
    v.unwrap_base().as_native::<Mo>()?.obj()?.cast().ok()
}

fn write(conn: &Conn, o: &IWbemClassObject, name: &str, v: &Value) -> R<()> {
    let Some((_, wt, _)) = prop(o, name) else { return fail(0x8004_1002_u32 as i32) };
    let t = CimTy::from_wbem(wt);
    let v = v.unwrap_base();
    let send = |x: VARIANT| ok(unsafe { o.Put(&HSTRING::from(name), 0, &x, 0) });
    match (t.elem(), &v) {
        (_, Value::Null) => put(conn, o, name, &v, None),
        (CimTy::DATETIME | CimTy::REFERENCE, _) => put(conn, o, name, &text_of(&v), Some(raw_type(t))),
        (CimTy::INSTANCE, _) if t.is_array() => {
            let items: Vec<Value> = v.to_vec().iter().filter_map(unknown_of).map(ComObj::wrap_unknown).collect();
            send(com::vector(VT_UNKNOWN, &items)?)
        }
        (CimTy::INSTANCE, _) => match unknown_of(&v) {
            Some(u) => send(com::to_variant(&ComObj::wrap_unknown(u))?),
            None => put(conn, o, name, &v, None),
        },
        _ => put(conn, o, name, &v, None),
    }
}

/// Dates in the form of WMI, objects by their path.
fn text_of(v: &Value) -> Value {
    match v {
        Value::Date(_) | Value::Span(_) => Value::string(to_dmtf(v)),
        Value::Array(a) => Value::array(a.items.borrow().iter().map(text_of).collect()),
        v => match v.as_native::<Mo>() {
            Some(m) => Value::string(m.to_str()),
            None => v.clone(),
        },
    }
}

// ---- objects ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Base,
    Object,
    Class,
}

struct Inner {
    kind: Kind,
    scope: RefCell<Value>,
    options: RefCell<Value>,
    /// What to load when the object itself is not there yet.
    path: RefCell<MPath>,
    obj: RefCell<Option<IWbemClassObject>>,
    conn: RefCell<Option<Rc<Conn>>>,
}

#[derive(Clone)]
pub struct Mo(Rc<Inner>);

/// Parameters of a method, sorted by their `ID`.
fn parameters(sig: &Option<IWbemClassObject>) -> Vec<(String, CimTy, Option<String>)> {
    let Some(o) = sig else { return vec![] };
    let mut v: Vec<(i64, String, CimTy, Option<String>)> = names(o, false)
        .into_iter()
        .map(|n| {
            let q = unsafe { o.GetPropertyQualifierSet(&HSTRING::from(&*n)) }.ok();
            let id = q.as_ref().and_then(|q| qualifier(q, "ID")).and_then(|v| v.as_i64()).unwrap_or(0);
            let class = q.as_ref().and_then(|q| qualifier(q, "CIMTYPE")).and_then(|v| v.to_string_lossy().split_once(':').map(|x| x.1.to_string()));
            let t = prop(o, &n).map_or(CimTy::STRING, |p| CimTy::from_wbem(p.1));
            (id, n, t, class)
        })
        .collect();
    v.sort_by_key(|p| p.0);
    v.into_iter().map(|p| (p.1, p.2, p.3)).collect()
}

fn type_text(t: CimTy, class: &Option<String>, short: bool) -> String {
    if t.elem() == CimTy::INSTANCE {
        let c = class.as_ref().map(|c| format!("#{c}")).unwrap_or_default();
        return format!("System.Management.ManagementObject{c}{}", if t.is_array() { "[]" } else { "" });
    }
    let e = raw_type(t).ty();
    let e = if short { e.display_name() } else { e.full_name() };
    if t.is_array() {
        e + "[]"
    } else {
        e
    }
}

impl Mo {
    fn make(kind: Kind, scope: Value, path: MPath) -> Mo {
        Mo(Rc::new(Inner { kind, scope: RefCell::new(scope), options: RefCell::new(options("ObjectGetOptions").unwrap()), path: RefCell::new(path), obj: RefCell::default(), conn: RefCell::default() }))
    }
    fn wrap(kind: Kind, conn: &Rc<Conn>, o: IWbemClassObject) -> Value {
        let host = conn.target.host.as_deref().unwrap_or(".").to_string();
        let ns = conn.ns.replace('/', "\\");
        let rel = text(&o, "__RELPATH").unwrap_or_default();
        let m = Mo::make(kind, scope_value(MPath { server: host, ns, rel: String::new() }, None, Some(conn.clone())), MPath { rel, ..MPath::default() });
        *m.0.obj.borrow_mut() = Some(o);
        *m.0.conn.borrow_mut() = Some(conn.clone());
        Value::native(m)
    }
    /// A result of a query: an instance or a class.
    fn result(conn: &Rc<Conn>, o: IWbemClassObject) -> Value {
        let class = prop(&o, "__GENUS").map(|p| com::from_variant(&p.0)).and_then(|v| v.as_i64()) == Some(1);
        Self::wrap(if class { Kind::Class } else { Kind::Object }, conn, o)
    }

    fn conn(&self, sh: Option<&mut Shell>) -> R<Rc<Conn>> {
        if let Some(c) = &*self.0.conn.borrow() {
            return Ok(c.clone());
        }
        let p = self.0.path.borrow().clone();
        let scope = self.0.scope.borrow().clone();
        let s = scope.as_native::<Scope>().unwrap();
        let c = if !p.server.is_empty() || !p.ns.is_empty() {
            let t = match sh {
                Some(sh) => s.target(sh, &p),
                None => Target::host(p.server(), None),
            };
            ok(Conn::open(&t, p.ns()))?
        } else {
            match sh {
                Some(sh) => s.connect(sh)?,
                None => {
                    let sp = to_path(&s.path.borrow());
                    ok(Conn::open(&Target::host(sp.server(), None), sp.ns()))?
                }
            }
        };
        *self.0.conn.borrow_mut() = Some(c.clone());
        Ok(c)
    }

    /// Reads the object its path names.
    fn load(&self, sh: Option<&mut Shell>) -> R<IWbemClassObject> {
        let p = self.0.path.borrow().clone();
        let o = if p.rel.is_empty() && self.0.kind == Kind::Object {
            com::init();
            ok(unsafe { CoCreateInstance(&WbemClassObject, None, CLSCTX_INPROC_SERVER) })?
        } else {
            let wrong = match self.0.kind {
                Kind::Class => p.has_keys(),
                _ => !p.has_keys(),
            };
            if !p.rel.is_empty() && !p.has_keys() && !valid(&p.rel) {
                return fail(0x8004_1008_u32 as i32);
            }
            if wrong {
                return throw("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'path')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null);
            }
            ok(self.conn(sh)?.object(&p.rel))?
        };
        *self.0.obj.borrow_mut() = Some(o.clone());
        Ok(o)
    }
    fn obj(&self) -> Option<IWbemClassObject> {
        if let Some(o) = &*self.0.obj.borrow() {
            return Some(o.clone());
        }
        self.load(None).ok()
    }
    fn need(&self, sh: &mut Shell) -> R<IWbemClassObject> {
        let o = self.0.obj.borrow().clone();
        match o {
            Some(o) => Ok(o),
            None => self.load(Some(sh)),
        }
    }
    fn system(&self, n: &str) -> Option<String> {
        self.obj().and_then(|o| text(&o, n)).filter(|t| !t.is_empty())
    }
    fn class_name(&self) -> String {
        self.system("__CLASS").unwrap_or_default()
    }
    fn value(&self, n: &str) -> Option<Value> {
        let (v, t, _) = prop(&self.obj()?, n)?;
        let conn = self.conn(None).ok()?;
        Some(read(&conn, &v, t))
    }
    /// Definition of the class: the methods live there.
    fn schema(&self) -> Option<Rc<Schema>> {
        if self.0.kind == Kind::Base {
            return None;
        }
        self.conn(None).ok()?.schema(&self.class_name())
    }
    fn path_text(&self) -> Option<String> {
        self.system("__PATH")
    }
    fn path_value(&self) -> Value {
        match self.path_text() {
            Some(p) => path_value(MPath::parse(&p)),
            None if self.0.obj.borrow().is_none() => path_value(self.0.path.borrow().clone()),
            None => path_value(MPath { rel: self.system("__RELPATH").filter(|_| self.0.kind != Kind::Base).unwrap_or_default(), ..MPath::default() }),
        }
    }

    /// Methods this object offers: static ones on classes, others on instances.
    fn wmi_methods(&self) -> Vec<(String, Option<IWbemClassObject>)> {
        let Some(s) = self.schema() else { return vec![] };
        methods(&s.obj)
            .into_iter()
            .filter(|m| {
                let q = unsafe { s.obj.GetMethodQualifierSet(&HSTRING::from(&*m.0)) }.ok();
                q.and_then(|q| qualifier(&q, "static")).is_some_and(|v| v.truthy()) == (self.0.kind == Kind::Class)
            })
            .map(|m| (m.0, m.1))
            .collect()
    }

    /// Path that names this object to the server.
    fn target_path(&self) -> Option<String> {
        self.system(if self.0.kind == Kind::Class { "__CLASS" } else { "__RELPATH" })
    }

    fn exec(&self, sh: &mut Shell, name: &str, input: Option<&IWbemClassObject>) -> R<Option<IWbemClassObject>> {
        let Some(path) = self.target_path() else { return no_state() };
        let conn = self.conn(Some(sh))?;
        let mut out = None;
        ok(unsafe { conn.svc.ExecMethod(&BSTR::from(path), &BSTR::from(name), WBEM_GENERIC_FLAG_TYPE(0), None, input, Some(&mut out), None) })?;
        Ok(out)
    }

    /// Input parameters of a method, empty, and their names in order.
    fn input(&self, name: &str) -> R<(Option<IWbemClassObject>, Vec<(String, CimTy, Option<String>)>)> {
        let Some(s) = self.schema() else { return no_state() };
        let (mut i, mut o) = (None, None);
        ok(unsafe { s.obj.GetMethod(&HSTRING::from(name), 0, &mut i, &mut o) })?;
        let list = parameters(&i);
        Ok((i.map(|i| ok(unsafe { i.SpawnInstance(0) })).transpose()?, list))
    }

    /// Calls a method of the class as `$object.Method(...)`.
    fn invoke(&self, sh: &mut Shell, name: &str, a: &[Value]) -> R<Value> {
        let (input, list) = self.input(name)?;
        if a.len() > list.len() {
            return no_overload(name, a.len());
        }
        let conn = self.conn(Some(sh))?;
        for (n, (v, (p, t, _))) in a.iter().zip(&list).enumerate() {
            let v = v.unwrap_base();
            if v.is_null() {
                continue;
            }
            let bad = |ty: &str, why: String| {
                throw(
                    "System.Management.Automation.MethodException",
                    format!("Cannot convert argument \"{n}\", with value: \"{}\", for \"{name}\" to type \"{ty}\": \"{why}\"", v.to_string_lossy()),
                    "MethodArgumentConversionInvalidCastArgument",
                    "NotSpecified",
                    Value::Null,
                )
            };
            let v = match t.elem() {
                CimTy::INSTANCE | CimTy::DATETIME | CimTy::REFERENCE => v.clone(),
                _ if t.is_array() => v.clone(),
                _ => match sh.convert(&v, &t.ty()) {
                    Ok(v) => v,
                    Err(e) => return bad(&t.ty().full_name(), message(&e)),
                },
            };
            if let Err(e) = write(&conn, input.as_ref().unwrap(), p, &v) {
                return bad(&type_text(*t, &None, false), message(&e));
            }
        }
        match self.exec(sh, name, input.as_ref()) {
            Ok(Some(o)) => Ok(Mo::wrap(Kind::Base, &conn, o)),
            Ok(None) => Ok(Value::Null),
            Err(Flow::Throw(e)) => method_failed(name, &e.exception.type_name(), &e.exception_message()),
            Err(e) => Err(e),
        }
    }

    /// `InvokeMethod(name, arguments)`: returns the return value and leaves
    /// output parameters in the array.
    fn invoke_method(&self, sh: &mut Shell, a: &[Value]) -> R<Value> {
        let name = a[0].to_str();
        if self.target_path().is_none() {
            return no_state();
        }
        let given = a.get(1).map(|v| v.unwrap_base()).unwrap_or(Value::Null);
        if a.len() == 3 || given.as_native::<Mo>().is_some() {
            let conn = self.conn(Some(sh))?;
            let input = given.as_native::<Mo>().and_then(|m| m.obj());
            return Ok(self.exec(sh, &name, input.as_ref())?.map_or(Value::Null, |o| Mo::wrap(Kind::Base, &conn, o)));
        }
        let (input, list) = match self.input(&name) {
            Err(Flow::Throw(_)) => return fail(0x8004_1055_u32 as i32),
            r => r?,
        };
        let conn = self.conn(Some(sh))?;
        let args = if given.is_null() { vec![] } else { given.to_vec() };
        for (v, (p, ..)) in args.iter().zip(&list) {
            if !v.is_null() {
                write(&conn, input.as_ref().unwrap(), p, v)?;
            }
        }
        let Some(out) = self.exec(sh, &name, input.as_ref())? else { return Ok(Value::Null) };
        if let Value::Array(dest) = &given {
            // Output parameters follow the input parameters by `ID`.
            let (mut i, mut o) = (None, None);
            if let Some(s) = self.schema() {
                ok(unsafe { s.obj.GetMethod(&HSTRING::from(&*name), 0, &mut i, &mut o) })?;
            }
            let mut dest = dest.items.borrow_mut();
            for (n, ..) in parameters(&o) {
                let Some(q) = o.as_ref().and_then(|o| unsafe { o.GetPropertyQualifierSet(&HSTRING::from(&*n)) }.ok()) else { continue };
                let id = qualifier(&q, "ID").and_then(|v| v.as_i64());
                if let (Some(id), Some((v, t, _))) = (id, prop(&out, &n)) {
                    if let Some(d) = usize::try_from(id).ok().and_then(|i| dest.get_mut(i)) {
                        *d = read(&conn, &v, t);
                    }
                }
            }
        }
        Ok(prop(&out, "ReturnValue").map_or(Value::Null, |(v, t, _)| read(&conn, &v, t)))
    }

    fn save(&self, sh: &mut Shell, a: &[Value]) -> R<Value> {
        let o = self.need(sh)?;
        let conn = self.conn(Some(sh))?;
        let flags = a.first().map_or(0, |v| match option(sh, v, "Type").as_i64() {
            Some(1) => WBEM_FLAG_UPDATE_ONLY.0,
            Some(2) => WBEM_FLAG_CREATE_ONLY.0,
            _ => 0,
        });
        let path = if self.0.kind == Kind::Class {
            ok(unsafe { conn.svc.PutClass(&o, WBEM_GENERIC_FLAG_TYPE(flags), None, None) })?;
            Some(self.class_name())
        } else {
            ok(conn.put(&o, flags))?.or_else(|| self.system("__RELPATH"))
        };
        let Some(path) = path else { return Ok(Value::Null) };
        // The server fills in the path and the default values.
        if let Ok(new) = conn.object(&path) {
            *self.0.obj.borrow_mut() = Some(new);
        }
        let p = MPath::parse(&path);
        Ok(path_value(MPath { server: if p.server.is_empty() { conn.target.host.as_deref().unwrap_or(".").into() } else { p.server }, ns: conn.ns.replace('/', "\\"), rel: p.rel }))
    }

    /// Runs a query about this object.
    fn related(&self, sh: &mut Shell, what: &str, a: &[Value]) -> R<Value> {
        let Some(path) = self.target_path() else { return no_state() };
        let mut cond = Vec::new();
        for (v, k) in a.iter().zip(if what == "associators" { &["ResultClass", "AssocClass", "RequiredQualifier", "RequiredAssocQualifier", "ResultRole", "Role"][..] } else { &["ResultClass", "RequiredQualifier", "Role"][..] }) {
            if v.truthy() {
                cond.push(format!("{k} = {}", v.to_str()));
            }
        }
        if a.get(6).is_some_and(|v| v.truthy()) {
            cond.push("ClassDefsOnly".into());
        }
        if self.0.kind == Kind::Class {
            cond.push("SchemaOnly".into());
        }
        let mut q = format!("{what} of {{{path}}}");
        if !cond.is_empty() {
            q += &format!(" where {}", cond.join(" "));
        }
        let conn = self.conn(Some(sh))?;
        let e = conn.query("WQL", &q, 0);
        found(sh, &conn, e, None)
    }

    fn classes(&self, sh: &mut Shell, a: &[Value], instances: bool) -> R<Value> {
        let conn = self.conn(Some(sh))?;
        let deep = a.first().is_some_and(|o| option(sh, o, "EnumerateDeep").truthy());
        let f = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0 | if deep { 0 } else { WBEM_FLAG_SHALLOW.0 });
        let class = BSTR::from(self.class_name());
        let e = unsafe {
            if instances {
                conn.svc.CreateInstanceEnum(&class, f, None)
            } else {
                conn.svc.CreateClassEnum(&class, f, None)
            }
        };
        found(sh, &conn, e, None)
    }

    fn qualifiers(&self, of: Owner) -> Value {
        let set = self.obj().and_then(|o| of.set(self, &o));
        let items = set.map(|q| qualifier_list(&q)).unwrap_or_default();
        let items = items
            .into_iter()
            .map(|(n, v, f)| {
                let name: Rc<str> = n.into();
                Value::native(Record {
                    ty: "System.Management.QualifierData",
                    name: name.clone(),
                    props: vec![
                        ("Name", Value::Str(name)),
                        ("Value", v),
                        ("IsAmended", Value::Bool(f & 0x80 != 0)),
                        ("IsLocal", Value::Bool(f & 0x60 == 0)),
                        ("PropagatesToInstance", Value::Bool(f & 1 != 0)),
                        ("PropagatesToSubclass", Value::Bool(f & 2 != 0)),
                        ("IsOverridable", Value::Bool(f & 0x10 == 0)),
                    ],
                })
            })
            .collect();
        Value::native(Coll { ty: "System.Management.QualifierDataCollection", items, of: Some((self.clone(), of)) })
    }

    fn properties(&self, system: bool) -> Value {
        let list = if system { SYSTEM.map(String::from).to_vec() } else { self.obj().map(|o| names(&o, false)).unwrap_or_default() };
        let items = list.into_iter().map(|n| Value::native(PropData { of: self.clone(), name: n.into(), system })).collect();
        Value::native(Coll { ty: "System.Management.PropertyDataCollection", items, of: Some((self.clone(), Owner::Properties)) })
    }

    fn method_data(&self) -> Value {
        let list = self.schema().map(|s| methods(&s.obj)).unwrap_or_default();
        let conn = self.conn(None).ok();
        let items = list
            .into_iter()
            .map(|(n, i, o)| {
                let name: Rc<str> = n.into();
                let origin = self.obj().and_then(|o| unsafe { o.GetMethodOrigin(&HSTRING::from(&*name)) }.ok()).map(|b| b.to_string());
                let w = |x: Option<IWbemClassObject>| match (x, &conn) {
                    (Some(x), Some(c)) => Mo::wrap(Kind::Base, c, x),
                    _ => Value::Null,
                };
                Value::native(Record {
                    ty: "System.Management.MethodData",
                    name: name.clone(),
                    props: vec![
                        ("Name", Value::Str(name.clone())),
                        ("InParameters", w(i)),
                        ("OutParameters", w(o)),
                        ("Origin", Value::opt_str(origin.map(Rc::from).as_ref())),
                        ("Qualifiers", self.qualifiers(Owner::Method(name))),
                    ],
                })
            })
            .collect();
        Value::native(Coll { ty: "System.Management.MethodDataCollection", items, of: None })
    }
}

fn valid(class: &str) -> bool {
    !class.is_empty() && class.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Results of a WMI enumeration.
fn found(sh: &mut Shell, conn: &Rc<Conn>, e: windows::core::Result<IEnumWbemClassObject>, limit: Option<u64>) -> R<Value> {
    let mut items = Vec::new();
    let mut code = 0;
    let c = conn.clone();
    let e = e.inspect_err(|e| code = e.code().0);
    let r = conn.each(sh, e, limit, &|| Value::Null, |_, o| {
        items.push(Mo::result(&c, o));
        Ok(())
    })?;
    if let Err(e) = r {
        // The record names the code in its id.
        let hr = e.id.rsplit("0x").next().and_then(|h| u32::from_str_radix(h, 16).ok()).map_or(code, |h| h as i32);
        let text = wmi_text(hr);
        let mut x = Exception::new("System.Management.Automation.RuntimeException", &format!("An error occurred while enumerating through a collection: {text}."));
        x.inner = Some(Value::native(Exception::new("System.Management.ManagementException", &text)));
        return Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "BadEnumeration", "InvalidOperation", Value::Null))));
    }
    Ok(Value::native(Coll { ty: "System.Management.ManagementObjectCollection", items, of: None }))
}

impl NativeObj for Mo {
    fn type_name(&self) -> Rc<str> {
        match self.0.kind {
            Kind::Base => "System.Management.ManagementBaseObject",
            Kind::Object => "System.Management.ManagementObject",
            Kind::Class => "System.Management.ManagementClass",
        }
        .into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let ty = self.type_name();
        let mut v: Vec<Rc<str>> = Vec::new();
        let class = self.class_name();
        if !class.is_empty() {
            let ns = self.system("__NAMESPACE").unwrap_or_default();
            let mut all = vec![class];
            all.extend(self.value("__DERIVATION").map(|d| d.to_vec()).unwrap_or_default().iter().map(|d| d.to_string_lossy()));
            v.extend(all.iter().map(|c| Rc::from(format!("{ty}#{ns}\\{c}"))));
            v.extend(all.iter().map(|c| Rc::from(format!("{ty}#{c}"))));
        }
        let chain = ["System.Management.ManagementClass", "System.Management.ManagementObject", "System.Management.ManagementBaseObject"];
        v.extend(chain.iter().skip_while(|t| **t != &*ty).map(|t| Rc::from(*t)));
        v.extend(["System.ComponentModel.Component", "System.MarshalByRefObject", "System.Object"].map(Rc::from));
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = self.shown().unwrap_or_default();
        v.pop();
        let more: &[&str] = match self.0.kind {
            Kind::Base => &["Properties", "SystemProperties", "Qualifiers", "ClassPath", "Site", "Container"],
            Kind::Object => &["Scope", "Path", "Options", "ClassPath", "Properties", "SystemProperties", "Qualifiers", "Site", "Container"],
            Kind::Class => &["Path", "Derivation", "Methods", "Scope", "Options", "ClassPath", "Properties", "SystemProperties", "Qualifiers", "Site", "Container"],
        };
        v.extend(more.iter().map(|n| Rc::from(*n)));
        v
    }
    fn shown(&self) -> Option<Vec<Rc<str>>> {
        let mut v: Vec<Rc<str>> = SYSTEM.map(Rc::from).to_vec();
        if self.0.kind != Kind::Class {
            v.extend(self.obj().map(|o| names(&o, false)).unwrap_or_default().into_iter().map(Rc::from));
        }
        v.push("PSComputerName".into());
        Some(v)
    }
    /// Scripts see the members of the WMI class, not those of .NET.
    fn foreign(&self) -> bool {
        true
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let mut o: Vec<(String, &'static str, String)> = SYSTEM
            .iter()
            .map(|n| {
                let t = match *n {
                    "__GENUS" | "__PROPERTY_COUNT" => "int",
                    "__DERIVATION" => "string[]",
                    _ => "string",
                };
                (n.to_string(), "Property", format!("{t} {n} {{get;set;}}"))
            })
            .collect();
        let obj = self.obj();
        if let (Some(x), true) = (&obj, self.0.kind != Kind::Class) {
            for n in names(x, false) {
                let t = prop(x, &n).map_or(CimTy::STRING, |p| CimTy::from_wbem(p.1));
                let q = unsafe { x.GetPropertyQualifierSet(&HSTRING::from(&*n)) }.ok();
                let class = q.and_then(|q| qualifier(&q, "CIMTYPE")).and_then(|v| v.to_string_lossy().split_once(':').map(|x| x.1.to_string()));
                o.push((n.clone(), "Property", format!("{} {n} {{get;set;}}", type_text(t, &class, true))));
            }
        }
        for (n, sig) in self.wmi_methods() {
            let p: Vec<String> = parameters(&sig).iter().map(|(n, t, c)| format!("{} {n}", type_text(*t, c, false))).collect();
            o.push((n.clone(), "Method", format!("System.Management.ManagementBaseObject {n}({})", p.join(", "))));
        }
        if self.0.kind != Kind::Base {
            for n in ["ConvertFromDateTime", "ConvertToDateTime"] {
                o.push((n.into(), "ScriptMethod", format!("System.Object {n}();")));
            }
        }
        Some(o)
    }
    fn get(&self, n: &str) -> Option<Value> {
        let low = n.to_ascii_lowercase();
        // The properties of a class are declarations, not values.
        if self.0.kind != Kind::Class || low.starts_with("__") {
            if let Some(v) = self.value(n) {
                // Windows gives this date as text in the US order.
                if let ("installedon", Value::Str(s), true) = (&*low, &v, self.class_name().eq_ignore_ascii_case("Win32_QuickFixEngineering")) {
                    return Some(rsh_core::datetime::parse(s, &rsh_core::culture::invariant()).map_or(Value::Null, Value::Date));
                }
                return Some(v);
            }
        }
        let class = self.0.kind == Kind::Class;
        Some(match low.as_str() {
            "scope" if self.0.kind != Kind::Base => self.0.scope.borrow().clone(),
            "options" if self.0.kind != Kind::Base => self.0.options.borrow().clone(),
            "path" if self.0.kind != Kind::Base => self.path_value(),
            "classpath" => {
                let c = self.class_name();
                let p = self.path_text().map(|p| MPath::parse(&p)).unwrap_or_default();
                path_value(MPath { rel: c, ..p })
            }
            "properties" => self.properties(false),
            "systemproperties" => self.properties(true),
            "qualifiers" => self.qualifiers(Owner::Object),
            "site" | "container" => Value::Null,
            "derivation" if class => self.value("__DERIVATION").unwrap_or(Value::Null),
            "methods" if class => self.method_data(),
            n if SYSTEM.iter().any(|s| s.eq_ignore_ascii_case(n)) => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let known = (self.0.kind != Kind::Class || n.starts_with("__")) && self.obj().is_some_and(|o| prop(&o, n).is_some());
        if known {
            let (o, conn) = (self.obj()?, match self.conn(None) {
                Ok(c) => c,
                Err(e) => return Some(Err(e)),
            });
            return Some(write(&conn, &o, n, v).or_else(|e| {
                let t = prop(&o, n).map_or(CimTy::STRING, |p| CimTy::from_wbem(p.1));
                let text = match &e {
                    Flow::Throw(x) if x.id.starts_with("InvalidCast") => format!("Cannot convert value \"{}\" to type \"{}\". Error: \"The input string '{}' was not in a correct format.\"", v.to_str(), type_text(t, &None, false), v.to_str()),
                    e => message(e),
                };
                let mut x = Exception::new("System.Management.Automation.SetValueInvocationException", &format!("Exception setting \"{n}\": \"{text}\""));
                x.inner = Some(Value::native(Exception::new("System.Management.Automation.PSInvalidCastException", &text)));
                Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "CatchFromBaseAdapterSetValue", "NotSpecified", Value::Null))))
            }));
        }
        match n.to_ascii_lowercase().as_str() {
            "path" if self.0.kind != Kind::Base => {
                *self.0.path.borrow_mut() = to_path(v);
                *self.0.obj.borrow_mut() = None;
                *self.0.conn.borrow_mut() = None;
            }
            "scope" if self.0.kind != Kind::Base => {
                *self.0.scope.borrow_mut() = to_scope(v);
                *self.0.conn.borrow_mut() = None;
            }
            "options" if self.0.kind != Kind::Base => *self.0.options.borrow_mut() = v.clone(),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        self.value(&i.to_str())
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        let o = self.obj()?;
        Some(self.conn(None).and_then(|c| write(&c, &o, &i.to_str(), v)))
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        // Methods of the WMI class win over those of the .NET object.
        if let Some(s) = self.schema() {
            let (mut i, mut o) = (None, None);
            if unsafe { s.obj.GetMethod(&HSTRING::from(n), 0, &mut i, &mut o) }.is_ok() {
                let name = methods(&s.obj).into_iter().map(|m| m.0).find(|m| m.eq_ignore_ascii_case(n)).unwrap_or_else(|| n.to_string());
                return Some(self.invoke(sh, &name, a));
            }
        }
        let class = self.0.kind == Kind::Class;
        let object = self.0.kind != Kind::Base;
        let r = Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("dispose", []) => Ok(Value::Empty),
            ("clone", []) => self.need(sh).and_then(|o| ok(unsafe { o.Clone() })).and_then(|o| Ok(Mo::wrap(self.0.kind, &self.conn(Some(sh))?, o))),
            ("equals", [o]) => Ok(Value::Bool(me.same(&o.unwrap_base()))),
            ("compareto", [o, f]) => (|| {
                let (x, y) = (self.need(sh)?, o.unwrap_base().as_native::<Mo>().and_then(|m| m.obj()));
                let r = unsafe { x.CompareTo(WBEM_COMPARISON_FLAG(f.as_i64().unwrap_or(0) as i32), y.as_ref()) };
                // Different objects are a success code, which `Result` hides.
                Ok(Value::Bool(r.is_ok() && y.is_some_and(|y| unsafe { x.GetObjectText(0).ok() == y.GetObjectText(0).ok() })))
            })(),
            ("gettext", [f]) if matches!(f.to_str().to_ascii_lowercase().as_str(), "mof" | "0") => self.need(sh).and_then(|o| ok(unsafe { o.GetObjectText(0) })).map(|t| Value::string(t.to_string())),
            ("getpropertyvalue", [p]) => match self.value(&p.to_str()) {
                Some(v) => Ok(v),
                None => fail(0x8004_1002_u32 as i32),
            },
            ("setpropertyvalue", [p, v]) => (|| {
                let (o, c) = (self.need(sh)?, self.conn(Some(sh))?);
                write(&c, &o, &p.to_str(), v).map(|_| Value::Empty)
            })(),
            ("getqualifiervalue", [q]) => self.qualifier(sh, Owner::Object, &q.to_str()),
            ("getpropertyqualifiervalue", [p, q]) => self.qualifier(sh, Owner::Property(p.to_str()), &q.to_str()),
            ("setqualifiervalue", [q, v]) => self.set_qualifier(&Owner::Object, &q.to_str(), v, 0x13),
            ("setpropertyqualifiervalue", [p, q, v]) => self.set_qualifier(&Owner::Property(p.to_str()), &q.to_str(), v, 0x13),
            ("get", []) if object => self.load(Some(sh)).map(|_| Value::Empty),
            ("put", [] | [_]) if object => self.save(sh, a),
            ("delete", [] | [_]) if object => (|| {
                let Some(p) = self.target_path() else { return no_state() };
                let (p, c) = (BSTR::from(p), self.conn(Some(sh))?);
                let f = WBEM_GENERIC_FLAG_TYPE(0);
                ok(unsafe { if class { c.svc.DeleteClass(&p, f, None, None) } else { c.svc.DeleteInstance(&p, f, None, None) } }).map(|_| Value::Empty)
            })(),
            ("getmethodparameters", [m]) if object => self.input(&m.to_str()).and_then(|(i, _)| {
                Ok(match i {
                    Some(i) => Mo::wrap(Kind::Base, &self.conn(Some(sh))?, i),
                    None => Value::Null,
                })
            }),
            ("invokemethod", [_, _] | [_, _, _]) if object => self.invoke_method(sh, a),
            ("getrelated", _) if object => self.related(sh, "associators", a),
            ("getrelationships", _) if object => self.related(sh, "references", a),
            ("getrelatedclasses", _) if class => self.related(sh, "associators", a),
            ("getrelationshipclasses", _) if class => self.related(sh, "references", a),
            ("getinstances", [] | [_]) if class => self.classes(sh, a, true),
            ("getsubclasses", [] | [_]) if class => self.classes(sh, a, false),
            ("createinstance", []) if class => self.need(sh).and_then(|o| ok(unsafe { o.SpawnInstance(0) })).and_then(|o| Ok(Mo::wrap(Kind::Object, &self.conn(Some(sh))?, o))),
            ("derive", [name]) if class => (|| {
                let (o, c) = (self.need(sh)?, self.conn(Some(sh))?);
                let d = ok(unsafe { o.SpawnDerivedClass(0) })?;
                write(&c, &d, "__CLASS", &Value::Str(name.to_str()))?;
                Ok(Mo::wrap(Kind::Class, &c, d))
            })(),
            ("converttodatetime", [d]) if object => to_date(&d.to_str()),
            ("convertfromdatetime", [d]) if object => sh.convert(d, &Ty::DateTime).map(|d| Value::string(to_dmtf(&d))),
            _ => return None,
        });
        r.map(|r| net_failed(r, n, a.len()))
    }
    fn to_str(&self) -> String {
        match self.0.kind {
            Kind::Base => "System.Management.ManagementBaseObject".into(),
            _ if self.0.obj.borrow().is_none() => self.0.path.borrow().text(),
            _ => self.path_text().unwrap_or_default(),
        }
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Mo>().is_some_and(|o| Rc::ptr_eq(&o.0, &self.0))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn to_date(s: &str) -> R<Value> {
    match parse_dmtf(s) {
        Some(v @ Value::Date(_)) => Ok(v),
        _ => throw("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'dmtfDate')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null),
    }
}

// ---- qualifiers, properties and collections ------------------------------------------

#[derive(Clone)]
enum Owner {
    Object,
    Property(Rc<str>),
    Method(Rc<str>),
    /// The collection holds properties, not qualifiers.
    Properties,
}

impl Owner {
    fn set(&self, m: &Mo, o: &IWbemClassObject) -> Option<IWbemQualifierSet> {
        unsafe {
            match self {
                Owner::Object => o.GetQualifierSet().ok(),
                Owner::Property(n) => o.GetPropertyQualifierSet(&HSTRING::from(&**n)).ok(),
                Owner::Method(n) => m.schema().and_then(|s| s.obj.GetMethodQualifierSet(&HSTRING::from(&**n)).ok()),
                Owner::Properties => None,
            }
        }
    }
}

impl Mo {
    fn qualifier(&self, sh: &mut Shell, of: Owner, n: &str) -> R<Value> {
        let o = self.need(sh)?;
        match of.set(self, &o).and_then(|q| qualifier(&q, n)) {
            Some(v) => Ok(v),
            None => fail(0x8004_1002_u32 as i32),
        }
    }
    fn set_qualifier(&self, of: &Owner, n: &str, v: &Value, flavor: i32) -> R<Value> {
        let Some(q) = self.obj().and_then(|o| of.set(self, &o)) else { return no_state() };
        let x = com::to_variant(&match v.unwrap_base() {
            Value::Long(n) => Value::Int(n as i32),
            Value::Array(a) => Value::typed_array(Ty::String, a.items.borrow().iter().map(|x| Value::Str(x.to_str())).collect()),
            v => v,
        })?;
        ok(unsafe { q.Put(&HSTRING::from(n), &x, flavor) }).map(|_| Value::Empty)
    }
}

/// A read-only description that shows its name in lists.
struct Record {
    ty: &'static str,
    name: Rc<str>,
    props: Vec<(&'static str, Value)>,
}

impl NativeObj for Record {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.props.iter().map(|p| Rc::from(p.0)).collect()
    }
    fn get(&self, n: &str) -> Option<Value> {
        self.props.iter().find(|p| p.0.eq_ignore_ascii_case(n)).map(|p| p.1.clone())
    }
    fn cell_text(&self) -> Option<String> {
        Some(self.name.to_string())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `System.Management.PropertyData`: reads and writes its object.
struct PropData {
    of: Mo,
    name: Rc<str>,
    system: bool,
}

impl NativeObj for PropData {
    fn type_name(&self) -> Rc<str> {
        "System.Management.PropertyData".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Name", "Value", "Type", "IsLocal", "IsArray", "Origin", "Qualifiers"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let o = self.of.obj()?;
        let (_, t, f) = prop(&o, &self.name).unwrap_or_default();
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::Str(self.name.clone()),
            "value" => self.of.value(&self.name).unwrap_or(Value::Null),
            "type" => enum_int("System.Management.CimType", (t & !0x2000) as i64),
            "islocal" => Value::Bool(self.system || f & 0x20 == 0),
            "isarray" => Value::Bool(t & 0x2000 != 0),
            "origin" if self.system => Value::str("___SYSTEM"),
            "origin" => Value::opt_str(unsafe { o.GetPropertyOrigin(&HSTRING::from(&*self.name)) }.ok().map(|b| Rc::from(b.to_string())).as_ref()),
            "qualifiers" if self.system => Value::native(Coll { ty: "System.Management.QualifierDataCollection", items: vec![], of: None }),
            "qualifiers" => self.of.qualifiers(Owner::Property(self.name.clone())),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if !n.eq_ignore_ascii_case("Value") {
            return None;
        }
        let o = self.of.obj()?;
        Some(self.of.conn(None).and_then(|c| write(&c, &o, &self.name, v)))
    }
    fn cell_text(&self) -> Option<String> {
        Some(self.name.to_string())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Coll {
    ty: &'static str,
    items: Vec<Value>,
    of: Option<(Mo, Owner)>,
}

impl NativeObj for Coll {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Count", "IsSynchronized", "SyncRoot"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.of.is_some() {
            &["Add", "GetEnumerator", "Remove"]
        } else {
            &["CopyTo", "Dispose", "GetEnumerator"]
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(self.items.len() as i32),
            "issynchronized" => Value::Bool(false),
            _ => return None,
        })
    }
    fn index(&self, i: &Value) -> Option<Value> {
        if self.ty.ends_with("ObjectCollection") {
            return None;
        }
        let n = i.to_str();
        let named = |v: &&Value| v.as_native::<Record>().map(|r| r.name.clone()).or_else(|| v.as_native::<PropData>().map(|p| p.name.clone())).is_some_and(|x| x.eq_ignore_ascii_case(&n));
        Some(self.items.iter().find(named).cloned().unwrap_or(Value::Null))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.clone())
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let low = n.to_ascii_lowercase();
        if (&*low, a.len()) == ("dispose", 0) {
            return Some(Ok(Value::Empty));
        }
        let (of, kind) = self.of.as_ref()?;
        Some(match (&*low, kind, a) {
            ("add", Owner::Properties, [n, t, rest @ ..]) if rest.len() < 2 => (|| {
                let Some(o) = of.obj() else { return no_state() };
                let mut code = match t {
                    Value::Enum(_, x) => *x as i32,
                    // `Add(name, value)` takes the type of the value.
                    t if rest.is_empty() => {
                        let mut v = com::to_variant(t)?;
                        let c = CimTy::of(t).wbem();
                        return ok(unsafe { o.Put(&HSTRING::from(&*n.to_str()), 0, &mut v, c) }).map(|_| Value::Empty);
                    }
                    t => rsh_core::types::enum_value("System.Management.CimType", &t.to_str()).as_i64().unwrap_or(8) as i32,
                };
                if rest.first().is_some_and(|v| v.truthy()) {
                    code |= 0x2000;
                }
                let mut v = VARIANT::default();
                unsafe { (*v.Anonymous.Anonymous).vt = VT_NULL };
                ok(unsafe { o.Put(&HSTRING::from(&*n.to_str()), 0, &v, code) }).map(|_| Value::Empty)
            })(),
            ("remove", Owner::Properties, [n]) => match of.obj() {
                Some(o) => ok(unsafe { o.Delete(&HSTRING::from(&*n.to_str())) }).map(|_| Value::Empty),
                None => no_state(),
            },
            ("add", _, [n, v, rest @ ..]) => {
                // amended, propagates to instances and subclasses, overridable
                let on = |i: usize, d: bool| rest.get(i).map_or(d, |v| v.truthy());
                let f = if on(0, false) { 0x80 } else { 0 } | if on(1, true) { 1 } else { 0 } | if on(2, true) { 2 } else { 0 } | if on(3, true) { 0 } else { 0x10 };
                of.set_qualifier(kind, &n.to_str(), v, f)
            }
            ("remove", _, [n]) => match of.obj().and_then(|o| kind.set(of, &o)) {
                Some(q) => ok(unsafe { q.Delete(&HSTRING::from(&*n.to_str())) }).map(|_| Value::Empty),
                None => no_state(),
            },
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- queries and events ---------------------------------------------------------------

fn query_value(v: &Value, ty: &str) -> Value {
    let v = v.unwrap_base();
    if matches!(&v, Value::Obj(_)) {
        return v;
    }
    obj(&format!("{NET}{ty}"), [("QueryString", Value::Str(v.to_str())), ("QueryLanguage", Value::str("WQL"))])
}

/// `ManagementObjectSearcher` and `ManagementEventWatcher`.
struct Search {
    scope: RefCell<Value>,
    query: RefCell<Value>,
    options: RefCell<Value>,
    events: Option<RefCell<Option<IEnumWbemClassObject>>>,
}

impl Search {
    fn make(a: &[Value], events: bool) -> Option<Value> {
        let (scope, query, opt) = match a {
            [] => (None, None, None),
            [q] => (None, Some(q), None),
            [s, q] => (Some(s), Some(q), None),
            [s, q, o] => (Some(s), Some(q), Some(o)),
            _ => return None,
        };
        let (kind, opts) = if events { ("EventQuery", "EventWatcherOptions") } else { ("ObjectQuery", "EnumerationOptions") };
        Some(Value::native(Search {
            scope: RefCell::new(scope.map_or_else(|| scope_value(MPath::default(), None, None), to_scope)),
            query: RefCell::new(query.map_or_else(|| obj(&format!("{NET}{kind}"), [("QueryString", Value::str("")), ("QueryLanguage", Value::str("WQL"))]), |q| query_value(q, kind))),
            options: RefCell::new(opt.map(|o| o.unwrap_base()).unwrap_or_else(|| options(opts).unwrap())),
            events: events.then(RefCell::default),
        }))
    }
    fn text(&self, sh: &mut Shell) -> (String, String) {
        let q = self.query.borrow().clone();
        (option(sh, &q, "QueryLanguage").to_string_lossy(), option(sh, &q, "QueryString").to_string_lossy())
    }
    fn conn(&self, sh: &mut Shell) -> R<Rc<Conn>> {
        let s = self.scope.borrow().clone();
        s.as_native::<Scope>().unwrap().connect(sh)
    }
    fn wait(&self, sh: &mut Shell, held: &RefCell<Option<IEnumWbemClassObject>>) -> R<Value> {
        let conn = self.conn(sh)?;
        if held.borrow().is_none() {
            let (lang, q) = self.text(sh);
            let f = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
            let e = ok(unsafe { conn.svc.ExecNotificationQuery(&BSTR::from(lang), &BSTR::from(q), f, None) })?;
            ok(conn.target.secure(&e))?;
            *held.borrow_mut() = Some(e);
        }
        let e = held.borrow().clone().unwrap();
        let o = self.options.borrow().clone();
        let limit = timeout(sh, &o);
        let start = std::time::Instant::now();
        loop {
            sh.check_interrupt()?;
            let mut one = [None];
            let mut n = 0;
            let hr = unsafe { e.Next(100, &mut one, &mut n) };
            if let [Some(o)] = one {
                return Ok(Mo::wrap(Kind::Base, &conn, o));
            }
            if hr.is_err() {
                return fail(hr.0);
            }
            if limit.is_some_and(|l| start.elapsed().as_secs() >= l) {
                return fail(crate::wmi::WBEM_S_TIMEDOUT);
            }
        }
    }
}

impl NativeObj for Search {
    fn type_name(&self) -> Rc<str> {
        if self.events.is_some() { "System.Management.ManagementEventWatcher" } else { "System.Management.ManagementObjectSearcher" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.ComponentModel.Component".into(), "System.MarshalByRefObject".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Scope", "Query", "Options", "Site", "Container"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.events.is_some() {
            &["Dispose", "Start", "Stop", "WaitForNextEvent"]
        } else {
            &["Dispose", "Get"]
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "scope" => self.scope.borrow().clone(),
            "query" => self.query.borrow().clone(),
            "options" => self.options.borrow().clone(),
            "site" | "container" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "scope" => *self.scope.borrow_mut() = to_scope(v),
            "query" => *self.query.borrow_mut() = query_value(v, if self.events.is_some() { "EventQuery" } else { "ObjectQuery" }),
            "options" => *self.options.borrow_mut() = v.unwrap_base(),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !a.is_empty() {
            return None;
        }
        Some(match (n.to_ascii_lowercase().as_str(), &self.events) {
            ("dispose", _) => Ok(Value::Empty),
            ("get", None) => (|| {
                let conn = self.conn(sh)?;
                let (lang, q) = self.text(sh);
                let o = self.options.borrow().clone();
                let limit = timeout(sh, &o);
                let mut f = 0;
                for (n, bit) in [("EnsureLocatable", WBEM_FLAG_ENSURE_LOCATABLE.0), ("PrototypeOnly", WBEM_FLAG_PROTOTYPE.0), ("DirectRead", WBEM_FLAG_DIRECT_READ.0), ("UseAmendedQualifiers", WBEM_FLAG_USE_AMENDED_QUALIFIERS.0)] {
                    if option(sh, &o, n).truthy() {
                        f |= bit;
                    }
                }
                let e = conn.query(&lang, &q, f);
                found(sh, &conn, e, limit)
            })(),
            ("waitfornextevent", Some(e)) => self.wait(sh, e),
            ("stop", Some(e)) => {
                *e.borrow_mut() = None;
                Ok(Value::Empty)
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- entry points -----------------------------------------------------------------

fn kind_of(ty: &str) -> Option<Kind> {
    Some(match ty {
        "System.Management.ManagementObject" => Kind::Object,
        "System.Management.ManagementClass" => Kind::Class,
        _ => return None,
    })
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let short = ty.strip_prefix(NET)?;
    crate::cim::prepare(sh);
    let a: Vec<Value> = a.iter().map(|v| v.unwrap_base()).collect();
    if let Some(kind) = kind_of(ty) {
        let (scope, path) = match &a[..] {
            [] => (None, None),
            [p] => (None, Some(p)),
            // (path, options) or (scope, path, options)
            [p, o] if o.is_null() || matches!(o, Value::Obj(_)) => (None, Some(p)),
            [s, p] | [s, p, _] => (Some(s), Some(p)),
            _ => return None,
        };
        let scope = scope.map_or_else(|| scope_value(MPath::default(), None, None), to_scope);
        return Some(Ok(Value::native(Mo::make(kind, scope, path.map(to_path).unwrap_or_default()))));
    }
    Some(Ok(match (short, &a[..]) {
        ("ManagementObjectSearcher", a) => Search::make(a, false)?,
        ("ManagementEventWatcher", a) => Search::make(a, true)?,
        ("ManagementPath", []) => path_value(MPath::default()),
        ("ManagementPath", [p]) => path_value(to_path(p)),
        ("ManagementScope", []) => scope_value(MPath::default(), None, None),
        ("ManagementScope", [p]) => scope_value(to_path(p), None, None),
        ("ManagementScope", [p, o]) => scope_value(to_path(p), Some(o.clone()), None),
        ("ObjectQuery" | "WqlObjectQuery" | "SelectQuery" | "EventQuery" | "WqlEventQuery", []) => query_value(&Value::str(""), short),
        ("SelectQuery", [q]) if valid(&q.to_str()) => query_value(&Value::string(format!("select * from {}", q.to_str())), short),
        ("SelectQuery", [c, w]) => query_value(&Value::string(format!("select * from {} where {}", c.to_str(), w.to_str())), short),
        ("ObjectQuery" | "WqlObjectQuery" | "SelectQuery" | "EventQuery" | "WqlEventQuery", [q]) => query_value(q, short),
        ("ObjectQuery" | "EventQuery", [l, q]) => obj(ty, [("QueryString", Value::Str(q.to_str())), ("QueryLanguage", Value::Str(l.to_str()))]),
        (_, []) => options(short)?,
        _ => return None,
    }))
}

pub fn statics(sh: &mut Shell, ty: &str, name: &str, args: Option<&[Value]>) -> Option<R<Value>> {
    let short = ty.strip_prefix(NET)?;
    match (short, name.to_ascii_lowercase().as_str(), args) {
        (_, "op_implicit", Some([v])) => cast(sh, ty, &v.unwrap_base()),
        ("ManagementPath", "defaultpath", None) => Some(Ok(path_value(MPath { server: ".".into(), ns: DEFAULT_NS.into(), rel: String::new() }))),
        ("ManagementDateTimeConverter", "todatetime", Some([d])) => Some(to_date(&d.to_str())),
        ("ManagementDateTimeConverter", "todmtfdatetime", Some([d])) => Some(sh.convert(d, &Ty::DateTime).map(|d| Value::string(to_dmtf(&d)))),
        ("ManagementDateTimeConverter", "totimespan", Some([d])) => Some(match parse_dmtf(&d.to_str()) {
            Some(v @ Value::Span(_)) => Ok(v),
            _ => throw("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'dmtfTimespan')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null),
        }),
        ("ManagementDateTimeConverter", "todmtftimeinterval", Some([d])) => Some(sh.convert(d, &Ty::TimeSpan).map(|d| Value::string(to_dmtf(&d)))),
        _ => None,
    }
}

/// Results of a query as `[wmisearcher]` gives them.
pub fn query(sh: &mut Shell, target: &Rc<Target>, ns: &str, q: &str) -> R<Vec<Value>> {
    let conn = ok(Conn::open(target, ns))?;
    let e = conn.query("WQL", q, 0);
    Ok(found(sh, &conn, e, None)?.to_vec())
}

/// `[wmi]"path"`, `[wmiclass]"path"` and `[wmisearcher]"query"`.
fn cast(sh: &mut Shell, ty: &str, v: &Value) -> Option<R<Value>> {
    crate::cim::prepare(sh);
    let Some(kind) = kind_of(ty) else {
        return match ty {
            "System.Management.ManagementObjectSearcher" => Search::make(std::slice::from_ref(v), false).map(Ok),
            "System.Management.ManagementPath" => Some(Ok(path_value(to_path(v)))),
            "System.Management.ManagementScope" => Some(Ok(to_scope(v))),
            _ => None,
        };
    };
    if let Some(m) = v.as_native::<Mo>() {
        if m.0.kind == kind || (kind == Kind::Object && m.0.kind == Kind::Class) {
            return Some(Ok(v.clone()));
        }
    }
    let text = v.to_str();
    let m = Mo::make(kind, scope_value(MPath::default(), None, None), MPath::parse(&text));
    Some(match m.load(Some(sh)) {
        Ok(_) => Ok(Value::native(m)),
        Err(Flow::Throw(e)) => {
            let why = format!("Cannot convert value \"{text}\" to type \"{ty}\". Error: \"{}\"", e.exception_message());
            let mut x = Exception::new("System.Management.Automation.RuntimeException", &why);
            x.inner = Some(Value::native(Exception::new("System.Management.Automation.PSInvalidCastException", &why)));
            let id = if kind == Kind::Class { "InvalidCastToWMIClass" } else { "InvalidCastToWMI" };
            Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), id, "InvalidArgument", Value::Null))))
        }
        Err(e) => Err(e),
    })
}

// ---- views --------------------------------------------------------------------------

fn namespace(sh: &mut Shell, v: &Value) -> R<String> {
    Ok(option(sh, v, "__NAMESPACE").to_string_lossy())
}

fn restored(sh: &mut Shell, v: &Value) -> R<String> {
    let t = option(sh, v, "CreationTime").to_string_lossy();
    match parse_dmtf(&t) {
        Some(d) => rsh_core::format::cell(sh, &d),
        None => Ok(t),
    }
}

pub const VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["System.Management.ManagementClass"],
        group: Some(("   NameSpace: ", Get::F(namespace))),
        kind: ViewKind::Table { cols: &[col("Name", 35, Get::P("Name")), col("Methods", 20, Get::P("Methods")), col("Properties", 0, Get::P("Properties"))], autosize: false },
    },
    ViewDef {
        types: &["System.Management.ManagementObject#root\\cimv2\\Win32_PingStatus"],
        group: None,
        kind: ViewKind::Table {
            cols: &[
                col("Source", 13, Get::P("__Server")),
                col("Destination", 15, Get::P("Address")),
                col("IPV4Address", 16, Get::P("IPV4Address")),
                col("IPV6Address", 40, Get::P("IPV6Address")),
                col("Bytes", 8, Get::P("BufferSize")),
                col("Time(ms)", 9, Get::P("ResponseTime")),
            ],
            autosize: false,
        },
    },
    ViewDef {
        types: &["System.Management.ManagementObject#root\\cimv2\\Win32_QuickFixEngineering"],
        group: None,
        kind: ViewKind::Table {
            cols: &[col("Source", 13, Get::P("__SERVER")), col("Description", 16, Get::P("Description")), col("HotFixID", 13, Get::P("HotFixID")), col("InstalledBy", 20, Get::P("InstalledBy")), col("InstalledOn", 26, Get::P("InstalledOn"))],
            autosize: false,
        },
    },
    ViewDef {
        types: &["System.Management.ManagementObject#root\\default\\SystemRestore"],
        group: None,
        kind: ViewKind::Table {
            cols: &[col("CreationTime", 22, Get::F(restored)), col("Description", 30, Get::P("Description")), col("SequenceNumber", 17, Get::P("SequenceNumber")), col("EventType", 17, Get::P("EventType")), col("RestorePointType", 22, Get::P("RestorePointType"))],
            autosize: false,
        },
    },
];

/// Type data of the classic objects.
pub fn prepare(sh: &mut Shell) {
    rsh_core::format::register_views(VIEWS);
    let mut add = |t: &str, n: &str, to: &str| sh.state.type_data.entry(t.to_ascii_lowercase()).or_default().set(n.into(), Member::Alias(to.into()));
    add("System.Management.ManagementBaseObject", "PSComputerName", "__SERVER");
    add("System.Management.ManagementClass", "Name", "__Class");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let p = MPath::parse(r#"\\PC\root\cimv2:Win32_X.A="c:\\d",B=5"#);
        assert_eq!((&*p.server, &*p.ns, p.class(), p.has_keys()), ("PC", "root\\cimv2", "Win32_X", true));
        let p = MPath::parse(r#"Win32_LogicalDisk.DeviceID="C:""#);
        assert_eq!((&*p.server, &*p.ns, p.class()), ("", "", "Win32_LogicalDisk"));
        assert_eq!(MPath::parse("root/default:StdRegProv").ns(), "root\\default");
        assert_eq!(MPath::parse("root\\default").text(), "\\\\.\\root\\default");
        assert!(MPath::parse("Win32_OperatingSystem=@").singleton());
        assert_eq!(MPath::parse("Win32_Process").text(), "Win32_Process");
    }
}
