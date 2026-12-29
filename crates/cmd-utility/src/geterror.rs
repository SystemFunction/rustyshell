//! Get-Error: everything known about recent errors.

use crate::add;
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::format::{register_views, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

const RECORD: &str = "System.Management.Automation.ErrorRecord";
const EXCEPTION: &str = "System.Exception";
const DEPTH: usize = 10;

/// The same object under a type name that has the detailed view.
fn extended(v: &Value, index: Option<usize>) -> Value {
    let base = v.unwrap_base();
    let plain = if base.as_native::<ErrorRecord>().is_some() { RECORD } else { EXCEPTION };
    let types: Vec<Rc<str>> = vec![format!("{plain}#PSExtendedError").into()];
    let o = PsObject { types: RefCell::new(types.into()), members: Default::default(), class: None, base: RefCell::new(base) };
    if let Value::Obj(old) = v {
        *o.members.borrow_mut() = old.members.borrow().clone();
    }
    if let Some(i) = index {
        o.set("PSErrorIndex", Value::Int(i as i32));
    }
    Value::Obj(Rc::new(o))
}

fn get(cx: &mut Cx) -> R<()> {
    let one = if cx.piped { Some(cx.input.clone()) } else { cx.args.get("InputObject").cloned() };
    if let Some(v) = one {
        let b = v.unwrap_base();
        if b.as_native::<ErrorRecord>().is_some() || b.as_native::<Exception>().is_some() {
            return cx.write(extended(&v, None));
        }
        return Ok(());
    }
    let n = cx.int("Newest").unwrap_or(1).max(0) as usize;
    let list: Vec<Value> = cx.sh.errors.items.borrow().iter().take(n).cloned().collect();
    let many = list.len() > 1;
    for (i, e) in list.iter().enumerate() {
        cx.write(extended(e, many.then_some(i)))?;
    }
    Ok(())
}

fn is_error(v: &Value) -> bool {
    let b = v.unwrap_base();
    b.as_native::<ErrorRecord>().is_some() || b.as_native::<Exception>().is_some()
}

/// Lines `name : value`, nested objects indented below their name.
fn describe(sh: &mut Shell, v: &Value, pad: usize, depth: usize, o: &mut Vec<String>) -> R<()> {
    let mut list: Vec<(Rc<str>, Value)> = vec![];
    if v.unwrap_base().as_native::<Exception>().is_some() {
        list.push(("Type".into(), Value::Str(v.unwrap_base().type_name())));
    }
    for n in sh.prop_names(v)? {
        let x = sh.get_member(v, &n)?;
        let nothing = match &x {
            Value::Null | Value::Empty => true,
            Value::Str(s) => s.is_empty(),
            Value::Array(a) => a.items.borrow().is_empty(),
            Value::Hash(h) => h.len() == 0,
            _ => false,
        };
        if !nothing && &*n != "PSErrorIndex" {
            list.push((n, x));
        }
    }
    let width = list.iter().map(|p| p.0.chars().count()).max().unwrap_or(0);
    let (accent, red, reset) = ("\x1b[32;1m", "\x1b[31;1m", "\x1b[0m");
    let ind = " ".repeat(pad);
    for (n, x) in list {
        let head = format!("{ind}{accent}{n:<width$} : {reset}");
        let inner = pad + 4;
        if is_error(&x) || &*x.type_name() == "System.Management.Automation.InvocationInfo" {
            if depth >= DEPTH {
                o.push(format!("{head}\u{2026}"));
            } else {
                o.push(head);
                describe(sh, &x, inner, depth + 1, o)?;
            }
            continue;
        }
        if let Value::Hash(h) = &x {
            o.push(head);
            let mut e = h.entries();
            e.sort_by_key(|e| e.0.to_str().to_lowercase());
            for (k, y) in e {
                let k = k.to_str();
                let t = if &*k == "Authorization" { "\u{2026}".into() } else { sh.to_str(&y)? };
                o.push(format!("{ind}    {accent}{k} : {reset}{t}"));
            }
            o.push(String::new());
            continue;
        }
        if let (Value::Array(a), false) = (&x, &*n == "Data") {
            o.push(head);
            let items = a.items.borrow().clone();
            for y in items {
                if let Value::Type(_) = y {
                    o.push(format!("{ind}{}[{}]", " ".repeat(inner + 2), y.to_str()));
                } else if matches!(y, Value::Str(_)) || y.is_number() {
                    o.push(format!("{ind}{}{}", " ".repeat(inner + 2), y.to_str()));
                } else {
                    describe(sh, &y, inner, depth + 1, o)?;
                }
            }
            continue;
        }
        if let Value::Type(_) = x {
            o.push(format!("{head}[{}]", x.to_str()));
            continue;
        }
        let t = sh.to_str(&x)?;
        if &*n == "StackTrace" {
            o.push(head);
            o.push(t.to_string());
            continue;
        }
        let t = match &*n {
            "PositionMessage" => t.replacen('~', &format!("{red}~"), 1),
            "Message" => format!("{red}{t}"),
            _ => t.to_string(),
        };
        let mut lines = t.split('\n').map(|l| l.trim_end_matches('\r'));
        let first = lines.next().unwrap_or("");
        let more: Vec<&str> = lines.collect();
        o.push(format!("{head}{}{reset}", if more.is_empty() { first } else { first.trim() }));
        let deep = " ".repeat(pad + width + 3);
        for l in more {
            o.push(format!("{deep}{}{reset}", l.trim()));
        }
    }
    Ok(())
}

fn view(sh: &mut Shell, v: &Value) -> R<String> {
    let mut o = vec![];
    if let Some(i) = sh.try_member(v, "PSErrorIndex")? {
        o.push(format!("\x1b[32;1mErrorIndex: {}\x1b[0m", i.to_str()));
        o.push(String::new());
    }
    describe(sh, v, 0, 1, &mut o)?;
    Ok(o.join("\n"))
}

static VIEWS: &[ViewDef] = &[ViewDef { types: &["System.Management.Automation.ErrorRecord#PSExtendedError", "System.Exception#PSExtendedError"], group: None, kind: ViewKind::Text(view) }];

pub fn register(sh: &mut Shell) {
    add(sh, &[("get-error", CmdletEntry::Proc(get))]);
    register_views(VIEWS);
}
