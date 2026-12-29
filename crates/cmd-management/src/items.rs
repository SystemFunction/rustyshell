//! `Get-Item`, `New-Item`, `Copy-Item`, `Move-Item`, `Rename-Item`,
//! `Remove-Item`, `Set-Item`, `Clear-Item` and `Invoke-Item`.

use crate::children::hidden_error;
use crate::common::*;
use rsh_core::dotnet::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::{emit, Cx};
use rsh_core::provider::filesystem::*;
use rsh_core::provider::*;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

fn emit_item(cx: &mut Cx, l: &Loc) -> R<()> {
    let v = l.prov.clone().item(cx.sh, l)?;
    emit(cx.sh, v, cx.out)
}

/// Asks the provider about an operation, then the user.
fn planned(cx: &mut Cx, op: &str, l: &Loc, to: Option<&Loc>, action: &str, target: &str) -> R<bool> {
    match l.prov.clone().plan(cx.sh, op, l, to)? {
        Some((a, t)) => cx.should_process(&t, &a),
        None => cx.should_process(target, action),
    }
}

// ---- Get-Item ----------------------------------------------------------------------

pub fn get_item(cx: &mut Cx) -> R<()> {
    let force = cx.switch("Force");
    let want = cx.args.has("Stream").then(|| cx.args.strs("Stream"));
    each(cx, force, |cx, l| {
        if !l.is_fs() {
            return emit_item(cx, &l);
        }
        if let Some(w) = &want {
            return stream_items(cx, &l.path, w);
        }
        let v = FsItem::value(&l.path, None);
        let hidden = v.as_native::<FsItem>().and_then(|f| f.info.get()).is_some_and(|i| i.attrs & ATTR_HIDDEN != 0);
        // Drive roots carry the hidden flag, too.
        if hidden && !force && !l.at_root() && l.path.len() > 3 {
            return cx.error(hidden_error(&l.path));
        }
        cx.write(v)
    })
}

fn stream_items(cx: &mut Cx, p: &str, want: &[Rc<str>]) -> R<()> {
    let all = match streams(p) {
        Ok(s) => s,
        Err(e) => return cx.error(fs_record(&e, p, "GetItem", "ReadError", Value::str(p))),
    };
    let item = FsItem::value(p, None);
    for w in want {
        let pat = Wildcard::new(w, true);
        let hits: Vec<_> = all.iter().filter(|s| pat.is_match(&s.0) || eq_ci(w, "$DATA") && s.0 == ":$DATA").collect();
        if hits.is_empty() && !Wildcard::has_wildcards(w) {
            cx.err("System.IO.FileNotFoundException", format!("Could not open the alternate data stream '{w}' of the file '{p}'."), "AlternateDataStreamNotFound", "ObjectNotFound", Value::str(p))?;
        }
        for (n, len) in hits {
            let get = |k: &str| item.as_native::<FsItem>().and_then(|f| f.get(k)).unwrap_or(Value::Null);
            let suffix = format!(":{n}");
            cx.write(obj(
                "Microsoft.PowerShell.Commands.AlternateStreamData",
                [
                    ("PSPath", Value::string(format!("{}{suffix}", get("PSPath").to_str()))),
                    ("PSParentPath", get("PSParentPath")),
                    ("PSChildName", Value::string(format!("{}{suffix}", get("PSChildName").to_str()))),
                    ("PSDrive", get("PSDrive")),
                    ("PSProvider", get("PSProvider")),
                    ("PSIsContainer", Value::Bool(false)),
                    ("FileName", Value::str(p)),
                    ("Stream", Value::str(n)),
                    ("Length", Value::Long(*len)),
                ],
            ))?;
        }
    }
    Ok(())
}

// ---- New-Item ----------------------------------------------------------------------

pub fn new_item(cx: &mut Cx) -> R<()> {
    let mut paths = cx.args.strs("Path");
    let name = cx.str("Name").filter(|n| !n.is_empty());
    if paths.is_empty() {
        paths.push("".into());
    }
    let kind = cx.str("ItemType");
    let value = cx.args.get("Value").filter(|v| !v.is_null()).cloned();
    for p in paths {
        let r = new_one(cx, &p, name.as_deref(), kind.as_deref(), value.as_ref());
        cx.soften(r)?;
    }
    Ok(())
}

fn new_one(cx: &mut Cx, p: &str, name: Option<&str>, kind: Option<&str>, value: Option<&Value>) -> R<()> {
    // Only the parent may contain wildcards.
    let mut at = Vec::new();
    match name {
        Some(n) => {
            let bases = if Wildcard::has_wildcards(p) { cx.sh.expand_path(p, false, true)? } else { vec![cx.sh.locate_path(if p.is_empty() { "." } else { p })?] };
            for b in bases {
                let full = if n.contains(':') && b.is_fs() { cx.sh.locate_path(n)? } else { b.child(n) };
                at.push(if b.is_fs() { cx.sh.locate_path(&full.path)? } else { full });
            }
        }
        None => at.push(cx.sh.locate_path(p)?),
    }
    let force = cx.switch("Force");
    for l in at {
        if l.is_fs() {
            if let Some(v) = create_path(cx.sh, &l.path, name.unwrap_or(p), kind, value, force)? {
                cx.write(v)?;
            }
            continue;
        }
        let text = value.map(|v| v.to_string_lossy()).unwrap_or_default();
        let what = if l.prov.nested() { format!("Item: {}", l.path) } else { format!("Item: {} Type: {} Value: {text}", l.path, kind.unwrap_or("")) };
        let prov = l.prov.clone();
        if !prov.nested() && !force && prov.exists(cx.sh, &l.path) {
            return throw("System.Management.Automation.PSArgumentException", format!("The item at path '{}' already exists.", l.path), "Argument", "InvalidArgument", Value::str(&l.path));
        }
        if planned(cx, "New", &l, None, "New Item", &what)? {
            let v = prov.new_item(cx.sh, &l, kind, value, force)?;
            emit(cx.sh, v, cx.out)?;
        }
    }
    Ok(())
}

// ---- Copy-Item, Move-Item --------------------------------------------------------------

fn target_for(cx: &mut Cx, from: &Loc) -> R<Loc> {
    let to = cx.str("Destination").unwrap_or_else(|| ".".into());
    let to = destination(cx, &to)?;
    if to.prov.name() != from.prov.name() {
        return throw(
            "System.Management.Automation.PSArgumentException",
            "Source and destination path did not resolve to the same provider.",
            "CopyItemSourceAndDestinationNotSameProvider",
            "InvalidArgument",
            Value::str(from.display()),
        );
    }
    Ok(to)
}

/// Where an item of a non-file provider ends up: below an existing container.
fn store_landing(cx: &mut Cx, from: &Loc, to: Loc) -> Loc {
    if to.prov.nested() && to.prov.clone().exists(cx.sh, &to.path) {
        to.child(&from.name())
    } else {
        to
    }
}

pub fn copy_item(cx: &mut Cx) -> R<()> {
    let pick = Rc::new(Pick::from(cx));
    let recurse = cx.switch("Recurse");
    let loose = cx.args.has("Container") && !cx.switch("Container");
    let (force, pass) = (cx.switch("Force"), cx.switch("PassThru"));
    each(cx, force, |cx, l| {
        let to = target_for(cx, &l)?;
        if l.is_fs() {
            let (a, b) = (pick.clone(), pick.clone());
            let filter = move |n: &str| a.filter_ok(n);
            let exclude = move |n: &str| b.exclude.iter().any(|w| w.is_match(n));
            let Cx { sh, out, .. } = cx;
            let mut op = FsOp { recurse, force, filter: &filter, exclude: &exclude, out: if pass { Some(&mut **out) } else { None } };
            if loose && kind_of(&l.path) == Some(true) && kind_of(&to.path) == Some(true) {
                if !recurse {
                    return throw(
                        "System.Management.Automation.PSArgumentException",
                        "Container cannot be copied to another container. The -Recurse or -Container parameter is not specified.",
                        "CopyContainerToContainerWithoutRecurseOrContainer",
                        "InvalidArgument",
                        Value::str(&l.path),
                    );
                }
                return copy_flat(sh, &l.path, &to.path, &mut op);
            }
            return copy_path(sh, &l.path, &to.path, &mut op);
        }
        let to = store_landing(cx, &l, to);
        if planned(cx, "Copy", &l, Some(&to), if l.prov.nested() { "Copy Key" } else { "Copy Item" }, &format!("Item: {} Destination: {}", l.path, to.path))? {
            l.prov.clone().copy(cx.sh, &l, &to, recurse)?;
            if pass {
                emit_item(cx, &to)?;
            }
        }
        Ok(())
    })
}

pub fn move_item(cx: &mut Cx) -> R<()> {
    let (force, pass) = (cx.switch("Force"), cx.switch("PassThru"));
    each(cx, force, |cx, l| {
        in_use(cx, &l, "Cannot move item because the item at '{0}' is in use.")?;
        let to = target_for(cx, &l)?;
        if l.is_fs() {
            let Cx { sh, out, .. } = cx;
            let mut op = FsOp { recurse: true, force, filter: &|_| true, exclude: &|_| false, out: if pass { Some(&mut **out) } else { None } };
            return move_path(sh, &l.path, &to.path, &mut op);
        }
        if !l.prov.nested() {
            return unsupported();
        }
        let to = store_landing(cx, &l, to);
        if planned(cx, "Move", &l, Some(&to), "Move Item", &format!("Item: {} Destination: {}", l.path, to.path))? {
            let prov = l.prov.clone();
            prov.copy(cx.sh, &l, &to, true)?;
            prov.remove(cx.sh, &l, true, true)?;
            if pass {
                emit_item(cx, &to)?;
            }
        }
        Ok(())
    })
}

/// The current location and its parents must stay where they are.
fn in_use(cx: &mut Cx, l: &Loc, msg: &str) -> R<()> {
    let cur = cx.sh.current_loc()?;
    if cur.prov.name() == l.prov.name() && l.prov.nested() && is_inside(&cur.path, &l.path) {
        let shown = l.display();
        return throw("System.Management.Automation.PSInvalidOperationException", msg.replace("{0}", &shown), "InvalidOperation", "InvalidOperation", Value::str(shown));
    }
    Ok(())
}

// ---- Rename-Item --------------------------------------------------------------------------

pub fn rename_item(cx: &mut Cx) -> R<()> {
    let lit = cx.args.has("LiteralPath");
    let Some(p) = cx.str(if lit { "LiteralPath" } else { "Path" }) else { return Ok(()) };
    let new = cx.str("NewName").unwrap_or_else(|| "".into());
    let (force, pass) = (cx.switch("Force"), cx.switch("PassThru"));
    let r = cx.sh.expand_path(&p, lit, true);
    let Some(v) = cx.soften(r)? else { return Ok(()) };
    let l = match <[Loc; 1]>::try_from(v) {
        Ok([l]) => l,
        Err(v) if v.is_empty() => return cx.error(missing(&p)),
        Err(_) => return cx.err("System.Management.Automation.PSArgumentException", format!("Cannot rename multiple items: '{p}' resolves to more than one item."), "Argument", "InvalidArgument", Value::Str(p)),
    };
    let r = rename_one(cx, &l, &new, force, pass);
    cx.soften(r).map(|_| ())
}

fn rename_one(cx: &mut Cx, l: &Loc, new: &str, force: bool, pass: bool) -> R<()> {
    in_use(cx, l, "Cannot rename the item at '{0}' because it is in use.")?;
    if l.is_fs() {
        let Cx { sh, out, .. } = cx;
        return rename_path(sh, &l.path, new, force, if pass { Some(&mut **out) } else { None });
    }
    let to = if l.prov.nested() {
        match l.parent() {
            Some(p) => p.child(new),
            None => return unsupported(),
        }
    } else {
        Loc { path: new.to_string(), ..l.clone() }
    };
    if planned(cx, "Rename", l, Some(&to), "Rename Item", &format!("Item: {} NewName: {}", l.path, to.path))? {
        if to.prov.clone().exists(cx.sh, &to.path) && !force {
            return throw("System.Management.Automation.PSArgumentException", format!("Cannot rename because an item named '{new}' already exists."), "Argument", "InvalidArgument", Value::str(&l.path));
        }
        l.prov.clone().rename(cx.sh, l, new)?;
        if pass {
            emit_item(cx, &to)?;
        }
    }
    Ok(())
}

// ---- Remove-Item -----------------------------------------------------------------------------

pub fn remove_item(cx: &mut Cx) -> R<()> {
    let (recurse, force) = (cx.switch("Recurse"), cx.switch("Force"));
    let named = cx.args.has("Stream").then(|| cx.args.strs("Stream"));
    let pick = Pick::from(cx);
    let (paths, lit) = cx.paths();
    let mut all = None;
    for p in paths {
        // `-Recurse` with `-Include` deletes matching items inside.
        let inside = recurse && pick.named() && !(!lit && Wildcard::has_wildcards(&p));
        let none = Pick { filter: None, include: vec![], exclude: vec![] };
        for l in resolve(cx, &p, lit, force, if inside { &none } else { &pick })? {
            cx.sh.check_interrupt()?;
            let r = if inside && l.prov.clone().is_container(cx.sh, &l.path) {
                remove_matching(cx, &l, &pick, force)
            } else if let Some(s) = &named {
                remove_streams(cx, &l, s)
            } else {
                remove_one(cx, &l, recurse, force, &mut all)
            };
            cx.soften(r)?;
        }
    }
    Ok(())
}

fn remove_one(cx: &mut Cx, l: &Loc, recurse: bool, force: bool, all: &mut Option<bool>) -> R<()> {
    in_use(cx, l, "Cannot remove the item at '{0}' because it is in use.")?;
    let prov = l.prov.clone();
    let mut deep = recurse;
    let link = l.is_fs() && std::fs::read_link(&l.path).is_ok();
    if !recurse && !link && prov.nested() && prov.is_container(cx.sh, &l.path) {
        let filled = match prov.names(cx.sh, &l.path) {
            Ok(v) => !v.is_empty(),
            Err(Flow::Throw(_)) => false,
            Err(e) => return Err(e),
        };
        if filled {
            let shown = l.display();
            if !should_continue(cx, &format!("The item at {shown} has children and the Recurse parameter was not specified. If you continue, all children will be removed with the item. Are you sure you want to continue?"), all)? {
                return Ok(());
            }
            deep = true;
        }
    }
    if l.is_fs() {
        return remove_path(cx.sh, &l.path, deep, force);
    }
    if planned(cx, "Remove", l, None, if prov.nested() { "Remove Key" } else { "Remove Item" }, &format!("Item: {}", l.path))? {
        prov.remove(cx.sh, l, deep, force)?;
    }
    Ok(())
}

/// Deletes the items below `l` that pass the filters.
fn remove_matching(cx: &mut Cx, l: &Loc, pick: &Pick, force: bool) -> R<()> {
    let prov = l.prov.clone();
    for (n, dir) in prov.names(cx.sh, &l.path)? {
        let c = l.child(&n);
        if pick.name_ok(&n) && pick.filter_ok(&n) {
            let r = remove_one(cx, &c, true, force, &mut Some(true));
            cx.soften(r)?;
        } else if dir && !(c.is_fs() && std::fs::read_link(&c.path).is_ok()) {
            remove_matching(cx, &c, pick, force)?;
        }
    }
    Ok(())
}

fn remove_streams(cx: &mut Cx, l: &Loc, names: &[Rc<str>]) -> R<()> {
    let all = match streams(&l.path) {
        Ok(s) => s,
        Err(e) => return cx.error(fs_record(&e, &l.path, "RemoveItem", "WriteError", Value::str(&l.path))),
    };
    for w in names {
        let pat = Wildcard::new(w, true);
        let hits: Vec<_> = all.iter().filter(|s| pat.is_match(&s.0)).collect();
        if hits.is_empty() && !Wildcard::has_wildcards(w) {
            cx.err("System.IO.FileNotFoundException", format!("Could not open the alternate data stream '{w}' of the file '{}'.", l.path), "AlternateDataStreamNotFound", "ObjectNotFound", Value::str(&l.path))?;
        }
        for (n, _) in hits {
            if cx.should_process(&format!("Stream '{n}' of file '{}'.", l.path), "Remove File")? {
                if let Err(e) = std::fs::remove_file(format!("{}:{}", l.path, n.trim_start_matches(':'))) {
                    cx.error(fs_record(&e, &l.path, "RemoveItem", "WriteError", Value::str(&l.path)))?;
                }
            }
        }
    }
    Ok(())
}

// ---- Set-Item, Clear-Item, Invoke-Item ------------------------------------------------------------

pub fn set_item(cx: &mut Cx) -> R<()> {
    let v = cx.args.val("Value");
    let pass = cx.switch("PassThru");
    let pick = Pick::from(cx);
    let (paths, lit) = cx.paths();
    for p in paths {
        let glob = !lit && Wildcard::has_wildcards(&p);
        // Variables, functions and so on need not exist yet.
        let at = if glob {
            resolve(cx, &p, false, true, &pick)?
        } else {
            let r = cx.sh.locate_path(&p);
            cx.soften(r)?.into_iter().collect()
        };
        for l in at {
            let r = (|| {
                let prov = l.prov.clone();
                if l.is_fs() {
                    return unsupported();
                }
                if prov.nested() && !prov.exists(cx.sh, &l.path) {
                    return cx.error(missing(&l.display()));
                }
                if cx.should_process(&format!("Item: {} Value: {}", l.path, v.to_string_lossy()), "Set Item")? {
                    match cx.str("Type") {
                        Some(t) if prov.nested() => prov.set_prop(cx.sh, &l, "", &v, Some(&t))?,
                        _ => prov.set_item(cx.sh, &l, &v)?,
                    }
                    if pass {
                        emit_item(cx, &l)?;
                    }
                }
                Ok(())
            })();
            cx.soften(r)?;
        }
    }
    Ok(())
}

pub fn clear_item(cx: &mut Cx) -> R<()> {
    each(cx, true, |cx, l| {
        if l.is_fs() {
            return unsupported();
        }
        if !cx.should_process(&format!("Item: {}", l.path), "Clear Item")? {
            return Ok(());
        }
        let prov = l.prov.clone();
        if prov.nested() {
            for (n, _) in prov.props(cx.sh, &l)? {
                prov.remove_prop(cx.sh, &l, &n)?;
            }
            return Ok(());
        }
        match prov.name() {
            "Variable" => prov.set_item(cx.sh, &l, &Value::Null),
            _ => prov.remove(cx.sh, &l, false, true),
        }
    })
}

pub fn invoke_item(cx: &mut Cx) -> R<()> {
    each(cx, true, |cx, l| {
        if !l.is_fs() {
            return unsupported();
        }
        if !cx.should_process(&format!("Item: {}", l.path), "Invoke Item")? {
            return Ok(());
        }
        crate::process::shell_open(&l.path, "", "", None, 1).map(|_| ()).map_err(|e| {
            Flow::Throw(Rc::new(ErrorRecord::new("System.ComponentModel.Win32Exception", format!("An error occurred trying to start process '{}' with working directory '{}'. {}", l.path, cx.sh.fs_location(), os_text(&e)), "InvokeItemError", "OpenError", Value::str(&l.path))))
        })
    })
}
