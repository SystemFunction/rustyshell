//! The CIM commands: instances, classes, methods, associations and sessions.

use crate::wmi::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::format::{register_views, ColDef, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows::core::BSTR;
use windows::Win32::System::Wmi::*;

pub const NS: &str = "root/cimv2";

// ---- sessions ------------------------------------------------------------------

pub struct Session {
    id: u32,
    name: Rc<str>,
    guid: [u8; 16],
    computer: Rc<str>,
    /// Computer name on results; missing for a session without one.
    shown: Option<Rc<str>>,
    target: Rc<Target>,
    timeout: Option<u64>,
    closed: Cell<bool>,
}

impl Session {
    fn text(&self) -> String {
        format!("CimSession: {}", self.target.host.as_deref().unwrap_or("."))
    }
}

/// `CimSession`
#[derive(Clone)]
pub struct CimSession(Rc<Session>);

#[derive(Default)]
struct Sessions {
    list: RefCell<Vec<Rc<Session>>>,
    last: Cell<u32>,
    ready: Cell<bool>,
}

fn sessions(sh: &mut Shell) -> Rc<Sessions> {
    sh.ext.get::<Sessions>("cim-sessions")
}

impl NativeObj for CimSession {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.Management.Infrastructure.CimSession".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Id", "Name", "InstanceId", "ComputerName", "Protocol"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "TestConnection"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let s = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "id" => Value::UInt(s.id),
            "name" => Value::Str(s.name.clone()),
            "instanceid" => Value::Guid(s.guid),
            "computername" => Value::Str(s.computer.clone()),
            "protocol" => Value::str("DCOM"),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !a.is_empty() {
            return None;
        }
        match n.to_ascii_lowercase().as_str() {
            "close" | "dispose" => {
                self.0.closed.set(true);
                sessions(sh).list.borrow_mut().retain(|x| !Rc::ptr_eq(x, &self.0));
                Some(Ok(Value::Empty))
            }
            "testconnection" => Some(Ok(Value::Bool(!self.0.closed.get() && Conn::open(&self.0.target, NS).is_ok()))),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        self.0.text()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- type data -------------------------------------------------------------------

const DATA: &str = include_str!("../data/cim.tsv");

/// Loads views and type data with the first CIM command of a session.
pub fn prepare(sh: &mut Shell) {
    let s = sessions(sh);
    if s.ready.replace(true) {
        return;
    }
    let mut views: Vec<ViewDef> = Vec::new();
    for l in DATA.lines() {
        let mut p = l.split('\t');
        let (Some(k), Some(t), Some(rest)) = (p.next(), p.next(), p.next()) else { continue };
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let name = |s: &str| format!("{CIM}CimInstance#{s}");
        let classic = |s: &str| format!("System.Management.ManagementObject#{}", s.replace('/', "\\"));
        if k == "D" {
            let v: Vec<Rc<str>> = rest.split(',').map(Rc::from).collect();
            sh.state.display_sets.insert(name(t).to_ascii_lowercase(), v.clone());
            sh.state.display_sets.insert(classic(t).to_ascii_lowercase(), v);
            continue;
        }
        if k == "S" {
            let set = Member::PropertySet(Rc::new(rest.split(',').map(Rc::from).collect()));
            for t in [name(t), classic(t)] {
                sh.state.type_data.entry(t.to_ascii_lowercase()).or_default().set(p.next().unwrap_or("PSStatus").into(), set.clone());
            }
            continue;
        }
        let mut cols: Vec<ColDef> = rest
            .split(';')
            .filter_map(|c| {
                let mut f = c.split(':');
                let (l, w, p) = (f.next()?, f.next()?.parse().ok()?, f.next()?);
                Some(rsh_core::format::col(l, w, Get::P(p)))
            })
            .collect();
        // Views whose first column has no width fit all columns to the data.
        let autosize = cols.first().is_some_and(|c| c.width == 0);
        if autosize {
            cols.iter_mut().for_each(|c| c.width = 0);
        }
        let types: &'static [&'static str] = Box::leak(vec![leak(name(t))].into_boxed_slice());
        views.push(ViewDef { types, group: None, kind: ViewKind::Table { autosize, cols: Box::leak(cols.into_boxed_slice()) } });
    }
    register_views(Box::leak(views.into_boxed_slice()));
    register_views(VIEWS);
    crate::wmiaccel::prepare(sh);
    let ty = Rc::new(rsh_core::types::Ty::ScriptBlock);
    let mut script = |t: &str| match rsh_core::dotnet::statics::static_method(sh, &ty, "Create", &[Value::str(t)]) {
        Some(Ok(Value::Block(b))) => Member::Script { get: Some(b), set: None },
        _ => Member::Note(Value::Null),
    };
    let path = script("$this.ExecutablePath");
    let ip = |f: &str| format!("[Net.Dns]::GetHostEntry($this.Address).AddressList | Where-Object AddressFamily -eq {f} | Select-Object -First 1");
    let (v4, v6) = (script(&ip("InterNetwork")), script(&ip("InterNetworkV6")));
    for base in [format!("{CIM}CimInstance#root/cimv2/"), "System.Management.ManagementObject#root\\cimv2\\".to_string()] {
        let mut add = |class: &str, n: &str, m: Member| sh.state.type_data.entry(format!("{base}{class}").to_ascii_lowercase()).or_insert_with(Members::default).set(n.into(), m);
        for (n, to) in [("ProcessName", "Name"), ("Handles", "HandleCount"), ("VM", "VirtualSize"), ("WS", "WorkingSetSize")] {
            add("Win32_Process", n, Member::Alias(to.into()));
        }
        add("Win32_Process", "Path", path.clone());
        add("Win32_PingStatus", "IPV4Address", v4.clone());
        add("Win32_PingStatus", "IPV6Address", v6.clone());
    }
}

fn namespace(_: &mut Shell, v: &Value) -> R<String> {
    Ok(v.as_native::<CimClass>().map_or(String::new(), |c| c.ns.to_string()))
}

const VIEWS: &[ViewDef] = &[ViewDef {
    types: &["Microsoft.Management.Infrastructure.CimClass"],
    group: Some(("   NameSpace: ", Get::F(namespace))),
    kind: ViewKind::Table {
        cols: &[
            rsh_core::format::col("CimClassName", 35, Get::P("CimClassName")),
            rsh_core::format::col("CimClassMethods", 20, Get::P("CimClassMethods")),
            rsh_core::format::col("CimClassProperties", 0, Get::P("CimClassProperties")),
        ],
        autosize: false,
    },
}];

// ---- where a command runs ----------------------------------------------------------

pub struct Dest {
    target: Rc<Target>,
    origin: Origin,
    timeout: Option<u64>,
}

fn disposed<T>(s: &Session) -> R<T> {
    throw("System.ObjectDisposedException", format!("Cannot access a disposed object.\nObject name: '{}'.", s.text()), "System.ObjectDisposedException,", "NotSpecified", Value::Null)
}

/// Computers and sessions named by the command, else this computer.
fn dests(cx: &mut Cx) -> R<Vec<Dest>> {
    let timeout = cx.int("OperationTimeoutSec").filter(|t| *t > 0).map(|t| t as u64);
    let mut o = Vec::new();
    for v in cx.args.vec("CimSession") {
        let Some(s) = v.as_native::<CimSession>().map(|s| s.0.clone()) else { continue };
        if s.closed.get() {
            return disposed(&s);
        }
        o.push(Dest { target: s.target.clone(), origin: Origin { computer: s.shown.clone(), session: Some((s.guid, s.shown.clone())) }, timeout: timeout.or(s.timeout) });
    }
    for c in cx.args.strs("ComputerName") {
        o.push(Dest { target: Target::host(&c, None), origin: Origin { computer: Some(c.clone()), session: None }, timeout });
    }
    if o.is_empty() {
        o.push(Dest { target: Target::local(), origin: Origin::default(), timeout });
    }
    Ok(o)
}

/// Where an instance came from, unless the command says otherwise.
fn dests_of(cx: &mut Cx, i: &CimInstance) -> R<Vec<Dest>> {
    if cx.args.has("CimSession") || cx.args.has("ComputerName") {
        return dests(cx);
    }
    let mut d = dests(cx)?;
    if let Some(c) = &i.0.conn {
        d[0].target = c.target.clone();
        d[0].origin = i.0.origin.clone();
    }
    Ok(d)
}

/// Error ids end with the class of the command. Ids that end with a comma
/// come from this file and still need it.
fn complete(cx: &Cx, id: &str) -> Rc<str> {
    let class = format!("{CIM}CimCmdlets.{}Command", cx.args.meta.name.replace('-', ""));
    match id.strip_suffix(',') {
        _ if id.is_empty() => class.into(),
        Some(i) => format!("{i},{class}").into(),
        None if id.contains(',') => id.into(),
        None => format!("{id},{class}").into(),
    }
}

fn report(cx: &mut Cx, e: ErrorRecord) -> R<()> {
    let id = complete(cx, &e.id);
    cx.error(ErrorRecord { id, ..e })
}

/// Turns a failure of WMI into a non-terminating error.
fn soft<T>(cx: &mut Cx, r: R<T>) -> R<Option<T>> {
    match r {
        Err(Flow::Throw(e)) if !e.fatal.get() && !e.id.ends_with(',') => {
            report(cx, (*e).clone())?;
            Ok(None)
        }
        r => r.map(Some),
    }
}

/// Completes the ids of errors that end the command.
fn ended(cx: &Cx, f: Flow) -> Flow {
    match f {
        Flow::Throw(e) if e.id.ends_with(',') => Flow::Throw(Rc::new(ErrorRecord { id: complete(cx, &e.id), ..(*e).clone() })),
        f => f,
    }
}

macro_rules! entry {
    ($f:ident) => {{
        fn run(cx: &mut Cx) -> R<()> {
            $f(cx).map_err(|e| ended(cx, e))
        }
        CmdletEntry::Proc(run)
    }};
}

/// A parameter with a value.
pub fn arg(cx: &Cx, n: &str) -> Option<Value> {
    Some(cx.args.val(n)).filter(|v| !v.is_null())
}

/// Resource URIs belong to WS-Management. True when the command ends here.
fn reject_uri(cx: &mut Cx) -> R<bool> {
    if arg(cx, "ResourceUri").is_none() {
        return Ok(false);
    }
    let e = CimError::new(0x8004_1008_u32 as i32);
    report(cx, ErrorRecord { id: "MiClientApiError_InvalidParameter,".into(), ..e.record(Value::Null) })?;
    Ok(true)
}

/// Class names with other characters never reach the server.
fn valid_name(cx: &Cx, param: &str) -> R<()> {
    let Some(n) = cx.str(param) else { return Ok(()) };
    let ok = n.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') && n.chars().all(|c| c.is_alphanumeric() || c == '_');
    if ok {
        return Ok(());
    }
    throw(
        "System.ArgumentException",
        format!("Argument '{n}' contains characters that are not allowed in parameter '{param}'. Supply an argument that is valid and then try the command again."),
        "System.ArgumentException,",
        "NotSpecified",
        Value::Null,
    )
}

struct Ns {
    /// With slashes, for type names.
    name: Rc<str>,
    /// As error messages show it.
    shown: String,
}

fn ns_of(cx: &Cx) -> Ns {
    match cx.str("Namespace").filter(|n| !n.is_empty()) {
        Some(n) => Ns { name: norm_ns(&n).into(), shown: n.to_string() },
        None => Ns { name: NS.into(), shown: "root\\cimv2".into() },
    }
}

fn input_instance(cx: &Cx) -> Option<(Value, CimInstance)> {
    let v = arg(cx, "InputObject")?.unwrap_base();
    let i = v.as_native::<CimInstance>()?.clone();
    Some((v, i))
}

fn inst_ns(i: &CimInstance) -> Rc<str> {
    if i.0.ns.is_empty() {
        NS.into()
    } else {
        norm_ns(&i.0.ns).into()
    }
}

/// Runs a query and hands its results on, reporting a failure of WMI.
fn pump(cx: &mut Cx, conn: &Rc<Conn>, e: windows::core::Result<IEnumWbemClassObject>, d: &Dest, ns: &Rc<str>, target: &dyn Fn() -> Value) -> R<()> {
    let keys = cx.switch("KeyOnly");
    let Cx { sh, out, .. } = cx;
    let r = conn.each(sh, e, d.timeout, target, |sh, o| {
        let v = decode(conn, ns, o, &d.origin);
        if let (true, Some(i)) = (keys, v.as_native::<CimInstance>()) {
            i.0.props.borrow_mut().iter_mut().filter(|p| !p.key).for_each(|p| p.value = Value::Null);
        }
        out.write(sh, v)
    })?;
    if let Err(e) = r {
        report(cx, e)?;
    }
    Ok(())
}

/// Collects the instances of a query, for commands that change them.
fn collect(cx: &mut Cx, d: &Dest, ns: &Ns, q: &str) -> R<Vec<Value>> {
    let r = ok(Conn::open(&d.target, &ns.name), || Value::Null);
    let Some(conn) = soft(cx, r)? else { return Ok(vec![]) };
    let lang = cx.str("QueryDialect").unwrap_or_else(|| "WQL".into());
    let mut v = Vec::new();
    let r = conn.each(cx.sh, conn.query(&lang, q, 0), d.timeout, &|| Value::Null, |_, o| {
        v.push(decode(&conn, &ns.name, o, &d.origin));
        Ok(())
    })?;
    if let Err(e) = r {
        report(cx, e)?;
    }
    Ok(v)
}

// ---- reading ---------------------------------------------------------------------

fn get_instance(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    if let Some((v, i)) = input_instance(cx) {
        for d in dests_of(cx, &i)? {
            let ns = inst_ns(&i);
            let r = ok_at(Conn::open(&d.target, &ns).and_then(|c| c.object(&i.path().unwrap_or_else(|| i.0.class.to_string())).map(|o| (c, o))), || v.clone());
            if let Some((c, o)) = soft(cx, r)? {
                cx.write(decode(&c, &ns, o, &d.origin))?;
            }
        }
        return Ok(());
    }
    valid_name(cx, "ClassName")?;
    let ns = ns_of(cx);
    let class = cx.str("ClassName").unwrap_or_default();
    let query = cx.str("Query");
    let lang = cx.str("QueryDialect").unwrap_or_else(|| "WQL".into());
    let shallow = cx.switch("Shallow");
    let props = cx.args.strs("Property");
    let filter = cx.str("Filter").filter(|f| !f.is_empty());
    for d in dests(cx)? {
        let target = || if query.is_some() || filter.is_some() || !props.is_empty() { Value::Null } else { Value::string(format!("{}:{class}", ns.shown)) };
        let r = ok(Conn::open(&d.target, &ns.name), target);
        let Some(conn) = soft(cx, r)? else { continue };
        let depth = if shallow { WBEM_FLAG_SHALLOW.0 } else { WBEM_FLAG_DEEP.0 };
        let e = if let Some(q) = &query {
            conn.query(&lang, q, if q.trim_start().get(..6).is_some_and(|s| s.eq_ignore_ascii_case("select")) { WBEM_FLAG_ENSURE_LOCATABLE.0 } else { 0 })
        } else {
            let keys: Vec<Rc<str>> = if cx.switch("KeyOnly") { conn.schema(&class).map(|s| s.props().iter().filter(|p| p.key).map(|p| p.name.clone()).collect()).unwrap_or_default() } else { vec![] };
            let cols = if keys.is_empty() { &props } else { &keys };
            if cols.is_empty() && filter.is_none() {
                unsafe { conn.svc.CreateInstanceEnum(&BSTR::from(&*class), WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0 | depth), None) }
            } else {
                let mut q = format!("select {} from {class}", if cols.is_empty() { "*".to_string() } else { cols.join(",") });
                let mut parts: Vec<String> = filter.iter().map(|f| if shallow { format!("({f})") } else { f.to_string() }).collect();
                if shallow {
                    parts.push(format!("__CLASS = \"{class}\""));
                }
                if !parts.is_empty() {
                    q.push_str(" where ");
                    q.push_str(&parts.join(" and "));
                }
                conn.query(&lang, &q, WBEM_FLAG_ENSURE_LOCATABLE.0)
            }
        };
        pump(cx, &conn, e, &d, &ns.name, &target)?;
    }
    Ok(())
}

fn get_class(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    let ns = ns_of(cx);
    let class = cx.str("ClassName").filter(|c| !c.is_empty());
    let amended = if cx.switch("Amended") { WBEM_FLAG_USE_AMENDED_QUALIFIERS.0 } else { 0 };
    let filters: Vec<Option<Wildcard>> = ["MethodName", "PropertyName", "QualifierName"].iter().map(|n| cx.str(n).filter(|x| !x.is_empty()).map(|x| Wildcard::new(&x, true))).collect();
    let has = |v: Value, w: &Option<Wildcard>| w.as_ref().is_none_or(|w| v.to_vec().iter().any(|x| w.is_match(&x.to_str())));
    let fits = |c: &CimClass| {
        filters[1].as_ref().is_none_or(|w| c.schema.props().iter().any(|p| w.is_match(&p.name)))
            && (filters[0].is_none() || has(c.method_list(), &filters[0]))
            && (filters[2].is_none() || has(c.get("CimClassQualifiers").unwrap_or(Value::Null), &filters[2]))
    };
    let exact = class.as_ref().filter(|c| !c.contains(['*', '?', '[']));
    for d in dests(cx)? {
        let target = || Value::string(match &class {
            Some(c) => format!("{}:{c}", ns.shown),
            None => ns.shown.clone(),
        });
        let r = ok(Conn::open(&d.target, &ns.name), target);
        let Some(conn) = soft(cx, r)? else { continue };
        if let Some(c) = exact {
            let mut o = None;
            let r = unsafe { conn.svc.GetObject(&BSTR::from(&**c), WBEM_GENERIC_FLAG_TYPE(amended), None, Some(&mut o), None) };
            if let Some(Some(o)) = soft(cx, ok(r.map(|_| o), target))? {
                let c = CimClass::new(Rc::new(Schema::new(o)), conn.clone(), d.origin.clone());
                if fits(&c) {
                    cx.write(Value::native(c))?;
                }
            }
            continue;
        }
        let w = class.as_ref().map(|c| Wildcard::new(c, true));
        let e = match &class {
            Some(c) if c.chars().all(|c| c.is_alphanumeric() || "_*?".contains(c)) => conn.query("WQL", &format!("select * from meta_class where __class like \"{}\"", c.replace('_', "[_]").replace('*', "%").replace('?', "_")), amended),
            _ => unsafe { conn.svc.CreateClassEnum(&BSTR::new(), WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_DEEP.0 | WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0 | amended), None) },
        };
        let Cx { sh, out, .. } = cx;
        let r = conn.each(sh, e, d.timeout, &target, |sh, o| {
            let c = CimClass::new(Rc::new(Schema::new(o)), conn.clone(), d.origin.clone());
            if w.as_ref().is_none_or(|w| w.is_match(&c.schema.name)) && fits(&c) {
                return out.write(sh, Value::native(c));
            }
            Ok(())
        })?;
        if let Err(e) = r {
            report(cx, e)?;
        }
    }
    Ok(())
}

fn get_associated(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    let Some((v, i)) = input_instance(cx) else { return Ok(()) };
    let ns: Rc<str> = cx.str("Namespace").map_or_else(|| inst_ns(&i), |n| norm_ns(&n).into());
    for d in dests_of(cx, &i)? {
        let r = ok(Conn::open(&d.target, &ns), || v.clone());
        let Some(conn) = soft(cx, r)? else { continue };
        let mut q = format!("associators of {{{}}}", i.path().unwrap_or_else(|| i.0.class.to_string()));
        let mut w = Vec::new();
        if let Some(a) = cx.str("Association") {
            w.push(format!("AssocClass = {a}"));
        }
        if let Some(a) = cx.str("ResultClassName") {
            w.push(format!("ResultClass = {a}"));
        }
        if cx.switch("KeyOnly") {
            w.push("KeysOnly".into());
        }
        if !w.is_empty() {
            q.push_str(" where ");
            q.push_str(&w.join(" "));
        }
        pump(cx, &conn, conn.query("WQL", &q, 0), &d, &ns, &|| v.clone())?;
    }
    Ok(())
}

// ---- methods -----------------------------------------------------------------------

/// A class that is not there is an invalid class for commands that use it.
pub fn missing_class(hr: i32) -> i32 {
    if hr as u32 == 0x8004_1002 {
        0x8004_1010_u32 as i32
    } else {
        hr
    }
}

/// Calls a method of a class or an instance and shapes the result.
pub fn invoke(conn: &Rc<Conn>, class: &str, path: &str, method: &str, args: &[(Value, Value)], origin: &Origin, target: &Value) -> R<Vec<(Rc<str>, Value)>> {
    let missing = || Err(Flow::Throw(Rc::new(CimError::new(0x8004_1002_u32 as i32).text(1001, method).record(target.clone()))));
    let c = conn.object(class).or_else(|e| cim_fail(missing_class(e.code().0), target.clone()))?;
    let (mut i, mut o) = (None, None);
    let name = windows::core::HSTRING::from(method);
    if unsafe { c.GetMethod(&name, 0, &mut i, &mut o) }.is_err() {
        return missing();
    }
    let unknown = |k: &str| throw("System.ArgumentException", format!("Can not find Parameter '{k}' in method '{method}' of class '{class}'."), "System.ArgumentException,", "NotSpecified", Value::Null);
    let input = match &i {
        Some(i) => {
            let i = ok(unsafe { i.SpawnInstance(0) }, || target.clone())?;
            for (k, v) in args {
                let k = k.to_str();
                let Some((_, t, _)) = prop(&i, &k) else { return unknown(&k) };
                let t = CimTy::from_wbem(t);
                if coerce(v, t).is_none() {
                    return throw(
                        "System.ArgumentException",
                        if t.0 < 12 { format!("The input string '{}' was not in a correct format. (Parameter 'value')", v.to_str()) } else { format!("Cannot convert the value of parameter '{k}' to {}.", t.value().to_str()) },
                        "System.ArgumentException,",
                        "NotSpecified",
                        Value::Null,
                    );
                }
                put(conn, &i, &k, v, None)?;
            }
            Some(i)
        }
        None => match args.first() {
            Some((k, _)) => return unknown(&k.to_str()),
            None => None,
        },
    };
    let mut out = None;
    ok_at(unsafe { conn.svc.ExecMethod(&BSTR::from(path), &BSTR::from(method), WBEM_GENERIC_FLAG_TYPE(0), None, input.as_ref(), Some(&mut out), None) }, || target.clone())?;
    let mut res: Vec<(Rc<str>, Value)> = Vec::new();
    if let Some(o) = out {
        for n in names(&o, false) {
            if let Some((v, t, _)) = prop(&o, &n) {
                res.push((n.as_str().into(), from_wbem(conn, &v, CimTy::from_wbem(t))));
            }
        }
    }
    let _ = origin;
    res.sort_by_key(|r| r.0.to_ascii_lowercase());
    Ok(res)
}

fn result(class: &str, method: &str, props: Vec<(Rc<str>, Value)>, origin: &Origin) -> Value {
    let v = Value::Obj(Rc::new(PsObject::custom()));
    if let Value::Obj(o) = &v {
        for (n, x) in props {
            o.add(&n, x);
        }
        o.add("PSComputerName", Value::opt_str(origin.computer.as_ref()));
        o.add_type(&format!("{CIM}CimMethodResult"));
        o.add_type(&format!("{CIM}CimMethodResult#{class}#{method}"));
    }
    v
}

fn dict(v: Option<Value>) -> Vec<(Value, Value)> {
    match v.map(|v| v.unwrap_base()) {
        Some(Value::Hash(h)) => h.entries(),
        _ => vec![],
    }
}

fn invoke_method(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    valid_name(cx, "ClassName")?;
    let method = cx.str("MethodName").unwrap_or_default();
    let args = dict(arg(cx, "Arguments"));
    let action = format!("Invoke-CimMethod: {method}");
    let one = |cx: &mut Cx, d: &Dest, ns: &str, class: &str, path: &str, shown: &str, target: Value| -> R<()> {
        // Argument names are checked before the question whether to go on.
        let r = ok(Conn::open(&d.target, ns), || target.clone());
        let Some(conn) = soft(cx, r)? else { return Ok(()) };
        if !cx.should_process(shown, &action)? {
            return Ok(());
        }
        match invoke(&conn, class, path, &method, &args, &d.origin, &target) {
            Err(Flow::Throw(e)) if &*e.id == "System.ArgumentException," => Err(Flow::Throw(e)),
            r => match soft(cx, r)? {
                Some(p) => cx.write(result(class, &method, p, &d.origin)),
                None => Ok(()),
            },
        }
    };
    if let Some((v, i)) = input_instance(cx) {
        for d in dests_of(cx, &i)? {
            one(cx, &d, &inst_ns(&i), &i.0.class, &i.path().unwrap_or_else(|| i.0.class.to_string()), &v.to_str(), v.clone())?;
        }
        return Ok(());
    }
    if let Some(c) = arg(cx, "CimClass").and_then(|c| c.unwrap_base().as_native::<CimClass>().map(|c| (c.schema.name.clone(), c.ns.clone(), c.conn.target.clone(), c.origin.clone()))) {
        for mut d in dests(cx)? {
            if d.origin.computer.is_none() {
                (d.target, d.origin) = (c.2.clone(), c.3.clone());
            }
            one(cx, &d, &c.1, &c.0, &c.0, &c.0, Value::string(format!("{}:{}", c.1, c.0)))?;
        }
        return Ok(());
    }
    let ns = ns_of(cx);
    for d in dests(cx)? {
        if let Some(q) = cx.str("Query") {
            for v in collect(cx, &d, &ns, &q)? {
                let Some(i) = v.as_native::<CimInstance>().cloned() else { continue };
                one(cx, &d, &ns.name, &i.0.class, &i.path().unwrap_or_default(), &v.to_str(), v.clone())?;
            }
            continue;
        }
        let class = cx.str("ClassName").unwrap_or_default();
        one(cx, &d, &ns.name, &class, &class, &class, Value::string(format!("{}:{class}", ns.shown)))?;
    }
    Ok(())
}

// ---- changing ----------------------------------------------------------------------

fn infer<T>(cx: &Cx) -> R<T> {
    throw("System.ArgumentException", "Could not infer CimType from the provided .NET object.", &format!("{},", cx.args.meta.name), "InvalidOperation", command(cx))
}

/// CIM type for a script value, if there is one.
fn infer_type(v: &Value) -> Option<CimTy> {
    let v = v.unwrap_base();
    match &v {
        Value::Null => Some(CimTy::STRING),
        Value::Hash(_) | Value::Obj(_) | Value::Guid(_) | Value::Type(_) | Value::Decimal(_) | Value::Enum(..) => None,
        Value::Native(n) => n.downcast::<CimInstance>().map(|_| CimTy::REFERENCE),
        Value::Array(a) => {
            let items = a.items.borrow();
            let first = CimTy::of(&items.first()?.unwrap_base());
            items.iter().all(|x| CimTy::of(&x.unwrap_base()) == first).then(|| first.array())
        }
        v => Some(CimTy::of(v)),
    }
}

fn new_instance(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    valid_name(cx, "ClassName")?;
    let props = dict(arg(cx, "Property"));
    let class = arg(cx, "CimClass").map(|c| c.unwrap_base());
    let class = class.as_ref().and_then(|c| c.as_native::<CimClass>());
    if let Some(c) = class {
        let bad: Vec<String> = props.iter().map(|p| p.0.to_str()).filter(|n| c.schema.prop(n).is_none()).map(|n| n.to_string()).collect();
        if !bad.is_empty() {
            return throw(
                "System.Management.Automation.PSArgumentOutOfRangeException",
                format!("Could not find the following properties from the given class {}: {}. (Parameter 'Property')\nActual value was System.Collections.Hashtable.", c.schema.name, bad.join(", ")),
                "New-CimInstance,",
                "InvalidOperation",
                command(cx),
            );
        }
    }
    let name = class.map_or_else(|| cx.str("ClassName").unwrap_or_default(), |c| c.schema.name.clone());
    if !cx.should_process(&name, "New-CimInstance")? {
        return Ok(());
    }
    let ns: Rc<str> = match class {
        Some(c) => c.ns.clone(),
        None => ns_of(cx).shown.into(),
    };
    let keys = cx.args.strs("Key");
    let client = match class {
        Some(c) => {
            let v = blank(c);
            let i = v.as_native::<CimInstance>().unwrap();
            for (k, x) in &props {
                if let Some(r) = i.assign(&k.to_str(), x, true) {
                    r?;
                }
            }
            v
        }
        None => {
            let mut list = Vec::new();
            for (k, v) in &props {
                let Some(ty) = infer_type(v) else { return infer(cx) };
                let k = k.to_str();
                let key = keys.iter().any(|x| x.eq_ignore_ascii_case(&k));
                list.push(Prop { name: k, ty, value: coerce(v, ty).unwrap_or(Value::Null), key, read_only: false, modified: true });
            }
            local(&name, &ns, list)
        }
    };
    if cx.switch("ClientOnly") {
        return cx.write(client);
    }
    let i = client.as_native::<CimInstance>().unwrap();
    for mut d in dests(cx)? {
        if let (Some(c), None) = (class, &d.origin.computer) {
            (d.target, d.origin) = (c.conn.target.clone(), c.origin.clone());
        }
        let ns: Rc<str> = norm_ns(&ns).into();
        let r = create(&d, &ns, i, &client);
        if let Some((c, o)) = soft(cx, r)? {
            cx.write(decode(&c, &ns, o, &d.origin))?;
        }
    }
    Ok(())
}

fn create(d: &Dest, ns: &str, i: &CimInstance, target: &Value) -> R<(Rc<Conn>, IWbemClassObject)> {
    let t = || target.clone();
    let conn = ok(Conn::open(&d.target, ns), t)?;
    let o = build(&conn, i, target)?;
    let path = ok_at(conn.put(&o, WBEM_FLAG_CREATE_ONLY.0), t)?.or_else(|| i.path());
    let new = match path {
        Some(p) => ok(conn.object(&p), t)?,
        None => o,
    };
    Ok((conn, new))
}

/// Instances named by `-InputObject` or `-Query`, each with its destination.
fn subjects(cx: &mut Cx) -> R<Vec<(Dest, Value)>> {
    if let Some((v, i)) = input_instance(cx) {
        return Ok(dests_of(cx, &i)?.into_iter().map(|d| (d, v.clone())).collect());
    }
    let ns = ns_of(cx);
    let q = cx.str("Query").unwrap_or_default();
    let mut o = Vec::new();
    for d in dests(cx)? {
        for v in collect(cx, &d, &ns, &q)? {
            o.push((Dest { target: d.target.clone(), origin: d.origin.clone(), timeout: d.timeout }, v));
        }
    }
    Ok(o)
}

fn set_instance(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    let props = dict(arg(cx, "Property"));
    for (d, v) in subjects(cx)? {
        if !cx.should_process(&v.to_str(), "Set-CimInstance")? {
            continue;
        }
        let Some(i) = v.as_native::<CimInstance>() else { continue };
        let ns = inst_ns(i);
        assign_all(cx, i, &props)?;
        let r = modify(&d, &ns, i, &v);
        if let Some((c, o)) = soft(cx, r)? {
            if cx.switch("PassThru") {
                cx.write(decode(&c, &ns, o, &d.origin))?;
            }
        }
    }
    Ok(())
}

/// The command itself, as errors about its arguments name it.
fn command(cx: &Cx) -> Value {
    let t = format!("{CIM}CimCmdlets.{}Command", cx.args.meta.name.replace('-', ""));
    obj(&t, [("ToString", Value::str(&t))])
}

/// Sets the values of `-Property` on the object given to Set-CimInstance.
fn assign_all(cx: &Cx, i: &CimInstance, props: &[(Value, Value)]) -> R<()> {
    let bad = |m: String| throw("Microsoft.Management.Infrastructure.CimException", m, "Set-CimInstance,", "InvalidOperation", command(cx));
    for (k, v) in props {
        let k = k.to_str();
        let me = i.to_str();
        let known = i.0.props.borrow().iter().find(|p| p.name.eq_ignore_ascii_case(&k)).map(|p| (p.read_only, p.ty));
        match known {
            Some((true, _)) => return bad(format!("Could not modify readonly property '{k}' of object '{me}'.")),
            Some((_, t)) if coerce(v, t).is_none() => {
                return throw("System.ArgumentException", format!("The input string '{}' was not in a correct format. (Parameter 'value')", v.to_str()), "Set-CimInstance,", "InvalidOperation", command(cx));
            }
            Some(_) => {
                if let Some(r) = i.assign(&k, v, true) {
                    r?;
                }
            }
            None if i.0.schema.is_some() => return bad(format!("Unable to add property '{k}' to input object '{me}'. The class schema does not contain the property.")),
            None => {
                let Some(ty) = infer_type(v) else { return infer(cx) };
                i.0.props.borrow_mut().push(Prop { name: k, ty, value: coerce(v, ty).unwrap_or(Value::Null), key: false, read_only: false, modified: true });
            }
        }
    }
    Ok(())
}

/// Writes the changed properties of an instance.
pub fn modify(d: &Dest, ns: &str, i: &CimInstance, target: &Value) -> R<(Rc<Conn>, IWbemClassObject)> {
    let t = || target.clone();
    let conn = ok(Conn::open(&d.target, ns), t)?;
    let path = i.path().unwrap_or_else(|| i.0.class.to_string());
    // An instance that is not there is left for its provider to refuse.
    let o = match conn.object(&path) {
        Ok(o) => o,
        Err(_) => build(&conn, i, target)?,
    };
    for p in i.0.props.borrow().iter().filter(|p| p.modified && !p.key) {
        put(&conn, &o, &p.name, &p.value, None).map_err(|f| aim(f, target))?;
    }
    ok(unsafe { conn.svc.PutInstance(&o, WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_UPDATE_ONLY.0), None, None) }, t)?;
    let o = ok(conn.object(&path), t)?;
    Ok((conn, o))
}

fn remove_instance(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    if reject_uri(cx)? {
        return Ok(());
    }
    for (d, v) in subjects(cx)? {
        if !cx.should_process(&v.to_str(), "Remove-CimInstance")? {
            continue;
        }
        let Some(i) = v.as_native::<CimInstance>() else { continue };
        let r = ok_at(Conn::open(&d.target, &inst_ns(i)).and_then(|c| unsafe { c.svc.DeleteInstance(&BSTR::from(i.path().unwrap_or_default()), WBEM_GENERIC_FLAG_TYPE(0), None, None) }), || v.clone());
        soft(cx, r)?;
    }
    Ok(())
}

// ---- session commands -----------------------------------------------------------------

fn unsupported<T>(what: &str) -> R<T> {
    throw(
        "System.PlatformNotSupportedException",
        format!("{what} needs the WS-Management protocol. CIM sessions of this shell use DCOM; leave the option out or use New-CimSessionOption -Protocol Dcom."),
        "CimProtocolNotSupported,",
        "NotImplemented",
        Value::Null,
    )
}

fn new_session(cx: &mut Cx) -> R<()> {
    prepare(cx.sh);
    for n in ["Port", "CertificateThumbprint"] {
        if cx.args.has(n) {
            return unsupported(&format!("-{n}"));
        }
    }
    if let Some(a) = cx.str("Authentication") {
        if matches!(&*a.to_ascii_lowercase(), "digest" | "basic" | "credssp") {
            return unsupported(&format!("The authentication mechanism {a}"));
        }
    }
    let opt = arg(cx, "SessionOption");
    let (mut auth, mut imp) = (6, 3);
    if let Some(o) = &opt {
        if o.type_name().ends_with("WSManSessionOptions") {
            return unsupported("The session option");
        }
        let flag = |sh: &mut Shell, n: &str| sh.try_member(o, n).ok().flatten().is_some_and(|v| v.truthy());
        auth = if flag(cx.sh, "PacketPrivacy") {
            6
        } else if flag(cx.sh, "PacketIntegrity") {
            5
        } else {
            4
        };
        imp = match cx.sh.try_member(o, "Impersonation")? {
            Some(Value::Enum(_, n)) if (1..=4).contains(&n) => n as u32,
            _ => 3,
        };
    }
    let cred = match arg(cx, "Credential") {
        Some(c) => c.unwrap_base().as_native::<rsh_core::dotnet::Credential>().map(|c| (c.user.to_string(), c.pass.to_string())),
        _ => None,
    };
    let named = cx.args.has("ComputerName");
    let computers = match cx.args.strs("ComputerName") {
        v if v.is_empty() => vec!["localhost".into()],
        v => v,
    };
    let timeout = cx.int("OperationTimeoutSec").filter(|t| *t > 0).map(|t| t as u64);
    let all = sessions(cx.sh);
    for c in computers {
        let local = cred.is_none() && is_local(&c);
        let target = Rc::new(Target { host: (!local).then(|| c.clone()), cred: cred.as_ref().map(|(u, p)| Auth::new(u, p)), auth_level: auth, imp_level: imp });
        if !cx.switch("SkipTestConnection") {
            let r = ok(Conn::open(&target, NS), || Value::Str(c.clone()));
            if soft(cx, r)?.is_none() {
                continue;
            }
        }
        let id = all.last.get() + 1;
        all.last.set(id);
        let name = cx.str("Name").unwrap_or_else(|| format!("CimSession{id}").into());
        let s = Rc::new(Session { id, name, guid: new_guid(), shown: named.then(|| c.clone()), computer: c, target, timeout, closed: Cell::new(false) });
        all.list.borrow_mut().push(s.clone());
        cx.write(Value::native(CimSession(s)))?;
    }
    Ok(())
}

fn new_guid() -> [u8; 16] {
    let g = unsafe { windows::Win32::System::Com::CoCreateGuid() }.unwrap_or_default();
    let mut b = [0; 16];
    b[..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..].copy_from_slice(&g.data4);
    b
}

/// Sessions that fit the parameters, with an error for each value without one.
fn find_sessions(cx: &mut Cx) -> R<Vec<Rc<Session>>> {
    let all: Vec<Rc<Session>> = sessions(cx.sh).list.borrow().clone();
    let mut found: Vec<Rc<Session>> = Vec::new();
    let mut any = false;
    for v in cx.args.vec("CimSession") {
        any = true;
        if let Some(s) = v.as_native::<CimSession>() {
            found.push(s.0.clone());
        }
    }
    for n in ["ComputerName", "Id", "InstanceId", "Name"] {
        for v in cx.args.vec(n) {
            any = true;
            let t = v.to_str();
            let w = Wildcard::new(&t, true);
            let hits: Vec<Rc<Session>> = all
                .iter()
                .filter(|s| match n {
                    "ComputerName" => s.computer.eq_ignore_ascii_case(&t),
                    "Id" => v.as_i64() == Some(s.id as i64),
                    "InstanceId" => Value::Guid(s.guid).to_str().eq_ignore_ascii_case(&t),
                    _ => w.is_match(&s.name),
                })
                .cloned()
                .collect();
            if hits.is_empty() && !(n == "Name" && t.contains(['*', '?', '['])) {
                report(cx, ErrorRecord::new("Microsoft.Management.Infrastructure.CimException", format!("Could not find CimSession with the given {n} = {t}"), "", "ObjectNotFound", Value::Null))?;
            }
            for s in hits {
                if !found.iter().any(|x| Rc::ptr_eq(x, &s)) {
                    found.push(s);
                }
            }
        }
    }
    Ok(if any { found } else { all })
}

fn get_session(cx: &mut Cx) -> R<()> {
    for s in find_sessions(cx)? {
        cx.write(Value::native(CimSession(s)))?;
    }
    Ok(())
}

fn remove_session(cx: &mut Cx) -> R<()> {
    for s in find_sessions(cx)? {
        let what = format!("CimSession id = {}, name = {}, ComputerName = {}, instance id = {}", s.id, s.name, s.computer, Value::Guid(s.guid).to_str());
        if cx.should_process(&what, "Remove CimSession")? {
            s.closed.set(true);
            sessions(cx.sh).list.borrow_mut().retain(|x| !Rc::ptr_eq(x, &s));
        }
    }
    Ok(())
}

fn new_session_option(cx: &mut Cx) -> R<()> {
    const OPT: &str = "Microsoft.Management.Infrastructure.Options.";
    let e = |t: &str, n: &str| enum_value(&format!("{OPT}{t}"), n);
    let culture = |cx: &Cx, n: &str| arg(cx, n);
    let ty = Rc::new(rsh_core::types::Ty::Named("System.Globalization.CultureInfo".into()));
    let current = rsh_core::dotnet::statics::static_prop(cx.sh, &ty, "CurrentCulture").and_then(|v| v.ok()).unwrap_or(Value::Null);
    let (c, u) = (culture(cx, "Culture").unwrap_or_else(|| current.clone()), culture(cx, "UICulture").unwrap_or(current));
    let proto = cx.str("Protocol").unwrap_or_default();
    let dcom = proto.eq_ignore_ascii_case("dcom") || ["Impersonation", "PacketIntegrity", "PacketPrivacy"].iter().any(|n| cx.args.has(n));
    let on = |cx: &Cx, n: &str, d: bool| Value::Bool(if cx.args.has(n) { cx.switch(n) } else { d });
    let base = format!("{OPT}CimSessionOptions");
    let v = if dcom {
        obj(
            &base,
            [
                ("PacketPrivacy", on(cx, "PacketPrivacy", true)),
                ("PacketIntegrity", on(cx, "PacketIntegrity", true)),
                ("Impersonation", arg(cx, "Impersonation").unwrap_or_else(|| e("ImpersonationType", "Impersonate"))),
                ("Timeout", Value::Span(0)),
                ("Culture", c),
                ("UICulture", u),
            ],
        )
    } else {
        let not = |cx: &Cx, n: &str| Value::Bool(!cx.switch(n));
        obj(
            &base,
            [
                ("DestinationPort", Value::UInt(0)),
                ("MaxEnvelopeSize", Value::UInt(cx.int("MaxEnvelopeSizeKB").unwrap_or(0) as u32)),
                ("CertCACheck", not(cx, "SkipCACheck")),
                ("CertCNCheck", not(cx, "SkipCNCheck")),
                ("CertRevocationCheck", not(cx, "SkipRevocationCheck")),
                ("UseSsl", on(cx, "UseSsl", false)),
                ("ProxyType", arg(cx, "ProxyType").unwrap_or_else(|| e("ProxyType", "WinHttp"))),
                ("PacketEncoding", arg(cx, "Encoding").unwrap_or_else(|| e("PacketEncoding", "Utf8"))),
                ("NoEncryption", on(cx, "NoEncryption", false)),
                ("EncodePortInServicePrincipalName", on(cx, "EncodePortInServicePrincipalName", false)),
                ("HttpUrlPrefix", arg(cx, "HttpPrefix").unwrap_or(Value::Null)),
                ("Timeout", Value::Span(0)),
                ("Culture", c),
                ("UICulture", u),
            ],
        )
    };
    if let Value::Obj(o) = &v {
        o.add_type(&format!("{OPT}{}", if dcom { "DComSessionOptions" } else { "WSManSessionOptions" }));
    }
    cx.write(v)
}

pub const COMMANDS: &[(&str, CmdletEntry)] = &[
    ("get-ciminstance", entry!(get_instance)),
    ("get-cimclass", entry!(get_class)),
    ("get-cimassociatedinstance", entry!(get_associated)),
    ("invoke-cimmethod", entry!(invoke_method)),
    ("new-ciminstance", entry!(new_instance)),
    ("set-ciminstance", entry!(set_instance)),
    ("remove-ciminstance", entry!(remove_instance)),
    ("new-cimsession", entry!(new_session)),
    ("get-cimsession", entry!(get_session)),
    ("remove-cimsession", entry!(remove_session)),
    ("new-cimsessionoption", entry!(new_session_option)),
];
