//! A compact HTTP/1.1 client: connection reuse, proxies, cookies, redirects,
//! authentication and transparent gzip/deflate.

use crate::auth::{self, Login, Sspi};
use crate::cookies::Jar;
use crate::sock::*;
use rsh_core::dotnet::UriObj;
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Error, Read, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub type Headers = Vec<(String, String)>;

pub fn header<'a>(h: &'a Headers, n: &str) -> Option<&'a str> {
    h.iter().find(|x| x.0.eq_ignore_ascii_case(n)).map(|x| x.1.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Resolve,
    Connect,
    Tls,
    /// The headers did not arrive in time.
    Timeout,
    ReadTimeout,
    Interrupt,
    Io,
    Protocol,
}

#[derive(Debug, Clone)]
pub struct Fail {
    pub kind: Kind,
    pub msg: String,
    /// Text of the inner exception.
    pub inner: String,
}
pub type Hr<T> = Result<T, Fail>;

fn fail<T>(kind: Kind, msg: impl Into<String>, inner: impl Into<String>) -> Hr<T> {
    Err(Fail { kind, msg: msg.into(), inner: inner.into() })
}
fn io_fail(e: &Error, what: &str) -> Fail {
    let kind = match halt_of(e) {
        Some(Halt::Interrupt) => Kind::Interrupt,
        Some(Halt::Timeout) => Kind::Timeout,
        Some(Halt::ReadTimeout) => Kind::ReadTimeout,
        None => Kind::Io,
    };
    Fail { kind, msg: what.into(), inner: os_text(e) }
}

#[derive(Clone)]
pub enum Body {
    Bytes(Rc<Vec<u8>>),
    File(String),
}
impl Body {
    pub fn len(&self) -> u64 {
        match self {
            Body::Bytes(b) => b.len() as u64,
            Body::File(p) => std::fs::metadata(p).map_or(0, |m| m.len()),
        }
    }
}

#[derive(Clone)]
pub struct Content {
    pub headers: Headers,
    pub body: Body,
}

#[derive(Clone)]
pub struct Req {
    pub method: String,
    pub url: Rc<UriObj>,
    pub headers: Headers,
    pub content: Option<Content>,
    pub chunked: bool,
    /// Keep the method when a redirect would normally switch to GET.
    pub keep_method: bool,
    /// Keep `Authorization` across redirects.
    pub keep_auth: bool,
    pub insecure_redirect: bool,
}
impl Req {
    pub fn new(method: &str, url: &str) -> Req {
        Req { method: method.into(), url: Rc::new(UriObj::new(url)), headers: vec![], content: None, chunked: false, keep_method: false, keep_auth: false, insecure_redirect: false }
    }
    pub fn with(mut self, k: &str, v: &str) -> Req {
        self.headers.push((k.into(), v.into()));
        self
    }
}

#[derive(Clone, Default)]
pub enum Proxy {
    /// Environment variables, then the system settings.
    #[default]
    System,
    Off,
    Fixed(Rc<UriObj>),
}

#[derive(Clone, Default)]
pub struct Opts {
    pub proxy: Proxy,
    pub proxy_login: Option<Login>,
    pub proxy_default_login: bool,
    pub login: Option<Login>,
    pub default_login: bool,
    pub tls: TlsOpts,
    /// Until the headers arrive.
    pub timeout: Option<Duration>,
    /// Between two pieces of the body.
    pub read_timeout: Option<Duration>,
    pub max_redirects: usize,
    pub decompress: bool,
}

// ---- connections ------------------------------------------------------------

pub struct Conn {
    s: Stream,
    buf: Vec<u8>,
    pos: usize,
    key: String,
    reused: bool,
    idle_since: Instant,
    /// Carries a signed-in identity and must not serve other requests.
    private: bool,
}

impl Conn {
    fn fill(&mut self) -> std::io::Result<usize> {
        if self.pos == self.buf.len() {
            self.buf.resize(32768, 0);
            self.pos = 0;
            match self.s.read(&mut self.buf) {
                Ok(n) => self.buf.truncate(n),
                Err(e) => {
                    self.buf.clear();
                    return Err(e);
                }
            }
        }
        Ok(self.buf.len() - self.pos)
    }
    fn take(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.fill()?.min(b.len());
        b[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
    /// A line without its terminator; `None` at the end of the stream.
    fn line(&mut self) -> std::io::Result<Option<String>> {
        let mut v = Vec::new();
        loop {
            if self.fill()? == 0 {
                return if v.is_empty() { Ok(None) } else { Err(Error::other("The response ended prematurely.")) };
            }
            let d = &self.buf[self.pos..];
            match d.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    v.extend_from_slice(&d[..i]);
                    self.pos += i + 1;
                    if v.last() == Some(&b'\r') {
                        v.pop();
                    }
                    // Header bytes are Latin-1 unless they form valid UTF-8.
                    return Ok(Some(String::from_utf8(v).unwrap_or_else(|e| e.into_bytes().iter().map(|b| *b as char).collect())));
                }
                None => {
                    v.extend_from_slice(d);
                    self.pos = self.buf.len();
                    if v.len() > 1 << 20 {
                        return Err(Error::other("The HTTP response headers length exceeded the set limit."));
                    }
                }
            }
        }
    }
}

/// Idle connections, shared by all requests of a session.
#[derive(Default)]
pub struct Pool(RefCell<Vec<Conn>>);
impl Pool {
    fn get(&self, key: &str) -> Option<Conn> {
        let mut p = self.0.borrow_mut();
        p.retain(|c| c.idle_since.elapsed() < Duration::from_secs(60));
        while let Some(i) = p.iter().rposition(|c| c.key == key) {
            let mut c = p.remove(i);
            if !c.s.stale() {
                c.reused = true;
                return Some(c);
            }
        }
        None
    }
    fn put(&self, mut c: Conn) {
        if !c.private && c.pos == c.buf.len() {
            c.idle_since = Instant::now();
            let mut p = self.0.borrow_mut();
            if p.len() > 7 {
                p.remove(0);
            }
            p.push(c);
        }
    }
}

// ---- bodies -----------------------------------------------------------------

enum Mode {
    Len(u64),
    /// Bytes left in the current chunk.
    Chunk(u64),
    Close,
    Done,
}

struct Raw {
    conn: Option<Conn>,
    mode: Mode,
    keep: bool,
    pool: Rc<Pool>,
    trailers: Rc<RefCell<Headers>>,
}
impl Raw {
    fn finish(&mut self) {
        self.mode = Mode::Done;
        // A signed-in connection stays with its conversation.
        if self.conn.as_ref().is_some_and(|c| c.private) {
            return;
        }
        if let Some(c) = self.conn.take() {
            if self.keep {
                self.pool.put(c);
            }
        }
    }
}
impl Read for Raw {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let early = || Err(Error::other("The response ended prematurely."));
        if b.is_empty() {
            return Ok(0);
        }
        let Some(c) = &mut self.conn else { return Ok(0) };
        match &mut self.mode {
            Mode::Done => Ok(0),
            Mode::Close => {
                let n = c.take(b)?;
                if n == 0 {
                    self.keep = false;
                    self.finish();
                }
                Ok(n)
            }
            Mode::Len(left) => {
                let max = (*left).min(b.len() as u64) as usize;
                let n = c.take(&mut b[..max])?;
                if n == 0 {
                    return early();
                }
                *left -= n as u64;
                if *left == 0 {
                    self.finish();
                }
                Ok(n)
            }
            Mode::Chunk(left) => {
                if *left == 0 {
                    let mut l = c.line()?;
                    if l.as_deref() == Some("") {
                        l = c.line()?;
                    }
                    let Some(l) = l else { return early() };
                    let Ok(n) = u64::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16) else {
                        return Err(Error::other("Received an invalid chunk header."));
                    };
                    if n == 0 {
                        while let Some(l) = c.line()? {
                            match l.split_once(':') {
                                Some((k, v)) => self.trailers.borrow_mut().push((k.trim().into(), v.trim().into())),
                                None => break,
                            }
                        }
                        self.finish();
                        return Ok(0);
                    }
                    *left = n;
                }
                let max = (*left).min(b.len() as u64) as usize;
                let n = c.take(&mut b[..max])?;
                if n == 0 {
                    return early();
                }
                *left -= n as u64;
                Ok(n)
            }
        }
    }
}

enum Dec {
    Plain(Raw),
    Gz(Box<flate2::bufread::MultiGzDecoder<BufReader<Raw>>>),
    Zlib(Box<flate2::bufread::ZlibDecoder<BufReader<Raw>>>),
    Deflate(Box<flate2::bufread::DeflateDecoder<BufReader<Raw>>>),
}
pub struct BodyStream(Dec);
impl Read for BodyStream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Dec::Plain(r) => r.read(b),
            Dec::Gz(r) => r.read(b),
            Dec::Zlib(r) => r.read(b),
            Dec::Deflate(r) => r.read(b),
        }
    }
}

pub struct Resp {
    pub status: u16,
    pub reason: String,
    pub version: (u8, u8),
    pub headers: Headers,
    pub trailers: Rc<RefCell<Headers>>,
    pub url: Rc<UriObj>,
    /// The request as finally sent, after redirects.
    pub req: Rc<Req>,
    pub body: BodyStream,
    /// Length announced by the server, unless it was compressed.
    pub length: Option<u64>,
}
impl Resp {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn header(&self, n: &str) -> Option<&str> {
        header(&self.headers, n)
    }
    pub fn read_all(&mut self) -> Hr<Vec<u8>> {
        let mut v = Vec::with_capacity(self.length.unwrap_or(4096).min(1 << 24) as usize);
        self.body.read_to_end(&mut v).map_err(|e| io_fail(&e, "Error while copying content to a stream."))?;
        Ok(v)
    }
}

pub fn is_redirect(s: u16) -> bool {
    matches!(s, 300 | 301 | 302 | 303 | 307 | 308)
}

// ---- proxy settings ---------------------------------------------------------

fn bypass(host: &str, rules: &str) -> bool {
    let h = host.to_ascii_lowercase();
    rules.split([';', ',', ' ']).map(|r| r.trim().to_ascii_lowercase()).filter(|r| !r.is_empty()).any(|r| match r.as_str() {
        "<local>" => !h.contains('.'),
        "*" => true,
        r if r.contains('*') => rsh_core::text::wild_match(r, &h),
        r => h == r || h.ends_with(&format!(".{}", r.trim_start_matches('.'))),
    })
}

fn system_proxy(u: &UriObj) -> Option<Rc<UriObj>> {
    let local = u.host == "localhost" || u.host == "[::1]" || u.host.starts_with("127.");
    let parse = |p: &str| {
        let p = p.trim();
        (!p.is_empty()).then(|| Rc::new(UriObj::new(&if p.contains("://") { p.to_string() } else { format!("http://{p}") })))
    };
    let var = |n: &str| std::env::var(n).or_else(|_| std::env::var(n.to_uppercase())).ok().filter(|v| !v.is_empty());
    if let Some(p) = var(&format!("{}_proxy", u.scheme)).or_else(|| var("all_proxy")) {
        if local || var("no_proxy").is_some_and(|r| bypass(&u.host, &r)) {
            return None;
        }
        return parse(&p);
    }
    #[cfg(windows)]
    {
        use rsh_core::provider::registry::{Key, RegData};
        let k = Key::open(r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Internet Settings", false).ok()?;
        if local || !matches!(k.get("ProxyEnable"), Some(RegData::Dword(1))) {
            return None;
        }
        let text = |n: &str| k.get(n).map(|d| d.value(false).to_string_lossy()).unwrap_or_default();
        if bypass(&u.host, &text("ProxyOverride")) {
            return None;
        }
        let all = text("ProxyServer");
        // Either one proxy for everything or `http=a:1;https=b:2`.
        if all.contains('=') {
            return all.split(';').find_map(|p| p.split_once('=').filter(|x| x.0.trim().eq_ignore_ascii_case(&u.scheme))).and_then(|x| parse(x.1));
        }
        parse(&all)
    }
    #[cfg(not(windows))]
    None
}

// ---- requests ---------------------------------------------------------------

pub struct Client {
    pub pool: Rc<Pool>,
    pub jar: Option<Rc<Jar>>,
    pub opts: Opts,
    pub ctl: Rc<Ctl>,
}

fn host_header(u: &UriObj) -> String {
    u.authority()
}

impl Client {
    pub fn new(sh: &mut rsh_core::interp::Shell) -> Client {
        Client { pool: sh.ext.get::<Rc<Pool>>("net.pool").as_ref().clone(), jar: None, opts: Opts { max_redirects: 50, decompress: true, ..Default::default() }, ctl: Rc::new(Ctl::of(sh)) }
    }

    fn proxy_for(&self, u: &UriObj) -> Option<Rc<UriObj>> {
        match &self.opts.proxy {
            Proxy::System => system_proxy(u),
            Proxy::Off => None,
            // Loopback targets are always reached directly.
            Proxy::Fixed(p) => {
                let h = u.host.trim_matches(['[', ']']);
                let local = h.eq_ignore_ascii_case("localhost") || h.parse::<std::net::IpAddr>().is_ok_and(|i| i.is_loopback());
                (!local).then(|| p.clone())
            }
        }
    }

    fn open(&self, u: &UriObj, proxy: Option<&Rc<UriObj>>) -> Hr<Conn> {
        let tls = u.scheme == "https";
        let o = &self.opts.tls;
        #[cfg(windows)]
        let cert = o.client_cert.as_ref().and_then(|c| c.fingerprint(schannel::cert_context::HashAlgorithm::sha1()).ok()).map(|h| auth::hex(&h)).unwrap_or_default();
        #[cfg(not(windows))]
        let cert = "";
        // A plain request through a proxy can share one connection for all hosts.
        let key = match proxy {
            Some(p) if !tls => format!("proxy {}", p.authority()),
            p => format!("{}://{}:{} {} {} {} {cert}", u.scheme, u.host, u.port, p.map_or(String::new(), |p| p.authority()), o.insecure, o.protocols),
        };
        if let Some(mut c) = self.pool.get(&key) {
            c.s.set_ctl(&self.ctl);
            return Ok(c);
        }
        let (host, port) = match proxy {
            Some(p) => (p.host.as_str(), p.port),
            None => (u.host.as_str(), u.port),
        };
        let shown = format!("{}:{port}", host.trim_matches(['[', ']']));
        let s = match connect(host, port as u16, &self.ctl) {
            Ok(s) => s,
            Err(ConnectError::Resolve(e)) => {
                let t = os_text(&e);
                return fail(Kind::Resolve, format!("{t} ({shown})"), t);
            }
            Err(ConnectError::Connect(e)) => {
                if halt_of(&e).is_some() {
                    return Err(io_fail(&e, "A task was canceled."));
                }
                let t = os_text(&e);
                return fail(Kind::Connect, format!("{t} ({shown})"), t);
            }
        };
        let sock = Sock::new(s, self.ctl.clone()).map_err(|e| io_fail(&e, "An error occurred while sending the request."))?;
        let mut c = Conn { s: Stream::Plain(sock), buf: vec![], pos: 0, key, reused: false, idle_since: Instant::now(), private: false };
        if tls {
            if let Some(p) = proxy {
                self.tunnel(&mut c, u, p)?;
            }
            c.s = match c.s.tls(&u.host, &self.opts.tls) {
                Ok(s) => s,
                Err(e) if halt_of(&e).is_some() => return Err(io_fail(&e, "A task was canceled.")),
                Err(e) => return fail(Kind::Tls, "The SSL connection could not be established, see inner exception.", os_text(&e)),
            };
        }
        Ok(c)
    }

    /// `CONNECT` through a proxy for encrypted requests.
    fn tunnel(&self, c: &mut Conn, u: &UriObj, _p: &UriObj) -> Hr<()> {
        let target = format!("{}:{}", u.host, u.port);
        let mut talk = Talk::new(self.opts.proxy_login.as_ref(), self.opts.proxy_default_login);
        let mut extra = None;
        loop {
            let mut h = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
            if let Some(a) = extra.take() {
                h += &format!("Proxy-Authorization: {a}\r\n");
            }
            h += "\r\n";
            let e = |e: Error| io_fail(&e, "An error occurred while sending the request.");
            c.s.write_all(h.as_bytes()).and_then(|_| c.s.flush()).map_err(e)?;
            let head = read_head(c)?;
            if head.status == 200 {
                return Ok(());
            }
            let next = (head.status == 407).then(|| talk.answer(&head.headers, "Proxy-Authenticate", "CONNECT", &target, &u.host)).flatten();
            let n = header(&head.headers, "Content-Length").and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            for _ in 0..n {
                c.take(&mut [0]).map_err(e)?;
            }
            match next {
                Some(a) => extra = Some(a),
                None => return fail(Kind::Protocol, format!("The proxy tunnel request to proxy failed with status code '{}'.", head.status), ""),
            }
        }
    }

    /// Sends a request once and reads the response headers.
    fn exchange(&self, q: &Req, c: &mut Conn, proxy: Option<&Rc<UriObj>>, auth: &Headers) -> Hr<Head> {
        let u = &q.url;
        let target = format!("{}{}", if u.path.is_empty() { "/" } else { &u.path }, u.query);
        let full = proxy.is_some() && u.scheme == "http";
        let mut h = String::with_capacity(512);
        h += &format!("{} {}{target} HTTP/1.1\r\n", q.method, if full { format!("http://{}", host_header(u)) } else { String::new() });
        if header(&q.headers, "Host").is_none() {
            h += &format!("Host: {}\r\n", host_header(u));
        }
        let mut put = |k: &str, v: &str| {
            // A line break inside a value would smuggle in further headers.
            h += k;
            h += ": ";
            h.extend(v.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }));
            h += "\r\n";
        };
        for (k, v) in q.headers.iter().filter(|x| !auth.iter().any(|a| a.0.eq_ignore_ascii_case(&x.0))) {
            put(k, v);
        }
        for (k, v) in auth {
            put(k, v);
        }
        if q.chunked && header(&q.headers, "Transfer-Encoding").is_none() {
            put("Transfer-Encoding", "chunked");
        }
        if self.opts.decompress && header(&q.headers, "Accept-Encoding").is_none() {
            put("Accept-Encoding", "gzip, deflate");
        }
        if let Some(j) = self.jar.as_ref().map(|j| j.header(u)).filter(|c| !c.is_empty()) {
            match header(&q.headers, "Cookie") {
                Some(_) => {}
                None => put("Cookie", &j),
            }
        }
        if let Some(b) = &q.content {
            for (k, v) in &b.headers {
                if !k.eq_ignore_ascii_case("Content-Length") {
                    put(k, v);
                }
            }
            if !q.chunked {
                put("Content-Length", &b.body.len().to_string());
            }
        }
        h += "\r\n";
        let bad = |e: Error| io_fail(&e, "An error occurred while sending the request.");
        let mut first = h.into_bytes();
        match q.content.as_ref().map(|b| &b.body) {
            Some(Body::Bytes(b)) => {
                if q.chunked {
                    if !b.is_empty() {
                        first.extend_from_slice(format!("{:X}\r\n", b.len()).as_bytes());
                        first.extend_from_slice(b);
                        first.extend_from_slice(b"\r\n");
                    }
                    first.extend_from_slice(b"0\r\n\r\n");
                    c.s.write_all(&first).map_err(bad)?;
                } else if b.len() < 16384 {
                    first.extend_from_slice(b);
                    c.s.write_all(&first).map_err(bad)?;
                } else {
                    c.s.write_all(&first).and_then(|_| c.s.write_all(b)).map_err(bad)?;
                }
            }
            Some(Body::File(p)) => {
                c.s.write_all(&first).map_err(bad)?;
                let mut f = std::fs::File::open(p).map_err(bad)?;
                let mut left = q.content.as_ref().unwrap().body.len();
                let mut b = vec![0u8; 65536];
                loop {
                    let n = f.read(&mut b).map_err(bad)?;
                    let n = if q.chunked { n } else { n.min(left as usize) };
                    if n == 0 {
                        break;
                    }
                    left = left.saturating_sub(n as u64);
                    if q.chunked {
                        c.s.write_all(format!("{n:X}\r\n").as_bytes()).map_err(bad)?;
                    }
                    c.s.write_all(&b[..n]).map_err(bad)?;
                    if q.chunked {
                        c.s.write_all(b"\r\n").map_err(bad)?;
                    }
                }
                if q.chunked {
                    c.s.write_all(b"0\r\n\r\n").map_err(bad)?;
                }
            }
            None => c.s.write_all(&first).map_err(bad)?,
        }
        c.s.flush().map_err(bad)?;
        loop {
            let head = read_head(c)?;
            // Skip interim answers such as `100 Continue`.
            if head.status >= 200 || head.status == 101 {
                return Ok(head);
            }
        }
    }

    /// One request without following redirects.
    pub fn send_one(&self, q: &Rc<Req>) -> Hr<Resp> {
        if !matches!(q.url.scheme.as_str(), "http" | "https") {
            return fail(Kind::Protocol, format!("The '{}' scheme is not supported.", q.url.scheme), "");
        }
        self.ctl.deadline.set(self.opts.timeout.map(|t| Instant::now() + t));
        self.ctl.per_read.set(None);
        let proxy = self.proxy_for(&q.url);
        let mut web = Talk::new(self.opts.login.as_ref(), self.opts.default_login);
        let mut prx = Talk::new(self.opts.proxy_login.as_ref(), self.opts.proxy_default_login);
        let mut auth: Headers = vec![];
        let mut held: Option<Conn> = None;
        let target = format!("{}{}", q.url.path, q.url.query);
        loop {
            let mut c = match held.take() {
                Some(c) => c,
                None => self.open(&q.url, proxy.as_ref())?,
            };
            let head = match self.exchange(q, &mut c, proxy.as_ref(), &auth) {
                // The server dropped an idle connection: try again on a new one.
                Err(e) if c.reused && e.kind == Kind::Io => {
                    self.pool.0.borrow_mut().retain(|x| x.key != c.key);
                    continue;
                }
                r => r?,
            };
            if let Some(j) = &self.jar {
                for (_, v) in head.headers.iter().filter(|x| x.0.eq_ignore_ascii_case("Set-Cookie")) {
                    j.receive(&q.url, v);
                }
            }
            let answer = match head.status {
                401 => web.answer(&head.headers, "WWW-Authenticate", &q.method, &target, &q.url.host).map(|a| ("Authorization", a)),
                407 => prx.answer(&head.headers, "Proxy-Authenticate", &q.method, &target, proxy.as_ref().map_or("", |p| &p.host)).map(|a| ("Proxy-Authorization", a)),
                _ => None,
            };
            c.private |= web.bound || prx.bound;
            if answer.is_some() {
                // Multi-step schemes need the same connection for every step.
                c.private = c.private || web.sspi.is_some() || prx.sspi.is_some();
            }
            let resp = self.wrap(q, head, c);
            let Some((k, a)) = answer else {
                return Ok(resp);
            };
            auth.retain(|x| x.0 != k);
            auth.push((k.into(), a));
            held = resp.drain();
        }
    }

    fn wrap(&self, q: &Rc<Req>, mut head: Head, c: Conn) -> Resp {
        let none = q.method.eq_ignore_ascii_case("HEAD") || matches!(head.status, 101 | 204 | 304);
        let conn = header(&head.headers, "Connection").unwrap_or("").to_ascii_lowercase();
        let mut keep = if head.version == (1, 0) { conn.contains("keep-alive") } else { !conn.contains("close") };
        if header(&q.headers, "Connection").is_some_and(|c| c.eq_ignore_ascii_case("close")) {
            keep = false;
        }
        let chunked = header(&head.headers, "Transfer-Encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked"));
        let len = header(&head.headers, "Content-Length").and_then(|n| n.parse::<u64>().ok());
        let mode = match (none, chunked, len) {
            (true, ..) | (_, false, Some(0)) => Mode::Done,
            (_, true, _) => Mode::Chunk(0),
            (_, _, Some(n)) => Mode::Len(n),
            _ => Mode::Close,
        };
        let trailers = Rc::new(RefCell::new(vec![]));
        let mut raw = Raw { conn: Some(c), mode, keep, pool: self.pool.clone(), trailers: trailers.clone() };
        if matches!(raw.mode, Mode::Done) {
            raw.finish();
        }
        let enc = header(&head.headers, "Content-Encoding").unwrap_or("").trim().to_ascii_lowercase();
        let packed = self.opts.decompress && !none && matches!(enc.as_str(), "gzip" | "x-gzip" | "deflate") && !matches!(raw.mode, Mode::Done);
        let body = if !packed {
            Dec::Plain(raw)
        } else {
            head.headers.retain(|h| !h.0.eq_ignore_ascii_case("Content-Encoding") && !h.0.eq_ignore_ascii_case("Content-Length"));
            let mut r = BufReader::new(raw);
            if enc != "deflate" {
                Dec::Gz(Box::new(flate2::bufread::MultiGzDecoder::new(r)))
            } else if r.fill_buf().ok().and_then(|b| b.first()).is_some_and(|b| b & 15 == 8) {
                Dec::Zlib(Box::new(flate2::bufread::ZlibDecoder::new(r)))
            } else {
                Dec::Deflate(Box::new(flate2::bufread::DeflateDecoder::new(r)))
            }
        };
        self.ctl.deadline.set(None);
        self.ctl.per_read.set(self.opts.read_timeout);
        Resp { status: head.status, reason: head.reason, version: head.version, headers: head.headers, trailers, url: q.url.clone(), req: q.clone(), body: BodyStream(body), length: if packed { None } else { len } }
    }

    /// Sends a request and follows redirects.
    pub fn send(&self, q: Req) -> Hr<Resp> {
        let mut q = Rc::new(q);
        let mut left = self.opts.max_redirects;
        loop {
            let r = self.send_one(&q)?;
            let Some(loc) = r.header("Location").filter(|_| is_redirect(r.status) && left > 0) else { return Ok(r) };
            let mut to = q.url.join(loc);
            if to.fragment.is_empty() {
                to.fragment = q.url.fragment.clone();
            }
            if !matches!(to.scheme.as_str(), "http" | "https") || (q.url.scheme == "https" && to.scheme == "http" && !q.insecure_redirect) {
                return Ok(r);
            }
            left -= 1;
            let mut n = (*q).clone();
            let post = n.method.eq_ignore_ascii_case("POST");
            let get = match r.status {
                300..=302 => post,
                303 => !matches!(n.method.to_ascii_uppercase().as_str(), "GET" | "HEAD"),
                _ => false,
            };
            if get && !n.keep_method {
                n.method = "GET".into();
                n.content = None;
                n.chunked = false;
            }
            if !n.keep_auth {
                n.headers.retain(|h| !h.0.eq_ignore_ascii_case("Authorization"));
            }
            n.headers.retain(|h| !h.0.eq_ignore_ascii_case("Host"));
            n.url = Rc::new(to);
            r.drain();
            q = Rc::new(n);
        }
    }
}

impl Resp {
    /// Reads a short remainder so that the connection can be used again.
    /// Returns the connection when it is bound to a signed-in conversation.
    fn drain(self) -> Option<Conn> {
        let mut r = match self.body.0 {
            Dec::Plain(r) => r,
            Dec::Gz(r) => r.into_inner().into_inner(),
            Dec::Zlib(r) => r.into_inner().into_inner(),
            Dec::Deflate(r) => r.into_inner().into_inner(),
        };
        let mut b = [0u8; 4096];
        for _ in 0..64 {
            if !matches!(r.read(&mut b), Ok(n) if n > 0) {
                break;
            }
        }
        if r.keep && matches!(r.mode, Mode::Done) { r.conn.take() } else { None }
    }
}

struct Head {
    status: u16,
    reason: String,
    version: (u8, u8),
    headers: Headers,
}

fn read_head(c: &mut Conn) -> Hr<Head> {
    let bad = |e: Error| io_fail(&e, "An error occurred while sending the request.");
    let ended = || fail(Kind::Io, "An error occurred while sending the request.", "The response ended prematurely. (ResponseEnded)");
    let Some(l) = c.line().map_err(bad)? else { return ended() };
    let mut p = l.splitn(3, ' ');
    let (v, s) = (p.next().unwrap_or(""), p.next().and_then(|s| s.parse::<u16>().ok()));
    let (Some(v), Some(status)) = (v.strip_prefix("HTTP/"), s) else {
        return fail(Kind::Protocol, "An error occurred while sending the request.", format!("Received an invalid status line: '{}'.", l.chars().take(80).collect::<String>()));
    };
    let (a, b) = v.split_once('.').unwrap_or((v, "0"));
    let mut headers: Headers = vec![];
    loop {
        let Some(l) = c.line().map_err(bad)? else { return ended() };
        if l.is_empty() {
            break;
        }
        if l.starts_with([' ', '\t']) {
            // Folded continuation of the previous header.
            if let Some(h) = headers.last_mut() {
                h.1 = format!("{} {}", h.1, l.trim());
            }
        } else if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().into(), v.trim().into()));
        }
    }
    Ok(Head { status, reason: p.next().unwrap_or("").trim().into(), version: (a.parse().unwrap_or(1), b.parse().unwrap_or(1)), headers })
}

/// State of one authentication conversation.
struct Talk {
    login: Option<Login>,
    default: bool,
    tried: bool,
    sspi: Option<Sspi>,
    /// The connection itself is signed in.
    bound: bool,
}
impl Talk {
    fn new(l: Option<&Login>, default: bool) -> Talk {
        Talk { login: l.cloned(), default, tried: false, sspi: None, bound: false }
    }
    /// The next `Authorization` value, or `None` to give up.
    fn answer(&mut self, h: &Headers, name: &str, method: &str, uri: &str, host: &str) -> Option<String> {
        if self.login.is_none() && !self.default {
            return None;
        }
        let ch: Vec<_> = h.iter().filter(|x| x.0.eq_ignore_ascii_case(name)).map(|x| (auth::parse_challenge(&x.1), x.1.as_str())).collect();
        for scheme in ["negotiate", "ntlm"] {
            let Some((_, raw)) = ch.iter().find(|c| c.0 .0 == scheme) else { continue };
            let token = raw.split_once(' ').map_or("", |x| x.1.trim());
            if self.sspi.is_none() {
                if self.tried {
                    return None;
                }
                self.sspi = Sspi::new(if scheme == "ntlm" { "NTLM" } else { "Negotiate" }, host, self.login.as_ref());
            } else if token.is_empty() {
                return None;
            }
            self.tried = true;
            if let Some(t) = self.sspi.as_mut().and_then(|s| s.step(token)) {
                self.bound = true;
                return Some(format!("{} {t}", if scheme == "ntlm" { "NTLM" } else { "Negotiate" }));
            }
        }
        if std::mem::replace(&mut self.tried, true) {
            return None;
        }
        let l = self.login.as_ref()?;
        if let Some((c, _)) = ch.iter().find(|c| c.0 .0 == "digest") {
            if let Some(a) = auth::digest(l, &c.1, method, uri) {
                return Some(a);
            }
        }
        ch.iter().any(|c| c.0 .0 == "basic").then(|| auth::basic(l))
    }
}

