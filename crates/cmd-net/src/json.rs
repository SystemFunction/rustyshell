//! Private JSON reader for web answers and package metadata.

use rsh_core::datetime::{DateTime, Kind};
use rsh_core::value::*;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub enum J {
    Null,
    Bool(bool),
    /// Kept as written.
    Num(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

pub fn parse(t: &str) -> Option<J> {
    let mut p = P { b: t.trim_start_matches('\u{feff}').as_bytes(), i: 0 };
    let v = p.value(0)?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

impl P<'_> {
    fn ws(&mut self) {
        while self.b.get(self.i).is_some_and(|c| c.is_ascii_whitespace()) {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        let ok = self.b.get(self.i) == Some(&c);
        self.i += ok as usize;
        ok
    }
    fn word(&mut self, w: &str, v: J) -> Option<J> {
        self.b[self.i..].starts_with(w.as_bytes()).then(|| {
            self.i += w.len();
            v
        })
    }
    fn value(&mut self, depth: usize) -> Option<J> {
        if depth > 1000 {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut o = vec![];
                if self.eat(b'}') {
                    return Some(J::Obj(o));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    let v = self.value(depth + 1)?;
                    o.push((k, v));
                    if self.eat(b'}') {
                        return Some(J::Obj(o));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = vec![];
                if self.eat(b']') {
                    return Some(J::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    if self.eat(b']') {
                        return Some(J::Arr(a));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'"' => self.string().map(J::Str),
            b't' => self.word("true", J::Bool(true)),
            b'f' => self.word("false", J::Bool(false)),
            b'n' => self.word("null", J::Null),
            c if c == b'-' || c.is_ascii_digit() => {
                let s = self.i;
                self.i += 1;
                while self.b.get(self.i).is_some_and(|c| c.is_ascii_digit() || b"+-.eE".contains(c)) {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.b[s..self.i]).ok()?;
                t.parse::<f64>().ok()?;
                Some(J::Num(t.into()))
            }
            _ => None,
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut o = Vec::new();
        let mut hi = 0u32;
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(o).ok(),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    let ch = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let n = u32::from_str_radix(std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?, 16).ok()?;
                            self.i += 4;
                            if (0xD800..0xDC00).contains(&n) {
                                hi = n;
                                continue;
                            }
                            let n = if (0xDC00..0xE000).contains(&n) && hi != 0 { 0x10000 + ((hi - 0xD800) << 10) + (n - 0xDC00) } else { n };
                            hi = 0;
                            char::from_u32(n).unwrap_or('\u{fffd}')
                        }
                        c => c as char,
                    };
                    o.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                }
                c => o.push(c),
            }
        }
    }
}

/// ISO 8601 text becomes a date, as `ConvertFrom-Json` does.
pub fn date(s: &str) -> Option<DateTime> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let mut d = DateTime::ymd_hms(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)?;
    let mut r = s.get(19..)?;
    if let Some(f) = r.strip_prefix('.') {
        let e = f.find(|c: char| !c.is_ascii_digit()).unwrap_or(f.len());
        let digits: String = f[..e].chars().chain("0000000".chars()).take(7).collect();
        d.ticks += digits.parse::<i64>().ok()?;
        r = &f[e..];
    }
    match r {
        "" => d.kind = Kind::Unspecified,
        "Z" => d.kind = Kind::Utc,
        r => {
            let sign = match r.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (h, m) = r[1..].split_once(':')?;
            d.ticks -= sign * (h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?) * 600_000_000;
            d.kind = Kind::Utc;
            d = d.to_local();
        }
    }
    Some(d)
}

impl J {
    pub fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(o) => o.iter().find(|x| x.0.eq_ignore_ascii_case(k)).map(|x| &x.1),
            _ => None,
        }
    }
    pub fn text(&self) -> String {
        match self {
            J::Str(s) | J::Num(s) => s.clone(),
            J::Bool(b) => b.to_string(),
            _ => String::new(),
        }
    }
    pub fn to_value(&self) -> Value {
        match self {
            J::Null => Value::Null,
            J::Bool(b) => Value::Bool(*b),
            J::Num(t) => {
                if let Ok(i) = t.parse::<i64>() {
                    Value::Long(i)
                } else if !t.contains(['.', 'e', 'E']) {
                    rsh_core::types::parse_like(&Value::Big(Rc::new(0.into())), t).unwrap_or_else(|| Value::Double(t.parse().unwrap_or(0.0)))
                } else {
                    Value::Double(t.parse().unwrap_or(0.0))
                }
            }
            J::Str(s) => date(s).map_or_else(|| Value::str(s), Value::Date),
            J::Arr(a) => Value::array(a.iter().map(J::to_value).collect()),
            J::Obj(o) => {
                let p = PsObject::custom();
                for (k, v) in o {
                    p.set(k, v.to_value());
                }
                Value::Obj(Rc::new(p))
            }
        }
    }
    /// Indented text in the style of `System.Text.Json`.
    pub fn pretty(&self) -> String {
        let mut o = String::new();
        self.write(&mut o, 0);
        o
    }
    fn write(&self, o: &mut String, ind: usize) {
        let nl = |o: &mut String, n: usize| {
            o.push_str("\r\n");
            o.push_str(&"  ".repeat(n));
        };
        match self {
            J::Null => o.push_str("null"),
            J::Bool(b) => o.push_str(if *b { "true" } else { "false" }),
            J::Num(n) => o.push_str(n),
            J::Str(s) => quote(s, o),
            J::Arr(a) if a.is_empty() => o.push_str("[]"),
            J::Obj(a) if a.is_empty() => o.push_str("{}"),
            J::Arr(a) => {
                o.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        o.push(',');
                    }
                    nl(o, ind + 1);
                    x.write(o, ind + 1);
                }
                nl(o, ind);
                o.push(']');
            }
            J::Obj(a) => {
                o.push('{');
                for (i, (k, x)) in a.iter().enumerate() {
                    if i > 0 {
                        o.push(',');
                    }
                    nl(o, ind + 1);
                    quote(k, o);
                    o.push_str(": ");
                    x.write(o, ind + 1);
                }
                nl(o, ind);
                o.push('}');
            }
        }
    }
}

fn quote(s: &str, o: &mut String) {
    o.push('"');
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '"' | '<' | '>' | '&' | '\'' | '+' | '`' => o.push_str(&format!("\\u{:04X}", c as u32)),
            c if (c as u32) < 32 || (c as u32) > 126 => {
                let mut b = [0u16; 2];
                for u in c.encode_utf16(&mut b) {
                    o.push_str(&format!("\\u{u:04X}"));
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
}
