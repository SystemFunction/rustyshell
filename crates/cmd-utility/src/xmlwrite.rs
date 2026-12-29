//! `XmlWriter`, `XmlTextWriter` and `XmlReader`. Both work on the document
//! model: the writer collects nodes and serializes them when flushed.

use crate::xml::{self, Kind, Node, NodeRef};
use crate::xmlobj::{check_name, source_text, XNode};
use rsh_core::as_any;
use rsh_core::encoding::Enc;
use rsh_core::error::io;
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::types::enum_int;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct XmlWriter {
    to: Value,
    legacy: bool,
    top: NodeRef,
    open: RefCell<Vec<NodeRef>>,
    /// Attribute being written with `WriteStartAttribute`.
    attr: RefCell<Option<(String, String, String)>>,
    indent: RefCell<Option<String>>,
    nl: String,
    omit: bool,
    enc: Enc,
    done: Cell<usize>,
}

impl XmlWriter {
    fn cur(&self) -> NodeRef {
        self.open.borrow().last().cloned().unwrap_or_else(|| self.top.clone())
    }
    fn is_text(&self) -> bool {
        matches!(&self.to, Value::Native(n) if n.all_type_names().iter().any(|t| matches!(&**t, "System.IO.StringWriter" | "System.Text.StringBuilder")))
    }
    fn enc_name(&self) -> &'static str {
        match self.enc {
            _ if self.is_text() => "utf-16",
            Enc::Utf16Le | Enc::Utf16Be => "utf-16",
            Enc::Utf32Le => "utf-32",
            Enc::Ascii => "us-ascii",
            Enc::Latin1 => "iso-8859-1",
            _ => "utf-8",
        }
    }
    /// Adds a copy of a node.
    pub fn tree(&self, _: &mut Shell, n: &NodeRef) -> R<()> {
        let cur = self.cur();
        if n.kind == Kind::Document {
            for k in n.kids.borrow().iter() {
                if k.kind == Kind::Declaration && !self.legacy {
                    continue;
                }
                cur.append(k.deep_clone(true));
            }
        } else if n.kind == Kind::Attribute {
            cur.set_attr(&n.name, &n.ns, &n.value.borrow());
        } else {
            cur.append(n.deep_clone(true));
        }
        Ok(())
    }
    pub fn flush(&self, sh: &mut Shell) -> R<()> {
        if !self.open.borrow().is_empty() {
            return Ok(());
        }
        let mut t = match &*self.indent.borrow() {
            Some(i) => xml::pretty_with(&self.top, i, &self.nl, self.legacy),
            None => xml::outer(&self.top),
        };
        if !self.legacy && !self.omit && !t.is_empty() && !t.starts_with("<?xml") {
            let nl = if self.indent.borrow().is_some() { &*self.nl } else { "" };
            t = format!("<?xml version=\"1.0\" encoding=\"{}\"?>{nl}{t}", self.enc_name());
        }
        let Some(new) = t.get(self.done.get()..).filter(|n| !n.is_empty()) else { return Ok(()) };
        let first = self.done.get() == 0;
        self.done.set(t.len());
        let bytes = || {
            let mut b = if first { self.enc.bom().to_vec() } else { vec![] };
            b.extend(self.enc.encode(new));
            b
        };
        if let Some(s) = self.to.as_native::<rsh_core::dotnet::io::Stream>() {
            return io(s.write_bytes(&bytes()), "stream");
        }
        if let Value::Native(n) = &self.to {
            let m = if n.all_type_names().iter().any(|t| &**t == "System.Text.StringBuilder") { "Append" } else { "Write" };
            return sh.call_member(&self.to, m, &[Value::str(new)]).map(|_| ());
        }
        use std::io::Write;
        let p = self.to.to_str();
        io(std::fs::OpenOptions::new().append(true).create(true).open(&*p).and_then(|mut f| f.write_all(&bytes())), &p)
    }
    fn name(&self, a: &[Value]) -> R<(String, String)> {
        let s = |i: usize| a[i].to_string_lossy();
        let (q, ns) = match a.len() {
            1 => (s(0), None),
            2 => (s(0), Some(s(1))),
            _ => (if s(0).is_empty() { s(1) } else { format!("{}:{}", s(0), s(1)) }, Some(s(2))),
        };
        check_name(&q)?;
        let ns = ns.unwrap_or_else(|| self.cur().lookup_ns(q.split_once(':').map_or("", |x| x.0)).unwrap_or_default().to_string());
        Ok((q, ns))
    }
}

/// Text form of a value in XML.
pub fn xml_value(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::Date(d) => rsh_core::datetime::format(d, "yyyy-MM-ddTHH:mm:ss.FFFFFFFK", &rsh_core::culture::invariant()),
        v => v.to_string_lossy(),
    }
}

impl NativeObj for XmlWriter {
    fn type_name(&self) -> Rc<str> {
        if self.legacy { "System.Xml.XmlTextWriter" } else { "System.Xml.XmlWellFormedWriter" }.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Xml.XmlWriter".into(), "System.Object".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "Flush", "WriteAttributeString", "WriteCData", "WriteComment", "WriteDocType", "WriteElementString", "WriteEndAttribute", "WriteEndDocument", "WriteEndElement", "WriteFullEndElement", "WriteProcessingInstruction", "WriteRaw", "WriteStartAttribute", "WriteStartDocument", "WriteStartElement", "WriteString", "WriteValue", "WriteWhitespace"]
    }
    fn props(&self) -> Vec<Rc<str>> {
        if self.legacy { vec!["Formatting".into(), "Indentation".into(), "IndentChar".into(), "WriteState".into()] } else { vec!["WriteState".into()] }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let i = self.indent.borrow();
        Some(match n.to_ascii_lowercase().as_str() {
            "formatting" if self.legacy => enum_int("System.Xml.Formatting", i.is_some() as i64),
            "indentation" if self.legacy => Value::Int(i.as_ref().map_or(2, |s| s.len()) as i32),
            "indentchar" if self.legacy => Value::Char(i.as_ref().and_then(|s| s.chars().next()).unwrap_or(' ')),
            "writestate" => Value::str(if !self.open.borrow().is_empty() { "Content" } else if self.top.kids.borrow().is_empty() { "Start" } else { "Prolog" }),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let mut i = self.indent.borrow_mut();
        let unit = i.clone().unwrap_or_else(|| "  ".into());
        match n.to_ascii_lowercase().as_str() {
            "formatting" => *i = (v.to_str().eq_ignore_ascii_case("indented") || v.as_i64() == Some(1)).then_some(unit),
            "indentation" => *i = i.as_ref().map(|_| unit.chars().next().unwrap_or(' ').to_string().repeat(v.as_i64().unwrap_or(2).clamp(0, 64) as usize)),
            "indentchar" => *i = i.as_ref().map(|_| v.to_str().chars().next().unwrap_or(' ').to_string().repeat(unit.chars().count())),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let s = |i: usize| a[i].to_string_lossy();
        let text = |t: String, k: Kind, name: &str| {
            if let Some(x) = &mut *self.attr.borrow_mut() {
                x.2.push_str(&t);
                return;
            }
            self.cur().append(Node::new(k, name, "", &t));
        };
        let r = (|| -> R<Option<Value>> {
            match (l.as_str(), a.len()) {
                ("writestartdocument", 0 | 1) => {
                    let mut v = format!("version=\"1.0\" encoding=\"{}\"", self.enc_name());
                    if let Some(b) = a.first() {
                        v.push_str(if b.truthy() { " standalone=\"yes\"" } else { " standalone=\"no\"" });
                    }
                    if !self.omit {
                        self.top.append(Node::new(Kind::Declaration, "xml", "", &v));
                    }
                }
                ("writestartelement", 1..=3) => {
                    let (q, ns) = self.name(a)?;
                    let e = Node::new(Kind::Element, &q, &ns, "");
                    self.cur().append(e.clone());
                    self.open.borrow_mut().push(e);
                }
                ("writeendelement" | "writefullendelement", 0) => {
                    let Some(e) = self.open.borrow_mut().pop() else {
                        return net_err("System.InvalidOperationException", "There was no XML start tag open.");
                    };
                    if l == "writefullendelement" {
                        e.flag.set(false);
                    }
                }
                ("writeenddocument", 0) => self.open.borrow_mut().clear(),
                ("writeelementstring", 2..=4) => {
                    let (q, ns) = self.name(&a[..a.len() - 1])?;
                    let e = Node::new(Kind::Element, &q, &ns, "");
                    let t = s(a.len() - 1);
                    if !t.is_empty() {
                        e.set_text(&t);
                    }
                    self.cur().append(e);
                }
                ("writeattributestring", 2..=4) => {
                    let (q, ns) = match a.len() {
                        2 => (s(0), String::new()),
                        _ => self.name(&a[..a.len() - 1])?,
                    };
                    let c = self.cur();
                    if c.kind != Kind::Element || !c.kids.borrow().is_empty() {
                        return net_err("System.InvalidOperationException", "Token StartAttribute in state Content would result in an invalid XML document.");
                    }
                    c.set_attr(&q, &ns, &s(a.len() - 1));
                }
                ("writestartattribute", 1..=3) => {
                    let (q, ns) = if a.len() == 1 { (s(0), String::new()) } else { self.name(a)? };
                    *self.attr.borrow_mut() = Some((q, ns, String::new()));
                }
                ("writeendattribute", 0) => {
                    if let Some((q, ns, v)) = self.attr.borrow_mut().take() {
                        self.cur().set_attr(&q, &ns, &v);
                    }
                }
                ("writestring", 1) => {
                    if !s(0).is_empty() {
                        text(s(0), Kind::Text, "#text");
                    }
                }
                ("writewhitespace", 1) => text(s(0), Kind::Text, "#text"),
                ("writevalue", 1) => text(xml_value(&a[0]), Kind::Text, "#text"),
                ("writeraw", 1) => text(s(0), Kind::Text, "#raw"),
                ("writecdata", 1) => text(s(0), Kind::CData, "#cdata-section"),
                ("writecomment", 1) => text(s(0), Kind::Comment, "#comment"),
                ("writeprocessinginstruction", 2) => {
                    if s(0).eq_ignore_ascii_case("xml") {
                        self.top.append(Node::new(Kind::Declaration, "xml", "", &s(1)));
                    } else {
                        text(s(1), Kind::Pi, &s(0));
                    }
                }
                ("writedoctype", 1..=4) => self.top.append(Node::new(Kind::DocType, &s(0), "", &s(0))),
                ("flush", 0) => self.flush(sh)?,
                ("close" | "dispose", 0) => {
                    self.open.borrow_mut().clear();
                    self.flush(sh)?;
                }
                _ => return Ok(None),
            }
            Ok(Some(Value::Empty))
        })();
        r.transpose()
    }
    as_any!();
}

/// Forward reader over a parsed document.
pub struct XmlReader {
    pub text: String,
    /// Keeps the tree alive: children know their parents weakly.
    _doc: NodeRef,
    /// Node, depth and whether it is the end tag.
    ev: Vec<(NodeRef, usize, bool)>,
    at: Cell<isize>,
}

impl XmlReader {
    pub fn create(text: String) -> R<Value> {
        fn walk(n: &NodeRef, d: usize, o: &mut Vec<(NodeRef, usize, bool)>) {
            for k in n.kids.borrow().iter() {
                o.push((k.clone(), d, false));
                if k.kind == Kind::Element && !(k.flag.get() && k.kids.borrow().is_empty()) {
                    walk(k, d + 1, o);
                    o.push((k.clone(), d, true));
                }
            }
        }
        let doc = xml::parse(&text, true).or_else(|e| net_err("System.Xml.XmlException", e))?;
        let mut ev = Vec::new();
        walk(&doc, 0, &mut ev);
        Ok(Value::native(XmlReader { text, _doc: doc, ev, at: Cell::new(-1) }))
    }
    fn cur(&self) -> Option<&(NodeRef, usize, bool)> {
        self.ev.get(usize::try_from(self.at.get()).ok()?)
    }
    fn next(&self) -> bool {
        self.at.set((self.at.get() + 1).min(self.ev.len() as isize));
        self.cur().is_some()
    }
    /// Moves to the next node with content.
    fn content(&self) {
        if self.at.get() < 0 {
            self.next();
        }
        while self.cur().is_some_and(|c| matches!(c.0.kind, Kind::Whitespace | Kind::Comment | Kind::Pi | Kind::Declaration | Kind::DocType)) {
            self.next();
        }
    }
    /// Moves behind the current element.
    fn skip(&self) {
        if let Some((n, _, false)) = self.cur() {
            if let Some(i) = self.ev.iter().position(|e| e.2 && Rc::ptr_eq(&e.0, n)) {
                self.at.set(i as isize);
            }
        }
        self.next();
    }
    fn seek(&self, name: &str) -> bool {
        while self.next() {
            if self.cur().is_some_and(|e| !e.2 && e.0.kind == Kind::Element && *e.0.name == *name) {
                return true;
            }
        }
        false
    }
}
impl NativeObj for XmlReader {
    fn type_name(&self) -> Rc<str> {
        "System.Xml.XmlReader".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["NodeType", "Name", "LocalName", "NamespaceURI", "Prefix", "Value", "Depth", "IsEmptyElement", "HasAttributes", "AttributeCount", "HasValue", "EOF"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "Dispose", "GetAttribute", "IsStartElement", "MoveToContent", "Read", "ReadElementContentAsString", "ReadElementString", "ReadInnerXml", "ReadOuterXml", "ReadString", "ReadToDescendant", "ReadToFollowing", "Skip"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let c = self.cur();
        let x = c.map(|c| &c.0);
        Some(match n.to_ascii_lowercase().as_str() {
            "nodetype" => enum_int("System.Xml.XmlNodeType", match c {
                None => 0,
                Some((_, _, true)) => 15,
                Some((n, ..)) => match n.kind {
                    Kind::Element => 1,
                    Kind::CData => 4,
                    Kind::Pi => 7,
                    Kind::Comment => 8,
                    Kind::DocType => 10,
                    Kind::Whitespace => 13,
                    Kind::Declaration => 17,
                    _ => 3,
                },
            }),
            "name" => Value::str(x.filter(|x| !x.name.starts_with('#')).map_or("", |x| &x.name)),
            "localname" => Value::str(x.filter(|x| !x.name.starts_with('#')).map_or("", |x| x.local())),
            "prefix" => Value::str(x.map_or("", |x| x.prefix())),
            "namespaceuri" => Value::str(x.map_or("", |x| &x.ns)),
            "value" => Value::string(x.filter(|x| x.kind != Kind::Element).map(|x| x.value.borrow().to_string()).unwrap_or_default()),
            "hasvalue" => Value::Bool(x.is_some_and(|x| x.kind != Kind::Element)),
            "depth" => Value::Int(c.map_or(0, |c| c.1) as i32),
            "isemptyelement" => Value::Bool(x.is_some_and(|x| x.kind == Kind::Element && x.flag.get() && x.kids.borrow().is_empty())),
            "attributecount" => Value::Int(x.map_or(0, |x| x.attrs.borrow().len()) as i32),
            "hasattributes" => Value::Bool(x.is_some_and(|x| !x.attrs.borrow().is_empty())),
            "eof" => Value::Bool(self.at.get() >= self.ev.len() as isize),
            _ => return None,
        })
    }
    fn index(&self, i: &Value) -> Option<Value> {
        Some(Value::opt_str(self.cur()?.0.attr_text(&i.to_str())))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let node = || self.cur().map(|c| c.0.clone());
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("read", 0) => Value::Bool(self.next()),
            ("getattribute", 1) => match a[0].as_i64().filter(|_| a[0].is_number()) {
                Some(i) => Value::opt_str(node().and_then(|x| x.attrs.borrow().get(i as usize).map(|a| a.value.borrow().clone()))),
                None => Value::opt_str(node().and_then(|x| x.attr_text(&a[0].to_str()))),
            },
            ("movetocontent", 0) => {
                self.content();
                self.get("NodeType")?
            }
            ("isstartelement", 0 | 1) => {
                self.content();
                Value::Bool(self.cur().is_some_and(|c| !c.2 && c.0.kind == Kind::Element && a.first().is_none_or(|x| *x.to_str() == *c.0.name)))
            }
            ("readtofollowing", 1) => Value::Bool(self.seek(&a[0].to_str())),
            ("readtodescendant", 1) => {
                let Some(me) = node() else { return Some(Ok(Value::Bool(self.seek(&a[0].to_str())))) };
                let mut hit = false;
                while self.next() {
                    let c = self.cur().unwrap();
                    if c.2 && Rc::ptr_eq(&c.0, &me) {
                        break;
                    }
                    if !c.2 && *c.0.name == *a[0].to_str() {
                        hit = true;
                        break;
                    }
                }
                Value::Bool(hit)
            }
            ("skip", 0) => {
                self.skip();
                Value::Empty
            }
            ("readouterxml" | "readinnerxml" | "readelementcontentasstring" | "readelementstring", 0) => {
                let x = node()?;
                let t = match n.to_ascii_lowercase().as_str() {
                    "readouterxml" => xml::outer(&x),
                    "readinnerxml" => xml::inner(&x),
                    _ => x.text(),
                };
                self.skip();
                Value::string(t)
            }
            ("readstring", 0) => Value::string(node().map(|x| x.text()).unwrap_or_default()),
            ("close" | "dispose", 0) => {
                self.at.set(self.ev.len() as isize);
                Value::Empty
            }
            _ => return None,
        }))
    }
    as_any!();
}

pub fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let a = a?;
    match (ty, m.to_ascii_lowercase().as_str()) {
        ("System.Xml.XmlWriter", "create") if !a.is_empty() => {
            let get = |sh: &mut Shell, n: &str| a.get(1).and_then(|s| sh.try_member(s, n).ok().flatten()).filter(|v| !v.is_null());
            let indent = get(sh, "Indent").is_some_and(|v| v.truthy());
            let unit = get(sh, "IndentChars").map_or("  ".into(), |v| v.to_string_lossy());
            let nl = get(sh, "NewLineChars").map_or("\r\n".into(), |v| v.to_string_lossy());
            let omit = get(sh, "OmitXmlDeclaration").is_some_and(|v| v.truthy());
            let enc = get(sh, "Encoding").and_then(|v| Enc::from_value(&v)).unwrap_or(Enc::Utf8Bom);
            Some(writer(sh, &a[0], indent.then_some(unit), nl, omit, enc, false))
        }
        ("System.Xml.XmlReader", "create") if !a.is_empty() => Some(source_text(sh, &a[0]).and_then(XmlReader::create)),
        ("System.Xml.XmlConvert", l @ ("encodename" | "encodelocalname" | "decodename")) if a.len() == 1 => {
            let t = a[0].to_string_lossy();
            Some(Ok(Value::string(if l == "decodename" { decode_name(&t) } else { encode_name(&t) })))
        }
        ("System.Xml.XmlConvert", "tostring") if !a.is_empty() => Some(Ok(Value::string(xml_value(&a[0])))),
        _ => None,
    }
}

fn encode_name(t: &str) -> String {
    let mut o = String::new();
    for (i, c) in t.chars().enumerate() {
        let ok = if i == 0 { xml::is_name_start(c) } else { xml::is_name_char(c) };
        if ok {
            o.push(c);
        } else {
            o.push_str(&format!("_x{:04X}_", c as u32));
        }
    }
    o
}

/// Undoes `_x0041_` escapes.
pub fn decode_name(t: &str) -> String {
    let mut u: Vec<u16> = Vec::with_capacity(t.len());
    let b: Vec<u16> = t.encode_utf16().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'_' as u16 && b.get(i + 1) == Some(&(b'x' as u16)) && b.get(i + 6) == Some(&(b'_' as u16)) {
            let h: String = char::decode_utf16(b[i + 2..i + 6].iter().copied()).map(|c| c.unwrap_or(' ')).collect();
            if let (true, Ok(v)) = (h.bytes().all(|c| c.is_ascii_hexdigit()), u16::from_str_radix(&h, 16)) {
                u.push(v);
                i += 7;
                continue;
            }
        }
        u.push(b[i]);
        i += 1;
    }
    String::from_utf16_lossy(&u)
}

fn writer(sh: &mut Shell, to: &Value, indent: Option<String>, nl: String, omit: bool, enc: Enc, legacy: bool) -> R<Value> {
    let to = match to {
        Value::Native(_) => to.clone(),
        v => {
            let t = sh.to_str(v)?;
            let p = sh.resolve_fs_path(&t);
            io(std::fs::File::create(&p), &p)?;
            Value::string(p)
        }
    };
    Ok(Value::native(XmlWriter { to, legacy, top: Node::new(Kind::Fragment, "#document-fragment", "", ""), open: RefCell::default(), attr: RefCell::default(), indent: RefCell::new(indent), nl, omit, enc, done: Cell::new(0) }))
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    Some(match ty {
        "System.Xml.XmlWriterSettings" => Ok(obj("System.Xml.XmlWriterSettings", [
            ("Async", Value::Bool(false)),
            ("Encoding", Value::native(rsh_core::dotnet::EncodingObj(Enc::Utf8Bom))),
            ("OmitXmlDeclaration", Value::Bool(false)),
            ("NewLineHandling", Value::str("Replace")),
            ("NewLineChars", Value::str("\r\n")),
            ("Indent", Value::Bool(false)),
            ("IndentChars", Value::str("  ")),
            ("NewLineOnAttributes", Value::Bool(false)),
            ("CloseOutput", Value::Bool(false)),
            ("ConformanceLevel", Value::str("Document")),
            ("CheckCharacters", Value::Bool(true)),
        ])),
        "System.Xml.XmlReaderSettings" => Ok(obj("System.Xml.XmlReaderSettings", [("IgnoreWhitespace", Value::Bool(false)), ("IgnoreComments", Value::Bool(false)), ("DtdProcessing", Value::str("Prohibit")), ("XmlResolver", Value::Null), ("CloseInput", Value::Bool(false))])),
        "System.Xml.XmlTextWriter" if !a.is_empty() => {
            let enc = a.get(1).and_then(Enc::from_value).unwrap_or(Enc::Utf8);
            writer(sh, &a[0], None, "\r\n".into(), false, enc, true)
        }
        "System.Xml.XmlTextReader" if !a.is_empty() => source_text(sh, &a[0]).and_then(XmlReader::create),
        "System.Xml.XmlNodeReader" if a.len() == 1 => {
            let x = a[0].as_native::<XNode>()?;
            XmlReader::create(xml::outer(&x.node))
        }
        _ => return None,
    })
}
