//! The part of the CLIXML format used by package metadata files. Reading
//! produces plain values only; nothing in a file can create live objects.

use super::nupkg::xml_text;
use crate::json;
use crate::xml::{self, Node};
use rsh_core::datetime::{DateTime, Kind};
use rsh_core::dotnet::{UriObj, VersionObj};
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::collections::HashMap;
use std::rc::Rc;

// ---- writing --------------------------------------------------------------------

pub enum X {
    Nil,
    S(String),
    B(bool),
    I(i64),
    /// Already formatted.
    Date(String),
    Uri(String),
    Ver(String),
    /// Type names, text form and content.
    O(&'static [&'static str], Option<String>, Body),
}
pub enum Body {
    Int(i64),
    Notes(Vec<(String, X)>),
    Props(Vec<(String, X)>),
    List(Vec<X>),
    Dict(Vec<(String, X)>),
}
impl X {
    /// `$null` for an empty text.
    pub fn opt(t: &str) -> X {
        if t.is_empty() { X::Nil } else { X::S(t.into()) }
    }
    pub fn uri(t: &str) -> X {
        if t.is_empty() { X::Nil } else { X::Uri(t.into()) }
    }
    pub fn strings(ty: &'static [&'static str], l: &[String]) -> X {
        X::O(ty, None, Body::List(l.iter().map(|s| X::S(s.clone())).collect()))
    }
}

pub const CUSTOM: &[&str] = &["System.Management.Automation.PSCustomObject", "System.Object"];
pub const OBJECTS: &[&str] = &["System.Object[]", "System.Array", "System.Object"];
pub const STRINGS: &[&str] = &["System.String[]", "System.Array", "System.Object"];
pub const TABLE: &[&str] = &["System.Collections.Hashtable", "System.Object"];
pub const ORDERED: &[&str] = &["System.Collections.Specialized.OrderedDictionary", "System.Object"];

/// Dates as the serializer writes them: fractions without trailing zeros.
pub fn date(d: &DateTime) -> String {
    let (y, m, day) = d.date();
    let mut s = format!("{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}", d.hour(), d.minute(), d.second());
    let f = d.ticks.rem_euclid(10_000_000);
    if f > 0 {
        s += format!(".{f:07}").trim_end_matches('0');
    }
    match d.kind {
        Kind::Utc => s.push('Z'),
        Kind::Local => {
            let o = d.local_offset() / 600_000_000;
            s += &format!("{}{:02}:{:02}", if o < 0 { '-' } else { '+' }, o.abs() / 60, o.abs() % 60);
        }
        _ => {}
    }
    s
}

/// `_x000D_` for characters XML cannot carry.
fn encode(t: &str) -> String {
    let mut o = String::with_capacity(t.len());
    for (i, c) in t.char_indices() {
        if c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) {
            o += &format!("_x{:04X}_", c as u32);
        } else if c == '_' && code(&t[i..]).is_some() {
            o += "_x005F_";
        } else {
            o.push(c);
        }
    }
    xml_text(&o)
}
/// The character behind an escape at the start of the text.
fn code(t: &str) -> Option<u32> {
    let b = t.as_bytes();
    (b.len() >= 7 && b[0] == b'_' && matches!(b[1], b'x' | b'X') && b[6] == b'_' && b[2..6].iter().all(|c| c.is_ascii_hexdigit())).then(|| u32::from_str_radix(&t[2..6], 16).unwrap_or(0))
}
fn decode(t: &str) -> String {
    let mut u: Vec<u16> = Vec::with_capacity(t.len());
    let mut i = 0;
    while let Some(c) = t[i..].chars().next() {
        match code(&t[i..]) {
            Some(x) => {
                u.push(x as u16);
                i += 7;
            }
            None => {
                u.extend(c.encode_utf16(&mut [0; 2]).iter());
                i += c.len_utf8();
            }
        }
    }
    String::from_utf16_lossy(&u)
}

#[derive(Default)]
struct W {
    o: String,
    refs: usize,
    types: Vec<&'static [&'static str]>,
}
impl W {
    fn line(&mut self, d: usize, t: &str) {
        self.o += &"  ".repeat(d);
        self.o += t;
        self.o += "\r\n";
    }
    fn put(&mut self, d: usize, name: Option<&str>, x: &X) {
        let n = name.map(|n| format!(" N=\"{}\"", encode(n))).unwrap_or_default();
        let (tag, text) = match x {
            X::Nil => return self.line(d, &format!("<Nil{n} />")),
            X::S(s) => ("S", encode(s)),
            X::B(b) => ("B", b.to_string()),
            X::I(i) => ("I32", i.to_string()),
            X::Date(t) => ("DT", t.clone()),
            X::Uri(u) => ("URI", encode(u)),
            X::Ver(v) => ("Version", v.clone()),
            X::O(types, text, body) => {
                self.line(d, &format!("<Obj{n} RefId=\"{}\">", self.refs));
                self.refs += 1;
                match self.types.iter().position(|t| t == types) {
                    Some(i) => self.line(d + 1, &format!("<TNRef RefId=\"{i}\" />")),
                    None => {
                        self.line(d + 1, &format!("<TN RefId=\"{}\">", self.types.len()));
                        self.types.push(types);
                        for t in *types {
                            self.line(d + 2, &format!("<T>{}</T>", encode(t)));
                        }
                        self.line(d + 1, "</TN>");
                    }
                }
                if let Some(t) = text {
                    self.line(d + 1, &format!("<ToString>{}</ToString>", encode(t)));
                }
                self.body(d + 1, body);
                return self.line(d, "</Obj>");
            }
        };
        self.line(d, &format!("<{tag}{n}>{text}</{tag}>"));
    }
    fn body(&mut self, d: usize, b: &Body) {
        let (tag, empty) = match b {
            Body::Int(i) => return self.line(d, &format!("<I32>{i}</I32>")),
            Body::Notes(l) => ("MS", l.is_empty()),
            Body::Props(l) => ("Props", l.is_empty()),
            Body::List(l) => ("LST", l.is_empty()),
            Body::Dict(l) => ("DCT", l.is_empty()),
        };
        if empty {
            return self.line(d, &format!("<{tag} />"));
        }
        self.line(d, &format!("<{tag}>"));
        match b {
            Body::Notes(l) | Body::Props(l) => l.iter().for_each(|(k, v)| self.put(d + 1, Some(k), v)),
            Body::List(l) => l.iter().for_each(|v| self.put(d + 1, None, v)),
            Body::Dict(l) => {
                for (k, v) in l {
                    self.line(d + 1, "<En>");
                    self.put(d + 2, Some("Key"), &X::S(k.clone()));
                    self.put(d + 2, Some("Value"), v);
                    self.line(d + 1, "</En>");
                }
            }
            Body::Int(_) => {}
        }
        self.line(d, &format!("</{tag}>"));
    }
}

pub fn write(x: &X) -> String {
    let mut w = W::default();
    w.line(0, "<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">");
    w.put(1, None, x);
    w.o + "</Objs>"
}

// ---- reading ----------------------------------------------------------------------

/// Text of a file in UTF-8 or UTF-16.
pub fn file_text(b: &[u8]) -> String {
    let wide = |f: fn([u8; 2]) -> u16| String::from_utf16_lossy(&b[2..].chunks_exact(2).map(|c| f([c[0], c[1]])).collect::<Vec<_>>());
    match b {
        [0xff, 0xfe, ..] => wide(u16::from_le_bytes),
        [0xfe, 0xff, ..] => wide(u16::from_be_bytes),
        _ => String::from_utf8_lossy(b).trim_start_matches('\u{feff}').to_string(),
    }
}

#[derive(Default)]
struct Rd {
    objs: HashMap<String, Value>,
    types: HashMap<String, Vec<String>>,
}
impl Rd {
    fn value(&mut self, n: &Rc<Node>) -> Value {
        let t = || decode(&n.inner_text());
        match n.local() {
            "S" | "SBK" | "XD" => Value::string(t()),
            "B" => Value::Bool(t().trim() == "true"),
            "I32" | "I16" | "U16" | "By" | "SB" | "I64" | "U32" => t().trim().parse::<i64>().map_or(Value::Null, Value::int),
            "DT" => json::date(t().trim()).map_or(Value::Null, |d| Value::Date(d.to_local_if_utc())),
            "URI" => Value::native(UriObj::new(&t())),
            "Version" => VersionObj::parse(&t()).map_or(Value::Null, Value::native),
            "Ref" => n.attr("RefId").and_then(|i| self.objs.get(i)).cloned().unwrap_or(Value::Null),
            "Obj" => {
                let v = self.object(n);
                if let Some(i) = n.attr("RefId") {
                    self.objs.insert(i.into(), v.clone());
                }
                v
            }
            _ => Value::Null,
        }
    }
    fn members(&mut self, n: &Rc<Node>, o: &PsObject) {
        for m in n.elems() {
            if let Some(k) = m.attr("N") {
                let v = self.value(m);
                o.set(&decode(k), v);
            }
        }
    }
    fn object(&mut self, n: &Rc<Node>) -> Value {
        let mut names = n.attr("none").map(|_| vec![]).unwrap_or_default();
        if let Some(t) = n.child("TN") {
            names = t.elems().map(|x| decode(&x.inner_text())).collect();
            self.types.insert(t.attr("RefId").unwrap_or("").into(), names.clone());
        } else if let Some(t) = n.child("TNRef") {
            names = self.types.get(t.attr("RefId").unwrap_or("")).cloned().unwrap_or_default();
        }
        for k in n.elems() {
            match k.local() {
                "LST" | "IE" | "STK" | "QUE" => {
                    let l: Vec<Value> = k.elems().map(|x| self.value(x)).collect();
                    return if names.first().is_some_and(|t| t == "System.String[]") { Value::typed_array(Ty::String, l) } else { Value::array(l) };
                }
                "DCT" => {
                    let h = if names.first().is_some_and(|t| t.contains("Ordered")) { PsHash::ordered() } else { PsHash::table() };
                    for e in k.elems() {
                        let part = |w: &str| e.elems().find(|x| x.attr("N") == Some(w)).cloned();
                        if let (Some(a), Some(b)) = (part("Key"), part("Value")) {
                            let key = self.value(&a);
                            let v = self.value(&b);
                            h.set(key, v);
                        }
                    }
                    return Value::hash(h);
                }
                _ => {}
            }
        }
        let custom = names.iter().any(|t| t == CUSTOM[0]);
        let o = PsObject::custom();
        for part in ["Props", "MS"] {
            if let Some(m) = n.child(part) {
                self.members(m, &o);
            }
        }
        if !custom {
            // Enums and other typed objects are kept as their text, unless
            // that is only the name of the type.
            if let Some(t) = n.child("ToString").map(|t| decode(&t.inner_text())).filter(|t| names.first() != Some(t)) {
                return Value::string(t);
            }
        }
        for t in names.iter().rev().filter(|t| !CUSTOM.contains(&t.as_str())) {
            o.add_type(t);
        }
        Value::Obj(Rc::new(o))
    }
}

pub fn read(t: &str) -> Option<Value> {
    let doc = xml::parse(t)?;
    let root = doc.elems().next().filter(|r| r.local() == "Objs")?.clone();
    let first = root.elems().next()?.clone();
    Some(Rd::default().value(&first))
}

trait LocalDate {
    fn to_local_if_utc(self) -> DateTime;
}
impl LocalDate for DateTime {
    fn to_local_if_utc(self) -> DateTime {
        if self.kind == Kind::Utc { self.to_local() } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_survive_a_round_trip() {
        let x = X::O(
            CUSTOM,
            None,
            Body::Notes(vec![
                ("Name".into(), X::S("a\r\nb _x000D_ <&> ü".into())),
                ("Tags".into(), X::strings(STRINGS, &["x".into(), "y".into()])),
                ("More".into(), X::strings(STRINGS, &[])),
                ("When".into(), X::Date("2020-09-22T22:42:00.43".into())),
                ("Map".into(), X::O(TABLE, None, Body::Dict(vec![("k".into(), X::Nil)]))),
            ]),
        );
        let t = write(&x);
        assert!(t.contains("a_x000D__x000A_b _x005F_x000D_ &lt;&amp;&gt; ü") && t.contains("<TNRef RefId=\"1\" />"));
        let Some(Value::Obj(o)) = read(&t) else { panic!() };
        assert_eq!(&*o.note("Name").unwrap().to_str(), "a\r\nb _x000D_ <&> ü");
        assert_eq!(o.note("Tags").unwrap().to_vec().len(), 2);
        let Some(Value::Date(d)) = o.note("When") else { panic!() };
        assert_eq!(date(&d), "2020-09-22T22:42:00.43");
        assert!(matches!(o.note("Map"), Some(Value::Hash(h)) if h.len() == 1));
    }

    #[test]
    fn broken_files_are_refused() {
        assert!(read("").is_none() && read("<Objs").is_none() && read("<x/>").is_none() && read("<Objs/>").is_none());
        assert!(matches!(read("<Objs><Ref RefId=\"9\"/></Objs>"), Some(Value::Null)));
    }
}
