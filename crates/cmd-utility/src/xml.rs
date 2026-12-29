//! A small XML document model: parser, tree and writer.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

pub type NodeRef = Rc<Node>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Document,
    Fragment,
    Element,
    Attribute,
    Text,
    CData,
    Comment,
    Pi,
    Declaration,
    DocType,
    Whitespace,
}

pub struct Node {
    pub kind: Kind,
    /// Qualified name; the target of a processing instruction.
    pub name: Rc<str>,
    pub ns: Rc<str>,
    pub value: RefCell<Rc<str>>,
    pub attrs: RefCell<Vec<NodeRef>>,
    pub kids: RefCell<Vec<NodeRef>>,
    pub parent: RefCell<Weak<Node>>,
    /// Elements: written as `<x />`. Documents: keep white space.
    pub flag: Cell<bool>,
}

impl Node {
    pub fn new(kind: Kind, name: &str, ns: &str, value: &str) -> NodeRef {
        Rc::new(Node {
            kind,
            name: name.into(),
            ns: ns.into(),
            value: RefCell::new(value.into()),
            attrs: RefCell::default(),
            kids: RefCell::default(),
            parent: RefCell::new(Weak::new()),
            flag: Cell::new(kind == Kind::Element),
        })
    }
    pub fn document() -> NodeRef {
        Self::new(Kind::Document, "#document", "", "")
    }
    pub fn local(&self) -> &str {
        self.name.rsplit_once(':').map_or(&self.name, |x| x.1)
    }
    pub fn prefix(&self) -> &str {
        self.name.split_once(':').map_or("", |x| x.0)
    }
    pub fn up(&self) -> Option<NodeRef> {
        self.parent.borrow().upgrade()
    }
    pub fn is_text(&self) -> bool {
        matches!(self.kind, Kind::Text | Kind::CData | Kind::Whitespace)
    }
    pub fn append(self: &Rc<Self>, k: NodeRef) {
        k.detach();
        *k.parent.borrow_mut() = Rc::downgrade(self);
        self.kids.borrow_mut().push(k);
        if self.kind == Kind::Element {
            self.flag.set(false);
        }
    }
    pub fn insert(self: &Rc<Self>, at: usize, k: NodeRef) {
        k.detach();
        *k.parent.borrow_mut() = Rc::downgrade(self);
        let mut v = self.kids.borrow_mut();
        let at = at.min(v.len());
        v.insert(at, k);
        drop(v);
        if self.kind == Kind::Element {
            self.flag.set(false);
        }
    }
    /// Takes the node out of its parent.
    pub fn detach(self: &Rc<Self>) {
        if let Some(p) = self.up() {
            p.kids.borrow_mut().retain(|x| !Rc::ptr_eq(x, self));
            p.attrs.borrow_mut().retain(|x| !Rc::ptr_eq(x, self));
        }
        *self.parent.borrow_mut() = Weak::new();
    }
    pub fn position(self: &Rc<Self>) -> Option<(NodeRef, usize)> {
        let p = self.up()?;
        let i = p.kids.borrow().iter().position(|x| Rc::ptr_eq(x, self))?;
        Some((p, i))
    }
    pub fn attr(&self, name: &str) -> Option<NodeRef> {
        self.attrs.borrow().iter().find(|a| &*a.name == name).cloned()
    }
    pub fn attr_text(&self, name: &str) -> Option<Rc<str>> {
        self.attr(name).map(|a| a.value.borrow().clone())
    }
    pub fn set_attr(self: &Rc<Self>, name: &str, ns: &str, v: &str) -> NodeRef {
        if let Some(a) = self.attr(name) {
            *a.value.borrow_mut() = v.into();
            return a;
        }
        let a = Node::new(Kind::Attribute, name, ns, v);
        *a.parent.borrow_mut() = Rc::downgrade(self);
        self.attrs.borrow_mut().push(a.clone());
        a
    }
    pub fn root(&self) -> Option<NodeRef> {
        self.kids.borrow().iter().find(|k| k.kind == Kind::Element).cloned()
    }
    /// Concatenated text of all descendants.
    pub fn text(&self) -> String {
        let mut s = String::new();
        self.text_into(&mut s);
        s
    }
    fn text_into(&self, s: &mut String) {
        match self.kind {
            Kind::Document | Kind::Element | Kind::Fragment => {
                for k in self.kids.borrow().iter() {
                    if !matches!(k.kind, Kind::Comment | Kind::Pi | Kind::Declaration | Kind::DocType) {
                        k.text_into(s);
                    }
                }
            }
            _ => s.push_str(&self.value.borrow()),
        }
    }
    pub fn set_text(self: &Rc<Self>, t: &str) {
        if matches!(self.kind, Kind::Element | Kind::Fragment) {
            for k in self.kids.borrow_mut().drain(..) {
                *k.parent.borrow_mut() = Weak::new();
            }
            self.append(Node::new(Kind::Text, "#text", "", t));
        } else {
            *self.value.borrow_mut() = t.into();
        }
    }
    pub fn deep_clone(&self, deep: bool) -> NodeRef {
        let n = Node::new(self.kind, &self.name, &self.ns, &self.value.borrow());
        for a in self.attrs.borrow().iter() {
            let c = a.deep_clone(true);
            *c.parent.borrow_mut() = Rc::downgrade(&n);
            n.attrs.borrow_mut().push(c);
        }
        if deep {
            for k in self.kids.borrow().iter() {
                n.append(k.deep_clone(true));
            }
        }
        n.flag.set(self.flag.get() || !deep && self.kind == Kind::Element);
        n
    }
    /// Namespace bound to a prefix at this node.
    pub fn lookup_ns(self: &Rc<Self>, prefix: &str) -> Option<Rc<str>> {
        if prefix == "xml" {
            return Some("http://www.w3.org/XML/1998/namespace".into());
        }
        let key = if prefix.is_empty() { "xmlns".to_string() } else { format!("xmlns:{prefix}") };
        let mut c = Some(self.clone());
        while let Some(n) = c {
            if let Some(v) = n.attr_text(&key) {
                return Some(v);
            }
            c = n.up();
        }
        prefix.is_empty().then(|| "".into())
    }
    pub fn lookup_prefix(self: &Rc<Self>, ns: &str) -> Option<String> {
        let mut c = Some(self.clone());
        while let Some(n) = c {
            for a in n.attrs.borrow().iter() {
                if **a.value.borrow() == *ns {
                    if &*a.name == "xmlns" {
                        return Some(String::new());
                    }
                    if let Some(p) = a.name.strip_prefix("xmlns:") {
                        return Some(p.into());
                    }
                }
            }
            c = n.up();
        }
        None
    }
}

// ---- writing -------------------------------------------------------------------

pub fn escape_text(s: &str, o: &mut String) {
    for c in s.chars() {
        match c {
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '&' => o.push_str("&amp;"),
            c if (c as u32) < 32 && !matches!(c, '\t' | '\n' | '\r') => o.push_str(&format!("&#x{:X};", c as u32)),
            c => o.push(c),
        }
    }
}
pub fn escape_attr(s: &str, o: &mut String) {
    for c in s.chars() {
        match c {
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '&' => o.push_str("&amp;"),
            '"' => o.push_str("&quot;"),
            c if (c as u32) < 32 => o.push_str(&format!("&#x{:X};", c as u32)),
            c => o.push(c),
        }
    }
}

struct Writer<'a> {
    o: String,
    /// Indentation unit and line break; `None` writes everything on one line.
    indent: Option<(&'a str, &'a str)>,
    /// Prefixes declared so far, so that missing declarations can be added.
    scope: Vec<(String, Rc<str>)>,
    /// `<a></a>` is broken over two lines, as `XmlDocument.Save` does.
    split_empty: bool,
}

impl Writer<'_> {
    fn line(&mut self, depth: usize) {
        if let Some((unit, nl)) = self.indent {
            if !self.o.is_empty() {
                self.o.push_str(nl);
            }
            for _ in 0..depth {
                self.o.push_str(unit);
            }
        }
    }
    fn node(&mut self, n: &Node, depth: usize, mixed: bool) {
        if !mixed && !matches!(n.kind, Kind::Text | Kind::Whitespace | Kind::CData | Kind::Document | Kind::Fragment | Kind::Attribute) {
            self.line(depth);
        }
        match n.kind {
            Kind::Document | Kind::Fragment => {
                for k in n.kids.borrow().iter() {
                    self.node(k, depth, mixed);
                }
            }
            Kind::Element => {
                self.o.push('<');
                self.o.push_str(&n.name);
                let mark = self.scope.len();
                let attrs = n.attrs.borrow();
                for a in attrs.iter() {
                    if &*a.name == "xmlns" {
                        self.scope.push((String::new(), a.value.borrow().clone()));
                    } else if let Some(p) = a.name.strip_prefix("xmlns:") {
                        self.scope.push((p.into(), a.value.borrow().clone()));
                    }
                }
                let own = self.scope.len();
                self.need(n.prefix(), &n.ns);
                let mut made = 0;
                for a in attrs.iter() {
                    self.o.push(' ');
                    let plain = !a.name.contains(':');
                    if plain && !a.ns.is_empty() && &*a.name != "xmlns" {
                        // An attribute in a namespace cannot go without prefix.
                        let known = self.scope.iter().rev().find(|x| x.1 == a.ns && !x.0.is_empty()).map(|x| x.0.clone());
                        let p = known.unwrap_or_else(|| {
                            made += 1;
                            format!("d{}p{made}", depth + 1)
                        });
                        self.need(&p, &a.ns);
                        self.o.push_str(&p);
                        self.o.push(':');
                    } else if !plain && !a.name.starts_with("xmlns:") && !a.name.starts_with("xml:") {
                        self.need(a.prefix(), &a.ns);
                    }
                    self.attr(a);
                }
                for i in (own..self.scope.len()).rev() {
                    let (p, ns) = self.scope[i].clone();
                    self.o.push_str(if p.is_empty() { " xmlns" } else { " xmlns:" });
                    self.o.push_str(&p);
                    self.o.push_str("=\"");
                    escape_attr(&ns, &mut self.o);
                    self.o.push('"');
                }
                let kids = n.kids.borrow();
                if kids.is_empty() && n.flag.get() {
                    self.o.push_str(" />");
                    self.scope.truncate(mark);
                    return;
                }
                self.o.push('>');
                // Text switches indentation off for the rest of the element.
                let mut m = mixed;
                for k in kids.iter() {
                    m |= k.is_text();
                    self.node(k, depth + 1, m);
                }
                if !m && (self.split_empty || !kids.is_empty()) {
                    self.line(depth);
                }
                self.scope.truncate(mark);
                self.o.push_str("</");
                self.o.push_str(&n.name);
                self.o.push('>');
            }
            Kind::Attribute => self.attr(n),
            Kind::Text if &*n.name == "#raw" => self.o.push_str(&n.value.borrow()),
            Kind::Text | Kind::Whitespace => escape_text(&n.value.borrow(), &mut self.o),
            Kind::CData => {
                self.o.push_str("<![CDATA[");
                self.o.push_str(&n.value.borrow().replace("]]>", "]]]]><![CDATA[>"));
                self.o.push_str("]]>");
            }
            Kind::Comment => {
                self.o.push_str("<!--");
                self.o.push_str(&n.value.borrow());
                self.o.push_str("-->");
            }
            Kind::Pi | Kind::Declaration => {
                self.o.push_str("<?");
                self.o.push_str(&n.name);
                if !n.value.borrow().is_empty() {
                    self.o.push(' ');
                    self.o.push_str(&n.value.borrow());
                }
                self.o.push_str("?>");
            }
            Kind::DocType => {
                self.o.push_str("<!DOCTYPE ");
                self.o.push_str(&n.value.borrow());
                if !n.value.borrow().contains('[') {
                    self.o.push_str("[]");
                }
                self.o.push('>');
            }
        }
    }
    /// Notes a prefix that has to be declared, unless it is in scope.
    fn need(&mut self, p: &str, ns: &Rc<str>) {
        let bound = self.scope.iter().rev().find(|x| x.0 == p).map_or("", |x| &*x.1);
        if bound != &**ns {
            self.scope.push((p.into(), ns.clone()));
        }
    }
    fn attr(&mut self, a: &Node) {
        self.o.push_str(&a.name);
        self.o.push_str("=\"");
        escape_attr(&a.value.borrow(), &mut self.o);
        self.o.push('"');
    }
}

/// Text of the node itself.
pub fn outer(n: &Node) -> String {
    let mut w = Writer { o: String::new(), indent: None, scope: vec![], split_empty: true };
    w.node(n, 0, false);
    w.o
}
/// Text of the children.
pub fn inner(n: &Node) -> String {
    if n.kind == Kind::Attribute {
        let mut o = String::new();
        escape_text(&n.value.borrow(), &mut o);
        return o;
    }
    let mut w = Writer { o: String::new(), indent: None, scope: vec![], split_empty: true };
    for k in n.kids.borrow().iter() {
        w.node(k, 0, false);
    }
    w.o
}
/// Indented form.
pub fn pretty(n: &Node, unit: &str, nl: &str) -> String {
    pretty_with(n, unit, nl, true)
}
pub fn pretty_with(n: &Node, unit: &str, nl: &str, split_empty: bool) -> String {
    let mut w = Writer { o: String::new(), indent: Some((unit, nl)), scope: vec![], split_empty };
    w.node(n, 0, false);
    w.o
}

// ---- parsing --------------------------------------------------------------------

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    keep_ws: bool,
    cast: bool,
    entities: Vec<(String, String)>,
}
type P<T> = Result<T, String>;

pub fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == ':'
}
pub fn is_name_char(c: char) -> bool {
    is_name_start(c) || c.is_numeric() || matches!(c, '-' | '.' | '\u{b7}')
}

/// Parses a document. The error text matches the wording of .NET.
pub fn parse(s: &str, keep_ws: bool) -> P<NodeRef> {
    parse_with(s, keep_ws, false)
}
/// `cast`: rules of the `[xml]` cast, which reads fragments. It accepts empty
/// text and reports trouble at the top level in its own words.
pub fn parse_with(s: &str, keep_ws: bool, cast: bool) -> P<NodeRef> {
    let s = s.strip_prefix('\u{feff}').unwrap_or(s);
    let doc = Node::document();
    doc.flag.set(keep_ws);
    let mut p = Parser { s, b: s.as_bytes(), i: 0, keep_ws, cast, entities: vec![] };
    p.content(&doc)?;
    if doc.root().is_none() && !cast {
        return Err("Root element is missing.".into());
    }
    Ok(doc)
}

/// Parses content for `InnerXml` of an element.
pub fn parse_fragment(s: &str, ctx: &NodeRef) -> P<Vec<NodeRef>> {
    // Prefixes in scope are taken from the target element.
    let holder = Node::new(Kind::Element, "x", "", "");
    *holder.parent.borrow_mut() = Rc::downgrade(ctx);
    let mut p = Parser { s, b: s.as_bytes(), i: 0, keep_ws: true, cast: false, entities: vec![] };
    p.content(&holder)?;
    let kids = std::mem::take(&mut *holder.kids.borrow_mut());
    for k in &kids {
        *k.parent.borrow_mut() = Weak::new();
    }
    Ok(kids)
}

impl Parser<'_> {
    fn pos(&self, at: usize) -> (usize, usize) {
        let head = &self.s[..at.min(self.s.len())];
        let line = head.matches('\n').count() + 1;
        let col = head.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        (line, col)
    }
    fn err<T>(&self, msg: impl AsRef<str>, at: usize) -> P<T> {
        let (l, c) = self.pos(at);
        Err(format!("{} Line {l}, position {c}.", msg.as_ref()))
    }
    fn starts(&self, t: &str) -> bool {
        self.b[self.i.min(self.b.len())..].starts_with(t.as_bytes())
    }
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn until(&mut self, end: &str, what: &str) -> P<String> {
        match self.s[self.i..].find(end) {
            Some(n) => {
                let t = self.s[self.i..self.i + n].replace("\r\n", "\n");
                self.i += n + end.len();
                Ok(t)
            }
            None => self.err(format!("Unexpected end of file while parsing {what} has occurred."), self.b.len()),
        }
    }
    fn name(&mut self) -> P<&str> {
        let st = self.i;
        let mut it = self.s[st..].char_indices();
        match it.next() {
            Some((_, c)) if is_name_start(c) => {}
            Some((_, c)) => return self.err(format!("Name cannot begin with the '{c}' character, hexadecimal value 0x{:02X}.", c as u32), st),
            None => return self.err("Unexpected end of file has occurred.", st),
        }
        let n = it.find(|(_, c)| !is_name_char(*c)).map_or(self.s.len() - st, |x| x.0);
        self.i = st + n;
        Ok(&self.s[st..st + n])
    }

    /// Children of a document or element up to its end tag.
    fn content(&mut self, root: &NodeRef) -> P<()> {
        // Open elements with the position of their start tag.
        let mut open: Vec<(NodeRef, usize)> = Vec::new();
        let top = root.kind == Kind::Document;
        loop {
            let cur = open.last().map_or(root, |x| &x.0).clone();
            let at_top = top && open.is_empty();
            if self.i >= self.b.len() {
                if !open.is_empty() {
                    let names: Vec<&str> = open.iter().rev().map(|x| &*x.0.name).collect();
                    let m = format!("Unexpected end of file has occurred. The following elements are not closed: {}.", names.join(", "));
                    return self.err(m, self.b.len());
                }
                return Ok(());
            }
            if self.b[self.i] != b'<' {
                let st = self.i;
                let end = self.b[st..].iter().position(|c| *c == b'<').map_or(self.b.len(), |n| st + n);
                let raw = &self.s[st..end];
                let blank = raw.bytes().all(|c| matches!(c, b' ' | b'\t' | b'\r' | b'\n'));
                if at_top && !blank {
                    if self.cast {
                        return Err("The specified node cannot be inserted as the valid child of this node, because the specified node is the wrong type.".into());
                    }
                    let off = raw.len() - raw.trim_start().len();
                    return self.err("Data at the root level is invalid.", st + off);
                }
                if let Some(k) = raw.find("]]>") {
                    return self.err("']]>' is not allowed in character data.", st + k);
                }
                self.i = end;
                if !(blank && (at_top && !self.keep_ws || !self.keep_ws)) {
                    let t = self.decode(raw, st, false)?;
                    cur.append(Node::new(if blank { Kind::Whitespace } else { Kind::Text }, if blank { "#whitespace" } else { "#text" }, "", &t));
                }
                continue;
            }
            if self.starts("<!--") {
                self.i += 4;
                let t = self.until("-->", "Comment")?;
                cur.append(Node::new(Kind::Comment, "#comment", "", &t));
            } else if self.starts("<![CDATA[") {
                if at_top {
                    return self.err("Data at the root level is invalid.", self.i);
                }
                self.i += 9;
                let t = self.until("]]>", "CDATA")?;
                cur.append(Node::new(Kind::CData, "#cdata-section", "", &t));
            } else if self.starts("<?") {
                let st = self.i;
                self.i += 2;
                let n = self.name()?.to_string();
                self.ws();
                let t = self.until("?>", "PI")?;
                if n.eq_ignore_ascii_case("xml") {
                    if st != 0 {
                        return self.err("Unexpected XML declaration. The XML declaration must be the first node in the document, and no whitespace characters are allowed to appear before it.", st + 2);
                    }
                    let t = t.trim_end().replace('\'', "\"");
                    cur.append(Node::new(Kind::Declaration, "xml", "", &t));
                } else {
                    cur.append(Node::new(Kind::Pi, &n, "", &t));
                }
            } else if self.starts("<!DOCTYPE") {
                self.i += 9;
                self.ws();
                let t = self.doctype()?;
                cur.append(Node::new(Kind::DocType, t.split_whitespace().next().unwrap_or(""), "", &t));
            } else if self.starts("</") {
                let st = self.i + 2;
                self.i = st;
                let n = self.name()?.to_string();
                self.ws();
                match open.last() {
                    Some((e, _)) if *e.name == *n => {}
                    Some((e, p)) => {
                        let (l, c) = self.pos(*p);
                        let m = format!("The '{}' start tag on line {l} position {c} does not match the end tag of '{n}'.", e.name);
                        return self.err(m, st);
                    }
                    None => return self.err("Unexpected end tag.", st),
                }
                if self.b.get(self.i) != Some(&b'>') {
                    return self.unexpected("'>'");
                }
                self.i += 1;
                open.pop();
            } else {
                if at_top && root.root().is_some() {
                    if self.cast {
                        return Err("This document already has a 'DocumentElement' node.".into());
                    }
                    return self.err("There are multiple root elements.", self.i + 1);
                }
                let st = self.i + 1;
                let (e, closed) = self.element(&cur)?;
                if !closed {
                    open.push((e, st));
                }
            }
        }
    }

    fn unexpected<T>(&self, want: &str) -> P<T> {
        match self.s[self.i.min(self.s.len())..].chars().next() {
            Some(c) => self.err(format!("'{c}' is an unexpected token. The expected token is {want}."), self.i),
            None => self.err("Unexpected end of file has occurred.", self.i),
        }
    }

    fn element(&mut self, parent: &NodeRef) -> P<(NodeRef, bool)> {
        self.i += 1;
        let at = self.i;
        let name = self.name()?.to_string();
        let mut attrs: Vec<(String, String, usize)> = Vec::new();
        let closed = loop {
            let gap = self.i;
            self.ws();
            match self.b.get(self.i) {
                Some(b'>') => {
                    self.i += 1;
                    break false;
                }
                Some(b'/') => {
                    self.i += 1;
                    if self.b.get(self.i) != Some(&b'>') {
                        return self.unexpected("'>'");
                    }
                    self.i += 1;
                    break true;
                }
                None if gap == self.b.len() && attrs.is_empty() && parent.kind == Kind::Document => {
                    // Very short texts fail before the reader gets this far.
                    return if gap < 4 { self.err("Data at the root level is invalid.", at - 1) } else { self.err("Unexpected end of file while parsing Name has occurred.", gap) };
                }
                None => return self.err(format!("Unexpected end of file has occurred. The following elements are not closed: {name}."), self.b.len()),
                _ => {}
            }
            if gap == self.i {
                return self.unexpected("'>'");
            }
            let a_at = self.i;
            let n = self.name()?.to_string();
            self.ws();
            if self.b.get(self.i) != Some(&b'=') {
                return self.unexpected("'='");
            }
            self.i += 1;
            self.ws();
            let q = match self.b.get(self.i) {
                Some(q @ (b'"' | b'\'')) => *q,
                _ => return self.unexpected("'\"' or '''"),
            };
            self.i += 1;
            let st = self.i;
            let Some(len) = self.b[st..].iter().position(|c| *c == q) else {
                return self.err("Unexpected end of file has occurred.", self.b.len());
            };
            let raw = &self.s[st..st + len];
            if let Some(k) = raw.find('<') {
                return self.err("'<', hexadecimal value 0x3C, is an invalid attribute character.", st + k);
            }
            let v = self.decode(raw, st, true)?;
            self.i = st + len + 1;
            if attrs.iter().any(|a| a.0 == n) {
                return self.err(format!("'{n}' is a duplicate attribute name."), a_at);
            }
            attrs.push((n, v, a_at));
        };
        // Namespace declarations apply to the element itself.
        let bind = |p: &str| -> Option<Rc<str>> {
            let key = if p.is_empty() { "xmlns".to_string() } else { format!("xmlns:{p}") };
            match attrs.iter().find(|a| a.0 == key) {
                Some(a) => Some(a.1.as_str().into()),
                None => parent.lookup_ns(p),
            }
        };
        let split = |n: &str| n.split_once(':').map(|x| x.0.to_string()).unwrap_or_default();
        let p = split(&name);
        let Some(ns) = bind(&p) else { return self.err(format!("'{p}' is an undeclared prefix."), at) };
        let e = Node::new(Kind::Element, &name, &ns, "");
        for (n, v, a_at) in &attrs {
            let p = split(n);
            let ns: Rc<str> = if p == "xmlns" || n == "xmlns" {
                "http://www.w3.org/2000/xmlns/".into()
            } else if p.is_empty() {
                "".into()
            } else {
                match bind(&p) {
                    Some(x) => x,
                    None => return self.err(format!("'{p}' is an undeclared prefix."), *a_at),
                }
            };
            let a = Node::new(Kind::Attribute, n, &ns, v);
            *a.parent.borrow_mut() = Rc::downgrade(&e);
            e.attrs.borrow_mut().push(a);
        }
        parent.append(e.clone());
        e.flag.set(closed);
        Ok((e, closed))
    }

    /// Resolves references and normalizes line ends.
    fn decode(&self, raw: &str, at: usize, attr: bool) -> P<String> {
        if !raw.contains(['&', '\r']) && !(attr && raw.contains(['\n', '\t'])) {
            return Ok(raw.to_string());
        }
        let mut o = String::with_capacity(raw.len());
        let mut i = 0;
        let b = raw.as_bytes();
        while i < b.len() {
            match b[i] {
                b'\r' => {
                    if b.get(i + 1) == Some(&b'\n') {
                        i += 1;
                    }
                    o.push(if attr { ' ' } else { '\n' });
                    i += 1;
                }
                b'\n' | b'\t' if attr => {
                    o.push(' ');
                    i += 1;
                }
                b'&' => {
                    let Some(n) = raw[i..].find(';') else { return self.err("An error occurred while parsing EntityName.", at + i + 1) };
                    let e = &raw[i + 1..i + n];
                    if let Some(c) = e.strip_prefix('#') {
                        let v = match c.strip_prefix('x') {
                            Some(h) => u32::from_str_radix(h, 16).ok(),
                            None => c.parse().ok(),
                        };
                        match v.and_then(char::from_u32) {
                            Some(c) => o.push(c),
                            None => return self.err("Invalid syntax for a decimal numeric entity reference.", at + i + 1),
                        }
                    } else if e.is_empty() || !e.chars().all(is_name_char) {
                        return self.err("An error occurred while parsing EntityName.", at + i + 1);
                    } else {
                        match e {
                            "lt" => o.push('<'),
                            "gt" => o.push('>'),
                            "amp" => o.push('&'),
                            "quot" => o.push('"'),
                            "apos" => o.push('\''),
                            e => match self.entities.iter().find(|x| x.0 == e) {
                                Some(x) => o.push_str(&x.1),
                                None => return self.err(format!("Reference to undeclared entity '{e}'."), at + i + 1),
                            },
                        }
                    }
                    i += n + 1;
                }
                _ => {
                    let c = raw[i..].chars().next().unwrap();
                    o.push(c);
                    i += c.len_utf8();
                }
            }
        }
        Ok(o)
    }

    /// The document type; plain internal entities are remembered. External
    /// ones are never loaded.
    fn doctype(&mut self) -> P<String> {
        let st = self.i;
        let mut depth = 0;
        let mut quote = 0u8;
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else {
                match c {
                    b'"' | b'\'' => quote = c,
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    b'>' if depth == 0 => {
                        let t = self.s[st..self.i].to_string();
                        self.i += 1;
                        for d in t.split("<!ENTITY").skip(1) {
                            let d = d.trim_start();
                            let Some((n, rest)) = d.split_once(char::is_whitespace) else { continue };
                            let rest = rest.trim_start();
                            let Some(q) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else { continue };
                            if let Some(e) = rest[1..].find(q) {
                                // Nested references are not expanded, which
                                // also rules out exponential growth.
                                self.entities.push((n.to_string(), rest[1..1 + e].to_string()));
                            }
                        }
                        return Ok(t);
                    }
                    _ => {}
                }
            }
            self.i += 1;
        }
        self.err("Unexpected end of file while parsing DOCTYPE has occurred.", self.b.len())
    }
}
