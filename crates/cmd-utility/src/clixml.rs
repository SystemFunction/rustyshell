//! CLIXML: objects as XML that PowerShell can read back.

use crate::xml::{self, Kind, NodeRef};
use crate::xmlobj::{wrap_doc, XNode};
use crate::xmlwrite::{decode_name, xml_value};
use crate::{add, dpapi, files};
use rsh_core::dotnet::{Credential, Secure};
use rsh_core::error::{io, throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::types::Ty;
use rsh_core::value::*;
use rustc_hash::FxHashMap;
use std::io::Write;
use std::rc::Rc;

const NS: &str = "http://schemas.microsoft.com/powershell/2004/04";
const MAX_LEVEL: usize = 50;

/// Members that come from type extensions rather than from the .NET object.
const EXTENDED: &[&str] = &["Mode", "ModeWithoutHardLink", "BaseName", "ResolvedTarget", "Target", "LinkType", "VersionInfo", "NameString", "LengthString", "LastWriteTimeString", "__NounName", "SI", "Handles", "VM", "WS", "PM", "NPM", "CPU", "Company", "FileVersion", "ProductVersion", "Description", "Product", "DateTime", "RequiredServices", "Name"];

pub struct Ser {
    pub o: String,
    /// The last start tag still lacks its `>`.
    open: bool,
    level: usize,
    ids: FxHashMap<usize, usize>,
    /// Keeps the objects alive so that their addresses stay unique.
    held: Vec<Value>,
    types: FxHashMap<String, usize>,
}

fn encode(s: &str, o: &mut String) {
    let mut plain = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        let u = c as u32;
        if u <= 0x1f || (0x7f..=0x9f).contains(&u) || u > 0xffff || c == '_' && matches!(it.peek(), Some('x' | 'X')) {
            let mut b = [0u16; 2];
            for x in c.encode_utf16(&mut b) {
                plain.push_str(&format!("_x{x:04X}_"));
            }
        } else {
            plain.push(c);
        }
    }
    xml::escape_text(&plain, o);
}

/// ISO 8601 duration.
pub fn duration(t: i64) -> String {
    let mut o = String::from(if t < 0 { "-P" } else { "P" });
    let t = t.unsigned_abs();
    let (d, r) = (t / 864_000_000_000, t % 864_000_000_000);
    if d > 0 {
        o.push_str(&format!("{d}D"));
    }
    if r > 0 || d == 0 {
        o.push('T');
        let (h, m, s, f) = (r / 36_000_000_000, r / 600_000_000 % 60, r / 10_000_000 % 60, r % 10_000_000);
        if h > 0 {
            o.push_str(&format!("{h}H"));
        }
        if m > 0 {
            o.push_str(&format!("{m}M"));
        }
        if s > 0 || f > 0 || r == 0 {
            o.push_str(&s.to_string());
            if f > 0 {
                o.push_str(format!(".{f:07}").trim_end_matches('0'));
            }
            o.push('S');
        }
    }
    o
}
fn parse_duration(s: &str) -> Option<i64> {
    let (neg, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
    let mut s = s.strip_prefix('P')?;
    let mut time = false;
    let mut t = 0i64;
    while !s.is_empty() {
        if let Some(r) = s.strip_prefix('T') {
            time = true;
            s = r;
            continue;
        }
        let n = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (num, unit) = (&s[..n], s[n..].chars().next()?);
        let per: i64 = match (unit, time) {
            ('D', _) => 864_000_000_000,
            ('H', true) => 36_000_000_000,
            ('M', true) => 600_000_000,
            ('S', true) => {
                let (a, f) = num.split_once('.').unwrap_or((num, ""));
                let f: String = format!("{f:0<7}").chars().take(7).collect();
                t = t.checked_add(a.parse::<i64>().ok()?.checked_mul(10_000_000)?.checked_add(f.parse().ok()?)?)?;
                s = &s[n + 1..];
                continue;
            }
            _ => return None,
        };
        t = t.checked_add(num.parse::<i64>().ok()?.checked_mul(per)?)?;
        s = &s[n + 1..];
    }
    Some(if neg { -t } else { t })
}

fn number(d: f64, t: String) -> String {
    if d.is_nan() {
        "NaN".into()
    } else if d.is_infinite() {
        if d > 0.0 { "INF" } else { "-INF" }.into()
    } else {
        t
    }
}

/// Tag and text of values that have an element of their own.
fn primitive(v: &Value) -> Option<(&'static str, String)> {
    Some(match v {
        Value::Str(s) => ("S", s.to_string()),
        Value::Char(c) => ("C", (*c as u32).to_string()),
        Value::Bool(b) => ("B", b.to_string()),
        Value::Date(_) => ("DT", xml_value(v)),
        Value::Span(t) => ("TS", duration(*t)),
        Value::Byte(x) => ("By", x.to_string()),
        Value::SByte(x) => ("SB", x.to_string()),
        Value::UShort(x) => ("U16", x.to_string()),
        Value::Short(x) => ("I16", x.to_string()),
        Value::UInt(x) => ("U32", x.to_string()),
        Value::Int(x) => ("I32", x.to_string()),
        Value::ULong(x) => ("U64", x.to_string()),
        Value::Long(x) => ("I64", x.to_string()),
        Value::Single(x) => ("Sg", number(*x as f64, v.to_string_lossy())),
        Value::Double(x) => ("Db", number(*x, rsh_core::num::fmt_double(*x))),
        Value::Decimal(d) => ("D", d.to_string()),
        Value::Guid(g) => ("G", rsh_core::num::fmt_guid(g)),
        Value::Block(b) => ("SBK", b.text().to_string()),
        Value::Array(a) if a.kind == ArrKind::Array && a.elem == Ty::Byte => {
            let b: Vec<u8> = a.items.borrow().iter().map(|x| x.as_i64().unwrap_or(0) as u8).collect();
            ("BA", rsh_core::dotnet::statics::base64(&b))
        }
        Value::Native(n) => match &*n.0.obj.type_name() {
            "System.Uri" => ("URI", v.to_string_lossy()),
            "System.Version" => ("Version", v.to_string_lossy()),
            "System.Security.SecureString" => ("SS", dpapi::protect(&n.downcast::<Secure>()?.reveal())?),
            "System.Xml.XmlDocument" => ("XD", xml::outer(&n.downcast::<XNode>()?.node)),
            _ => return None,
        },
        _ => return None,
    })
}

impl Ser {
    pub fn new() -> Self {
        let o = format!("<Objs Version=\"1.1.0.1\" xmlns=\"{NS}\"");
        Ser { o, open: true, level: 1, ids: Default::default(), held: vec![], types: Default::default() }
    }
    pub fn finish(mut self) -> String {
        self.o.push_str(if self.open { " />" } else { "\r\n</Objs>" });
        self.o
    }
    fn line(&mut self) {
        if std::mem::take(&mut self.open) {
            self.o.push('>');
        }
        self.o.push_str("\r\n");
        for _ in 0..self.level {
            self.o.push_str("  ");
        }
    }
    fn start(&mut self, tag: &str, name: Option<&str>, id: Option<usize>) {
        self.line();
        self.o.push('<');
        self.o.push_str(tag);
        if let Some(n) = name {
            self.o.push_str(" N=\"");
            let mut t = String::new();
            encode(n, &mut t);
            self.o.push_str(&t.replace('"', "&quot;"));
            self.o.push('"');
        }
        if let Some(i) = id {
            self.o.push_str(&format!(" RefId=\"{i}\""));
        }
        self.level += 1;
        self.open = true;
    }
    fn end(&mut self, tag: &str) {
        self.level -= 1;
        if std::mem::take(&mut self.open) {
            self.o.push_str(" />");
            return;
        }
        self.o.push_str("\r\n");
        for _ in 0..self.level {
            self.o.push_str("  ");
        }
        self.o.push_str("</");
        self.o.push_str(tag);
        self.o.push('>');
    }
    fn text(&mut self, tag: &str, name: Option<&str>, t: &str, raw: bool) {
        self.start(tag, name, None);
        self.level -= 1;
        self.open = false;
        self.o.push('>');
        if raw {
            xml::escape_text(t, &mut self.o);
        } else {
            encode(t, &mut self.o);
        }
        self.o.push_str("</");
        self.o.push_str(tag);
        self.o.push('>');
    }
    fn prim(&mut self, name: Option<&str>, v: &Value) -> bool {
        match primitive(v) {
            Some((tag, t)) => {
                let raw = !matches!(tag, "S" | "SBK" | "XD" | "URI");
                self.text(tag, name, &t, raw);
                true
            }
            None => false,
        }
    }
    fn type_names(&mut self, t: &[Rc<str>]) {
        if t.is_empty() {
            return;
        }
        let key = t.join("\n");
        if let Some(i) = self.types.get(&key) {
            let i = *i;
            self.start("TNRef", None, Some(i));
            self.end("TNRef");
            return;
        }
        let i = self.types.len();
        self.types.insert(key, i);
        self.start("TN", None, Some(i));
        for n in t {
            self.text("T", None, n, false);
        }
        self.end("TN");
    }
    /// Start of an object with its number, or a reference to an earlier one.
    fn object(&mut self, name: Option<&str>, v: &Value) -> bool {
        let addr = match v {
            Value::Array(a) => Rc::as_ptr(a) as usize,
            Value::Hash(h) => Rc::as_ptr(h) as usize,
            Value::Obj(o) => Rc::as_ptr(o) as usize,
            Value::Native(n) => n.addr(),
            _ => 0,
        };
        if addr != 0 {
            if let Some(i) = self.ids.get(&addr) {
                let i = *i;
                self.start("Ref", name, Some(i));
                self.end("Ref");
                return false;
            }
        }
        let i = self.held.len();
        self.held.push(v.clone());
        self.ids.insert(if addr == 0 { usize::MAX - i } else { addr }, i);
        self.start("Obj", name, Some(i));
        true
    }

    pub fn value(&mut self, sh: &mut Shell, name: Option<&str>, v: &Value, depth: usize) -> R<()> {
        if v.is_null() {
            self.start("Nil", name, None);
            self.end("Nil");
            return Ok(());
        }
        if self.level > MAX_LEVEL {
            self.text("S", name, "Serialization is too deep.", false);
            return Ok(());
        }
        if let Value::Native(n) = v {
            // Notes attached to a native scalar need an object around it.
            if n.0.extra.borrow().is_none() && self.prim(name, v) {
                return Ok(());
            }
        } else if self.prim(name, v) {
            return Ok(());
        }
        match v {
            Value::Obj(o) if !o.base.borrow().is_null() => {
                let b = o.base.borrow().clone();
                if let Some((tag, t)) = primitive(&b) {
                    if !self.object(name, v) {
                        return Ok(());
                    }
                    if v.type_names() != b.type_names() {
                        self.type_names(&v.type_names());
                    }
                    self.text(tag, None, &t, tag != "S");
                    self.members(sh, v, &o.members.borrow().0.iter().map(|m| m.0.clone()).collect::<Vec<_>>(), "MS", depth)?;
                    self.end("Obj");
                    return Ok(());
                }
                self.container(sh, name, v, &b, depth)
            }
            v => self.container(sh, name, v, v, depth),
        }
    }

    fn container(&mut self, sh: &mut Shell, name: Option<&str>, v: &Value, b: &Value, depth: usize) -> R<()> {
        let ty = b.type_name();
        let entries = match b {
            Value::Hash(h) => Some(h.entries()),
            _ => None,
        };
        let items = match b {
            Value::Array(a) => Some(a.items.borrow().clone()),
            Value::Hash(_) => None,
            b => b.enumerate(),
        };
        if entries.is_none() && items.is_none() {
            return self.complex(sh, name, v, depth);
        }
        if !self.object(name, v) {
            return Ok(());
        }
        self.type_names(&v.type_names());
        if let Some(e) = entries {
            self.start("DCT", None, None);
            for (k, x) in e {
                self.start("En", None, None);
                self.value(sh, Some("Key"), &k, depth)?;
                self.value(sh, Some("Value"), &x, depth)?;
                self.end("En");
            }
            self.end("DCT");
        } else if let Some(items) = items {
            let tag = if ty.contains(".Stack") {
                "STK"
            } else if ty.contains(".Queue") {
                "QUE"
            } else if matches!(b, Value::Array(_)) || ty.contains("Collection") {
                "LST"
            } else {
                "IE"
            };
            self.start(tag, None, None);
            for x in items {
                self.value(sh, None, &x, depth)?;
            }
            self.end(tag);
        }
        if let (Value::Obj(o), true) = (v, depth > 0) {
            let n: Vec<Rc<str>> = o.members.borrow().0.iter().map(|m| m.0.clone()).collect();
            self.members(sh, v, &n, "MS", depth)?;
        }
        self.end("Obj");
        Ok(())
    }

    fn members(&mut self, sh: &mut Shell, v: &Value, names: &[Rc<str>], tag: &str, depth: usize) -> R<()> {
        let mut any = false;
        for n in names {
            if let Value::Obj(o) = v {
                if matches!(o.members.borrow().get(n), Some(Member::Method(_) | Member::PropertySet(_))) {
                    continue;
                }
            }
            let x = match sh.try_member(v, n) {
                Ok(x) => x.unwrap_or(Value::Null),
                Err(Flow::Throw(_)) => continue,
                Err(e) => return Err(e),
            };
            if !any {
                self.start(tag, None, None);
                any = true;
            }
            self.value(sh, Some(n), &x, depth)?;
        }
        if any {
            self.end(tag);
        }
        Ok(())
    }

    fn complex(&mut self, sh: &mut Shell, name: Option<&str>, v: &Value, depth: usize) -> R<()> {
        let custom = matches!(v, Value::Obj(o) if o.class.is_none() && o.members.borrow().0.iter().all(|m| !matches!(m.1, Member::Prop(_))));
        if depth == 0 && !custom {
            // Cut off here: only the text remains.
            let t = sh.to_str(v)?;
            self.text("S", name, &t, false);
            return Ok(());
        }
        if !self.object(name, v) {
            return Ok(());
        }
        self.type_names(&v.type_names());
        if custom {
            if depth == 0 && name.is_some() {
                let t = sh.to_str(v)?;
                self.text("S", None, &t, false);
            }
            let n = sh.prop_names(v)?;
            self.members(sh, v, &n, "MS", depth)?;
            self.end("Obj");
            return Ok(());
        }
        let t = sh.to_str(v)?;
        self.text("ToString", None, &t, false);
        if let Some(e) = v.as_native::<ErrorRecord>() {
            self.error(sh, e, depth)?;
            self.end("Obj");
            return Ok(());
        }
        if let Value::Enum(_, i) = v {
            self.value(sh, None, &Value::int(*i), depth)?;
            self.end("Obj");
            return Ok(());
        }
        if let Some(c) = v.as_native::<Credential>() {
            self.start("Props", None, None);
            self.text("S", Some("UserName"), &c.user, false);
            self.value(sh, Some("Password"), &Value::native(Secure::new(&c.pass)), depth)?;
            self.end("Props");
            self.end("Obj");
            return Ok(());
        }
        if matches!(v, Value::Type(_)) {
            self.end("Obj");
            return Ok(());
        }
        let ty = v.type_name();
        let host = matches!(&*ty, "System.IO.FileInfo" | "System.IO.DirectoryInfo" | "System.Diagnostics.Process" | "System.ServiceProcess.ServiceController");
        let (mut props, mut notes) = (Vec::new(), Vec::new());
        for n in sh.prop_names(v)? {
            let note = match v {
                Value::Obj(o) => !matches!(o.members.borrow().get(&n), Some(Member::Prop(_))),
                Value::Native(x) => x.extra(&n).is_some() || host && (n.starts_with("PS") || EXTENDED.contains(&&*n) && !(&*n == "Name" && !ty.ends_with("Process"))),
                _ => false,
            };
            if note { notes.push(n) } else { props.push(n) }
        }
        self.members(sh, v, &props, "Props", depth - 1)?;
        self.members(sh, v, &notes, "MS", depth)?;
        self.end("Obj");
        Ok(())
    }

    fn error(&mut self, sh: &mut Shell, e: &ErrorRecord, depth: usize) -> R<()> {
        let c = |n: &str| Some(format!("ErrorCategory_{n}"));
        self.start("MS", None, None);
        self.value(sh, Some("Exception"), &e.exception, depth.saturating_sub(1).max(1))?;
        self.value(sh, Some("TargetObject"), &e.target, depth - 1)?;
        self.text("S", Some("FullyQualifiedErrorId"), &e.id, false);
        self.value(sh, Some("InvocationInfo"), &Value::Null, 0)?;
        let cat = rsh_core::types::enum_value("System.Management.Automation.ErrorCategory", &e.category);
        self.text("I32", c("Category").as_deref(), &cat.as_i64().unwrap_or(0).to_string(), true);
        let activity = e.activity.borrow().to_string();
        for (n, v) in [("Activity", activity), ("Reason", e.reason.to_string()), ("TargetName", e.target.to_string_lossy()), ("TargetType", if e.target.is_null() { String::new() } else { e.target.type_name().rsplit('.').next().unwrap_or("").to_string() }), ("Message", e.category_info())] {
            self.text("S", c(n).as_deref(), &v, false);
        }
        self.text("B", Some("SerializeExtendedInfo"), "false", true);
        self.end("MS");
        Ok(())
    }
}

// ---- reading -------------------------------------------------------------------

#[derive(Default)]
struct De {
    objs: FxHashMap<Rc<str>, Value>,
    types: FxHashMap<Rc<str>, Vec<Rc<str>>>,
}

fn unescape(s: &str) -> String {
    if s.contains("_x") { decode_name(s) } else { s.to_string() }
}

fn elements(n: &NodeRef) -> Vec<NodeRef> {
    n.kids.borrow().iter().filter(|k| k.kind == Kind::Element).cloned().collect()
}

impl De {
    fn prim(&self, sh: &mut Shell, n: &NodeRef) -> R<Option<Value>> {
        let t = n.text();
        let as_ty = |sh: &mut Shell, ty: Ty| sh.convert(&Value::str(t.trim()), &ty);
        Ok(Some(match n.local() {
            "Nil" => Value::Null,
            "S" => Value::string(unescape(&t)),
            "C" => Value::Char(t.trim().parse::<u32>().ok().and_then(char::from_u32).unwrap_or('\u{fffd}')),
            "B" => Value::Bool(t.trim() == "true" || t.trim() == "1"),
            "DT" => {
                use rsh_core::datetime;
                let inv = rsh_core::culture::invariant();
                match datetime::parse(t.trim(), &inv) {
                    Some(mut d) => {
                        if t.trim_end().ends_with('Z') {
                            d = d.to_utc();
                        }
                        Value::Date(d)
                    }
                    None => return bad(&format!("The string '{t}' is not a valid AllXsd value.")),
                }
            }
            "TS" => match parse_duration(t.trim()) {
                Some(s) => Value::Span(s),
                None => return bad(&format!("The string '{t}' is not a valid Duration value.")),
            },
            "By" => as_ty(sh, Ty::Byte)?,
            "SB" => as_ty(sh, Ty::SByte)?,
            "U16" => as_ty(sh, Ty::UShort)?,
            "I16" => as_ty(sh, Ty::Short)?,
            "U32" => as_ty(sh, Ty::UInt)?,
            "I32" => match t.trim().parse() {
                Ok(i) => Value::Int(i),
                Err(_) => as_ty(sh, Ty::Int)?,
            },
            "U64" => as_ty(sh, Ty::ULong)?,
            "I64" => as_ty(sh, Ty::Long)?,
            "Sg" | "Db" => {
                let d = match t.trim() {
                    "INF" => f64::INFINITY,
                    "-INF" => f64::NEG_INFINITY,
                    "NaN" => f64::NAN,
                    x => x.parse().unwrap_or(f64::NAN),
                };
                if n.local() == "Sg" { Value::Single(d as f32) } else { Value::Double(d) }
            }
            "D" => as_ty(sh, Ty::Decimal)?,
            "BA" => Value::bytes(&rsh_core::dotnet::statics::unbase64(t.trim()).unwrap_or_default()),
            "G" => match rsh_core::num::parse_guid(t.trim()) {
                Some(g) => Value::Guid(g),
                None => return bad(&format!("The string '{t}' is not a valid Guid value.")),
            },
            "URI" => rsh_core::dotnet::parse_native("System.Uri", &unescape(&t)).unwrap_or(Value::Null),
            "Version" => rsh_core::dotnet::parse_native("System.Version", t.trim()).unwrap_or(Value::Null),
            "XD" => match xml::parse(&unescape(&t), true) {
                Ok(d) => wrap_doc(&d),
                Err(e) => return bad(&e),
            },
            // Script blocks arrive as text.
            "SBK" => Value::string(unescape(&t)),
            "SS" => match dpapi::unprotect(&t) {
                Some(p) => Value::native(Secure::new(&p)),
                None => return bad("Key not valid for use in specified state."),
            },
            _ => return Ok(None),
        }))
    }

    fn value(&mut self, sh: &mut Shell, n: &NodeRef) -> R<Value> {
        if let Some(v) = self.prim(sh, n)? {
            return Ok(v);
        }
        let id = n.attr_text("RefId").unwrap_or_else(|| "".into());
        match n.local() {
            "Ref" => return Ok(self.objs.get(&id).cloned().unwrap_or(Value::Null)),
            "Obj" => {}
            t => return bad(&format!("Cannot process an element with node type \"{t}\".")),
        }
        let mut types: Option<Vec<Rc<str>>> = None;
        let mut text = None;
        let mut base = Value::Null;
        let mut props: Vec<(Rc<str>, Value, bool)> = Vec::new();
        // Containers are registered before their items so that these can refer
        // back to them.
        for k in elements(n) {
            match k.local() {
                "TN" => {
                    let t: Vec<Rc<str>> = elements(&k).iter().map(|x| unescape(&x.text()).into()).collect();
                    self.types.insert(k.attr_text("RefId").unwrap_or_default(), t.clone());
                    types = Some(t);
                }
                "TNRef" => types = self.types.get(&k.attr_text("RefId").unwrap_or_default()).cloned(),
                "ToString" => text = Some(unescape(&k.text())),
                "Props" | "MS" => {
                    if base.is_null() && !self.objs.contains_key(&id) && !id.is_empty() {
                        self.objs.insert(id.clone(), Value::Obj(Rc::new(PsObject::custom())));
                    }
                    for p in elements(&k) {
                        let name = unescape(&p.attr_text("N").unwrap_or_default());
                        if p.local() == "MS" {
                            continue;
                        }
                        let v = self.value(sh, &p)?;
                        props.push((name.into(), v, k.local() == "Props"));
                    }
                }
                "DCT" => {
                    let ordered = types.as_ref().and_then(|t| t.first()).is_some_and(|t| t.contains("OrderedDictionary"));
                    let h = Rc::new(if ordered { PsHash::ordered() } else { PsHash::table() });
                    base = Value::Hash(h.clone());
                    self.objs.insert(id.clone(), base.clone());
                    for e in elements(&k) {
                        let (mut key, mut val) = (Value::Null, Value::Null);
                        for x in elements(&e) {
                            let v = self.value(sh, &x)?;
                            if x.attr_text("N").as_deref() == Some("Key") { key = v } else { val = v }
                        }
                        h.set(key, val);
                    }
                }
                "LST" | "IE" | "STK" | "QUE" => {
                    let mut items = Vec::new();
                    for x in elements(&k) {
                        items.push(self.value(sh, &x)?);
                    }
                    base = match k.local() {
                        "STK" | "QUE" => {
                            if k.local() == "STK" {
                                items.reverse();
                            }
                            let t = if k.local() == "STK" { "System.Collections.Stack" } else { "System.Collections.Queue" };
                            match sh.resolve_type(t) {
                                Some(t) => sh.construct(&Rc::new(t), &[Value::array(items)])?,
                                None => Value::array(items),
                            }
                        }
                        _ => Value::list(ArrKind::ArrayList, Ty::Object, items),
                    };
                }
                _ => base = self.value(sh, &k)?,
            }
        }
        let first = types.as_ref().and_then(|t| t.first()).cloned().unwrap_or_else(|| "".into());
        if &*first == "System.Management.Automation.PSCredential" {
            let get = |n: &str| props.iter().find(|p| &*p.0 == n).map(|p| p.1.clone()).unwrap_or(Value::Null);
            let pass = get("Password").as_native::<Secure>().map(|s| s.reveal()).unwrap_or_default();
            let v = Value::native(Credential { user: get("UserName").to_str(), pass: pass.into() });
            self.objs.insert(id, v.clone());
            return Ok(v);
        }
        let v = if matches!(base, Value::Hash(_) | Value::Array(_) | Value::Native(_)) && props.is_empty() {
            base
        } else {
            let o = match self.objs.get(&id) {
                Some(Value::Obj(o)) => o.clone(),
                _ => Rc::new(PsObject::custom()),
            };
            let scalar = !base.is_null();
            let is_enum = types.as_ref().is_some_and(|t| t.iter().any(|t| &**t == "System.Enum"));
            *o.base.borrow_mut() = base;
            match &types {
                Some(t) => {
                    let t: Vec<Rc<str>> = t.iter().map(|t| if t.starts_with("Deserialized.") { t.clone() } else { format!("Deserialized.{t}").into() }).collect();
                    *o.types.borrow_mut() = t.into();
                }
                None if scalar => {
                    let t = o.base.borrow().type_names();
                    *o.types.borrow_mut() = t.into();
                }
                None => {}
            }
            for (n, v, prop) in props {
                o.members.borrow_mut().set(n, if prop { Member::Prop(v) } else { Member::Note(v) });
            }
            if is_enum {
                o.set("Value", Value::str(text.as_deref().unwrap_or("")));
            } else if let Some(t) = &text {
                if !scalar {
                    o.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(t)));
                }
            }
            Value::Obj(o)
        };
        self.objs.insert(id, v.clone());
        Ok(v)
    }
}

fn bad<T>(m: &str) -> R<T> {
    net_err("System.Xml.XmlException", m)
}

/// Reads all top level objects.
pub fn parse(sh: &mut Shell, t: &str) -> R<Vec<Value>> {
    let d = xml::parse(t, true).or_else(|e| bad(&e))?;
    let root = d.root().unwrap();
    if root.local() != "Objs" || &*root.ns != NS {
        return bad(&format!("Element 'Objs' with namespace name '{NS}' was not found. Line 1, position 2."));
    }
    let mut de = De::default();
    elements(&root).iter().map(|e| de.value(sh, e)).collect()
}

pub fn serialize(sh: &mut Shell, v: &[Value], depth: usize) -> R<String> {
    let mut s = Ser::new();
    for x in v {
        s.value(sh, None, x, depth)?;
    }
    Ok(s.finish())
}

// ---- commands -------------------------------------------------------------------

fn depth(cx: &mut Cx) -> R<usize> {
    match cx.int("Depth") {
        Some(d) if d < 1 => throw(
            "System.Management.Automation.ParameterBindingValidationException",
            format!("Cannot validate argument on parameter 'Depth'. The {d} argument is less than the minimum allowed range of 1. Supply an argument that is greater than or equal to 1 and then try the command again."),
            "ParameterArgumentValidationError",
            "InvalidData",
            Value::Null,
        ),
        d => Ok(d.unwrap_or(2) as usize),
    }
}

fn null_input(cx: &mut Cx) -> R<()> {
    cx.err("System.Management.Automation.ParameterBindingValidationException", "Cannot bind argument to parameter 'InputObject' because it is null.", "ParameterArgumentValidationErrorNullNotAllowed", "InvalidData", Value::Null)
}

fn input(cx: &mut Cx) -> Value {
    if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") }
}

struct ToCli(Option<Ser>, usize);
impl Cmdlet for ToCli {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.1 = depth(cx)?;
        self.0 = Some(Ser::new());
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = input(cx);
        if v.is_null() {
            return null_input(cx);
        }
        self.0.as_mut().unwrap().value(cx.sh, None, &v, self.1)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let t = self.0.take().unwrap().finish();
        cx.write(Value::string(t))
    }
}

struct Export {
    ser: Option<Ser>,
    depth: usize,
    out: Option<files::Out>,
    path: String,
    enc: rsh_core::encoding::Enc,
}
impl Cmdlet for Export {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.depth = depth(cx)?;
        self.path = files::target(cx)?;
        let mut e = files::encoding(cx);
        if !cx.should_process(&self.path, "Export-Clixml")? {
            return Ok(());
        }
        self.out = Some(files::create(&self.path, false, cx.switch("NoClobber"), cx.switch("Force"), &mut e)?);
        self.enc = e.unwrap_or(rsh_core::encoding::Enc::Utf8);
        self.ser = Some(Ser::new());
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = input(cx);
        if v.is_null() {
            return null_input(cx);
        }
        let Some(s) = &mut self.ser else { return Ok(()) };
        s.value(cx.sh, None, &v, self.depth)?;
        if s.o.len() > 1 << 17 {
            let b = self.enc.encode(&s.o);
            s.o.clear();
            io(self.out.as_mut().unwrap().write_all(&b), &self.path)?;
        }
        Ok(())
    }
    fn end(&mut self, _: &mut Cx) -> R<()> {
        if let (Some(s), Some(mut w)) = (self.ser.take(), self.out.take()) {
            let t = s.finish();
            io(w.write_all(&self.enc.encode(&t)).and_then(|_| w.flush()), &self.path)?;
        }
        Ok(())
    }
}

fn from_cli(cx: &mut Cx) -> R<()> {
    let t = input(cx).to_str();
    for v in parse(cx.sh, &t)? {
        cx.write(v)?;
    }
    Ok(())
}

fn import(cx: &mut Cx) -> R<()> {
    let (p, literal) = cx.paths();
    let skip = cx.int("Skip").unwrap_or(0).max(0) as usize;
    let first = cx.int("First").map_or(usize::MAX, |n| n.max(0) as usize);
    for p in p {
        let mut f = cx.sh.expand_files(&[p.clone()], literal).unwrap_or_default();
        if f.is_empty() {
            f.push(cx.sh.resolve_fs_path(&p));
        }
        for f in f {
            let t = match std::fs::read(&f) {
                Ok(b) => crate::xmlobj::decode(&b),
                Err(_) => files::read(&f, None)?,
            };
            if cx.switch("IncludeTotalCount") {
                cx.write(Value::str("Unknown total count"))?;
            }
            for v in parse(cx.sh, &t)?.into_iter().skip(skip).take(first) {
                cx.write(v)?;
            }
        }
    }
    Ok(())
}

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("convertto-clixml", CmdletEntry::New(|| Box::new(ToCli(None, 2)))),
        ("convertfrom-clixml", CmdletEntry::Proc(from_cli)),
        ("export-clixml", CmdletEntry::New(|| Box::new(Export { ser: None, depth: 2, out: None, path: String::new(), enc: rsh_core::encoding::Enc::Utf8 }))),
        ("import-clixml", CmdletEntry::Proc(import)),
    ]);
    // [PSSerializer]::Serialize and ::Deserialize
    sh.ext.statics.push(Rc::new(|sh, ty, m, a| {
        let a = a.filter(|a| ty == "System.Management.Automation.PSSerializer" && !a.is_empty())?;
        match (m.to_ascii_lowercase().as_str(), a.len()) {
            ("serialize", 1 | 2) => {
                let d = a.get(1).and_then(|d| d.as_i64()).unwrap_or(1).max(1) as usize;
                Some(serialize(sh, &a[..1], d).map(Value::string))
            }
            ("deserialize", 1) => Some(parse(sh, &a[0].to_str()).map(Value::from_output)),
            _ => None,
        }
    }));
}
