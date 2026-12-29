//! Views from `.format.ps1xml` files: `Update-`, `Get-` and `Export-FormatData`.

use crate::add;
use crate::clixml::{parse, Node};
use crate::typedata::{block_of, files, load_types};
use rsh_core::error::throw;
use rsh_core::format::{add_named_views, all_views, cell, col, computed, group_text, rcol, register_views, Align, ColDef, Compute, Get, SelGet, Selector, ViewDef, ViewKind, SKIP};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

const RT: &str = "System.Management.Automation.RuntimeException";
const NS: &str = "System.Management.Automation.";

pub fn register(sh: &mut Shell) {
    add(sh, &[("update-formatdata", Proc(update)), ("get-formatdata", Proc(get)), ("export-formatdata", All(export))]);
    register_views(VIEWS);
    sh.ext.load_ps1xml = Some(Rc::new(|sh, path, format| {
        let r = if format { load(sh, path, false)? } else { load_types(sh, path, false)? };
        match r {
            Ok(()) => Ok(()),
            Err(m) => sh.write_error(Rc::new(rsh_core::error::ErrorRecord::new(RT, &m, if format { "FormatXmlUpdateException" } else { "TypesXmlUpdateException" }, "InvalidOperation", Value::Null))),
        }
    }));
}

static VIEWS: &[ViewDef] = &[
    ViewDef { types: &["System.Management.Automation.ExtendedTypeDefinition"], group: None, kind: ViewKind::Table { autosize: true, cols: &[col("TypeNames", 0, Get::P("TypeNames")), col("FormatViewDefinition", 0, Get::P("FormatViewDefinition"))] } },
    ViewDef { types: &["System.Management.Automation.FormatViewDefinition"], group: None, kind: ViewKind::Table { autosize: true, cols: &[col("Name", 0, Get::P("Name")), col("Control", 0, Get::P("Control"))] } },
];

/// Element of a format file that outlives its text.
#[derive(Clone, Default)]
struct Xml {
    name: String,
    text: String,
    kids: Vec<Xml>,
}

impl Xml {
    fn from(n: &Node) -> Xml {
        Xml { name: n.name.into(), text: if n.kids.is_empty() { n.text.clone() } else { String::new() }, kids: n.kids.iter().map(Xml::from).collect() }
    }
    fn new(name: &str, kids: Vec<Xml>) -> Xml {
        Xml { name: name.into(), text: String::new(), kids }
    }
    fn leaf(name: &str, text: &str) -> Xml {
        Xml { name: name.into(), text: text.into(), kids: vec![] }
    }
    fn kid(&self, n: &str) -> Option<&Xml> {
        self.kids.iter().find(|k| k.name == n)
    }
    fn val(&self, n: &str) -> Option<&str> {
        self.kid(n).map(|k| k.text.trim()).filter(|t| !t.is_empty())
    }
    fn all<'a>(&'a self, n: &'a str) -> impl Iterator<Item = &'a Xml> + 'a {
        self.kids.iter().filter(move |k| k.name == n)
    }
    /// `a/b/c`, one child per step.
    fn at(&self, path: &str) -> Option<&Xml> {
        path.split('/').try_fold(self, |x, n| x.kid(n))
    }
    fn write(&self, ind: usize, o: &mut String) {
        let pad = "  ".repeat(ind);
        if self.kids.is_empty() && self.text.is_empty() {
            *o += &format!("{pad}<{} />\r\n", self.name);
        } else if self.kids.is_empty() {
            let t = self.text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            *o += &format!("{pad}<{0}>{t}</{0}>\r\n", self.name);
        } else {
            *o += &format!("{pad}<{}>\r\n", self.name);
            self.kids.iter().for_each(|k| k.write(ind + 1, o));
            *o += &format!("{pad}</{}>\r\n", self.name);
        }
    }
}

struct View {
    name: Rc<str>,
    types: Vec<Rc<str>>,
    node: Xml,
    id: String,
}

/// Views of loaded files and those handed out by `Get-FormatData`.
#[derive(Default)]
struct Views(RefCell<Vec<Rc<View>>>);

/// Selection sets and named controls of a file.
#[derive(Default)]
struct Shared {
    sets: Vec<(String, Vec<Rc<str>>)>,
    controls: Vec<(String, Xml)>,
}

type Loaded<T> = Result<T, String>;

macro_rules! ok {
    ($e:expr) => {
        match $e {
            Ok(x) => x,
            Err(m) => return Ok(Err(m)),
        }
    };
}

fn update(cx: &mut Cx) -> R<()> {
    let first = files(cx, "PrependPath", "FormatPrependPathException")?;
    let last = files(cx, "AppendPath", "FormatAppendPathException")?;
    for (l, prepend) in [(first, true), (last, false)] {
        for f in l {
            if !cx.should_process(&format!("FileName: {f}"), "Update FormatData")? {
                continue;
            }
            if let Err(m) = load(cx.sh, &f, prepend)? {
                cx.err(RT, m, "FormatXmlUpdateException", "InvalidOperation", Value::Null)?;
            }
        }
    }
    Ok(())
}

/// Loads a format file. The inner error is a message for the user.
fn load(sh: &mut Shell, path: &str, first: bool) -> R<Loaded<()>> {
    let fail = |l: Vec<String>| Ok(Err(format!("Errors occurred while loading the format data file: \n{}\n", l.iter().map(|m| format!("{path}, {m}")).collect::<Vec<_>>().join("\n"))));
    let text = match std::fs::read(path) {
        Ok(b) => rsh_core::encoding::decode_auto(&b),
        Err(e) => return fail(vec![format!("Error in file {path}: {e}")]),
    };
    let root = match parse(text.trim_start_matches('\u{feff}')) {
        Ok(r) => Xml::from(&r),
        Err(m) => return fail(vec![format!("Error in file {path}: {m}")]),
    };
    let Some(conf) = root.kid("Configuration") else {
        return fail(vec![format!("Error in file {path}: The node Configuration is missing.")]);
    };
    let mut shared = Shared::default();
    for s in conf.kid("SelectionSets").into_iter().flat_map(|s| s.all("SelectionSet")) {
        let l = s.kid("Types").map(|t| t.all("TypeName").map(|n| Rc::from(n.text.trim())).collect()).unwrap_or_default();
        shared.sets.push((s.val("Name").unwrap_or("").into(), l));
    }
    let controls = |x: &Xml| -> Vec<(String, Xml)> { x.kid("Controls").into_iter().flat_map(|c| c.all("Control")).filter_map(|c| Some((c.val("Name")?.to_string(), c.kid("CustomControl")?.clone()))).collect() };
    shared.controls = controls(conf);
    let (mut bad, mut views, mut defs) = (Vec::new(), Vec::new(), Vec::new());
    for (i, v) in conf.kid("ViewDefinitions").into_iter().flat_map(|v| v.all("View")).enumerate() {
        let place = format!("Error at XPath /Configuration/ViewDefinitions/View[{}] in file {path}: ", i + 1);
        let name: Rc<str> = v.val("Name").unwrap_or("").into();
        let types = v.kid("ViewSelectedBy").map(|b| selected(b, &shared)).unwrap_or_default();
        let missing = if v.kid("ViewSelectedBy").is_none() {
            Some("Node ViewSelectedBy is missing.".to_string())
        } else if name.is_empty() {
            Some("Node Name is missing.".into())
        } else {
            None
        };
        let r = match missing {
            Some(m) => Err(m),
            None => {
                let own = Shared { sets: shared.sets.clone(), controls: controls(v).into_iter().chain(shared.controls.iter().cloned()).collect() };
                compile(sh, v, &own)?
            }
        };
        match r {
            Ok((group, kind)) => {
                let t: Vec<&'static str> = types.iter().map(|t| leak(t)).collect();
                defs.push((name.clone(), ViewDef { types: Box::leak(t.into_boxed_slice()), group, kind }));
                views.push(Rc::new(View { name, types, node: v.clone(), id: new_id(sh)? }));
            }
            Err(m) => {
                bad.push(format!("{place}The view cannot be loaded."));
                bad.push(format!("{place}{m}"));
            }
        }
    }
    let t = sh.ext.get::<Views>("format-views");
    t.0.borrow_mut().extend(views);
    add_named_views(defs, first);
    if bad.is_empty() { Ok(Ok(())) } else { fail(bad) }
}

fn new_id(sh: &mut Shell) -> R<String> {
    let t = sh.resolve_type("System.Guid").unwrap_or(rsh_core::types::Ty::Object);
    Ok(sh.static_call(&Value::Type(Rc::new(t)), "NewGuid", &[])?.to_string_lossy())
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn selected(x: &Xml, s: &Shared) -> Vec<Rc<str>> {
    let mut o: Vec<Rc<str>> = Vec::new();
    for k in &x.kids {
        match k.name.as_str() {
            "TypeName" => o.push(k.text.trim().into()),
            "SelectionSetName" => o.extend(s.sets.iter().filter(|n| n.0 == k.text.trim()).flat_map(|n| n.1.iter().cloned())),
            _ => {}
        }
    }
    o
}

// ---- compiling views ------------------------------------------------------------------------

/// Source of a value: a property or a script, with an optional format string.
fn source(sh: &mut Shell, x: &Xml) -> R<Loaded<Option<Selector>>> {
    let (label, get) = if let Some(p) = x.val("PropertyName") {
        (Rc::from(p), SelGet::Name(p.into()))
    } else if let Some(t) = x.val("ScriptBlock") {
        match block_of(sh, t) {
            Ok(b) => (Rc::from(t), SelGet::Block(b)),
            Err(Flow::Throw(e)) => return Ok(Err(format!("Invalid script block \"{t}\": {}", e.message()))),
            Err(e) => return Err(e),
        }
    } else {
        return Ok(Ok(None));
    };
    Ok(Ok(Some(Selector { label, get, width: 0, align: Align::Left, format: x.val("FormatString").map(Rc::from) })))
}

/// Items for certain types; without types for all others.
struct Entry<T> {
    types: Vec<Rc<str>>,
    when: Option<Selector>,
    items: T,
}

fn entry<T>(sh: &mut Shell, x: &Xml, s: &Shared, items: T) -> R<Loaded<Entry<T>>> {
    let by = x.kid("EntrySelectedBy");
    let when = match by.and_then(|b| b.kid("SelectionCondition")) {
        Some(c) => ok!(source(sh, c)?),
        None => None,
    };
    let types = by.map(|b| selected(b, s)).unwrap_or_default();
    Ok(Ok(Entry { types, when, items }))
}

/// Index of the entry for an object: the closest type wins.
fn pick<T>(sh: &mut Shell, l: &[Entry<T>], v: &Value) -> R<usize> {
    for t in v.type_names() {
        if let Some(i) = l.iter().position(|e| e.types.iter().any(|x| x.eq_ignore_ascii_case(&t))) {
            return Ok(i);
        }
    }
    for (i, e) in l.iter().enumerate() {
        if let Some(w) = &e.when {
            if truthy(sh, w, v)? {
                return Ok(i);
            }
        }
    }
    Ok(l.iter().position(|e| e.types.is_empty() && e.when.is_none()).unwrap_or(0))
}

fn raw(sh: &mut Shell, s: &Selector, v: &Value) -> R<Value> {
    let r = match &s.get {
        SelGet::Name(n) => sh.try_member(v, n).map(|x| x.unwrap_or(Value::Null)),
        SelGet::Block(b) => sh.call_block_with(b, Some(v.clone()), &[]),
        SelGet::View(g) => return group_text(sh, v, *g).map(Value::string),
    };
    match r {
        Err(Flow::Throw(e)) => {
            sh.remember_error(&e);
            Ok(Value::Null)
        }
        r => r,
    }
}

fn truthy(sh: &mut Shell, s: &Selector, v: &Value) -> R<bool> {
    Ok(raw(sh, s, v)?.truthy())
}

type Compiled = (Option<(&'static str, Get)>, ViewKind);

fn compile(sh: &mut Shell, v: &Xml, s: &Shared) -> R<Loaded<Compiled>> {
    let group = match v.kid("GroupBy") {
        Some(g) => match ok!(source(sh, g)?) {
            Some(x) => {
                let label = format!("   {}: ", g.val("Label").unwrap_or(&x.label));
                let f: Compute = Rc::new(move |sh, v| x.eval_as(sh, v, false));
                Some((leak(&label), computed(f)))
            }
            None => None,
        },
        None => None,
    };
    let kind = if let Some(t) = v.kid("TableControl") {
        ok!(table(sh, t, s)?)
    } else if let Some(l) = v.kid("ListControl") {
        ok!(list(sh, l, s)?)
    } else if let Some(w) = v.kid("WideControl") {
        ok!(wide(sh, w, s)?)
    } else if let Some(c) = v.kid("CustomControl") {
        let c = Rc::new(ok!(custom(sh, c, s, 0)?));
        ViewKind::Custom(computed(Rc::new(move |sh, v| {
            let mut o = Text::default();
            render(sh, &c, v, &mut o)?;
            Ok((o.finish(), false))
        })))
    } else {
        return Ok(Err("The view has no control.".into()));
    };
    Ok(Ok((group, kind)))
}

fn table(sh: &mut Shell, t: &Xml, s: &Shared) -> R<Loaded<ViewKind>> {
    let mut rows = Vec::new();
    for r in t.kid("TableRowEntries").into_iter().flat_map(|r| r.all("TableRowEntry")) {
        let mut items = Vec::new();
        for i in r.kid("TableColumnItems").into_iter().flat_map(|c| c.all("TableColumnItem")) {
            items.push(ok!(source(sh, i)?));
        }
        rows.push(ok!(entry(sh, r, s, items)?));
    }
    if rows.is_empty() {
        return Ok(Err("Node TableRowEntries is missing.".into()));
    }
    let plain = rows.iter().position(|r| r.types.is_empty() && r.when.is_none()).unwrap_or(0);
    let heads: Vec<&Xml> = t.kid("TableHeaders").into_iter().flat_map(|h| h.all("TableColumnHeader")).collect();
    let n = if heads.is_empty() { rows[plain].items.len() } else { heads.len() };
    if let Some(r) = rows.iter().find(|r| r.items.len() != n) {
        return Ok(Err(format!("The number of header items = {n} does not match the default row item count = {}.", r.items.len())));
    }
    let rows = Rc::new(rows);
    let mut cols: Vec<ColDef> = Vec::new();
    for k in 0..n {
        let h = heads.get(k);
        let label = h.and_then(|h| h.val("Label")).map(String::from).or_else(|| rows[plain].items[k].as_ref().map(|s| s.label.to_string())).unwrap_or_default();
        let rows = rows.clone();
        let f: Compute = Rc::new(move |sh, v| {
            let i = pick(sh, &rows, v)?;
            match &rows[i].items[k] {
                Some(s) => s.eval_as(sh, v, false),
                None => Ok((String::new(), false)),
            }
        });
        let align = match h.and_then(|h| h.val("Alignment")).map(|a| a.to_ascii_lowercase()).as_deref() {
            Some("right") => Align::Right,
            Some("center") => Align::Center,
            _ => Align::Left,
        };
        let width = h.and_then(|h| h.val("Width")).and_then(|w| w.parse().ok()).unwrap_or(0);
        cols.push(ColDef { align, ..rcol(leak(&label), width, computed(f)) });
    }
    Ok(Ok(ViewKind::Table { cols: Box::leak(cols.into_boxed_slice()), autosize: flag(t, "AutoSize") }))
}

/// `<AutoSize/>` or `<AutoSize>true</AutoSize>`.
fn flag(x: &Xml, n: &str) -> bool {
    x.kid(n).is_some_and(|k| !k.text.trim().eq_ignore_ascii_case("false"))
}

fn list(sh: &mut Shell, l: &Xml, s: &Shared) -> R<Loaded<ViewKind>> {
    type Item = (String, Selector, Option<Selector>);
    let mut entries: Vec<Entry<Vec<Item>>> = Vec::new();
    for e in l.kid("ListEntries").into_iter().flat_map(|r| r.all("ListEntry")) {
        let mut items = Vec::new();
        for i in e.kid("ListItems").into_iter().flat_map(|c| c.all("ListItem")) {
            let Some(src) = ok!(source(sh, i)?) else { continue };
            let when = match i.kid("ItemSelectionCondition") {
                Some(c) => ok!(source(sh, c)?),
                None => None,
            };
            items.push((i.val("Label").map_or_else(|| src.label.to_string(), String::from), src, when));
        }
        entries.push(ok!(entry(sh, e, s, items)?));
    }
    if entries.iter().all(|e| e.items.is_empty()) {
        return Ok(Err("Node ListEntries is missing.".into()));
    }
    // One column list for all entries; items of other entries leave themselves out.
    let entries = Rc::new(entries);
    let mut cols = Vec::new();
    for i in 0..entries.len() {
        for k in 0..entries[i].items.len() {
            let e = entries.clone();
            let f: Compute = Rc::new(move |sh, v| {
                if pick(sh, &e, v)? != i {
                    return Ok((SKIP.into(), false));
                }
                let (_, s, when) = &e[i].items[k];
                match when {
                    Some(w) if !truthy(sh, w, v)? => Ok((SKIP.into(), false)),
                    _ => s.eval_as(sh, v, false),
                }
            });
            cols.push(ColDef { align: Align::Left, ..rcol(leak(&entries[i].items[k].0), 0, computed(f)) });
        }
    }
    Ok(Ok(ViewKind::List(Box::leak(cols.into_boxed_slice()))))
}

fn wide(sh: &mut Shell, w: &Xml, s: &Shared) -> R<Loaded<ViewKind>> {
    let mut entries = Vec::new();
    for e in w.kid("WideEntries").into_iter().flat_map(|r| r.all("WideEntry")) {
        let Some(src) = (match e.kid("WideItem") {
            Some(i) => ok!(source(sh, i)?),
            None => None,
        }) else {
            return Ok(Err("Node WideItem is missing.".into()));
        };
        entries.push(ok!(entry(sh, e, s, src)?));
    }
    if entries.is_empty() {
        return Ok(Err("Node WideEntries is missing.".into()));
    }
    let n = w.val("ColumnNumber").and_then(|n| n.parse().ok()).unwrap_or(0);
    let f: Compute = Rc::new(move |sh, v| {
        let i = pick(sh, &entries, v)?;
        entries[i].items.eval_as(sh, v, false)
    });
    Ok(Ok(ViewKind::Wide(n, computed(f))))
}

// ---- custom controls -----------------------------------------------------------------------------

enum Part {
    Text(String),
    NewLine(usize),
    /// Value, condition, control for the value, whether to walk through a collection.
    Value(Option<Selector>, Option<Selector>, Option<Rc<Custom>>, bool),
    Frame { left: usize, first: isize, parts: Vec<Part> },
}
type Custom = Vec<Entry<Vec<Part>>>;

fn custom(sh: &mut Shell, c: &Xml, s: &Shared, depth: usize) -> R<Loaded<Custom>> {
    if depth > 20 {
        return Ok(Err("Custom controls refer to each other.".into()));
    }
    let mut o = Vec::new();
    for e in c.kid("CustomEntries").into_iter().flat_map(|r| r.all("CustomEntry")) {
        let parts = match e.kid("CustomItem") {
            Some(i) => ok!(parts(sh, i, s, depth)?),
            None => vec![],
        };
        o.push(ok!(entry(sh, e, s, parts)?));
    }
    if o.is_empty() { Ok(Err("Node CustomEntries is missing.".into())) } else { Ok(Ok(o)) }
}

fn parts(sh: &mut Shell, x: &Xml, s: &Shared, depth: usize) -> R<Loaded<Vec<Part>>> {
    let mut o = Vec::new();
    for k in &x.kids {
        o.push(match k.name.as_str() {
            "Text" => Part::Text(k.text.clone()),
            "NewLine" => Part::NewLine(k.val("Count").or(Some(k.text.trim())).and_then(|n| n.parse().ok()).unwrap_or(1)),
            "Frame" => {
                let n = |n: &str| k.val(n).and_then(|t| t.parse::<isize>().ok()).unwrap_or(0);
                let inner = match k.kid("CustomItem") {
                    Some(i) => ok!(parts(sh, i, s, depth)?),
                    None => vec![],
                };
                Part::Frame { left: n("LeftIndent").max(0) as usize, first: n("FirstLineIndent") - n("FirstLineHanging"), parts: inner }
            }
            "ExpressionBinding" => {
                let when = match k.kid("ItemSelectionCondition") {
                    Some(c) => ok!(source(sh, c)?),
                    None => None,
                };
                let named = k.val("CustomControlName").and_then(|n| s.controls.iter().find(|c| c.0 == n)).map(|c| c.1.clone());
                let inner = match k.kid("CustomControl").cloned().or(named) {
                    Some(c) => Some(Rc::new(ok!(custom(sh, &c, s, depth + 1)?))),
                    None => None,
                };
                Part::Value(ok!(source(sh, k)?), when, inner, k.kid("EnumerateCollection").is_some())
            }
            _ => continue,
        });
    }
    Ok(Ok(o))
}

/// Lines of a custom view. The frame that holds the line break decides about
/// the indentation of the line in front of it.
#[derive(Default)]
struct Text {
    lines: Vec<String>,
    cur: String,
    /// Indentation of the frames, and of the next line on top of it.
    indent: usize,
    first: isize,
}

impl Text {
    fn push(&mut self, t: &str) {
        for (i, l) in t.split('\n').enumerate() {
            if i > 0 {
                self.end();
            }
            self.cur += l.trim_end_matches('\r');
        }
    }
    fn end(&mut self) {
        let n = (self.indent as isize + std::mem::take(&mut self.first)).max(0) as usize;
        let l = std::mem::take(&mut self.cur);
        self.lines.push(if l.is_empty() { l } else { " ".repeat(n) + &l });
    }
    fn finish(mut self) -> String {
        if !self.cur.is_empty() {
            (self.indent, self.first) = (0, 0);
            self.end();
        }
        self.lines.join("\n")
    }
}

fn render(sh: &mut Shell, c: &Custom, v: &Value, o: &mut Text) -> R<()> {
    let i = pick(sh, c, v)?;
    render_parts(sh, &c[i].items, v, o)
}

fn render_parts(sh: &mut Shell, l: &[Part], v: &Value, o: &mut Text) -> R<()> {
    for p in l {
        match p {
            Part::Text(t) => o.push(t),
            Part::NewLine(n) => (0..*n).for_each(|_| o.end()),
            Part::Frame { left, first, parts } => {
                let old = (o.indent, o.first);
                (o.indent, o.first) = (old.0 + left, *first);
                render_parts(sh, parts, v, o)?;
                (o.indent, o.first) = old;
            }
            Part::Value(src, when, inner, each) => {
                if let Some(w) = when {
                    if !truthy(sh, w, v)? {
                        continue;
                    }
                }
                let x = match src {
                    Some(s) if inner.is_none() && !*each => {
                        let t = s.eval_as(sh, v, false)?.0;
                        o.push(&t);
                        continue;
                    }
                    Some(s) => raw(sh, s, v)?,
                    None => v.clone(),
                };
                let items = if *each { x.enumerate().unwrap_or_else(|| vec![x.clone()]) } else { vec![x] };
                for x in items.iter().filter(|x| !x.is_null()) {
                    match inner {
                        Some(c) => render(sh, c, x, o)?,
                        None => {
                            let t = cell(sh, x)?;
                            o.push(&t);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// ---- Get- and Export-FormatData -----------------------------------------------------------------------

/// Name of a view that is part of the program.
pub fn builtin_name(d: &ViewDef) -> String {
    match d.types.first().copied().unwrap_or("") {
        "System.IO.FileInfo" | "System.IO.DirectoryInfo" => "children".into(),
        "System.Diagnostics.Process" => "process".into(),
        "System.ServiceProcess.ServiceController" => "service".into(),
        "System.Management.Automation.CommandInfo" | "System.Management.Automation.AliasInfo" | "System.Management.Automation.CmdletInfo" | "System.Management.Automation.FunctionInfo" if matches!(d.kind, ViewKind::Table { .. }) => "CommandInfo".into(),
        t => t.into(),
    }
}

/// Description of a view written in code. Computed columns name the property
/// of their label, as there is no script for them.
fn describe(d: &ViewDef) -> Xml {
    let src = |label: &str, g: Get| {
        let p = if let Get::P(p) = g { p } else { label.trim() };
        Xml::leaf("PropertyName", p)
    };
    let mut kids = vec![Xml::leaf("Name", &builtin_name(d)), Xml::new("ViewSelectedBy", d.types.iter().map(|t| Xml::leaf("TypeName", t)).collect())];
    if let Some((l, g)) = d.group {
        let l = l.trim().trim_end_matches(':');
        kids.push(Xml::new("GroupBy", vec![src(l, g), Xml::leaf("Label", l)]));
    }
    kids.push(match &d.kind {
        ViewKind::Table { cols, autosize } => {
            let head = cols.iter().map(|c| {
                let mut k = vec![Xml::leaf("Label", c.label)];
                if c.width > 0 {
                    k.push(Xml::leaf("Width", &c.width.to_string()));
                }
                k.push(Xml::leaf("Alignment", if c.align == Align::Right { "Right" } else { "Left" }));
                Xml::new("TableColumnHeader", k)
            });
            let items = cols.iter().map(|c| Xml::new("TableColumnItem", vec![src(c.label, c.get)]));
            let mut k = Vec::new();
            if *autosize {
                k.push(Xml::leaf("AutoSize", ""));
            }
            k.push(Xml::new("TableHeaders", head.collect()));
            k.push(Xml::new("TableRowEntries", vec![Xml::new("TableRowEntry", vec![Xml::new("TableColumnItems", items.collect())])]));
            Xml::new("TableControl", k)
        }
        ViewKind::List(cols) => {
            let items = cols.iter().map(|c| Xml::new("ListItem", vec![Xml::leaf("Label", c.label), src(c.label, c.get)]));
            Xml::new("ListControl", vec![Xml::new("ListEntries", vec![Xml::new("ListEntry", vec![Xml::new("ListItems", items.collect())])])])
        }
        ViewKind::Wide(n, g) => Xml::new("WideControl", vec![Xml::leaf("ColumnNumber", &n.to_string()), Xml::new("WideEntries", vec![Xml::new("WideEntry", vec![Xml::new("WideItem", vec![src("Name", *g)])])])]),
        _ => Xml::new("CustomControl", vec![Xml::new("CustomEntries", vec![Xml::new("CustomEntry", vec![Xml::new("CustomItem", vec![Xml::new("ExpressionBinding", vec![Xml::leaf("ScriptBlock", "$_.ToString()")])])])])]),
    });
    Xml::new("View", kids)
}

/// Loaded views first, then those of the program.
fn known(sh: &mut Shell) -> R<Vec<Rc<View>>> {
    let t = sh.ext.get::<Views>("format-views");
    if !t.0.borrow().iter().any(|v| v.id.starts_with('b')) {
        for (name, d) in all_views() {
            if name.is_none() && !d.types.is_empty() {
                let id = format!("b{}", new_id(sh)?);
                t.0.borrow_mut().push(Rc::new(View { name: builtin_name(d).into(), types: d.types.iter().map(|t| Rc::from(*t)).collect(), node: describe(d), id }));
            }
        }
    }
    let l = t.0.borrow().clone();
    Ok(l)
}

fn list_value(l: Vec<Value>) -> Value {
    Value::array(l)
}

fn display(x: &Xml) -> Value {
    let (k, t) = match (x.val("PropertyName"), x.val("ScriptBlock")) {
        (Some(p), _) => ("Property", p),
        (_, Some(s)) => ("ScriptBlock", s),
        _ => ("Property", ""),
    };
    obj(&format!("{NS}DisplayEntry"), [("ValueType", enum_value("System.Management.Automation.DisplayEntryValueType", k)), ("Value", Value::str(t)), ("ToString", Value::str(t))])
}

fn alignment(x: Option<&str>) -> Value {
    enum_value("System.Management.Automation.Alignment", x.unwrap_or("Undefined"))
}

fn by(x: &Xml) -> Value {
    match x.kid("EntrySelectedBy") {
        Some(b) => obj(&format!("{NS}EntrySelectedBy"), [
            ("TypeNames", list_value(b.all("TypeName").map(|t| Value::str(t.text.trim())).collect())),
            ("SelectionCondition", b.kid("SelectionCondition").map_or(Value::Null, display)),
        ]),
        None => Value::Null,
    }
}

fn control(view: &Xml) -> Value {
    let fmt = |x: &Xml| x.val("FormatString").map_or(Value::Null, Value::str);
    let group = view.kid("GroupBy").map_or(Value::Null, |g| obj(&format!("{NS}PSControlGroupBy"), [("Expression", display(g)), ("Label", g.val("Label").map_or(Value::Null, Value::str)), ("CustomControl", Value::Null)]));
    let band = ("OutOfBand", Value::Bool(flag(view, "OutOfBand")));
    if let Some(t) = view.kid("TableControl") {
        let heads = t.kid("TableHeaders").into_iter().flat_map(|h| h.all("TableColumnHeader")).map(|h| {
            obj(&format!("{NS}TableControlColumnHeader"), [("Label", h.val("Label").map_or(Value::Null, Value::str)), ("Alignment", alignment(h.val("Alignment"))), ("Width", Value::Int(h.val("Width").and_then(|w| w.parse().ok()).unwrap_or(0)))])
        });
        let rows = t.kid("TableRowEntries").into_iter().flat_map(|r| r.all("TableRowEntry")).map(|r| {
            let c = r.kid("TableColumnItems").into_iter().flat_map(|c| c.all("TableColumnItem")).map(|c| obj(&format!("{NS}TableControlColumn"), [("Alignment", alignment(c.val("Alignment"))), ("DisplayEntry", display(c)), ("FormatString", fmt(c))]));
            obj(&format!("{NS}TableControlRow"), [("Columns", list_value(c.collect())), ("SelectedBy", by(r)), ("Wrap", Value::Bool(flag(r, "Wrap")))])
        });
        return obj(&format!("{NS}TableControl"), [("Headers", list_value(heads.collect())), ("Rows", list_value(rows.collect())), ("AutoSize", Value::Bool(flag(t, "AutoSize"))), ("HideTableHeaders", Value::Bool(flag(t, "HideTableHeaders"))), ("GroupBy", group), band]);
    }
    if let Some(l) = view.kid("ListControl") {
        let e = l.kid("ListEntries").into_iter().flat_map(|r| r.all("ListEntry")).map(|e| {
            let i = e.kid("ListItems").into_iter().flat_map(|c| c.all("ListItem")).map(|i| {
                obj(&format!("{NS}ListControlEntryItem"), [("Label", i.val("Label").map_or(Value::Null, Value::str)), ("DisplayEntry", display(i)), ("ItemSelectionCondition", i.kid("ItemSelectionCondition").map_or(Value::Null, display)), ("FormatString", fmt(i))])
            });
            obj(&format!("{NS}ListControlEntry"), [("Items", list_value(i.collect())), ("EntrySelectedBy", by(e))])
        });
        return obj(&format!("{NS}ListControl"), [("Entries", list_value(e.collect())), ("GroupBy", group), band]);
    }
    if let Some(w) = view.kid("WideControl") {
        let e = w.kid("WideEntries").into_iter().flat_map(|r| r.all("WideEntry")).map(|e| {
            let i = e.kid("WideItem").cloned().unwrap_or_default();
            obj(&format!("{NS}WideControlEntryItem"), [("DisplayEntry", display(&i)), ("EntrySelectedBy", by(e)), ("FormatString", fmt(&i))])
        });
        return obj(&format!("{NS}WideControl"), [("Entries", list_value(e.collect())), ("AutoSize", Value::Bool(flag(w, "AutoSize"))), ("Columns", Value::UInt(w.val("ColumnNumber").and_then(|n| n.parse().ok()).unwrap_or(0))), ("GroupBy", group), band]);
    }
    let e = view.at("CustomControl/CustomEntries").into_iter().flat_map(|r| r.all("CustomEntry")).map(|e| obj(&format!("{NS}CustomControlEntry"), [("SelectedBy", by(e)), ("CustomItems", Value::array(vec![]))]));
    obj(&format!("{NS}CustomControl"), [("Entries", list_value(e.collect())), ("GroupBy", group), band])
}

fn get(cx: &mut Cx) -> R<()> {
    let want: Vec<Wildcard> = cx.args.strs("TypeName").iter().map(|w| Wildcard::new(w, true)).collect();
    let mut groups: Vec<(Vec<Rc<str>>, Vec<Rc<View>>)> = Vec::new();
    for v in known(cx.sh)? {
        if !want.is_empty() && !v.types.iter().any(|t| want.iter().any(|w| w.is_match(t))) {
            continue;
        }
        match groups.iter_mut().find(|g| g.0 == v.types) {
            Some(g) => g.1.push(v),
            None => groups.push((v.types.clone(), vec![v])),
        }
    }
    for (types, views) in groups {
        let l = views.iter().map(|v| obj(&format!("{NS}FormatViewDefinition"), [("Name", Value::Str(v.name.clone())), ("Control", control(&v.node)), ("ToString", Value::Str(v.name.clone())), ("InstanceId", Value::str(&v.id))]));
        let v = obj(&format!("{NS}ExtendedTypeDefinition"), [
            ("TypeNames", list_value(types.iter().cloned().map(Value::Str).collect())),
            ("FormatViewDefinition", list_value(l.collect())),
            ("TypeName", types.first().cloned().map_or(Value::Null, Value::Str)),
            ("ToString", types.first().cloned().map_or(Value::Null, Value::Str)),
        ]);
        cx.write(v)?;
    }
    Ok(())
}

/// Leaves out items with scripts.
fn without_scripts(x: &Xml) -> Xml {
    Xml { name: x.name.clone(), text: x.text.clone(), kids: x.kids.iter().filter(|k| k.name != "ScriptBlock").map(without_scripts).collect() }
}

fn export(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let p = cx.str("Path").or_else(|| cx.str("LiteralPath")).unwrap_or_default();
    let path = cx.sh.resolve_fs_path(&p);
    let old = std::fs::metadata(&path).ok();
    if old.is_some() && cx.switch("NoClobber") {
        return throw("System.IO.IOException", format!("The file '{path}' already exists."), "NoClobber", "ResourceExists", Value::string(path));
    }
    let l = known(cx.sh)?;
    let mut views = Vec::new();
    for d in items {
        for v in cx.sh.get_member(&d, "FormatViewDefinition")?.to_vec() {
            let id = cx.sh.get_member(&v, "InstanceId")?.to_str();
            if let Some(v) = l.iter().find(|x| *x.id == *id) {
                views.push(if cx.switch("IncludeScriptBlock") { v.node.clone() } else { without_scripts(&v.node) });
            }
        }
    }
    let mut o = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n");
    Xml::new("Configuration", vec![Xml::new("ViewDefinitions", views)]).write(0, &mut o);
    crate::variables::write_file(&path, o.trim_end().as_bytes(), false, cx.switch("Force"))
}

/// The view of a Format command's `-View`, or the error that there is none.
pub fn named(cx: &mut Cx, v: &Value, what: &str, kind: fn(&ViewKind) -> bool) -> R<Option<&'static ViewDef>> {
    let Some(name) = cx.str("View") else { return Ok(None) };
    if cx.args.has("Property") {
        return throw("System.IO.InvalidDataException", "Cmdlet parameters View and Property are mutually exclusive.", "FormatCannotSpecifyViewAndProperty", "InvalidArgument", Value::Null);
    }
    let types = v.type_names();
    let fits: Vec<(String, &'static ViewDef)> = all_views().into_iter().filter(|(_, d)| kind(&d.kind) && types.iter().any(|t| d.types.iter().any(|x| x.eq_ignore_ascii_case(t)))).map(|(n, d)| (n.map_or_else(|| builtin_name(d), |n| n.to_string()), d)).collect();
    if let Some(f) = fits.iter().find(|f| f.0.eq_ignore_ascii_case(&name)) {
        return Ok(Some(f.1));
    }
    let mut names: Vec<&str> = Vec::new();
    for f in &fits {
        if !names.contains(&f.0.as_str()) {
            names.push(&f.0);
        }
    }
    let m = if names.is_empty() {
        format!("The view name {name} cannot be found. There are no existing {what} views for {} objects.", v.unwrap_base().type_name())
    } else {
        format!("The view name {name} cannot be found. Specify one of the following {what} views and try again: {}.", names.join(", "))
    };
    throw("System.Management.Automation.PipelineStoppedException", m, "FormatViewNotFound", "ObjectNotFound", Value::Str(name))
}
