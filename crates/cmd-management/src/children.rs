//! `Get-ChildItem`

use crate::common::*;
use crate::walk::{Enter, Node, Walker};
use rsh_core::dotnet::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::Cx;
use rsh_core::provider::filesystem::{entry_value, fs_exception, Entry};
use rsh_core::provider::Loc;
use rsh_core::text::Wildcard;
use rsh_core::types::enum_def;
use rsh_core::value::*;
use std::sync::Arc;

/// Attribute conditions of `-Attributes`, `-File`, `-Hidden` and so on.
struct Sel {
    force: bool,
    /// Alternatives of required (`true`) and forbidden flags.
    expr: Option<Vec<Vec<(bool, u32)>>>,
    need: u32,
    file: bool,
    /// The conditions mention hidden items, which makes them visible.
    hidden: bool,
}

impl Sel {
    fn from(cx: &Cx) -> R<Sel> {
        let mut need = 0;
        for (n, a) in [("Directory", ATTR_DIRECTORY), ("Hidden", ATTR_HIDDEN), ("ReadOnly", ATTR_READONLY), ("System", ATTR_SYSTEM)] {
            if cx.switch(n) {
                need |= a;
            }
        }
        let expr = match cx.args.get("Attributes") {
            Some(v) if !v.is_null() => Some(flags(&v.to_vec().iter().map(|x| x.to_str().to_string()).collect::<Vec<_>>().join(","))?),
            _ => None,
        };
        let hidden = need & ATTR_HIDDEN != 0 || expr.as_ref().is_some_and(|e| e.iter().flatten().any(|f| f.1 & ATTR_HIDDEN != 0));
        Ok(Sel { force: cx.switch("Force"), expr, need, file: cx.switch("File"), hidden })
    }
    fn ok(&self, a: u32) -> bool {
        a & self.need == self.need
            && !(self.file && a & ATTR_DIRECTORY != 0)
            && (a & ATTR_HIDDEN == 0 || self.force || self.hidden)
            && self.expr.as_ref().is_none_or(|e| e.iter().any(|all| all.iter().all(|(on, f)| (a & f != 0) == *on)))
    }
}

/// Parses `!Hidden+Archive,ReadOnly`: `,` is or, `+` is and, `!` is not.
fn flags(s: &str) -> R<Vec<Vec<(bool, u32)>>> {
    let def = enum_def("System.IO.FileAttributes");
    let mut out = Vec::new();
    for alt in s.split(',') {
        let mut all = Vec::new();
        for t in alt.split('+') {
            let t = t.trim();
            let (on, n) = match t.strip_prefix('!') {
                Some(r) => (false, r.trim()),
                None => (true, t),
            };
            // Unambiguous abbreviations; the common ones win over the rest.
            let short = ["Directory", "ReadOnly", "System", "Hidden", "Archive", "Normal", "Compressed", "Encrypted", "Temporary", "SparseFile", "ReparsePoint", "Offline", "NotContentIndexed", "Device", "IntegrityStream", "NoScrubData"];
            let full = short.iter().find(|x| x.eq_ignore_ascii_case(n)).or_else(|| short.iter().find(|x| !n.is_empty() && x.len() >= n.len() && x.is_char_boundary(n.len()) && x[..n.len()].eq_ignore_ascii_case(n)));
            let v = full.and_then(|f| def.as_ref().and_then(|d| d.parse(f)));
            let Some(v) = v else {
                let names = "None, ReadOnly, Hidden, System, Directory, Archive, Device, Normal, Temporary, SparseFile, ReparsePoint, Compressed, Offline, NotContentIndexed, Encrypted, IntegrityStream, NoScrubData";
                return throw(
                    "System.Management.Automation.ParameterBindingException",
                    format!("Cannot bind parameter 'Attributes'. Cannot convert value \"{s}\" to type \"System.Management.Automation.FlagsExpression`1[System.IO.FileAttributes]\". Error: \"Unable to match the identifier name {n} to a valid enumerator name. Specify one of the following enumerator names and try again:\n{names}\""),
                    "CannotConvertArgumentNoMessage",
                    "InvalidArgument",
                    Value::Null,
                );
            };
            all.push((on, v as u32));
        }
        out.push(all);
    }
    Ok(out)
}

struct Opts {
    sel: Sel,
    pick: Pick,
    recurse: bool,
    depth: u32,
    names: bool,
    follow: bool,
}

pub fn get_child_item(cx: &mut Cx) -> R<()> {
    let depth = cx.int("Depth");
    let mut o = Opts {
        sel: Sel::from(cx)?,
        pick: Pick::from(cx),
        recurse: cx.switch("Recurse") || depth.is_some(),
        depth: depth.map_or(u32::MAX, |d| d as u32),
        names: cx.switch("Name"),
        follow: cx.switch("FollowSymlink"),
    };
    let (mut paths, lit) = cx.paths();
    if paths.is_empty() {
        paths.push(".".into());
    }
    for p in paths {
        let r = one_path(cx, &p, lit, &mut o);
        cx.soften(r)?;
    }
    Ok(())
}

fn one_path(cx: &mut Cx, p: &str, lit: bool, o: &mut Opts) -> R<()> {
    let mut path = p.to_string();
    // `-Recurse` with a file name or pattern searches the tree for it.
    let mut borrowed = false;
    if o.recurse && !lit && !path.ends_with(['\\', '/']) {
        let i = path.rfind(['\\', '/', ':']).map_or(0, |i| i + 1);
        let leaf = path[i..].to_string();
        if leaf == "*" && (o.sel.file || o.sel.need & ATTR_DIRECTORY != 0) {
            path.truncate(i);
        } else if o.pick.include.is_empty() && !leaf.is_empty() && leaf != "." && leaf != ".." && !all_containers(cx, &path)? {
            if leaf != "*" {
                o.pick.include.push(Wildcard::new(&leaf, true));
                borrowed = true;
            }
            path.truncate(i);
        }
        if path.is_empty() {
            path.push('.');
        }
    }
    let r = listed_path(cx, &path, lit, o);
    if borrowed {
        o.pick.include.clear();
    }
    r
}

fn all_containers(cx: &mut Cx, p: &str) -> R<bool> {
    let v = match cx.sh.expand_path(p, false, true) {
        Ok(v) => v,
        Err(Flow::Throw(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(!v.is_empty() && v.iter().all(|l| l.prov.clone().is_container(cx.sh, &l.path)))
}

fn listed_path(cx: &mut Cx, p: &str, lit: bool, o: &Opts) -> R<()> {
    let glob = !lit && Wildcard::has_wildcards(p);
    let locs = cx.sh.expand_path(p, lit, o.sel.force || o.sel.hidden)?;
    let items = !o.names && (o.pick.named() || o.recurse && glob);
    for l in locs {
        cx.sh.check_interrupt()?;
        let name = l.name();
        // Without recursion the filters apply to the path itself, too.
        if !o.names && !o.recurse && (o.pick.named() && !o.pick.name_ok(&name) || glob && !o.pick.filter_ok(&name)) {
            continue;
        }
        let dir = l.prov.clone().is_container(cx.sh, &l.path);
        if dir && (items || !glob || o.recurse) {
            let mode = if o.names {
                Mode::Names
            } else if items {
                Mode::Items
            } else {
                Mode::List
            };
            if l.is_fs() {
                Files { o, mode, base: l.path.trim_end_matches('\\').len() + 1, seen: vec![] }.run(cx, &l)?;
            } else {
                store(cx, &l, o, mode, "", o.depth)?;
            }
        } else if o.pick.name_ok(&name) && (!glob || o.pick.filter_ok(&name)) {
            single(cx, &l, o)?;
        }
    }
    Ok(())
}

/// A path that names the item itself.
fn single(cx: &mut Cx, l: &Loc, o: &Opts) -> R<()> {
    if l.is_fs() {
        if let Ok(m) = std::fs::symlink_metadata(&l.path) {
            let a = Info::from_meta(&m).attrs;
            if a & ATTR_HIDDEN != 0 && !o.sel.force && !o.sel.hidden {
                return cx.error(hidden_error(&l.path));
            }
            if !o.sel.ok(a) {
                return Ok(());
            }
        }
    }
    let v = if o.names { Value::string(l.name()) } else { l.prov.clone().item(cx.sh, l)? };
    cx.write_item(v)
}

pub fn hidden_error(p: &str) -> ErrorRecord {
    ErrorRecord::new("System.IO.FileNotFoundException", format!("Could not find item {p}."), "ItemNotFound", "ObjectNotFound", Value::str(p))
}

trait WriteItem {
    fn write_item(&mut self, v: Value) -> R<()>;
}
impl WriteItem for Cx<'_> {
    fn write_item(&mut self, v: Value) -> R<()> {
        rsh_core::pipeline::emit(self.sh, v, self.out)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// All entries of a directory, then its subdirectories.
    List,
    /// Every entry followed by what is below it.
    Items,
    /// Relative names.
    Names,
}

struct Files<'a> {
    o: &'a Opts,
    mode: Mode,
    /// Length of the start directory with its separator.
    base: usize,
    /// Directories already visited with `-FollowSymlink`.
    seen: Vec<std::path::PathBuf>,
}

impl Files<'_> {
    fn run(&mut self, cx: &mut Cx, l: &Loc) -> R<()> {
        let o = self.o;
        // Lists of names go through links, too.
        let enter = Enter { hidden: o.sel.force || o.sel.hidden, links: o.follow || o.names, no_loops: !o.follow };
        let mut w = Walker::new(enter, !o.follow);
        let root = Node::new(l.path.clone(), if o.recurse { o.depth } else { 0 });
        if o.follow {
            self.seen.extend(std::fs::canonicalize(&l.path));
        }
        self.dir(cx, &mut w, root, enter)
    }

    fn keep(&self, e: &Entry) -> bool {
        self.o.sel.ok(e.info.attrs) && self.o.pick.filter_ok(&e.name) && (self.mode == Mode::List || self.o.pick.name_ok(&e.name))
    }

    fn put(&self, cx: &mut Cx, dir: &str, e: &Entry) -> R<()> {
        if self.mode == Mode::Names {
            let rel = dir.get(self.base..).unwrap_or("");
            return cx.write(if rel.is_empty() { Value::str(&e.name) } else { Value::string(format!("{rel}\\{}", e.name)) });
        }
        cx.write(entry_value(dir, e))
    }

    fn dir(&mut self, cx: &mut Cx, w: &mut Walker, root: Arc<Node>, enter: Enter) -> R<()> {
        if self.mode == Mode::Items {
            return self.tree(cx, w, &root, enter);
        }
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            cx.sh.check_interrupt()?;
            let (l, kids) = w.take(&n);
            let l = match l {
                Ok(l) => l,
                Err(e) => {
                    denied(cx, &e, &n.path)?;
                    continue;
                }
            };
            for dirs in [true, false] {
                for e in l.iter().filter(|e| e.is_dir() == dirs && self.keep(e)) {
                    self.put(cx, &n.path, e)?;
                }
            }
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
            if self.o.follow {
                self.skip_seen(cx, &mut stack)?;
            }
        }
        Ok(())
    }

    /// Drops the next directories while they were already visited.
    fn skip_seen(&mut self, cx: &mut Cx, stack: &mut Vec<Arc<Node>>) -> R<()> {
        while let Some(n) = stack.last() {
            let Ok(p) = std::fs::canonicalize(&n.path) else { break };
            if !self.seen.contains(&p) {
                self.seen.push(p);
                break;
            }
            let m = format!("Skip already-visited directory {}.", n.path);
            cx.sh.warn(&m)?;
            stack.pop();
        }
        Ok(())
    }

    fn tree(&mut self, cx: &mut Cx, w: &mut Walker, n: &Arc<Node>, enter: Enter) -> R<()> {
        cx.sh.check_interrupt()?;
        let (l, kids) = w.take(n);
        let l = match l {
            Ok(l) => l,
            Err(e) => return denied(cx, &e, &n.path),
        };
        let mut kids = kids.into_iter();
        for dirs in [true, false] {
            for e in l.iter().filter(|e| e.is_dir() == dirs) {
                if self.keep(e) {
                    self.put(cx, &n.path, e)?;
                }
                if dirs && enter.ok(e) {
                    if let Some(k) = kids.next() {
                        if self.o.follow {
                            let mut one = vec![k];
                            self.skip_seen(cx, &mut one)?;
                            if let Some(k) = one.pop() {
                                self.tree(cx, w, &k, enter)?;
                            }
                        } else {
                            self.tree(cx, w, &k, enter)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn denied(cx: &mut Cx, e: &std::io::Error, p: &str) -> R<()> {
    let (ty, msg) = fs_exception(e, p);
    if ty == "System.UnauthorizedAccessException" {
        cx.err(ty, msg, "DirUnauthorizedAccessError", "PermissionDenied", Value::str(p))
    } else {
        cx.err(ty, msg, "DirIOError", "ReadError", Value::str(p))
    }
}

/// The same walk for the other providers.
fn store(cx: &mut Cx, l: &Loc, o: &Opts, mode: Mode, rel: &str, depth: u32) -> R<()> {
    cx.sh.check_interrupt()?;
    let r = l.prov.clone().names(cx.sh, &l.path);
    let Some(names) = cx.soften(r)? else { return Ok(()) };
    for (n, dir) in names {
        let c = l.child(&n);
        let r = if rel.is_empty() { n.clone() } else { format!("{rel}\\{n}") };
        if (mode == Mode::List || o.pick.name_ok(&n)) && o.pick.filter_ok(&n) && !(o.sel.file && dir) {
            if mode == Mode::Names {
                cx.write(Value::str(&r))?;
            } else {
                let v = c.prov.clone().item(cx.sh, &c);
                if let Some(v) = cx.soften(v)? {
                    cx.write(v)?;
                }
            }
        }
        // Other than directories, these list every item with what is below it.
        if dir && o.recurse && depth > 0 {
            store(cx, &c, o, mode, &r, depth - 1)?;
        }
    }
    Ok(())
}
