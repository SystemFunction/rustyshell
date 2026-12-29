//! XPath 1.0 over the document model.

use crate::xml::{is_name_char, is_name_start, Kind, NodeRef};
use rustc_hash::FxHashMap;
use std::rc::Rc;

#[derive(Clone, Debug)]
enum Tok {
    Name(String),
    Num(f64),
    Str(String),
    Var(String),
    Op(&'static str),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Axis {
    Child,
    Descendant,
    DescendantOrSelf,
    Parent,
    Ancestor,
    AncestorOrSelf,
    Following,
    FollowingSibling,
    Preceding,
    PrecedingSibling,
    Attribute,
    SelfNode,
}

#[derive(Clone, Debug)]
enum Test {
    /// Namespace (`None`: any) and local name (`None`: any).
    Name(Option<Rc<str>>, Option<Rc<str>>),
    Node,
    Text,
    Comment,
    Pi(Option<String>),
}

#[derive(Clone, Debug)]
struct Step {
    axis: Axis,
    test: Test,
    preds: Vec<Ex>,
}

#[derive(Clone, Debug)]
enum Ex {
    Num(f64),
    Str(String),
    Bin(&'static str, Box<Ex>, Box<Ex>),
    Neg(Box<Ex>),
    Call(String, Vec<Ex>),
    /// Start (`None`: context node), absolute flag and steps.
    Path(Option<Box<Ex>>, bool, Vec<Step>),
    Filter(Box<Ex>, Vec<Ex>),
}

pub enum Val {
    Nodes(Vec<NodeRef>),
    Num(f64),
    Str(String),
    Bool(bool),
}

pub type Ns<'a> = &'a dyn Fn(&str) -> Option<Rc<str>>;

pub struct XPath(Ex);

fn bad(s: &str) -> String {
    format!("'{s}' has an invalid token.")
}

fn lex(s: &str) -> Result<Vec<Tok>, String> {
    const OPS: [&str; 24] = ["::", "//", "..", "!=", "<=", ">=", "(", ")", "[", "]", ".", "@", ",", "/", "|", "+", "-", "=", "<", ">", "*", "$", ":", "&"];
    let mut v: Vec<Tok> = Vec::new();
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_whitespace() {
            i += 1;
        } else if matches!(c[i], '"' | '\'') {
            let e = c[i + 1..].iter().position(|x| *x == c[i]).ok_or_else(|| "This is an unclosed string.".to_string())?;
            v.push(Tok::Str(c[i + 1..i + 1 + e].iter().collect()));
            i += e + 2;
        } else if c[i].is_ascii_digit() || c[i] == '.' && c.get(i + 1).is_some_and(|x| x.is_ascii_digit()) {
            let st = i;
            while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                i += 1;
            }
            v.push(Tok::Num(c[st..i].iter().collect::<String>().parse().map_err(|_| bad(s))?));
        } else if is_name_start(c[i]) && c[i] != ':' {
            let st = i;
            while i < c.len() && is_name_char(c[i]) && !(c[i] == ':' && (c.get(i + 1) == Some(&':') || c.get(i + 1) == Some(&'*'))) {
                i += 1;
            }
            // `p:*`
            if c.get(i) == Some(&':') && c.get(i + 1) == Some(&'*') {
                i += 2;
            }
            v.push(Tok::Name(c[st..i].iter().collect()));
        } else {
            let two: String = c[i..(i + 2).min(c.len())].iter().collect();
            let one = c[i].to_string();
            let Some(o) = OPS.iter().find(|o| **o == two).or_else(|| OPS.iter().find(|o| **o == one)) else { return Err(bad(s)) };
            i += o.len();
            if *o == "$" {
                let st = i;
                while i < c.len() && is_name_char(c[i]) {
                    i += 1;
                }
                v.push(Tok::Var(c[st..i].iter().collect()));
            } else {
                v.push(Tok::Op(o));
            }
        }
    }
    Ok(v)
}

struct Pr<'a> {
    t: Vec<Tok>,
    i: usize,
    src: &'a str,
    ns: Ns<'a>,
}

impl Pr<'_> {
    fn op(&mut self, o: &str) -> bool {
        let hit = matches!(self.t.get(self.i), Some(Tok::Op(x)) if *x == o);
        self.i += hit as usize;
        hit
    }
    fn peek(&self, o: &str) -> bool {
        matches!(self.t.get(self.i), Some(Tok::Op(x)) if *x == o)
    }
    fn word(&mut self, w: &str) -> bool {
        let hit = matches!(self.t.get(self.i), Some(Tok::Name(x)) if x == w);
        self.i += hit as usize;
        hit
    }
    fn need(&mut self, o: &str) -> Result<(), String> {
        if self.op(o) { Ok(()) } else { Err(bad(self.src)) }
    }
    fn expr(&mut self) -> Result<Ex, String> {
        self.level(0)
    }
    fn level(&mut self, n: usize) -> Result<Ex, String> {
        const LEVELS: [&[&str]; 6] = [&["or"], &["and"], &["=", "!="], &["<", "<=", ">", ">="], &["+", "-"], &["*", "div", "mod"]];
        if n == LEVELS.len() {
            if self.op("-") {
                return Ok(Ex::Neg(Box::new(self.level(n)?)));
            }
            return self.union();
        }
        let mut l = self.level(n + 1)?;
        'next: loop {
            for o in LEVELS[n] {
                let hit = if o.as_bytes()[0].is_ascii_alphabetic() { self.word(o) } else { self.op(o) };
                if hit {
                    let r = self.level(n + 1)?;
                    l = Ex::Bin(o, Box::new(l), Box::new(r));
                    continue 'next;
                }
            }
            return Ok(l);
        }
    }
    fn union(&mut self) -> Result<Ex, String> {
        let mut l = self.path()?;
        while self.op("|") {
            let r = self.path()?;
            l = Ex::Bin("|", Box::new(l), Box::new(r));
        }
        Ok(l)
    }
    fn path(&mut self) -> Result<Ex, String> {
        // A filter expression: literal, call or parenthesis.
        let start = match self.t.get(self.i) {
            Some(Tok::Num(n)) => {
                let n = *n;
                self.i += 1;
                Some(Ex::Num(n))
            }
            Some(Tok::Str(s)) => {
                let s = s.clone();
                self.i += 1;
                Some(Ex::Str(s))
            }
            Some(Tok::Var(v)) => return Err(format!("The variable '{v}' is undefined.")),
            Some(Tok::Op("(")) => {
                self.i += 1;
                let e = self.expr()?;
                self.need(")")?;
                Some(e)
            }
            Some(Tok::Name(n)) if matches!(self.t.get(self.i + 1), Some(Tok::Op("("))) && !matches!(n.as_str(), "node" | "text" | "comment" | "processing-instruction") => {
                let n = n.clone();
                self.i += 2;
                let mut a = Vec::new();
                if !self.op(")") {
                    loop {
                        a.push(self.expr()?);
                        if self.op(")") {
                            break;
                        }
                        self.need(",")?;
                    }
                }
                Some(Ex::Call(n, a))
            }
            _ => None,
        };
        if let Some(e) = start {
            let p = self.preds()?;
            let e = if p.is_empty() { e } else { Ex::Filter(Box::new(e), p) };
            if self.peek("/") || self.peek("//") {
                let mut steps = Vec::new();
                self.steps(&mut steps)?;
                return Ok(Ex::Path(Some(Box::new(e)), false, steps));
            }
            return Ok(e);
        }
        let mut steps = Vec::new();
        if self.peek("/") || self.peek("//") {
            let lone = self.peek("/") && !matches!(self.t.get(self.i + 1), Some(Tok::Name(_) | Tok::Op("." | ".." | "@" | "*")));
            if lone {
                self.i += 1;
                return Ok(Ex::Path(None, true, steps));
            }
            self.steps(&mut steps)?;
            return Ok(Ex::Path(None, true, steps));
        }
        steps.push(self.step()?);
        self.steps(&mut steps)?;
        Ok(Ex::Path(None, false, steps))
    }
    fn steps(&mut self, v: &mut Vec<Step>) -> Result<(), String> {
        loop {
            if self.op("//") {
                v.push(Step { axis: Axis::DescendantOrSelf, test: Test::Node, preds: vec![] });
            } else if !self.op("/") {
                return Ok(());
            }
            v.push(self.step()?);
        }
    }
    fn preds(&mut self) -> Result<Vec<Ex>, String> {
        let mut p = Vec::new();
        while self.op("[") {
            p.push(self.expr()?);
            self.need("]")?;
        }
        Ok(p)
    }
    fn step(&mut self) -> Result<Step, String> {
        if self.op(".") {
            return Ok(Step { axis: Axis::SelfNode, test: Test::Node, preds: self.preds()? });
        }
        if self.op("..") {
            return Ok(Step { axis: Axis::Parent, test: Test::Node, preds: self.preds()? });
        }
        let mut axis = Axis::Child;
        if self.op("@") {
            axis = Axis::Attribute;
        } else if let (Some(Tok::Name(n)), Some(Tok::Op("::"))) = (self.t.get(self.i), self.t.get(self.i + 1)) {
            axis = match n.as_str() {
                "child" => Axis::Child,
                "descendant" => Axis::Descendant,
                "descendant-or-self" => Axis::DescendantOrSelf,
                "parent" => Axis::Parent,
                "ancestor" => Axis::Ancestor,
                "ancestor-or-self" => Axis::AncestorOrSelf,
                "following" => Axis::Following,
                "following-sibling" => Axis::FollowingSibling,
                "preceding" => Axis::Preceding,
                "preceding-sibling" => Axis::PrecedingSibling,
                "attribute" => Axis::Attribute,
                "self" => Axis::SelfNode,
                _ => return Err(bad(self.src)),
            };
            self.i += 2;
        }
        let test = if self.op("*") {
            Test::Name(None, None)
        } else {
            let Some(Tok::Name(n)) = self.t.get(self.i).cloned() else { return Err("Expression must evaluate to a node-set.".into()) };
            self.i += 1;
            if self.op("(") {
                let arg = if let Some(Tok::Str(s)) = self.t.get(self.i) {
                    let s = s.clone();
                    self.i += 1;
                    Some(s)
                } else {
                    None
                };
                self.need(")")?;
                match n.as_str() {
                    "node" => Test::Node,
                    "text" => Test::Text,
                    "comment" => Test::Comment,
                    "processing-instruction" => Test::Pi(arg),
                    _ => return Err(bad(self.src)),
                }
            } else {
                match n.split_once(':') {
                    Some((p, l)) => {
                        let Some(u) = (self.ns)(p) else { return Err("Namespace Manager or XsltContext needed. This query has a prefix, variable, or user-defined function.".into()) };
                        Test::Name(Some(u), (l != "*").then(|| l.into()))
                    }
                    None => Test::Name(Some("".into()), Some(n.as_str().into())),
                }
            }
        };
        Ok(Step { axis, test, preds: self.preds()? })
    }
}

// ---- evaluation ------------------------------------------------------------------

struct Env {
    root: NodeRef,
    /// Document order, built when needed.
    order: std::cell::OnceCell<FxHashMap<usize, usize>>,
}

struct Ctx<'a> {
    node: &'a NodeRef,
    pos: usize,
    size: usize,
    env: &'a Env,
}

fn addr(n: &NodeRef) -> usize {
    Rc::as_ptr(n) as usize
}

fn visible(k: Kind) -> bool {
    !matches!(k, Kind::Declaration | Kind::DocType)
}

impl Env {
    fn order(&self) -> &FxHashMap<usize, usize> {
        self.order.get_or_init(|| {
            fn walk(n: &NodeRef, m: &mut FxHashMap<usize, usize>) {
                m.insert(addr(n), m.len());
                for a in n.attrs.borrow().iter() {
                    m.insert(addr(a), m.len());
                }
                for k in n.kids.borrow().iter() {
                    walk(k, m);
                }
            }
            let mut m = FxHashMap::default();
            walk(&self.root, &mut m);
            m
        })
    }
    fn sort(&self, v: &mut Vec<NodeRef>) {
        if v.len() > 1 {
            let o = self.order();
            v.sort_by_key(|n| o.get(&addr(n)).copied().unwrap_or(usize::MAX));
            v.dedup_by(|a, b| Rc::ptr_eq(a, b));
        }
    }
}

fn kids(n: &NodeRef) -> Vec<NodeRef> {
    n.kids.borrow().iter().filter(|k| visible(k.kind)).cloned().collect()
}
fn descend(n: &NodeRef, o: &mut Vec<NodeRef>) {
    for k in n.kids.borrow().iter().filter(|k| visible(k.kind)) {
        o.push(k.clone());
        descend(k, o);
    }
}
fn siblings(n: &NodeRef, after: bool) -> Vec<NodeRef> {
    let Some((p, i)) = n.position() else { return vec![] };
    let k = p.kids.borrow();
    if after { k[i + 1..].iter().filter(|k| visible(k.kind)).cloned().collect() } else { k[..i].iter().rev().filter(|k| visible(k.kind)).cloned().collect() }
}

/// Nodes of an axis; reverse axes start with the nearest node.
fn axis(a: Axis, n: &NodeRef) -> Vec<NodeRef> {
    let mut o = Vec::new();
    match a {
        Axis::Child => return kids(n),
        Axis::Descendant => descend(n, &mut o),
        Axis::DescendantOrSelf => {
            o.push(n.clone());
            descend(n, &mut o);
        }
        Axis::SelfNode => o.push(n.clone()),
        Axis::Parent => o.extend(n.up()),
        Axis::Ancestor | Axis::AncestorOrSelf => {
            let mut c = if a == Axis::Ancestor { n.up() } else { Some(n.clone()) };
            while let Some(x) = c {
                c = x.up();
                o.push(x);
            }
        }
        Axis::Attribute => o.extend(n.attrs.borrow().iter().filter(|a| &*a.name != "xmlns" && !a.name.starts_with("xmlns:")).cloned()),
        Axis::FollowingSibling => return siblings(n, true),
        Axis::PrecedingSibling => return siblings(n, false),
        Axis::Following | Axis::Preceding => {
            let mut c = Some(n.clone());
            while let Some(x) = c {
                for s in siblings(&x, a == Axis::Following) {
                    if a == Axis::Following {
                        o.push(s.clone());
                        descend(&s, &mut o);
                    } else {
                        let mut d = vec![s.clone()];
                        descend(&s, &mut d);
                        o.extend(d.into_iter().rev());
                    }
                }
                c = x.up();
            }
        }
    }
    o
}

fn matches(t: &Test, a: Axis, n: &NodeRef) -> bool {
    match t {
        Test::Node => true,
        Test::Text => n.is_text(),
        Test::Comment => n.kind == Kind::Comment,
        Test::Pi(x) => n.kind == Kind::Pi && x.as_ref().is_none_or(|x| **x == *n.name),
        Test::Name(ns, l) => n.kind == (if a == Axis::Attribute { Kind::Attribute } else { Kind::Element }) && ns.as_ref().is_none_or(|x| **x == *n.ns) && l.as_ref().is_none_or(|x| **x == *n.local()),
    }
}

fn num(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit() || b == b'.' || b == b'-') {
        return f64::NAN;
    }
    t.parse().unwrap_or(f64::NAN)
}
fn num_text(d: f64) -> String {
    if d.is_nan() {
        "NaN".into()
    } else if d.is_infinite() {
        if d > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else if d == 0.0 {
        "0".into()
    } else {
        format!("{d}")
    }
}

impl Val {
    pub fn text(&self) -> String {
        match self {
            Val::Nodes(v) => v.first().map(|n| n.text()).unwrap_or_default(),
            Val::Num(d) => num_text(*d),
            Val::Str(s) => s.clone(),
            Val::Bool(b) => b.to_string(),
        }
    }
    pub fn number(&self) -> f64 {
        match self {
            Val::Num(d) => *d,
            Val::Bool(b) => *b as i32 as f64,
            v => num(&v.text()),
        }
    }
    pub fn truth(&self) -> bool {
        match self {
            Val::Nodes(v) => !v.is_empty(),
            Val::Num(d) => *d != 0.0 && !d.is_nan(),
            Val::Str(s) => !s.is_empty(),
            Val::Bool(b) => *b,
        }
    }
}

fn compare(o: &str, a: &Val, b: &Val) -> bool {
    let by_num = |x: f64, y: f64| match o {
        "=" => x == y,
        "!=" => x != y,
        "<" => x < y,
        "<=" => x <= y,
        ">" => x > y,
        _ => x >= y,
    };
    let eq = matches!(o, "=" | "!=");
    match (a, b) {
        (Val::Nodes(x), Val::Nodes(y)) => {
            let ys: Vec<String> = y.iter().map(|n| n.text()).collect();
            x.iter().any(|n| {
                let t = n.text();
                ys.iter().any(|u| if eq { (t == *u) == (o == "=") } else { by_num(num(&t), num(u)) })
            })
        }
        (Val::Nodes(x), y) => match y {
            Val::Bool(q) if eq => (!x.is_empty() == *q) == (o == "="),
            Val::Str(s) if eq => x.iter().any(|n| (n.text() == *s) == (o == "=")),
            y => x.iter().any(|n| by_num(num(&n.text()), y.number())),
        },
        (x, Val::Nodes(_)) => compare(
            match o {
                "<" => ">",
                "<=" => ">=",
                ">" => "<",
                ">=" => "<=",
                o => o,
            },
            b,
            x,
        ),
        (x, y) if eq => {
            let same = if matches!(x, Val::Bool(_)) || matches!(y, Val::Bool(_)) {
                x.truth() == y.truth()
            } else if matches!(x, Val::Num(_)) || matches!(y, Val::Num(_)) {
                x.number() == y.number()
            } else {
                x.text() == y.text()
            };
            same == (o == "=")
        }
        (x, y) => by_num(x.number(), y.number()),
    }
}

fn filter(e: &Ex, v: Vec<NodeRef>, env: &Env) -> Result<Vec<NodeRef>, String> {
    let size = v.len();
    let mut o = Vec::new();
    for (i, n) in v.into_iter().enumerate() {
        let keep = match eval(e, &Ctx { node: &n, pos: i + 1, size, env })? {
            Val::Num(d) => d == (i + 1) as f64,
            r => r.truth(),
        };
        if keep {
            o.push(n);
        }
    }
    Ok(o)
}

fn walk(steps: &[Step], start: Vec<NodeRef>, env: &Env) -> Result<Vec<NodeRef>, String> {
    let mut cur = start;
    let mut i = 0;
    while i < steps.len() {
        let mut s = &steps[i];
        // `//x` without predicates walks the tree once.
        let joined;
        if s.axis == Axis::DescendantOrSelf && matches!(s.test, Test::Node) && s.preds.is_empty() {
            if let Some(n) = steps.get(i + 1).filter(|n| n.axis == Axis::Child && n.preds.is_empty()) {
                joined = Step { axis: Axis::Descendant, test: n.test.clone(), preds: vec![] };
                s = &joined;
                i += 1;
            }
        }
        let mut next = Vec::new();
        let many = cur.len() > 1;
        for n in &cur {
            let mut v: Vec<NodeRef> = axis(s.axis, n).into_iter().filter(|x| matches(&s.test, s.axis, x)).collect();
            for p in &s.preds {
                v = filter(p, v, env)?;
            }
            next.extend(v);
        }
        if many || matches!(s.axis, Axis::Ancestor | Axis::AncestorOrSelf | Axis::Preceding | Axis::PrecedingSibling) {
            env.sort(&mut next);
        }
        cur = next;
        i += 1;
    }
    Ok(cur)
}

fn eval(e: &Ex, c: &Ctx) -> Result<Val, String> {
    Ok(match e {
        Ex::Num(d) => Val::Num(*d),
        Ex::Str(s) => Val::Str(s.clone()),
        Ex::Neg(x) => Val::Num(-eval(x, c)?.number()),
        Ex::Bin("or", a, b) => Val::Bool(eval(a, c)?.truth() || eval(b, c)?.truth()),
        Ex::Bin("and", a, b) => Val::Bool(eval(a, c)?.truth() && eval(b, c)?.truth()),
        Ex::Bin("|", a, b) => {
            let (Val::Nodes(mut x), Val::Nodes(y)) = (eval(a, c)?, eval(b, c)?) else { return Err("Expression must evaluate to a node-set.".into()) };
            x.extend(y);
            c.env.sort(&mut x);
            Val::Nodes(x)
        }
        Ex::Bin(o, a, b) => {
            let (x, y) = (eval(a, c)?, eval(b, c)?);
            match *o {
                "+" => Val::Num(x.number() + y.number()),
                "-" => Val::Num(x.number() - y.number()),
                "*" => Val::Num(x.number() * y.number()),
                "div" => Val::Num(x.number() / y.number()),
                "mod" => Val::Num(x.number() % y.number()),
                o => Val::Bool(compare(o, &x, &y)),
            }
        }
        Ex::Path(start, abs, steps) => {
            let from = match start {
                Some(s) => match eval(s, c)? {
                    Val::Nodes(v) => v,
                    _ => return Err("Expression must evaluate to a node-set.".into()),
                },
                None if *abs => vec![c.env.root.clone()],
                None => vec![c.node.clone()],
            };
            Val::Nodes(walk(steps, from, c.env)?)
        }
        Ex::Filter(x, preds) => {
            let Val::Nodes(mut v) = eval(x, c)? else { return Err("Expression must evaluate to a node-set.".into()) };
            for p in preds {
                v = filter(p, v, c.env)?;
            }
            Val::Nodes(v)
        }
        Ex::Call(n, a) => call(n, a, c)?,
    })
}

fn call(n: &str, a: &[Ex], c: &Ctx) -> Result<Val, String> {
    let v = a.iter().map(|x| eval(x, c)).collect::<Result<Vec<_>, _>>()?;
    let own = || c.node.text();
    let text = |i: usize| v.get(i).map(|x| x.text()).unwrap_or_default();
    let node = || match v.first() {
        Some(Val::Nodes(x)) => x.first().cloned(),
        _ => Some(c.node.clone()),
    };
    let named = |k: Kind| matches!(k, Kind::Element | Kind::Attribute | Kind::Pi);
    Ok(match (n, v.len()) {
        ("position", 0) => Val::Num(c.pos as f64),
        ("last", 0) => Val::Num(c.size as f64),
        ("count", 1) => match &v[0] {
            Val::Nodes(x) => Val::Num(x.len() as f64),
            _ => return Err("Expression must evaluate to a node-set.".into()),
        },
        ("name", 0 | 1) => Val::Str(node().filter(|n| named(n.kind)).map(|n| n.name.to_string()).unwrap_or_default()),
        ("local-name", 0 | 1) => Val::Str(node().filter(|n| named(n.kind)).map(|n| n.local().to_string()).unwrap_or_default()),
        ("namespace-uri", 0 | 1) => Val::Str(node().map(|n| n.ns.to_string()).unwrap_or_default()),
        ("string", 0) => Val::Str(own()),
        ("string", 1) => Val::Str(text(0)),
        ("concat", 2..) => Val::Str(v.iter().map(|x| x.text()).collect()),
        ("starts-with", 2) => Val::Bool(text(0).starts_with(&text(1))),
        ("contains", 2) => Val::Bool(text(0).contains(&text(1))),
        ("substring-before", 2) => Val::Str(text(0).split_once(&text(1)).map(|x| x.0.to_string()).unwrap_or_default()),
        ("substring-after", 2) => Val::Str(text(0).split_once(&text(1)).map(|x| x.1.to_string()).unwrap_or_default()),
        ("substring", 2 | 3) => {
            let from = (v[1].number() + 0.5).floor();
            let to = v.get(2).map_or(f64::INFINITY, |l| from + (l.number() + 0.5).floor());
            Val::Str(text(0).chars().enumerate().filter(|(i, _)| (*i + 1) as f64 >= from && ((*i + 1) as f64) < to).map(|x| x.1).collect())
        }
        ("string-length", 0) => Val::Num(own().chars().count() as f64),
        ("string-length", 1) => Val::Num(text(0).chars().count() as f64),
        ("normalize-space", 0 | 1) => Val::Str(if v.is_empty() { own() } else { text(0) }.split_whitespace().collect::<Vec<_>>().join(" ")),
        ("translate", 3) => {
            let (f, t): (Vec<char>, Vec<char>) = (text(1).chars().collect(), text(2).chars().collect());
            Val::Str(text(0).chars().filter_map(|c| match f.iter().position(|x| *x == c) {
                Some(i) => t.get(i).copied(),
                None => Some(c),
            }).collect())
        }
        ("boolean", 1) => Val::Bool(v[0].truth()),
        ("not", 1) => Val::Bool(!v[0].truth()),
        ("true", 0) => Val::Bool(true),
        ("false", 0) => Val::Bool(false),
        ("number", 0) => Val::Num(num(&own())),
        ("number", 1) => Val::Num(v[0].number()),
        ("sum", 1) => match &v[0] {
            Val::Nodes(x) => Val::Num(x.iter().map(|n| num(&n.text())).sum()),
            _ => return Err("Expression must evaluate to a node-set.".into()),
        },
        ("floor", 1) => Val::Num(v[0].number().floor()),
        ("ceiling", 1) => Val::Num(v[0].number().ceil()),
        ("round", 1) => Val::Num((v[0].number() + 0.5).floor()),
        ("id", 1) => {
            let ids = text(0);
            let mut all = Vec::new();
            descend(&c.env.root, &mut all);
            Val::Nodes(all.into_iter().filter(|n| n.attr_text("id").or_else(|| n.attr_text("xml:id")).is_some_and(|i| ids.split_whitespace().any(|x| *x == *i))).collect())
        }
        ("lang", 1) => {
            let want = text(0).to_ascii_lowercase();
            let mut cur = Some(c.node.clone());
            let mut hit = false;
            while let Some(x) = cur {
                if let Some(l) = x.attr_text("xml:lang") {
                    let l = l.to_ascii_lowercase();
                    hit = l == want || l.starts_with(&format!("{want}-"));
                    break;
                }
                cur = x.up();
            }
            Val::Bool(hit)
        }
        _ => return Err(format!("The function '{n}' is not supported or was called with the wrong number of arguments.")),
    })
}

impl XPath {
    pub fn parse(s: &str, ns: Ns) -> Result<XPath, String> {
        let mut p = Pr { t: lex(s)?, i: 0, src: s, ns };
        let e = p.expr()?;
        if p.i < p.t.len() {
            return Err(bad(s));
        }
        Ok(XPath(e))
    }
    pub fn eval(&self, node: &NodeRef) -> Result<Val, String> {
        let mut root = node.clone();
        while let Some(p) = root.up() {
            root = p;
        }
        let env = Env { root, order: Default::default() };
        eval(&self.0, &Ctx { node, pos: 1, size: 1, env: &env })
    }
    pub fn select(&self, node: &NodeRef) -> Result<Vec<NodeRef>, String> {
        match self.eval(node)? {
            Val::Nodes(v) => Ok(v),
            _ => Err("The expression passed to this method should result in a NodeSet.".into()),
        }
    }
}
