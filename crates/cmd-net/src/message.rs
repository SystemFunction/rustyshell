//! `System.Net.Http` message objects: headers, contents, requests, responses
//! and finished tasks.

use crate::http::{header, Body, Content, Fail, Headers, Kind, Req, Resp};
use rsh_core::dotnet::{bytes, names, s, EncodingObj, Stream, UriObj, VersionObj};
use rsh_core::encoding::Enc;
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::types::{enum_int, Ty};
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

/// Encoding by charset label.
pub fn charset(n: &str) -> Option<Enc> {
    let l = n.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    if let Some(k) = l.strip_prefix("iso-8859-").and_then(|x| x.parse::<u32>().ok()) {
        return Some(if k == 1 { Enc::Latin1 } else { Enc::Cp(28590 + k) });
    }
    Some(Enc::Cp(match l.as_str() {
        "" | "default" | "string" | "unknown" => return None,
        "shift_jis" | "sjis" | "shift-jis" => 932,
        "gb2312" | "gbk" => 936,
        "gb18030" => 54936,
        "big5" => 950,
        "euc-jp" => 20932,
        "euc-kr" | "ks_c_5601-1987" => 949,
        "koi8-r" => 20866,
        "koi8-u" => 21866,
        _ => return Enc::parse(&l),
    }))
}

const CONTENT: [&str; 11] =
    ["Allow", "Content-Disposition", "Content-Encoding", "Content-Language", "Content-Length", "Content-Location", "Content-MD5", "Content-Range", "Content-Type", "Expires", "Last-Modified"];
pub fn is_content_header(n: &str) -> bool {
    CONTENT.iter().any(|c| c.eq_ignore_ascii_case(n))
}

/// Splits at `sep` outside of quotes and comments.
fn split(v: &str, sep: char) -> Vec<String> {
    let (mut o, mut cur, mut q, mut depth) = (vec![], String::new(), false, 0);
    for c in v.chars() {
        match c {
            '"' => q = !q,
            '(' if !q => depth += 1,
            ')' if !q => depth -= 1,
            c if c == sep && !q && depth <= 0 => {
                o.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    o.push(cur);
    o.into_iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// The values .NET reports for a header after parsing it.
pub fn header_values(name: &str, raw: &[&str]) -> Vec<String> {
    let l = name.to_ascii_lowercase();
    match l.as_str() {
        "accept-ranges" | "connection" | "vary" | "trailer" | "transfer-encoding" | "upgrade" | "via" | "warning" | "pragma" | "allow" | "content-encoding" | "content-language" | "accept" | "accept-encoding"
        | "accept-language" | "accept-charset" => raw.iter().flat_map(|v| split(v, ',')).collect(),
        "server" | "user-agent" => raw.iter().flat_map(|v| split(v, ' ')).collect(),
        "cache-control" => {
            const ORDER: [&str; 12] =
                ["no-store", "no-transform", "only-if-cached", "public", "must-revalidate", "proxy-revalidate", "no-cache", "max-age", "s-maxage", "max-stale", "min-fresh", "private"];
            let mut v: Vec<String> = raw.iter().flat_map(|v| split(v, ',')).collect();
            v.sort_by_key(|x| {
                let k = x.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
                ORDER.iter().position(|o| **o == k).unwrap_or(ORDER.len())
            });
            vec![v.join(", ")]
        }
        "content-type" | "content-disposition" => raw.iter().map(|v| split(v, ';').join("; ")).collect(),
        _ => raw.iter().map(|v| v.to_string()).collect(),
    }
}

/// Groups repeated headers under their first occurrence.
pub fn group(h: &Headers, content: bool) -> Vec<(String, Vec<String>)> {
    let mut o: Vec<(String, Vec<&str>)> = vec![];
    for (k, v) in h.iter().filter(|x| is_content_header(&x.0) == content) {
        match o.iter_mut().find(|x| x.0.eq_ignore_ascii_case(k)) {
            Some(x) => x.1.push(v),
            None => o.push((k.clone(), vec![v])),
        }
    }
    o.into_iter().map(|(k, v)| { let x = header_values(&k, &v); (k, x) }).collect()
}

/// `Dictionary[string, IEnumerable[string]]` with every header.
pub fn header_table(h: &Headers) -> Value {
    let mut d = PsHash::new(HashKind::Dictionary);
    d.ci = true;
    d.kv = Some(Box::new((Ty::String, Ty::Generic("System.Collections.Generic.IEnumerable".into(), Rc::new(vec![Ty::String])))));
    for (k, v) in group(h, false).into_iter().chain(group(h, true)) {
        d.set_str(&k, Value::strings(v));
    }
    Value::hash(d)
}

pub fn pair(k: &str, v: Value) -> Value {
    let text = format!("[{k}, {}]", if let Value::Array(_) = v { v.type_name().to_string() } else { v.to_string_lossy() });
    obj("System.Collections.Generic.KeyValuePair`2", [("Key", Value::str(k)), ("Value", v), ("ToString", Value::string(text))])
}

/// `HttpRequestHeaders`, `HttpResponseHeaders` and `HttpContentHeaders`.
pub struct HeadersObj {
    pub ty: &'static str,
    pub list: Rc<RefCell<Headers>>,
}
impl HeadersObj {
    pub fn value(ty: &'static str, list: &Rc<RefCell<Headers>>) -> Value {
        Value::native(HeadersObj { ty, list: list.clone() })
    }
    fn all(&self) -> Vec<(String, Vec<String>)> {
        let l = self.list.borrow();
        let mut v = group(&l, false);
        v.extend(group(&l, true));
        v
    }
}
impl NativeObj for HeadersObj {
    fn type_name(&self) -> Rc<str> {
        format!("System.Net.Http.Headers.{}", self.ty).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.list.borrow().iter().map(|h| h.0.replace('-', "").into()).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Contains", "GetEnumerator", "GetValues", "Remove", "TryAddWithoutValidation", "TryGetValues"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        if self.ty == "HttpRequestHeaders" {
            if let Some(h) = LISTS.iter().find(|h| h.0.eq_ignore_ascii_case(n)) {
                return Some(Value::native(HeaderList { name: h.1, list: self.list.clone() }));
            }
        }
        let l = self.list.borrow();
        let v = l.iter().find(|h| h.0.replace('-', "").eq_ignore_ascii_case(n)).map(|h| h.1.clone());
        Some(match (n.to_ascii_lowercase().as_str(), v) {
            ("contentlength", v) => v.and_then(|v| v.parse().ok()).map_or(Value::Null, Value::Long),
            ("location" | "contentlocation", Some(v)) => Value::native(UriObj::new(&v)),
            ("contenttype", Some(v)) => {
                let cs = v.split(';').skip(1).find_map(|p| p.trim().strip_prefix("charset=").map(|x| x.to_string()));
                obj(
                    "System.Net.Http.Headers.MediaTypeHeaderValue",
                    [("CharSet", Value::opt_str(cs)), ("Parameters", Value::strings(v.split(';').skip(1).map(str::trim))), ("MediaType", Value::str(v.split(';').next().unwrap_or("").trim())), ("ToString", Value::str(&v))],
                )
            }
            (_, Some(v)) => Value::string(v),
            ("authorization" | "accept" | "useragent" | "date" | "etag" | "server" | "host" | "referrer" | "expires" | "lastmodified" | "contenttype" | "location" | "cachecontrol" | "contentdisposition", None) => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let known = [
            ("authorization", "Authorization"), ("contenttype", "Content-Type"), ("contentlength", "Content-Length"), ("host", "Host"), ("referrer", "Referer"), ("ifnonematch", "If-None-Match"),
            ("connectionclose", "Connection"), ("contentdisposition", "Content-Disposition"), ("ifmodifiedsince", "If-Modified-Since"), ("cachecontrol", "Cache-Control"), ("date", "Date"),
        ];
        let (_, h) = known.iter().find(|k| k.0.eq_ignore_ascii_case(n))?;
        let mut l = self.list.borrow_mut();
        l.retain(|x| !x.0.eq_ignore_ascii_case(h));
        let t = if *h == "Connection" { if v.truthy() { "close".into() } else { String::new() } } else { v.to_string_lossy() };
        if !v.is_null() && !t.is_empty() {
            l.push((h.to_string(), t));
        }
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let k = s(a, 0);
        let has = self.list.borrow().iter().any(|h| h.0.eq_ignore_ascii_case(&k));
        let vals = || Value::strings(self.all().into_iter().find(|h| h.0.eq_ignore_ascii_case(&k)).map(|h| h.1).unwrap_or_default());
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("add" | "tryaddwithoutvalidation", 2) => {
                let mut l = self.list.borrow_mut();
                for v in if let Value::Array(_) = &a[1] { a[1].to_vec() } else { vec![a[1].clone()] } {
                    l.push((k.to_string(), v.to_string_lossy()));
                }
                if n.eq_ignore_ascii_case("add") { Value::Empty } else { Value::Bool(true) }
            }
            ("contains", 1) => Value::Bool(has),
            ("remove", 1) => {
                self.list.borrow_mut().retain(|h| !h.0.eq_ignore_ascii_case(&k));
                Value::Bool(has)
            }
            ("clear", 0) => {
                self.list.borrow_mut().clear();
                Value::Empty
            }
            ("getvalues", 1) if has => vals(),
            ("getvalues", 1) => return Some(net_err("System.InvalidOperationException", "The given header was not found.")),
            ("trygetvalues", 2) => {
                rsh_core::members::set_ref(a.get(1), if has { vals() } else { Value::Null });
                Value::Bool(has)
            }
            _ => return None,
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.all().into_iter().map(|(k, v)| pair(&k, Value::strings(v))).collect())
    }
    fn to_str(&self) -> String {
        self.all().into_iter().map(|(k, v)| format!("{k}: {}\r\n", v.join(if k.eq_ignore_ascii_case("server") || k.eq_ignore_ascii_case("user-agent") { " " } else { ", " }))).collect()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Request headers that .NET shows as collections of values.
const LISTS: [(&str, &str); 6] = [("Accept", "Accept"), ("AcceptEncoding", "Accept-Encoding"), ("AcceptLanguage", "Accept-Language"), ("AcceptCharset", "Accept-Charset"), ("UserAgent", "User-Agent"), ("Connection", "Connection")];

/// `HttpHeaderValueCollection<T>`
struct HeaderList {
    name: &'static str,
    list: Rc<RefCell<Headers>>,
}
impl HeaderList {
    fn values(&self) -> Vec<String> {
        self.list.borrow().iter().filter(|h| h.0.eq_ignore_ascii_case(self.name)).map(|h| h.1.clone()).collect()
    }
}
impl NativeObj for HeaderList {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Http.Headers.HttpHeaderValueCollection`1".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Count", "IsReadOnly"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Contains", "ParseAdd", "Remove", "TryParseAdd"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "count" => Some(Value::Int(self.values().len() as i32)),
            "isreadonly" => Some(Value::Bool(false)),
            _ => None,
        }
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = s(a, 0).to_string();
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            (m @ ("add" | "parseadd" | "tryparseadd"), 1) => {
                // Products of a user agent are separate values, sent with blanks.
                self.list.borrow_mut().push((self.name.into(), t));
                if m == "tryparseadd" { Value::Bool(true) } else { Value::Empty }
            }
            ("clear", 0) => {
                self.list.borrow_mut().retain(|h| !h.0.eq_ignore_ascii_case(self.name));
                Value::Empty
            }
            ("contains", 1) => Value::Bool(self.values().contains(&t)),
            ("remove", 1) => {
                let had = self.values().contains(&t);
                self.list.borrow_mut().retain(|h| !(h.0.eq_ignore_ascii_case(self.name) && h.1 == t));
                Value::Bool(had)
            }
            _ => return None,
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.values().iter().map(Value::str).collect())
    }
    fn to_str(&self) -> String {
        self.values().join(if self.name == "User-Agent" { " " } else { ", " })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `HttpContent` and its subclasses.
pub struct ContentObj {
    pub ty: &'static str,
    pub headers: Rc<RefCell<Headers>>,
    pub data: Rc<Vec<u8>>,
    /// Parts of a multipart body with their boundary.
    pub parts: Option<(String, RefCell<Vec<Value>>)>,
}

/// Quotes a header parameter when it is not a plain token.
pub fn param(v: &str) -> String {
    if !v.is_ascii() {
        return format!("\"=?utf-8?B?{}?=\"", rsh_core::dotnet::statics::base64(v.as_bytes()));
    }
    let token = |c: char| c.is_ascii_graphic() && !"()<>@,;:\\\"/[]?={}".contains(c);
    if !v.is_empty() && v.chars().all(token) || v.len() > 1 && v.starts_with('"') && v.ends_with('"') { v.into() } else { format!("\"{}\"", v.replace('"', "\\\"")) }
}
pub fn disposition(name: &str, file: Option<&str>) -> String {
    let mut d = format!("form-data; name={}", param(name));
    if let Some(f) = file {
        d += &format!("; filename={}; filename*=utf-8''{}", param(f), rsh_core::dotnet::escape_uri(f, false));
    }
    d
}

impl ContentObj {
    pub fn new(ty: &'static str, headers: Headers, data: Vec<u8>) -> ContentObj {
        ContentObj { ty, headers: Rc::new(RefCell::new(headers)), data: Rc::new(data), parts: None }
    }
    pub fn multipart(ty: &'static str) -> ContentObj {
        let b = rsh_core::num::fmt_guid(&rsh_core::dotnet::new_guid());
        let sub = if ty == "MultipartFormDataContent" { "form-data" } else { "mixed" };
        ContentObj { ty, headers: Rc::new(RefCell::new(vec![("Content-Type".into(), format!("multipart/{sub}; boundary=\"{b}\""))])), data: Rc::default(), parts: Some((b, RefCell::default())) }
    }
    pub fn bytes(&self) -> Rc<Vec<u8>> {
        let Some((b, parts)) = &self.parts else { return self.data.clone() };
        let mut o = format!("--{b}\r\n").into_bytes();
        for (i, p) in parts.borrow().iter().enumerate() {
            let Some(p) = p.as_native::<ContentObj>() else { continue };
            if i > 0 {
                o.extend_from_slice(format!("\r\n--{b}\r\n").as_bytes());
            }
            for (k, v) in p.headers.borrow().iter() {
                o.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
            }
            o.extend_from_slice(b"\r\n");
            o.extend_from_slice(&p.bytes());
        }
        o.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        Rc::new(o)
    }
    pub fn to_content(&self) -> Content {
        Content { headers: self.headers.borrow().clone(), body: Body::Bytes(self.bytes()) }
    }
    fn text(&self) -> String {
        let cs = header(&self.headers.borrow(), "Content-Type").and_then(|t| t.split(';').skip(1).find_map(|p| p.trim().strip_prefix("charset=").and_then(charset)));
        let b = self.bytes();
        match cs {
            Some(e) => e.decode(&b),
            None => rsh_core::encoding::decode_auto(&b),
        }
    }
    pub fn push(&self, part: Value) {
        if let Some((_, p)) = &self.parts {
            p.borrow_mut().push(part);
        }
    }
}
impl NativeObj for ContentObj {
    fn type_name(&self) -> Rc<str> {
        format!("System.Net.Http.{}", self.ty).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Net.Http.HttpContent".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Headers"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "CopyToAsync", "Dispose", "LoadIntoBufferAsync", "ReadAsByteArrayAsync", "ReadAsStreamAsync", "ReadAsStringAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Headers").then(|| HeadersObj::value("HttpContentHeaders", &self.headers))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "readasstringasync" => Task::done(Value::string(self.text())),
            "readasbytearrayasync" => Task::done(Value::bytes(&self.bytes())),
            "readasstreamasync" => Task::done(Value::native(Stream::memory(self.bytes().to_vec()))),
            "loadintobufferasync" => Task::done(Value::Null),
            "copytoasync" | "copyto" => match a[0].as_native::<Stream>() {
                Some(st) => match st.write_bytes(&self.bytes()) {
                    Ok(()) => Task::done(Value::Null),
                    Err(e) => return Some(net_err("System.IO.IOException", e.to_string())),
                },
                None => return None,
            },
            "add" if self.parts.is_some() => {
                let Some(c) = a.first().and_then(|c| c.as_native::<ContentObj>()) else { return None };
                if a.len() > 1 {
                    let f = a.get(2).map(|f| f.to_string_lossy());
                    c.headers.borrow_mut().push(("Content-Disposition".into(), disposition(&s(a, 1), f.as_deref())));
                } else if header(&c.headers.borrow(), "Content-Disposition").is_none() && self.ty == "MultipartFormDataContent" {
                    c.headers.borrow_mut().push(("Content-Disposition".into(), "form-data".into()));
                }
                self.push(a[0].clone());
                Value::Empty
            }
            "dispose" => Value::Empty,
            _ => return None,
        }))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `new HttpXxxContent(...)`
pub fn content_ctor(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let short = ty.strip_prefix("System.Net.Http.").filter(|t| t.ends_with("Content"))?;
    Some((|| {
        Ok(Value::native(match short {
            "StringContent" => {
                let e = a.get(1).and_then(Enc::from_value).unwrap_or(Enc::Utf8);
                let mt = a.get(2).filter(|x| !x.is_null()).map_or("text/plain".into(), |x| x.to_string_lossy());
                ContentObj::new("StringContent", vec![("Content-Type".into(), format!("{mt}; charset={}", e.name().0))], e.encode(&s(a, 0)))
            }
            "ByteArrayContent" => {
                let b = bytes(sh, a.first().unwrap_or(&Value::Null))?;
                ContentObj::new("ByteArrayContent", vec![], b)
            }
            "StreamContent" => match a.first().and_then(|x| x.as_native::<Stream>()) {
                Some(st) => ContentObj::new("StreamContent", vec![], rsh_core::error::io(st.read_all(), "stream")?),
                None => return net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'content')"),
            },
            "FormUrlEncodedContent" => {
                let mut o = String::new();
                let items: Vec<(Value, Value)> = match a.first() {
                    Some(Value::Hash(h)) => h.entries(),
                    Some(v) => {
                        let mut p = vec![];
                        for x in v.to_vec() {
                            p.push((sh.get_member(&x, "Key")?, sh.get_member(&x, "Value")?));
                        }
                        p
                    }
                    None => vec![],
                };
                for (k, v) in items {
                    if !o.is_empty() {
                        o.push('&');
                    }
                    let e = |t: &str| rsh_core::dotnet::escape_uri(t, false).replace("%20", "+");
                    o += &format!("{}={}", e(&k.to_str()), e(&v.to_str()));
                }
                ContentObj::new("FormUrlEncodedContent", vec![("Content-Type".into(), "application/x-www-form-urlencoded".into())], o.into_bytes())
            }
            "MultipartFormDataContent" => ContentObj::multipart("MultipartFormDataContent"),
            "MultipartContent" => ContentObj::multipart("MultipartContent"),
            _ => return net_err("System.MissingMethodException", "Constructor not found."),
        }))
    })())
}

pub struct ReqObj {
    pub method: RefCell<String>,
    pub uri: RefCell<Value>,
    pub headers: Rc<RefCell<Headers>>,
    pub content: RefCell<Value>,
}
impl ReqObj {
    pub fn of(q: &Req, decompress: bool) -> Value {
        let mut h = q.headers.clone();
        if decompress && header(&h, "Accept-Encoding").is_none() {
            h.push(("Accept-Encoding".into(), "gzip, deflate".into()));
        }
        let content = match &q.content {
            Some(c) => Value::native(ContentObj { ty: "ByteArrayContent", headers: Rc::new(RefCell::new(c.headers.clone())), data: if let Body::Bytes(b) = &c.body { b.clone() } else { Rc::default() }, parts: None }),
            None => Value::Null,
        };
        Value::native(ReqObj { method: RefCell::new(q.method.clone()), uri: RefCell::new(Value::native(UriObj::new(&q.url.absolute_uri()))), headers: Rc::new(RefCell::new(h)), content: RefCell::new(content) })
    }
}
impl NativeObj for ReqObj {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Http.HttpRequestMessage".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Version", "VersionPolicy", "Content", "Method", "RequestUri", "Headers", "Properties", "Options", "ConnectionId"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "version" => Value::native(VersionObj([1, 1, -1, -1])),
            "versionpolicy" => Value::str("RequestVersionOrLower"),
            "content" => self.content.borrow().clone(),
            "method" => Value::str(&*self.method.borrow()),
            "requesturi" => self.uri.borrow().clone(),
            "headers" => HeadersObj::value("HttpRequestHeaders", &self.headers),
            "properties" | "options" => Value::array(vec![]),
            "connectionid" => Value::Long(0),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "content" => *self.content.borrow_mut() = v.clone(),
            "method" => *self.method.borrow_mut() = v.to_string_lossy().to_uppercase(),
            "requesturi" => *self.uri.borrow_mut() = Value::native(UriObj::new(&v.to_str())),
            "version" | "versionpolicy" => {}
            _ => return None,
        }
        Some(Ok(()))
    }
    fn to_str(&self) -> String {
        let c = self.content.borrow();
        let mut h = self.headers.borrow().clone();
        if let Some(c) = c.as_native::<ContentObj>() {
            h.extend(c.headers.borrow().iter().cloned());
        }
        let hs: String = h.iter().map(|(k, v)| format!("  {k}: {v}\r\n")).collect();
        let ct = if c.is_null() { "<null>".into() } else { c.type_name() };
        format!("Method: {}, RequestUri: '{}', Version: 1.1, Content: {ct}, Headers:\r\n{{\r\n{hs}}}", self.method.borrow(), self.uri.borrow().to_str())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn status_value(s: u16) -> Value {
    enum_int("System.Net.HttpStatusCode", s as i64)
}

pub struct RespObj {
    pub status: u16,
    pub reason: String,
    pub version: (u8, u8),
    pub headers: Rc<RefCell<Headers>>,
    pub trailers: Rc<RefCell<Headers>>,
    pub request: Value,
    pub content: Value,
}
impl RespObj {
    /// Describes a response whose body has been read already.
    pub fn of(r: &Resp, data: Rc<Vec<u8>>, decompress: bool) -> Value {
        let (c, h): (Headers, Headers) = r.headers.iter().cloned().partition(|h| is_content_header(&h.0));
        Value::native(RespObj {
            status: r.status,
            reason: r.reason.clone(),
            version: r.version,
            headers: Rc::new(RefCell::new(h)),
            trailers: r.trailers.clone(),
            request: ReqObj::of(&r.req, decompress),
            content: Value::native(ContentObj { ty: "HttpConnectionResponseContent", headers: Rc::new(RefCell::new(c)), data, parts: None }),
        })
    }
}
impl NativeObj for RespObj {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Http.HttpResponseMessage".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Version", "Content", "StatusCode", "ReasonPhrase", "Headers", "TrailingHeaders", "RequestMessage", "IsSuccessStatusCode"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "EnsureSuccessStatusCode"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "version" => Value::native(VersionObj([self.version.0 as i32, self.version.1 as i32, -1, -1])),
            "content" => self.content.clone(),
            "statuscode" => status_value(self.status),
            "reasonphrase" => Value::str(&self.reason),
            "headers" => HeadersObj::value("HttpResponseHeaders", &self.headers),
            "trailingheaders" => HeadersObj::value("HttpResponseHeaders", &self.trailers),
            "requestmessage" => self.request.clone(),
            "issuccessstatuscode" => Value::Bool((200..300).contains(&self.status)),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "ensuresuccessstatuscode" if (200..300).contains(&self.status) => Ok(me.clone()),
            "ensuresuccessstatuscode" => {
                let mut e = Exception::new("System.Net.Http.HttpRequestException", &format!("Response status code does not indicate success: {} ({}).", self.status, self.reason));
                e.props.push(("StatusCode".into(), status_value(self.status)));
                Err(raise(Value::native(e)))
            }
            "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        let hs: String = self.headers.borrow().iter().map(|(k, v)| format!("  {k}: {v}\r\n")).collect();
        format!("StatusCode: {}, ReasonPhrase: '{}', Version: {}.{}, Content: System.Net.Http.HttpConnectionResponseContent, Headers:\r\n{{\r\n{hs}}}", self.status, self.reason, self.version.0, self.version.1)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn raise(ex: Value) -> Flow {
    let id = ex.type_name().rsplit('.').next().unwrap_or("").to_string();
    Flow::Throw(Rc::new(ErrorRecord::from_exception(ex, &id, "NotSpecified", Value::Null)))
}

/// The exception .NET's `HttpClient` raises for a failed transfer.
pub fn exception(f: &Fail, timeout: Option<std::time::Duration>) -> Value {
    let inner = |ty: &str, m: &str| Some(Value::native(Exception::new(ty, m)));
    let mut e;
    match f.kind {
        Kind::Timeout => {
            let s = timeout.map_or(0.0, |t| t.as_secs_f64());
            e = Exception::new("System.Threading.Tasks.TaskCanceledException", &format!("The request was canceled due to the configured HttpClient.Timeout of {s} seconds elapsing."));
            e.inner = inner("System.TimeoutException", "A task was canceled.");
        }
        Kind::ReadTimeout => e = Exception::new("System.TimeoutException", &format!("The request was canceled due to the configured OperationTimeout of {} seconds elapsing", timeout.map_or(0.0, |t| t.as_secs_f64()))),
        Kind::Protocol if f.inner.is_empty() && f.msg.contains("scheme is not supported") => e = Exception::new("System.NotSupportedException", &f.msg),
        _ => {
            e = Exception::new("System.Net.Http.HttpRequestException", &f.msg);
            e.props.push(("StatusCode".into(), Value::Null));
            if !f.inner.is_empty() {
                e.inner = inner(
                    match f.kind {
                        Kind::Resolve | Kind::Connect => "System.Net.Sockets.SocketException",
                        Kind::Tls => "System.Security.Authentication.AuthenticationException",
                        _ => "System.Net.Http.HttpIOException",
                    },
                    &f.inner,
                );
            }
        }
    }
    Value::native(e)
}

/// Turns a transfer failure into the matching error.
pub fn flow(f: &Fail, timeout: Option<std::time::Duration>) -> Flow {
    if f.kind == Kind::Interrupt { Flow::Interrupt } else { raise(exception(f, timeout)) }
}

/// A finished `Task`: network calls run right away.
pub struct Task {
    result: Result<Value, Value>,
}
impl Task {
    pub fn done(v: Value) -> Value {
        Value::native(Task { result: Ok(v) })
    }
    /// Keeps an exception until the result is requested.
    pub fn from(r: R<Value>) -> R<Value> {
        match r {
            Ok(v) => Ok(Task::done(v)),
            Err(Flow::Throw(e)) => Ok(Value::native(Task { result: Err(e.exception.clone()) })),
            Err(e) => Err(e),
        }
    }
    pub fn aggregate(e: &Value) -> Value {
        let mut x = Exception::new("System.AggregateException", &format!("One or more errors occurred. ({})", e.as_native::<Exception>().map(|e| e.message.borrow().clone()).unwrap_or_default()));
        x.inner = Some(e.clone());
        x.props.push(("InnerExceptions".into(), Value::array(vec![e.clone()])));
        Value::native(x)
    }
}
impl NativeObj for Task {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.Tasks.Task`1".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Threading.Tasks.Task".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Result", "Id", "Exception", "Status", "IsCanceled", "IsCompleted", "IsCompletedSuccessfully", "CreationOptions", "AsyncState", "IsFaulted"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ConfigureAwait", "Dispose", "GetAwaiter", "GetResult", "Wait"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "result" => match &self.result {
                Ok(v) => v.clone(),
                Err(_) => return None,
            },
            "id" => Value::Int(1),
            "exception" => self.result.as_ref().err().map_or(Value::Null, Task::aggregate),
            "status" => Value::str(if self.result.is_ok() { "RanToCompletion" } else { "Faulted" }),
            "iscompleted" => Value::Bool(true),
            "iscanceled" => Value::Bool(false),
            "iscompletedsuccessfully" => Value::Bool(self.result.is_ok()),
            "isfaulted" => Value::Bool(self.result.is_err()),
            "creationoptions" => Value::str("None"),
            "asyncstate" => Value::Null,
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        Some(match n.to_ascii_lowercase().as_str() {
            "getawaiter" | "configureawait" => Ok(me.clone()),
            "getresult" => match &self.result {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(raise(e.clone())),
            },
            "wait" => match &self.result {
                Ok(_) => Ok(Value::Bool(true)),
                Err(e) => Err(raise(Task::aggregate(e))),
            },
            "get_result" => match &self.result {
                Ok(v) => Ok(v.clone()),
                Err(e) => Err(raise(Task::aggregate(e))),
            },
            "dispose" => Ok(Value::Empty),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn encoding_value(e: Enc) -> Value {
    Value::native(EncodingObj(e))
}
