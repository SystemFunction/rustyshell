//! Test-Json: a strict syntax check and validation against a JSON schema.

use rsh_core::pipeline::Cx;
use rsh_core::text;
use rsh_core::value::*;
use rust_decimal::Decimal;
use std::rc::Rc;

#[derive(Debug, Clone)]
pub enum Js {
    Null,
    Bool(bool),
    /// Source text and value.
    Num(String, f64),
    Str(String),
    Arr(Vec<Js>),
    Obj(Vec<(String, Js)>),
}

struct Strict<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    comments: bool,
    trailing: bool,
    depth: usize,
}

/// Reads JSON the strict way: no comments, trailing commas or single quotes.
pub fn strict(s: &str, comments: bool, trailing: bool) -> Option<Js> {
    let s = s.strip_prefix('\u{feff}').unwrap_or(s);
    let mut p = Strict { s, b: s.as_bytes(), i: 0, comments, trailing, depth: 0 };
    p.ws()?;
    let v = p.value()?;
    p.ws()?;
    (p.i == p.b.len()).then_some(v)
}

impl Strict<'_> {
    fn ws(&mut self) -> Option<()> {
        while let Some(c) = self.b.get(self.i) {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => self.i += 1,
                b'/' if self.comments => match self.b.get(self.i + 1)? {
                    b'/' => self.i = self.s[self.i..].find('\n').map_or(self.b.len(), |n| self.i + n),
                    b'*' => self.i += self.s[self.i + 2..].find("*/")? + 4,
                    _ => return None,
                },
                _ => break,
            }
        }
        Some(())
    }
    fn digits(&mut self) -> Option<()> {
        let st = self.i;
        while self.b.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        (self.i > st).then_some(())
    }
    fn value(&mut self) -> Option<Js> {
        for (w, v) in [("true", Js::Bool(true)), ("false", Js::Bool(false)), ("null", Js::Null)] {
            if self.b[self.i..].starts_with(w.as_bytes()) {
                self.i += w.len();
                return Some(v);
            }
        }
        match self.b.get(self.i)? {
            b'"' => self.string().map(Js::Str),
            b'-' | b'0'..=b'9' => {
                let st = self.i;
                if self.b[self.i] == b'-' {
                    self.i += 1;
                }
                if self.b.get(self.i) == Some(&b'0') {
                    self.i += 1;
                } else {
                    self.digits()?;
                }
                if self.b.get(self.i) == Some(&b'.') {
                    self.i += 1;
                    self.digits()?;
                }
                if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                    self.i += 1;
                    if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                        self.i += 1;
                    }
                    self.digits()?;
                }
                let t = &self.s[st..self.i];
                Some(Js::Num(t.into(), t.parse().ok()?))
            }
            b'[' => {
                self.open()?;
                let mut o = vec![];
                self.ws()?;
                while self.b.get(self.i)? != &b']' {
                    o.push(self.value()?);
                    if !self.comma(b']')? {
                        break;
                    }
                }
                self.close();
                Some(Js::Arr(o))
            }
            b'{' => {
                self.open()?;
                let mut o: Vec<(String, Js)> = vec![];
                self.ws()?;
                while self.b.get(self.i)? != &b'}' {
                    let k = (self.b[self.i] == b'"').then(|| self.string())??;
                    self.ws()?;
                    if self.b.get(self.i)? != &b':' {
                        return None;
                    }
                    self.i += 1;
                    self.ws()?;
                    let v = self.value()?;
                    o.push((k, v));
                    if !self.comma(b'}')? {
                        break;
                    }
                }
                self.close();
                Some(Js::Obj(o))
            }
            _ => None,
        }
    }
    fn open(&mut self) -> Option<()> {
        self.i += 1;
        self.depth += 1;
        (self.depth <= 64).then_some(())
    }
    fn close(&mut self) {
        self.i += 1;
        self.depth -= 1;
    }
    /// After an item: true if another one follows.
    fn comma(&mut self, end: u8) -> Option<bool> {
        self.ws()?;
        let c = *self.b.get(self.i)?;
        if c == end {
            return Some(false);
        }
        if c != b',' {
            return None;
        }
        self.i += 1;
        self.ws()?;
        if self.b.get(self.i)? == &end && !self.trailing {
            return None;
        }
        Some(true)
    }
    fn string(&mut self) -> Option<String> {
        let st = self.i;
        self.i += 1;
        let mut esc = false;
        loop {
            match self.b.get(self.i)? {
                b'"' => break,
                b'\\' => {
                    esc = true;
                    self.i += 1;
                    match self.b.get(self.i)? {
                        b'u' => {
                            if !self.b.get(self.i + 1..self.i + 5)?.iter().all(|c| c.is_ascii_hexdigit()) {
                                return None;
                            }
                        }
                        c if b"\"\\/bfnrt".contains(c) => {}
                        _ => return None,
                    }
                }
                c if *c < 0x20 => return None,
                _ => {}
            }
            self.i += 1;
        }
        self.i += 1;
        let raw = &self.s[st..self.i];
        if !esc {
            return Some(raw[1..raw.len() - 1].into());
        }
        match crate::json::Reader::new(raw, false, crate::json::Dates::Text, 1).document() {
            Ok(Some(v)) => Some(v.to_string_lossy()),
            _ => None,
        }
    }
}

impl Js {
    fn get(&self, k: &str) -> Option<&Js> {
        match self {
            Js::Obj(o) => o.iter().rev().find(|e| e.0 == k).map(|e| &e.1),
            _ => None,
        }
    }
    fn num(&self) -> Option<f64> {
        match self {
            Js::Num(_, n) => Some(*n),
            _ => None,
        }
    }
    fn str(&self) -> Option<&str> {
        match self {
            Js::Str(s) => Some(s),
            _ => None,
        }
    }
    fn items(&self) -> &[Js] {
        match self {
            Js::Arr(a) => a,
            _ => &[],
        }
    }
    fn is_int(&self) -> bool {
        matches!(self, Js::Num(_, n) if n.fract() == 0.0)
    }
    fn kind(&self) -> &'static str {
        match self {
            Js::Null => "null",
            Js::Bool(_) => "boolean",
            Js::Num(..) => if self.is_int() { "integer" } else { "number" },
            Js::Str(_) => "string",
            Js::Arr(_) => "array",
            Js::Obj(_) => "object",
        }
    }
    fn same(&self, o: &Js) -> bool {
        match (self, o) {
            (Js::Null, Js::Null) => true,
            (Js::Bool(a), Js::Bool(b)) => a == b,
            (Js::Num(_, a), Js::Num(_, b)) => a == b,
            (Js::Str(a), Js::Str(b)) => a == b,
            (Js::Arr(a), Js::Arr(b)) => a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.same(y)),
            (Js::Obj(a), Js::Obj(b)) => a.len() == b.len() && a.iter().all(|(k, x)| o.get(k).is_some_and(|y| x.same(y))),
            _ => false,
        }
    }
    fn text(&self, o: &mut String) {
        let mut list = |open: char, close: char, n: usize, f: &mut dyn FnMut(usize, &mut String)| {
            o.push(open);
            for i in 0..n {
                if i > 0 {
                    o.push(',');
                }
                f(i, o);
            }
            o.push(close);
        };
        match self {
            Js::Null => o.push_str("null"),
            Js::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
            Js::Num(t, _) => o.push_str(t),
            Js::Str(s) => crate::json::quote(s, crate::json::Escape::NonAscii, o),
            Js::Arr(a) => list('[', ']', a.len(), &mut |i, o| a[i].text(o)),
            Js::Obj(m) => list('{', '}', m.len(), &mut |i, o| {
                crate::json::quote(&m[i].0, crate::json::Escape::NonAscii, o);
                o.push(':');
                m[i].1.text(o)
            }),
        }
    }
}

const TYPES: [&str; 7] = ["null", "boolean", "integer", "number", "string", "array", "object"];

/// Whether a document can be used as a schema.
fn valid_schema(s: &Js) -> bool {
    let Js::Obj(m) = s else { return matches!(s, Js::Bool(_)) };
    m.iter().all(|(k, v)| match k.as_str() {
        "type" => match v {
            Js::Str(t) => TYPES.contains(&t.as_str()),
            Js::Arr(a) => a.iter().all(|t| t.str().is_some_and(|t| TYPES.contains(&t))),
            _ => false,
        },
        "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => match v {
            Js::Obj(p) => p.iter().all(|x| valid_schema(&x.1)) && (k != "patternProperties" || p.iter().all(|x| text::regex(&x.0, 0).is_ok())),
            _ => false,
        },
        "items" => matches!(v, Js::Arr(a) if a.iter().all(valid_schema)) || valid_schema(v),
        "additionalProperties" | "additionalItems" | "contains" | "not" | "if" | "then" | "else" | "propertyNames" | "unevaluatedProperties" | "unevaluatedItems" => valid_schema(v),
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => matches!(v, Js::Arr(a) if !a.is_empty() && a.iter().all(valid_schema)),
        "required" => matches!(v, Js::Arr(a) if a.iter().all(|x| x.str().is_some())),
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => v.num().is_some(),
        "multipleOf" => v.num().is_some_and(|n| n > 0.0),
        "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties" | "maxProperties" | "minContains" | "maxContains" => v.is_int() && v.num().is_some_and(|n| n >= 0.0),
        "pattern" => v.str().is_some_and(|p| text::regex(p, 0).is_ok()),
        "enum" => matches!(v, Js::Arr(_)),
        "uniqueItems" => matches!(v, Js::Bool(_)),
        "$ref" | "$schema" | "$id" | "$anchor" | "format" | "title" | "description" => v.str().is_some(),
        _ => true,
    })
}

/// What a schema says about one value.
#[derive(Default)]
struct Outcome {
    ok: bool,
    /// Messages with the place in the document.
    errors: Vec<(String, String)>,
    /// Messages of subschemas, listed after the own ones.
    nested: Vec<(String, String)>,
    props: Vec<String>,
    /// Number of leading items that were looked at.
    items: usize,
}

struct Check<'a> {
    root: &'a Js,
    depth: usize,
}

/// A reference that leads nowhere.
struct Unresolved;
type S<T> = Result<T, Unresolved>;

impl<'a> Check<'a> {
    fn resolve(&self, r: &str) -> S<&'a Js> {
        let bad = || Unresolved;
        let id = self.root.get("$id").and_then(|i| i.str());
        let frag = match r.split_once('#') {
            Some((b, f)) if b.is_empty() || Some(b) == id => f,
            None if Some(r) == id => "",
            _ => return Err(bad()),
        };
        let f = unescape(frag);
        if f.is_empty() {
            return Ok(self.root);
        }
        if let Some(path) = f.strip_prefix('/') {
            let mut at = self.root;
            for part in path.split('/') {
                let k = part.replace("~1", "/").replace("~0", "~");
                at = match at {
                    Js::Arr(a) => k.parse::<usize>().ok().and_then(|i| a.get(i)),
                    _ => at.get(&k),
                }
                .ok_or_else(bad)?;
            }
            return Ok(at);
        }
        fn anchor<'b>(s: &'b Js, n: &str) -> Option<&'b Js> {
            match s {
                Js::Obj(m) => {
                    if s.get("$anchor").and_then(|a| a.str()) == Some(n) {
                        return Some(s);
                    }
                    m.iter().find_map(|x| anchor(&x.1, n))
                }
                Js::Arr(a) => a.iter().find_map(|x| anchor(x, n)),
                _ => None,
            }
        }
        anchor(self.root, &f).ok_or_else(bad)
    }

    fn run(&mut self, s: &'a Js, v: &Js, at: &str) -> S<Outcome> {
        let mut o = Outcome { ok: true, ..Default::default() };
        let m = match s {
            Js::Bool(true) => return Ok(o),
            Js::Bool(false) => {
                o.ok = false;
                o.errors.push(("All values fail against the false schema".into(), at.into()));
                return Ok(o);
            }
            Js::Obj(m) => m,
            _ => return Ok(o),
        };
        if self.depth > 200 {
            return Err(Unresolved);
        }
        self.depth += 1;
        // Keywords that depend on others come last.
        let late = |k: &str| match k {
            "additionalProperties" | "additionalItems" | "items" | "contains" => 1,
            "unevaluatedProperties" | "unevaluatedItems" => 2,
            _ => 0,
        };
        for round in 0..3 {
            for (k, x) in m.iter().filter(|e| late(&e.0) == round) {
                self.keyword(s, k, x, v, at, &mut o)?;
            }
        }
        self.depth -= 1;
        Ok(o)
    }

    /// Runs a subschema whose failure is a failure of the parent.
    fn must(&mut self, s: &'a Js, v: &Js, at: &str, o: &mut Outcome) -> S<bool> {
        let r = self.run(s, v, at)?;
        if r.ok {
            self.merge(&r, o);
        } else {
            o.ok = false;
            o.nested.extend(r.errors);
            o.nested.extend(r.nested);
        }
        Ok(r.ok)
    }
    /// What a subschema for the same value has looked at.
    fn merge(&self, r: &Outcome, o: &mut Outcome) {
        o.props.extend(r.props.iter().cloned());
        o.items = o.items.max(r.items);
    }

    fn keyword(&mut self, s: &'a Js, k: &str, x: &'a Js, v: &Js, at: &str, o: &mut Outcome) -> S<()> {
        let fail = |o: &mut Outcome, m: String| {
            o.ok = false;
            o.errors.push((m, at.to_string()));
        };
        let child = |k: &str| format!("{at}/{}", k.replace('~', "~0").replace('/', "~1"));
        let limit = x.num().unwrap_or(0.0);
        let size = |o: &mut Outcome, n: Option<usize>, min: bool, unit: &str| {
            if let Some(n) = n {
                if if min { (n as f64) < limit } else { n as f64 > limit } {
                    let verb = if unit == "characters" { "be" } else { "have" };
                    fail(o, format!("Value should {verb} at {} {limit} {unit}", if min { "least" } else { "most" }));
                }
            }
        };
        let chars = || v.str().map(|s| s.chars().count());
        let count = || if let Js::Arr(a) = v { Some(a.len()) } else { None };
        let fields = || if let Js::Obj(m) = v { Some(m.len()) } else { None };
        match k {
            "minLength" => size(o, chars(), true, "characters"),
            "maxLength" => size(o, chars(), false, "characters"),
            "minItems" => size(o, count(), true, "items"),
            "maxItems" => size(o, count(), false, "items"),
            "minProperties" => size(o, fields(), true, "properties"),
            "maxProperties" => size(o, fields(), false, "properties"),
            "type" => {
                let names: Vec<&str> = match x {
                    Js::Arr(a) => a.iter().filter_map(|t| t.str()).collect(),
                    _ => x.str().into_iter().collect(),
                };
                let own = v.kind();
                if !names.iter().any(|n| *n == own || *n == "number" && own == "integer") {
                    fail(o, format!("Value is \"{own}\" but should be \"{}\"", names.join(", ")));
                }
            }
            "enum" => {
                if !x.items().iter().any(|e| e.same(v)) {
                    fail(o, "Value should match one of the values specified by the enum".into());
                }
            }
            "const" => {
                if !x.same(v) {
                    let mut t = String::new();
                    x.text(&mut t);
                    fail(o, format!("Expected \"{t}\""));
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                let (Js::Num(t, n), Js::Num(lt, _)) = (v, x) else { return Ok(()) };
                let (ok, what) = match k {
                    "minimum" => (*n >= limit, "at least"),
                    "maximum" => (*n <= limit, "at most"),
                    "exclusiveMinimum" => (*n > limit, "greater than"),
                    "exclusiveMaximum" => (*n < limit, "less than"),
                    _ => {
                        let exact = t.parse::<Decimal>().ok().zip(lt.parse::<Decimal>().ok()).and_then(|(a, b)| a.checked_rem(b));
                        (exact.map_or_else(|| n % limit == 0.0, |r| r.is_zero()), "a multiple of")
                    }
                };
                if !ok {
                    fail(o, format!("{t} should be {what} {lt}"));
                }
            }
            "pattern" => {
                if let (Js::Str(t), Some(p)) = (v, x.str()) {
                    if !matches(p, t) {
                        fail(o, "The string value is not a match for the indicated regular expression".into());
                    }
                }
            }
            "uniqueItems" => {
                if let (Js::Arr(a), Js::Bool(true)) = (v, x) {
                    let mut pairs = vec![];
                    for i in 0..a.len() {
                        for j in i + 1..a.len() {
                            if a[i].same(&a[j]) {
                                pairs.push(format!("({i}, {j})"));
                            }
                        }
                    }
                    if !pairs.is_empty() {
                        fail(o, format!("Found duplicates at the following index pairs: \"{}\"", pairs.join(", ")));
                    }
                }
            }
            "required" => {
                if let Js::Obj(_) = v {
                    let missing: Vec<Js> = x.items().iter().filter(|n| n.str().is_some_and(|n| v.get(n).is_none())).cloned().collect();
                    if !missing.is_empty() {
                        let mut t = String::new();
                        Js::Arr(missing).text(&mut t);
                        fail(o, format!("Required properties {t} are not present"));
                    }
                }
            }
            "dependentRequired" => {
                if let (Js::Obj(_), Js::Obj(d)) = (v, x) {
                    let mut out = vec![];
                    for (n, need) in d.iter().filter(|e| v.get(&e.0).is_some()) {
                        let miss: Vec<Js> = need.items().iter().filter(|n| n.str().is_some_and(|n| v.get(n).is_none())).cloned().collect();
                        if !miss.is_empty() {
                            out.push((n.clone(), Js::Arr(miss)));
                        }
                    }
                    if !out.is_empty() {
                        let mut t = String::new();
                        Js::Obj(out).text(&mut t);
                        fail(o, format!("Some required property dependencies are missing: {t}"));
                    }
                }
            }
            "dependentSchemas" => {
                if let Js::Obj(d) = x {
                    for (n, sub) in d {
                        if v.get(n).is_some() {
                            self.must(sub, v, at, o)?;
                        }
                    }
                }
            }
            "properties" => {
                if let Js::Obj(d) = x {
                    for (n, sub) in d {
                        if let Some(c) = v.get(n) {
                            o.props.push(n.clone());
                            let mut r = Outcome { ok: true, ..Default::default() };
                            self.must(sub, c, &child(n), &mut r)?;
                            o.ok &= r.ok;
                            o.nested.extend(r.nested);
                        }
                    }
                }
            }
            "patternProperties" => {
                if let (Js::Obj(d), Js::Obj(m)) = (x, v) {
                    for (p, sub) in d {
                        for (n, c) in m.iter().filter(|e| matches(p, &e.0)) {
                            o.props.push(n.clone());
                            let mut r = Outcome { ok: true, ..Default::default() };
                            self.must(sub, c, &child(n), &mut r)?;
                            o.ok &= r.ok;
                            o.nested.extend(r.nested);
                        }
                    }
                }
            }
            "additionalProperties" | "unevaluatedProperties" => {
                if let Js::Obj(m) = v {
                    // Only the neighbours in the same schema count for the first.
                    let near = |n: &str| s.get("properties").is_some_and(|p| p.get(n).is_some()) || matches!(s.get("patternProperties"), Some(Js::Obj(d)) if d.iter().any(|e| matches(&e.0, n)));
                    for (n, c) in m {
                        if if k == "additionalProperties" { near(n) } else { o.props.contains(n) } {
                            continue;
                        }
                        let mut r = Outcome { ok: true, ..Default::default() };
                        self.must(x, c, &child(n), &mut r)?;
                        o.ok &= r.ok;
                        o.nested.extend(r.nested);
                        o.props.push(n.clone());
                    }
                }
            }
            "propertyNames" => {
                if let Js::Obj(m) = v {
                    for (n, _) in m {
                        let mut r = Outcome { ok: true, ..Default::default() };
                        self.must(x, &Js::Str(n.clone()), &child(n), &mut r)?;
                        o.ok &= r.ok;
                        o.nested.extend(r.nested);
                    }
                }
            }
            "prefixItems" | "items" | "additionalItems" | "unevaluatedItems" => {
                let Js::Arr(a) = v else { return Ok(()) };
                let pairs: Vec<(usize, &'a Js)> = match (k, x) {
                    ("prefixItems", Js::Arr(l)) | ("items", Js::Arr(l)) => l.iter().enumerate().take(a.len()).collect(),
                    ("items", _) => (s.get("prefixItems").map_or(0, |p| p.items().len())..a.len()).map(|i| (i, x)).collect(),
                    ("additionalItems", _) => match s.get("items") {
                        Some(Js::Arr(l)) => (l.len()..a.len()).map(|i| (i, x)).collect(),
                        _ => return Ok(()),
                    },
                    _ => (o.items..a.len()).map(|i| (i, x)).collect(),
                };
                for (i, sub) in pairs {
                    let mut r = Outcome { ok: true, ..Default::default() };
                    self.must(sub, &a[i], &format!("{at}/{i}"), &mut r)?;
                    o.ok &= r.ok;
                    o.nested.extend(r.nested);
                    o.items = o.items.max(i + 1);
                }
            }
            "contains" => {
                let Js::Arr(a) = v else { return Ok(()) };
                let bound = |n: &str| s.get(n).and_then(|x| x.num());
                let (min, max) = (bound("minContains").unwrap_or(1.0), bound("maxContains"));
                let mut hits = 0;
                let mut nested = vec![];
                for (i, c) in a.iter().enumerate() {
                    let r = self.run(x, c, &format!("{at}/{i}"))?;
                    if r.ok {
                        hits += 1;
                    } else {
                        nested.extend(r.errors);
                        nested.extend(r.nested);
                    }
                }
                let low = (hits as f64) < min;
                if low || max.is_some_and(|m| hits as f64 > m) {
                    fail(o, format!("Value should contain at {} {} matching items", if low { "least" } else { "most" }, if low { min } else { max.unwrap() }));
                    o.nested.extend(nested);
                }
            }
            "allOf" => {
                for sub in x.items() {
                    self.must(sub, v, at, o)?;
                }
            }
            "anyOf" | "oneOf" => {
                let mut hits = 0;
                let mut nested = vec![];
                for sub in x.items() {
                    let r = self.run(sub, v, at)?;
                    if r.ok {
                        hits += 1;
                        self.merge(&r, o);
                    } else {
                        nested.extend(r.errors);
                        nested.extend(r.nested);
                    }
                }
                if k == "oneOf" && hits != 1 {
                    fail(o, format!("Expected 1 matching subschema but found {hits}"));
                    o.nested.extend(nested);
                } else if hits == 0 {
                    o.ok = false;
                    o.nested.extend(nested);
                }
            }
            "not" => o.ok &= !self.run(x, v, at)?.ok,
            "if" => {
                let r = self.run(x, v, at)?;
                if r.ok {
                    self.merge(&r, o);
                }
                if let Some(n) = s.get(if r.ok { "then" } else { "else" }) {
                    self.must(n, v, at, o)?;
                }
            }
            "$ref" | "$dynamicRef" => {
                if let Some(r) = x.str() {
                    let t = self.resolve(r)?;
                    self.must(t, v, at, o)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Percent signs in a reference.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = if b[i] == b'%' { s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) } else { None };
        o.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&o).into_owned()
}

fn matches(p: &str, t: &str) -> bool {
    text::regex(p, 0).is_ok_and(|r| r.is_match(t).unwrap_or(false))
}

fn bad_schema(cx: &mut Cx, target: Value) -> R<()> {
    cx.err("System.Exception", "Cannot parse the JSON schema.", "InvalidJsonSchema", "InvalidData", target)
}

#[derive(Default)]
pub struct TestJson(Option<Js>);

impl rsh_core::pipeline::Cmdlet for TestJson {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        let (t, target) = if let Some(s) = cx.str("Schema") {
            (s.to_string(), Value::Str(s))
        } else if let Some(f) = cx.str("SchemaFile") {
            let p = cx.sh.resolve_fs_path(&f);
            match std::fs::read(&p) {
                Ok(b) => (rsh_core::encoding::decode_auto(&b), Value::Str(f)),
                Err(_) => return rsh_core::error::throw("System.Exception", format!("Can not open JSON schema file: {p}"), "JsonSchemaFileOpenFailure", "OpenError", Value::str(&p)),
            }
        } else {
            return Ok(());
        };
        match strict(&t, false, false).filter(valid_schema) {
            Some(s) => self.0 = Some(s),
            None => bad_schema(cx, target)?,
        }
        Ok(())
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let opts: Vec<String> = cx.args.strs("Options").iter().map(|s| s.to_ascii_lowercase()).collect();
        let has = |n: &str| opts.iter().any(|o| o == n);
        let (t, target) = if cx.args.has("Path") || cx.args.has("LiteralPath") {
            let (p, literal) = cx.paths();
            let p: Rc<str> = p.first().cloned().unwrap_or_default();
            let full = if literal { cx.sh.resolve_fs_path(&p) } else { cx.sh.expand_files(&[p.clone()], false).ok().and_then(|mut v| v.pop()).unwrap_or_else(|| cx.sh.resolve_fs_path(&p)) };
            match std::fs::read(&full) {
                Ok(b) => (rsh_core::encoding::decode_auto(&b), Value::Null),
                Err(_) => return rsh_core::error::throw("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{p}' because it does not exist."), "PathNotFound", "ObjectNotFound", Value::Str(p)),
            }
        } else {
            let v = if cx.piped { cx.input.clone() } else { cx.args.val("Json") };
            let t = cx.sh.to_str(&v)?;
            if t.is_empty() {
                return cx.err("System.Management.Automation.ParameterBindingValidationException", "Cannot bind argument to parameter 'Json' because it is an empty string.", "ParameterArgumentValidationErrorEmptyStringNotAllowed", "InvalidData", v);
            }
            (t.to_string(), Value::Str(t))
        };
        let Some(doc) = strict(&t, has("ignorecomments"), has("allowtrailingcommas")) else {
            cx.err("System.Exception", "Cannot parse the JSON.", "InvalidJson", "InvalidData", target)?;
            return cx.write(Value::Bool(false));
        };
        let Some(s) = self.0.take() else { return cx.write(Value::Bool(true)) };
        let r = Check { root: &s, depth: 0 }.run(&s, &doc, "");
        self.0 = Some(s);
        match r {
            Ok(r) => {
                if !r.ok {
                    for (m, at) in r.errors.into_iter().chain(r.nested) {
                        cx.err("System.Exception", format!("The JSON is not valid with the schema: {m} at '{at}'"), "InvalidJsonAgainstSchemaDetailed", "InvalidData", Value::Null)?;
                    }
                }
                cx.write(Value::Bool(r.ok))
            }
            Err(Unresolved) => {
                cx.err("System.Exception", "The JSON schema contains a reference that could not be resolved. External schema references are not supported by default, use the 'FetchExternalReference' parameter to enable it.", "UnresolvedJsonSchemaRef", "InvalidData", Value::Null)?;
                cx.write(Value::Bool(false))
            }
        }
    }
}
