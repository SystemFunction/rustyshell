//! WS-Management commands over the automation interface of the WinRM client.

use crate::cim::arg;
use crate::com::{create, ComObj};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::format::{col, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::state::is_admin;
use rsh_core::types::{enum_int, enum_value, Ty};
use rsh_core::value::*;
use std::rc::Rc;
use windows::core::{w, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::GroupPolicy::{CLSID_GroupPolicyObject, IGroupPolicyObject, GPO_OPEN_LOAD_REGISTRY, GPO_SECTION_MACHINE};
use windows::Win32::System::Registry::*;

pub const COMMANDS: &[(&str, CmdletEntry)] = &[
    ("connect-wsman", CmdletEntry::Proc(connect)),
    ("disable-wsmancredssp", CmdletEntry::Proc(|cx| credssp(cx, false))),
    ("disconnect-wsman", CmdletEntry::Proc(disconnect)),
    ("enable-wsmancredssp", CmdletEntry::Proc(|cx| credssp(cx, true))),
    ("get-wsmancredssp", CmdletEntry::Proc(get_credssp)),
    ("get-wsmaninstance", CmdletEntry::Proc(get_instance)),
    ("invoke-wsmanaction", CmdletEntry::Proc(invoke_action)),
    ("new-wsmaninstance", CmdletEntry::Proc(new_instance)),
    ("new-wsmansessionoption", CmdletEntry::Proc(new_option)),
    ("remove-wsmaninstance", CmdletEntry::Proc(remove_instance)),
    ("set-wsmaninstance", CmdletEntry::Proc(set_instance)),
    ("set-wsmanquickconfig", CmdletEntry::Proc(quick_config)),
    ("test-wsman", CmdletEntry::Proc(test)),
];

pub const CONFIG_NS: &str = "http://schemas.microsoft.com/wbem/wsman/1/config";
const WQL: &str = "http://schemas.microsoft.com/wbem/wsman/1/WQL";
const SELECTOR: &str = "http://schemas.dmtf.org/wbem/wsman/1/wsman/SelectorFilter";
const ASSOCIATION: &str = "http://schemas.dmtf.org/wbem/wsman/1/cimbinding/associationFilter";
const INVALID: &str = "System.InvalidOperationException";

// ---- a small XML reader for answers the commands look into ------------------------

#[derive(Default, Debug, Clone)]
pub struct Elem {
    /// Name without prefix.
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub kids: Vec<Elem>,
    pub text: String,
}

impl Elem {
    pub fn parse(s: &str) -> Option<Elem> {
        let mut stack = vec![Elem::default()];
        let mut r = s;
        while let Some(i) = r.find('<') {
            stack.last_mut()?.text.push_str(&unescape(&r[..i]));
            r = &r[i..];
            if let Some(t) = r.strip_prefix("<!--") {
                r = &t[t.find("-->")? + 3..];
            } else if let Some(t) = r.strip_prefix("<![CDATA[") {
                let e = t.find("]]>")?;
                stack.last_mut()?.text.push_str(&t[..e]);
                r = &t[e + 3..];
            } else if r.starts_with("<?") || r.starts_with("<!") {
                r = &r[r.find('>')? + 1..];
            } else if r.starts_with("</") {
                let e = stack.pop()?;
                stack.last_mut()?.kids.push(e);
                r = &r[r.find('>')? + 1..];
            } else {
                let (e, closed, rest) = Self::open_tag(&r[1..])?;
                r = rest;
                if closed {
                    stack.last_mut()?.kids.push(e);
                } else {
                    stack.push(e);
                }
            }
        }
        let mut top = stack.pop().filter(|_| stack.is_empty())?;
        (top.kids.len() == 1).then(|| top.kids.remove(0))
    }

    fn open_tag(s: &str) -> Option<(Elem, bool, &str)> {
        let local = |n: &str| n.rsplit(':').next().unwrap_or(n).to_string();
        let end = s.find(|c: char| c.is_whitespace() || c == '/' || c == '>')?;
        let mut e = Elem { name: local(&s[..end]), ..Elem::default() };
        let mut r = s[end..].trim_start();
        loop {
            if let Some(t) = r.strip_prefix("/>") {
                return Some((e, true, t));
            }
            if let Some(t) = r.strip_prefix('>') {
                return Some((e, false, t));
            }
            let (n, t) = r.split_once('=')?;
            let t = t.trim_start();
            let q = t.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            let (v, t) = t[1..].split_once(q)?;
            let n = n.trim();
            if n != "xmlns" && !n.starts_with("xmlns:") && !n.starts_with("xml:") {
                e.attrs.push((local(n), unescape(v)));
            }
            r = t.trim_start();
        }
    }

    pub fn attr(&self, n: &str) -> Option<&str> {
        self.attrs.iter().find(|a| eq_ci(&a.0, n)).map(|a| &*a.1)
    }
    pub fn kid(&self, n: &str) -> Option<&Elem> {
        self.kids.iter().find(|e| eq_ci(&e.name, n))
    }
    /// Text of the element and of everything below it.
    pub fn inner(&self) -> String {
        let mut o = self.text.clone();
        self.kids.iter().for_each(|k| o.push_str(&k.inner()));
        o
    }
    /// Elements of a name at any depth.
    pub fn all<'a>(&'a self, n: &str, o: &mut Vec<&'a Elem>) {
        if eq_ci(&self.name, n) {
            o.push(self);
        }
        self.kids.iter().for_each(|k| k.all(n, o));
    }
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut o = String::with_capacity(s.len());
    let mut r = s;
    while let Some(i) = r.find('&') {
        o.push_str(&r[..i]);
        r = &r[i + 1..];
        let Some((e, rest)) = r.split_once(';').filter(|(e, _)| e.len() < 10) else {
            o.push('&');
            continue;
        };
        let c = match e {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => match e.strip_prefix("#x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => e.strip_prefix('#').and_then(|d| d.parse().ok()),
            }
            .and_then(char::from_u32),
        };
        match c {
            Some(c) => {
                o.push(c);
                r = rest;
            }
            None => o.push('&'),
        }
    }
    o + r
}

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            c => o.push(c),
        }
    }
    o
}

/// XML as .NET writes it: quotes in text need no escape.
fn tidy(xml: &str) -> String {
    let mut o = String::with_capacity(xml.len());
    for p in xml.split_inclusive('>') {
        let i = p.find('<').unwrap_or(p.len());
        o.push_str(&p[..i].replace("&quot;", "\"").replace("&apos;", "'"));
        o.push_str(&p[i..]);
    }
    o
}

/// The root element of an answer as an object of the shell.
fn element(sh: &mut Shell, xml: &str) -> R<Value> {
    let d = sh.convert(&Value::str(xml), &Ty::Named("System.Xml.XmlDocument".into()))?;
    sh.get_member(&d, "DocumentElement")
}

// ---- sessions -----------------------------------------------------------------------

pub fn refuse<T>(msg: &str) -> R<T> {
    throw(INVALID, msg, "WsManError", "InvalidOperation", Value::Null)
}
fn fault<T>(msg: &str, target: Value) -> R<T> {
    throw(INVALID, msg, "WsManError", "InvalidOperation", target)
}
/// Exceptions the commands let through keep their type as the error id.
fn raw<T>(ty: &str, msg: &str) -> R<T> {
    throw(ty, msg, ty, "NotSpecified", Value::Null)
}

fn call(o: &Value, m: &str, a: &[Value]) -> R<Value> {
    match o.as_native::<ComObj>().and_then(|c| c.call_method(m, a)) {
        Some(r) => r,
        None => refuse(&format!("The WS-Management client of this computer has no method {m}.")),
    }
}
fn put(o: &Value, p: &str, v: Value) -> R<()> {
    o.as_native::<ComObj>().and_then(|c| c.set(p, &v)).unwrap_or(Ok(()))
}

/// A connection to the management service of a computer.
#[derive(Clone)]
pub struct Session {
    root: Value,
    link: Value,
}

/// What the connection parameters of a command say.
#[derive(Default)]
struct Access {
    to: String,
    user: Option<(String, String)>,
    thumb: Option<String>,
    auth: String,
    ssl: bool,
    option: Option<Value>,
}

fn automation() -> R<Value> {
    create("WSMan.Automation").or_else(|(_, hr)| refuse(&crate::com::message(hr)))
}

impl Session {
    pub fn local() -> R<Session> {
        let root = automation()?;
        let link = call(&root, "CreateSession", &[Value::str(""), Value::int(0)])?;
        Ok(Session { root, link })
    }

    fn open(sh: &mut Shell, a: &Access) -> R<Session> {
        let clash = |b: &str| raw(INVALID, &format!("A CertificateThumbPrint cannot be specified when {b} is specified."));
        if a.thumb.is_some() {
            if a.user.is_some() {
                return clash("credential");
            }
            if !matches!(&*a.auth, "" | "default" | "clientcertificate") {
                return clash(&a.auth);
            }
        }
        const USER: i64 = 0x1000;
        let mut f = match &*a.auth {
            "none" => 0x8000,
            "digest" => 0x10000 | USER,
            "negotiate" => 0x20000,
            "basic" => 0x40000 | USER,
            "kerberos" => 0x80000,
            "clientcertificate" => 0x200000,
            "credssp" => 0x1000000 | USER,
            _ => 0,
        };
        let root = automation()?;
        let o = call(&root, "CreateConnectionOptions", &[])?;
        if let Some((u, p)) = &a.user {
            // Accounts without a domain are local ones of the other computer.
            let bare = u.contains(['\\', '@']) || matches!(&*a.auth, "digest" | "basic");
            put(&o, "UserName", Value::string(if bare { u.clone() } else { format!("\\{u}") }))?;
            put(&o, "Password", Value::str(p))?;
            f |= USER;
        }
        if let Some(t) = &a.thumb {
            put(&o, "CertificateThumbprint", Value::str(t))?;
            f |= 0x200000;
        }
        if a.ssl {
            f |= 0x8000000;
        }
        let mut timeout = 0;
        let mut wide = false;
        if let Some(s) = &a.option {
            let on = |sh: &mut Shell, n: &str| sh.get_member(s, n).map(|v| v.truthy());
            for (n, bit) in [("SkipCACheck", 0x2000), ("SkipCNCheck", 0x4000), ("SkipRevocationCheck", 0x2000000), ("SPNPort", 0x400000)] {
                if on(sh, n)? {
                    f |= bit;
                }
            }
            if !on(sh, "UseEncryption")? {
                f |= 0x100000;
            }
            wide = on(sh, "UseUtf16")?;
            timeout = sh.get_member(s, "OperationTimeout")?.as_i64().unwrap_or(0);
            let auth = sh.get_member(s, "ProxyAuthentication")?.as_i64().unwrap_or(0);
            if auth != 0 {
                let kind = sh.get_member(s, "ProxyAccessType")?.as_i64().unwrap_or(0);
                let c = sh.get_member(s, "ProxyCredential")?;
                let (u, p) = if c.is_null() { (Value::Null, Value::Null) } else { (sh.get_member(&c, "UserName")?, sh.get_member(&c, "Password")?) };
                call(&o, "SetProxy", &[Value::int(1 << kind), Value::int(auth), u, p])?;
            }
        }
        f |= if wide { 0x800000 } else { 1 };
        let link = call(&root, "CreateSession", &[Value::str(&a.to), Value::int(f), o])?;
        let s = Session { root, link };
        if timeout > 0 {
            s.timeout(timeout)?;
        }
        Ok(s)
    }

    fn timeout(&self, ms: i64) -> R<()> {
        put(&self.link, "Timeout", Value::int(ms))
    }

    /// The report about the last operation, empty when it went well.
    fn error(&self) -> Option<String> {
        [&self.root, &self.link].into_iter().find_map(|o| {
            let e = o.as_native::<ComObj>()?.call_method("Error", &[])?.ok()?.to_str().to_string();
            (!e.is_empty()).then_some(e)
        })
    }

    /// Runs an operation; the service's own report replaces the exception.
    fn run<T>(&self, target: &Value, f: impl FnOnce(&Session) -> R<T>) -> R<T> {
        f(self).or_else(|e| match (e, self.error()) {
            (Flow::Throw(_), Some(x)) => fault(&tidy(&x), target.clone()),
            (e, _) => Err(e),
        })
    }

    pub fn get(&self, r: &Value) -> R<String> {
        self.run(&Value::Null, |s| s.text("Get", &[r.clone(), Value::int(0)]))
    }
    pub fn put(&self, r: &Value, xml: &str) -> R<String> {
        self.run(&Value::Null, |s| s.text("Put", &[r.clone(), Value::str(xml), Value::int(0)]))
    }
    pub fn delete(&self, r: &Value) -> R<()> {
        self.run(&Value::Null, |s| s.text("Delete", &[r.clone(), Value::int(0)]).map(|_| ()))
    }
    pub fn list(&self, r: &str) -> R<Vec<String>> {
        self.run(&Value::Null, |s| {
            let mut o = Vec::new();
            s.each(&Value::str(r), "", "", 0, &mut |x| {
                o.push(x);
                Ok(())
            })?;
            Ok(o)
        })
    }
    fn invoke(&self, action: &str, r: &Value, xml: &str) -> R<String> {
        self.run(&Value::Null, |s| s.text("Invoke", &[Value::str(action), r.clone(), Value::str(xml), Value::int(0)]))
    }
    fn text(&self, m: &str, a: &[Value]) -> R<String> {
        Ok(call(&self.link, m, a)?.to_str().to_string())
    }
    fn each(&self, r: &Value, filter: &str, dialect: &str, flags: i64, f: &mut dyn FnMut(String) -> R<()>) -> R<()> {
        let e = call(&self.link, "Enumerate", &[r.clone(), Value::str(filter), Value::str(dialect), Value::int(flags)])?;
        while !call(&e, "AtEndOfStream", &[])?.truthy() {
            f(call(&e, "ReadItem", &[])?.to_str().to_string())?;
        }
        Ok(())
    }

    /// Address of a resource with its selectors and options.
    fn locate(&self, uri: &str, selectors: &[(String, String)]) -> R<Value> {
        let l = call(&self.root, "CreateResourceLocator", &[Value::str(uri)])?;
        for (k, v) in selectors {
            call(&l, "AddSelector", &[Value::str(k), Value::str(v)])?;
        }
        Ok(l)
    }
    pub fn resource(&self, uri: &str, selectors: &[(String, String)]) -> R<Value> {
        self.locate(uri, selectors)
    }
}

/// Connections kept by Connect-WSMan, by computer name.
#[derive(Default)]
pub struct Sessions(pub std::cell::RefCell<Vec<(String, Session)>>);

pub fn sessions(sh: &mut Shell) -> Rc<Sessions> {
    sh.ext.get::<Sessions>("wsman-sessions")
}

fn text(cx: &Cx, n: &str) -> Option<String> {
    arg(cx, n).filter(|v| !v.is_null()).map(|v| v.to_str().to_string())
}
fn hash(cx: &Cx, n: &str) -> Vec<(String, Value)> {
    match arg(cx, n).map(|v| v.unwrap_base()) {
        Some(Value::Hash(h)) => h.entries().into_iter().map(|(k, v)| (k.to_str().to_string(), v)).collect(),
        _ => vec![],
    }
}
fn selectors(cx: &Cx) -> Vec<(String, String)> {
    hash(cx, "SelectorSet").into_iter().map(|(k, v)| (k, v.to_str().to_string())).collect()
}

/// Computer name as the user gave it; empty names and `.` mean this computer.
fn computer(cx: &Cx) -> Option<String> {
    arg(cx, "ComputerName").map(|v| v.to_str().to_string()).map(|c| if c.is_empty() || c == "." { "localhost".into() } else { c })
}

/// Connection string, and the computer it leads to.
fn target(cx: &mut Cx) -> R<(String, Option<String>)> {
    if let Some(u) = text(cx, "ConnectionURI") {
        let Some((_, host)) = u.split_once("//") else {
            return fault("This command cannot be executed because the Connection URI is not in correct format. Please check the connection uri and Run your command again.", arg(cx, "ConnectionURI").unwrap_or(Value::Null));
        };
        let host = host.split([':', '/']).next().unwrap_or(host).trim().to_string();
        return Ok((u.clone(), Some(host)));
    }
    let port = arg(cx, "Port").and_then(|p| p.as_i64()).unwrap_or(0);
    if arg(cx, "Port").is_some() && port < 1 {
        crate::counter::positive(cx, "Port")?;
    }
    let app = text(cx, "ApplicationName");
    let name = computer(cx);
    let mut to = name.clone().unwrap_or_else(|| if port != 0 || app.is_some() { "localhost".into() } else { String::new() });
    if port != 0 {
        to.push_str(&format!(":{port}"));
    }
    if let Some(a) = app {
        to.push_str(&format!("/{a}"));
    }
    Ok((to, name))
}

fn session(cx: &mut Cx) -> R<(Session, Value)> {
    let (to, name) = target(cx)?;
    let user = arg(cx, "Credential").and_then(|c| c.unwrap_base().as_native::<rsh_core::dotnet::Credential>().map(|c| (c.user.to_string(), c.pass.to_string())));
    let a = Access {
        to,
        user,
        thumb: text(cx, "CertificateThumbprint"),
        auth: text(cx, "Authentication").unwrap_or_default().to_ascii_lowercase(),
        ssl: cx.args.switch("UseSSL"),
        option: arg(cx, "SessionOption").filter(|v| !v.is_null()),
    };
    Ok((Session::open(cx.sh, &a)?, name.map_or(Value::Null, Value::string)))
}

/// The resource of the parameters ResourceURI, SelectorSet and OptionSet.
fn resource(cx: &mut Cx, s: &Session) -> R<(Value, Value)> {
    let uri = arg(cx, "ResourceURI").unwrap_or(Value::Null);
    let l = s.locate(&uri.to_str(), &selectors(cx))?;
    for (k, v) in hash(cx, "OptionSet") {
        call(&l, "AddOption", &[Value::string(k), v, Value::int(1)])?;
    }
    if let Some(f) = text(cx, "Fragment").filter(|f| !f.is_empty()) {
        put(&l, "FragmentPath", Value::string(f))?;
        if let Some(d) = dialect(cx) {
            put(&l, "FragmentDialect", Value::string(d))?;
        }
    }
    Ok((l, uri))
}
fn dialect(cx: &Cx) -> Option<String> {
    let d = text(cx, "Dialect")?;
    Some(match &*d.to_ascii_lowercase() {
        "wql" => WQL.into(),
        "selector" => SELECTOR.into(),
        "association" => ASSOCIATION.into(),
        _ => d,
    })
}

// ---- commands ------------------------------------------------------------------------

fn test(cx: &mut Cx) -> R<()> {
    let (s, name) = session(cx)?;
    // Silent computers are given up after a second.
    s.timeout(1000)?;
    match s.run(&name, |s| s.text("Identify", &[Value::int(0)])) {
        Ok(x) => {
            let v = element(cx.sh, &x)?;
            cx.write(v)
        }
        Err(Flow::Throw(e)) => cx.error((*e).clone()),
        Err(e) => Err(e),
    }
}

fn connect(cx: &mut Cx) -> R<()> {
    let (s, name) = session(cx)?;
    if let Err(e) = s.text("Identify", &[Value::int(0)]) {
        let Flow::Throw(e) = e else { return Err(e) };
        return fault(&e.message(), name);
    }
    let name = if name.is_null() { "localhost".into() } else { name.to_str().to_string() };
    let all = sessions(cx.sh);
    let mut all = all.0.borrow_mut();
    all.retain(|x| !eq_ci(&x.0, &name));
    all.push((name.to_lowercase(), s));
    Ok(())
}

fn disconnect(cx: &mut Cx) -> R<()> {
    let name = computer(cx).unwrap_or_else(|| "localhost".into());
    let v = Value::str(&name);
    if eq_ci(&name, "localhost") {
        return fault("This command cannot be used to remove the computer 'localhost' because it will always be connected. Give some other connected computer and run your command.", v);
    }
    let all = sessions(cx.sh);
    let mut all = all.0.borrow_mut();
    let n = all.len();
    all.retain(|x| !eq_ci(&x.0, &name));
    if all.len() == n {
        return fault("The WinRM client cannot complete the operation.Check if the computer name is valid.", v);
    }
    Ok(())
}

fn get_instance(cx: &mut Cx) -> R<()> {
    let (s, _) = session(cx)?;
    let (l, uri) = resource(cx, &s)?;
    if cx.args.switch("Enumerate") {
        return enumerate(cx, &s, &l, &uri);
    }
    let x = s.run(&uri, |s| s.text("Get", &[l.clone(), Value::int(0)]))?;
    if text(cx, "Fragment").is_some_and(|f| !f.is_empty()) {
        let Some(e) = Elem::parse(&x) else { return refuse("The answer of the service is not valid XML.") };
        return cx.write(Value::string(format!("{}={}", e.name, e.inner())));
    }
    let v = element(cx.sh, &x)?;
    cx.write(v)
}

/// `name='value';…` as the selectors of a filter.
fn selector_filter(f: &str) -> String {
    let mut o = String::from("<wsman:SelectorSet xmlns:wsman='http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd'>");
    for p in f.trim().split(';').filter_map(|p| p.split_once('=')) {
        let v = p.1.trim().trim_matches(['"', '\'']);
        o.push_str(&format!("<wsman:Selector Name='{}'>{}</wsman:Selector>", escape(p.0.trim()), escape(v)));
    }
    o + "</wsman:SelectorSet>"
}

fn enumerate(cx: &mut Cx, s: &Session, l: &Value, uri: &Value) -> R<()> {
    let mut flags = match &*text(cx, "ReturnType").unwrap_or_default().to_ascii_lowercase() {
        "epr" => 2,
        "objectandepr" => 4,
        _ => 0,
    };
    if cx.args.switch("Shallow") {
        flags |= 0x20;
    } else if cx.args.switch("BasePropertiesOnly") {
        flags |= 0x40;
    }
    let mut filter = text(cx, "Filter").unwrap_or_default();
    let mut lang = String::new();
    if !filter.is_empty() {
        lang = dialect(cx).unwrap_or_else(|| WQL.into());
        if eq_ci(&lang, SELECTOR) {
            filter = selector_filter(&filter);
        } else if eq_ci(&lang, ASSOCIATION) && cx.args.switch("Associations") {
            flags |= 0x80;
        }
    }
    let r = s.each(l, &filter, &lang, flags, &mut |x| {
        let v = element(cx.sh, &x)?;
        cx.write(v)
    });
    let Err(Flow::Throw(e)) = r else { return r };
    cx.error(ErrorRecord::from_exception(e.exception.clone(), "Exception", "InvalidOperation", Value::Null))?;
    s.error().map_or(Ok(()), |x| fault(&tidy(&x), uri.clone()))
}

/// The new values as XML, from the file or the value set.
fn input(cx: &mut Cx, l: &Value, root: Option<String>) -> R<String> {
    if let (Some(f), true) = (text(cx, "FilePath"), arg(cx, "ValueSet").is_none()) {
        let p = cx.sh.resolve_fs_path(&f);
        if !std::path::Path::new(&p).is_file() {
            return raw("System.IO.FileNotFoundException", "This command cannot be used because file does not exist.Check the file existence and run your command.");
        }
        return Ok(rsh_core::error::io(std::fs::read_to_string(&p), &f)?.trim_start_matches('\u{feff}').to_string());
    }
    let uri = call(l, "ResourceURI", &[])?.to_str().to_string();
    let uri = uri.split('?').next().unwrap_or_default();
    let last = uri.rsplit(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))).next().unwrap_or(uri);
    let root = root.unwrap_or_else(|| last.to_string());
    let (mut body, mut nil) = (String::new(), "");
    for (k, v) in hash(cx, "ValueSet") {
        if v.is_null() {
            nil = " xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"";
            body.push_str(&format!("<p:{k} xsi:nil=\"true\"></p:{k}>"));
        } else {
            body.push_str(&format!("<p:{k}>{}</p:{k}>", escape(&cx.sh.to_str(&v)?)));
        }
    }
    Ok(format!("<p:{root} xmlns:p=\"{}\"{nil}>{body}</p:{root}>", escape(uri)))
}

fn answer(cx: &mut Cx, x: &str) -> R<()> {
    let v = element(cx.sh, x)?;
    cx.write(v)
}

fn new_instance(cx: &mut Cx) -> R<()> {
    let (s, _) = session(cx)?;
    let (l, uri) = resource(cx, &s)?;
    let x = input(cx, &l, None)?;
    let x = s.run(&uri, |s| s.text("Create", &[l.clone(), Value::string(x), Value::int(0)]))?;
    answer(cx, &x)
}

fn invoke_action(cx: &mut Cx) -> R<()> {
    let (s, _) = session(cx)?;
    let (l, uri) = resource(cx, &s)?;
    let action = text(cx, "Action").unwrap_or_default();
    let x = input(cx, &l, Some(format!("{action}_INPUT")))?;
    let x = s.run(&uri, |s| s.text("Invoke", &[Value::str(&action), l.clone(), Value::string(x), Value::int(0)]))?;
    answer(cx, &x)
}

fn remove_instance(cx: &mut Cx) -> R<()> {
    let (s, _) = session(cx)?;
    let (l, uri) = resource(cx, &s)?;
    s.run(&uri, |s| s.text("Delete", &[l.clone(), Value::int(0)]).map(|_| ()))
}

fn set_instance(cx: &mut Cx) -> R<()> {
    let (s, _) = session(cx)?;
    let (l, uri) = resource(cx, &s)?;
    let x = if text(cx, "FilePath").is_some() && arg(cx, "ValueSet").is_none() {
        input(cx, &l, None)?
    } else {
        // The service wants the whole resource back with the new values in it.
        let old = s.run(&uri, |s| s.text("Get", &[l.clone(), Value::int(0)]))?;
        let root = element(cx.sh, &old)?;
        let kids = sh_nodes(cx.sh, &root)?;
        for (k, v) in hash(cx, "ValueSet") {
            let mut hit = Vec::new();
            for n in &kids {
                let base = eq_ci(&k, "location") && &*cx.sh.get_member(n, "NamespaceURI")?.to_str() == "http://schemas.dmtf.org/wbem/wscim/1/base";
                if *cx.sh.get_member(n, "LocalName")?.to_str() == *k && !base {
                    hit.push(n.clone());
                }
            }
            let n = match &hit[..] {
                [n] => n,
                [] => return raw("System.ArgumentException", "This command cannot be used because the parameter does not match any properties on the ResourceURI.Check the input parameters and run your command."),
                _ => return raw("System.ArgumentException", "This command cannot be used because the parameter matches multiple properties on the ResourceURI.Check the input parameters and run your command."),
            };
            for c in sh_nodes(cx.sh, n)? {
                if &*cx.sh.get_member(&c, "NodeType")?.to_str() != "Text" {
                    return raw("System.ArgumentException", "This command cannot be used because the parameter matches a non-text property on the ResourceURI.Check the input parameters and run your command.");
                }
            }
            let t = cx.sh.to_str(&v)?;
            cx.sh.set_member(n, "InnerText", Value::Str(t))?;
        }
        cx.sh.get_member(&root, "OuterXml")?.to_str().to_string()
    };
    let x = s.run(&uri, |s| s.text("Put", &[l.clone(), Value::string(x), Value::int(0)]))?;
    let Some(f) = text(cx, "Fragment").filter(|f| !f.is_empty()) else { return answer(cx, &x) };
    let root = element(cx.sh, &x)?;
    for n in sh_nodes(cx.sh, &root)? {
        let name = cx.sh.get_member(&n, "Name")?.to_str();
        if eq_ci(&name, &f) {
            let t = cx.sh.get_member(&n, "InnerText")?.to_str();
            cx.write(Value::string(format!("{name} = {t}")))?;
        }
    }
    Ok(())
}
fn sh_nodes(sh: &mut Shell, n: &Value) -> R<Vec<Value>> {
    Ok(sh.get_member(n, "ChildNodes")?.to_vec())
}

fn new_option(cx: &mut Cx) -> R<()> {
    let auth = arg(cx, "ProxyAuthentication").map_or(0, |v| v.as_i64().unwrap_or(0));
    let cred = arg(cx, "ProxyCredential").and_then(|c| c.unwrap_base().as_native::<rsh_core::dotnet::Credential>().map(|c| (c.user.to_string(), c.pass.to_string())));
    let no = |cx: &mut Cx, m: &str| cx.err(INVALID, m, "InvalidOperationException", "InvalidOperation", Value::Null);
    if auth & 6 != 0 && cred.is_none() {
        return no(cx, "This command cannot be used without credential because the authentication algorithm is Basic or Digest. Use Credentials parameter to specify value and run your command.");
    }
    if auth == 0 && cred.is_some() {
        return no(cx, "This command cannot be used without Basic or Digest authentication algorithm because credentials are specified.Use Basic or Digest authentication algorithm and run your command.");
    }
    for n in ["SPNPort", "OperationTimeout"] {
        if arg(cx, n).and_then(|v| v.as_i64()).is_some_and(|v| v < 0) {
            return throw(
                "System.Management.Automation.ParameterBindingValidationException",
                format!("Cannot validate argument on parameter '{n}'. The {} argument is less than the minimum allowed range of 0. Supply an argument that is greater than or equal to 0 and then try the command again.", arg(cx, n).unwrap_or(Value::Null).to_str()),
                "ParameterArgumentValidationError",
                "InvalidData",
                Value::Null,
            );
        }
    }
    let on = |cx: &Cx, n: &str| Value::Bool(cx.args.switch(n));
    let int = |cx: &Cx, n: &str| Value::int(arg(cx, n).and_then(|v| v.as_i64()).unwrap_or(0));
    let cred = cred.map_or(Value::Null, |(u, p)| {
        let (d, u) = u.split_once('\\').map_or((String::new(), u.clone()), |(d, u)| (d.to_string(), u.to_string()));
        obj("System.Net.NetworkCredential", [("UserName", Value::string(u)), ("Password", Value::string(p)), ("Domain", Value::string(d))])
    });
    let v = obj(
        "Microsoft.WSMan.Management.SessionOption",
        [
            ("SkipCACheck", on(cx, "SkipCACheck")),
            ("SkipCNCheck", on(cx, "SkipCNCheck")),
            ("SkipRevocationCheck", on(cx, "SkipRevocationCheck")),
            ("UseEncryption", Value::Bool(!cx.args.switch("NoEncryption"))),
            ("UseUtf16", on(cx, "UseUTF16")),
            ("ProxyAuthentication", enum_int("Microsoft.WSMan.Management.ProxyAuthentication", auth)),
            ("SPNPort", int(cx, "SPNPort")),
            ("OperationTimeout", int(cx, "OperationTimeout")),
            ("ProxyCredential", cred),
            ("ProxyAccessType", arg(cx, "ProxyAccessType").unwrap_or_else(|| enum_value("Microsoft.WSMan.Management.ProxyAccessType", "ProxyIEConfig"))),
        ],
    );
    cx.write(v)
}

// ---- configuration of the service -------------------------------------------------------

pub fn need_admin() -> R<()> {
    if is_admin() {
        return Ok(());
    }
    raw(INVALID, "Access is denied. You need to run this cmdlet from an elevated process.")
}
/// Asks before a change with consequences for the security of the computer.
pub fn sure(sh: &mut Shell, title: &str, text: &str) -> bool {
    sh.host.choice(title, text, &["&Yes", "&No"], 1) == 0
}

const AUTH: [(&str, &str); 2] = [("winrm/config/client/auth", "client"), ("winrm/config/service/auth", "service")];
const POLICY: &str = "Software\\Policies\\Microsoft\\Windows\\CredentialsDelegation";
const FRESH: &str = "AllowFreshCredentials";
const WITH_DEFAULTS: &str = "ConcatenateDefaults_AllowFresh";

/// Whether CredSSP is on in the client or the service.
fn credssp_state(s: &Session, side: usize) -> R<bool> {
    let x = s.get(&Value::str(AUTH[side].0))?;
    match Elem::parse(&x).and_then(|e| e.kid("CredSSP").map(|c| eq_ci(c.inner().trim(), "true"))) {
        Some(b) => Ok(b),
        None => throw(
            INVALID,
            "This command cannot be used because the configuration is corrupted. Run WinRM invoke Restore WinRM/config to restore the default configuration",
            "WinrmNotConfigured",
            "InvalidOperation",
            Value::Null,
        ),
    }
}
fn set_credssp(s: &Session, side: usize, on: bool) -> R<String> {
    s.put(&Value::str(AUTH[side].0), &format!("<cfg:Auth xmlns:cfg=\"{CONFIG_NS}/{}/auth\"><cfg:CredSSP>{on}</cfg:CredSSP></cfg:Auth>", AUTH[side].1))
}

fn get_credssp(cx: &mut Cx) -> R<()> {
    need_admin()?;
    let s = Session::local()?;
    credssp_state(&s, 0)?;
    let l = delegates();
    let culture = rsh_core::culture::current();
    cx.write(Value::string(if l.is_empty() {
        "The machine is not configured to allow delegating fresh credentials.".into()
    } else {
        format!("The machine is configured to allow delegating fresh credentials to the following target(s):{}", l.join(&culture.list_sep))
    }))?;
    let on = credssp_state(&s, 1)?;
    cx.write(Value::str(if on { "This computer is configured to receive credentials from a remote client computer." } else { "This computer is not configured to receive credentials from a remote client computer." }))
}

fn credssp(cx: &mut Cx, on: bool) -> R<()> {
    need_admin()?;
    let role = text(cx, "Role").unwrap_or_default();
    let client = eq_ci(&role, "Client");
    let hosts: Vec<String> = arg(cx, "DelegateComputer").map(|v| v.to_vec().iter().map(|v| v.to_str().to_string()).collect()).unwrap_or_default();
    if on && !client && !hosts.is_empty() {
        return raw(INVALID, &format!("The DelegateComputer parameter cannot be used when the Role parameter value is {role}. The DelegateComputer parameter can be used only when the Role parameter value is Client."));
    }
    if on && client && hosts.is_empty() {
        return raw(INVALID, "The DelegateComputer parameter is mandatory when the Role parameter value is Client.");
    }
    if on && !cx.args.switch("Force") {
        let q = if client {
            "With CredSSP this computer hands your user name and password to the computers named. A malicious or compromised one could use them.\nDo you want to enable CredSSP authentication?"
        } else {
            "With CredSSP this computer receives the user names and passwords of clients that connect. If it is malicious or compromised, they are exposed.\nDo you want to enable CredSSP authentication?"
        };
        if !sure(cx.sh, "CredSSP Authentication Configuration for WS-Management", q) {
            return Ok(());
        }
    }
    let s = Session::local()?;
    let side = if client { 0 } else { 1 };
    credssp_state(&s, side)?;
    let x = set_credssp(&s, side, on)?;
    if client {
        let h: Vec<String> = hosts.iter().map(|h| format!("wsman/{h}")).collect();
        if let Err(e) = delegate(on.then_some(h.clone())) {
            return refuse(&format!("The local group policy could not be changed. {e}"));
        }
        // The policy reaches the registry of the computer a little later.
        let applied = |l: &[String]| if on { h.iter().all(|h| l.iter().any(|x| eq_ci(x, h))) } else { l.is_empty() };
        let mut ok = false;
        for _ in 0..60 {
            if applied(&delegates()) {
                ok = true;
                break;
            }
            cx.sh.sleep(1000)?;
        }
        if !ok {
            return refuse(if on { "This command cannot be executed because the setting cannot be enabled." } else { "This command cannot be executed because the setting cannot be disabled." });
        }
    }
    if on { answer(cx, &x) } else { Ok(()) }
}

/// Open registry key that closes itself.
struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}
impl Key {
    fn values(&self) -> Vec<(String, String)> {
        let mut o = Vec::new();
        for i in 0.. {
            let (mut n, mut d) = ([0u16; 1024], [0u16; 4096]);
            let (mut nl, mut dl, mut kind) = (n.len() as u32, std::mem::size_of_val(&d) as u32, 0u32);
            let r = unsafe { RegEnumValueW(self.0, i, Some(windows::core::PWSTR(n.as_mut_ptr())), &mut nl, None, Some(&mut kind), Some(d.as_mut_ptr() as *mut u8), Some(&mut dl)) };
            if r != ERROR_SUCCESS {
                break;
            }
            if kind == REG_SZ.0 {
                let s = String::from_utf16_lossy(&d[..(dl as usize / 2).min(d.len())]);
                o.push((String::from_utf16_lossy(&n[..nl as usize]), s.trim_end_matches('\0').to_string()));
            }
        }
        o
    }
    fn set(&self, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> WIN32_ERROR {
        unsafe { RegSetValueExW(self.0, &HSTRING::from(name), None, kind, Some(data)) }
    }
}

/// Targets that may get fresh credentials, as the policy in force says.
fn delegates() -> Vec<String> {
    let mut k = HKEY::default();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(format!("{POLICY}\\{FRESH}")), None, KEY_READ, &mut k) } != ERROR_SUCCESS {
        return vec![];
    }
    Key(k).values().into_iter().map(|v| v.1).filter(|v| v.to_ascii_lowercase().starts_with("wsman")).collect()
}

/// Adds targets to the local group policy, or takes those of WS-Management
/// out. The policy editor object wants an apartment of its own.
fn delegate(add: Option<Vec<String>>) -> windows::core::Result<()> {
    let work = move || unsafe {
        let gpo: IGroupPolicyObject = CoCreateInstance(&CLSID_GroupPolicyObject, None, CLSCTX_INPROC_SERVER)?;
        gpo.OpenLocalMachineGPO(GPO_OPEN_LOAD_REGISTRY)?;
        let mut root = HKEY::default();
        gpo.GetRegistryKey(GPO_SECTION_MACHINE, &mut root)?;
        let root = Key(root);
        let open = |p: &str| -> windows::core::Result<Key> {
            let mut k = HKEY::default();
            RegCreateKeyExW(root.0, &HSTRING::from(p), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_READ | KEY_WRITE, None, &mut k, None).ok()?;
            Ok(Key(k))
        };
        let top = open(POLICY)?;
        let list = open(&format!("{POLICY}\\{FRESH}"))?;
        let old = list.values();
        for (n, _) in &old {
            RegDeleteValueW(list.0, &HSTRING::from(n)).ok()?;
        }
        let mut now: Vec<String> = old.into_iter().map(|v| v.1).collect();
        match &add {
            Some(a) => a.iter().for_each(|a| {
                if !now.iter().any(|n| eq_ci(n, a)) {
                    now.push(a.clone());
                }
            }),
            None => now.retain(|n| !n.to_ascii_lowercase().starts_with("wsman")),
        }
        for (i, v) in now.iter().enumerate() {
            let d: Vec<u8> = v.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
            list.set(&(i + 1).to_string(), REG_SZ, &d).ok()?;
        }
        if now.is_empty() {
            drop(list);
            let _ = RegDeleteValueW(top.0, &HSTRING::from(FRESH));
            let _ = RegDeleteValueW(top.0, &HSTRING::from(WITH_DEFAULTS));
            let _ = RegDeleteTreeW(top.0, &HSTRING::from(FRESH));
        } else {
            top.set(FRESH, REG_DWORD, &1u32.to_le_bytes()).ok()?;
            top.set(WITH_DEFAULTS, REG_DWORD, &1u32.to_le_bytes()).ok()?;
        }
        // Registry settings of the policy, saved in the name of its editor.
        let registry = GUID::from_u128(0x35378eac_683f_11d2_a89a_00c04fbbcfa2);
        let editor = GUID::from_u128(0x0f6b957e_509e_11d1_a7cc_0000f87571e3);
        gpo.Save(true, true, &registry as *const _ as *mut _, &editor as *const _ as *mut _)
    };
    std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let r = work();
        CoUninitialize();
        r
    })
    .join()
    .unwrap_or_else(|_| Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)))
}

fn quick_config(cx: &mut Cx) -> R<()> {
    need_admin()?;
    let q = "This command lets other computers manage this one through the WinRM service. It starts the service and sets it to start by itself, creates a listener for requests on every address and opens the firewall for WS-Management traffic.\nDo you want to enable remote management?";
    if !cx.args.switch("Force") && !sure(cx.sh, "WinRM Quick Configuration", q) {
        return Ok(());
    }
    let s = Session::local()?;
    let ns = format!("{CONFIG_NS}/service");
    let at = Value::str("winrm/config/service");
    let analyze = format!(
        "<Analyze_INPUT xmlns=\"{ns}\"><Transport>{}</Transport>{}</Analyze_INPUT>",
        if cx.args.switch("UseSSL") { "https" } else { "http" },
        if cx.args.switch("SkipNetworkProfileCheck") { "<Force/>" } else { "" }
    );
    let steps = [
        ("AnalyzeService", format!("<AnalyzeService_INPUT xmlns=\"{ns}\"></AnalyzeService_INPUT>"), "EnableService", "WinRM is already set up to receive requests on this computer.", "WinRM has been updated to receive requests."),
        ("Analyze", analyze, "EnableRemoting", "WinRM is already set up for remote management on this computer.", "WinRM has been updated for remote management."),
    ];
    for (check, xml, change, fine, done) in steps {
        let x = s.invoke(check, &at, &xml)?;
        let Some(e) = Elem::parse(&x) else { return refuse("The answer of the service is not valid XML.") };
        let state = e.kid("RemotingEnabled");
        let results = e.kid("Results").map(|r| r.inner()).unwrap_or_default();
        match state.map(|s| s.inner()).as_deref() {
            Some("true") => {
                cx.write(Value::str(fine))?;
                continue;
            }
            Some("false") => {}
            _ => return cx.err("System.ArgumentException", "Could not parse the state of remote management in the answer of the service.", "InvalidOperation", "InvalidOperation", Value::Null),
        }
        if state.and_then(|s| s.attr("Source")) == Some("GPO") {
            return cx.err("System.ArgumentException", &format!("WinRM is configured by group policy and cannot be changed here. {results}"), "NotSpecified", "NotSpecified", Value::Null);
        }
        // The service itself says what has to change.
        let tag = format!("{change}_INPUT");
        let Some(input) = outer(&x, &tag, &ns).filter(|_| !results.is_empty()) else {
            return cx.err("System.ArgumentException", "The answer of the service does not say what has to be changed.", "InvalidOperation", "InvalidOperation", Value::Null);
        };
        let x = s.invoke(change, &at, &input)?;
        let e = Elem::parse(&x).unwrap_or_default();
        if e.kid("Status").map(|s| s.inner()).as_deref() != Some("succeeded") {
            return refuse("One or more update steps could not be completed.");
        }
        cx.write(Value::str(done))?;
        cx.write(Value::string(e.kid("Results").map(|r| r.inner()).unwrap_or_default()))?;
    }
    Ok(())
}

/// The text of an element, with the namespace of its prefix declared.
fn outer(xml: &str, tag: &str, ns: &str) -> Option<String> {
    // The opening tag: nothing but a prefix stands before the name.
    let (at, start) = xml.match_indices(tag).find_map(|(at, _)| {
        let start = xml[..at].rfind('<')?;
        let p = &xml[start + 1..at];
        let whole = xml[at + tag.len()..].starts_with(['>', ' ']);
        (whole && !p.starts_with('/') && (p.is_empty() || p.ends_with(':')) && !p.contains([' ', '>'])).then_some((at, start))
    })?;
    let prefix = &xml[start + 1..at];
    let close = format!("</{prefix}{tag}>");
    let end = xml[start..].find(&close)? + start + close.len();
    let decl = if prefix.is_empty() { format!(" xmlns=\"{ns}\"") } else { format!(" xmlns:{}=\"{ns}\"", prefix.trim_end_matches(':')) };
    let head = &xml[start..at + tag.len()];
    let rest = &xml[at + tag.len()..end];
    Some(if rest.split('>').next()?.contains(decl.trim()) { format!("{head}{rest}") } else { format!("{head}{decl}{rest}") })
}

/// State of the local WinRM service.
pub fn service_running() -> bool {
    use windows::Win32::System::Services::*;
    unsafe {
        let Ok(m) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else { return false };
        let on = OpenServiceW(m, w!("WinRM"), SERVICE_QUERY_STATUS).is_ok_and(|s| {
            let mut st = SERVICE_STATUS::default();
            let ok = QueryServiceStatus(s, &mut st).is_ok() && st.dwCurrentState == SERVICE_RUNNING;
            let _ = CloseServiceHandle(s);
            ok
        });
        let _ = CloseServiceHandle(m);
        on
    }
}

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["System.Xml.XmlElement#http://schemas.dmtf.org/wbem/wsman/identity/1/wsmanidentity.xsd#IdentifyResponse"],
    group: None,
    kind: ViewKind::List(&[
        col("wsmid", 0, Get::P("wsmid")),
        col("ProtocolVersion", 0, Get::P("ProtocolVersion")),
        col("ProductVendor", 0, Get::P("ProductVendor")),
        col("ProductVersion", 0, Get::P("ProductVersion")),
    ]),
}];

pub fn register(sh: &mut Shell) {
    crate::add(sh, COMMANDS);
    register_views(VIEWS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_xml() {
        let e = Elem::parse("<?xml version=\"1.0\"?><a:R xmlns:a=\"u\" a:K='1 &amp; 2'><a:X>x &lt;<!-- no --><![CDATA[&]]></a:X><Y/></a:R>").unwrap();
        assert_eq!((&*e.name, e.attr("k"), e.kids.len()), ("R", Some("1 & 2"), 2));
        assert_eq!(e.kid("x").unwrap().inner(), "x <&");
        assert!(Elem::parse("<a><b></a>").is_none());
        assert_eq!(unescape(&escape("a<b>&\"c\"")), "a<b>&\"c\"");
        assert_eq!(tidy("<a b=\"&quot;\">&quot;x&lt;&quot;</a>"), "<a b=\"&quot;\">\"x&lt;\"</a>");
    }

    #[test]
    fn cuts_out_elements() {
        let x = "<c:O xmlns:c=\"n\"><c:In><c:T>1</c:T></c:In></c:O>";
        assert_eq!(outer(x, "In", "n").as_deref(), Some("<c:In xmlns:c=\"n\"><c:T>1</c:T></c:In>"));
        assert_eq!(outer("<O xmlns=\"n\"><In a=\"1\">x</In></O>", "In", "n").as_deref(), Some("<In xmlns=\"n\" a=\"1\">x</In>"));
        assert_eq!(outer(x, "None", "n"), None);
    }
}
