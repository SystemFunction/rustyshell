//! Cookie storage with the behaviour of `System.Net.CookieContainer`.

use rsh_core::datetime::DateTime;
use rsh_core::dotnet::{names, s, UriObj};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Clone, Default)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: Option<DateTime>,
    pub secure: bool,
    pub http_only: bool,
    /// The domain came from the request, so only that host gets the cookie.
    pub host_only: bool,
    pub comment: String,
    pub stamp: Option<DateTime>,
}

pub struct CookieObj(pub RefCell<Cookie>, Cell<bool>);
impl CookieObj {
    pub fn value(c: Cookie) -> Value {
        Value::native(CookieObj(RefCell::new(c), Cell::new(false)))
    }
}
impl NativeObj for CookieObj {
    fn type_name(&self) -> Rc<str> {
        "System.Net.Cookie".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Comment", "CommentUri", "HttpOnly", "Discard", "Domain", "Expired", "Expires", "Name", "Path", "Port", "Secure", "TimeStamp", "Value", "Version"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let c = self.0.borrow();
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(&c.name),
            "value" => Value::str(&c.value),
            "domain" => Value::str(&c.domain),
            "path" => Value::str(&c.path),
            "comment" | "port" => Value::str(&c.comment),
            "commenturi" => Value::Null,
            "httponly" => Value::Bool(c.http_only),
            "secure" => Value::Bool(c.secure),
            "discard" => Value::Bool(self.1.get()),
            "expired" => Value::Bool(expired(&c)),
            "expires" => Value::Date(c.expires.map_or(DateTime::new(0, rsh_core::datetime::Kind::Unspecified), |d| d.to_local())),
            "timestamp" => Value::Date(c.stamp.unwrap_or_else(DateTime::now)),
            "version" => Value::Int(0),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let mut c = self.0.borrow_mut();
        let t = v.to_string_lossy();
        match n.to_ascii_lowercase().as_str() {
            "name" => c.name = t,
            "value" => c.value = t,
            "domain" => {
                c.domain = t;
                c.host_only = false;
            }
            "path" => c.path = t,
            "comment" => c.comment = t,
            "httponly" => c.http_only = v.truthy(),
            "secure" => c.secure = v.truthy(),
            "expired" => c.expires = v.truthy().then(|| DateTime::new(1, rsh_core::datetime::Kind::Utc)),
            "expires" => c.expires = if let Value::Date(d) = v { Some(d.to_utc()) } else { None },
            "discard" => self.1.set(v.truthy()),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn to_str(&self) -> String {
        let c = self.0.borrow();
        format!("{}={}", c.name, c.value)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn expired(c: &Cookie) -> bool {
    c.expires.is_some_and(|d| d.ticks <= DateTime::utc_now().ticks)
}

/// All cookies of a session.
#[derive(Default)]
pub struct Jar(pub RefCell<Vec<Value>>);

fn cookie(v: &Value) -> &CookieObj {
    v.as_native::<CookieObj>().expect("cookie")
}

/// Reads a date in a header.
pub fn http_date(t: &str) -> Option<DateTime> {
    // `Wed, 01 Jan 2070 00:00:00 GMT`, also with dashes and two-digit years.
    let t = t.split_once(',').map_or(t, |x| x.1).trim().replace('-', " ");
    let p: Vec<&str> = t.split_whitespace().collect();
    let [d, m, y, hms, ..] = p[..] else { return None };
    let m = "JanFebMarAprMayJunJulAugSepOctNovDec".find(m.get(..3)?)? as i64 / 3 + 1;
    let mut y: i64 = y.parse().ok()?;
    if y < 100 {
        y += if y < 50 { 2000 } else { 1900 };
    }
    let h: Vec<i64> = hms.split(':').filter_map(|x| x.parse().ok()).collect();
    let mut r = DateTime::ymd_hms(y, m, d.parse().ok()?, *h.first()?, *h.get(1)?, *h.get(2)?)?;
    r.kind = rsh_core::datetime::Kind::Utc;
    Some(r)
}

impl Jar {
    pub fn add(&self, c: Cookie) {
        let mut l = self.0.borrow_mut();
        l.retain(|x| {
            let o = cookie(x).0.borrow();
            !(o.name.eq_ignore_ascii_case(&c.name) && o.path == c.path && o.domain.trim_start_matches('.').eq_ignore_ascii_case(c.domain.trim_start_matches('.'))) && !expired(&o)
        });
        if !expired(&c) {
            l.push(CookieObj::value(c));
        }
    }

    /// Stores a `Set-Cookie` header. Cookies for foreign domains are ignored.
    pub fn receive(&self, u: &UriObj, h: &str) {
        if let Some(c) = parse(u, h) {
            self.add(c);
        }
    }

    pub fn matching(&self, u: &UriObj) -> Vec<Value> {
        let host = u.host.to_ascii_lowercase();
        let mut v: Vec<Value> = self.0.borrow().iter().filter(|x| {
            let c = cookie(x).0.borrow();
            let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
            let domain = host == d || (!c.host_only && c.domain.starts_with('.') && host.ends_with(&format!(".{d}")));
            let p = &c.path;
            let path = p.is_empty() || p == "/" || u.path == *p || u.path.starts_with(p.as_str()) && (p.ends_with('/') || u.path[p.len()..].starts_with('/'));
            domain && path && !expired(&c) && (!c.secure || matches!(u.scheme.as_str(), "https" | "wss"))
        }).cloned().collect();
        v.sort_by_key(|x| std::cmp::Reverse(cookie(x).0.borrow().path.len()));
        v
    }

    pub fn header(&self, u: &UriObj) -> String {
        self.matching(u).iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("; ")
    }
}

fn parse(u: &UriObj, h: &str) -> Option<Cookie> {
    let mut parts = h.split(';');
    let (n, v) = parts.next()?.split_once('=')?;
    if n.trim().is_empty() {
        return None;
    }
    let dir = match u.path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => u.path[..i].to_string(),
    };
    let mut c = Cookie { name: n.trim().into(), value: v.trim().into(), domain: u.host.clone(), path: dir, host_only: true, stamp: Some(DateTime::now()), ..Default::default() };
    let mut age = false;
    for p in parts {
        let (k, v) = p.split_once('=').map_or((p.trim(), ""), |(k, v)| (k.trim(), v.trim().trim_matches('"')));
        match k.to_ascii_lowercase().as_str() {
            "path" if v.starts_with('/') => c.path = v.into(),
            "domain" if !v.is_empty() => {
                let d = v.trim_start_matches('.').to_ascii_lowercase();
                let h = u.host.to_ascii_lowercase();
                if h != d && !(h.ends_with(&format!(".{d}")) && d.contains('.')) {
                    return None;
                }
                if h.contains('.') {
                    c.domain = format!(".{d}");
                }
                c.host_only = false;
            }
            "expires" if !age => c.expires = http_date(v),
            "max-age" => {
                if let Ok(n) = v.parse::<i64>() {
                    age = true;
                    c.expires = DateTime::utc_now().add_ticks(if n <= 0 { -10_000_000 } else { n.min(1 << 32) * 10_000_000 });
                }
            }
            "secure" => c.secure = true,
            "httponly" => c.http_only = true,
            _ => {}
        }
    }
    Some(c)
}

/// `CookieCollection`: unrolls in pipelines and indexes by name.
pub struct Cookies(pub RefCell<Vec<Value>>);
impl NativeObj for Cookies {
    fn type_name(&self) -> Rc<str> {
        "System.Net.CookieCollection".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Count", "IsReadOnly", "IsSynchronized", "SyncRoot"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "Clear", "Contains", "GetEnumerator", "Remove"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "count" => Some(Value::Int(self.0.borrow().len() as i32)),
            "isreadonly" | "issynchronized" => Some(Value::Bool(false)),
            _ => None,
        }
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let l = self.0.borrow();
        Some(match i {
            Value::Str(n) => l.iter().find(|c| cookie(c).0.borrow().name.eq_ignore_ascii_case(n)).cloned().unwrap_or(Value::Null),
            i => l.get(i.as_i64()? as usize).cloned().unwrap_or(Value::Null),
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("add", [c]) if c.as_native::<CookieObj>().is_some() => self.0.borrow_mut().push(c.clone()),
            ("add", [c]) if c.as_native::<Cookies>().is_some() => self.0.borrow_mut().extend(c.to_vec()),
            ("clear", []) => self.0.borrow_mut().clear(),
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.borrow().clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub struct Container(pub Rc<Jar>);
impl NativeObj for Container {
    fn type_name(&self) -> Rc<str> {
        "System.Net.CookieContainer".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Capacity", "Count", "MaxCookieSize", "PerDomainCapacity"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "GetAllCookies", "GetCookieHeader", "GetCookies", "SetCookies"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(Value::Int(match n.to_ascii_lowercase().as_str() {
            "capacity" => 300,
            "count" => self.0 .0.borrow().len() as i32,
            "maxcookiesize" => 4096,
            "perdomaincapacity" => 20,
            _ => return None,
        }))
    }
    fn set(&self, _: &str, _: &Value) -> Option<R<()>> {
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let uri = || UriObj::new(&s(a, 0));
        let store = |v: &Value, u: Option<&UriObj>| -> R<()> {
            for c in v.as_native::<Cookies>().map_or_else(|| vec![v.clone()], |c| c.0.borrow().clone()) {
                let Some(o) = c.as_native::<CookieObj>() else { return net_err("System.ArgumentException", "A Cookie was expected.") };
                let mut k = o.0.borrow().clone();
                if k.domain.is_empty() {
                    match u {
                        Some(u) => {
                            k.domain = u.host.clone();
                            k.host_only = true;
                        }
                        None => return net_err("System.ArgumentException", "The parameter 'cookie.Domain' cannot be an empty string. (Parameter 'cookie.Domain')"),
                    }
                }
                if k.path.is_empty() {
                    k.path = "/".into();
                }
                self.0.add(k);
            }
            Ok(())
        };
        Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("add", [c]) => store(c, None).map(|_| Value::Empty),
            ("add", [_, c]) => store(c, Some(&uri())).map(|_| Value::Empty),
            ("getcookies", [_]) => Ok(Value::native(Cookies(RefCell::new(self.0.matching(&uri()))))),
            ("getallcookies", []) => {
                let mut v = self.0 .0.borrow().clone();
                v.sort_by_key(|x| std::cmp::Reverse(cookie(x).0.borrow().path.len()));
                Ok(Value::native(Cookies(RefCell::new(v))))
            }
            ("getcookieheader", [_]) => Ok(Value::string(self.0.header(&uri()))),
            ("setcookies", [_, h]) => {
                // Several cookies may follow each other, separated by commas
                // that are not part of a date.
                let (u, t) = (uri(), h.to_string_lossy());
                let mut cur = String::new();
                for p in t.split(',') {
                    let new = p.split(';').next().is_some_and(|x| x.contains('=')) && !cur.is_empty();
                    if new {
                        self.0.receive(&u, &cur);
                        cur.clear();
                    } else if !cur.is_empty() {
                        cur.push(',');
                    }
                    cur += p;
                }
                self.0.receive(&u, &cur);
                Ok(Value::Empty)
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn construct(ty: &str, a: &[Value]) -> Option<Value> {
    Some(match ty {
        "System.Net.CookieContainer" => Value::native(Container(Rc::default())),
        "System.Net.CookieCollection" => Value::native(Cookies(RefCell::default())),
        "System.Net.Cookie" => CookieObj::value(Cookie {
            name: s(a, 0).to_string(),
            value: s(a, 1).to_string(),
            path: s(a, 2).to_string(),
            domain: s(a, 3).to_string(),
            stamp: Some(DateTime::now()),
            ..Default::default()
        }),
        _ => return None,
    })
}
