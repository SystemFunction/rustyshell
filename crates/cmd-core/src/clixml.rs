//! CLIXML, the XML form PowerShell uses to hand objects to another process.
//! Reachable from scripts as `[System.Management.Automation.PSSerializer]`.

use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::fmt::Write;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    sh.ext.statics.push(Rc::new(|sh, ty, n, a| {
        let a = a.filter(|_| ty == "System.Management.Automation.PSSerializer")?;
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("serialize", 1 | 2) => serialize(sh, &a[0], a.get(1).and_then(|d| d.as_i64()).unwrap_or(1)).map(Value::string),
            ("deserialize", 1) => deserialize(sh, &a[0].to_string_lossy()).map(|mut v| if v.len() == 1 { v.remove(0) } else { Value::array(v) }),
            ("deserializeaslist", 1) => deserialize(sh, &a[0].to_string_lossy()).map(Value::array),
            _ => return None,
        })
    }));
}

// ---- writing ---------------------------------------------------------------------------

pub fn serialize(sh: &mut Shell, v: &Value, depth: i64) -> R<String> {
    let mut w = Writer { out: String::from("<Objs Version=\"1.1.0.1\" xmlns=\"http://schemas.microsoft.com/powershell/2004/04\">\r\n"), id: 0, types: Vec::new() };
    w.value(sh, v, None, depth, 1)?;
    w.out += "</Objs>";
    Ok(w.out)
}

struct Writer {
    out: String,
    id: usize,
    /// Type name lists already written, by their number.
    types: Vec<Vec<Rc<str>>>,
}

/// Escapes text for an element. Control characters become `_x000A_`.
fn escape(s: &str, attr: bool) -> String {
    let mut o = String::with_capacity(s.len());
    let mut units = [0u16; 2];
    for (i, c) in s.char_indices() {
        match c {
            '<' => o += "&lt;",
            '>' => o += "&gt;",
            '&' => o += "&amp;",
            '"' if attr => o += "&quot;",
            '_' if s[i + 1..].starts_with(['x', 'X']) => o += "_x005F_",
            c if (c as u32) < 32 || (0x7f..0xa0).contains(&(c as u32)) || matches!(c as u32, 0xfffe | 0xffff) => {
                let _ = write!(o, "_x{:04X}_", c as u32);
            }
            c if c as u32 > 0xffff => {
                for u in c.encode_utf16(&mut units) {
                    let _ = write!(o, "_x{u:04X}_");
                }
            }
            c => o.push(c),
        }
    }
    o
}

impl Writer {
    fn line(&mut self, ind: usize, s: &str) {
        for _ in 0..ind {
            self.out += "  ";
        }
        self.out += s;
        self.out += "\r\n";
    }

    fn simple(&mut self, tag: &str, text: &str, name: Option<&str>, ind: usize) {
        let n = name.map(|n| format!(" N=\"{}\"", escape(n, true))).unwrap_or_default();
        let s = if text.is_empty() && tag != "S" { format!("<{tag}{n} />") } else { format!("<{tag}{n}>{text}</{tag}>") };
        self.line(ind, &s);
    }

    fn open(&mut self, name: Option<&str>, types: &[Rc<str>], ind: usize) {
        let n = name.map(|n| format!(" N=\"{}\"", escape(n, true))).unwrap_or_default();
        let id = self.id;
        self.id += 1;
        self.line(ind, &format!("<Obj{n} RefId=\"{id}\">"));
        if types.is_empty() {
            return;
        }
        match self.types.iter().position(|t| t == types) {
            Some(i) => self.line(ind + 1, &format!("<TNRef RefId=\"{i}\" />")),
            None => {
                self.line(ind + 1, &format!("<TN RefId=\"{}\">", self.types.len()));
                for t in types {
                    self.line(ind + 2, &format!("<T>{}</T>", escape(t, false)));
                }
                self.line(ind + 1, "</TN>");
                self.types.push(types.to_vec());
            }
        }
    }

    fn value(&mut self, sh: &mut Shell, v: &Value, name: Option<&str>, depth: i64, ind: usize) -> R<()> {
        let simple = |t: &'static str, s: String| Some((t, s));
        let s = match v {
            Value::Null | Value::Empty => simple("Nil", String::new()),
            Value::Bool(b) => simple("B", b.to_string()),
            Value::Char(c) => simple("C", (*c as u32).to_string()),
            Value::Byte(x) => simple("By", x.to_string()),
            Value::SByte(x) => simple("SB", x.to_string()),
            Value::Short(x) => simple("I16", x.to_string()),
            Value::UShort(x) => simple("U16", x.to_string()),
            Value::Int(x) => simple("I32", x.to_string()),
            Value::UInt(x) => simple("U32", x.to_string()),
            Value::Long(x) => simple("I64", x.to_string()),
            Value::ULong(x) => simple("U64", x.to_string()),
            Value::Single(x) => simple("Sg", rsh_core::num::fmt_single(*x)),
            Value::Double(x) => simple("Db", rsh_core::num::fmt_double(*x)),
            Value::Decimal(x) => simple("D", x.to_string()),
            Value::Str(s) => simple("S", escape(s, false)),
            Value::Date(d) => simple("DT", rsh_core::datetime::format(d, "yyyy-MM-ddTHH:mm:ss.FFFFFFFK", &rsh_core::culture::invariant())),
            Value::Span(t) => simple("TS", iso_span(*t)),
            Value::Guid(_) => simple("G", v.to_string_lossy()),
            Value::Block(b) => simple("SBK", escape(b.text(), false)),
            Value::Native(n) => match &*n.type_name() {
                "System.Uri" => simple("URI", escape(&v.to_string_lossy(), false)),
                "System.Version" => simple("Version", v.to_string_lossy()),
                _ => None,
            },
            Value::Array(_) if &*v.type_name() == "System.Byte[]" => {
                let b: Vec<u8> = v.to_vec().iter().filter_map(|x| x.as_i64()).map(|x| x as u8).collect();
                simple("BA", rsh_core::dotnet::statics::base64(&b))
            }
            _ => None,
        };
        if let Some((t, s)) = s {
            self.simple(t, &s, name, ind);
            return Ok(());
        }
        let types = v.type_names();
        let custom = matches!(v, Value::Obj(o) if o.is_custom()) && types.first().is_some_and(|t| t.ends_with("PSCustomObject"));
        let holder = custom || matches!(v, Value::Hash(_)) || v.as_entries().is_some() || v.enumerate().is_some();
        // Lists, tables and custom objects do not count as a level.
        if depth < 1 && !holder && !matches!(v, Value::Enum(..)) || ind > 100 {
            let t = sh.to_str(v)?;
            self.simple("S", &escape(&t, false), name, ind);
            return Ok(());
        }
        if let Value::Enum(_, n) = v {
            self.open(name, &types, ind);
            self.simple("ToString", &escape(&v.to_string_lossy(), false), None, ind + 1);
            self.simple("I32", &n.to_string(), None, ind + 1);
            self.line(ind, "</Obj>");
            return Ok(());
        }
        let entries = match v {
            Value::Hash(h) => Some(h.entries()),
            v => v.as_entries(),
        };
        if let Some(l) = entries {
            self.open(name, &types, ind);
            self.line(ind + 1, "<DCT>");
            for (k, x) in l {
                self.line(ind + 2, "<En>");
                self.value(sh, &k, Some("Key"), depth, ind + 3)?;
                self.value(sh, &x, Some("Value"), depth, ind + 3)?;
                self.line(ind + 2, "</En>");
            }
            self.line(ind + 1, "</DCT>");
            self.line(ind, "</Obj>");
            return Ok(());
        }
        if let Some(l) = v.enumerate() {
            self.open(name, &types, ind);
            self.line(ind + 1, "<LST>");
            for x in l {
                self.value(sh, &x, None, depth, ind + 2)?;
            }
            self.line(ind + 1, "</LST>");
            self.line(ind, "</Obj>");
            return Ok(());
        }
        self.open(name, &types, ind);
        if !custom {
            let t = sh.to_str(v)?;
            self.simple("ToString", &escape(&t, false), None, ind + 1);
        }
        let props = sh.prop_names(v).unwrap_or_default();
        if !props.is_empty() {
            let tag = if custom { "MS" } else { "Props" };
            self.line(ind + 1, &format!("<{tag}>"));
            for p in props {
                let x = sh.try_member(v, &p).ok().flatten().unwrap_or(Value::Null);
                self.value(sh, &x, Some(&p), if custom { depth } else { depth - 1 }, ind + 2)?;
            }
            self.line(ind + 1, &format!("</{tag}>"));
        }
        self.line(ind, "</Obj>");
        Ok(())
    }
}

/// `P1DT2H3M4.5S`
fn iso_span(t: i64) -> String {
    let u = t.unsigned_abs();
    let (d, rest) = (u / 864_000_000_000, u % 864_000_000_000);
    let (h, m, s, f) = (rest / 36_000_000_000, rest / 600_000_000 % 60, rest / 10_000_000 % 60, rest % 10_000_000);
    let mut o = String::from(if t < 0 { "-P" } else { "P" });
    if d > 0 {
        let _ = write!(o, "{d}D");
    }
    if rest > 0 || d == 0 {
        o.push('T');
        if h > 0 {
            let _ = write!(o, "{h}H");
        }
        if m > 0 {
            let _ = write!(o, "{m}M");
        }
        if s > 0 || f > 0 || (h, m) == (0, 0) {
            let _ = write!(o, "{s}");
            if f > 0 {
                let _ = write!(o, ".{}", format!("{f:07}").trim_end_matches('0'));
            }
            o.push('S');
        }
    }
    o
}

fn read_span(s: &str) -> Option<i64> {
    let (neg, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
    let s = s.strip_prefix('P')?;
    let (date, time) = s.split_once('T').unwrap_or((s, ""));
    let mut t = 0f64;
    let mut whole = 0i64;
    for (part, units) in [(date, &[('D', 86_400i64)][..]), (time, &[('H', 3600), ('M', 60), ('S', 1)][..])] {
        let mut n = String::new();
        for c in part.chars() {
            if let Some((_, u)) = units.iter().find(|x| x.0 == c) {
                match n.split_once('.') {
                    Some((a, f)) => {
                        whole += a.parse::<i64>().ok()? * u;
                        t += format!("0.{f}").parse::<f64>().ok()?;
                    }
                    None => whole += n.parse::<i64>().ok()? * u,
                }
                n.clear();
            } else {
                n.push(c);
            }
        }
    }
    let r = whole * 10_000_000 + (t * 1e7).round() as i64;
    Some(if neg { -r } else { r })
}

// ---- reading ----------------------------------------------------------------------------

pub struct Node<'a> {
    pub name: &'a str,
    attrs: Vec<(&'a str, String)>,
    pub kids: Vec<Node<'a>>,
    pub text: String,
}

impl<'a> Node<'a> {
    fn attr(&self, n: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.0 == n).map(|a| a.1.as_str())
    }
    pub fn kid(&self, n: &str) -> Option<&Node<'a>> {
        self.kids.iter().find(|k| k.name == n)
    }
    /// Trimmed text of a child element.
    pub fn value(&self, n: &str) -> Option<&str> {
        self.kid(n).map(|k| k.text.trim())
    }
    pub fn all<'b>(&'b self, n: &'b str) -> impl Iterator<Item = &'b Node<'a>> + 'b {
        self.kids.iter().filter(move |k| k.name == n)
    }
}

fn entities(s: &str) -> String {
    let Some(i) = s.find('&') else { return s.into() };
    let mut o = String::from(&s[..i]);
    let mut rest = &s[i..];
    while let Some(i) = rest.find('&') {
        o += &rest[..i];
        rest = &rest[i..];
        let Some(e) = rest.find(';') else { break };
        let n = &rest[1..e];
        let c = match n {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            n => n.strip_prefix("#x").and_then(|h| u32::from_str_radix(h, 16).ok()).or_else(|| n.strip_prefix('#').and_then(|d| d.parse().ok())).and_then(char::from_u32),
        };
        match c {
            Some(c) => o.push(c),
            None => o += &rest[..=e],
        }
        rest = &rest[e + 1..];
    }
    o + rest
}

/// Replaces `_x000A_` by the character it stands for.
fn unescape(s: &str) -> String {
    if !s.contains("_x") && !s.contains("_X") {
        return s.into();
    }
    let mut units: Vec<u16> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let r = &s[i..];
        if r.len() >= 7 && (r.starts_with("_x") || r.starts_with("_X")) && r.as_bytes()[6] == b'_' {
            if let Some(n) = r.get(2..6).and_then(|h| u16::from_str_radix(h, 16).ok()) {
                units.push(n);
                i += 7;
                continue;
            }
        }
        let c = r.chars().next().unwrap();
        units.extend(c.encode_utf16(&mut [0; 2]).iter());
        i += c.len_utf8();
    }
    String::from_utf16_lossy(&units)
}

/// Reads a document; the error names the line and column of the problem.
pub fn parse(s: &str) -> Result<Node<'_>, String> {
    let at = |i: usize| {
        let l = s[..i].matches('\n').count() + 1;
        let c = s[..i].rsplit('\n').next().unwrap_or("").chars().count() + 1;
        (l, c)
    };
    let fail = |m: &str, i: usize| {
        let (l, c) = at(i);
        Err(format!("{m} Line {l}, position {c}."))
    };
    let mut stack: Vec<(Node, usize)> = vec![(Node { name: "", attrs: vec![], kids: vec![], text: String::new() }, 0)];
    let mut i = 0;
    while let Some(k) = s[i..].find('<') {
        let last = &mut stack.last_mut().unwrap().0;
        last.text += &entities(&s[i..i + k]);
        i += k;
        let special = [("<!--", "-->"), ("<![CDATA[", "]]>")].iter().find(|x| s[i..].starts_with(x.0));
        if let Some((open, close)) = special {
            let Some(e) = s[i..].find(close) else { return fail("Unexpected end of file has occurred.", s.len()) };
            if open.len() > 4 {
                last.text += &s[i + open.len()..i + e];
            }
            i += e + close.len();
            continue;
        }
        let Some(e) = s[i..].find('>').map(|e| e + i) else { return fail("Unexpected end of file has occurred.", s.len()) };
        let start = i;
        let tag = &s[i + 1..e];
        i = e + 1;
        if tag.starts_with(['?', '!']) {
            continue;
        }
        if let Some(name) = tag.strip_prefix('/') {
            let name = name.trim();
            if stack.len() < 2 {
                return fail("Unexpected end tag.", start + 2);
            }
            let (n, from) = stack.pop().unwrap();
            if n.name != name {
                let (l, c) = at(from + 1);
                return fail(&format!("The '{}' start tag on line {l} position {c} does not match the end tag of '{name}'.", n.name), start + 2);
            }
            stack.last_mut().unwrap().0.kids.push(n);
            continue;
        }
        let empty = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, mut rest) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        if let Some(c) = name.chars().next().filter(|c| !c.is_alphabetic() && *c != '_') {
            return fail(&format!("Name cannot begin with the '{c}' character, hexadecimal value 0x{:02X}.", c as u32), start + 2);
        }
        let mut attrs = Vec::new();
        while let Some((n, r)) = rest.split_once('=') {
            let r = r.trim_start();
            let end = r.chars().next().filter(|q| *q == '"' || *q == '\'').and_then(|q| r[1..].find(q));
            let Some(e) = end else { return fail("An attribute value is not quoted.", start + 2) };
            attrs.push((n.trim(), entities(&r[1..e + 1])));
            rest = &r[e + 2..];
        }
        let n = Node { name, attrs, kids: vec![], text: String::new() };
        if empty { stack.last_mut().unwrap().0.kids.push(n) } else { stack.push((n, start)) }
    }
    if stack.len() > 1 {
        return fail(&format!("Unexpected end of file has occurred. The following elements are not closed: {}.", stack[1..].iter().rev().map(|n| n.0.name).collect::<Vec<_>>().join(", ")), s.len());
    }
    let root = stack.pop().unwrap().0;
    if root.kids.is_empty() { Err("Root element is missing.".into()) } else { Ok(root) }
}

pub fn deserialize(sh: &mut Shell, s: &str) -> R<Vec<Value>> {
    let root = parse(s).ok().and_then(|mut r| r.kids.pop()).filter(|r| r.name == "Objs");
    let Some(root) = root else {
        return throw("System.Xml.XmlException", "The text is not valid CLIXML.", "XmlException", "NotSpecified", Value::Null);
    };
    let mut r = Reader { types: Vec::new(), objs: Vec::new() };
    root.kids.iter().map(|k| r.value(sh, k)).collect()
}

struct Reader {
    types: Vec<(String, Vec<Rc<str>>)>,
    objs: Vec<(String, Value)>,
}

impl Reader {
    fn value(&mut self, sh: &mut Shell, n: &Node) -> R<Value> {
        let t = n.text.as_str();
        let conv = |sh: &mut Shell, ty: Ty| sh.convert(&Value::str(t.trim()), &ty);
        Ok(match n.name {
            "Nil" => Value::Null,
            "S" | "XD" => Value::string(unescape(t)),
            "B" => Value::Bool(t.trim().eq_ignore_ascii_case("true")),
            "C" => Value::Char(t.trim().parse().ok().and_then(char::from_u32).unwrap_or('\0')),
            "By" => conv(sh, Ty::Byte)?,
            "SB" => conv(sh, Ty::SByte)?,
            "I16" => conv(sh, Ty::Short)?,
            "U16" => conv(sh, Ty::UShort)?,
            "I32" => conv(sh, Ty::Int)?,
            "U32" => conv(sh, Ty::UInt)?,
            "I64" => conv(sh, Ty::Long)?,
            "U64" => conv(sh, Ty::ULong)?,
            "Sg" => conv(sh, Ty::Single)?,
            "Db" => conv(sh, Ty::Double)?,
            "D" => conv(sh, Ty::Decimal)?,
            "DT" => conv(sh, Ty::DateTime)?,
            "TS" => Value::Span(read_span(t.trim()).unwrap_or(0)),
            "G" => conv(sh, Ty::Guid)?,
            "SBK" => Value::string(unescape(t)),
            "URI" | "Version" => {
                let ty = if n.name == "URI" { "System.Uri" } else { "System.Version" };
                rsh_core::dotnet::parse_native(ty, &unescape(t)).unwrap_or_else(|| Value::string(unescape(t)))
            }
            "BA" => {
                let ty = Value::Type(Rc::new(sh.resolve_type("System.Convert").unwrap_or(Ty::Object)));
                sh.static_call(&ty, "FromBase64String", &[Value::str(t.trim())])?
            }
            "Ref" => self.objs.iter().find(|o| Some(o.0.as_str()) == n.attr("RefId")).map_or(Value::Null, |o| o.1.clone()),
            "Obj" => self.object(sh, n)?,
            _ => Value::string(unescape(t)),
        })
    }

    fn object(&mut self, sh: &mut Shell, n: &Node) -> R<Value> {
        let mut types: Vec<Rc<str>> = Vec::new();
        let mut text = None;
        let mut base = None;
        let mut props: Vec<(String, Value)> = Vec::new();
        for k in &n.kids {
            match k.name {
                "TN" => {
                    types = k.kids.iter().map(|t| unescape(&t.text).into()).collect();
                    self.types.push((k.attr("RefId").unwrap_or("").into(), types.clone()));
                }
                "TNRef" => types = self.types.iter().find(|t| Some(t.0.as_str()) == k.attr("RefId")).map(|t| t.1.clone()).unwrap_or_default(),
                "ToString" => text = Some(unescape(&k.text)),
                "Props" | "MS" => {
                    for p in &k.kids {
                        let v = self.value(sh, p)?;
                        props.push((unescape(p.attr("N").unwrap_or("")), v));
                    }
                }
                "LST" | "IE" | "QUE" | "STK" => {
                    let items = k.kids.iter().map(|x| self.value(sh, x)).collect::<R<Vec<_>>>()?;
                    let fixed = types.first().is_some_and(|t| t.ends_with("[]"));
                    base = Some(if fixed { Value::array(items) } else { Value::list(ArrKind::ArrayList, Ty::Object, items) });
                }
                "DCT" => {
                    let h = PsHash::table();
                    for e in &k.kids {
                        let mut kv = (Value::Null, Value::Null);
                        for x in &e.kids {
                            let v = self.value(sh, x)?;
                            if x.attr("N") == Some("Key") { kv.0 = v } else { kv.1 = v }
                        }
                        h.set(kv.0, kv.1);
                    }
                    base = Some(Value::hash(h));
                }
                _ => base = Some(self.value(sh, k)?),
            }
        }
        let v = match base {
            // Lists, tables and simple values keep their form.
            Some(b) if props.is_empty() => b,
            b => {
                let o = PsObject::custom();
                if !types.is_empty() {
                    // The type is marked: methods did not travel along.
                    *o.types.borrow_mut() = types.iter().map(|t| if t.starts_with("Deserialized.") { t.clone() } else { format!("Deserialized.{t}").into() }).collect::<Vec<Rc<str>>>().into();
                }
                for (k, v) in props {
                    o.set(&k, v);
                }
                if let Some(t) = text {
                    o.members.borrow_mut().set("ToString".into(), Member::Note(Value::string(t)));
                }
                if let Some(b) = b {
                    *o.base.borrow_mut() = b;
                }
                Value::Obj(Rc::new(o))
            }
        };
        if let Some(r) = n.attr("RefId") {
            self.objs.push((r.into(), v.clone()));
        }
        Ok(v)
    }
}
