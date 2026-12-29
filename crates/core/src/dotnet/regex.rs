//! `System.Text.RegularExpressions`

use super::*;
use crate::members::net_err;
use crate::text::{self, utf16_offset};
use fancy_regex::{Captures, Regex};

pub struct RegexObj {
    pub pattern: Rc<str>,
    pub opts: u32,
}

/// A named or numbered group of a match.
#[derive(Clone)]
pub struct GroupObj {
    name: Rc<str>,
    /// UTF-16 offset and text; `None` when the group did not take part.
    hit: Option<(usize, Rc<str>)>,
}

pub struct MatchObj {
    groups: Vec<GroupObj>,
    /// Subject, pattern and end of the match for `NextMatch()`.
    next: Option<(Rc<str>, Rc<str>, u32, usize)>,
}

impl MatchObj {
    pub fn new(s: &str, c: &Captures, r: &Regex) -> Self {
        let mut g: Vec<GroupObj> = Vec::with_capacity(c.len());
        let mut named = Vec::new();
        for (i, n) in r.capture_names().enumerate() {
            let hit = c.get(i).map(|m| (utf16_offset(s, m.start()), Rc::from(m.as_str())));
            let e = GroupObj { name: n.map_or_else(|| i.to_string().into(), Rc::from), hit };
            // Named groups are numbered after unnamed ones.
            if n.is_some() { named.push(e) } else { g.push(e) }
        }
        g.extend(named);
        MatchObj { groups: g, next: None }
    }
    fn none() -> Self {
        MatchObj { groups: vec![GroupObj { name: "0".into(), hit: None }], next: None }
    }
}

fn group_get(g: &GroupObj, n: &str) -> Option<Value> {
    Some(match n.to_ascii_lowercase().as_str() {
        "success" => Value::Bool(g.hit.is_some()),
        "name" => Value::Str(g.name.clone()),
        "value" => Value::Str(g.hit.as_ref().map_or_else(|| "".into(), |h| h.1.clone())),
        "index" => Value::Int(g.hit.as_ref().map_or(0, |h| h.0 as i32)),
        "length" => Value::Int(g.hit.as_ref().map_or(0, |h| text::utf16_len(&h.1) as i32)),
        // The last capture of a group is the group itself; earlier ones are not kept.
        "captures" => Value::list(ArrKind::List, Ty::Object, g.hit.iter().map(|_| Value::native(g.clone())).collect()),
        _ => return None,
    })
}

impl NativeObj for GroupObj {
    fn type_name(&self) -> Rc<str> {
        "System.Text.RegularExpressions.Group".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.Text.RegularExpressions.Group", "System.Text.RegularExpressions.Capture", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Success", "Name", "Captures", "Index", "Length", "Value"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        group_get(self, n)
    }
    fn to_str(&self) -> String {
        self.hit.as_ref().map_or(String::new(), |h| h.1.to_string())
    }
    as_any!();
}

/// `$match.Groups`
struct Groups(Vec<GroupObj>);
impl NativeObj for Groups {
    fn type_name(&self) -> Rc<str> {
        "System.Text.RegularExpressions.GroupCollection".into()
    }
    fn get(&self, n: &str) -> Option<Value> {
        if n.eq_ignore_ascii_case("Count") {
            return Some(Value::Int(self.0.len() as i32));
        }
        if n.eq_ignore_ascii_case("Keys") {
            return Some(Value::strings(self.0.iter().map(|g| g.name.clone())));
        }
        None
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let g = match i.as_i64() {
            Some(k) => self.0.iter().find(|g| *g.name == *k.to_string()).or_else(|| self.0.get(k as usize)),
            None => {
                let k = i.to_str();
                self.0.iter().find(|g| g.name == k)
            }
        };
        Some(Value::native(g.cloned().unwrap_or(GroupObj { name: "0".into(), hit: None })))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.iter().map(|g| Value::native(g.clone())).collect())
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("ContainsKey") {
            let k = s(a, 0);
            return Some(Ok(Value::Bool(self.0.iter().any(|g| g.name == k))));
        }
        None
    }
    as_any!();
}

impl NativeObj for MatchObj {
    fn type_name(&self) -> Rc<str> {
        "System.Text.RegularExpressions.Match".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        names(&["System.Text.RegularExpressions.Match", "System.Text.RegularExpressions.Group", "System.Text.RegularExpressions.Capture", "System.Object"])
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Groups", "Success", "Name", "Captures", "Index", "Length", "Value"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["NextMatch", "Result"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        if n.eq_ignore_ascii_case("Groups") {
            return Some(Value::native(Groups(self.groups.clone())));
        }
        group_get(&self.groups[0], n)
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("NextMatch") {
            let Some((subj, pat, opts, end)) = &self.next else { return Some(Ok(Value::native(MatchObj::none()))) };
            return Some(first_match(pat, *opts, subj, *end));
        }
        if n.eq_ignore_ascii_case("Result") {
            let mut o = s(a, 0).to_string();
            for (i, g) in self.groups.iter().enumerate().rev() {
                o = o.replace(&format!("${{{}}}", g.name), &g.to_str()).replace(&format!("${i}"), &g.to_str());
            }
            return Some(Ok(Value::string(o)));
        }
        None
    }
    fn to_str(&self) -> String {
        self.groups[0].to_str()
    }
    as_any!();
}

pub fn compile(p: &str, opts: u32, subject: &str) -> R<Rc<Regex>> {
    text::regex_for(p, opts, subject).or_else(text::bad_regex)
}

fn rx_err<T>(e: fancy_regex::Error) -> R<T> {
    net_err("System.Text.RegularExpressions.RegexMatchTimeoutException", e.to_string())
}

fn first_match(p: &str, opts: u32, subj: &Rc<str>, from: usize) -> R<Value> {
    let r = compile(p, opts, subj)?;
    match r.captures_from_pos(subj, from.min(subj.len())).or_else(rx_err)? {
        Some(c) => {
            let m = c.get(0).unwrap();
            let mut o = MatchObj::new(subj, &c, &r);
            // Step over empty matches.
            let end = if m.end() == m.start() { subj[m.end()..].chars().next().map_or(subj.len() + 1, |c| m.end() + c.len_utf8()) } else { m.end() };
            if end <= subj.len() {
                o.next = Some((subj.clone(), p.into(), opts, end));
            }
            Ok(Value::native(o))
        }
        None => Ok(Value::native(MatchObj::none())),
    }
}

pub fn all_matches(p: &str, opts: u32, subj: &str) -> R<Vec<Value>> {
    let r = compile(p, opts, subj)?;
    let mut v = Vec::new();
    for c in r.captures_iter(subj) {
        let c = c.or_else(rx_err)?;
        v.push(Value::native(MatchObj::new(subj, &c, &r)));
    }
    Ok(v)
}

pub fn opts_of(v: Option<&Value>) -> u32 {
    match v {
        Some(Value::Enum(_, n)) => *n as u32,
        Some(Value::Str(s)) => crate::types::enum_def("System.Text.RegularExpressions.RegexOptions").and_then(|d| d.parse(s)).unwrap_or(0) as u32,
        Some(v) => v.as_i64().unwrap_or(0) as u32,
        None => 0,
    }
}

impl RegexObj {
    pub fn create(p: &str, opts: u32) -> R<Value> {
        compile(p, opts, "")?;
        Ok(Value::native(RegexObj { pattern: p.into(), opts }))
    }
}

/// Shared by the static and the instance methods.
pub fn regex_call(sh: &mut Shell, p: &Rc<str>, opts: u32, n: &str, a: &[Value]) -> Option<R<Value>> {
    let subj = s(a, 0);
    Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
        ("ismatch", 1 | 2) => compile(p, opts, &subj).and_then(|r| r.is_match(&subj).or_else(rx_err)).map(Value::Bool),
        ("match", 1 | 2) => first_match(p, opts, &subj, a.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as usize),
        ("matches", 1 | 2) => all_matches(p, opts, &subj).map(|v| Value::list(ArrKind::List, Ty::Object, v)),
        ("count", 1) => all_matches(p, opts, &subj).map(|v| Value::Int(v.len() as i32)),
        ("replace", 2 | 3) => (|| {
            let r = compile(p, opts, &subj)?;
            let max = a.get(2).and_then(|v| v.as_i64()).filter(|n| *n >= 0).map_or(usize::MAX, |n| n as usize);
            let mut out = String::new();
            let mut last = 0;
            for (i, c) in r.captures_iter(&subj).enumerate() {
                if i >= max {
                    break;
                }
                let c = c.or_else(rx_err)?;
                let m = c.get(0).unwrap();
                out.push_str(&subj[last..m.start()]);
                match &a[1] {
                    Value::Block(b) => {
                        let mv = Value::native(MatchObj::new(&subj, &c, &r));
                        let v = sh.call_block_with(b, Some(mv.clone()), &[mv])?;
                        out.push_str(&*sh.to_str(&v)?);
                    }
                    rep => text::expand(&rep.to_str(), &c, &subj, &mut out),
                }
                last = m.end();
            }
            out.push_str(&subj[last..]);
            Ok(Value::string(out))
        })(),
        ("split", 1 | 2) => (|| {
            let r = compile(p, opts, &subj)?;
            let max = a.get(1).and_then(|v| v.as_i64()).filter(|n| *n > 0).map_or(usize::MAX, |n| n as usize);
            let mut out = Vec::new();
            let mut last = 0;
            for c in r.captures_iter(&subj) {
                if out.len() + 1 >= max {
                    break;
                }
                let c = c.or_else(rx_err)?;
                let m = c.get(0).unwrap();
                out.push(Value::str(&subj[last..m.start()]));
                for i in 1..c.len() {
                    if let Some(g) = c.get(i) {
                        out.push(Value::str(g.as_str()));
                    }
                }
                last = m.end();
            }
            out.push(Value::str(&subj[last..]));
            Ok(Value::typed_array(Ty::String, out))
        })(),
        _ => return None,
    })
}

impl NativeObj for RegexObj {
    fn type_name(&self) -> Rc<str> {
        "System.Text.RegularExpressions.Regex".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Options", "RightToLeft", "MatchTimeout"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Count", "GetGroupNames", "GetGroupNumbers", "IsMatch", "Match", "Matches", "Replace", "Split"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "options" => crate::types::enum_int("System.Text.RegularExpressions.RegexOptions", self.opts as i64),
            "righttoleft" => Value::Bool(false),
            "matchtimeout" => Value::Span(-10_000),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("GetGroupNames") {
            return Some(compile(&self.pattern, self.opts, "").map(|r| Value::strings(r.capture_names().enumerate().map(|(i, n)| n.map_or_else(|| i.to_string(), String::from)))));
        }
        if n.eq_ignore_ascii_case("GetGroupNumbers") {
            return Some(compile(&self.pattern, self.opts, "").map(|r| Value::typed_array(Ty::Int, (0..r.captures_len() as i32).map(Value::Int).collect())));
        }
        regex_call(sh, &self.pattern, self.opts, n, a)
    }
    fn to_str(&self) -> String {
        self.pattern.to_string()
    }
    as_any!();
}

/// `[regex]::Escape`
pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' | '*' | '+' | '?' | '|' | '{' | '[' | '(' | ')' | '^' | '$' | '.' | '#' | ' ' => {
                o.push('\\');
                o.push(c);
            }
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\x0c' => o.push_str("\\f"),
            c => o.push(c),
        }
    }
    o
}
pub fn unescape(s: &str) -> String {
    let mut o = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            o.push(c);
            continue;
        }
        match it.next() {
            Some('t') => o.push('\t'),
            Some('n') => o.push('\n'),
            Some('r') => o.push('\r'),
            Some('f') => o.push('\x0c'),
            Some('e') => o.push('\x1b'),
            Some('u') => {
                let h: String = it.by_ref().take(4).collect();
                o.push(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
            }
            Some('x') => {
                let h: String = it.by_ref().take(2).collect();
                o.push(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
            }
            Some(c) => o.push(c),
            None => {}
        }
    }
    o
}
