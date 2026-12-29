//! `Join-Path`, `Split-Path`, `Test-Path`, `Resolve-Path` and `Convert-Path`.

use crate::common::*;
use rsh_core::dotnet::*;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::Cx;
use rsh_core::provider::*;
use rsh_core::shellobj::path_object;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

/// Splits off `Drive:` or `Provider::`.
fn qualifier(p: &str) -> Option<(&str, &str)> {
    if let Some(i) = p.find("::") {
        if i > 0 && p[..i].bytes().all(|b| b.is_ascii_alphanumeric() || b".\\_".contains(&b)) {
            return Some(p.split_at(i + 2));
        }
    }
    split_drive(p).map(|(d, _)| p.split_at(d.len() + 1))
}

// ---- Join-Path ------------------------------------------------------------------------

fn join_two(a: &str, b: &str) -> String {
    let mut a = a.replace('/', "\\");
    let b = b.replace('/', "\\");
    if a.is_empty() {
        return b;
    }
    if !a.ends_with('\\') {
        a.push('\\');
    }
    a.push_str(b.trim_start_matches('\\'));
    a
}

pub fn join_path(cx: &mut Cx) -> R<()> {
    let mut kids = cx.args.strs("ChildPath");
    kids.extend(cx.args.strs("AdditionalChildPath"));
    let ext = cx.str("Extension");
    let (resolve_it, paths) = (cx.switch("Resolve"), cx.args.strs("Path"));
    for p in paths {
        let mut base = p.to_string();
        if let Some((d, rest)) = split_drive(&p) {
            // The drive has to exist; its name is written as it was defined.
            match cx.sh.find_drive(d) {
                Some(x) => base = format!("{}:{rest}", x.name),
                None => {
                    cx.err("System.Management.Automation.DriveNotFoundException", format!("Cannot find drive. A drive with the name '{d}' does not exist."), "DriveNotFound", "ObjectNotFound", Value::str(d))?;
                    continue;
                }
            }
        }
        let mut full = kids.iter().fold(base, |a, k| join_two(&a, k));
        if let Some(e) = &ext {
            let name = full.rfind('\\').map_or(0, |i| i + 1);
            if let Some(i) = full[name..].rfind('.') {
                full.truncate(name + i);
            }
            if !e.is_empty() {
                if !e.starts_with('.') {
                    full.push('.');
                }
                full.push_str(e);
            }
        }
        if resolve_it {
            let r = cx.sh.expand_path(&full, false, true);
            for l in cx.soften(r)?.unwrap_or_default() {
                cx.write(Value::string(l.display()))?;
            }
        } else {
            cx.write(Value::string(full))?;
        }
    }
    Ok(())
}

// ---- Split-Path --------------------------------------------------------------------------

fn parent_of(p: &str) -> String {
    let p = p.replace('/', "\\");
    let (q, rest) = qualifier(&p).unwrap_or(("", &p));
    let t = rest.strip_suffix('\\').unwrap_or(rest);
    let flat = |r: &str| format!("{q}{r}");
    match t.rfind('\\') {
        // A share has no parent below the server name.
        Some(1) if t.starts_with("\\\\") => String::new(),
        Some(0) => flat("\\"),
        Some(i) => flat(&t[..i]),
        None => String::new(),
    }
}

fn leaf_of(sh: &mut Shell, p: &str) -> String {
    let p = p.replace('/', "\\");
    let (q, rest) = qualifier(&p).unwrap_or(("", &p));
    if rest.is_empty() && !q.is_empty() {
        // `C:` stands for the location on that drive.
        return sh.locate_path(&p).map(|l| l.name()).unwrap_or(p);
    }
    let t = rest.trim_end_matches('\\');
    if t.is_empty() {
        return p;
    }
    t.rsplit('\\').next().unwrap_or(t).to_string()
}

pub fn split_path(cx: &mut Cx) -> R<()> {
    let (paths, lit) = cx.paths();
    let set = |n: &str| cx.switch(n);
    let (leaf, base, ext, qual, no_qual, abs) = (set("Leaf"), set("LeafBase"), set("Extension"), set("Qualifier"), set("NoQualifier"), set("IsAbsolute"));
    let resolve_it = set("Resolve");
    for p in paths {
        let mut all = vec![p.to_string()];
        if resolve_it {
            let r = cx.sh.expand_path(&p, lit, true);
            all = cx.soften(r)?.unwrap_or_default().iter().map(|l| l.display()).collect();
        }
        for p in all {
            let q = qualifier(&p);
            let v = if leaf {
                Value::string(leaf_of(cx.sh, &p))
            } else if base || ext {
                let l = leaf_of(cx.sh, &p);
                let i = l.rfind('.').unwrap_or(l.len());
                Value::str(if base { &l[..i] } else if i + 1 < l.len() { &l[i..] } else { "" })
            } else if qual {
                match q {
                    Some((q, _)) => Value::str(q),
                    None => {
                        cx.err("System.FormatException", format!("Cannot parse path because path '{p}' does not have a qualifier specified."), "ParsePathFormatError", "InvalidArgument", Value::str(&p))?;
                        continue;
                    }
                }
            } else if no_qual {
                Value::str(q.map_or(p.as_str(), |x| x.1))
            } else if abs {
                Value::Bool(q.is_some() || p.starts_with("\\\\") || p.starts_with("//"))
            } else {
                if q.is_some_and(|q| q.1.is_empty()) {
                    cx.error(bad_argument("path", Value::str(&p)))?;
                    continue;
                }
                Value::string(parent_of(&p))
            };
            cx.write(v)?;
        }
    }
    Ok(())
}

pub fn bad_argument(name: &str, target: Value) -> rsh_core::error::ErrorRecord {
    rsh_core::error::ErrorRecord::new(
        "System.Management.Automation.PSArgumentException",
        format!("Cannot process argument because the value of argument \"{name}\" is not valid. Change the value of the \"{name}\" argument and run the operation again."),
        "Argument",
        "InvalidArgument",
        target,
    )
}

// ---- Test-Path ---------------------------------------------------------------------------

fn valid(sh: &mut Shell, p: &str) -> bool {
    if p.trim().is_empty() {
        return false;
    }
    match sh.locate_path(p) {
        Ok(l) if l.is_fs() => !l.path[l.root.len().min(l.path.len())..].contains(['<', '>', '|', '"', '*', '?', ':', '\0']),
        Ok(_) => true,
        Err(_) => false,
    }
}

pub fn test_path(cx: &mut Cx) -> R<()> {
    let (paths, lit) = cx.paths();
    if paths.is_empty() {
        return cx.err("System.ArgumentNullException", "Value cannot be null. (Parameter 'The provided Path argument was null or an empty collection.')", "NullPathNotPermitted", "InvalidArgument", Value::Null);
    }
    let kind = cx.str("PathType").map(|k| k.to_ascii_lowercase()).unwrap_or_default();
    let ticks = |cx: &Cx, n: &str| match cx.args.get(n) {
        Some(Value::Date(d)) => Some(d.to_utc().ticks),
        _ => None,
    };
    let (older, newer) = (ticks(cx, "OlderThan"), ticks(cx, "NewerThan"));
    let pick = Pick::from(cx);
    for p in paths {
        if cx.switch("IsValid") {
            let v = valid(cx.sh, &p);
            cx.write(Value::Bool(v))?;
            continue;
        }
        // A separator at the end does not ask for a directory.
        let t = p.trim_end_matches(['\\', '/']);
        let p: Rc<str> = if t.len() < p.len() && !t.is_empty() && !t.ends_with(':') { t.into() } else { p };
        let found = if p.trim().is_empty() {
            vec![]
        } else {
            match cx.sh.expand_path(&p, lit, true) {
                Ok(v) => v,
                Err(Flow::Throw(_)) => vec![],
                Err(e) => return Err(e),
            }
        };
        let glob = !lit && Wildcard::has_wildcards(&p);
        let mut ok = false;
        for l in found {
            let n = l.name();
            if !pick.name_ok(&n) || glob && !pick.filter_ok(&n) {
                continue;
            }
            let good = match kind.as_str() {
                "container" => l.prov.clone().is_container(cx.sh, &l.path),
                "leaf" => !l.prov.clone().is_container(cx.sh, &l.path),
                _ => true,
            };
            let dated = older.is_none() && newer.is_none()
                || l.is_fs()
                    && std::fs::metadata(&l.path).is_ok_and(|m| {
                        let t = Info::from_meta(&m).written;
                        older.is_none_or(|o| t < o) && newer.is_none_or(|n| t > n)
                    });
            if good && dated {
                ok = true;
                break;
            }
        }
        cx.write(Value::Bool(ok))?;
    }
    Ok(())
}

// ---- Resolve-Path, Convert-Path --------------------------------------------------------------

/// `path` as seen from `base`. The last name always stays visible, so the
/// base itself becomes `..\name`.
fn relative(path: &str, base: &str) -> String {
    let p: Vec<&str> = path.split('\\').filter(|s| !s.is_empty()).collect();
    let b: Vec<&str> = base.split('\\').filter(|s| !s.is_empty()).collect();
    let same = p.iter().zip(&b).take_while(|(x, y)| eq_ci(x, y)).count().min(p.len().saturating_sub(1));
    if same == 0 {
        return path.to_string();
    }
    let up = b.len() - same;
    let mut o = if up == 0 { ".\\".to_string() } else { "..\\".repeat(up) };
    o.push_str(&p[same..].join("\\"));
    o
}

pub fn resolve_path(cx: &mut Cx) -> R<()> {
    let (paths, lit) = cx.paths();
    let rel = cx.switch("Relative");
    let force = cx.switch("Force");
    let mut base = cx.sh.current_loc()?;
    let keep = cx.sh.state.location.clone();
    if let Some(b) = cx.str("RelativeBasePath") {
        let mut v = cx.sh.expand_path(&b, false, true)?;
        if v.len() != 1 {
            return throw("System.Management.Automation.PSArgumentException", format!("Cannot resolve the relative base path '{b}' to a single container."), "Argument", "InvalidArgument", Value::Str(b));
        }
        base = v.remove(0);
        cx.sh.state.location = base.display().into();
    }
    let mut found = Vec::new();
    for p in paths {
        found.push((p.clone(), cx.sh.expand_path(&p, lit, force)));
    }
    cx.sh.state.location = keep;
    for (typed, r) in found {
        for l in cx.soften(r)?.unwrap_or_default() {
            if !rel {
                let v = path_object(&l);
                if let (true, Value::Obj(o)) = (typed.contains("::"), &v) {
                    // The provider prefix is kept as written.
                    let q = qualifier(&typed).map_or("", |q| q.0);
                    let t = Value::string(format!("{q}{}", l.path));
                    o.set("Path", t.clone());
                    o.set("ToString", t);
                }
                cx.write(v)?;
            } else if l.prov.name() == base.prov.name() && l.prov.nested() && eq_ci(&l.root, &base.root) {
                cx.write(Value::string(relative(&l.path, &base.path)))?;
            } else {
                cx.write(Value::string(l.display()))?;
            }
        }
    }
    Ok(())
}

pub fn convert_path(cx: &mut Cx) -> R<()> {
    let force = cx.switch("Force");
    each(cx, force, |cx, l| {
        let bare = l.prov.nested() && !l.is_fs() && !l.path.contains('\\');
        cx.write(if bare { Value::string(format!("{}\\", l.path)) } else { Value::str(&l.path) })
    })
}

