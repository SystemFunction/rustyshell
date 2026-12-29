//! Links, images and input fields of HTML answers, found by scanning tags.

use rsh_core::interp::Shell;
use rsh_core::value::*;
use std::rc::Rc;

/// Finds `<name` followed by white space, from `at` on.
fn open_tag(t: &str, low: &str, name: &str, at: usize) -> Option<usize> {
    let pat = format!("<{name}");
    let mut i = at;
    while let Some(n) = low[i..].find(&pat) {
        let s = i + n;
        if t[s + pat.len()..].starts_with(|c: char| c.is_whitespace()) {
            return Some(s);
        }
        i = s + pat.len();
    }
    None
}

/// Attribute list of an opening tag; empty when the tag is malformed.
fn attributes(tag: &str) -> Vec<(String, Option<String>)> {
    let mut r = tag[1..].trim_start_matches(|c: char| c.is_alphanumeric() || c == '_');
    let mut v = vec![];
    loop {
        let t = r.trim_start();
        if t.starts_with('>') || t.starts_with("/>") {
            return v;
        }
        if t.len() == r.len() {
            return vec![];
        }
        let n = t.find(|c: char| "\"'>/=".contains(c) || c.is_whitespace() || c.is_control()).unwrap_or(t.len());
        if n == 0 {
            return vec![];
        }
        let name = t[..n].to_string();
        r = &t[n..];
        let mut val = None;
        if let Some(x) = r.trim_start().strip_prefix('=') {
            let x = x.trim_start();
            let (s, rest) = match x.chars().next() {
                Some(q @ ('"' | '\'')) => match x[1..].find(q) {
                    Some(e) => (&x[1..1 + e], &x[e + 2..]),
                    None => return vec![],
                },
                _ => {
                    let e = x.find(|c: char| "'\">".contains(c) || c.is_whitespace()).unwrap_or(x.len());
                    (&x[..e], &x[e..])
                }
            };
            val = Some(s.to_string());
            r = rest;
        }
        v.push((name, val));
    }
}

pub fn elements(html: &str, name: &str) -> Vec<Value> {
    // Byte offsets stay valid because only ASCII letters change.
    let low = html.to_ascii_lowercase();
    let (mut out, mut at) = (vec![], 0);
    while let Some(s) = open_tag(html, &low, name, at) {
        let Some(gt) = html[s..].find('>').map(|n| s + n) else { break };
        let mut end = gt + 1;
        if name == "a" && !html[..gt].ends_with('/') {
            match low[gt..].find("</a>") {
                Some(n) => end = gt + n + 4,
                None => {
                    at = gt;
                    continue;
                }
            }
        }
        let p = PsObject::custom();
        p.add("outerHTML", Value::str(&html[s..end]));
        p.add("tagName", Value::string(name.to_uppercase()));
        for (k, v) in attributes(&html[s..=gt]) {
            if p.note(&k).is_none() {
                p.add(&k, Value::opt_str(v));
            }
        }
        out.push(Value::Obj(Rc::new(p)));
        at = end;
    }
    out
}

/// `WebCmdletElementCollection`
pub struct Elements(pub Vec<Value>);
impl NativeObj for Elements {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.PowerShell.Commands.WebCmdletElementCollection".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        rsh_core::dotnet::names(&["Count"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Contains", "Find", "FindById", "FindByName", "GetEnumerator"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Count").then(|| Value::Int(self.0.len() as i32))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let i = i.as_i64()?;
        let i = if i < 0 { i + self.0.len() as i64 } else { i };
        Some(self.0.get(i as usize).cloned().unwrap_or(Value::Null))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let k = a.first()?.to_str();
        let by = |p: &str| self.0.iter().find(|x| if let Value::Obj(o) = x { o.note(p).is_some_and(|v| *v.to_str() == *k) } else { false }).cloned().unwrap_or(Value::Null);
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "findbyid" => by("id"),
            "findbyname" => by("name"),
            "find" => match by("id") {
                Value::Null => by("name"),
                v => v,
            },
            _ => return None,
        }))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
