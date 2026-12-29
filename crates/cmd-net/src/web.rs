//! `Invoke-WebRequest` and `Invoke-RestMethod`.

use crate::cookies::{Container, Jar};
use crate::html::{elements, Elements};
use crate::http::*;
use crate::message::*;
use crate::{json, xml};
use rsh_core::culture::current;
use rsh_core::dotnet::{names, s, Credential, FsItem, Secure, Stream, UriObj};
use rsh_core::encoding::Enc;
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::format::{col, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::Duration;

// ---- sessions ---------------------------------------------------------------

/// `WebRequestSession`
pub struct Session {
    pub headers: Rc<PsHash>,
    pub cookies: RefCell<Value>,
    pub use_default: Cell<bool>,
    pub credentials: RefCell<Value>,
    pub certificates: RefCell<Value>,
    pub agent: RefCell<String>,
    pub proxy: RefCell<Value>,
    pub max_redirect: Cell<i32>,
    pub retries: Cell<i32>,
    pub interval: Cell<i32>,
    no_proxy: Cell<bool>,
    insecure: Cell<bool>,
    protocols: Cell<u32>,
}

pub fn user_agent() -> String {
    let (a, b, _) = rsh_core::dotnet::statics::os_version();
    format!("Mozilla/5.0 (Windows NT {a}.{b}; {}; {}) PowerShell/7.7.1", rsh_core::dotnet::statics::os_version_string(), current().name)
}

impl Default for Session {
    fn default() -> Self {
        let mut h = PsHash::new(HashKind::Dictionary);
        h.ci = true;
        h.kv = Some(Box::new((Ty::String, Ty::String)));
        Session {
            headers: Rc::new(h),
            cookies: RefCell::new(Value::native(Container(Rc::default()))),
            use_default: Cell::new(false),
            credentials: RefCell::new(Value::Null),
            certificates: RefCell::new(Value::Null),
            agent: RefCell::new(user_agent()),
            proxy: RefCell::new(Value::Null),
            max_redirect: Cell::new(-1),
            retries: Cell::new(0),
            interval: Cell::new(0),
            no_proxy: Cell::new(false),
            insecure: Cell::new(false),
            protocols: Cell::new(0),
        }
    }
}
impl Session {
    pub fn jar(&self) -> Rc<Jar> {
        self.cookies.borrow().as_native::<Container>().map(|c| c.0.clone()).unwrap_or_default()
    }
}
impl NativeObj for Session {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.PowerShell.Commands.WebRequestSession".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Headers", "Cookies", "UseDefaultCredentials", "Credentials", "Certificates", "UserAgent", "Proxy", "MaximumRedirection", "MaximumRetryCount", "RetryIntervalInSeconds"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "headers" => Value::Hash(self.headers.clone()),
            "cookies" => self.cookies.borrow().clone(),
            "usedefaultcredentials" => Value::Bool(self.use_default.get()),
            "credentials" => self.credentials.borrow().clone(),
            "certificates" => self.certificates.borrow().clone(),
            "useragent" => Value::str(&*self.agent.borrow()),
            "proxy" => self.proxy.borrow().clone(),
            "maximumredirection" => Value::Int(self.max_redirect.get()),
            "maximumretrycount" => Value::Int(self.retries.get()),
            "retryintervalinseconds" => Value::Int(self.interval.get()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let int = || v.as_i64().unwrap_or(0) as i32;
        match n.to_ascii_lowercase().as_str() {
            "headers" => {
                self.headers.map.borrow_mut().clear();
                if let Value::Hash(h) = v {
                    for (k, v) in h.entries() {
                        self.headers.set(k, v);
                    }
                }
            }
            "cookies" => *self.cookies.borrow_mut() = v.clone(),
            "usedefaultcredentials" => self.use_default.set(v.truthy()),
            "credentials" => *self.credentials.borrow_mut() = v.clone(),
            "certificates" => *self.certificates.borrow_mut() = v.clone(),
            "useragent" => *self.agent.borrow_mut() = v.to_string_lossy(),
            "proxy" => *self.proxy.borrow_mut() = v.clone(),
            "maximumredirection" => self.max_redirect.set(int()),
            "maximumretrycount" => self.retries.set(int()),
            "retryintervalinseconds" => self.interval.set(int()),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// User and password of a `PSCredential` or `NetworkCredential`.
pub fn login_of(sh: &mut Shell, v: &Value) -> Option<crate::auth::Login> {
    if let Some(c) = v.as_native::<Credential>() {
        return Some(crate::auth::Login { user: c.user.to_string(), pass: c.pass.to_string() });
    }
    if v.is_null() {
        return None;
    }
    let mut get = |n: &str| sh.try_member(v, n).ok().flatten().map(|x| x.as_native::<Secure>().map_or_else(|| x.to_string_lossy(), |p| p.reveal())).unwrap_or_default();
    let (user, pass, domain) = (get("UserName"), get("Password"), get("Domain"));
    (!user.is_empty()).then(|| crate::auth::Login { user: if domain.is_empty() { user } else { format!("{domain}\\{user}") }, pass })
}

// ---- response objects -------------------------------------------------------

/// `WebResponseObject`, or `BasicHtmlWebResponseObject` for text.
pub struct WebResponse {
    base: Value,
    status: u16,
    data: Rc<Vec<u8>>,
    /// Decoded text and its encoding; `None` for binary answers.
    text: Option<(Rc<str>, Enc)>,
    head: String,
    headers: Value,
    relation: Value,
    out_file: Value,
    stream: Value,
    links: OnceCell<Value>,
    images: OnceCell<Value>,
    inputs: OnceCell<Value>,
}
impl WebResponse {
    fn ascii(&self) -> String {
        self.data.iter().map(|b| if b.is_ascii_graphic() || b" \t\r\n\x0b\x0c".contains(b) { *b as char } else if *b > 127 { '?' } else { '.' }).collect()
    }
}
impl NativeObj for WebResponse {
    fn type_name(&self) -> Rc<str> {
        if self.text.is_some() { "Microsoft.PowerShell.Commands.BasicHtmlWebResponseObject" } else { "Microsoft.PowerShell.Commands.WebResponseObject" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = vec!["Microsoft.PowerShell.Commands.WebResponseObject".into(), "System.Object".into()];
        if self.text.is_some() {
            v.insert(0, self.type_name());
        }
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = names(&["BaseResponse", "Headers", "RawContent", "RawContentLength", "RawContentStream", "RelationLink", "StatusCode", "StatusDescription", "OutFile"]);
        let more: &[&str] = if self.text.is_some() { &["Content", "Encoding", "InputFields", "Links", "Images"] } else { &["Content"] };
        v.splice(0..0, names(more));
        v
    }
    fn get(&self, n: &str) -> Option<Value> {
        let part = |c: &OnceCell<Value>, tag: &str| self.text.as_ref().map(|t| c.get_or_init(|| Value::native(Elements(elements(&t.0, tag)))).clone());
        Some(match n.to_ascii_lowercase().as_str() {
            "baseresponse" => self.base.clone(),
            "headers" => self.headers.clone(),
            "content" => match &self.text {
                Some(t) => Value::Str(t.0.clone()),
                None => Value::bytes(&self.data),
            },
            "rawcontent" => Value::string(match &self.text {
                Some(t) => format!("{}{}", self.head, t.0),
                None => format!("{}{}", self.head, self.ascii()),
            }),
            "rawcontentlength" => Value::Long(self.data.len() as i64),
            "rawcontentstream" => self.stream.clone(),
            "relationlink" => self.relation.clone(),
            "statuscode" => Value::Int(self.status as i32),
            "statusdescription" => Value::string(status_value(self.status).to_string_lossy()),
            "outfile" => self.out_file.clone(),
            "encoding" => encoding_value(self.text.as_ref()?.1),
            "links" => return part(&self.links, "a"),
            "images" => return part(&self.images, "img"),
            "inputfields" => return part(&self.inputs, "input"),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.ascii()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn clip(sh: &mut Shell, v: &Value, p: &str) -> R<String> {
    let c = sh.get_member(v, p)?;
    let Value::Str(t) = c else { return rsh_core::format::cell(sh, &c) };
    let cut = rsh_core::text::utf16_slice(&t, 0, 200.min(rsh_core::text::utf16_len(&t))).unwrap_or_default();
    Ok(if rsh_core::text::utf16_len(&cut) == 200 { cut + "\u{2026}" } else { cut })
}
static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.BasicHtmlWebResponseObject"],
        group: None,
        kind: ViewKind::List(&[
            col("StatusCode", 0, Get::P("StatusCode")),
            col("StatusDescription", 0, Get::P("StatusDescription")),
            col("Content", 0, Get::F(|sh, v| clip(sh, v, "Content"))),
            col("RawContent", 0, Get::F(|sh, v| clip(sh, v, "RawContent"))),
            col("Headers", 0, Get::P("Headers")),
            col("Images", 0, Get::P("Images")),
            col("InputFields", 0, Get::P("InputFields")),
            col("Links", 0, Get::P("Links")),
            col("RawContentLength", 0, Get::P("RawContentLength")),
            col("RelationLink", 0, Get::P("RelationLink")),
        ]),
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.WebResponseObject"],
        group: None,
        kind: ViewKind::List(&[
            col("StatusCode", 0, Get::P("StatusCode")),
            col("StatusDescription", 0, Get::P("StatusDescription")),
            col("Content", 0, Get::P("Content")),
            col("RawContent", 0, Get::F(|sh, v| clip(sh, v, "RawContent"))),
            col("Headers", 0, Get::P("Headers")),
            col("RawContentLength", 0, Get::P("RawContentLength")),
            col("RelationLink", 0, Get::P("RelationLink")),
        ]),
    },
];

// ---- content types ----------------------------------------------------------

fn media_type(r: &Resp) -> Option<String> {
    Some(r.header("Content-Type")?.split(';').next()?.trim().to_ascii_lowercase()).filter(|t| t.contains('/'))
}
fn is_json(t: &str) -> bool {
    matches!(t, "application/json" | "text/json" | "application/x-javascript" | "text/x-javascript" | "application/javascript" | "text/javascript")
}
fn is_xml(t: &str) -> bool {
    matches!(t, "application/xml" | "application/xml-external-parsed-entity" | "application/xml-dtd") || t.ends_with("+xml")
}
fn is_text(t: Option<&str>) -> bool {
    let Some(t) = t else { return false };
    if t.starts_with("text/") || is_xml(t) || is_json(t) {
        return true;
    }
    #[cfg(windows)]
    {
        use rsh_core::provider::registry::reg_string;
        if let Some(e) = reg_string(&format!(r"HKEY_CLASSES_ROOT\MIME\Database\Content Type\{t}"), "Extension") {
            return reg_string(&format!(r"HKEY_CLASSES_ROOT\{e}"), "PerceivedType").is_some_and(|p| p == "text");
        }
    }
    false
}

/// Charset of the header, else of a meta tag or XML declaration, else UTF-8.
fn decode(r: &Resp, b: &[u8]) -> (String, Enc) {
    let cs = r.header("Content-Type").and_then(|t| t.split(';').skip(1).find_map(|p| p.trim().split_once('=').filter(|x| x.0.trim().eq_ignore_ascii_case("charset")).and_then(|x| charset(x.1))));
    let bom = |e: Enc| if b.starts_with(e.bom()) { e.bom().len() } else { 0 };
    if let Some(e) = cs {
        return (e.decode(&b[bom(e)..]), e);
    }
    let head = String::from_utf8_lossy(&b[..b.len().min(1024)]).to_ascii_lowercase();
    let label = |tag: &str, key: &str| -> Option<Enc> {
        let i = head.find(tag)?;
        let k = head[i..].rfind(key)? + i + key.len();
        let v = head[k..].trim_start().strip_prefix('=')?.trim_start().trim_start_matches(['"', '\'']);
        charset(&v[..v.find(|c: char| c.is_whitespace() || "\"'<>".contains(c))?])
    };
    let e = label("<meta", "charset").or_else(|| label("<?xml", "encoding")).unwrap_or(Enc::Utf8);
    (e.decode(b), e)
}

fn url_encode(t: &str) -> String {
    let mut o = String::with_capacity(t.len());
    for b in t.bytes() {
        match b {
            b' ' => o.push('+'),
            b if b.is_ascii_alphanumeric() || b"-_.!*()".contains(&b) => o.push(b as char),
            b => o += &format!("%{b:02X}"),
        }
    }
    o
}

fn form_encode(sh: &mut Shell, h: &PsHash) -> R<String> {
    let mut o = vec![];
    for (k, v) in h.entries() {
        let t = if let Value::Array(_) = v { v.type_name() } else { sh.to_str(&v)? };
        o.push(format!("{}={}", url_encode(&k.to_str()), url_encode(&t)));
    }
    Ok(o.join("&"))
}

/// `195.31 KB (200'000 bytes)`
fn friendly(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let (mut x, mut i) = (n as f64, 0);
    while x >= 1024.0 && i < 4 {
        x /= 1024.0;
        i += 1;
    }
    let f = |v: Value, f: &str| rsh_core::fmtstr::format_value(&v, f, &current()).and_then(|r| r.ok()).unwrap_or_default();
    let size = if n == 0 { "0 b".into() } else { format!("{} {}", f(Value::Double(x), "0.##"), units[i]) };
    format!("{size} ({} bytes)", f(Value::Long(n as i64), "N0"))
}

// ---- the commands -----------------------------------------------------------

const CLASS: [&str; 2] = ["Microsoft.PowerShell.Commands.InvokeWebRequestCommand", "Microsoft.PowerShell.Commands.InvokeRestMethodCommand"];

struct Job {
    rest: bool,
    s: Value,
    client: Client,
    out_file: Option<String>,
    out_path: String,
    resume: bool,
    /// Size of the local file that is being continued.
    have: u64,
    in_file: Option<String>,
    rel: Option<Vec<(String, String)>>,
    /// Keeps the private key of the client certificate available.
    #[cfg(windows)]
    _key: Option<crate::cert::Stored>,
}

impl Job {
    fn session(&self) -> &Session {
        self.s.as_native::<Session>().expect("session")
    }
    fn record(&self, ex: Value, id: &str, cat: &str, target: Value) -> ErrorRecord {
        ErrorRecord::from_exception(ex, &format!("{id},{}", CLASS[self.rest as usize]), cat, target)
    }
}

fn detail(e: ErrorRecord, t: &str) -> Flow {
    *e.details.borrow_mut() = Some(t.into());
    Flow::Throw(Rc::new(e))
}

fn invalid<T>(rest: bool, id: &str, msg: &str) -> R<T> {
    let ex = Value::native(Exception::new("System.Management.Automation.ValidationMetadataException", msg));
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(ex, &format!("WebCmdlet{id}Exception,{}", CLASS[rest as usize]), "InvalidArgument", Value::str(CLASS[rest as usize])))))
}

fn validate(cx: &mut Cx, rest: bool, uri: &UriObj) -> R<()> {
    let a = |n: &str| cx.args.get(n).is_some_and(|v| !v.is_null());
    let sw = |n: &str| cx.args.switch(n);
    let auth = cx.args.str("Authentication").unwrap_or_else(|| "None".into()).to_ascii_lowercase();
    let both = |x: &str, y: &str, z: &str| format!("The cmdlet cannot run because the following conflicting parameters are specified: {x} and {y}. Specify either {x} or {z}, then retry.");
    let fail = |id: &str, msg: String| invalid::<()>(rest, id, msg.trim_end());
    if a("WebSession") && a("SessionVariable") {
        return fail("SessionConflict", both("Session", "SessionVariable", "SessionVariable"));
    }
    if sw("UseDefaultCredentials") && auth != "none" {
        return fail("AuthenticationConflict", "The cmdlet cannot run because the following conflicting parameters are specified: Authentication and UseDefaultCredentials. Authentication does not support Default Credentials. Specify either Authentication or UseDefaultCredentials, then retry.".into());
    }
    if auth != "none" && a("Token") && a("Credential") {
        return fail("AuthenticationTokenConflict", both("Credential", "Token", "Token"));
    }
    let missing = |n: &str| format!("The cmdlet cannot run because the following parameter is not specified: {n}. The supplied Authentication type requires a {n}. Specify {n}, then retry.");
    if auth == "basic" && !a("Credential") {
        return fail("AuthenticationCredentialNotSupplied", missing("Credential"));
    }
    if matches!(auth.as_str(), "oauth" | "bearer") && !a("Token") {
        return fail("AuthenticationTokenNotSupplied", missing("Token"));
    }
    if !sw("AllowUnencryptedAuthentication") && (auth != "none" || a("Credential") || sw("UseDefaultCredentials")) && uri.scheme != "https" {
        return fail("AllowUnencryptedAuthenticationRequired", "The cmdlet cannot protect plain text secrets sent over unencrypted connections. To suppress this warning and send plain text secrets over unencrypted networks, reissue the command specifying the AllowUnencryptedAuthentication parameter.".into());
    }
    if sw("UseDefaultCredentials") && a("Credential") {
        return fail("CredentialConflict", both("Credential", "UseDefaultCredentials", "UseDefaultCredentials"));
    }
    if sw("ProxyUseDefaultCredentials") && a("ProxyCredential") {
        return fail("ProxyCredentialConflict", both("ProxyCredential", "ProxyUseDefaultCredentials", "ProxyUseDefaultCredentials"));
    }
    if !a("Proxy") && (a("ProxyCredential") || sw("ProxyUseDefaultCredentials")) {
        return fail("ProxyUriNotSupplied", "The cmdlet cannot run because the following parameter is missing: Proxy. Provide a valid proxy URI for the Proxy parameter when using the ProxyCredential or ProxyUseDefaultCredentials parameters, then retry.".into());
    }
    if a("Body") && a("InFile") {
        return fail("BodyConflict", both("Body", "InFile", "Infile"));
    }
    if a("Body") && a("Form") {
        return fail("BodyFormConflict", both("Body", "Form", "Form"));
    }
    if a("InFile") && a("Form") {
        return fail("FormInFileConflict", both("InFile", "Form", "Form"));
    }
    for p in ["PassThru", "Resume"] {
        if sw(p) && !a("OutFile") {
            return fail("OutFileMissing", format!("The cmdlet cannot run because the following parameter is missing: OutFile. Provide a valid OutFile parameter value when using the {p} parameter, then retry."));
        }
    }
    Ok(())
}

fn in_file(cx: &mut Cx, rest: bool) -> R<Option<String>> {
    let Some(p) = cx.str("InFile") else { return Ok(None) };
    let l = cx.sh.expand_path(&p, false, true)?;
    if l.len() > 1 {
        return invalid(rest, "InFileMultiplePathsResolved", &format!("Path '{p}' can be resolved to multiple paths."));
    }
    let Some(l) = l.into_iter().next() else { return invalid(rest, "InFileNoPathResolved", &format!("Path '{p}' cannot be resolved to a file.")) };
    if !l.is_fs() {
        return invalid(rest, "InFileNotFilesystemPath", &format!("Path '{p}' is not a file system path. Please specify the path to a file in the file system."));
    }
    let f = l.display();
    if !std::path::Path::new(&f).exists() {
        return Err(Flow::Throw(Rc::new(ErrorRecord::new("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), "PathNotFound", "ObjectNotFound", Value::str(&f)))));
    }
    if std::path::Path::new(&f).is_dir() {
        return invalid(rest, "InFileNotFilePath", &format!("Path '{p}' resolves to a directory. Specify a path including a file name, and then retry the command."));
    }
    Ok(Some(f))
}

fn prepare(cx: &mut Cx, rest: bool, uri: &UriObj) -> R<Job> {
    let in_file = in_file(cx, rest)?;
    let s = cx.args.get("WebSession").filter(|v| v.as_native::<Session>().is_some()).cloned().unwrap_or_else(|| Value::native(Session::default()));
    if let Some(n) = cx.str("SessionVariable") {
        cx.sh.set_var(&n, s.clone())?;
    }
    let ses = s.as_native::<Session>().unwrap();
    let auth = cx.args.str("Authentication").unwrap_or_else(|| "None".into()).to_ascii_lowercase();
    let cred = cx.args.val("Credential");
    match auth.as_str() {
        "basic" => {
            if let Some(l) = login_of(cx.sh, &cred) {
                ses.headers.set_str("Authorization", Value::string(crate::auth::basic(&l)));
            }
        }
        "bearer" | "oauth" => {
            let t = cx.args.val("Token");
            let t = t.as_native::<Secure>().map_or_else(|| t.to_string_lossy(), |x| x.reveal());
            ses.headers.set_str("Authorization", Value::string(format!("Bearer {t}")));
        }
        _ if !cred.is_null() => {
            *ses.credentials.borrow_mut() = cx.sh.call_member(&cred, "GetNetworkCredential", &[])?;
            ses.use_default.set(false);
        }
        _ if cx.switch("UseDefaultCredentials") => ses.use_default.set(true),
        _ => {}
    }
    if let Some(u) = cx.str("UserAgent") {
        *ses.agent.borrow_mut() = u.to_string();
    }
    if cx.switch("NoProxy") {
        ses.no_proxy.set(true);
    } else if let Some(p) = cx.args.get("Proxy").filter(|p| !p.is_null()).cloned() {
        let c = cx.args.val("ProxyCredential");
        let c = if c.is_null() { Value::Null } else { cx.sh.call_member(&c, "GetNetworkCredential", &[])? };
        *ses.proxy.borrow_mut() = web_proxy(p, c, cx.switch("ProxyUseDefaultCredentials"));
        ses.no_proxy.set(false);
    }
    if let Some(p) = cx.args.get("SslProtocol") {
        ses.protocols.set(p.as_i64().unwrap_or(0) as u32);
    }
    if let Some(n) = cx.int("MaximumRedirection").filter(|n| *n > -1) {
        ses.max_redirect.set(n as i32);
    }
    ses.insecure.set(cx.switch("SkipCertificateCheck"));
    if let Some(Value::Hash(h)) = cx.args.get("Headers") {
        for (k, v) in h.entries() {
            if !v.is_null() {
                let t = if let Value::Array(_) = v { v.to_vec().iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join(" ") } else { v.to_string_lossy() };
                ses.headers.set_str(&k.to_str(), Value::string(t));
            }
        }
    }
    if let Some(n) = cx.int("MaximumRetryCount").filter(|n| *n > 0) {
        ses.retries.set(n as i32);
        ses.interval.set(cx.int("RetryIntervalSec").unwrap_or(5) as i32);
    }
    let mut c = Client::new(cx.sh);
    c.jar = Some(ses.jar());
    let secs = |n: Option<i64>| n.filter(|n| *n > 0).map(|n| Duration::from_secs(n as u64));
    c.opts.timeout = secs(cx.int("ConnectionTimeoutSeconds"));
    c.opts.read_timeout = secs(cx.int("OperationTimeoutSeconds"));
    c.opts.tls.insecure = ses.insecure.get();
    c.opts.tls.protocols = ses.protocols.get();
    #[cfg(windows)]
    let key;
    #[cfg(windows)]
    {
        key = client_cert(cx, ses)?;
        c.opts.tls.client_cert = key.as_ref().map(|k| k.cx.clone());
    }
    let cr = ses.credentials.borrow().clone();
    c.opts.login = login_of(cx.sh, &cr);
    c.opts.default_login = ses.use_default.get();
    let px = ses.proxy.borrow().clone();
    if ses.no_proxy.get() {
        c.opts.proxy = Proxy::Off;
    } else if !px.is_null() {
        let a = cx.sh.get_member(&px, "Address")?;
        c.opts.proxy = Proxy::Fixed(Rc::new(UriObj::new(&if a.is_null() { px.to_string_lossy() } else { a.to_string_lossy() })));
        let pc = cx.sh.get_member(&px, "Credentials")?;
        c.opts.proxy_login = login_of(cx.sh, &pc);
        c.opts.proxy_default_login = cx.sh.get_member(&px, "UseDefaultCredentials")?.truthy();
    }
    c.opts.max_redirects = match ses.max_redirect.get() {
        n if n < 0 => 50,
        n => n as usize,
    };
    let _ = uri;
    let out_file = cx.str("OutFile").map(|f| f.to_string()).filter(|f| !f.is_empty());
    let out_path = out_file.as_ref().map(|f| cx.sh.resolve_fs_path(f)).unwrap_or_default();
    let resume = cx.switch("Resume");
    if resume && std::path::Path::new(&out_path).is_dir() {
        return invalid(rest, "ResumeNotFilePath", &format!("The Resume switch can only be used if OutFile targets a file but it resolves to a directory: {out_path}."));
    }
    Ok(Job { rest, s, client: c, out_file, out_path, resume, have: 0, in_file, rel: None, #[cfg(windows)] _key: key })
}

/// The certificate chosen by `-Certificate`, `-CertificateThumbprint` or the session.
#[cfg(windows)]
fn client_cert(cx: &mut Cx, ses: &Session) -> R<Option<crate::cert::Stored>> {
    if let Some(t) = cx.str("CertificateThumbprint") {
        let want = t.replace(' ', "");
        let st = schannel::cert_store::CertStore::open_current_user("MY").map_err(|e| Flow::Throw(Rc::new(rsh_core::error::io_error(&e, "MY"))))?;
        let found = st.certs().find(|c| c.fingerprint(schannel::cert_context::HashAlgorithm::sha1()).is_ok_and(|h| crate::auth::hex(&h).eq_ignore_ascii_case(&want)));
        return match found {
            Some(c) => crate::cert::Cert::new(c).stored().map(Some).map_err(|e| crate::cert::crypto_error(&e)),
            None => rsh_core::error::throw(
                "System.Security.Cryptography.CryptographicException",
                "Unable to retrieve certificates because the thumbprint is not valid. Verify the thumbprint and retry.",
                "WebCmdletCertificateException",
                "SecurityError",
                Value::Null,
            ),
        };
    }
    if let Some(c) = cx.args.get("Certificate").filter(|c| !c.is_null()) {
        *ses.certificates.borrow_mut() = Value::array(vec![c.clone()]);
    }
    let c = ses.certificates.borrow().clone();
    let v = c.to_vec();
    match v.first().and_then(crate::cert::Cert::of) {
        Some(c) => c.stored().map(Some).map_err(|e| crate::cert::crypto_error(&e)),
        None => Ok(None),
    }
}

pub fn web_proxy(address: Value, cred: Value, default: bool) -> Value {
    let a = if let Value::Str(t) = &address { Value::native(UriObj::new(&if t.contains("://") { t.to_string() } else { format!("http://{t}") })) } else { address };
    obj("System.Net.WebProxy", [("Address", a), ("BypassProxyOnLocal", Value::Bool(false)), ("BypassList", Value::array(vec![])), ("Credentials", cred), ("UseDefaultCredentials", Value::Bool(default))])
}

fn method_of(cx: &Cx) -> String {
    match cx.str("CustomMethod").filter(|m| !m.is_empty()) {
        Some(m) => m.to_string(),
        None => match cx.str("Method").map(|m| m.to_uppercase()) {
            None => "GET".into(),
            Some(m) if m == "DEFAULT" => "GET".into(),
            Some(m) => m,
        },
    }
}

/// Builds the request from parameters and session.
fn request(cx: &mut Cx, j: &mut Job, uri: &str, follow: bool) -> R<Req> {
    let method = method_of(cx);
    let mut u = UriObj::new(uri);
    let mut body = cx.args.val("Body").unwrap_base();
    if let Value::Hash(h) = &body {
        if method == "GET" {
            let q = form_encode(cx.sh, h)?;
            u.query = if u.query.len() > 1 { format!("{}&{q}", u.query) } else { format!("?{q}") };
            body = Value::Null;
        }
    }
    let mut q = Req::new(&method, "");
    q.url = Rc::new(u);
    let entries = j.session().headers.entries();
    let mut ch: Headers = vec![];
    for (k, v) in entries {
        let (k, v) = (k.to_string_lossy(), v.to_string_lossy());
        if k.is_empty() || !k.chars().all(|c| c.is_ascii_graphic() && c != ':') {
            return rsh_core::error::throw("System.FormatException", format!("The header name '{k}' has an invalid format."), "System.FormatException", "NotSpecified", Value::Null);
        }
        if v.contains(['\r', '\n']) {
            return rsh_core::error::throw("System.FormatException", "New-line characters are not allowed in header values.", "System.FormatException", "NotSpecified", Value::Null);
        }
        if is_content_header(&k) {
            ch.push((k, v));
        } else if k.eq_ignore_ascii_case("Transfer-Encoding") {
            q.chunked = true;
        } else if !(follow && k.eq_ignore_ascii_case("Authorization") && !cx.switch("PreserveAuthorizationOnRedirect")) {
            q.headers.push((k, v));
        }
    }
    match header(&q.headers, "User-Agent").map(String::from) {
        Some(a) => *j.session().agent.borrow_mut() = a,
        None => {
            let a = j.session().agent.borrow().clone();
            if !a.is_empty() {
                q.headers.push(("User-Agent".into(), a));
            }
        }
    }
    if cx.switch("DisableKeepAlive") {
        q.headers.push(("Connection".into(), "Close".into()));
    }
    if let Some(t) = cx.str("TransferEncoding") {
        q.chunked = true;
        if !t.eq_ignore_ascii_case("chunked") {
            q.headers.push(("Transfer-Encoding".into(), format!("{t}, chunked")));
        }
    }
    if j.resume {
        j.have = std::fs::metadata(&j.out_path).map_or(0, |m| m.len());
        q.headers.push(("Range".into(), format!("bytes={}-", j.have)));
    }
    q.keep_auth = cx.switch("PreserveAuthorizationOnRedirect");
    q.keep_method = cx.switch("PreserveHttpMethodOnRedirect");
    q.insecure_redirect = cx.switch("AllowInsecureRedirect");

    // Body
    let ct = cx.str("ContentType");
    if let Some(t) = &ct {
        ch.retain(|h| !h.0.eq_ignore_ascii_case("Content-Type"));
        ch.push(("Content-Type".into(), t.to_string()));
        let ok = t.split(';').next().is_some_and(|m| m.split_once('/').is_some_and(|(a, b)| !a.trim().is_empty() && !b.trim().is_empty() && !m.trim().contains(' ')));
        if !ok && !cx.switch("SkipHeaderValidation") {
            return invalid(j.rest, "ContentType", "The cmdlet cannot run because the -ContentType parameter is not a valid Content-Type header. Specify a valid Content-Type for -ContentType, then retry. To suppress header validation, supply the -SkipHeaderValidation parameter.");
        }
    } else if method.eq_ignore_ascii_case("POST") && header(&ch, "Content-Type").is_none() {
        ch.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    }
    let enc = header(&ch, "Content-Type").and_then(|t| t.split(';').skip(1).find_map(|p| p.trim().split_once('=').filter(|x| x.0.eq_ignore_ascii_case("charset")).and_then(|x| charset(x.1)))).unwrap_or(Enc::Utf8);
    let form = cx.args.val("Form");
    let bytes = |v: Vec<u8>| Some(Body::Bytes(Rc::new(v)));
    let mut content = None;
    if let Value::Hash(f) = &form {
        let m = ContentObj::multipart("MultipartFormDataContent");
        for (k, v) in f.entries() {
            add_part(cx.sh, &m, &k.to_str(), &v, true)?;
        }
        q.content = Some(m.to_content());
        return Ok(q);
    } else if let Some(m) = body.as_native::<ContentObj>() {
        let mut c = m.to_content();
        if m.parts.is_none() {
            c.headers.extend(ch.into_iter().filter(|h| header(&m.headers.borrow(), &h.0).is_none()));
        }
        q.content = Some(c);
        return Ok(q);
    } else if !body.is_null() {
        let node = matches!(body, Value::Native(_)) && body.type_names().iter().any(|t| &**t == "System.Xml.XmlNode");
        content = match &body {
            Value::Hash(h) => bytes(enc.encode(&form_encode(cx.sh, h)?)),
            Value::Array(a) if matches!(a.elem, Ty::Byte) => bytes(rsh_core::dotnet::bytes(cx.sh, &body)?),
            v if node => bytes(Enc::Utf8.encode(&cx.sh.get_member(v, "OuterXml")?.to_str())),
            v => match v.as_native::<Stream>() {
                Some(st) => bytes(rsh_core::error::io(st.read_all(), "stream")?),
                None => bytes(enc.encode(&cx.sh.to_str(v)?)),
            },
        };
    } else if let Some(f) = &j.in_file {
        rsh_core::error::io(std::fs::File::open(f), f)?;
        content = Some(Body::File(f.clone()));
    }
    if content.is_none() && (method != "GET" || ct.is_some()) {
        content = bytes(vec![]);
    }
    q.content = content.map(|body| Content { headers: ch, body });
    Ok(q)
}

fn add_part(sh: &mut Shell, m: &ContentObj, name: &str, v: &Value, enumerate: bool) -> R<()> {
    let v = v.unwrap_base();
    let part = |ty, h: Headers, b| m.push(Value::native(ContentObj::new(ty, h, b)));
    if let Some(f) = v.as_native::<FsItem>() {
        let p = f.full();
        let data = rsh_core::error::io(std::fs::read(&p), &p)?;
        part("StreamContent", vec![("Content-Disposition".into(), disposition(name, Some(&f.name()))), ("Content-Type".into(), "application/octet-stream".into())], data);
        return Ok(());
    }
    if enumerate && !matches!(v, Value::Str(_)) {
        if let Some(items) = v.enumerate() {
            for x in items {
                add_part(sh, m, name, &x, false)?;
            }
            return Ok(());
        }
    }
    let t = sh.to_str(&v)?;
    part("StringContent", vec![("Content-Type".into(), "text/plain; charset=utf-8".into()), ("Content-Disposition".into(), disposition(name, None))], t.as_bytes().to_vec());
    Ok(())
}

fn transfer_error(j: &Job, f: &Fail, req: &Rc<Req>) -> Flow {
    if f.kind == Kind::Interrupt {
        return Flow::Interrupt;
    }
    let t = if f.kind == Kind::Timeout { j.client.opts.timeout } else { j.client.opts.read_timeout };
    let ex = exception(f, t);
    let e = match f.kind {
        Kind::Timeout => j.record(ex, "ConnectionTimeoutReached", "OperationTimeout", Value::Null),
        Kind::ReadTimeout => j.record(ex, "OperationTimeoutReached", "OperationTimeout", Value::Null),
        _ if f.inner.is_empty() && f.msg.contains("scheme is not supported") => j.record(ex, "WebCmdletIEDomNotSupportedException", "NotImplemented", Value::Null),
        _ => j.record(ex, "WebCmdletWebResponseException", "InvalidOperation", ReqObj::of(req, true)),
    };
    if f.inner.is_empty() || f.kind == Kind::Timeout { Flow::Throw(Rc::new(e)) } else { detail(e, &f.inner) }
}

/// Sends the request, including resume fallbacks and retries.
fn respond(cx: &mut Cx, j: &mut Job, uri: &str, follow: bool) -> R<Resp> {
    let mut left = j.session().retries.get();
    loop {
        let q = request(cx, j, uri, follow)?;
        let u = &q.url;
        let mut m = format!("WebRequest: v1.1 {} {}://{}{}", q.method, u.scheme, u.authority(), u.path);
        if u.query.len() > 1 {
            m += &format!(" with query length {}", rsh_core::text::utf16_len(&u.query) - 1);
        }
        if let Some(c) = &q.content {
            if let Some(t) = header(&c.headers, "Content-Type") {
                m += &format!(" with {} payload", t.split(';').next().unwrap_or(""));
            }
            m += &format!(" with body size {}", friendly(c.body.len()));
        }
        if j.out_file.is_some() {
            m += &format!(" output to {}", j.out_path);
        }
        cx.sh.verbose(&m)?;
        let hd: String = q.headers.iter().chain(q.content.iter().flat_map(|c| &c.headers)).map(|h| format!("{}: {}\r\n", h.0, h.1)).collect();
        let query = if u.query.len() > 1 { format!("--- QUERY\r\n{}\r\n\r\n", u.query[1..].replace('&', "\r\n")) } else { String::new() };
        cx.sh.debug(&format!("WebRequest Detail\r\n{query}--- HEADERS\r\n{}", hd.trim_end()))?;
        let keep = Rc::new(q.clone());
        let r = j.client.send(q).map_err(|f| transfer_error(j, &f, &keep))?;
        let mut m = format!("WebResponse: {} {}", r.status, r.reason);
        if let Some(t) = media_type(&r) {
            m += &format!(" with {t} payload");
        }
        if let Some(n) = r.length {
            m += &format!(" with body size {}", friendly(n));
        }
        cx.sh.verbose(&m)?;
        if j.resume && r.status == 416 {
            let total = r.header("Content-Range").and_then(|c| c.rsplit('/').next()).and_then(|n| n.parse::<u64>().ok());
            if total.is_some_and(|t| t != j.have) {
                cx.sh.verbose("The remote server indicated it could not resume downloading. The local file will be overwritten.")?;
                j.resume = false;
                continue;
            }
        }
        if left > 0 && (r.status == 304 || (400..600).contains(&r.status)) {
            left -= 1;
            let mut wait = j.session().interval.get();
            if r.status == 429 {
                if let Some(n) = r.header("Retry-After").and_then(|v| v.parse().ok()) {
                    wait = n;
                }
            }
            cx.sh.verbose(&format!("Retrying after interval of {wait} seconds. Status code for previous attempt: {}", status_value(r.status).to_string_lossy()))?;
            drop(r);
            cx.sh.sleep(wait.max(0) as u64 * 1000)?;
            continue;
        }
        return Ok(r);
    }
}

fn pretty_error(text: &str, ct: Option<&str>) -> String {
    match ct {
        Some(t) if is_json(t) => {
            if let Some(v) = json::parse(text) {
                return format!("\r\n{}", v.pretty());
            }
        }
        Some(t) if is_xml(t) => {
            if let Some(n) = xml::parse(text) {
                let mut o = String::new();
                indent(&n, 0, &mut o);
                return format!("\r\n{}", o.trim_end());
            }
        }
        _ => {}
    }
    let mut o = String::new();
    let mut r = text;
    while let Some(i) = r.find('<') {
        let Some(e) = r[i..].find('>') else { break };
        o += &r[..i];
        r = &r[i + e + 1..];
    }
    o + r
}
fn indent(n: &Rc<xml::Node>, d: usize, o: &mut String) {
    let pad = "  ".repeat(d);
    for k in n.elems() {
        if k.elems().next().is_none() {
            *o += &format!("{pad}{}\r\n", k.outer());
        } else {
            let a: String = k.attrs.iter().map(|a| format!("\r\n{pad}  {}=\"{}\"", a.0, a.1)).collect();
            *o += &format!("{pad}<{}{a}>\r\n", k.name);
            indent(k, d + 1, o);
            *o += &format!("{pad}</{}>\r\n", k.name);
        }
    }
}

/// Reads the body with a progress display for slow transfers.
fn receive(cx: &mut Cx, j: &Job, r: &mut Resp, mut to: impl FnMut(&[u8]) -> std::io::Result<()>) -> R<()> {
    let start = std::time::Instant::now();
    let quiet = cx.sh.get_var("ProgressPreference").is_some_and(|p| p.to_str().eq_ignore_ascii_case("SilentlyContinue"));
    let (mut n, mut shown, mut last) = (0u64, false, start);
    let mut b = vec![0u8; 65536];
    let size = |n: u64| friendly(n).split(" (").next().unwrap_or("").to_string();
    let res = loop {
        match r.body.read(&mut b) {
            Ok(0) => break Ok(()),
            Ok(k) => {
                if let Err(e) = to(&b[..k]) {
                    break Err(Flow::Throw(Rc::new(rsh_core::error::io_error(&e, &j.out_path))));
                }
                n += k as u64;
                if !quiet && last.elapsed().as_millis() > 300 && start.elapsed().as_millis() > 1000 {
                    last = std::time::Instant::now();
                    shown = true;
                    let pct = r.length.filter(|l| *l > 0).map_or(-1, |l| (n * 100 / l) as i64);
                    cx.sh.host.progress("Web request status", &format!("Downloaded: {} of {}", size(n), r.length.map_or("???".into(), size)), pct);
                }
            }
            Err(e) => {
                let kind = match crate::sock::halt_of(&e) {
                    Some(crate::sock::Halt::Interrupt) => Kind::Interrupt,
                    Some(_) => Kind::ReadTimeout,
                    None => Kind::Io,
                };
                let f = Fail { kind, msg: "Error while copying content to a stream.".into(), inner: crate::sock::os_text(&e) };
                break Err(transfer_error(j, &f, &r.req));
            }
        }
    };
    if shown {
        cx.sh.host.clear_progress();
    }
    res
}

/// `rel` links of the `Link` header, resolved against the request.
fn relations(r: &Resp) -> Vec<(String, String)> {
    let mut o: Vec<(String, String)> = vec![];
    for (_, h) in r.headers.iter().filter(|h| h.0.eq_ignore_ascii_case("Link")) {
        for p in h.split('<').skip(1) {
            let Some((url, attrs)) = p.split_once('>') else { continue };
            let Some(rel) = attrs.trim_start().strip_prefix(';').and_then(|a| a.trim_start().strip_prefix("rel=")) else { continue };
            let rel = match rel.strip_prefix('"') {
                Some(q) => q.split('"').next().unwrap_or(""),
                None => rel.split([',', ';']).next().unwrap_or("").trim(),
            };
            if !url.is_empty() && !rel.is_empty() && !o.iter().any(|x| x.0.eq_ignore_ascii_case(rel)) {
                o.push((rel.into(), r.url.join(url).absolute_uri()));
            }
        }
    }
    o
}

fn run(cx: &mut Cx, rest: bool) -> R<()> {
    let mut uri = cx.args.val("Uri").to_string_lossy();
    if !UriObj::new(&uri).absolute {
        uri = format!("https://{uri}");
    }
    let u = UriObj::new(&uri);
    validate(cx, rest, &u)?;
    let mut j = prepare(cx, rest, &u)?;
    let follow = rest && cx.switch("FollowRelLink");
    let max = cx.int("MaximumFollowRelLink").unwrap_or(i32::MAX as i64);
    let mut n = 0;
    loop {
        if n > 0 {
            cx.sh.verbose(&format!("Following rel link {uri}"))?;
        }
        let mut r = respond(cx, &mut j, &uri, n > 0)?;
        let mut ok = r.ok();
        if j.resume && r.status == 416 {
            ok = true;
            cx.sh.verbose(&format!("The file will not be re-downloaded because the remote file is the same size as the OutFile: {}", j.out_file.as_deref().unwrap_or("")))?;
            j.out_file = None;
        }
        if !cx.switch("AllowInsecureRedirect") && r.url.scheme == "https" && r.header("Location").is_some_and(|l| l.to_ascii_lowercase().starts_with("http:")) {
            let e = j.record(Value::native(Exception::new("System.InvalidOperationException", "Operation is not valid due to the current state of the object.")), "InsecureRedirection", "InvalidOperation", ReqObj::of(&r.req, true));
            return Err(detail(e, "Cannot follow an insecure redirection by default. Reissue the command specifying the -AllowInsecureRedirect switch."));
        }
        if !ok && !cx.switch("SkipHttpErrorCheck") {
            let mut data = vec![];
            let _ = receive(cx, &j, &mut r, |b| {
                data.extend_from_slice(b);
                Ok(())
            });
            let (text, _) = decode(&r, &data);
            let ct = media_type(&r);
            let mut ex = Exception::new("Microsoft.PowerShell.Commands.HttpResponseException", &format!("Response status code does not indicate success: {} ({}).", r.status, r.reason));
            ex.props.push(("Response".into(), RespObj::of(&r, Rc::new(data), true)));
            ex.props.push(("StatusCode".into(), status_value(r.status)));
            let e = j.record(Value::native(ex), "WebCmdletWebResponseException", "InvalidOperation", ReqObj::of(&r.req, true));
            let t = pretty_error(&text, ct.as_deref());
            return Err(if t.is_empty() { Flow::Throw(Rc::new(e)) } else { detail(e, &t) });
        }
        if !rest || follow {
            j.rel = Some(relations(&r));
        }
        output(cx, &j, &mut r)?;
        if j.session().max_redirect.get() == 0 && is_redirect(r.status) {
            let e = j.record(Value::native(Exception::new("System.InvalidOperationException", "Operation is not valid due to the current state of the object.")), "MaximumRedirectExceeded", "InvalidOperation", ReqObj::of(&r.req, true));
            *e.details.borrow_mut() = Some("The maximum redirection count has been exceeded. To increase the number of redirections allowed, supply a higher value to the -MaximumRedirection parameter.".into());
            cx.error(e)?;
        }
        if !follow {
            return Ok(());
        }
        match j.rel.as_ref().and_then(|l| l.iter().find(|x| x.0.eq_ignore_ascii_case("next"))) {
            Some(x) => uri = x.1.clone(),
            None => return Ok(()),
        }
        n += 1;
        if n >= max {
            return Ok(());
        }
    }
}

/// Target file; a directory gets the last part of the address as file name.
fn target_file(j: &Job, r: &Resp) -> String {
    let p = std::path::Path::new(&j.out_path);
    if !p.is_dir() {
        return j.out_path.clone();
    }
    let seg = rsh_core::dotnet::unescape_uri(r.url.path.rsplit('/').next().unwrap_or(""), true);
    // The name comes from the server's address: never leave the folder.
    let name = seg.rsplit(['/', '\\', ':']).next().unwrap_or("").trim_matches('.');
    p.join(name).to_string_lossy().into_owned()
}

fn output(cx: &mut Cx, j: &Job, r: &mut Resp) -> R<()> {
    let save = j.out_file.is_some();
    let pipe = !save || cx.switch("PassThru");
    let path = if save { target_file(j, r) } else { String::new() };
    let mut file = None;
    if save {
        let mut o = std::fs::OpenOptions::new();
        if j.resume && r.status == 206 { o.append(true).create(true) } else { o.write(true).create(true).truncate(true) };
        cx.sh.verbose(&format!("File Name: {}", std::path::Path::new(&path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()))?;
        file = Some(std::io::BufWriter::with_capacity(1 << 17, rsh_core::error::io(o.open(&path), &path)?));
    }
    let mut data = Vec::with_capacity(if pipe { r.length.unwrap_or(0).min(1 << 26) as usize } else { 0 });
    receive(cx, j, r, |b| {
        if pipe {
            data.extend_from_slice(b);
        }
        file.as_mut().map_or(Ok(()), |f| f.write_all(b))
    })?;
    if let Some(mut f) = file {
        rsh_core::error::io(f.flush(), &path)?;
    }
    if pipe && !j.rest {
        let data = Rc::new(data);
        let mut rel = PsHash::new(HashKind::Dictionary);
        rel.ci = true;
        rel.kv = Some(Box::new((Ty::String, Ty::String)));
        for (k, v) in j.rel.iter().flatten() {
            rel.set_str(k, Value::str(v));
        }
        let mut head = format!("HTTP/{}.{} {} {}\r\n", r.version.0, r.version.1, r.status, status_value(r.status).to_string_lossy());
        for (k, v) in group(&r.headers, false).into_iter().chain(group(&r.headers, true)) {
            for x in v {
                head += &format!("{k}: {x}\r\n");
            }
        }
        head += "\r\n";
        let text = is_text(media_type(r).as_deref()).then(|| {
            let (t, e) = decode(r, &data);
            (Rc::from(t), e)
        });
        let o = WebResponse {
            base: RespObj::of(r, data.clone(), true),
            status: r.status,
            stream: Value::native(Stream::memory(data.to_vec())),
            data,
            text,
            head,
            headers: header_table(&r.headers),
            relation: Value::hash(rel),
            out_file: if save { Value::str(&path) } else { Value::Null },
            links: OnceCell::new(),
            images: OnceCell::new(),
            inputs: OnceCell::new(),
        };
        cx.write(Value::native(o))?;
    } else if pipe {
        rest_output(cx, r, &data)?;
    }
    if j.rest {
        if let Some(v) = cx.str("StatusCodeVariable") {
            cx.sh.set_var(&v, Value::Int(r.status as i32))?;
        }
        if let Some(v) = cx.str("ResponseHeadersVariable") {
            cx.sh.set_var(&v, header_table(&r.headers))?;
        }
    }
    Ok(())
}

fn rest_output(cx: &mut Cx, r: &Resp, data: &[u8]) -> R<()> {
    let (text, enc) = decode(r, data);
    let (w, n, cp) = enc.name();
    cx.sh.debug(&format!("WebResponse content encoding: {w} ({n}) CodePage: {cp}"))?;
    let t = text.trim_start_matches('\u{feff}').trim_start();
    if t.starts_with('<') {
        let root = xml::parse(&text).and_then(|d| d.elems().next().map(|e| e.name.to_ascii_lowercase()));
        match root.as_deref() {
            Some("rss" | "feed" | "rdf:rdf") => {
                if let Some(doc) = xml::document(cx.sh, &text) {
                    for n in ["item", "entry"] {
                        let l = cx.sh.call_member(&doc, "GetElementsByTagName", &[Value::str(n)])?;
                        cx.write_all(l.to_vec())?;
                    }
                    return Ok(());
                }
            }
            Some(_) => {
                if let Some(doc) = xml::document(cx.sh, &text) {
                    return cx.write(doc);
                }
            }
            None => {}
        }
    }
    match json::parse(&text) {
        Some(v) => cx.write(v.to_value()),
        None => cx.write(Value::string(text)),
    }
}

pub fn construct(ty: &str, a: &[Value]) -> Option<Value> {
    Some(match ty {
        "Microsoft.PowerShell.Commands.WebRequestSession" => Value::native(Session::default()),
        "System.Net.WebProxy" => {
            let v = a.first().cloned().unwrap_or(Value::Null);
            let v = if a.get(1).is_some_and(|p| p.is_number()) { Value::string(format!("{}:{}", s(a, 0), s(a, 1))) } else { v };
            web_proxy(v, a.get(3).cloned().unwrap_or(Value::Null), false)
        }
        _ => return None,
    })
}

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("invoke-webrequest", CmdletEntry::Proc(|cx| run(cx, false))), ("invoke-restmethod", CmdletEntry::Proc(|cx| run(cx, true)))]);
    rsh_core::format::register_views(VIEWS);
}
