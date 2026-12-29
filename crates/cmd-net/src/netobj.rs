//! .NET style network classes: `WebClient`, `HttpClient`, `WebRequest`,
//! `TcpClient`, `UdpClient`, `TcpListener` and streams on sockets.

use crate::archive::MemStream;
use crate::cookies::Container;
use crate::http::*;
use crate::message::*;
use crate::sock::{connect, os_text, ConnectError, Ctl, Sock, Stream as Net, TlsOpts};
use crate::web::{login_of, web_proxy};
use rsh_core::dotnet::statics::ServicePoint;
use rsh_core::dotnet::{bytes, names, s, IpObj, Stream, UriObj};
use rsh_core::encoding::Enc;
use rsh_core::error::Exception;
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::rc::Rc;
use std::time::Duration;

macro_rules! any {
    () => {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    };
}

/// Property bag with fixed names, for objects that only carry settings.
type Bag = RefCell<Vec<(&'static str, Value)>>;
fn bag_get(b: &Bag, n: &str) -> Option<Value> {
    b.borrow().iter().find(|x| x.0.eq_ignore_ascii_case(n)).map(|x| x.1.clone())
}
fn bag_set(b: &Bag, n: &str, v: &Value) -> Option<R<()>> {
    b.borrow_mut().iter_mut().find(|x| x.0.eq_ignore_ascii_case(n)).map(|x| x.1 = v.clone())?;
    Some(Ok(()))
}
fn bag_names(b: &Bag) -> Vec<Rc<str>> {
    b.borrow().iter().map(|x| x.0.into()).collect()
}

fn span(ms: i64) -> Value {
    Value::Span(ms * 10_000)
}
fn span_of(v: &Value) -> Option<Duration> {
    let t = match v {
        Value::Span(t) => *t,
        v => v.as_i64()?,
    };
    (t > 0).then(|| Duration::from_micros(t as u64 / 10))
}

fn proxy_opts(sh: &mut Shell, c: &mut Client, px: &Value) -> R<()> {
    if px.is_null() {
        return Ok(());
    }
    let a = sh.get_member(px, "Address")?;
    c.opts.proxy = Proxy::Fixed(Rc::new(UriObj::new(&if a.is_null() { px.to_string_lossy() } else { a.to_string_lossy() })));
    let l = sh.get_member(px, "Credentials")?;
    c.opts.proxy_login = login_of(sh, &l);
    c.opts.proxy_default_login = sh.get_member(px, "UseDefaultCredentials")?.truthy();
    Ok(())
}

/// Whether a certificate callback accepts everything.
fn trusts(sh: &mut Shell, v: &Value) -> R<bool> {
    Ok(match v {
        Value::Null | Value::Empty => false,
        Value::Block(_) => {
            let r = sh.call_member(v, "Invoke", &[Value::Null, Value::Null, Value::Null, Value::Null])?;
            let l = if let Value::Array(_) = &r { r.to_vec() } else { vec![r] };
            l.last().is_some_and(|x| x.truthy())
        }
        v => v.truthy(),
    })
}

/// A URI argument, checked like the .NET classes do.
fn uri_arg(v: &Value, base: &Value) -> R<String> {
    let t = v.to_string_lossy();
    let u = UriObj::new(&t);
    if u.absolute {
        return Ok(t);
    }
    let b = base.to_string_lossy();
    if b.is_empty() {
        return Err(raise(Value::native(Exception::new("System.InvalidOperationException", "An invalid request URI was provided. Either the request URI must be an absolute URI or BaseAddress must be set."))));
    }
    Ok(UriObj::new(&b).join(&t).absolute_uri())
}

// ---- HttpClient -------------------------------------------------------------

struct Handler(Bag, &'static str);
impl Handler {
    fn new(ty: &'static str) -> Handler {
        Handler(
            RefCell::new(vec![
                ("AllowAutoRedirect", Value::Bool(true)),
                ("AutomaticDecompression", Value::str("None")),
                ("CookieContainer", Value::native(Container(Rc::default()))),
                ("UseCookies", Value::Bool(true)),
                ("Credentials", Value::Null),
                ("DefaultProxyCredentials", Value::Null),
                ("UseDefaultCredentials", Value::Bool(false)),
                ("Proxy", Value::Null),
                ("UseProxy", Value::Bool(true)),
                ("PreAuthenticate", Value::Bool(false)),
                ("MaxAutomaticRedirections", Value::Int(50)),
                ("ServerCertificateCustomValidationCallback", Value::Null),
                ("SslProtocols", Value::str("None")),
                ("ClientCertificates", Value::array(vec![])),
                ("ConnectTimeout", span(0)),
            ]),
            ty,
        )
    }
}
impl NativeObj for Handler {
    fn type_name(&self) -> Rc<str> {
        format!("System.Net.Http.{}", self.1).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Net.Http.HttpMessageHandler".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        bag_names(&self.0)
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        bag_get(&self.0, n)
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        bag_set(&self.0, n, v)
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("Dispose").then_some(Ok(Value::Empty))
    }
    any!();
}

fn protocols_of(v: &Value) -> u32 {
    v.as_i64().or_else(|| rsh_core::types::enum_def("System.Net.SecurityProtocolType")?.parse(&v.to_string_lossy())).unwrap_or(0) as u32
}

pub struct HttpClient {
    handler: Value,
    headers: Rc<RefCell<Headers>>,
    base: RefCell<Value>,
    timeout: RefCell<Value>,
    max: RefCell<Value>,
}
impl HttpClient {
    fn new(handler: Option<Value>) -> HttpClient {
        HttpClient {
            handler: handler.unwrap_or_else(|| Value::native(Handler::new("HttpClientHandler"))),
            headers: Rc::default(),
            base: RefCell::new(Value::Null),
            timeout: RefCell::new(span(100_000)),
            max: RefCell::new(Value::Long(i32::MAX as i64)),
        }
    }
    fn send(&self, sh: &mut Shell, method: &str, uri: &Value, own: &Headers, content: &Value) -> R<Value> {
        let mut q = Req::new(method, &uri_arg(uri, &self.base.borrow())?);
        // Values of one header go out on one line.
        let mut all: Headers = own.clone();
        all.extend(self.headers.borrow().iter().filter(|h| header(own, &h.0).is_none()).cloned());
        for (k, v) in all {
            let sep = if k.eq_ignore_ascii_case("User-Agent") { " " } else { ", " };
            match q.headers.iter_mut().find(|x| x.0.eq_ignore_ascii_case(&k)) {
                Some(x) => x.1 = format!("{}{sep}{v}", x.1),
                None => q.headers.push((k, v)),
            }
        }
        q.content = content.as_native::<ContentObj>().map(|c| c.to_content());
        if q.content.is_none() && matches!(method, "POST" | "PUT") {
            q.content = Some(Content { headers: vec![], body: Body::Bytes(Rc::default()) });
        }
        let mut c = Client::new(sh);
        let timeout = span_of(&self.timeout.borrow());
        c.opts.timeout = timeout;
        c.opts.decompress = false;
        if let Some(h) = self.handler.as_native::<Handler>() {
            let g = |n: &str| h.get(n).unwrap_or(Value::Null);
            c.opts.max_redirects = if g("AllowAutoRedirect").truthy() { g("MaxAutomaticRedirections").as_i64().unwrap_or(50) as usize } else { 0 };
            let d = g("AutomaticDecompression");
            c.opts.decompress = d.as_i64().map_or_else(|| !d.to_string_lossy().eq_ignore_ascii_case("None"), |i| i != 0);
            if g("UseCookies").truthy() {
                c.jar = g("CookieContainer").as_native::<Container>().map(|j| j.0.clone());
            }
            c.opts.login = login_of(sh, &g("Credentials"));
            c.opts.default_login = g("UseDefaultCredentials").truthy();
            if !g("UseProxy").truthy() {
                c.opts.proxy = Proxy::Off;
            } else {
                proxy_opts(sh, &mut c, &g("Proxy"))?;
            }
            c.opts.tls.insecure = trusts(sh, &g("ServerCertificateCustomValidationCallback"))?;
            c.opts.tls.protocols = protocols_of(&g("SslProtocols"));
        }
        let decompress = c.opts.decompress;
        let mut r = c.send(q).map_err(|f| flow(&f, timeout))?;
        let data = r.read_all().map_err(|f| flow(&f, timeout))?;
        Ok(RespObj::of(&r, Rc::new(data), decompress))
    }
}
fn ensure(sh: &mut Shell, r: Value) -> R<Value> {
    if let Some(x) = r.as_native::<RespObj>() {
        if !(200..300).contains(&x.status) {
            return match x.call(sh, &r, "EnsureSuccessStatusCode", &[]) {
                Some(e) => e,
                None => Ok(r),
            };
        }
    }
    Ok(r)
}
impl NativeObj for HttpClient {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Http.HttpClient".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["DefaultRequestHeaders", "DefaultRequestVersion", "DefaultVersionPolicy", "BaseAddress", "Timeout", "MaxResponseContentBufferSize"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["CancelPendingRequests", "DeleteAsync", "Dispose", "GetAsync", "GetByteArrayAsync", "GetStreamAsync", "GetStringAsync", "PatchAsync", "PostAsync", "PutAsync", "Send", "SendAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "defaultrequestheaders" => HeadersObj::value("HttpRequestHeaders", &self.headers),
            "defaultrequestversion" => Value::native(rsh_core::dotnet::VersionObj([1, 1, -1, -1])),
            "defaultversionpolicy" => Value::str("RequestVersionOrLower"),
            "baseaddress" => self.base.borrow().clone(),
            "timeout" => self.timeout.borrow().clone(),
            "maxresponsecontentbuffersize" => self.max.borrow().clone(),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "baseaddress" => *self.base.borrow_mut() = if v.is_null() { Value::Null } else { Value::native(UriObj::new(&v.to_string_lossy())) },
            "timeout" => {
                *self.timeout.borrow_mut() = match v {
                    Value::Span(_) => v.clone(),
                    Value::Str(t) => match rsh_core::types::parse_like(&Value::Span(0), t) {
                        Some(x) => x,
                        None => return Some(net_err("System.FormatException", format!("String '{t}' was not recognized as a valid TimeSpan."))),
                    },
                    v => Value::Span(v.as_i64().unwrap_or(0)),
                }
            }
            "maxresponsecontentbuffersize" => *self.max.borrow_mut() = v.clone(),
            "defaultrequestversion" | "defaultversionpolicy" => {}
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let none = Value::Null;
        let body = a.get(1).unwrap_or(&none);
        let simple = |sh: &mut Shell, m: &str, c: &Value| self.send(sh, m, &a[0], &vec![], c);
        if a.is_empty() && !matches!(l.as_str(), "dispose" | "cancelpendingrequests") {
            return None;
        }
        if l.ends_with("async") && l != "sendasync" {
            if let Err(e) = uri_arg(&a[0], &self.base.borrow()) {
                return Some(Err(e));
            }
        }
        Some(match l.as_str() {
            "dispose" | "cancelpendingrequests" => Ok(Value::Empty),
            "getasync" => Task::from(simple(sh, "GET", &none)),
            "deleteasync" => Task::from(simple(sh, "DELETE", &none)),
            "postasync" => Task::from(simple(sh, "POST", body)),
            "putasync" => Task::from(simple(sh, "PUT", body)),
            "patchasync" => Task::from(simple(sh, "PATCH", body)),
            "getstringasync" | "getbytearrayasync" | "getstreamasync" => {
                let r = simple(sh, "GET", &none).and_then(|r| ensure(sh, r)).and_then(|r| {
                    let c = sh.get_member(&r, "Content")?;
                    let t = sh.call_member(&c, match l.as_str() {
                        "getstringasync" => "ReadAsStringAsync",
                        "getbytearrayasync" => "ReadAsByteArrayAsync",
                        _ => "ReadAsStreamAsync",
                    }, &[])?;
                    sh.get_member(&t, "Result")
                });
                Task::from(r)
            }
            "sendasync" | "send" => {
                let q = a[0].as_native::<ReqObj>()?;
                let (m, u, h, c) = (q.method.borrow().clone(), q.uri.borrow().clone(), q.headers.borrow().clone(), q.content.borrow().clone());
                let r = self.send(sh, &m, &u, &h, &c);
                if l == "send" { r } else { Task::from(r) }
            }
            _ => return None,
        })
    }
    any!();
}

// ---- WebClient --------------------------------------------------------------

/// `WebHeaderCollection` and `NameValueCollection`
pub struct WebHeaders(pub Rc<RefCell<Headers>>, bool);
impl WebHeaders {
    fn value(l: &Rc<RefCell<Headers>>) -> Value {
        Value::native(WebHeaders(l.clone(), true))
    }
}
impl NativeObj for WebHeaders {
    fn type_name(&self) -> Rc<str> {
        if self.1 { "System.Net.WebHeaderCollection" } else { "System.Collections.Specialized.NameValueCollection" }.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Count", "Keys", "AllKeys"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Get", "GetValues", "Remove", "Set"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let h = self.0.borrow();
        Some(match n.to_ascii_lowercase().as_str() {
            "count" => Value::Int(h.len() as i32),
            "keys" | "allkeys" => Value::strings(h.iter().map(|x| x.0.clone())),
            _ => return None,
        })
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let h = self.0.borrow();
        if i.is_number() {
            return Some(h.get(i.as_i64()? as usize).map_or(Value::Null, |x| Value::str(&x.1)));
        }
        let k = header_key(i);
        let v: Vec<&str> = h.iter().filter(|x| x.0.eq_ignore_ascii_case(&k)).map(|x| x.1.as_str()).collect();
        Some(if v.is_empty() { Value::Null } else { Value::string(v.join(",")) })
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        let k = header_key(i);
        let mut h = self.0.borrow_mut();
        h.retain(|x| !x.0.eq_ignore_ascii_case(&k));
        h.push((k, v.to_string_lossy()));
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("add", 2) => {
                self.0.borrow_mut().push((header_key(&a[0]), a[1].to_string_lossy()));
                Value::Empty
            }
            ("add", 1) => {
                let t = s(a, 0);
                let Some((k, v)) = t.split_once(':') else { return Some(net_err("System.ArgumentException", "Specified value does not have a ':' separator. (Parameter 'header')")) };
                self.0.borrow_mut().push((k.trim().into(), v.trim().into()));
                Value::Empty
            }
            ("set", 2) => return self.set_index(&a[0], &a[1]).map(|r| r.map(|_| Value::Empty)),
            ("get", 1) => return self.index(&a[0]).map(Ok),
            ("getvalues", 1) => {
                let k = header_key(&a[0]);
                Value::strings(self.0.borrow().iter().filter(|x| x.0.eq_ignore_ascii_case(&k)).map(|x| x.1.clone()))
            }
            ("remove", 1) => {
                let k = header_key(&a[0]);
                self.0.borrow_mut().retain(|x| !x.0.eq_ignore_ascii_case(&k));
                Value::Empty
            }
            ("clear", 0) => {
                self.0.borrow_mut().clear();
                Value::Empty
            }
            _ => return None,
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.borrow().iter().map(|x| Value::str(&x.0)).collect())
    }
    fn to_str(&self) -> String {
        if !self.1 {
            return self.type_name().to_string();
        }
        self.0.borrow().iter().map(|h| format!("{}: {}\r\n", h.0, h.1)).collect::<String>() + "\r\n"
    }
    any!();
}
/// `[HttpRequestHeader]::UserAgent` and `'User-Agent'` name the same header.
fn header_key(v: &Value) -> String {
    let t = v.to_string_lossy();
    if t.contains('-') || !matches!(v, Value::Enum(..)) {
        return t;
    }
    if t == "Te" || t == "ETag" {
        return t;
    }
    let mut o = String::new();
    for (i, c) in t.chars().enumerate() {
        if i > 0 && c.is_uppercase() {
            o.push('-');
        }
        o.push(c);
    }
    o.replace("Content-Md5", "Content-MD5").replace("Www-", "WWW-")
}

pub struct WebClient {
    set: Bag,
    headers: Rc<RefCell<Headers>>,
    response: RefCell<Value>,
}
impl WebClient {
    fn new() -> WebClient {
        WebClient {
            set: RefCell::new(vec![
                ("Encoding", encoding_value(Enc::Utf8)),
                ("BaseAddress", Value::str("")),
                ("Credentials", Value::Null),
                ("UseDefaultCredentials", Value::Bool(false)),
                ("Proxy", Value::Null),
                ("QueryString", Value::native(WebHeaders(Rc::default(), false))),
                ("CachePolicy", Value::Null),
            ]),
            headers: Rc::default(),
            response: RefCell::new(Value::Null),
        }
    }
    /// Sends a request and hands the open response to `f`.
    fn open(&self, sh: &mut Shell, method: &str, uri: &Value, content: Option<Content>) -> R<Resp> {
        let g = |n: &str| bag_get(&self.set, n).unwrap_or(Value::Null);
        let mut url = uri_arg(uri, &g("BaseAddress"))?;
        if let Some(h) = g("QueryString").as_native::<WebHeaders>() {
            let q: Vec<String> = h.0.borrow().iter().map(|(k, v)| format!("{k}={}", form(v))).collect();
            if !q.is_empty() {
                url += if url.contains('?') { "&" } else { "?" };
                url += &q.join("&");
            }
        }
        let mut q = Req::new(method, &url);
        q.headers = self.headers.borrow().iter().filter(|h| !is_content_header(&h.0)).cloned().collect();
        q.headers.push(("Connection".into(), "Keep-Alive".into()));
        q.content = content.map(|mut c| {
            for h in self.headers.borrow().iter().filter(|h| is_content_header(&h.0)) {
                c.headers.retain(|x| !x.0.eq_ignore_ascii_case(&h.0));
                c.headers.push(h.clone());
            }
            c
        });
        // These belong to one request only.
        self.headers.borrow_mut().retain(|h| !["Accept", "Connection", "Content-Type", "Expect", "Referer", "User-Agent", "Host"].iter().any(|x| x.eq_ignore_ascii_case(&h.0)));
        let mut c = legacy_client(sh)?;
        c.opts.login = login_of(sh, &g("Credentials"));
        c.opts.default_login = g("UseDefaultCredentials").truthy();
        proxy_opts(sh, &mut c, &g("Proxy"))?;
        c.opts.timeout = Some(Duration::from_secs(100));
        let r = c.send(q).map_err(|f| web_failure(&f))?;
        *self.response.borrow_mut() = WebHeaders::value(&Rc::new(RefCell::new(r.headers.clone())));
        if !r.ok() {
            return Err(web_status(r));
        }
        Ok(r)
    }
    fn text(&self, r: &Resp, b: &[u8]) -> String {
        let cs = r.header("Content-Type").and_then(|t| t.split(';').skip(1).find_map(|p| p.trim().split_once('=').filter(|x| x.0.eq_ignore_ascii_case("charset")).and_then(|x| charset(x.1))));
        let e = cs.or_else(|| bag_get(&self.set, "Encoding").as_ref().and_then(Enc::from_value)).unwrap_or(Enc::Utf8);
        let skip = if b.starts_with(e.bom()) { e.bom().len() } else { 0 };
        e.decode(&b[skip..])
    }
}
/// Form encoding with lower-case digits, as `WebClient` does it.
fn form(t: &str) -> String {
    let mut o = String::new();
    for b in t.bytes() {
        match b {
            b' ' => o.push('+'),
            b if b.is_ascii_alphanumeric() || b"-_.!*()".contains(&b) => o.push(b as char),
            b => o += &format!("%{b:02x}"),
        }
    }
    o
}
/// Client with the settings of `ServicePointManager`.
fn legacy_client(sh: &mut Shell) -> R<Client> {
    let mut c = Client::new(sh);
    c.opts.decompress = false;
    let sp = sh.ext.get::<ServicePoint>("net.servicepoint");
    let (p, cb) = (sp.0.borrow().get("securityprotocol").cloned(), sp.0.borrow().get("servercertificatevalidationcallback").cloned());
    c.opts.tls.protocols = p.map_or(0, |p| protocols_of(&p));
    if let Some(cb) = cb {
        c.opts.tls.insecure = trusts(sh, &cb)?;
    }
    Ok(c)
}
fn web_failure(f: &Fail) -> Flow {
    if f.kind == Kind::Interrupt {
        return Flow::Interrupt;
    }
    let msg = if f.kind == Kind::Timeout { "The request was aborted: The operation has timed out." } else { &f.msg };
    let mut e = Exception::new("System.Net.WebException", msg);
    if f.kind != Kind::Timeout {
        e.inner = Some(exception(f, None));
    }
    let st = match f.kind {
        Kind::Resolve => "NameResolutionFailure",
        Kind::Timeout | Kind::ReadTimeout => "Timeout",
        _ => "UnknownError",
    };
    e.props.push(("Status".into(), enum_value("System.Net.WebExceptionStatus", st)));
    e.props.push(("Response".into(), Value::Null));
    raise(Value::native(e))
}
fn web_status(mut r: Resp) -> Flow {
    let mut e = Exception::new("System.Net.WebException", &format!("The remote server returned an error: ({}) {}.", r.status, r.reason));
    e.props.push(("Status".into(), enum_value("System.Net.WebExceptionStatus", "ProtocolError")));
    let data = r.read_all().unwrap_or_default();
    e.props.push(("Response".into(), Value::native(WebResp::new(&r, data))));
    raise(Value::native(e))
}
impl NativeObj for WebClient {
    fn type_name(&self) -> Rc<str> {
        "System.Net.WebClient".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = bag_names(&self.set);
        v.extend(names(&["Headers", "ResponseHeaders", "IsBusy"]));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &[
            "Dispose", "DownloadData", "DownloadDataTaskAsync", "DownloadFile", "DownloadFileAsync", "DownloadFileTaskAsync", "DownloadString", "DownloadStringTaskAsync", "OpenRead", "OpenReadTaskAsync", "UploadData", "UploadFile",
            "UploadString", "UploadStringTaskAsync", "UploadValues",
        ]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "headers" => WebHeaders::value(&self.headers),
            "responseheaders" => self.response.borrow().clone(),
            "isbusy" => Value::Bool(false),
            _ => return bag_get(&self.set, n),
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("Headers") {
            if let Some(h) = v.as_native::<WebHeaders>() {
                let l = h.0.borrow().clone();
                *self.headers.borrow_mut() = l;
            }
            return Some(Ok(()));
        }
        bag_set(&self.set, n, v)
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        if let Some(b) = l.strip_suffix("taskasync") {
            return self.call(sh, me, b, a).map(Task::from);
        }
        if l == "downloadfileasync" {
            return self.call(sh, me, "downloadfile", a);
        }
        if a.is_empty() {
            return (l == "dispose").then_some(Ok(Value::Empty));
        }
        // Uploads take an optional method before the data.
        let (m, data) = if a.len() > 2 { (a[1].to_string_lossy().to_uppercase(), a[2].clone()) } else { ("POST".into(), a.get(1).cloned().unwrap_or(Value::Null)) };
        let post = |ct: Option<&str>, b: Vec<u8>| Some(Content { headers: ct.map(|c| ("Content-Type".to_string(), c.to_string())).into_iter().collect(), body: Body::Bytes(Rc::new(b)) });
        let done = |r: &mut Resp| r.read_all().map_err(|f| web_failure(&f));
        Some((|| {
            Ok(match l.as_str() {
                "downloadstring" => {
                    let mut r = self.open(sh, "GET", &a[0], None)?;
                    let b = done(&mut r)?;
                    Value::string(self.text(&r, &b))
                }
                "downloaddata" => {
                    let mut r = self.open(sh, "GET", &a[0], None)?;
                    Value::bytes(&done(&mut r)?)
                }
                "openread" => {
                    let mut r = self.open(sh, "GET", &a[0], None)?;
                    Value::native(Stream::memory(done(&mut r)?))
                }
                "downloadfile" => {
                    let p = sh.resolve_fs_path(&s(a, 1));
                    let mut r = self.open(sh, "GET", &a[0], None)?;
                    let mut f = rsh_core::error::io(std::fs::File::create(&p), &p)?;
                    let mut b = vec![0u8; 1 << 16];
                    loop {
                        match r.body.read(&mut b) {
                            Ok(0) => break,
                            Ok(k) => rsh_core::error::io(f.write_all(&b[..k]), &p)?,
                            Err(e) => {
                                let kind = if crate::sock::halt_of(&e) == Some(crate::sock::Halt::Interrupt) { Kind::Interrupt } else { Kind::Io };
                                return Err(web_failure(&Fail { kind, msg: os_text(&e), inner: String::new() }));
                            }
                        }
                    }
                    Value::Empty
                }
                "uploadstring" => {
                    let e = bag_get(&self.set, "Encoding").as_ref().and_then(Enc::from_value).unwrap_or(Enc::Utf8);
                    let mut r = self.open(sh, &m, &a[0], post(None, e.encode(&data.to_string_lossy())))?;
                    let b = done(&mut r)?;
                    Value::string(self.text(&r, &b))
                }
                "uploaddata" => {
                    let b = bytes(sh, &data)?;
                    let mut r = self.open(sh, &m, &a[0], post(None, b))?;
                    Value::bytes(&done(&mut r)?)
                }
                "uploadvalues" => {
                    let mut o = vec![];
                    if let Some(h) = data.as_native::<WebHeaders>() {
                        o.extend(h.0.borrow().iter().map(|(k, v)| format!("{}={}", form(k), form(v))));
                    } else if let Value::Hash(h) = &data {
                        o.extend(h.entries().iter().map(|(k, v)| format!("{}={}", form(&k.to_str()), form(&v.to_str()))));
                    }
                    let mut r = self.open(sh, &m, &a[0], post(Some("application/x-www-form-urlencoded"), o.join("&").into_bytes()))?;
                    Value::bytes(&done(&mut r)?)
                }
                "uploadfile" => {
                    let p = sh.resolve_fs_path(&data.to_string_lossy());
                    let d = rsh_core::error::io(std::fs::read(&p), &p)?;
                    let b = format!("---------------------{:x}", rsh_core::datetime::DateTime::now().ticks);
                    let name = std::path::Path::new(&p).file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let mut o = format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
                    o.extend(d);
                    o.extend(format!("\r\n--{b}--\r\n").into_bytes());
                    let mut r = self.open(sh, &m, &a[0], post(Some(&format!("multipart/form-data; boundary={b}")), o))?;
                    Value::bytes(&done(&mut r)?)
                }
                _ => return Err(Flow::Break(None)),
            })
        })())
        .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
    }
    any!();
}

// ---- WebRequest -------------------------------------------------------------

struct WebReq {
    uri: Value,
    set: Bag,
    headers: Rc<RefCell<Headers>>,
    body: Value,
}
impl WebReq {
    fn new(u: &str) -> WebReq {
        WebReq {
            uri: Value::native(UriObj::new(u)),
            set: RefCell::new(vec![
                ("Method", Value::str("GET")),
                ("Timeout", Value::Int(100_000)),
                ("ReadWriteTimeout", Value::Int(300_000)),
                ("AllowAutoRedirect", Value::Bool(true)),
                ("MaximumAutomaticRedirections", Value::Int(50)),
                ("Credentials", Value::Null),
                ("UseDefaultCredentials", Value::Bool(false)),
                ("PreAuthenticate", Value::Bool(false)),
                ("Proxy", Value::Null),
                ("CookieContainer", Value::Null),
                ("KeepAlive", Value::Bool(true)),
                ("AutomaticDecompression", Value::str("None")),
                ("ServerCertificateValidationCallback", Value::Null),
                ("ContentLength", Value::Long(-1)),
            ]),
            headers: Rc::default(),
            body: Value::native(Stream::memory(vec![])),
        }
    }
    const NAMED: [(&'static str, &'static str); 6] = [("UserAgent", "User-Agent"), ("ContentType", "Content-Type"), ("Accept", "Accept"), ("Referer", "Referer"), ("Host", "Host"), ("Expect", "Expect")];
    fn send(&self, sh: &mut Shell) -> R<Value> {
        let g = |n: &str| bag_get(&self.set, n).unwrap_or(Value::Null);
        let method = g("Method").to_string_lossy().to_uppercase();
        let mut q = Req::new(&method, &self.uri.to_string_lossy());
        let (ch, h): (Headers, Headers) = self.headers.borrow().iter().cloned().partition(|h| is_content_header(&h.0));
        q.headers = h;
        if g("KeepAlive").truthy() {
            q.headers.push(("Connection".into(), "Keep-Alive".into()));
        }
        if !matches!(method.as_str(), "GET" | "HEAD") {
            sh.call_member(&self.body, "Seek", &[Value::Long(0), Value::str("Begin")])?;
            let b = self.body.as_native::<Stream>().map(|b| b.read_all().unwrap_or_default()).unwrap_or_default();
            q.content = Some(Content { headers: ch, body: Body::Bytes(Rc::new(b)) });
        }
        let mut c = legacy_client(sh)?;
        c.opts.timeout = g("Timeout").as_i64().filter(|t| *t > 0).map(|t| Duration::from_millis(t as u64));
        c.opts.max_redirects = if g("AllowAutoRedirect").truthy() { g("MaximumAutomaticRedirections").as_i64().unwrap_or(50) as usize } else { 0 };
        c.opts.login = login_of(sh, &g("Credentials"));
        c.opts.default_login = g("UseDefaultCredentials").truthy();
        c.jar = g("CookieContainer").as_native::<Container>().map(|j| j.0.clone());
        let d = g("AutomaticDecompression").to_string_lossy();
        c.opts.decompress = !d.eq_ignore_ascii_case("None") && d != "0";
        proxy_opts(sh, &mut c, &g("Proxy"))?;
        if trusts(sh, &g("ServerCertificateValidationCallback"))? {
            c.opts.tls.insecure = true;
        }
        let mut r = c.send(q).map_err(|f| web_failure(&f))?;
        if r.status >= 400 {
            return Err(web_status(r));
        }
        let b = r.read_all().map_err(|f| web_failure(&f))?;
        Ok(Value::native(WebResp::new(&r, b)))
    }
}
impl NativeObj for WebReq {
    fn type_name(&self) -> Rc<str> {
        "System.Net.HttpWebRequest".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Net.WebRequest".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = bag_names(&self.set);
        v.extend(names(&["RequestUri", "Address", "Headers"]));
        v.extend(Self::NAMED.iter().map(|x| Rc::from(x.0)));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Abort", "GetRequestStream", "GetResponse", "GetResponseAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        if let Some(x) = Self::NAMED.iter().find(|x| x.0.eq_ignore_ascii_case(n)) {
            return Some(Value::opt_str(header(&self.headers.borrow(), x.1).map(String::from)));
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "requesturi" | "address" => self.uri.clone(),
            "headers" => WebHeaders::value(&self.headers),
            _ => return bag_get(&self.set, n),
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if let Some(x) = Self::NAMED.iter().find(|x| x.0.eq_ignore_ascii_case(n)) {
            return WebHeaders(self.headers.clone(), true).set_index(&Value::str(x.1), v);
        }
        if n.eq_ignore_ascii_case("Headers") {
            if let Some(h) = v.as_native::<WebHeaders>() {
                let l = h.0.borrow().clone();
                *self.headers.borrow_mut() = l;
            }
            return Some(Ok(()));
        }
        bag_set(&self.set, n, v)
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "getresponse" => self.send(sh),
            "getresponseasync" => Task::from(self.send(sh)),
            "getrequeststream" => Ok(self.body.clone()),
            "abort" => Ok(Value::Empty),
            _ => return None,
        })
    }
    any!();
}

pub struct WebResp {
    status: u16,
    reason: String,
    headers: Rc<RefCell<Headers>>,
    uri: String,
    method: String,
    len: i64,
    stream: Value,
}
impl WebResp {
    fn new(r: &Resp, data: Vec<u8>) -> WebResp {
        WebResp { status: r.status, reason: r.reason.clone(), headers: Rc::new(RefCell::new(r.headers.clone())), uri: r.url.absolute_uri(), method: r.req.method.clone(), len: r.length.map_or(-1, |l| l as i64), stream: Value::native(Stream::memory(data)) }
    }
}
impl NativeObj for WebResp {
    fn type_name(&self) -> Rc<str> {
        "System.Net.HttpWebResponse".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Net.WebResponse".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["IsMutuallyAuthenticated", "Cookies", "Headers", "SupportsHeaders", "ContentLength", "ContentEncoding", "ContentType", "CharacterSet", "Server", "LastModified", "StatusCode", "StatusDescription", "ProtocolVersion", "ResponseUri", "Method", "IsFromCache"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "GetResponseHeader", "GetResponseStream"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let h = |k: &str| header(&self.headers.borrow(), k).map(String::from);
        Some(match n.to_ascii_lowercase().as_str() {
            "statuscode" => status_value(self.status),
            "statusdescription" => Value::str(&self.reason),
            "headers" => WebHeaders::value(&self.headers),
            "contentlength" => Value::Long(self.len),
            "contenttype" => Value::string(h("Content-Type").unwrap_or_default()),
            "contentencoding" => Value::string(h("Content-Encoding").unwrap_or_default()),
            "server" => Value::string(h("Server").unwrap_or_default()),
            "characterset" => Value::opt_str(h("Content-Type").and_then(|t| t.split(';').skip(1).find_map(|p| p.trim().strip_prefix("charset=").map(String::from)))),
            "lastmodified" => h("Last-Modified").and_then(|d| crate::cookies::http_date(&d)).map_or(Value::Date(rsh_core::datetime::DateTime::now()), |d| Value::Date(d.to_local())),
            "protocolversion" => Value::native(rsh_core::dotnet::VersionObj([1, 1, -1, -1])),
            "responseuri" => Value::native(UriObj::new(&self.uri)),
            "method" => Value::str(&self.method),
            "supportsheaders" => Value::Bool(true),
            "isfromcache" | "ismutuallyauthenticated" => Value::Bool(false),
            "cookies" => Value::array(vec![]),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "getresponsestream" => self.stream.clone(),
            "getresponseheader" => Value::string(header(&self.headers.borrow(), &s(a, 0)).unwrap_or("").to_string()),
            "close" | "dispose" => Value::Empty,
            _ => return None,
        }))
    }
    any!();
}

// ---- sockets ----------------------------------------------------------------

type Shared = Rc<RefCell<Option<Net>>>;

fn socket_error(e: &std::io::Error) -> Flow {
    if crate::sock::halt_of(e) == Some(crate::sock::Halt::Interrupt) {
        return Flow::Interrupt;
    }
    let mut x = Exception::new("System.Net.Sockets.SocketException", &os_text(e));
    x.props.push(("ErrorCode".into(), Value::Int(e.raw_os_error().unwrap_or(0))));
    x.props.push(("NativeErrorCode".into(), Value::Int(e.raw_os_error().unwrap_or(0))));
    raise(Value::native(x))
}

/// `NetworkStream` and `SslStream`
pub struct NetStream {
    s: Shared,
    ctl: Rc<Ctl>,
    ssl: bool,
    insecure: bool,
    remote: RefCell<Value>,
}
impl NetStream {
    fn read(&self, b: &mut [u8]) -> R<usize> {
        match &mut *self.s.borrow_mut() {
            Some(s) => s.read(b).map_err(|e| self.failed(&e, "read data from")),
            None => net_err("System.ObjectDisposedException", "Cannot access a disposed object.\r\nObject name: 'System.Net.Sockets.NetworkStream'."),
        }
    }
    fn write(&self, b: &[u8]) -> R<()> {
        match &mut *self.s.borrow_mut() {
            Some(s) => s.write_all(b).and_then(|_| s.flush()).map_err(|e| self.failed(&e, "write data to")),
            None => net_err("System.ObjectDisposedException", "Cannot access a disposed object.\r\nObject name: 'System.Net.Sockets.NetworkStream'."),
        }
    }
    fn failed(&self, e: &std::io::Error, what: &str) -> Flow {
        if crate::sock::halt_of(e) == Some(crate::sock::Halt::Interrupt) {
            return Flow::Interrupt;
        }
        raise(Value::native(Exception::new("System.IO.IOException", &format!("Unable to {what} the transport connection: {}.", os_text(e).trim_end_matches('.')))))
    }
    fn available(&self) -> i32 {
        let mut b = vec![0u8; 1 << 16];
        match &mut *self.s.borrow_mut() {
            Some(s) => s.socket().peek(&mut b).unwrap_or(0) as i32,
            None => 0,
        }
    }
}
impl NativeObj for NetStream {
    fn type_name(&self) -> Rc<str> {
        if self.ssl { "System.Net.Security.SslStream" } else { "System.Net.Sockets.NetworkStream" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.Stream".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(if self.ssl { &["IsAuthenticated", "IsEncrypted", "RemoteCertificate", "CanRead", "CanWrite", "CanSeek", "CanTimeout", "ReadTimeout", "WriteTimeout"] } else { &["DataAvailable", "CanRead", "CanWrite", "CanSeek", "CanTimeout", "ReadTimeout", "WriteTimeout"] })
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AuthenticateAsClient", "Close", "CopyTo", "Dispose", "Flush", "Read", "ReadByte", "Write", "WriteByte"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let open = self.s.borrow().is_some();
        Some(match n.to_ascii_lowercase().as_str() {
            "dataavailable" => Value::Bool(self.available() > 0),
            "canread" | "canwrite" => Value::Bool(open),
            "canseek" => Value::Bool(false),
            "cantimeout" => Value::Bool(true),
            "readtimeout" | "writetimeout" => Value::Int(self.ctl.per_read.get().map_or(-1, |d| d.as_millis() as i32)),
            "isauthenticated" | "isencrypted" if self.ssl => {
                #[cfg(windows)]
                let t = matches!(&*self.s.borrow(), Some(Net::Tls(_)));
                #[cfg(not(windows))]
                let t = false;
                Value::Bool(t)
            }
            "remotecertificate" if self.ssl => self.remote.borrow().clone(),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "readtimeout" | "writetimeout" => self.ctl.per_read.set(v.as_i64().filter(|t| *t > 0).map(|t| Duration::from_millis(t as u64))),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("read", 1 | 3) => {
                    let Value::Array(arr) = &a[0] else { return net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'buffer')") };
                    let size = arr.items.borrow().len();
                    let off = a.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as usize;
                    let len = a.get(2).and_then(|v| v.as_i64()).unwrap_or(size as i64) as usize;
                    if off.saturating_add(len) > size {
                        return net_err("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'count')");
                    }
                    let mut b = vec![0u8; len];
                    let k = self.read(&mut b)?;
                    for (i, x) in b[..k].iter().enumerate() {
                        arr.items.borrow_mut()[off + i] = Value::Byte(*x);
                    }
                    Value::Int(k as i32)
                }
                ("readbyte", 0) => {
                    let mut b = [0u8];
                    if self.read(&mut b)? == 0 { Value::Int(-1) } else { Value::Int(b[0] as i32) }
                }
                ("write", 1 | 3) => {
                    let b = bytes(sh, &a[0])?;
                    let off = (a.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as usize).min(b.len());
                    let len = (a.get(2).and_then(|v| v.as_i64()).map_or(b.len() - off, |n| n as usize)).min(b.len() - off);
                    self.write(&b[off..off + len])?;
                    Value::Empty
                }
                ("writebyte", 1) => {
                    self.write(&[a[0].as_i64().unwrap_or(0) as u8])?;
                    Value::Empty
                }
                ("copyto", 1 | 2) => {
                    let mut b = vec![0u8; 1 << 16];
                    loop {
                        let k = self.read(&mut b)?;
                        if k == 0 {
                            break Value::Empty;
                        }
                        match a[0].as_native::<Stream>() {
                            Some(o) => rsh_core::error::io(o.write_bytes(&b[..k]), "stream")?,
                            None => drop(sh.call_member(&a[0], "Write", &[Value::bytes(&b[..k])])?),
                        }
                    }
                }
                ("flush", 0) => Value::Empty,
                ("close" | "dispose", 0) => {
                    self.s.borrow_mut().take();
                    Value::Empty
                }
                ("authenticateasclient", 1..=4) if self.ssl => {
                    let o = TlsOpts { insecure: self.insecure, protocols: a.get(2).map_or(0, protocols_of), ..Default::default() };
                    let Some(p) = self.s.borrow_mut().take() else { return net_err("System.InvalidOperationException", "The stream is closed.") };
                    match p.tls(&s(a, 0), &o) {
                        Ok(t) => {
                            #[cfg(windows)]
                            if let Net::Tls(t) = &t {
                                *self.remote.borrow_mut() = t.peer_certificate().map_or(Value::Null, crate::cert::Cert::value);
                            }
                            *self.s.borrow_mut() = Some(t);
                            Value::Empty
                        }
                        Err(e) => return net_err("System.Security.Authentication.AuthenticationException", os_text(&e)),
                    }
                }
                _ => return Err(Flow::Break(None)),
            })
        })())
        .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
    }
    any!();
}

struct TcpClient {
    s: Shared,
    ctl: Rc<Ctl>,
    set: Bag,
}
impl TcpClient {
    fn new(sh: &Shell, s: Option<Net>) -> TcpClient {
        TcpClient {
            s: Rc::new(RefCell::new(s)),
            ctl: Rc::new(Ctl::of(sh)),
            set: RefCell::new(vec![("ReceiveTimeout", Value::Int(0)), ("SendTimeout", Value::Int(0)), ("ReceiveBufferSize", Value::Int(65536)), ("SendBufferSize", Value::Int(65536)), ("NoDelay", Value::Bool(false)), ("ExclusiveAddressUse", Value::Bool(false)), ("LingerState", Value::Null)]),
        }
    }
    fn connect(&self, host: &str, port: i64, limit: Option<Duration>) -> R<()> {
        if !(0..65536).contains(&port) {
            return net_err("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'port')");
        }
        let c = Ctl { cancel: self.ctl.cancel.clone(), ..Default::default() };
        c.deadline.set(limit.map(|l| std::time::Instant::now() + l));
        match connect(host, port as u16, &c) {
            Ok(t) => {
                let k = Sock::new(t, self.ctl.clone()).map_err(|e| socket_error(&e))?;
                *self.s.borrow_mut() = Some(Net::Plain(k));
                Ok(())
            }
            Err(ConnectError::Resolve(e) | ConnectError::Connect(e)) => Err(socket_error(&e)),
        }
    }
}
fn host_text(v: &Value) -> String {
    v.as_native::<IpObj>().map_or_else(|| v.to_string_lossy(), |i| i.0.to_string())
}
fn end_point(a: std::net::SocketAddr) -> Value {
    obj("System.Net.IPEndPoint", [("AddressFamily", enum_value("System.Net.Sockets.AddressFamily", if a.is_ipv6() { "InterNetworkV6" } else { "InterNetwork" })), ("Address", Value::native(IpObj(a.ip()))), ("Port", Value::Int(a.port() as i32)), ("ToString", Value::string(a.to_string()))])
}
impl NativeObj for TcpClient {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Sockets.TcpClient".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = names(&["Client", "Available", "Connected"]);
        v.extend(bag_names(&self.set));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["BeginConnect", "Close", "Connect", "ConnectAsync", "Dispose", "EndConnect", "GetStream"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "connected" => Value::Bool(self.s.borrow().is_some()),
            "available" => Value::Int(NetStream { s: self.s.clone(), ctl: self.ctl.clone(), ssl: false, insecure: false, remote: RefCell::default() }.available()),
            "client" => {
                let mut b = self.s.borrow_mut();
                let Some(k) = b.as_mut() else { return Some(obj("System.Net.Sockets.Socket", [("Connected", Value::Bool(false))])) };
                let t = k.socket();
                let ep = |a: std::io::Result<std::net::SocketAddr>| a.map_or(Value::Null, end_point);
                obj("System.Net.Sockets.Socket", [("Connected", Value::Bool(true)), ("LocalEndPoint", ep(t.local_addr())), ("RemoteEndPoint", ep(t.peer_addr())), ("ProtocolType", Value::str("Tcp")), ("SocketType", Value::str("Stream")), ("Ttl", Value::Int(t.ttl().unwrap_or(128) as i32))])
            }
            _ => return bag_get(&self.set, n),
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("ReceiveTimeout") {
            self.ctl.per_read.set(v.as_i64().filter(|t| *t > 0).map(|t| Duration::from_millis(t as u64)));
        }
        bag_set(&self.set, n, v)
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("connect", 2) => self.connect(&host_text(&a[0]), a[1].as_i64().unwrap_or(-1), None).map(|_| Value::Empty),
            // Runs when the caller waits, so that a limit on the wait holds.
            ("connectasync", 2 | 3) => Ok(Value::native(Connecting { c: TcpClient { s: self.s.clone(), ctl: self.ctl.clone(), set: RefCell::default() }, host: host_text(&a[0]), port: a[1].as_i64().unwrap_or(-1), state: RefCell::new(None) })),
            ("beginconnect", 2..=4) => Ok(Value::native(Connecting { c: TcpClient { s: self.s.clone(), ctl: self.ctl.clone(), set: RefCell::default() }, host: host_text(&a[0]), port: a[1].as_i64().unwrap_or(-1), state: RefCell::new(None) })),
            ("endconnect", 1) => match a[0].as_native::<Connecting>() {
                Some(c) => c.finish(None).map(|_| Value::Empty),
                None => return None,
            },
            ("getstream", 0) if self.s.borrow().is_some() => Ok(Value::native(NetStream { s: self.s.clone(), ctl: self.ctl.clone(), ssl: false, insecure: false, remote: RefCell::default() })),
            ("getstream", 0) => net_err("System.InvalidOperationException", "The operation is not allowed on non-connected sockets."),
            ("close" | "dispose", 0) => {
                self.s.borrow_mut().take();
                Ok(Value::Empty)
            }
            _ => return None,
        })
    }
    any!();
}

/// Result of `ConnectAsync`/`BeginConnect`: also its own wait handle.
struct Connecting {
    c: TcpClient,
    host: String,
    port: i64,
    state: RefCell<Option<Result<(), Value>>>,
}
impl Connecting {
    /// `false` when the limit passed before an answer came.
    fn attempt(&self, limit: Option<Duration>) -> R<bool> {
        if self.state.borrow().is_some() {
            return Ok(true);
        }
        match self.c.connect(&self.host, self.port, limit) {
            Ok(()) => *self.state.borrow_mut() = Some(Ok(())),
            Err(Flow::Throw(e)) => {
                let timeout = e.exception.as_native::<Exception>().is_some_and(|x| &**x.message.borrow() == "The operation has timed out.");
                if timeout {
                    return Ok(false);
                }
                *self.state.borrow_mut() = Some(Err(e.exception.clone()));
            }
            Err(e) => return Err(e),
        }
        Ok(true)
    }
    fn finish(&self, limit: Option<Duration>) -> R<bool> {
        let done = self.attempt(limit)?;
        match &*self.state.borrow() {
            Some(Err(e)) => Err(raise(e.clone())),
            _ => Ok(done),
        }
    }
}
impl NativeObj for Connecting {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.Tasks.Task".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Status", "IsCompleted", "IsCanceled", "IsFaulted", "IsCompletedSuccessfully", "AsyncWaitHandle", "Exception"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetAwaiter", "GetResult", "Wait", "WaitOne"]
    }
    fn get(&self, _: &str) -> Option<Value> {
        None
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let ms = a.first().and_then(|v| if let Value::Span(t) = v { Some(*t / 10_000) } else { v.as_i64() }).filter(|t| *t >= 0).map(|t| Duration::from_millis(t as u64));
        let l = n.to_ascii_lowercase();
        // Looking at the state gives the connection a moment to finish.
        let peek = || self.attempt(Some(Duration::from_millis(50)));
        Some(match l.as_str() {
            "wait" => match self.attempt(ms) {
                Ok(d) => match &*self.state.borrow() {
                    Some(Err(e)) => Err(raise(Task::aggregate(e))),
                    _ => Ok(Value::Bool(d)),
                },
                Err(e) => Err(e),
            },
            "waitone" => self.attempt(ms).map(Value::Bool),
            "getawaiter" | "get_asyncwaithandle" => Ok(me.clone()),
            "getresult" => self.finish(None).map(|_| Value::Null),
            "get_iscompleted" => peek().map(Value::Bool),
            "get_iscompletedsuccessfully" => peek().map(|_| Value::Bool(matches!(&*self.state.borrow(), Some(Ok(()))))),
            "get_isfaulted" => peek().map(|_| Value::Bool(matches!(&*self.state.borrow(), Some(Err(_))))),
            "get_iscanceled" => Ok(Value::Bool(false)),
            "get_exception" => peek().map(|_| if let Some(Err(e)) = &*self.state.borrow() { Task::aggregate(e) } else { Value::Null }),
            "get_status" => peek().map(|_| Value::str(match &*self.state.borrow() {
                Some(Ok(())) => "RanToCompletion",
                Some(Err(_)) => "Faulted",
                None => "WaitingForActivation",
            })),
            _ => return None,
        })
    }
    any!();
}

struct Listener {
    addr: std::net::SocketAddr,
    l: RefCell<Option<TcpListener>>,
}
impl NativeObj for Listener {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Sockets.TcpListener".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Server", "LocalEndpoint", "ExclusiveAddressUse"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AcceptTcpClient", "Pending", "Start", "Stop"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "localendpoint" => end_point(self.l.borrow().as_ref().and_then(|l| l.local_addr().ok()).unwrap_or(self.addr)),
            "server" => obj("System.Net.Sockets.Socket", [("IsBound", Value::Bool(self.l.borrow().is_some()))]),
            "exclusiveaddressuse" => Value::Bool(false),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let ready = || {
            let l = self.l.borrow();
            match l.as_ref().map(|l| l.accept()) {
                Some(Ok(c)) => Ok(Some(c.0)),
                Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                Some(Err(e)) => Err(socket_error(&e)),
                None => net_err("System.InvalidOperationException", "Not listening. You must call the Start() method before calling this method."),
            }
        };
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("start", _) => match TcpListener::bind(self.addr).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
                Ok(l) => {
                    *self.l.borrow_mut() = Some(l);
                    Ok(Value::Empty)
                }
                Err(e) => Err(socket_error(&e)),
            },
            ("stop" | "dispose", 0) => {
                self.l.borrow_mut().take();
                Ok(Value::Empty)
            }
            ("pending", 0) => {
                #[cfg(windows)]
                {
                    use std::os::windows::io::AsRawSocket;
                    use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, WSAPOLLFD};
                    let l = self.l.borrow();
                    let Some(l) = l.as_ref() else { return Some(net_err("System.InvalidOperationException", "Not listening. You must call the Start() method before calling this method.")) };
                    let mut f = WSAPOLLFD { fd: l.as_raw_socket() as _, events: POLLRDNORM, revents: 0 };
                    // SAFETY: one initialised entry.
                    Ok(Value::Bool(unsafe { WSAPoll(&mut f, 1, 0) } > 0))
                }
                #[cfg(not(windows))]
                Ok(Value::Bool(false))
            }
            ("accepttcpclient", 0) => loop {
                match ready() {
                    Ok(Some(t)) => {
                        let c = TcpClient::new(sh, None);
                        break match Sock::new(t, c.ctl.clone()) {
                            Ok(k) => {
                                *c.s.borrow_mut() = Some(Net::Plain(k));
                                Ok(Value::native(c))
                            }
                            Err(e) => Err(socket_error(&e)),
                        };
                    }
                    Ok(None) => {
                        if let Err(e) = sh.sleep(15) {
                            break Err(e);
                        }
                    }
                    Err(e) => break Err(e),
                }
            },
            _ => return None,
        })
    }
    any!();
}

struct UdpClient {
    s: UdpSocket,
    set: Bag,
}
impl NativeObj for UdpClient {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Sockets.UdpClient".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = names(&["Client", "Available"]);
        v.extend(bag_names(&self.set));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Connect", "Dispose", "Receive", "Send"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "available" => Value::Int(self.s.peek_from(&mut [0u8; 65536]).map_or(0, |x| x.0 as i32)),
            "client" => obj("System.Net.Sockets.Socket", [("LocalEndPoint", self.s.local_addr().map_or(Value::Null, end_point)), ("ReceiveTimeout", bag_get(&self.set, "ReceiveTimeout")?)]),
            _ => return bag_get(&self.set, n),
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("EnableBroadcast") {
            let _ = self.s.set_broadcast(v.truthy());
        }
        bag_set(&self.set, n, v)
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let addr = |h: &Value, p: &Value| crate::sock::resolve(&host_text(h), p.as_i64().unwrap_or(0) as u16).and_then(|v| v.into_iter().find(|x| x.is_ipv4()).ok_or_else(|| std::io::Error::other("No such host is known.")));
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("connect", 2) => {
                    self.s.connect(addr(&a[0], &a[1]).map_err(|e| socket_error(&e))?).map_err(|e| socket_error(&e))?;
                    Value::Empty
                }
                ("send", 1..=4) => {
                    let mut b = bytes(sh, &a[0])?;
                    if let Some(k) = a.get(1).and_then(|v| v.as_i64()) {
                        b.truncate(k.max(0) as usize);
                    }
                    let r = match a.len() {
                        1 | 2 => self.s.send(&b),
                        3 => {
                            let (h, p) = (sh.get_member(&a[2], "Address")?, sh.get_member(&a[2], "Port")?);
                            addr(&h, &p).and_then(|t| self.s.send_to(&b, t))
                        }
                        _ => addr(&a[2], &a[3]).and_then(|t| self.s.send_to(&b, t)),
                    };
                    Value::Int(r.map_err(|e| socket_error(&e))? as i32)
                }
                ("receive", 0 | 1) => {
                    let limit = bag_get(&self.set, "ReceiveTimeout").and_then(|v| v.as_i64()).filter(|t| *t > 0);
                    let start = std::time::Instant::now();
                    let mut b = vec![0u8; 65536];
                    loop {
                        match self.s.recv_from(&mut b) {
                            Ok((k, from)) => {
                                rsh_core::members::set_ref(a.first(), end_point(from));
                                break Value::bytes(&b[..k]);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                if limit.is_some_and(|l| start.elapsed().as_millis() as i64 >= l) {
                                    return Err(socket_error(&std::io::Error::from_raw_os_error(10060)));
                                }
                                sh.sleep(10)?;
                            }
                            Err(e) => return Err(socket_error(&e)),
                        }
                    }
                }
                ("close" | "dispose", 0) => Value::Empty,
                _ => return Err(Flow::Break(None)),
            })
        })())
        .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
    }
    any!();
}

/// `StreamReader` on a connection or packed data: hands out lines as they arrive.
struct NetReader {
    s: Value,
    enc: Enc,
    buf: RefCell<Vec<u8>>,
    begun: Cell<bool>,
    end: Cell<bool>,
}
impl NetReader {
    /// Reads another block; `false` at the end of the stream.
    fn more(&self) -> R<bool> {
        if self.end.get() {
            return Ok(false);
        }
        let mut b = vec![0u8; 8192];
        let k = match (self.s.as_native::<NetStream>(), self.s.as_native::<MemStream>()) {
            (Some(s), _) => s.read(&mut b)?,
            (_, Some(s)) => s.read(&mut b),
            _ => 0,
        };
        let mark = if self.enc == Enc::Utf8 { Enc::Utf8Bom.bom() } else { self.enc.bom() };
        let bom = if !self.begun.replace(true) && b[..k].starts_with(mark) { mark.len() } else { 0 };
        self.buf.borrow_mut().extend_from_slice(&b[bom..k]);
        self.end.set(k == 0);
        Ok(k > 0)
    }
    fn line(&self) -> R<Value> {
        loop {
            let at = self.buf.borrow().iter().position(|b| *b == b'\n');
            if let Some(i) = at {
                let l: Vec<u8> = self.buf.borrow_mut().drain(..=i).collect();
                let l = &l[..i];
                return Ok(Value::string(self.enc.decode(l.strip_suffix(b"\r").unwrap_or(l))));
            }
            if !self.more()? {
                let b = std::mem::take(&mut *self.buf.borrow_mut());
                return Ok(if b.is_empty() { Value::Null } else { Value::string(self.enc.decode(&b)) });
            }
        }
    }
}
impl NativeObj for NetReader {
    fn type_name(&self) -> Rc<str> {
        "System.IO.StreamReader".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.TextReader".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["BaseStream", "CurrentEncoding", "EndOfStream"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Peek", "Read", "ReadLine", "ReadToEnd"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "basestream" => self.s.clone(),
            "currentencoding" => encoding_value(self.enc),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some((|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("readline", 0) => self.line()?,
                ("readtoend", 0) => {
                    while self.more()? {}
                    Value::string(self.enc.decode(&std::mem::take(&mut *self.buf.borrow_mut())))
                }
                ("get_endofstream", _) => Value::Bool(self.buf.borrow().is_empty() && !self.more()?),
                ("peek", 0) => self.buf.borrow().first().map_or(Value::Int(-1), |b| Value::Int(*b as i32)),
                ("read", 0) => {
                    if self.buf.borrow().is_empty() && !self.more()? {
                        return Ok(Value::Int(-1));
                    }
                    // One character of a multi-byte encoding may need more data.
                    let k = match self.buf.borrow()[0] {
                        b if b >= 0xf0 => 4,
                        b if b >= 0xe0 => 3,
                        b if b >= 0xc0 => 2,
                        _ => 1,
                    };
                    while self.buf.borrow().len() < k && self.more()? {}
                    let k = k.min(self.buf.borrow().len());
                    let c: Vec<u8> = self.buf.borrow_mut().drain(..k).collect();
                    Value::Int(self.enc.decode(&c).chars().next().map_or(-1, |c| c as i32))
                }
                ("close" | "dispose", 0) => {
                    sh.call_member(&self.s, "Close", &[])?;
                    Value::Empty
                }
                _ => return Err(Flow::Break(None)),
            })
        })())
        .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
    }
    any!();
}

struct NetWriter {
    s: Value,
    enc: Enc,
    auto: Cell<bool>,
    nl: RefCell<String>,
    buf: RefCell<Vec<u8>>,
}
impl NetWriter {
    fn flush(&self) -> R<()> {
        let b = std::mem::take(&mut *self.buf.borrow_mut());
        match (self.s.as_native::<NetStream>(), self.s.as_native::<MemStream>()) {
            _ if b.is_empty() => Ok(()),
            (Some(s), _) => s.write(&b),
            (_, Some(s)) => s.write(&b),
            _ => Ok(()),
        }
    }
}
impl NativeObj for NetWriter {
    fn type_name(&self) -> Rc<str> {
        "System.IO.StreamWriter".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.IO.TextWriter".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["AutoFlush", "BaseStream", "Encoding", "NewLine"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Flush", "Write", "WriteLine"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "autoflush" => Value::Bool(self.auto.get()),
            "basestream" => self.s.clone(),
            "encoding" => encoding_value(self.enc),
            "newline" => Value::str(&*self.nl.borrow()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "autoflush" => self.auto.set(v.truthy()),
            "newline" => *self.nl.borrow_mut() = v.to_string_lossy(),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        Some((|| {
            match l.as_str() {
                "write" | "writeline" => {
                    let mut t = match a.first() {
                        Some(v) => sh.to_str(v)?.to_string(),
                        None => String::new(),
                    };
                    if l == "writeline" {
                        t += &self.nl.borrow();
                    }
                    self.buf.borrow_mut().extend(self.enc.encode(&t));
                    if self.auto.get() || self.buf.borrow().len() > 1 << 16 {
                        self.flush()?;
                    }
                }
                "flush" => self.flush()?,
                "close" | "dispose" => {
                    self.flush()?;
                    sh.call_member(&self.s, "Close", &[])?;
                }
                _ => return Err(Flow::Break(None)),
            }
            Ok(Value::Empty)
        })())
        .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
    }
    any!();
}

// ---- registration -----------------------------------------------------------

fn method_value(m: &str) -> Value {
    obj("System.Net.Http.HttpMethod", [("Method", Value::str(m)), ("ToString", Value::str(m))])
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    Some((|| {
        Ok(match ty {
            "System.Net.WebClient" => Value::native(WebClient::new()),
            "System.Net.WebHeaderCollection" => WebHeaders::value(&Rc::default()),
            "System.Collections.Specialized.NameValueCollection" => Value::native(WebHeaders(Rc::default(), false)),
            "System.Net.Http.HttpClient" => Value::native(HttpClient::new(a.first().cloned())),
            "System.Net.Http.HttpClientHandler" => Value::native(Handler::new("HttpClientHandler")),
            "System.Net.Http.SocketsHttpHandler" => Value::native(Handler::new("SocketsHttpHandler")),
            "System.Net.Http.HttpMethod" => method_value(&s(a, 0)),
            "System.Net.Http.HttpRequestMessage" => Value::native(ReqObj {
                method: RefCell::new(if a.is_empty() { "GET".into() } else { a[0].to_string_lossy().to_uppercase() }),
                uri: RefCell::new(a.get(1).map_or(Value::Null, |u| Value::native(UriObj::new(&u.to_string_lossy())))),
                headers: Rc::default(),
                content: RefCell::new(Value::Null),
            }),
            "System.Net.Http.Headers.AuthenticationHeaderValue" => {
                let t = if a.len() > 1 { format!("{} {}", s(a, 0), s(a, 1)) } else { s(a, 0).to_string() };
                obj(ty, [("Scheme", a[0].clone()), ("Parameter", a.get(1).cloned().unwrap_or(Value::Null)), ("ToString", Value::string(t))])
            }
            "System.Net.Http.Headers.MediaTypeHeaderValue" | "System.Net.Http.Headers.MediaTypeWithQualityHeaderValue" => {
                let mut t = s(a, 0).to_string();
                if let Some(x) = a.get(1) {
                    t += &if ty.contains("Quality") { format!("; q={}", x.to_string_lossy()) } else { format!("; charset={}", x.to_string_lossy()) };
                }
                obj(ty, [("MediaType", a[0].clone()), ("CharSet", a.get(1).cloned().unwrap_or(Value::Null)), ("ToString", Value::string(t))])
            }
            "System.Net.Http.Headers.ContentDispositionHeaderValue" => obj(ty, [("DispositionType", a[0].clone()), ("ToString", a[0].clone())]),
            "System.Net.Sockets.TcpClient" => {
                let c = TcpClient::new(sh, None);
                if a.len() == 2 {
                    c.connect(&host_text(&a[0]), a[1].as_i64().unwrap_or(-1), None)?;
                }
                Value::native(c)
            }
            "System.Net.Sockets.TcpListener" => {
                let (h, p) = match a.len() {
                    2 => (host_text(&a[0]), a[1].as_i64()),
                    1 if a[0].is_number() => ("0.0.0.0".into(), a[0].as_i64()),
                    1 => {
                        let (h, p) = (sh.get_member(&a[0], "Address")?, sh.get_member(&a[0], "Port")?);
                        (host_text(&h), p.as_i64())
                    }
                    _ => return Err(Flow::Break(None)),
                };
                match crate::sock::resolve(&h, p.unwrap_or(0) as u16).ok().and_then(|v| v.first().copied()) {
                    Some(addr) => Value::native(Listener { addr, l: RefCell::new(None) }),
                    None => return net_err("System.ArgumentException", format!("'{h}' is not a valid address.")),
                }
            }
            "System.Net.Sockets.UdpClient" => {
                let local = if a.len() == 1 { a[0].as_i64().unwrap_or(0) as u16 } else { 0 };
                let k = UdpSocket::bind(("0.0.0.0", local)).and_then(|k| k.set_nonblocking(true).map(|_| k)).map_err(|e| socket_error(&e))?;
                let u = Value::native(UdpClient { s: k, set: RefCell::new(vec![("ReceiveTimeout", Value::Int(0)), ("EnableBroadcast", Value::Bool(false)), ("Ttl", Value::Int(128)), ("DontFragment", Value::Bool(false))]) });
                if a.len() == 2 {
                    sh.call_member(&u, "Connect", a)?;
                }
                u
            }
            "System.Net.Security.SslStream" => {
                let Some(n) = a.first().and_then(|x| x.as_native::<NetStream>()) else { return net_err("System.ArgumentException", "A network stream was expected. (Parameter 'innerStream')") };
                let insecure = match a.get(2) {
                    Some(cb) => trusts(sh, cb)?,
                    None => false,
                };
                Value::native(NetStream { s: n.s.clone(), ctl: n.ctl.clone(), ssl: true, insecure, remote: RefCell::default() })
            }
            "System.IO.StreamReader" if a.first().is_some_and(|x| x.as_native::<NetStream>().is_some() || x.as_native::<MemStream>().is_some()) => {
                Value::native(NetReader { s: a[0].clone(), enc: a.get(1).and_then(Enc::from_value).unwrap_or(Enc::Utf8), buf: RefCell::default(), begun: Cell::new(false), end: Cell::new(false) })
            }
            "System.IO.StreamWriter" if a.first().is_some_and(|x| x.as_native::<NetStream>().is_some() || x.as_native::<MemStream>().is_some()) => {
                Value::native(NetWriter { s: a[0].clone(), enc: a.get(1).and_then(Enc::from_value).unwrap_or(Enc::Utf8), auto: Cell::new(false), nl: RefCell::new("\r\n".into()), buf: RefCell::default() })
            }
            _ => return Err(Flow::Break(None)),
        })
    })())
    .filter(|r: &R<Value>| !matches!(r, Err(Flow::Break(None))))
}

fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let l = m.to_ascii_lowercase();
    match (ty, l.as_str(), a) {
        ("System.Net.Http.HttpMethod", "get" | "post" | "put" | "delete" | "head" | "patch" | "options" | "trace" | "connect", None) => Some(Ok(method_value(&l.to_uppercase()))),
        ("System.Net.Http.HttpClientHandler", "dangerousacceptanyservercertificatevalidator", None) => Some(Ok(Value::Bool(true))),
        ("System.Net.Http.HttpClient", "defaultproxy", None) => Some(Ok(web_proxy(Value::Null, Value::Null, false))),
        ("System.Net.WebRequest" | "System.Net.HttpWebRequest", "create" | "createhttp", Some(a)) if !a.is_empty() => {
            let u = a[0].to_string_lossy();
            Some(match UriObj::new(&u) {
                x if x.absolute && matches!(x.scheme.as_str(), "http" | "https") => Ok(Value::native(WebReq::new(&u))),
                x if x.absolute => net_err("System.NotSupportedException", "The URI prefix is not recognized."),
                _ => net_err("System.UriFormatException", "Invalid URI: The format of the URI could not be determined."),
            })
        }
        ("System.Net.WebRequest" | "System.Net.HttpWebRequest", "defaultwebproxy" | "getsystemwebproxy", _) => Some(Ok(web_proxy(Value::Null, Value::Null, true))),
        ("System.Net.Dns", d, Some(a)) if d.ends_with("async") => {
            Some(Task::from(sh.static_call(&Value::str("System.Net.Dns"), &m[..m.len() - 5], a)))
        }
        ("System.Net.Http.Headers.MediaTypeHeaderValue" | "System.Net.Http.Headers.MediaTypeWithQualityHeaderValue", "parse", Some([v])) => construct(sh, ty, &[v.clone()]),
        ("System.Net.Http.Headers.AuthenticationHeaderValue", "parse", Some([v])) => {
            let t = v.to_string_lossy();
            let p: Vec<Value> = t.splitn(2, ' ').map(Value::str).collect();
            construct(sh, ty, &p)
        }
        _ => None,
    }
}

pub fn register(sh: &mut Shell) {
    sh.ext.statics.push(Rc::new(statics));
}
