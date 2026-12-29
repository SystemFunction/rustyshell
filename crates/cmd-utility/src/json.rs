//! JSON: a tolerant reader that builds objects directly, and the writer.

use crate::add;
use rsh_core::datetime::{DateTime, Kind};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::num::{fmt_double, fmt_guid, fmt_single};
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::value::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::rc::Rc;

// ---- writing ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum Escape {
    Default,
    NonAscii,
    Html,
}

pub struct Writer {
    pub o: String,
    compress: bool,
    enums: bool,
    esc: Escape,
    max: i64,
    level: usize,
    /// Something was cut off at the depth limit.
    cut: bool,
}

/// Appends a quoted string.
pub fn quote(s: &str, esc: Escape, o: &mut String) {
    o.push('"');
    let mut from = 0;
    for (i, c) in s.char_indices() {
        let short = match c {
            '"' if esc != Escape::Html => "\\\"",
            '\\' => "\\\\",
            '\n' => "\\n",
            '\r' => "\\r",
            '\t' => "\\t",
            '\u{8}' => "\\b",
            '\u{c}' => "\\f",
            c if c < ' ' || matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}') || esc == Escape::NonAscii && c > '\u{7f}' || esc == Escape::Html && matches!(c, '<' | '>' | '&' | '\'' | '"') => "",
            _ => continue,
        };
        o.push_str(&s[from..i]);
        if short.is_empty() {
            let mut b = [0u16; 2];
            for u in c.encode_utf16(&mut b) {
                o.push_str(&format!("\\u{u:04x}"));
            }
        } else {
            o.push_str(short);
        }
        from = i + c.len_utf8();
    }
    o.push_str(&s[from..]);
    o.push('"');
}

fn float(t: String, d: f64) -> String {
    if !d.is_finite() {
        return if d.is_nan() { "\"NaN\"" } else if d > 0.0 { "\"Infinity\"" } else { "\"-Infinity\"" }.into();
    }
    if t.contains(['.', 'E', 'e']) { t } else { t + ".0" }
}

impl Writer {
    pub fn new(depth: i64, compress: bool, enums: bool, esc: Escape) -> Self {
        Writer { o: String::new(), compress, enums, esc, max: depth, level: 0, cut: false }
    }
    fn line(&mut self) {
        if !self.compress {
            self.o.push_str("\r\n");
            for _ in 0..self.level {
                self.o.push_str("  ");
            }
        }
    }
    fn key(&mut self, k: &str, first: &mut bool) {
        if !std::mem::take(first) {
            self.o.push(',');
        } else {
            self.o.push('{');
            self.level += 1;
        }
        self.line();
        quote(k, self.esc, &mut self.o);
        self.o.push_str(if self.compress { ":" } else { ": " });
    }
    fn close(&mut self, empty: bool, tag: &str) {
        if empty {
            self.o.push_str(tag);
        } else {
            self.level -= 1;
            self.line();
            self.o.push_str(&tag[1..]);
        }
    }
    fn string(&mut self, s: &str) {
        quote(s, self.esc, &mut self.o);
    }

    /// Writes scalars; false for anything with inner structure.
    fn scalar(&mut self, v: &Value) -> bool {
        match v {
            Value::Null | Value::Empty => self.o.push_str("null"),
            Value::Str(s) => self.string(s),
            Value::Char(c) => self.string(&c.to_string()),
            Value::Bool(b) => self.o.push_str(if *b { "true" } else { "false" }),
            Value::Int(i) => self.o.push_str(&i.to_string()),
            Value::Long(i) => self.o.push_str(&i.to_string()),
            Value::Double(d) => self.o.push_str(&float(fmt_double(*d), *d)),
            Value::Single(d) => self.o.push_str(&float(fmt_single(*d), *d as f64)),
            Value::Decimal(d) => self.o.push_str(&float(d.to_string(), 0.0)),
            Value::Byte(_) | Value::SByte(_) | Value::Short(_) | Value::UShort(_) | Value::UInt(_) | Value::ULong(_) | Value::Big(_) => self.o.push_str(&v.to_string_lossy()),
            Value::Date(_) => {
                let t = crate::xmlwrite::xml_value(v);
                self.string(&t);
            }
            Value::Guid(g) => self.string(&fmt_guid(g)),
            Value::Enum(_, i) => {
                if self.enums {
                    self.string(&v.to_str());
                } else {
                    self.o.push_str(&i.to_string());
                }
            }
            Value::Native(n) => match &*n.0.obj.type_name() {
                "System.Uri" => self.string(&n.0.obj.to_str()),
                "System.DateTimeOffset" => {
                    let d = v.as_native::<rsh_core::dotnet::DateOffset>().map_or((0, 0), |d| (d.ticks, d.offset / 600_000_000));
                    let clock = rsh_core::datetime::format(&DateTime::new(d.0, Kind::Unspecified), "yyyy-MM-ddTHH:mm:ss.FFFFFFF", &rsh_core::culture::invariant());
                    self.string(&format!("{clock}{}{:02}:{:02}", if d.1 < 0 { '-' } else { '+' }, d.1.abs() / 60, d.1.abs() % 60));
                }
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    pub fn value(&mut self, sh: &mut Shell, v: &Value, depth: i64) -> R<()> {
        if self.scalar(v) {
            return Ok(());
        }
        // Values with attached members.
        if let Value::Obj(o) = v {
            let b = o.base.borrow().clone();
            if !b.is_null() && o.class.is_none() {
                return self.wrapped(sh, v, o, &b, depth);
            }
        }
        if depth > self.max {
            self.cut = true;
            let t = sh.to_text(v)?;
            self.string(&t);
            return Ok(());
        }
        match v {
            Value::Hash(h) => {
                let mut first = true;
                self.entries(sh, v, h, depth, &mut first)?;
                self.close(first, "{}");
                return Ok(());
            }
            Value::Array(a) => {
                let items = a.items.borrow().clone();
                return self.items(sh, &items, depth);
            }
            Value::Obj(o) if o.class.is_none() => {
                // Plain notes need no lookup through the interpreter.
                let mut m = o.members.borrow().0.clone();
                if o.types.borrow().first().is_some_and(|t| &**t == "System.Collections.DictionaryEntry") {
                    m.sort_by_key(|m| &*m.0 == "Name");
                }
                let mut first = true;
                for (k, m) in m {
                    let x = match m {
                        Member::Note(x) | Member::Prop(x) => {
                            if &*k == "ToString" {
                                continue;
                            }
                            x
                        }
                        Member::Script { .. } | Member::Alias(_) => self.fetch(sh, v, &k)?,
                        _ => continue,
                    };
                    self.key(&k, &mut first);
                    self.value(sh, &x, depth + 1)?;
                }
                self.close(first, "{}");
                return Ok(());
            }
            Value::Native(_) => {
                if let Some(items) = v.enumerate() {
                    return self.items(sh, &items, depth);
                }
            }
            _ => {}
        }
        let mut first = true;
        for n in declared_first(v, sh.prop_names(v)?) {
            let x = self.fetch(sh, v, &n)?;
            self.key(&n, &mut first);
            self.value(sh, &x, depth + 1)?;
        }
        self.close(first, "{}");
        Ok(())
    }

    /// A property; failing getters count as null.
    fn fetch(&mut self, sh: &mut Shell, v: &Value, n: &str) -> R<Value> {
        match sh.try_member(v, n) {
            Ok(x) => Ok(x.unwrap_or(Value::Null)),
            Err(Flow::Throw(_)) => Ok(Value::Null),
            Err(e) => Err(e),
        }
    }

    fn entries(&mut self, sh: &mut Shell, v: &Value, h: &PsHash, depth: i64, first: &mut bool) -> R<()> {
        for (k, x) in h.entries() {
            let Value::Str(k) = k.unwrap_base() else {
                return throw(
                    "System.InvalidOperationException",
                    format!("The type '{}' is not supported for serialization or deserialization of a dictionary. Keys must be strings.", v.type_name()),
                    "NonStringKeyInDictionary",
                    "InvalidOperation",
                    Value::Null,
                );
            };
            self.key(&k, first);
            self.value(sh, &x, depth + 1)?;
        }
        Ok(())
    }

    fn items(&mut self, sh: &mut Shell, items: &[Value], depth: i64) -> R<()> {
        for (i, x) in items.iter().enumerate() {
            if i == 0 {
                self.o.push('[');
                self.level += 1;
            } else {
                self.o.push(',');
            }
            self.line();
            self.value(sh, x, depth + 1)?;
        }
        self.close(items.is_empty(), "[]");
        Ok(())
    }

    fn wrapped(&mut self, sh: &mut Shell, v: &Value, o: &PsObject, b: &Value, depth: i64) -> R<()> {
        let extra: Vec<Rc<str>> = o.members.borrow().0.iter().filter(|m| !matches!(m.1, Member::Method(_) | Member::PropertySet(_)) && &*m.0 != "ToString").map(|m| m.0.clone()).collect();
        if extra.is_empty() || matches!(b, Value::Str(_) | Value::Date(_)) {
            return self.value(sh, b, depth);
        }
        let mut first = true;
        let mut seen: Vec<Rc<str>> = Vec::new();
        match b {
            Value::Hash(h) if depth <= self.max => {
                self.entries(sh, b, h, depth, &mut first)?;
                seen = h.keys().iter().map(|k| k.to_str()).collect();
            }
            _ => {
                self.key("value", &mut first);
                self.value(sh, b, depth)?;
            }
        }
        for n in extra {
            if seen.contains(&n) {
                continue;
            }
            let x = self.fetch(sh, v, &n)?;
            self.key(&n, &mut first);
            self.value(sh, &x, depth + 1)?;
        }
        self.close(first, "{}");
        Ok(())
    }
}

/// Properties of the .NET type come before attached ones.
fn declared_first(v: &Value, mut names: Vec<Rc<str>>) -> Vec<Rc<str>> {
    let last: &dyn Fn(&str) -> u8 = match &*v.type_name() {
        "System.Collections.DictionaryEntry" => &|n| (n == "Name") as u8,
        "System.IO.FileInfo" | "System.IO.DirectoryInfo" => &|n| match n {
            "Name" => 0,
            "Length" | "DirectoryName" | "Directory" | "IsReadOnly" | "Parent" | "Root" => 1,
            "Exists" => 2,
            "Mode" | "ModeWithoutHardLink" | "VersionInfo" | "BaseName" | "ResolvedTarget" | "Target" | "LinkType" => 5,
            n if n.starts_with("PS") => 4,
            _ => 3,
        },
        _ => return names,
    };
    names.sort_by_key(|n| last(n));
    names
}

fn to_json(cx: &mut Cx, mut items: Vec<Value>) -> R<()> {
    if items.is_empty() {
        return Ok(());
    }
    let depth = cx.int("Depth").unwrap_or(2);
    let esc = match cx.str("EscapeHandling").as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("escapenonascii") => Escape::NonAscii,
        Some("escapehtml") => Escape::Html,
        _ => Escape::Default,
    };
    let mut w = Writer::new(depth, cx.switch("Compress"), cx.switch("EnumsAsStrings"), esc);
    let v = if items.len() > 1 || cx.switch("AsArray") { Value::array(items) } else { items.pop().unwrap() };
    w.value(cx.sh, &v, 0)?;
    if w.cut {
        cx.sh.warn(&format!("Resulting JSON is truncated as serialization has exceeded the set depth of {depth}."))?;
    }
    cx.write(Value::string(w.o))
}

// ---- reading ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub enum Dates {
    Default,
    Local,
    Utc,
    Offset,
    Text,
}

enum Step {
    Key(Rc<str>),
    Index(usize),
}

pub struct Reader<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    path: Vec<Step>,
    hash: bool,
    dates: Dates,
    max: usize,
    depth: usize,
    /// Repeated property names share one string.
    names: FxHashMap<&'a str, Rc<str>>,
}

pub enum Fail {
    /// Not JSON.
    Syntax(String),
    /// Valid, but not representable: message and error id.
    Object(String, &'static str),
}
type J<T> = Result<T, Fail>;

impl<'a> Reader<'a> {
    pub fn new(s: &'a str, hash: bool, dates: Dates, max: usize) -> Self {
        Reader { s, b: s.as_bytes(), i: 0, path: vec![], hash, dates, max, depth: 0, names: Default::default() }
    }
    fn fail<T>(&self, m: impl AsRef<str>) -> J<T> {
        self.fail_at(m, self.i)
    }
    fn fail_at<T>(&self, m: impl AsRef<str>, at: usize) -> J<T> {
        let mut p = String::new();
        for s in &self.path {
            match s {
                Step::Key(k) if k.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '$')) => {
                    if !p.is_empty() {
                        p.push('.');
                    }
                    p.push_str(k);
                }
                Step::Key(k) => p.push_str(&format!("['{}']", k.replace('\'', "\\'"))),
                Step::Index(i) => p.push_str(&format!("[{i}]")),
            }
        }
        let head = &self.s[..at.min(self.s.len())];
        let (line, col) = if at == 0 { (0, 0) } else { (head.matches('\n').count() + 1, head.rsplit('\n').next().unwrap_or("").chars().count()) };
        Err(Fail::Syntax(format!("{} Path '{p}', line {line}, position {col}.", m.as_ref())))
    }
    fn char(&self) -> char {
        self.s[self.i..].chars().next().unwrap_or('\0')
    }
    /// Skips white space and comments.
    fn ws(&mut self) -> J<()> {
        while let Some(c) = self.b.get(self.i) {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => self.i += 1,
                b'/' => match self.b.get(self.i + 1) {
                    Some(b'/') => self.i = self.s[self.i..].find('\n').map_or(self.b.len(), |n| self.i + n),
                    Some(b'*') => match self.s[self.i + 2..].find("*/") {
                        Some(n) => self.i += n + 4,
                        None => {
                            self.i = self.b.len();
                            return self.fail("Unexpected end while parsing comment.");
                        }
                    },
                    Some(_) => {
                        self.i += 1;
                        let c = self.char();
                        return self.fail(format!("Error parsing comment. Expected: *, got {c}."));
                    }
                    None => {
                        self.i += 1;
                        return self.fail("Unexpected end while parsing comment.");
                    }
                },
                c if *c >= 0x80 && self.char().is_whitespace() => self.i += self.char().len_utf8(),
                _ => break,
            }
        }
        Ok(())
    }

    /// The only value of a document.
    pub fn document(&mut self) -> J<Option<Value>> {
        if self.s.starts_with('\u{feff}') {
            self.i = 3;
        }
        self.ws()?;
        if self.i >= self.b.len() {
            return Ok(None);
        }
        let v = self.value()?;
        self.ws()?;
        if self.i < self.b.len() {
            let c = self.char();
            return self.fail(format!("Additional text encountered after finished reading JSON content: {c}."));
        }
        Ok(Some(v))
    }

    fn word(&mut self, w: &str, what: &str) -> J<()> {
        let mut n = 0;
        for (a, b) in w.bytes().zip(&self.b[self.i..]) {
            if a != *b {
                self.i += n;
                return self.fail(format!("Error parsing {what}."));
            }
            n += 1;
        }
        self.i += n;
        if n < w.len() {
            return self.fail("Unexpected end when reading JSON.");
        }
        if self.b.get(self.i).is_some_and(|c| c.is_ascii_alphanumeric()) {
            return self.fail(format!("Error parsing {what}."));
        }
        Ok(())
    }

    fn enter(&mut self) -> J<()> {
        self.i += 1;
        self.depth += 1;
        if self.depth > self.max {
            return self.fail(format!("The reader's MaxDepth of {} has been exceeded.", self.max));
        }
        Ok(())
    }

    fn value(&mut self) -> J<Value> {
        match self.b[self.i] {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' | b'\'' => {
                let s = self.string()?;
                Ok(self.text(s))
            }
            b't' => self.word("true", "boolean value").map(|_| Value::Bool(true)),
            b'f' => self.word("false", "boolean value").map(|_| Value::Bool(false)),
            b'n' => self.word("null", "null value").map(|_| Value::Null),
            b'u' => self.word("undefined", "undefined value").map(|_| Value::Null),
            b'N' => self.word("NaN", "NaN value").map(|_| Value::Double(f64::NAN)),
            b'I' => self.word("Infinity", "Infinity value").map(|_| Value::Double(f64::INFINITY)),
            b'0'..=b'9' | b'-' | b'.' => self.number(),
            _ => {
                let c = self.char();
                self.fail(format!("Unexpected character encountered while parsing value: {c}."))
            }
        }
    }

    fn number(&mut self) -> J<Value> {
        let st = self.i;
        if self.s[st..].starts_with("-Infinity") {
            self.i += 9;
            return Ok(Value::Double(f64::NEG_INFINITY));
        }
        while self.b.get(self.i).is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'+' | b'.')) {
            self.i += 1;
        }
        let t = &self.s[st..self.i];
        let digits = t.strip_prefix('-').unwrap_or(t);
        let v = if let Some(h) = digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
            i64::from_str_radix(h, 16).ok().map(Value::Long)
        } else if digits.len() > 1 && digits.starts_with('0') && digits.bytes().all(|c| c.is_ascii_digit()) {
            i64::from_str_radix(digits, 8).ok().map(Value::Long)
        } else if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) {
            match t.parse::<i64>() {
                Ok(i) => Some(Value::Long(i)),
                Err(_) => t.parse::<num_bigint::BigInt>().ok().map(|b| Value::Big(Rc::new(b))),
            }
        } else if digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') && digits.bytes().any(|c| c.is_ascii_digit()) {
            t.parse::<f64>().ok().map(Value::Double)
        } else {
            None
        };
        match v {
            Some(v) => Ok(v),
            None => self.fail(format!("Input string '{t}' is not a valid number.")),
        }
    }

    /// A quoted string; borrowed as long as it has no escapes.
    fn string(&mut self) -> J<std::borrow::Cow<'a, str>> {
        let q = self.b[self.i];
        self.i += 1;
        let st = self.i;
        while let Some(c) = self.b.get(self.i) {
            if *c == q {
                self.i += 1;
                return Ok(self.s[st..self.i - 1].into());
            }
            if *c == b'\\' {
                break;
            }
            self.i += 1;
        }
        let mut o = self.s[st..self.i].to_string();
        // Half of a surrogate pair waiting for the other.
        let mut high: Option<u16> = None;
        loop {
            let Some(c) = self.b.get(self.i) else {
                return self.fail(format!("Unterminated string. Expected delimiter: {}.", q as char));
            };
            if *c == b'\\' {
                self.i += 1;
                let Some(e) = self.b.get(self.i) else {
                    return self.fail(format!("Unterminated string. Expected delimiter: {}.", q as char));
                };
                let e = *e;
                self.i += 1;
                if e == b'u' {
                    let u = match self.b.get(self.i..self.i + 4).and_then(|h| std::str::from_utf8(h).ok()).filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit())) {
                        Some(h) => u16::from_str_radix(h, 16).unwrap(),
                        None if self.i + 4 > self.b.len() => {
                            self.i = self.b.len();
                            return self.fail("Unexpected end while parsing Unicode escape sequence.");
                        }
                        None => {
                            let t: String = self.s[self.i..].chars().take(4).collect();
                            return self.fail(format!("Invalid Unicode escape sequence: \\u{t}."));
                        }
                    };
                    self.i += 4;
                    if let Some(h) = high.take() {
                        if (0xdc00..0xe000).contains(&u) {
                            o.push(char::from_u32(0x10000 + ((h as u32 - 0xd800) << 10) + (u as u32 - 0xdc00)).unwrap());
                            continue;
                        }
                        o.push('\u{fffd}');
                    }
                    if (0xd800..0xdc00).contains(&u) {
                        high = Some(u);
                    } else {
                        o.push(char::from_u32(u as u32).unwrap_or('\u{fffd}'));
                    }
                    continue;
                }
                if high.take().is_some() {
                    o.push('\u{fffd}');
                }
                o.push(match e {
                    b'b' => '\u{8}',
                    b't' => '\t',
                    b'n' => '\n',
                    b'f' => '\u{c}',
                    b'r' => '\r',
                    b'"' | b'\'' | b'\\' | b'/' => e as char,
                    _ => {
                        self.i -= 1;
                        let c = self.char();
                        self.i += c.len_utf8();
                        return self.fail(format!("Bad JSON escape sequence: \\{c}."));
                    }
                });
                continue;
            }
            if high.take().is_some() {
                o.push('\u{fffd}');
            }
            if *c == q {
                self.i += 1;
                return Ok(o.into());
            }
            let c = self.char();
            o.push(c);
            self.i += c.len_utf8();
        }
    }

    /// Strings that look like dates become dates.
    fn text(&self, s: std::borrow::Cow<str>) -> Value {
        if self.dates != Dates::Text {
            if let Some(v) = date(&s, self.dates) {
                return v;
            }
        }
        Value::str(s)
    }

    fn name(&mut self) -> J<Rc<str>> {
        let s = match self.b[self.i] {
            b'"' | b'\'' => self.string()?,
            _ => {
                let st = self.i;
                while self.i < self.b.len() && (self.char().is_alphanumeric() || matches!(self.b[self.i], b'_' | b'$')) {
                    self.i += self.char().len_utf8();
                }
                if st == self.i {
                    let c = self.char();
                    return self.fail(format!("Invalid property identifier character: {c}."));
                }
                self.s[st..self.i].into()
            }
        };
        Ok(match s {
            std::borrow::Cow::Borrowed(s) => self.names.entry(s).or_insert_with(|| s.into()).clone(),
            std::borrow::Cow::Owned(s) => s.into(),
        })
    }

    fn object(&mut self) -> J<Value> {
        self.enter()?;
        let hash = self.hash.then(|| PsHash { ci: false, ..PsHash::new(HashKind::OrderedTable) });
        let bag = PsObject::custom();
        let mut lower: FxHashSet<String> = Default::default();
        let base = self.path.len();
        loop {
            self.ws()?;
            match self.b.get(self.i) {
                None => return self.fail("Unexpected end when deserializing object."),
                Some(b'}') => break,
                _ => {}
            }
            self.path.truncate(base);
            let k = self.name()?;
            self.ws()?;
            match self.b.get(self.i) {
                Some(b':') => self.i += 1,
                None => return self.fail("Unexpected end when deserializing object."),
                Some(_) => {
                    let c = self.char();
                    return self.fail(format!("Invalid character after parsing property name. Expected ':' but got: {c}."));
                }
            }
            self.path.push(Step::Key(k.clone()));
            self.ws()?;
            if self.i >= self.b.len() {
                return self.fail("Unexpected end when deserializing object.");
            }
            let v = if self.b[self.i] == b',' { Value::Null } else { self.value()? };
            self.path.truncate(base + 1);
            if let Some(h) = &hash {
                h.set(Value::Str(k), v);
            } else {
                if k.is_empty() {
                    return Err(Fail::Object("The provided JSON includes a property whose name is an empty string, this is only supported using the -AsHashTable switch.".into(), "EmptyKeyInJsonString"));
                }
                let mut m = bag.members.borrow_mut();
                // Large objects look names up in a set.
                let n = m.0.len();
                if n == 16 {
                    lower.extend(m.0.iter().map(|x| x.0.to_lowercase()));
                }
                let known = if n < 16 { m.0.iter().position(|x| eq_ci(&x.0, &k)) } else if lower.insert(k.to_lowercase()) { None } else { m.0.iter().position(|x| eq_ci(&x.0, &k)) };
                match known {
                    None => m.0.push((k, Member::Note(v))),
                    Some(i) if m.0[i].0 == k => m.0[i].1 = Member::Note(v),
                    Some(i) => {
                        let msg = format!("Cannot convert the JSON string because it contains keys with different casing. Please use the -AsHashTable switch instead. The key that was attempted to be added to the existing key '{}' was '{k}'.", m.0[i].0);
                        return Err(Fail::Object(msg, "KeysWithDifferentCasingInJsonString"));
                    }
                }
            }
            self.ws()?;
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => break,
                None => return self.fail("Unexpected end when deserializing object."),
                Some(_) => {
                    let c = self.char();
                    return self.fail(format!("After parsing a value an unexpected character was encountered: {c}."));
                }
            }
        }
        self.i += 1;
        self.depth -= 1;
        self.path.truncate(base);
        Ok(match hash {
            Some(h) => Value::hash(h),
            None => Value::Obj(Rc::new(bag)),
        })
    }

    fn array(&mut self) -> J<Value> {
        self.enter()?;
        let mut o = Vec::new();
        let base = self.path.len();
        loop {
            self.ws()?;
            self.path.truncate(base);
            self.path.push(Step::Index(o.len()));
            match self.b.get(self.i) {
                // The end of the text also ends an array.
                None => break,
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                Some(b',') => {
                    o.push(Value::Null);
                    self.i += 1;
                    continue;
                }
                _ => {}
            }
            o.push(self.value()?);
            self.path.truncate(base + 1);
            self.ws()?;
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') | None => {}
                Some(_) => {
                    let c = self.char();
                    return self.fail(format!("After parsing a value an unexpected character was encountered: {c}."));
                }
            }
        }
        self.depth -= 1;
        self.path.truncate(base);
        Ok(Value::array(o))
    }
}

/// `2024-01-02T03:04:05[.fff][Z|+hh:mm]` and `/Date(ms)/`.
fn date(s: &str, how: Dates) -> Option<Value> {
    let b = s.as_bytes();
    let (local, zone) = if b.len() >= 9 && s.starts_with("/Date(") && s.ends_with(")/") {
        let ms = &s[6..s.len() - 2];
        let cut = ms[1.min(ms.len())..].find(['+', '-']).map_or(ms.len(), |i| i + 1);
        let t = ms[..cut].parse::<i64>().ok()?.checked_mul(10_000)?.checked_add(621_355_968_000_000_000)?;
        (t, Some(0))
    } else {
        if b.len() < 19 || b.len() > 40 || b[10] != b'T' || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
            return None;
        }
        let n = |r: std::ops::Range<usize>| s.get(r).filter(|t| t.bytes().all(|c| c.is_ascii_digit())).and_then(|t| t.parse::<i64>().ok());
        let mut t = DateTime::ymd_hms(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)?.ticks;
        let mut rest = &s[19..];
        if let Some(f) = rest.strip_prefix('.') {
            let e = f.bytes().position(|c| !c.is_ascii_digit()).unwrap_or(f.len());
            if e == 0 {
                return None;
            }
            t += format!("{:0<7}", &f[..e.min(7)]).parse::<i64>().ok()?;
            rest = &f[e..];
        }
        let zone = match rest {
            "" => None,
            "Z" => Some(0),
            z => {
                let sign = match z.as_bytes()[0] {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return None,
                };
                let d: String = z[1..].chars().filter(|c| *c != ':').collect();
                if !matches!(d.len(), 2 | 4) || !d.bytes().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                Some(sign * (d[..2].parse::<i64>().ok()? * 60 + d.get(2..).filter(|m| !m.is_empty()).map_or(Some(0), |m| m.parse().ok())?))
            }
        };
        (t, zone.map(|z| if rest == "Z" { i64::MIN } else { z }))
    };
    let min = |z: i64| z * 600_000_000;
    let is_z = zone == Some(i64::MIN) || s.starts_with('/');
    let zone = zone.map(|z| if z == i64::MIN { 0 } else { z });
    let plain = DateTime::new(local, Kind::Unspecified);
    let utc = zone.map(|z| DateTime::new(local - min(z), Kind::Utc));
    let d = match how {
        Dates::Offset => {
            let off = match zone {
                Some(z) => min(z),
                None => DateTime::new(local, Kind::Local).local_offset(),
            };
            return Some(Value::native(rsh_core::dotnet::DateOffset { ticks: local, offset: off }));
        }
        Dates::Local => match utc {
            Some(u) => u.to_local(),
            None => DateTime::new(local, Kind::Local),
        },
        Dates::Utc => match utc {
            Some(u) => u,
            None => DateTime::new(local, Kind::Utc),
        },
        _ => match utc {
            Some(u) if is_z => u,
            Some(u) => u.to_local(),
            None => plain,
        },
    };
    Some(Value::Date(d))
}

fn raise<T>(f: Fail) -> R<T> {
    match f {
        Fail::Syntax(m) => throw("System.ArgumentException", format!("Conversion from JSON failed with error: {m}"), "System.ArgumentException", "NotSpecified", Value::Null),
        Fail::Object(m, id) => throw("System.InvalidOperationException", m, id, "InvalidOperation", Value::Null),
    }
}

#[derive(Default)]
struct FromJson(Vec<Rc<str>>);
impl Cmdlet for FromJson {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
        let t = cx.sh.to_str(&v)?;
        self.0.push(t);
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let dates = match cx.str("DateKind").as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("local") => Dates::Local,
            Some("utc") => Dates::Utc,
            Some("offset") => Dates::Offset,
            Some("string") => Dates::Text,
            _ => Dates::Default,
        };
        let max = cx.int("Depth").map_or(1024, |d| d.max(0) as usize);
        let hash = cx.switch("AsHashtable");
        let read = |t: &str| Reader::new(t, hash, dates, max).document();
        let whole = cx.switch("NoEnumerate");
        let emit = |cx: &mut Cx, v: Option<Value>| match v {
            None => Ok(()),
            Some(Value::Array(a)) if !whole => {
                let items = a.items.borrow().clone();
                cx.write_all(items)
            }
            Some(v) => cx.write(v),
        };
        let input = std::mem::take(&mut self.0);
        match &input[..] {
            [] => Ok(()),
            [t] => {
                let v = read(t).or_else(raise)?;
                emit(cx, v)
            }
            [first, rest @ ..] => {
                // Either every string is a document, or all lines form one.
                match read(first) {
                    Ok(Some(v)) if !(first.trim_start().starts_with('[') && !first.trim_end().ends_with(']')) => {
                        emit(cx, Some(v))?;
                        for t in rest {
                            let v = read(t).or_else(raise)?;
                            emit(cx, v)?;
                        }
                        Ok(())
                    }
                    Err(f @ Fail::Object(..)) => raise(f),
                    _ => {
                        let v = read(&input.join("\n")).or_else(raise)?;
                        emit(cx, v)
                    }
                }
            }
        }
    }
}

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("convertto-json", CmdletEntry::All(to_json)),
        ("convertfrom-json", CmdletEntry::New(|| Box::<FromJson>::default())),
        ("test-json", CmdletEntry::New(|| Box::<crate::schema::TestJson>::default())),
    ]);
}
