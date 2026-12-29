//! `System.Xml` objects as scripts see them: nodes with properties for their
//! attributes and children, node lists and namespace managers.

use crate::xml::{self, Kind, Node, NodeRef};
use crate::xpath::XPath;
use rsh_core::as_any;
use rsh_core::encoding::Enc;
use rsh_core::error::{io, throw, ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::types::enum_int;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

const XML_ERR: &str = "System.Xml.XmlException";

pub struct XNode {
    pub node: NodeRef,
    /// Owner document.
    pub doc: NodeRef,
    /// Top of the tree: children only know their parents weakly.
    _top: NodeRef,
}

fn top(n: &NodeRef) -> NodeRef {
    let mut t = n.clone();
    while let Some(p) = t.up() {
        t = p;
    }
    t
}

pub fn wrap(n: &NodeRef, doc: &NodeRef) -> Value {
    Value::native(XNode { node: n.clone(), doc: doc.clone(), _top: top(n) })
}
pub fn wrap_doc(d: &NodeRef) -> Value {
    wrap(d, d)
}
fn wrap_opt(n: Option<NodeRef>, doc: &NodeRef) -> Value {
    n.map_or(Value::Null, |n| wrap(&n, doc))
}

fn class(k: Kind) -> &'static str {
    match k {
        Kind::Document => "System.Xml.XmlDocument",
        Kind::Fragment => "System.Xml.XmlDocumentFragment",
        Kind::Element => "System.Xml.XmlElement",
        Kind::Attribute => "System.Xml.XmlAttribute",
        Kind::Text => "System.Xml.XmlText",
        Kind::CData => "System.Xml.XmlCDataSection",
        Kind::Comment => "System.Xml.XmlComment",
        Kind::Pi => "System.Xml.XmlProcessingInstruction",
        Kind::Declaration => "System.Xml.XmlDeclaration",
        Kind::DocType => "System.Xml.XmlDocumentType",
        Kind::Whitespace => "System.Xml.XmlWhitespace",
    }
}
fn node_type(k: Kind) -> i64 {
    match k {
        Kind::Element => 1,
        Kind::Attribute => 2,
        Kind::Text => 3,
        Kind::CData => 4,
        Kind::Pi => 7,
        Kind::Comment => 8,
        Kind::Document => 9,
        Kind::DocType => 10,
        Kind::Fragment => 11,
        Kind::Whitespace => 13,
        Kind::Declaration => 17,
    }
}

/// One attribute of a declaration: `version`, `encoding`, `standalone`.
pub fn declared(d: &Node, name: &str) -> Option<String> {
    let v = d.value.borrow();
    let at = v.find(&format!("{name}=\""))? + name.len() + 2;
    Some(v[at..].split('"').next()?.to_string())
}

pub fn encoding_of(doc: &NodeRef) -> Option<String> {
    doc.kids.borrow().first().filter(|k| k.kind == Kind::Declaration).and_then(|d| declared(d, "encoding")).filter(|e| !e.is_empty())
}

impl XNode {
    /// What property access returns: plain text for simple elements.
    fn simple(&self, n: &NodeRef) -> Value {
        if n.is_text() || n.kind == Kind::Comment {
            return Value::string(n.text());
        }
        if n.kind == Kind::Attribute || n.kind == Kind::Declaration {
            return Value::Str(n.value.borrow().clone());
        }
        if !n.attrs.borrow().is_empty() {
            return wrap(n, &self.doc);
        }
        let k = n.kids.borrow();
        match &k[..] {
            [] => Value::string(n.text()),
            [t] if t.kind == Kind::Text => Value::string(n.text()),
            _ => wrap(n, &self.doc),
        }
    }
    fn named(&self, name: &str) -> Vec<NodeRef> {
        let mut v: Vec<NodeRef> = self.node.attrs.borrow().iter().filter(|a| eq_ci(a.local(), name)).cloned().collect();
        v.extend(self.node.kids.borrow().iter().filter(|k| k.kind != Kind::Whitespace && eq_ci(k.local(), name)).cloned());
        v
    }
    fn adapted(&self) -> Vec<Rc<str>> {
        let mut o: Vec<Rc<str>> = Vec::new();
        let mut seen = rustc_hash::FxHashSet::default();
        for n in self.node.attrs.borrow().iter().chain(self.node.kids.borrow().iter().filter(|k| k.kind != Kind::Whitespace)) {
            if seen.insert(n.local().to_lowercase()) {
                o.push(n.local().into());
            }
        }
        o
    }
    fn index_of(&self) -> Option<(NodeRef, usize)> {
        self.node.position()
    }
    fn lists(&self, v: Vec<NodeRef>) -> Value {
        Value::native(XList { items: v.iter().map(|n| wrap(n, &self.doc)).collect(), ty: "System.Xml.XmlNodeList" })
    }
    fn by_tag(&self, name: &str, ns: Option<&str>) -> Vec<NodeRef> {
        fn walk(n: &NodeRef, name: &str, ns: Option<&str>, o: &mut Vec<NodeRef>) {
            for k in n.kids.borrow().iter().filter(|k| k.kind == Kind::Element) {
                let hit = match ns {
                    None => name == "*" || &*k.name == name,
                    Some(u) => (name == "*" || k.local() == name) && (u == "*" || &*k.ns == u),
                };
                if hit {
                    o.push(k.clone());
                }
                walk(k, name, ns, o);
            }
        }
        let mut o = Vec::new();
        walk(&self.node, name, ns, &mut o);
        o
    }
    fn select(&self, a: &[Value]) -> R<Vec<NodeRef>> {
        let m = a.get(1).and_then(|m| m.as_native::<NsManager>());
        select(&self.node, &a[0].to_str(), m)
    }
}

pub fn select(n: &NodeRef, path: &str, m: Option<&NsManager>) -> R<Vec<NodeRef>> {
    let look = |p: &str| m.and_then(|m| m.lookup(p));
    XPath::parse(path, &look).and_then(|x| x.select(n)).or_else(|e| net_err("System.Xml.XPath.XPathException", e))
}

const BASE: [&str; 23] = [
    "Name", "LocalName", "NamespaceURI", "Prefix", "NodeType", "ParentNode", "OwnerDocument", "IsEmpty", "Attributes", "HasAttributes", "SchemaInfo", "InnerXml", "InnerText", "NextSibling", "PreviousSibling", "Value", "ChildNodes", "FirstChild", "LastChild", "HasChildNodes", "IsReadOnly", "OuterXml", "BaseURI",
];
const DOC_BASE: [&str; 27] = [
    "NodeType", "ParentNode", "DocumentType", "Implementation", "Name", "LocalName", "DocumentElement", "OwnerDocument", "Schemas", "XmlResolver", "NameTable", "PreserveWhitespace", "IsReadOnly", "InnerText", "InnerXml", "SchemaInfo", "BaseURI", "Value", "ChildNodes", "PreviousSibling", "NextSibling", "Attributes", "FirstChild", "LastChild", "HasChildNodes", "NamespaceURI", "OuterXml",
];
const OTHER_BASE: [&str; 20] = [
    "Name", "LocalName", "NodeType", "ParentNode", "OwnerDocument", "Value", "InnerText", "Data", "Length", "PreviousText", "NextSibling", "PreviousSibling", "ChildNodes", "Attributes", "FirstChild", "LastChild", "HasChildNodes", "NamespaceURI", "OuterXml", "InnerXml",
];

const METHODS: &[&str] = &[
    "AppendChild", "Clone", "CloneNode", "GetNamespaceOfPrefix", "GetPrefixOfNamespace", "InsertAfter", "InsertBefore", "Normalize", "PrependChild", "RemoveAll", "RemoveChild", "ReplaceChild", "SelectNodes", "SelectSingleNode", "WriteContentTo", "WriteTo", "GetElementsByTagName", "ToString",
];
const EL_METHODS: &[&str] = &[
    "AppendChild", "Clone", "CloneNode", "GetAttribute", "GetAttributeNode", "GetElementsByTagName", "GetNamespaceOfPrefix", "GetPrefixOfNamespace", "HasAttribute", "InsertAfter", "InsertBefore", "Normalize", "PrependChild", "RemoveAll", "RemoveAllAttributes", "RemoveAttribute", "RemoveAttributeNode", "RemoveChild", "ReplaceChild", "SelectNodes", "SelectSingleNode", "SetAttribute", "SetAttributeNode", "WriteContentTo", "WriteTo", "ToString",
];
const DOC_METHODS: &[&str] = &[
    "AppendChild", "Clone", "CloneNode", "CreateAttribute", "CreateCDataSection", "CreateComment", "CreateDocumentFragment", "CreateElement", "CreateNode", "CreateProcessingInstruction", "CreateSignificantWhitespace", "CreateTextNode", "CreateWhitespace", "CreateXmlDeclaration", "GetElementById", "GetElementsByTagName", "GetNamespaceOfPrefix", "GetPrefixOfNamespace", "ImportNode", "InsertAfter", "InsertBefore", "Load", "LoadXml", "Normalize", "PrependChild", "RemoveAll", "RemoveChild", "ReplaceChild", "Save", "SelectNodes", "SelectSingleNode", "WriteContentTo", "WriteTo", "ToString",
];

impl NativeObj for XNode {
    fn type_name(&self) -> Rc<str> {
        class(self.node.kind).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let t = class(self.node.kind);
        let mut v: Vec<Rc<str>> = Vec::new();
        if !self.node.ns.is_empty() {
            v.push(format!("{t}#{}#{}", self.node.ns, self.node.local()).into());
        }
        v.push(t.into());
        match self.node.kind {
            Kind::Element | Kind::DocType | Kind::Declaration | Kind::Pi => v.push("System.Xml.XmlLinkedNode".into()),
            Kind::Text | Kind::CData | Kind::Comment | Kind::Whitespace => v.extend(["System.Xml.XmlCharacterData".into(), "System.Xml.XmlLinkedNode".into()]),
            _ => {}
        }
        v.extend(["System.Xml.XmlNode".into(), "System.Object".into()]);
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut o = self.adapted();
        let base: &[&str] = match self.node.kind {
            Kind::Element => &BASE,
            Kind::Document => &DOC_BASE,
            _ => &OTHER_BASE,
        };
        for b in base {
            if !o.iter().any(|x| eq_ci(x, b)) {
                o.push((*b).into());
            }
        }
        if self.node.kind == Kind::Element {
            o.push("PreviousText".into());
        }
        o
    }
    fn shown(&self) -> Option<Vec<Rc<str>>> {
        Some(self.adapted())
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.node.kind {
            Kind::Element => EL_METHODS,
            Kind::Document => DOC_METHODS,
            _ => METHODS,
        }
    }
    fn get(&self, name: &str) -> Option<Value> {
        let hits = self.named(name);
        match &hits[..] {
            [] => {}
            [n] => return Some(self.simple(n)),
            v => return Some(Value::array(v.iter().map(|n| self.simple(n)).collect())),
        }
        let n = &self.node;
        let doc = &self.doc;
        let is_doc = n.kind == Kind::Document;
        Some(match name.to_ascii_lowercase().as_str() {
            "name" => Value::Str(n.name.clone()),
            "localname" => Value::str(n.local()),
            "namespaceuri" => Value::Str(n.ns.clone()),
            "prefix" => Value::str(n.prefix()),
            "nodetype" => enum_int("System.Xml.XmlNodeType", node_type(n.kind)),
            "parentnode" => match n.kind {
                Kind::Attribute => Value::Null,
                _ => wrap_opt(n.up(), doc),
            },
            "ownerelement" if n.kind == Kind::Attribute => wrap_opt(n.up(), doc),
            "ownerdocument" => if is_doc { Value::Null } else { wrap_doc(doc) },
            "isempty" if n.kind == Kind::Element => Value::Bool(n.kids.borrow().is_empty() && n.flag.get()),
            "attributes" => match n.kind {
                Kind::Element => Value::native(XAttrs(XNode { node: n.clone(), doc: doc.clone(), _top: self._top.clone() })),
                _ => Value::Null,
            },
            "hasattributes" if n.kind == Kind::Element => Value::Bool(!n.attrs.borrow().is_empty()),
            "schemainfo" => Value::str("System.Xml.XmlName"),
            "specified" if n.kind == Kind::Attribute => Value::Bool(true),
            "innerxml" => Value::string(xml::inner(n)),
            "innertext" => Value::string(n.text()),
            "outerxml" => Value::string(xml::outer(n)),
            "value" => match n.kind {
                Kind::Element | Kind::Document | Kind::Fragment | Kind::DocType => Value::Null,
                _ => Value::Str(n.value.borrow().clone()),
            },
            "data" if n.is_text() || matches!(n.kind, Kind::Comment | Kind::Pi) => Value::Str(n.value.borrow().clone()),
            "length" if n.is_text() || n.kind == Kind::Comment => Value::Int(rsh_core::text::utf16_len(&n.value.borrow()) as i32),
            "target" if n.kind == Kind::Pi => Value::Str(n.name.clone()),
            "version" | "encoding" | "standalone" if n.kind == Kind::Declaration => Value::string(declared(n, &name.to_ascii_lowercase()).unwrap_or_default()),
            "childnodes" => self.lists(n.kids.borrow().clone()),
            "firstchild" => wrap_opt(n.kids.borrow().first().cloned(), doc),
            "lastchild" => wrap_opt(n.kids.borrow().last().cloned(), doc),
            "haschildnodes" => Value::Bool(!n.kids.borrow().is_empty()),
            "nextsibling" => wrap_opt(self.index_of().and_then(|(p, i)| p.kids.borrow().get(i + 1).cloned()), doc),
            "previoussibling" => wrap_opt(self.index_of().and_then(|(p, i)| i.checked_sub(1).and_then(|i| p.kids.borrow().get(i).cloned())), doc),
            "previoustext" => Value::Null,
            "isreadonly" => Value::Bool(false),
            "baseuri" => Value::str(""),
            "documentelement" if is_doc => wrap_opt(n.root(), doc),
            "documenttype" if is_doc => wrap_opt(n.kids.borrow().iter().find(|k| k.kind == Kind::DocType).cloned(), doc),
            "preservewhitespace" if is_doc => Value::Bool(n.flag.get()),
            "nametable" if is_doc => obj("System.Xml.NameTable", []),
            "schemas" | "xmlresolver" | "implementation" if is_doc => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, name: &str, v: &Value) -> Option<R<()>> {
        let t = v.to_str();
        let hits = self.named(name);
        let fail = |id: &str, m: &str| Some(throw("System.Management.Automation.SetValueException", m, id, "NotSpecified", Value::Null));
        match &hits[..] {
            [] => {}
            [n] => {
                match n.kind {
                    Kind::Attribute => {
                        *n.value.borrow_mut() = t;
                        return Some(Ok(()));
                    }
                    k if n.is_text() || k == Kind::Comment => {
                        *n.value.borrow_mut() = t;
                        return Some(Ok(()));
                    }
                    Kind::Element => {
                        if !n.attrs.borrow().is_empty() {
                            return fail("XmlNodeSetRestrictionsNodeWithAttributes", &format!("Cannot set \"{name}\" because only strings can be used as values to set XmlNode properties."));
                        }
                        let ok = matches!(&n.kids.borrow()[..], []) || matches!(&n.kids.borrow()[..], [k] if k.kind == Kind::Text);
                        if ok {
                            n.set_text(&t);
                            return Some(Ok(()));
                        }
                    }
                    _ => {}
                }
                return fail("XmlNodeSetRestrictionsUnknownNodeType", &format!("Cannot set \"{name}\" because only strings can be used as values to set XmlNode properties."));
            }
            _ => return fail("XmlNodeSetRestrictionsMoreThanOneNode", &format!("Cannot set \"{name}\" because only strings can be used as values to set XmlNode properties.")),
        }
        match name.to_ascii_lowercase().as_str() {
            "innertext" => {
                if self.node.kind == Kind::Document {
                    return Some(net_err("System.InvalidOperationException", "The 'InnerText' of a 'Document' node is read-only and cannot be set."));
                }
                self.node.set_text(&t);
                Some(Ok(()))
            }
            "innerxml" => Some(self.set_inner(&t)),
            "value" | "data" => {
                if matches!(self.node.kind, Kind::Element | Kind::Document | Kind::Fragment) {
                    return Some(net_err("System.InvalidOperationException", "Cannot set a value on node type 'Element'."));
                }
                *self.node.value.borrow_mut() = t;
                Some(Ok(()))
            }
            "encoding" | "standalone" if self.node.kind == Kind::Declaration => {
                let get = |n: &str| declared(&self.node, n).unwrap_or_default();
                let l = name.to_ascii_lowercase();
                let enc = if l == "encoding" { t.to_string() } else { get("encoding") };
                let st = if l == "standalone" { t.to_string() } else { get("standalone") };
                *self.node.value.borrow_mut() = declaration(&get("version"), &enc, &st).into();
                Some(Ok(()))
            }
            "preservewhitespace" if self.node.kind == Kind::Document => {
                self.node.flag.set(v.truthy());
                Some(Ok(()))
            }
            "isempty" if self.node.kind == Kind::Element => {
                self.node.flag.set(v.truthy());
                if v.truthy() {
                    self.node.kids.borrow_mut().clear();
                }
                Some(Ok(()))
            }
            "xmlresolver" => Some(Ok(())),
            _ if self.get(name).is_none() => Some(throw(
                "System.Management.Automation.SetValueInvocationException",
                format!("Exception setting \"{name}\": \"The property '{name}' cannot be found on this object. Verify that the property exists and can be set.\""),
                "ExceptionWhenSetting",
                "NotSpecified",
                Value::Null,
            )),
            _ => None,
        }
    }
    fn call(&self, sh: &mut Shell, me: &Value, name: &str, a: &[Value]) -> Option<R<Value>> {
        let l = name.to_ascii_lowercase();
        self.invoke(sh, me, &l, a).transpose()
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let n = i.to_str();
        let k = self.node.kids.borrow().iter().find(|k| k.kind == Kind::Element && *k.name == *n).cloned();
        Some(wrap_opt(k, &self.doc))
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    fn cell_text(&self) -> Option<String> {
        Some(self.node.local().to_string())
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<XNode>().is_some_and(|x| Rc::ptr_eq(&x.node, &self.node))
    }
    fn hash_code(&self) -> Option<u64> {
        Some(Rc::as_ptr(&self.node) as u64)
    }
    fn transfer(&self) -> Option<Box<dyn Fn() -> Value + Send + Sync>> {
        let t = xml::outer(&self.node);
        let whole = self.node.kind == Kind::Document;
        Some(Box::new(move || match xml::parse(&t, true) {
            Ok(d) if whole => wrap_doc(&d),
            Ok(d) => wrap_opt(d.root(), &d),
            Err(_) => Value::str(&t),
        }))
    }
    as_any!();
}

fn declaration(ver: &str, enc: &str, standalone: &str) -> String {
    let mut s = format!("version=\"{ver}\"");
    for (n, v) in [("encoding", enc), ("standalone", standalone)] {
        if !v.is_empty() {
            s.push_str(&format!(" {n}=\"{v}\""));
        }
    }
    s
}

fn xnode(v: &Value) -> R<&XNode> {
    match v.as_native::<XNode>() {
        Some(x) => Ok(x),
        None => net_err("System.ArgumentException", format!("Cannot convert value \"{}\" to type \"System.Xml.XmlNode\".", v.to_string_lossy())),
    }
}

/// Text of a file, stream or reader.
pub fn source_text(sh: &mut Shell, v: &Value) -> R<String> {
    if let Some(s) = v.as_native::<rsh_core::dotnet::io::Stream>() {
        return Ok(decode(&io(s.read_all(), "stream")?));
    }
    if let Value::Native(n) = v {
        if n.all_type_names().iter().any(|t| &**t == "System.IO.TextReader") {
            return Ok(sh.call_member(v, "ReadToEnd", &[])?.to_string_lossy());
        }
        if let Some(r) = n.downcast::<crate::xmlwrite::XmlReader>() {
            return Ok(r.text.clone());
        }
    }
    let t = sh.to_str(v)?;
    if t.starts_with("http://") || t.starts_with("https://") {
        let r = sh.call_command("Invoke-WebRequest", &[("Uri", Value::Str(t))], None)?;
        let c = r.first().cloned().unwrap_or(Value::Null);
        return Ok(sh.get_member(&c, "Content")?.to_string_lossy());
    }
    let p = sh.resolve_fs_path(&t);
    match std::fs::read(&p) {
        Ok(b) => Ok(decode(&b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => net_err("System.IO.FileNotFoundException", format!("Could not find file '{p}'.")),
        Err(e) => Err(Flow::Throw(Rc::new(rsh_core::error::io_error(&e, &p)))),
    }
}

/// Decodes XML bytes: byte order mark first, then the declaration.
pub fn decode(b: &[u8]) -> String {
    if rsh_core::encoding::detect_bom(b).is_none() {
        let head = String::from_utf8_lossy(&b[..b.len().min(200)]).to_string();
        if head.starts_with("<?xml") {
            let decl = head.split("?>").next().unwrap_or("");
            let q = decl.replace('\'', "\"");
            if let Some(e) = q.split("encoding=\"").nth(1).and_then(|e| e.split('"').next()) {
                if !e.eq_ignore_ascii_case("utf-8") && !e.to_ascii_lowercase().starts_with("utf-16") {
                    if let Some(e) = Enc::parse(e) {
                        return e.decode(b);
                    }
                }
            }
        }
    }
    rsh_core::encoding::decode_auto(b)
}

impl XNode {
    fn set_inner(&self, t: &str) -> R<()> {
        if self.node.kind == Kind::Document {
            return self.load(t);
        }
        if self.node.kind == Kind::Attribute {
            *self.node.value.borrow_mut() = t.into();
            return Ok(());
        }
        let kids = xml::parse_fragment(t, &self.node).or_else(|e| net_err(XML_ERR, e))?;
        self.node.kids.borrow_mut().clear();
        for k in kids {
            self.node.append(k);
        }
        Ok(())
    }
    /// Replaces the content of the document.
    fn load(&self, t: &str) -> R<()> {
        let d = xml::parse(t, self.node.flag.get()).or_else(|e| net_err(XML_ERR, e))?;
        let kids = std::mem::take(&mut *d.kids.borrow_mut());
        self.node.kids.borrow_mut().clear();
        for k in kids {
            *k.parent.borrow_mut() = std::rc::Weak::new();
            self.node.append(k);
        }
        Ok(())
    }
    /// Text as written by `Save`.
    fn saved(&self) -> String {
        if self.node.flag.get() { xml::outer(&self.node) } else { xml::pretty(&self.node, "  ", "\r\n") }
    }
    fn place(&self, new: &Value, before: Option<&NodeRef>, after: bool) -> R<Value> {
        let x = xnode(new)?;
        if !Rc::ptr_eq(&x.doc, &self.doc) {
            return net_err("System.ArgumentException", "The node to be inserted is from a different document context.");
        }
        let mut up = Some(self.node.clone());
        while let Some(u) = up {
            if Rc::ptr_eq(&u, &x.node) {
                return net_err("System.ArgumentException", "Cannot insert a node or any ancestor of that node as a child of itself.");
            }
            up = u.up();
        }
        if self.node.kind == Kind::Document && x.node.kind == Kind::Element && self.node.root().is_some_and(|r| !Rc::ptr_eq(&r, &x.node)) {
            return net_err("System.InvalidOperationException", "This document already has a 'DocumentElement' node.");
        }
        let many: Vec<NodeRef> = if x.node.kind == Kind::Fragment { x.node.kids.borrow().clone() } else { vec![x.node.clone()] };
        for n in &many {
            n.detach();
        }
        match before {
            None => {
                for n in many {
                    self.node.append(n);
                }
            }
            Some(b) => {
                let Some(at) = self.node.kids.borrow().iter().position(|k| Rc::ptr_eq(k, b)) else {
                    return net_err("System.ArgumentException", "The reference node is not a child of this node.");
                };
                for (i, n) in many.into_iter().enumerate() {
                    self.node.insert(at + after as usize + i, n);
                }
            }
        }
        Ok(wrap(&x.node, &self.doc))
    }
    fn remove(&self, v: &Value) -> R<Value> {
        let x = xnode(v)?;
        if !self.node.kids.borrow().iter().any(|k| Rc::ptr_eq(k, &x.node)) {
            return net_err("System.ArgumentException", "The node to be removed is not a child of this node.");
        }
        x.node.detach();
        Ok(wrap(&x.node, &self.doc))
    }

    fn invoke(&self, sh: &mut Shell, me: &Value, l: &str, a: &[Value]) -> R<Option<Value>> {
        let n = &self.node;
        let d = &self.doc;
        let s = |i: usize| a.get(i).map(|v| v.to_str()).unwrap_or_else(|| "".into());
        let element = |v: Value| Ok(Some(v));
        let make = |k: Kind, name: &str, ns: &str, v: &str| wrap(&Node::new(k, name, ns, v), d);
        // `prefix:name` takes its namespace from the document element.
        match (l, a.len()) {
            ("tostring", 0) => return Ok(Some(Value::str(n.local()))),
            ("appendchild", 1) => return self.place(&a[0], None, false).map(Some),
            ("prependchild", 1) => {
                let first = n.kids.borrow().first().cloned();
                return self.place(&a[0], first.as_ref(), false).map(Some);
            }
            ("insertbefore" | "insertafter", 2) => {
                if a[1].is_null() {
                    let first = n.kids.borrow().first().cloned();
                    return self.place(&a[0], if l == "insertafter" { first.as_ref() } else { None }, false).map(Some);
                }
                let r = xnode(&a[1])?.node.clone();
                return self.place(&a[0], Some(&r), l == "insertafter").map(Some);
            }
            ("replacechild", 2) => {
                let old = xnode(&a[1])?.node.clone();
                self.place(&a[0], Some(&old), false)?;
                return self.remove(&a[1]).map(Some);
            }
            ("removechild", 1) => return self.remove(&a[0]).map(Some),
            ("removeall", 0) => {
                n.kids.borrow_mut().clear();
                n.attrs.borrow_mut().clear();
                return element(Value::Empty);
            }
            ("clonenode", 1) => return Ok(Some(self.copy(n, a[0].truthy()))),
            ("clone", 0) => return Ok(Some(self.copy(n, true))),
            ("normalize", 0) => {
                normalize(n);
                return element(Value::Empty);
            }
            ("selectnodes", 1 | 2) => return Ok(Some(self.lists(self.select(a)?))),
            ("selectsinglenode", 1 | 2) => return Ok(Some(wrap_opt(self.select(a)?.first().cloned(), d))),
            ("getnamespaceofprefix", 1) => return Ok(Some(Value::str(n.lookup_ns(&s(0)).unwrap_or_default()))),
            ("getprefixofnamespace", 1) => return Ok(Some(Value::string(n.lookup_prefix(&s(0)).unwrap_or_default()))),
            ("getelementsbytagname", 1 | 2) if matches!(n.kind, Kind::Element | Kind::Document) => {
                let ns = a.get(1).map(|v| v.to_str());
                return Ok(Some(self.lists(self.by_tag(&s(0), ns.as_deref()))));
            }
            ("writeto" | "writecontentto", 1) => {
                let t = if l == "writeto" { xml::outer(n) } else { xml::inner(n) };
                if let Some(w) = a[0].as_native::<crate::xmlwrite::XmlWriter>() {
                    if l == "writeto" {
                        w.tree(sh, n)?;
                    } else {
                        for k in n.kids.borrow().clone() {
                            w.tree(sh, &k)?;
                        }
                    }
                } else {
                    sh.call_member(&a[0], "Write", &[Value::string(t)])?;
                }
                return element(Value::Empty);
            }
            _ => {}
        }
        if n.kind == Kind::Element {
            match (l, a.len()) {
                ("getattribute", 1) => return Ok(Some(Value::str(n.attr_text(&s(0)).unwrap_or_default()))),
                ("getattribute", 2) => {
                    let v = n.attrs.borrow().iter().find(|x| x.local() == &*s(0) && *x.ns == *s(1)).map(|x| x.value.borrow().clone());
                    return Ok(Some(Value::str(v.unwrap_or_default())));
                }
                ("hasattribute", 1) => return Ok(Some(Value::Bool(n.attr(&s(0)).is_some()))),
                ("hasattribute", 2) => return Ok(Some(Value::Bool(n.attrs.borrow().iter().any(|x| x.local() == &*s(0) && *x.ns == *s(1))))),
                ("setattribute", 2) => {
                    check_name(&s(0))?;
                    n.set_attr(&s(0), "", &s(1));
                    return element(Value::Empty);
                }
                ("setattribute", 3) => {
                    let (name, ns, v) = (s(0), s(1), s(2));
                    let old = n.attrs.borrow().iter().find(|x| x.local() == &*name && *x.ns == *ns).cloned();
                    match old {
                        Some(x) => *x.value.borrow_mut() = v.clone(),
                        None => {
                            // Without a prefix the writer finds or makes up one.
                            n.set_attr(&name, &ns, &v);
                        }
                    }
                    return Ok(Some(Value::Str(v)));
                }
                ("removeattribute", 1) => {
                    n.attrs.borrow_mut().retain(|x| *x.name != *s(0));
                    return element(Value::Empty);
                }
                ("removeattribute", 2) => {
                    n.attrs.borrow_mut().retain(|x| x.local() != &*s(0) || *x.ns != *s(1));
                    return element(Value::Empty);
                }
                ("removeallattributes", 0) => {
                    n.attrs.borrow_mut().clear();
                    return element(Value::Empty);
                }
                ("getattributenode", 1) => return Ok(Some(wrap_opt(n.attr(&s(0)), d))),
                ("setattributenode", 1) => {
                    let x = xnode(&a[0])?.node.clone();
                    add_attr(n, &x);
                    return element(Value::Null);
                }
                ("removeattributenode", 1) => {
                    let x = xnode(&a[0])?.node.clone();
                    x.detach();
                    return Ok(Some(wrap(&x, d)));
                }
                _ => {}
            }
        }
        if n.kind != Kind::Document {
            return Ok(None);
        }
        // Names in (prefix, local, namespace) or (name, namespace) form.
        let named = |k: Kind| -> R<Value> {
            let (q, ns) = match a.len() {
                1 => (s(0), None),
                2 => (s(0), Some(s(1))),
                _ => (if s(0).is_empty() { s(1) } else { format!("{}:{}", s(0), s(1)).into() }, Some(s(2))),
            };
            check_name(&q)?;
            let ns = ns.unwrap_or_else(|| q.split_once(':').and_then(|p| n.root().and_then(|r| r.lookup_ns(p.0))).unwrap_or_default());
            Ok(make(k, &q, &ns, ""))
        };
        Ok(Some(match (l, a.len()) {
            ("loadxml", 1) => {
                self.load(&sh.to_str(&a[0])?)?;
                Value::Empty
            }
            ("load", 1) => {
                let t = source_text(sh, &a[0])?;
                self.load(&t)?;
                Value::Empty
            }
            ("save", 1) => {
                self.save(sh, &a[0])?;
                Value::Empty
            }
            ("createelement", 1..=3) => named(Kind::Element)?,
            ("createattribute", 1..=3) => named(Kind::Attribute)?,
            ("createtextnode", 1) => make(Kind::Text, "#text", "", &s(0)),
            ("createcomment", 1) => make(Kind::Comment, "#comment", "", &s(0)),
            ("createcdatasection", 1) => make(Kind::CData, "#cdata-section", "", &s(0)),
            ("createwhitespace" | "createsignificantwhitespace", 1) => make(Kind::Whitespace, "#whitespace", "", &s(0)),
            ("createprocessinginstruction", 2) => make(Kind::Pi, &s(0), "", &s(1)),
            ("createxmldeclaration", 3) => {
                if &*s(0) != "1.0" {
                    return net_err("System.ArgumentException", "Wrong XML version information. The XML must match production \"VersionNum ::= '1.' [0-9]+\".");
                }
                make(Kind::Declaration, "xml", "", &declaration("1.0", &s(1), &s(2)))
            }
            ("createdocumentfragment", 0) => make(Kind::Fragment, "#document-fragment", "", ""),
            ("createnode", 3 | 4) => {
                let ns = s(a.len() - 1);
                let q: Rc<str> = if a.len() == 4 && !s(1).is_empty() { format!("{}:{}", s(1), s(2)).into() } else { s(a.len() - 2) };
                match s(0).to_ascii_lowercase().as_str() {
                    "element" | "1" => {
                        check_name(&q)?;
                        make(Kind::Element, &q, &ns, "")
                    }
                    "attribute" | "2" => {
                        check_name(&q)?;
                        make(Kind::Attribute, &q, &ns, "")
                    }
                    "text" | "3" => make(Kind::Text, "#text", "", ""),
                    "cdata" | "cdatasection" | "4" => make(Kind::CData, "#cdata-section", "", ""),
                    "comment" | "8" => make(Kind::Comment, "#comment", "", ""),
                    "documentfragment" | "11" => make(Kind::Fragment, "#document-fragment", "", ""),
                    "processinginstruction" | "7" => make(Kind::Pi, &q, "", ""),
                    "xmldeclaration" | "17" => make(Kind::Declaration, "xml", "", "version=\"1.0\""),
                    "document" | "9" => wrap_doc(&Node::document()),
                    t => return net_err("System.ArgumentException", format!("'{t}' does not represent any 'XmlNodeType'. (Parameter 'nodeTypeString')")),
                }
            }
            ("importnode", 2) => {
                let x = xnode(&a[0])?;
                wrap(&x.node.deep_clone(a[1].truthy()), d)
            }
            ("getelementbyid", 1) => wrap_opt(select(n, "//*", None)?.into_iter().find(|e| e.attr_text("id").is_some_and(|i| *i == *s(0))), d),
            _ => {
                let _ = me;
                return Ok(None);
            }
        }))
    }
    fn copy(&self, n: &NodeRef, deep: bool) -> Value {
        let c = n.deep_clone(deep);
        if n.kind == Kind::Document { wrap_doc(&c) } else { wrap(&c, &self.doc) }
    }
    fn save(&self, sh: &mut Shell, to: &Value) -> R<()> {
        if self.node.root().is_none() {
            return net_err(XML_ERR, "Invalid XML document. The document does not have a root element.");
        }
        if let Some(w) = to.as_native::<crate::xmlwrite::XmlWriter>() {
            w.tree(sh, &self.node)?;
            return w.flush(sh);
        }
        let mut t = self.saved();
        let enc = encoding_of(&self.node);
        if let Value::Native(n) = to {
            if n.all_type_names().iter().any(|t| &**t == "System.IO.TextWriter") {
                // The declaration names the encoding of the writer.
                let kids = self.node.kids.borrow();
                if let Some(decl) = kids.first().filter(|k| k.kind == Kind::Declaration) {
                    let string = &*n.type_name() == "System.IO.StringWriter";
                    let name = if string { "utf-16" } else { "utf-8" };
                    let new = declaration("1.0", name, &declared(decl, "standalone").unwrap_or_default());
                    t = t.replacen(&*decl.value.borrow().clone(), &new, 1);
                }
                drop(kids);
                sh.call_member(to, "Write", &[Value::string(t)])?;
                sh.call_member(to, "Flush", &[])?;
                return Ok(());
            }
        }
        // Without a declared encoding the file has no byte order mark.
        let e = match enc.as_deref() {
            None => Enc::Utf8,
            Some(e) if e.eq_ignore_ascii_case("utf-8") => Enc::Utf8Bom,
            Some(e) => match Enc::parse(e) {
                Some(e) => e,
                None => return net_err("System.ArgumentException", format!("'{e}' is not a supported encoding name.")),
            },
        };
        let mut b = e.bom().to_vec();
        b.extend(e.encode(&t));
        if let Some(st) = to.as_native::<rsh_core::dotnet::io::Stream>() {
            return io(st.write_bytes(&b), "stream");
        }
        let p = sh.to_str(to)?;
        let p = sh.resolve_fs_path(&p);
        match std::fs::write(&p, &b) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => net_err("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'.")),
            r => io(r, &p),
        }
    }
}

pub fn check_name(q: &str) -> R<()> {
    let mut c = q.chars();
    match c.next() {
        None => net_err("System.ArgumentException", "The local name for elements or attributes cannot be null or an empty string."),
        Some(f) if !xml::is_name_start(f) => net_err(XML_ERR, format!("Name cannot begin with the '{f}' character, hexadecimal value 0x{:02X}.", f as u32)),
        _ => match c.find(|c| !xml::is_name_char(*c)) {
            Some(b) => net_err(XML_ERR, format!("The '{b}' character, hexadecimal value 0x{:02X}, cannot be included in a name.", b as u32)),
            None => Ok(()),
        },
    }
}

fn add_attr(n: &NodeRef, x: &NodeRef) {
    x.detach();
    let mut v = n.attrs.borrow_mut();
    *x.parent.borrow_mut() = Rc::downgrade(n);
    match v.iter().position(|o| o.name == x.name) {
        Some(i) => v[i] = x.clone(),
        None => v.push(x.clone()),
    }
}

/// Joins adjacent text nodes and drops empty ones.
fn normalize(n: &NodeRef) {
    let kids = std::mem::take(&mut *n.kids.borrow_mut());
    let mut o: Vec<NodeRef> = Vec::with_capacity(kids.len());
    for k in kids {
        if k.kind == Kind::Text {
            if k.value.borrow().is_empty() {
                continue;
            }
            if let Some(p) = o.last().filter(|p| p.kind == Kind::Text) {
                let t = format!("{}{}", p.value.borrow(), k.value.borrow());
                *p.value.borrow_mut() = t.into();
                continue;
            }
        } else {
            normalize(&k);
        }
        o.push(k);
    }
    *n.kids.borrow_mut() = o;
}

/// `XmlNodeList`
pub struct XList {
    pub items: Vec<Value>,
    pub ty: &'static str,
}
impl NativeObj for XList {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Count".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Item", "GetEnumerator"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("count").then(|| Value::Int(self.items.len() as i32))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        (n.eq_ignore_ascii_case("item") && a.len() == 1).then(|| Ok(self.index(&a[0]).unwrap_or(Value::Null)))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let i = i.as_i64()?;
        let i = if i < 0 { i + self.items.len() as i64 } else { i };
        Some(self.items.get(usize::try_from(i).ok()?).cloned().unwrap_or(Value::Null))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.clone())
    }
    as_any!();
}

/// `XmlAttributeCollection`
struct XAttrs(XNode);
impl XAttrs {
    fn find(&self, k: &Value) -> Option<NodeRef> {
        let v = self.0.node.attrs.borrow();
        match k.as_i64().filter(|_| k.is_number()) {
            Some(i) => v.get(usize::try_from(i).ok()?).cloned(),
            None => v.iter().find(|a| *a.name == *k.to_str()).cloned(),
        }
    }
}
impl NativeObj for XAttrs {
    fn type_name(&self) -> Rc<str> {
        "System.Xml.XmlAttributeCollection".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Count".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Append", "GetNamedItem", "InsertAfter", "InsertBefore", "Item", "Prepend", "Remove", "RemoveAll", "RemoveAt", "RemoveNamedItem", "SetNamedItem"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("count").then(|| Value::Int(self.0.node.attrs.borrow().len() as i32))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        Some(wrap_opt(self.find(i), &self.0.doc))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.node.attrs.borrow().iter().map(|a| wrap(a, &self.0.doc)).collect())
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let el = &self.0.node;
        let node = |i: usize| a[i].as_native::<XNode>().map(|x| x.node.clone());
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("append" | "setnameditem", 1) => {
                add_attr(el, &node(0)?);
                a[0].clone()
            }
            ("prepend", 1) => {
                let x = node(0)?;
                x.detach();
                *x.parent.borrow_mut() = Rc::downgrade(el);
                el.attrs.borrow_mut().insert(0, x);
                a[0].clone()
            }
            ("insertbefore" | "insertafter", 2) => {
                let (x, r) = (node(0)?, node(1)?);
                x.detach();
                *x.parent.borrow_mut() = Rc::downgrade(el);
                let mut v = el.attrs.borrow_mut();
                let at = v.iter().position(|k| Rc::ptr_eq(k, &r)).unwrap_or(v.len());
                let at = (at + n.to_ascii_lowercase().ends_with("after") as usize).min(v.len());
                v.insert(at, x);
                a[0].clone()
            }
            ("getnameditem" | "item", 1) => wrap_opt(self.find(&a[0]), &self.0.doc),
            ("remove", 1) => {
                node(0)?.detach();
                a[0].clone()
            }
            ("removenameditem" | "removeat", 1) => {
                let f = self.find(&a[0]);
                if let Some(f) = &f {
                    f.detach();
                }
                wrap_opt(f, &self.0.doc)
            }
            ("removeall", 0) => {
                el.attrs.borrow_mut().clear();
                Value::Empty
            }
            _ => return None,
        }))
    }
    as_any!();
}

/// `XmlNamespaceManager`
#[derive(Default)]
pub struct NsManager(pub RefCell<Vec<(Rc<str>, Rc<str>)>>);
impl NsManager {
    pub fn lookup(&self, p: &str) -> Option<Rc<str>> {
        match p {
            "xml" => return Some("http://www.w3.org/XML/1998/namespace".into()),
            "xmlns" => return Some("http://www.w3.org/2000/xmlns/".into()),
            _ => {}
        }
        self.0.borrow().iter().rev().find(|x| &*x.0 == p).map(|x| x.1.clone())
    }
}
impl NativeObj for NsManager {
    fn type_name(&self) -> Rc<str> {
        "System.Xml.XmlNamespaceManager".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["DefaultNamespace".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AddNamespace", "HasNamespace", "LookupNamespace", "LookupPrefix", "PopScope", "PushScope", "RemoveNamespace"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("DefaultNamespace").then(|| Value::str(self.lookup("").unwrap_or_default()))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        let mut v = vec![Value::str("xmlns"), Value::str("xml")];
        v.extend(self.0.borrow().iter().map(|x| Value::Str(x.0.clone())));
        if self.lookup("").is_none() {
            v.push(Value::str(""));
        }
        Some(v)
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let s = |i: usize| a[i].to_str();
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("addnamespace", 2) => {
                if matches!(&*s(0), "xml" | "xmlns") {
                    return Some(net_err("System.ArgumentException", format!("Prefix \"{}\" is reserved for use by XML. (Parameter 'prefix')", s(0))));
                }
                let mut v = self.0.borrow_mut();
                v.retain(|x| x.0 != s(0));
                v.push((s(0), s(1)));
                Value::Empty
            }
            ("removenamespace", 2) => {
                self.0.borrow_mut().retain(|x| x.0 != s(0) || x.1 != s(1));
                Value::Empty
            }
            ("lookupnamespace", 1) => Value::opt_str(self.lookup(&s(0))),
            ("lookupprefix", 1) => Value::opt_str(self.0.borrow().iter().rev().find(|x| x.1 == s(0)).map(|x| x.0.clone())),
            ("hasnamespace", 1) => Value::Bool(self.lookup(&s(0)).is_some()),
            ("pushscope", 0) => Value::Empty,
            ("popscope", 0) => Value::Bool(false),
            _ => return None,
        }))
    }
    as_any!();
}

/// `[xml]` cast.
pub fn cast(sh: &mut Shell, v: &Value) -> R<Value> {
    if let Some(x) = v.as_native::<XNode>() {
        if x.node.kind == Kind::Document {
            return Ok(v.clone());
        }
        // An element becomes the root of a new document.
        let d = Node::document();
        d.append(x.node.deep_clone(true));
        return Ok(wrap_doc(&d));
    }
    // Lines of a file are joined again.
    let t = match v.enumerate() {
        Some(items) => {
            let mut s = String::new();
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    s.push('\n');
                }
                s.push_str(&sh.to_str(x)?);
            }
            s
        }
        None => sh.to_str(v)?.to_string(),
    };
    match xml::parse_with(&t, false, true) {
        Ok(d) => Ok(wrap_doc(&d)),
        Err(e) => {
            let mut x = Exception::new("System.Management.Automation.PSInvalidCastException", &format!("Cannot convert value \"{t}\" to type \"System.Xml.XmlDocument\". Error: \"{e}\""));
            x.inner = Some(Value::native(Exception::new(XML_ERR, &e)));
            Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), "InvalidCastToXmlDocument", "InvalidArgument", Value::Null))))
        }
    }
}

pub fn register(sh: &mut Shell) {
    sh.ext.statics.push(Rc::new(|sh, ty, m, a| match (ty, m, a) {
        ("System.Xml.XmlDocument", "op_Implicit", Some([v])) => Some(cast(sh, v)),
        ("System.Xml.XmlElement" | "System.Xml.XmlNode", "op_Implicit", Some([v])) if v.as_native::<XNode>().is_some() => Some(Ok(v.clone())),
        _ => crate::xmlwrite::statics(sh, ty, m, a),
    }));
    sh.ext.constructors.push(Rc::new(|sh, ty, a| {
        Some(Ok(match ty {
            "System.Xml.XmlDocument" => wrap_doc(&Node::document()),
            "System.Xml.XmlNamespaceManager" => Value::native(NsManager::default()),
            "System.Xml.NameTable" => obj("System.Xml.NameTable", []),
            _ => return crate::xmlwrite::construct(sh, ty, a),
        }))
    }));
}
