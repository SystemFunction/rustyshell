//! The item property commands.

use crate::common::*;
use rsh_core::dotnet::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::Cx;
use rsh_core::provider::*;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

fn no_interface<T>(which: &str, how: &str) -> R<T> {
    throw(
        "System.Management.Automation.PSNotSupportedException",
        format!("Cannot use interface. The {which} interface is not {how} by this provider."),
        "NotSupported",
        "NotImplemented",
        Value::Null,
    )
}

/// Only files and the registry have item properties.
fn check(l: &Loc) -> R<()> {
    if l.is_fs() || l.prov.nested() {
        return Ok(());
    }
    no_interface("IPropertyCmdletProvider", "supported")
}
fn check_dynamic(l: &Loc) -> R<()> {
    if l.prov.nested() && !l.is_fs() {
        return Ok(());
    }
    no_interface("IDynamicPropertyCmdletProvider", "implemented")
}

fn no_property(l: &Loc, n: &str) -> ErrorRecord {
    if l.is_fs() {
        ErrorRecord::new("System.IO.IOException", format!("The property {n} does not exist or was not found."), "GetValueError", "ReadError", Value::str(n))
    } else {
        ErrorRecord::new(
            "System.Management.Automation.PSArgumentException",
            format!("Property {n} does not exist at path {}.", l.path),
            "System.Management.Automation.PSArgumentException",
            "InvalidArgument",
            Value::str(n),
        )
    }
}

fn no_name(l: &Loc) -> PsObject {
    let o = PsObject::custom();
    o.set("PSPath", Value::string(l.ps_path()));
    if let Some(p) = l.parent() {
        o.set("PSParentPath", Value::string(p.ps_path()));
    }
    o.set("PSChildName", Value::string(l.name()));
    if !l.drive.is_empty() {
        o.set("PSDrive", drive_value(&l.drive, l.prov.name(), &l.root));
    }
    o.set("PSProvider", provider_value(l.prov.name()));
    o
}

/// Object with the given properties followed by the provider's own ones.
fn bag(l: &Loc, props: Vec<(Rc<str>, Value)>) -> Value {
    let o = PsObject::custom();
    for (n, v) in props {
        o.set(&n, v);
    }
    let tail = no_name(l);
    let m = tail.members.into_inner();
    o.members.borrow_mut().0.extend(m.0);
    Value::Obj(Rc::new(o))
}

/// Values of the named properties; wildcards are allowed. Names without a
/// match are returned separately.
fn read(cx: &mut Cx, l: &Loc, names: &[Rc<str>]) -> R<(Vec<(Rc<str>, Value)>, Vec<Rc<str>>)> {
    let mut found = Vec::new();
    let mut lost = Vec::new();
    if l.is_fs() {
        let item = FsItem::value(&l.path, None);
        for n in names {
            if Wildcard::has_wildcards(n) {
                let w = Wildcard::new(n, true);
                for p in cx.sh.prop_names(&item)?.into_iter().filter(|p| w.is_match(p)) {
                    let v = cx.sh.get_member(&item, &p)?;
                    found.push((p, v));
                }
                continue;
            }
            match cx.sh.try_member(&item, n)? {
                Some(v) => found.push((n.clone(), v)),
                None => lost.push(n.clone()),
            }
        }
        return Ok((found, lost));
    }
    let all = l.prov.clone().props(cx.sh, l)?;
    for n in names {
        let glob = Wildcard::has_wildcards(n);
        let w = Wildcard::new(n, true);
        let hits: Vec<_> = all.iter().filter(|p| if glob { w.is_match(&p.0) } else { eq_ci(&p.0, n) }).collect();
        if hits.is_empty() && !glob {
            lost.push(n.clone());
        }
        found.extend(hits.into_iter().map(|p| (Rc::from(if glob { p.0.as_str() } else { n }), p.1.clone())));
    }
    Ok((found, lost))
}

pub fn get_item_property(cx: &mut Cx) -> R<()> {
    let names = cx.args.strs("Name");
    each(cx, true, |cx, l| {
        check(&l)?;
        if names.is_empty() {
            if l.is_fs() {
                return cx.write(FsItem::value(&l.path, None));
            }
            let all = l.prov.clone().props(cx.sh, &l)?;
            // A key without values gives nothing.
            if all.is_empty() {
                return Ok(());
            }
            return cx.write(bag(&l, all.into_iter().map(|p| (p.0.into(), p.1)).collect()));
        }
        let (found, lost) = read(cx, &l, &names)?;
        for n in &lost {
            cx.error(no_property(&l, n))?;
        }
        if found.is_empty() {
            return Ok(());
        }
        cx.write(bag(&l, found))
    })
}

pub fn get_item_property_value(cx: &mut Cx) -> R<()> {
    let names = cx.args.strs("Name");
    if !cx.args.has("LiteralPath") && !cx.args.has("Path") {
        cx.args.set("Path", Value::str("."));
    }
    each(cx, true, |cx, l| {
        check(&l)?;
        for n in &names {
            let (found, lost) = read(cx, &l, std::slice::from_ref(n))?;
            for n in &lost {
                let e = no_property(&l, n);
                let id = if l.is_fs() { "System.IO.IOException" } else { "Argument" };
                cx.error(ErrorRecord { id: id.into(), ..e })?;
            }
            for (_, v) in found {
                cx.write(v)?;
            }
        }
        Ok(())
    })
}

// ---- Set-ItemProperty and friends ----------------------------------------------------------

/// File attributes in `Attributes` that can be set.
const SETTABLE: u32 = ATTR_ARCHIVE | ATTR_HIDDEN | ATTR_NORMAL | ATTR_READONLY | ATTR_SYSTEM;

fn set_file(cx: &mut Cx, l: &Loc, n: &str, v: &Value) -> R<Option<(Rc<str>, Value)>> {
    let item = FsItem::value(&l.path, None);
    let dir = item.as_native::<FsItem>().is_some_and(|f| f.dir);
    if !cx.should_process(&format!("Item: {} Property: {n} Value: {}", l.path, v.to_string_lossy()), if dir { "Set Property Directory" } else { "Set Property File" })? {
        return Ok(None);
    }
    if cx.sh.try_member(&item, n)?.is_none() {
        let shown = format!("{} {n}={}", v.ty().display_name(), v.to_string_lossy());
        cx.err("System.IO.IOException", format!("The property {shown} does not exist or was not found."), "SetPropertyError", "ReadError", Value::str(n))?;
        return Ok(None);
    }
    if n.eq_ignore_ascii_case("Attributes") {
        let a = match v {
            Value::Str(s) => rsh_core::types::enum_def("System.IO.FileAttributes").and_then(|d| d.parse(s)),
            v => v.as_i64(),
        };
        if a.is_some_and(|a| a as u32 & !(SETTABLE | ATTR_DIRECTORY) != 0) {
            cx.err("System.IO.IOException", "The attribute cannot be set because attributes are not supported. Only the following attributes can be set: Archive, Hidden, Normal, ReadOnly, or System.", "SetPropertyError", "ReadError", Value::str(n))?;
            return Ok(None);
        }
    }
    cx.sh.set_member(&item, n, v.clone())?;
    let now = cx.sh.get_member(&item, n)?;
    Ok(Some((n.into(), now)))
}

pub fn set_item_property(cx: &mut Cx) -> R<()> {
    let mut todo: Vec<(Rc<str>, Value)> = Vec::new();
    if let Some(o) = cx.args.get("InputObject").cloned() {
        for n in cx.sh.prop_names(&o)? {
            // What `Get-ItemProperty` adds is not a value of the item.
            if !["PSPath", "PSParentPath", "PSChildName", "PSDrive", "PSProvider", "PSIsContainer"].iter().any(|x| eq_ci(x, &n)) {
                let v = cx.sh.get_member(&o, &n)?;
                todo.push((n, v));
            }
        }
    } else if let Some(n) = cx.str("Name") {
        todo.push((n, cx.args.val("Value")));
    }
    let kind = cx.str("Type");
    let pass = cx.switch("PassThru");
    each(cx, true, |cx, l| {
        check(&l)?;
        let mut done = Vec::new();
        for (n, v) in &todo {
            if l.is_fs() {
                done.extend(set_file(cx, &l, n, v)?);
            } else if cx.should_process(&format!("Item: {} Property: {n}", l.path), "Set Property")? {
                l.prov.clone().set_prop(cx.sh, &l, n, v, kind.as_deref())?;
                done.push((n.clone(), v.clone()));
            }
        }
        if pass && !done.is_empty() {
            cx.write(bag(&l, done))?;
        }
        Ok(())
    })
}

pub fn new_item_property(cx: &mut Cx) -> R<()> {
    let Some(n) = cx.str("Name") else { return Ok(()) };
    let kind = cx.str("PropertyType");
    let v = cx.args.val("Value");
    let force = cx.switch("Force");
    each(cx, true, |cx, l| {
        check_dynamic(&l)?;
        if !cx.should_process(&format!("Item: {} Property: {n}", l.path), "New Property")? {
            return Ok(());
        }
        let prov = l.prov.clone();
        if !force && prov.props(cx.sh, &l)?.iter().any(|p| eq_ci(&p.0, &n)) {
            return cx.err("System.IO.IOException", "The property already exists.", "System.IO.IOException", "ResourceExists", Value::str(l.display()));
        }
        // A type name can be shortened to nothing, which means text.
        let kind = Some(kind.as_deref().unwrap_or(match &v {
            Value::Int(_) | Value::Byte(_) | Value::Short(_) => "DWord",
            _ => "String",
        }));
        prov.set_prop(cx.sh, &l, &n, &v, if v.is_null() && kind == Some("String") { None } else { kind })?;
        let (found, _) = read(cx, &l, std::slice::from_ref(&n))?;
        cx.write(bag(&l, found))
    })
}

pub fn remove_item_property(cx: &mut Cx) -> R<()> {
    let names = cx.args.strs("Name");
    each(cx, true, |cx, l| {
        check_dynamic(&l)?;
        let prov = l.prov.clone();
        for n in &names {
            let glob = Wildcard::has_wildcards(n);
            let w = Wildcard::new(n, true);
            let hits: Vec<String> = prov.props(cx.sh, &l)?.into_iter().map(|p| p.0).filter(|p| if glob { w.is_match(p) } else { eq_ci(p, n) }).collect();
            if hits.is_empty() && !glob {
                cx.error(no_property(&l, n))?;
            }
            for h in hits {
                if cx.should_process(&format!("Item: {} Property: {h}", l.path), "Remove Property")? {
                    prov.remove_prop(cx.sh, &l, &h)?;
                }
            }
        }
        Ok(())
    })
}

pub fn rename_item_property(cx: &mut Cx) -> R<()> {
    let (Some(n), Some(new)) = (cx.str("Name"), cx.str("NewName")) else { return Ok(()) };
    let pass = cx.switch("PassThru");
    each(cx, true, |cx, l| {
        check_dynamic(&l)?;
        if !cx.should_process(&format!("Item: {} SourceProperty: {n} DestinationProperty: {new}", l.path), "Rename property.")? {
            return Ok(());
        }
        if transfer(cx, &l, &n, &l, &new, true)? && pass {
            let (found, _) = read(cx, &l, std::slice::from_ref(&new))?;
            cx.write(bag(&l, found))?;
        }
        Ok(())
    })
}

/// Copies one value, keeping its registry type.
fn transfer(cx: &mut Cx, from: &Loc, n: &str, to: &Loc, new: &str, cut: bool) -> R<bool> {
    let prov = from.prov.clone();
    let Some((name, v)) = prov.props(cx.sh, from)?.into_iter().find(|p| eq_ci(&p.0, n)) else {
        cx.error(no_property(from, n))?;
        return Ok(false);
    };
    let (v, kind) = raw_value(from, &name).unwrap_or((v, None));
    prov.set_prop(cx.sh, to, new, &v, kind)?;
    if cut {
        prov.remove_prop(cx.sh, from, &name)?;
    }
    Ok(true)
}

/// The stored value with its type and without expanding `%NAME%`.
#[cfg(windows)]
fn raw_value(l: &Loc, n: &str) -> Option<(Value, Option<&'static str>)> {
    let k = registry::Key::open(&l.path, false).ok()?;
    let d = k.get(if n == "(default)" { "" } else { n })?;
    Some((d.value(false), Some(d.kind())))
}
#[cfg(not(windows))]
fn raw_value(_: &Loc, _: &str) -> Option<(Value, Option<&'static str>)> {
    None
}

fn copy_or_move(cx: &mut Cx, cut: bool) -> R<()> {
    let names = cx.args.strs("Name");
    let pass = cx.switch("PassThru");
    let dest = cx.str("Destination").unwrap_or_else(|| ".".into());
    let to = {
        let r = cx.sh.expand_path(&dest, false, true);
        match cx.soften(r)?.and_then(|v| v.into_iter().next()) {
            Some(l) => l,
            None => return Ok(()),
        }
    };
    each(cx, true, |cx, l| {
        check_dynamic(&l)?;
        for n in &names {
            let what = format!("Item: {} SourceProperty: {n} DestinationItem: {} DestinationProperty: {n}", l.path, to.path);
            if cx.should_process(&what, if cut { "Move Property" } else { "Copy Property" })? && transfer(cx, &l, n, &to, n, cut)? && pass {
                let (found, _) = read(cx, &to, std::slice::from_ref(n))?;
                cx.write(bag(&to, found))?;
            }
        }
        Ok(())
    })
}
pub fn copy_item_property(cx: &mut Cx) -> R<()> {
    copy_or_move(cx, false)
}
pub fn move_item_property(cx: &mut Cx) -> R<()> {
    copy_or_move(cx, true)
}

pub fn clear_item_property(cx: &mut Cx) -> R<()> {
    let Some(n) = cx.str("Name") else { return Ok(()) };
    let pass = cx.switch("PassThru");
    each(cx, true, |cx, l| {
        check(&l)?;
        if l.is_fs() {
            if !n.eq_ignore_ascii_case("Attributes") {
                return throw("System.Management.Automation.PSArgumentException", "The property cannot be cleared because the property is not supported. Only the Attributes property can be cleared.", "Argument", "InvalidArgument", Value::Null);
            }
            let dir = std::path::Path::new(&l.path).is_dir();
            if cx.should_process(&format!("Item: {} Property: {n}", l.path), if dir { "Clear Property Directory" } else { "Clear Property File" })? {
                rsh_core::error::io(set_attrs(std::path::Path::new(&l.path), ATTR_NORMAL), &l.path)?;
                if pass {
                    cx.write(FsItem::value(&l.path, None))?;
                }
            }
            return Ok(());
        }
        let prov = l.prov.clone();
        let glob = Wildcard::new(&n, true);
        let hits: Vec<_> = prov.props(cx.sh, &l)?.into_iter().filter(|p| glob.is_match(&p.0)).collect();
        if hits.is_empty() && !Wildcard::has_wildcards(&n) {
            return cx.error(no_property(&l, &n));
        }
        for (name, old) in hits {
            if !cx.should_process(&format!("Item: {} Property: {name}", l.path), "Clear Property")? {
                continue;
            }
            let kind = raw_value(&l, &name).and_then(|x| x.1);
            let empty = match (kind, &old) {
                (Some("DWord" | "QWord"), _) | (None, Value::Int(_) | Value::Long(_)) => Value::Int(0),
                (Some("Binary" | "None"), _) => Value::bytes(&[]),
                (Some("MultiString"), _) => Value::array(vec![]),
                _ => Value::str(""),
            };
            prov.set_prop(cx.sh, &l, &name, &empty, kind)?;
            if pass {
                let (found, _) = read(cx, &l, &[Rc::from(name.as_str())])?;
                cx.write(bag(&l, found))?;
            }
        }
        Ok(())
    })
}
