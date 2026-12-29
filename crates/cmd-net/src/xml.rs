//! Private XML reader for feeds, package manifests and web answers. The
//! public `[xml]` type is used for output as soon as a session provides it.

use rsh_core::dotnet::s;
use rsh_core::interp::Shell;
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::rc::Rc;

#[derive(Debug, Default)]
pub struct Node {
    /// Qualified name; `#text`, `#cdata-section`, `#comment`, `xml` or
    /// `#document` for other nodes.
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub kids: Vec<Rc<Node>>,
    pub text: String,
}

impl Node {
    pub fn is_elem(&self) -> bool {
        !self.name.starts_with('#') && self.name != "xml"
    }
    /// Name without its prefix.
    pub fn local(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or("")
    }
    pub fn elems(&self) -> impl Iterator<Item = &Rc<Node>> {
        self.kids.iter().filter(|k| k.is_elem())
    }
    pub fn child(&self, local: &str) -> Option<&Rc<Node>> {
        self.elems().find(|k| k.local().eq_ignore_ascii_case(local))
    }
    pub fn attr(&self, n: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.0.eq_ignore_ascii_case(n)).map(|a| a.1.as_str())
    }
    pub fn inner_text(&self) -> String {
        if self.name == "#comment" {
            return String::new();
        }
        self.text.clone() + &self.kids.iter().map(|k| k.inner_text()).collect::<String>()
    }
    pub fn child_text(&self, local: &str) -> String {
        self.child(local).map(|c| c.inner_text().trim().to_string()).unwrap_or_default()
    }
    pub fn find_all(self: &Rc<Self>, name: &str, out: &mut Vec<Rc<Node>>) {
        for k in self.elems() {
            if name == "*" || k.name == name {
                out.push(k.clone());
            }
            k.find_all(name, out);
        }
    }
    pub fn outer(&self) -> String {
        let esc = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        match self.name.as_str() {
            "#text" => esc(&self.text),
            "#cdata-section" => format!("<![CDATA[{}]]>", self.text),
            "#comment" => format!("<!--{}-->", self.text),
            "#document" => self.inner(),
            "xml" => format!("<?xml{}?>", self.attrs.iter().map(|a| format!(" {}=\"{}\"", a.0, a.1)).collect::<String>()),
            n => {
                let a: String = self.attrs.iter().map(|a| format!(" {}=\"{}\"", a.0, esc(&a.1).replace('"', "&quot;"))).collect();
                if self.kids.is_empty() { format!("<{n}{a} />") } else { format!("<{n}{a}>{}</{n}>", self.inner()) }
            }
        }
    }
    fn inner(&self) -> String {
        self.kids.iter().map(|k| k.outer()).collect()
    }
}

struct P<'a> {
    t: &'a str,
    i: usize,
}

fn name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
}

fn unescape(t: &str) -> Option<String> {
    // Line ends are unified before references are decoded: `&#xD;` stays.
    let t = t.replace("\r\n", "\n");
    if !t.contains('&') {
        return Some(t);
    }
    let mut o = String::with_capacity(t.len());
    let mut r = t.as_str();
    while let Some(i) = r.find('&') {
        o.push_str(&r[..i]);
        let e = r[i..].find(';')? + i;
        let n = &r[i + 1..e];
        match n {
            "amp" => o.push('&'),
            "lt" => o.push('<'),
            "gt" => o.push('>'),
            "quot" => o.push('"'),
            "apos" => o.push('\''),
            n => {
                let n = n.strip_prefix('#')?;
                let c = match n.strip_prefix('x') {
                    Some(h) => u32::from_str_radix(h, 16).ok()?,
                    None => n.parse().ok()?,
                };
                o.push(char::from_u32(c)?);
            }
        }
        r = &r[e + 1..];
    }
    o.push_str(r);
    Some(o)
}

/// Parses a well-formed document; `None` for anything else.
pub fn parse(t: &str) -> Option<Rc<Node>> {
    let mut p = P { t: t.trim_start_matches('\u{feff}'), i: 0 };
    let mut doc = Node { name: "#document".into(), ..Default::default() };
    if !p.t.trim_start().starts_with('<') {
        return None;
    }
    p.content(&mut doc, 0)?;
    (p.i == p.t.len() && doc.elems().count() == 1 && !doc.kids.iter().any(|k| k.name == "#text" && !k.text.trim().is_empty())).then(|| Rc::new(doc))
}

impl P<'_> {
    fn rest(&self) -> &str {
        &self.t[self.i..]
    }
    fn until(&mut self, end: &str) -> Option<String> {
        let n = self.rest().find(end)?;
        let r = self.rest()[..n].to_string();
        self.i += n + end.len();
        Some(r)
    }
    fn name(&mut self) -> Option<String> {
        let n = self.rest().find(|c| !name_char(c)).unwrap_or(self.rest().len());
        let r = self.rest()[..n].to_string();
        self.i += n;
        (!r.is_empty() && !r.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.')).then_some(r)
    }
    fn ws(&mut self) {
        self.i += self.rest().len() - self.rest().trim_start().len();
    }
    /// Reads child nodes up to the closing tag of `of`.
    fn content(&mut self, of: &mut Node, depth: usize) -> Option<()> {
        if depth > 500 {
            return None;
        }
        loop {
            let r = self.rest();
            if r.is_empty() {
                return (depth == 0).then_some(());
            }
            if !r.starts_with('<') {
                let n = r.find('<').unwrap_or(r.len());
                let t = unescape(&r[..n])?;
                self.i += n;
                of.kids.push(Rc::new(Node { name: "#text".into(), text: t, ..Default::default() }));
            } else if r.starts_with("<!--") {
                self.i += 4;
                let t = self.until("-->")?;
                of.kids.push(Rc::new(Node { name: "#comment".into(), text: t, ..Default::default() }));
            } else if r.starts_with("<![CDATA[") {
                self.i += 9;
                let t = self.until("]]>")?;
                of.kids.push(Rc::new(Node { name: "#cdata-section".into(), text: t, ..Default::default() }));
            } else if r.starts_with("<?") {
                self.i += 2;
                let n = self.name()?;
                let t = self.until("?>")?;
                if n == "xml" {
                    let mut q = P { t: &t, i: 0 };
                    of.kids.push(Rc::new(Node { name: n, attrs: q.attrs()?, ..Default::default() }));
                }
            } else if r.starts_with("<!") {
                // DOCTYPE, with an optional internal subset.
                let (sq, gt) = (r.find('['), r.find('>')?);
                let n = match sq {
                    Some(s) if s < gt => r.find("]>").or_else(|| r.find("] >"))? + 2,
                    _ => gt + 1,
                };
                self.i += n;
            } else if r.starts_with("</") {
                self.i += 2;
                let n = self.name()?;
                self.ws();
                if n != of.name || !self.rest().starts_with('>') {
                    return None;
                }
                self.i += 1;
                return Some(());
            } else {
                self.i += 1;
                let name = self.name()?;
                let mut e = Node { name, attrs: self.attrs()?, ..Default::default() };
                if self.rest().starts_with("/>") {
                    self.i += 2;
                } else if self.rest().starts_with('>') {
                    self.i += 1;
                    self.content(&mut e, depth + 1)?;
                } else {
                    return None;
                }
                of.kids.push(Rc::new(e));
            }
        }
    }
    fn attrs(&mut self) -> Option<Vec<(String, String)>> {
        let mut a = vec![];
        loop {
            let before = self.i;
            self.ws();
            if self.rest().is_empty() || self.rest().starts_with(['>', '/', '?']) {
                return Some(a);
            }
            if before == self.i {
                return None;
            }
            let n = self.name()?;
            self.ws();
            if !self.rest().starts_with('=') {
                return None;
            }
            self.i += 1;
            self.ws();
            let q = self.rest().chars().next().filter(|c| matches!(c, '"' | '\''))?;
            self.i += 1;
            let v = self.until(&q.to_string())?;
            if v.contains('<') || a.iter().any(|x: &(String, String)| x.0 == n) {
                return None;
            }
            a.push((n, unescape(&v)?));
        }
    }
}

/// Minimal stand-in for `XmlDocument` and `XmlElement`.
pub struct XmlObj(pub Rc<Node>);
impl XmlObj {
    /// Elements that only hold text read as strings.
    fn simple(n: &Rc<Node>) -> Value {
        if n.attrs.is_empty() && !n.kids.iter().any(|k| k.is_elem()) { Value::string(n.inner_text()) } else { Value::native(XmlObj(n.clone())) }
    }
}
impl NativeObj for XmlObj {
    fn type_name(&self) -> Rc<str> {
        if self.0.name == "#document" { "System.Xml.XmlDocument" } else { "System.Xml.XmlElement" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Xml.XmlNode".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = self.0.attrs.iter().map(|a| a.0.as_str().into()).collect();
        for k in &self.0.kids {
            if (k.is_elem() || k.name == "#text" || k.name == "xml") && !(k.name == "#text" && k.text.trim().is_empty()) && !v.iter().any(|x| **x == *k.name) {
                v.push(k.name.as_str().into());
            }
        }
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetAttribute", "GetElementsByTagName", "HasAttribute"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let x = &self.0;
        if let Some(a) = x.attr(n) {
            return Some(Value::str(a));
        }
        let mut v: Vec<Value> = x.elems().filter(|k| k.name.eq_ignore_ascii_case(n)).map(Self::simple).collect();
        match v.len() {
            0 => {}
            1 => return v.pop(),
            _ => return Some(Value::array(v)),
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "#text" | "innertext" => Value::string(x.inner_text()),
            "name" => Value::str(&x.name),
            "localname" => Value::str(x.local()),
            "outerxml" => Value::string(x.outer()),
            "innerxml" => Value::string(x.inner()),
            "childnodes" => Value::array(x.elems().map(|k| Value::native(XmlObj(k.clone()))).collect()),
            "documentelement" => x.elems().next().map_or(Value::Null, |k| Value::native(XmlObj(k.clone()))),
            "haschildnodes" => Value::Bool(!x.kids.is_empty()),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "getattribute" => Value::str(self.0.attr(&s(a, 0)).unwrap_or("")),
            "hasattribute" => Value::Bool(self.0.attr(&s(a, 0)).is_some()),
            "getelementsbytagname" => {
                let mut v = vec![];
                self.0.find_all(&s(a, 0), &mut v);
                Value::array(v.into_iter().map(|k| Value::native(XmlObj(k))).collect())
            }
            _ => return None,
        }))
    }
    fn to_str(&self) -> String {
        if self.0.name == "#document" { "#document".into() } else { self.0.name.clone() }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The document as the session's `[xml]` type, or the stand-in.
pub fn document(sh: &mut Shell, text: &str) -> Option<Value> {
    let n = parse(text)?;
    match sh.convert(&Value::str(text), &Ty::Named("System.Xml.XmlDocument".into())) {
        Ok(v) if !matches!(v, Value::Str(_)) => Some(v),
        _ => Some(Value::native(XmlObj(n))),
    }
}
