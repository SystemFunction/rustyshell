//! Turns objects into text: default views, tables, lists and error display.

use crate::culture::current;
use crate::error::ErrorRecord;
use crate::host::{char_width, display_width, strip_ansi, style, RESET, ST_ACCENT, ST_CUSTOM, ST_DIRECTORY, ST_ERROR, ST_ERROR_ACCENT, ST_EXE, ST_HEADER, ST_LINK};
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::value::*;
use std::cell::RefCell;
use std::rc::Rc;

pub type Emit<'a> = &'a mut dyn FnMut(&str);


#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    /// Numbers right, everything else left.
    Auto,
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy)]
pub enum Get {
    P(&'static str),
    F(fn(&mut Shell, &Value) -> R<String>),
    /// Made by [`computed`].
    X(usize),
}

/// Text of an item that a list leaves out for this object.
pub const SKIP: &str = "\0";

/// Text of a value and whether it belongs on the right side of a column.
pub type Compute = Rc<dyn Fn(&mut Shell, &Value) -> R<(String, bool)>>;

pub struct ColDef {
    pub label: &'static str,
    /// 0 shares the remaining width.
    pub width: usize,
    pub align: Align,
    pub get: Get,
}
pub const fn col(label: &'static str, width: usize, get: Get) -> ColDef {
    ColDef { label, width, align: Align::Left, get }
}
pub const fn rcol(label: &'static str, width: usize, get: Get) -> ColDef {
    ColDef { label, width, align: Align::Right, get }
}

pub enum ViewKind {
    Table { cols: &'static [ColDef], autosize: bool },
    /// A table that shows every line of its cells.
    Wrapped(&'static [ColDef]),
    List(&'static [ColDef]),
    /// One or more complete lines per object, set off by blank lines.
    Text(fn(&mut Shell, &Value) -> R<String>),
    /// Lines without any spacing.
    Line(fn(&mut Shell, &Value) -> R<String>),
    /// Like `Text`, from format data loaded at run time.
    Custom(Get),
    /// One cell per object, this many side by side (0 for the default).
    Wide(usize, Get),
}

pub struct ViewDef {
    pub types: &'static [&'static str],
    pub group: Option<(&'static str, Get)>,
    pub kind: ViewKind,
}

thread_local! {
    /// Lists and running text are not wrapped: `Out-String` without `-Width`.
    static WIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Output goes to the screen.
    static HOST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VIEWS: RefCell<Vec<&'static ViewDef>> = RefCell::new(BUILTIN.iter().collect());
    /// Views from format files and their names.
    static NAMED: RefCell<Vec<(Rc<str>, &'static ViewDef)>> = const { RefCell::new(Vec::new()) };
    static COMPUTED: RefCell<Vec<Compute>> = const { RefCell::new(Vec::new()) };
}

/// Every view with its name, if it has one.
pub fn all_views() -> Vec<(Option<Rc<str>>, &'static ViewDef)> {
    let named = named_views(None);
    VIEWS.with(|t| t.borrow().iter().map(|d| (named.iter().find(|n| std::ptr::eq(n.1, *d)).map(|n| n.0.clone()), *d)).collect())
}

/// Column source that runs a closure.
pub fn computed(f: Compute) -> Get {
    COMPUTED.with(|t| {
        let mut t = t.borrow_mut();
        t.push(f);
        Get::X(t.len() - 1)
    })
}

/// Adds views loaded at run time, in front of all others or behind them.
pub fn add_named_views(l: Vec<(Rc<str>, ViewDef)>, first: bool) {
    let l: Vec<(Rc<str>, &'static ViewDef)> = l.into_iter().map(|(n, d)| (n, &*Box::leak(Box::new(d)))).collect();
    VIEWS.with(|t| {
        let mut t = t.borrow_mut();
        let at = if first { 0 } else { t.len() };
        t.splice(at..at, l.iter().map(|x| x.1));
    });
    NAMED.with(|t| t.borrow_mut().extend(l));
}

/// A view by its name; `None` for the name matches all.
pub fn named_views(name: Option<&str>) -> Vec<(Rc<str>, &'static ViewDef)> {
    NAMED.with(|t| t.borrow().iter().filter(|x| name.is_none_or(|n| x.0.eq_ignore_ascii_case(n))).cloned().collect())
}

/// Adds default views; later registrations win.
pub fn register_views(v: &'static [ViewDef]) {
    VIEWS.with(|t| {
        let mut t = t.borrow_mut();
        for x in v {
            t.insert(0, x);
        }
    });
}

/// Adds list layouts for `Format-List` of types whose default is a table.
pub fn register_list_views(v: &'static [ViewDef]) {
    VIEWS.with(|t| t.borrow_mut().extend(v));
}

/// Width for text that wraps, as opposed to tables.
pub fn text_width(sh: &Shell) -> usize {
    if WIDE.get() { usize::MAX / 4 } else { sh.host.width() }
}

fn find_list(types: &[Rc<str>]) -> Option<&'static ViewDef> {
    find_kind(types, |k| matches!(k, ViewKind::List(c) if !c.is_empty()))
}

/// First view of some kind for the most derived type that has one.
pub fn find_kind(types: &[Rc<str>], kind: impl Fn(&ViewKind) -> bool) -> Option<&'static ViewDef> {
    VIEWS.with(|t| {
        let t = t.borrow();
        types.iter().find_map(|n| {
            let n = n.strip_prefix("Deserialized.").unwrap_or(n);
            t.iter().find(|d| kind(&d.kind) && d.types.iter().any(|x| x.eq_ignore_ascii_case(n))).copied()
        })
    })
}

fn find_view(types: &[Rc<str>]) -> Option<&'static ViewDef> {
    VIEWS.with(|t| {
        let t = t.borrow();
        types.iter().find_map(|n| {
            let n = n.strip_prefix("Deserialized.").unwrap_or(n);
            t.iter().find(|d| d.types.iter().any(|x| x.eq_ignore_ascii_case(n))).copied()
        })
    })
}

fn date_time(d: &crate::datetime::DateTime) -> String {
    let c = current();
    format!("{:>10} {:>8}", crate::datetime::format(d, "d", &c), crate::datetime::format(d, "t", &c))
}

fn prop_str(sh: &mut Shell, v: &Value, n: &str) -> R<String> {
    let p = sh.get_member(v, n)?;
    cell(sh, &p)
}

static BUILTIN: &[ViewDef] = &[
    ViewDef {
        types: &["System.IO.FileInfo", "System.IO.DirectoryInfo"],
        group: Some(("    Directory: ", Get::F(|sh, v| {
            let p = sh.get_member(v, "PSParentPath")?.to_str();
            Ok(p.rsplit_once("::").map_or(p.to_string(), |x| x.1.to_string()))
        }))),
        kind: ViewKind::Table { autosize: false, cols: &[
            col("Mode", 7, Get::P("ModeWithoutHardLink")),
            rcol("LastWriteTime", 26, Get::F(|sh, v| Ok(match sh.get_member(v, "LastWriteTime")? { Value::Date(d) => date_time(&d), v => v.to_string_lossy() }))),
            rcol("Length", 14, Get::F(|sh, v| if &*v.type_name() == "System.IO.DirectoryInfo" { Ok(String::new()) } else { prop_str(sh, v, "Length") })),
            col("Name", 0, Get::F(|sh, v| {
                let n = sh.get_member(v, "Name")?.to_string_lossy();
                let t = match sh.try_member(v, "LinkTarget")? { Some(t) if !t.is_null() => format!(" -> {}", t.to_str()), _ => String::new() };
                Ok(match file_color(sh, v, &n) { Some(c) => format!("{c}{n}{RESET}{t}"), None => format!("{n}{t}") })
            })),
        ] },
    },
    ViewDef {
        types: &["System.Diagnostics.Process"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            rcol("NPM(K)", 7, Get::F(|sh, v| scaled(sh, v, "NonpagedSystemMemorySize64", 1024.0, "N0"))),
            rcol("PM(M)", 8, Get::F(|sh, v| scaled(sh, v, "PagedMemorySize64", 1048576.0, "N2"))),
            rcol("WS(M)", 10, Get::F(|sh, v| scaled(sh, v, "WorkingSet64", 1048576.0, "N2"))),
            rcol("CPU(s)", 10, Get::F(|sh, v| scaled(sh, v, "CPU", 1.0, "N2"))),
            rcol("Id", 7, Get::P("Id")),
            rcol("SI", 3, Get::P("SI")),
            col("ProcessName", 0, Get::P("ProcessName")),
        ] },
    },
    ViewDef {
        types: &["System.Version"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Major", 6, Get::P("Major")), col("Minor", 6, Get::P("Minor")), col("Build", 6, Get::P("Build")), col("Revision", 8, Get::P("Revision"))] },
    },
    ViewDef {
        types: &["System.ServiceProcess.ServiceController"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Status", 8, Get::P("Status")), col("Name", 18, Get::P("Name")), col("DisplayName", 38, Get::P("DisplayName"))] },
    },
    ViewDef {
        types: &["System.Collections.DictionaryEntry"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Name", 30, Get::P("Key")), col("Value", 0, Get::P("Value"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.PSVariable"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Name", 30, Get::P("Name")), col("Value", 0, Get::P("Value"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.CommandInfo", "System.Management.Automation.AliasInfo", "System.Management.Automation.ApplicationInfo", "System.Management.Automation.CmdletInfo", "System.Management.Automation.ExternalScriptInfo", "System.Management.Automation.FunctionInfo", "System.Management.Automation.FilterInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("CommandType", 15, Get::P("CommandType")),
            col("Name", 50, Get::F(|sh, v| {
                let n = prop_str(sh, v, "Name")?;
                if &*v.type_name() == "System.Management.Automation.AliasInfo" { Ok(format!("{n} -> {}", prop_str(sh, v, "Definition")?)) } else { Ok(n) }
            })),
            col("Version", 10, Get::P("Version")),
            col("Source", 0, Get::P("Source")),
        ] },
    },
    ViewDef {
        types: &["System.Management.Automation.PSDriveInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("Name", 10, Get::P("Name")),
            rcol("Used (GB)", 13, Get::F(|sh, v| if sh.get_member(v, "Used")?.is_null() { Ok(String::new()) } else { scaled(sh, v, "Used", 1073741824.0, "###0.00") })),
            rcol("Free (GB)", 13, Get::F(|sh, v| if sh.get_member(v, "Free")?.is_null() { Ok(String::new()) } else { scaled(sh, v, "Free", 1073741824.0, "###0.00") })),
            col("Provider", 13, Get::P("ProviderName")),
            col("Root", 35, Get::P("DisplayRootOrRoot")),
            rcol("CurrentLocation", 0, Get::P("CurrentLocation")),
        ] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.GroupInfoNoElement"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[rcol("Count", 5, Get::P("Count")), col("Name", 25, Get::P("Name"))] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.GroupInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[rcol("Count", 5, Get::P("Count")), col("Name", 25, Get::P("Name")), col("Group", 0, Get::P("Group"))] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.MemberDefinition"],
        group: Some(("   TypeName: ", Get::P("TypeName"))),
        kind: ViewKind::Table { autosize: true, cols: &[col("Name", 0, Get::P("Name")), col("MemberType", 0, Get::P("MemberType")), col("Definition", 0, Get::P("Definition"))] },
    },
    ViewDef {
        types: &["System.RuntimeType"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("IsPublic", 8, Get::P("IsPublic")), col("IsSerial", 8, Get::P("IsSerial")), col("Name", 40, Get::P("Name")), col("BaseType", 0, Get::P("BaseType")),
        ] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.HistoryInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[rcol("Id", 4, Get::P("Id")), rcol("Duration", 12, Get::F(|sh, v| Ok(match sh.get_member(v, "Duration")? { Value::Span(t) if t < 3600 * crate::datetime::TICKS_SEC => format!("{}.{:03}", t / crate::datetime::TICKS_SEC, t / 10_000 % 1000), v => v.to_string_lossy() }))), col("CommandLine", 0, Get::P("CommandLine"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.Job"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("Id", 6, Get::P("Id")), col("Name", 15, Get::P("Name")), col("PSJobTypeName", 15, Get::P("PSJobTypeName")), col("State", 13, Get::P("State")),
            col("HasMoreData", 15, Get::P("HasMoreData")), col("Location", 20, Get::P("Location")), col("Command", 25, Get::P("Command")),
        ] },
    },
    ViewDef {
        types: &["System.Management.Automation.PSModuleInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("ModuleType", 10, Get::P("ModuleType")), col("Version", 10, Get::P("Version")), col("PreRelease", 10, Get::P("Prerelease")), col("Name", 35, Get::P("Name")),
            col("ExportedCommands", 0, Get::F(|sh, v| {
                let c = sh.get_member(v, "ExportedCommands")?;
                Ok(match c { Value::Hash(h) => format!("{{{}}}", h.keys().iter().take(6).map(|k| k.to_string_lossy()).collect::<Vec<_>>().join(", ") + if h.len() > 6 { "…" } else { "" }), v => v.to_string_lossy() })
            })),
        ] },
    },
    ViewDef {
        types: &["System.Management.Automation.PSProviderInfo", "System.Management.Automation.ProviderInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Name", 20, Get::P("Name")), col("Capabilities", 35, Get::P("Capabilities")), col("Drives", 0, Get::P("Drives"))] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.FileHashInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Algorithm", 15, Get::P("Algorithm")), col("Hash", 70, Get::P("Hash")), col("Path", 0, Get::P("Path"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.CallStackFrame"],
        group: None,
        kind: ViewKind::Table { autosize: true, cols: &[col("Command", 0, Get::P("Command")), col("Arguments", 0, Get::P("Arguments")), col("Location", 0, Get::P("Location"))] },
    },
    ViewDef {
        types: &["System.Management.Automation.SemanticVersion"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("Major", 6, Get::P("Major")), col("Minor", 6, Get::P("Minor")), col("Patch", 6, Get::P("Patch")), col("PreReleaseLabel", 15, Get::P("PreReleaseLabel")), col("BuildLabel", 10, Get::P("BuildLabel"))] },
    },
    ViewDef {
        types: &["System.TimeSpan"],
        group: None,
        kind: ViewKind::List(&[
            col("Days", 0, Get::P("Days")), col("Hours", 0, Get::P("Hours")), col("Minutes", 0, Get::P("Minutes")), col("Seconds", 0, Get::P("Seconds")), col("Milliseconds", 0, Get::P("Milliseconds")), col("Ticks", 0, Get::P("Ticks")),
            col("TotalDays", 0, Get::P("TotalDays")), col("TotalHours", 0, Get::P("TotalHours")), col("TotalMinutes", 0, Get::P("TotalMinutes")), col("TotalSeconds", 0, Get::P("TotalSeconds")), col("TotalMilliseconds", 0, Get::P("TotalMilliseconds")),
        ]),
    },
    ViewDef { types: &["System.Management.Automation.WarningRecord", "System.Management.Automation.VerboseRecord", "System.Management.Automation.DebugRecord"], group: None, kind: ViewKind::Line(|sh, v| {
            if !HOST.get() || sh.try_member(v, "WriteStream")?.is_none() {
                return prop_str(sh, v, "Message");
            }
            let t = v.type_name();
            let k = t.rsplit('.').next().unwrap_or("").trim_end_matches("Record").to_uppercase();
            Ok(format!("{k}: {}", prop_str(sh, v, "Message")?))
        }) },
    ViewDef { types: &["System.Management.Automation.InformationRecord"], group: None, kind: ViewKind::Line(|sh, v| prop_str(sh, v, "MessageData")) },
];

pub fn scaled(sh: &mut Shell, v: &Value, p: &str, by: f64, f: &str) -> R<String> {
    let x = sh.get_member(v, p)?;
    Ok(match crate::num::to_f64(&x) {
        Some(d) if !x.is_null() => crate::fmtstr::format_value(&Value::Double(d / by), f, &current()).unwrap().unwrap_or_default(),
        _ => if f == "N2" { crate::fmtstr::format_value(&Value::Double(0.0), f, &current()).unwrap().unwrap_or_default() } else { "0".into() },
    })
}

fn file_color(sh: &Shell, v: &Value, name: &str) -> Option<Rc<str>> {
    if !sh.host.colors() {
        return None;
    }
    let Value::Native(n) = v else { return None };
    if n.get("LinkTarget").is_some_and(|t| !t.is_null()) {
        return Some(style().get(ST_LINK));
    }
    if &*n.type_name() == "System.IO.DirectoryInfo" {
        return Some(style().get(ST_DIRECTORY));
    }
    let ext = &name[name.rfind('.')?..];
    let st = style();
    if let Some(e) = st.ext.borrow().iter().find(|e| e.0.eq_ignore_ascii_case(ext)) {
        return Some(e.1.clone());
    }
    [".exe", ".com", ".bat", ".cmd"].iter().any(|e| e.eq_ignore_ascii_case(ext)).then(|| st.get(ST_EXE))
}

// ---- values as text -----------------------------------------------------------

/// Entry of a hashtable, or of a generic dictionary when `pair` is set.
fn entry(k: Value, v: Value, pair: bool) -> Value {
    if pair {
        obj("System.Collections.Generic.KeyValuePair`2", [("Key", k), ("Value", v)])
    } else {
        obj("System.Collections.DictionaryEntry", [("Name", k.clone()), ("Key", k), ("Value", v)])
    }
}

/// Text of a property value inside a table or list.
pub fn cell(sh: &mut Shell, v: &Value) -> R<String> {
    let limit = sh.get_var("FormatEnumerationLimit").and_then(|v| v.as_i64()).unwrap_or(4);
    cell_n(sh, v, limit)
}

fn cell_n(sh: &mut Shell, v: &Value, limit: i64) -> R<String> {
    Ok(match v {
        Value::Null | Value::Empty => String::new(),
        Value::Str(s) => s.to_string(),
        Value::Double(_) | Value::Single(_) => localized(&v.to_string_lossy()),
        Value::Decimal(_) | Value::Date(_) => crate::fmtstr::format_value(v, "", &current()).unwrap().unwrap_or_default(),
        v if v.as_entries().is_some() || matches!(v, Value::Hash(_)) => {
            let e = match v {
                Value::Hash(h) => h.entries(),
                v => v.as_entries().unwrap_or_default(),
            };
            let mut p = Vec::new();
            for (k, x) in e.iter().take(if limit < 0 { usize::MAX } else { limit as usize }) {
                let t = if let Value::Array(_) = x { x.type_name() } else { sh.to_text(x)? };
                p.push(format!("[{}, {t}]", k.to_str()));
            }
            if limit >= 0 && e.len() > limit as usize {
                format!("{{{}…}}", p.join(", "))
            } else {
                format!("{{{}}}", p.join(", "))
            }
        }
        v => match if matches!(v, Value::Native(n) if n.foreign()) { None } else { v.enumerate() } {
            Some(items) => {
                let mut p = Vec::new();
                for x in items.iter().take(if limit < 0 { usize::MAX } else { limit as usize }) {
                    p.push(match x {
                        Value::Double(_) => cell_n(sh, x, limit)?,
                        Value::Hash(_) => x.type_name().to_string(),
                        Value::Null | Value::Empty => "$null".into(),
                        // Without a text of their own, objects in lists show their name.
                        Value::Native(n) if matches!(&*x.type_name(), "System.Text.RegularExpressions.Match" | "System.Text.RegularExpressions.Group") => n.0.obj.get("Name").map_or_else(String::new, |n| n.to_string_lossy()),
                        x => element_text(sh, x)?,
                    });
                }
                if limit >= 0 && items.len() > limit as usize {
                    format!("{{{}…}}", p.join(", "))
                } else {
                    format!("{{{}}}", p.join(", "))
                }
            }
            None => own_text(sh, v)?,
        },
    })
}

/// Objects in a collection that have no text of their own show the property
/// that names them.
fn element_text(sh: &mut Shell, v: &Value) -> R<String> {
    let t = own_text(sh, v)?;
    if !matches!(v, Value::Obj(_) | Value::Native(_)) || t != *v.type_name() {
        return Ok(t);
    }
    let names = sh.prop_names(v)?;
    let ends = |s: &str| names.iter().find(|n| n.len() >= s.len() && n.is_char_boundary(n.len() - s.len()) && n[n.len() - s.len()..].eq_ignore_ascii_case(s));
    let exact = |s: &str| names.iter().find(|n| n.eq_ignore_ascii_case(s));
    match exact("Name").or_else(|| exact("Id")).or_else(|| exact("Key")).or_else(|| ends("Key")).or_else(|| ends("Name")).or_else(|| ends("Id")).cloned() {
        Some(n) => {
            let x = sh.get_member(v, &n)?;
            own_text(sh, &x)
        }
        None => Ok(t),
    }
}

fn own_text(sh: &mut Shell, v: &Value) -> R<String> {
    if let Value::Native(n) = v {
        if let Some(t) = n.cell_text() {
            return Ok(t);
        }
    }
    match v {
        // Dates and numbers inside custom objects follow the culture.
        Value::Obj(o) if o.is_custom() && o.lists_members() && o.members.borrow().get("ToString").is_none() => Ok(o.custom_text(|v| match v {
            Value::Date(_) | Value::Decimal(_) => crate::fmtstr::format_value(v, "", &current()).and_then(|r| r.ok()).unwrap_or_default(),
            Value::Double(_) | Value::Single(_) => localized(&v.to_string_lossy()),
            v => v.to_string_lossy(),
        })),
        v => Ok(sh.to_text(v)?.to_string()),
    }
}

fn localized(s: &str) -> String {
    let c = current();
    if c.decimal == "." { s.to_string() } else { s.replace('.', &c.decimal) }
}

/// Table cells show fractional numbers with the culture's decimal places.
fn table_cell(sh: &mut Shell, v: &Value) -> R<String> {
    match v {
        Value::Double(_) | Value::Single(_) | Value::Decimal(_) => Ok(crate::fmtstr::format_value(v, "F", &current()).and_then(|r| r.ok()).unwrap_or_default()),
        v => cell(sh, v),
    }
}

/// Types aligned to the right in generated tables.
fn right_aligned(v: &Value) -> bool {
    v.is_number() || matches!(v, Value::Char(_) | Value::Bool(_) | Value::Enum(..) | Value::Big(_)) || v.as_native::<crate::dotnet::Secure>().is_some()
}

/// Text of a scalar written directly to the output.
pub fn scalar_text(sh: &mut Shell, v: &Value) -> R<Option<String>> {
    Ok(Some(match v {
        Value::Str(s) => s.to_string(),
        Value::Null | Value::Empty => String::new(),
        Value::Date(d) => crate::datetime::format(d, "F", &current()),
        Value::Double(_) | Value::Single(_) => localized(&v.to_string_lossy()),
        Value::Decimal(_) => crate::fmtstr::format_value(v, "", &current()).unwrap().unwrap_or_default(),
        Value::Block(_) | Value::Bool(_) | Value::Char(_) | Value::Enum(..) => v.to_string_lossy(),
        v if v.is_number() && !matches!(v, Value::Big(_)) => v.to_string_lossy(),
        Value::Big(_) => v.to_string_lossy(),
        Value::Native(n) if n.downcast::<crate::script::SwitchParam>().is_some() => return Ok(None),
        // Restored enumeration values have a view of their own.
        Value::Obj(o) if o.types.borrow().iter().any(|t| &**t == "Deserialized.System.Enum") => return Ok(None),
        Value::Native(n) if n.downcast::<crate::dotnet::Secure>().is_some() => v.to_string_lossy(),
        Value::Obj(o) if o.class.is_none() && !o.base.borrow().is_null() => {
            let b = o.base.borrow().clone();
            return scalar_text(sh, &b);
        }
        _ => return Ok(None),
    }))
}

// ---- tables -------------------------------------------------------------------

#[derive(Clone)]
pub struct Column {
    pub label: String,
    pub width: usize,
    pub align: Align,
    /// The label is not the name of a property.
    pub custom: bool,
}

/// Final column widths; `None` hides a column that does not fit.
fn layout(cols: &[Column], total: usize) -> Vec<Option<usize>> {
    let mut w: Vec<Option<usize>> = cols.iter().map(|c| (c.width > 0).then_some(c.width)).collect();
    let open: Vec<usize> = (0..w.len()).filter(|i| w[*i].is_none()).collect();
    let used = |w: &[Option<usize>]| w.iter().flatten().sum::<usize>() + w.iter().flatten().count().saturating_sub(1);
    if !open.is_empty() {
        open.iter().for_each(|i| w[*i] = Some(1));
        let u = used(&w);
        if u < total {
            // Spread what is left evenly, earlier columns first.
            let extra = total - u;
            for (k, i) in open.iter().enumerate() {
                w[*i] = Some(1 + extra / open.len() + usize::from(k < extra % open.len()));
            }
        }
    }
    // Shrink or drop columns from the right until the row fits.
    let mut last = w.len();
    while used(&w) > total && last > 0 {
        let over = used(&w) - total;
        let k = last - 1;
        match w[k] {
            Some(x) if x > over => w[k] = Some(x - over),
            _ => {
                w[k] = None;
                last -= 1;
            }
        }
    }
    w
}

fn clip(s: &str, w: usize, left: bool) -> String {
    if display_width(s) <= w {
        return s.to_string();
    }
    if left {
        // Right-aligned text keeps its end.
        let p = strip_ansi(s);
        let mut out: Vec<char> = Vec::new();
        let mut n = 1;
        for c in p.chars().rev() {
            if n + char_width(c) > w {
                break;
            }
            n += char_width(c);
            out.push(c);
        }
        return std::iter::once('…').chain(out.into_iter().rev()).collect();
    }
    let mut o = String::new();
    let mut n = 0;
    let mut it = s.chars();
    let mut ansi = false;
    while let Some(c) = it.next() {
        if c == '\x1b' {
            ansi = true;
            o.push(c);
            for x in it.by_ref() {
                o.push(x);
                if x.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        if n + char_width(c) > w.saturating_sub(1) {
            break;
        }
        n += char_width(c);
        o.push(c);
    }
    o.push('…');
    if ansi {
        o.push_str(RESET);
    }
    o
}

fn pad(s: &str, w: usize, a: Align, tail: bool) -> String {
    let n = display_width(s);
    let gap = w.saturating_sub(n);
    match a {
        Align::Right => format!("{}{s}", " ".repeat(gap)),
        Align::Center => format!("{}{s}{}", " ".repeat(gap / 2), if tail { " ".repeat(gap - gap / 2) } else { String::new() }),
        _ if tail => format!("{s}{}", " ".repeat(gap)),
        _ => s.to_string(),
    }
}

/// Breaks text into lines of at most `w` columns. Breaks come after a blank,
/// inside a word only if the word is longer than a whole line.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let mut out = Vec::new();
    let w = w.max(1);
    for line in s.split('\n') {
        let line = line.trim_end_matches('\r');
        if display_width(line) <= w {
            out.push(line.to_string());
            continue;
        }
        let (mut cur, mut n) = (String::new(), 0);
        for word in line.split_inclusive([' ', '\t']) {
            let ww = display_width(word.trim_end());
            // The blank after a word has to fit, too, and stays there. Words
            // longer than a line start where the last one ended.
            if ww <= w && n + display_width(word) > w && n > 0 {
                out.push(std::mem::take(&mut cur));
                n = 0;
            }
            if ww > w {
                for c in word.chars() {
                    if n + char_width(c) > w {
                        out.push(std::mem::take(&mut cur));
                        n = 0;
                    }
                    cur.push(c);
                    n += char_width(c);
                }
                continue;
            }
            cur.push_str(word);
            n += display_width(word);
        }
        out.push(cur);
    }
    out
}

pub struct TableWriter {
    cols: Vec<Column>,
    widths: Vec<Option<usize>>,
    wrap: bool,
}

impl TableWriter {
    pub fn new(cols: Vec<Column>, total: usize, wrap: bool) -> Self {
        let widths = layout(&cols, total);
        TableWriter { cols, widths, wrap }
    }
    /// `stacked` lines are parts of a wrapped row. All others keep the blanks of
    /// their last cell when columns had to be left out.
    fn line(&self, cells: &[String], head: bool, stacked: bool) -> String {
        let codes = head.then(|| (style().get(ST_HEADER), style().get(ST_CUSTOM)));
        let mut o = String::new();
        // Columns that did not fit have no width.
        let last = if stacked { self.widths.iter().rposition(|w| w.is_some()).unwrap_or(0) } else { self.widths.len().saturating_sub(1) };
        let mut first = true;
        for (i, w) in self.widths.iter().enumerate() {
            let Some(w) = *w else { continue };
            let sep = if first { "" } else { " " };
            first = false;
            let a = self.cols[i].align;
            let c = cells.get(i).map_or("", |s| s.as_str());
            let c = clip(c, w, a == Align::Right);
            let t = pad(&c, w, a, i < last);
            match &codes {
                None => {
                    o.push_str(sep);
                    o.push_str(&t);
                }
                Some((_, l)) if self.cols[i].custom => o.push_str(&if c.is_empty() { format!("{sep}{t}{RESET}") } else { format!("{sep}{l}{t}{RESET}") }),
                Some((h, _)) => o.push_str(&format!("{h}{sep}{t}{RESET}")),
            }
        }
        o
    }
    fn dashes(&self, cells: &[String]) -> String {
        let code = style().get(ST_HEADER);
        let mut o = String::new();
        let last = self.widths.len().saturating_sub(1);
        for (i, w) in self.widths.iter().enumerate() {
            let Some(w) = *w else { continue };
            if !o.is_empty() {
                o.push(' ');
            }
            o.push_str(&format!("{code}{}{RESET}", pad(&cells[i], w, self.cols[i].align, i < last)));
        }
        o
    }
    pub fn header(&self, emit: Emit) {
        let labels: Vec<String> = self.cols.iter().map(|c| c.label.clone()).collect();
        let wrapped = self.stack(&labels);
        for l in &wrapped {
            emit(&self.line(l, true, true));
        }
        let dash: Vec<String> = self
            .cols
            .iter()
            .zip(&self.widths)
            .map(|(c, w)| "-".repeat(display_width(&c.label).min(w.unwrap_or(0))))
            .collect();
        emit(&self.dashes(&dash));
    }
    /// Splits cells into the lines of a wrapped row.
    fn stack(&self, cells: &[String]) -> Vec<Vec<String>> {
        let parts: Vec<Vec<String>> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| match self.widths.get(i).copied().flatten() {
                Some(w) => wrap(c, w).iter().map(|l| l.trim_end().to_string()).collect(),
                None => vec![],
            })
            .collect();
        let n = parts.iter().map(|p| p.len()).max().unwrap_or(1).max(1);
        (0..n).map(|k| parts.iter().map(|p| p.get(k).cloned().unwrap_or_default()).collect()).collect()
    }
    pub fn row(&self, cells: &[String], emit: Emit) {
        if self.wrap && cells.iter().zip(&self.widths).any(|(c, w)| c.contains('\n') || w.is_some_and(|w| c.len() > w && display_width(c) > w)) {
            for l in self.stack(cells) {
                emit(&self.line(&l, false, true));
            }
            return;
        }
        // Only the first line of multi-line values fits a row.
        if cells.iter().any(|c| c.contains('\n')) {
            let c: Vec<String> = cells
                .iter()
                .map(|c| match c.split_once('\n') {
                    Some((a, _)) => format!("{}…", a.trim_end_matches('\r')),
                    None => c.clone(),
                })
                .collect();
            emit(&self.line(&c, false, false));
        } else {
            emit(&self.line(cells, false, false));
        }
    }
}

pub fn list_lines(items: &[(String, String)], width: usize, emit: Emit) {
    let w = items.iter().map(|i| display_width(&i.0)).max().unwrap_or(0);
    let width = if WIDE.get() { usize::MAX / 4 } else { width };
    let accent = style().get(ST_ACCENT);
    let reset = if accent.is_empty() { "" } else { RESET };
    for (k, v) in items {
        let avail = width.saturating_sub(w + 3).max(1);
        let lines = wrap_hard(v, avail);
        for (i, l) in lines.iter().enumerate() {
            if i == 0 {
                emit(&format!("{accent}{}{} : {reset}{l}", k, " ".repeat(w - display_width(k))));
            } else {
                emit(&format!("{}{l}", " ".repeat(w + 3)));
            }
        }
    }
}

/// Wraps at word boundaries and never loses blanks at the end of a value.
fn wrap_hard(s: &str, w: usize) -> Vec<String> {
    if !s.contains('\n') && display_width(s) <= w {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    for line in s.split('\n') {
        let (mut cur, mut n) = (String::new(), 0);
        // A word counts together with the blank that ends it.
        for word in line.trim_end_matches('\r').split_inclusive([' ', '\t']) {
            let ww = display_width(word);
            if n + ww > w && n > 0 {
                out.push(std::mem::take(&mut cur));
                n = 0;
            }
            if ww <= w {
                cur.push_str(word);
                n += ww;
                continue;
            }
            for c in word.chars() {
                if n + char_width(c) > w {
                    out.push(std::mem::take(&mut cur));
                    n = 0;
                }
                cur.push(c);
                n += char_width(c);
            }
        }
        out.push(cur);
    }
    out
}

// ---- documents produced by Format-* ----------------------------------------------

/// Property selector of a Format cmdlet or calculated property.
#[derive(Clone)]
pub struct Selector {
    pub label: Rc<str>,
    pub get: SelGet,
    pub width: usize,
    pub align: Align,
    pub format: Option<Rc<str>>,
}
#[derive(Clone)]
pub enum SelGet {
    Name(Rc<str>),
    Block(Rc<ScriptBlock>),
    View(Get),
}

impl Selector {
    fn value(&self, sh: &mut Shell, v: &Value) -> R<Value> {
        Ok(match &self.get {
            SelGet::Name(n) => match sh.try_member(v, n) {
                Ok(x) => x.unwrap_or(Value::Null),
                Err(Flow::Throw(_)) => Value::Null,
                Err(e) => return Err(e),
            },
            SelGet::Block(b) => match sh.call_block_with(b, Some(v.clone()), &[]) {
                Ok(x) => x,
                Err(Flow::Throw(e)) => {
                    sh.remember_error(&e);
                    sh.state.column_failed = Some(b.text().trim().to_string());
                    Value::Null
                }
                Err(e) => return Err(e),
            },
            SelGet::View(Get::P(n)) => sh.get_member(v, n)?,
            SelGet::View(Get::F(f)) => Value::string(f(sh, v)?),
            SelGet::View(Get::X(i)) => Value::string(compute(sh, v, *i)?.0),
        })
    }
    pub fn eval(&self, sh: &mut Shell, v: &Value) -> R<(String, bool)> {
        match &self.get {
            SelGet::View(Get::F(f)) => return Ok((f(sh, v)?, false)),
            SelGet::View(Get::X(i)) => return compute(sh, v, *i),
            _ => {}
        }
        let x = self.value(sh, v)?;
        self.text(sh, x, table_cell)
    }
    /// Generated tables cut fractional numbers; lists and views do not.
    pub fn eval_as(&self, sh: &mut Shell, v: &Value, table: bool) -> R<(String, bool)> {
        if table {
            return self.eval(sh, v);
        }
        match &self.get {
            SelGet::View(Get::F(f)) => return Ok((f(sh, v)?, false)),
            SelGet::View(Get::X(i)) => return compute(sh, v, *i),
            _ => {}
        }
        let x = self.value(sh, v)?;
        self.text(sh, x, cell)
    }
    /// Value for a list, where numbers keep all their digits.
    pub fn item(&self, sh: &mut Shell, v: &Value) -> R<String> {
        Ok(self.eval_as(sh, v, false)?.0)
    }
    fn text(&self, sh: &mut Shell, x: Value, cell: fn(&mut Shell, &Value) -> R<String>) -> R<(String, bool)> {
        let num = right_aligned(&x);
        if let Some(f) = &self.format {
            let t = if f.contains('{') { crate::fmtstr::composite(f, &[x.clone()], &mut |v| v.to_string_lossy()).ok() } else { crate::fmtstr::format_value(&x, f, &current()).and_then(|r| r.ok()) };
            return Ok((t.unwrap_or_else(|| x.to_string_lossy()), num));
        }
        Ok((cell(sh, &x)?, num))
    }
}

/// Finished formatting instructions; rendered once the width is known.
pub enum Doc {
    Table { cols: Vec<Column>, groups: Vec<(Option<String>, Vec<Vec<String>>)>, autosize: bool, wrap: bool, hide_headers: bool, repeat: bool },
    List { groups: Vec<(Option<String>, Vec<Vec<(String, String)>>)> },
    Wide { groups: Vec<(Option<String>, Vec<String>)>, cols: usize, autosize: bool },
    Text(Vec<String>),
}

pub struct FormatDoc(pub Doc);
impl NativeObj for FormatDoc {
    fn type_name(&self) -> Rc<str> {
        "Microsoft.PowerShell.Commands.Internal.Format.FormatStartData".into()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Doc {
    /// `sized`: an earlier table of the same output had its columns fitted.
    /// From then on PowerShell fits every table, whatever widths it asks for.
    pub fn render(&self, width: usize, list_width: usize, sized: &mut bool, emit: Emit) {
        match self {
            Doc::Text(l) => l.iter().for_each(|l| emit(l)),
            Doc::Table { cols, groups, autosize, wrap, hide_headers, .. } => {
                *sized |= *autosize || cols.first().is_some_and(|c| c.width == 0);
                for (i, (g, rows)) in groups.iter().enumerate() {
                    let mut c = cols.clone();
                    if *sized {
                        c.iter_mut().for_each(|c| c.width = 0);
                        fit(&mut c, rows, *hide_headers);
                    }
                    let t = TableWriter::new(c, width, *wrap);
                    if i == 0 || g.is_some() {
                        emit("");
                    }
                    if let Some(g) = g {
                        emit(g);
                        emit("");
                    }
                    if !hide_headers {
                        t.header(emit);
                    }
                    rows.iter().for_each(|r| t.row(r, emit));
                }
                emit("");
            }
            Doc::List { groups } => {
                emit("");
                for (g, items) in groups {
                    if let Some(g) = g {
                        emit(g);
                        emit("");
                    }
                    for i in items {
                        list_lines(i, list_width, emit);
                        emit("");
                    }
                }
            }
            Doc::Wide { groups, cols, autosize } => {
                for (g, items) in groups {
                    emit("");
                    if let Some(g) = g {
                        emit(g);
                        emit("");
                    }
                    let max = items.iter().map(|s| display_width(s)).max().unwrap_or(1).max(1);
                    let n = if *autosize { (width / (max + 1)).max(1) } else { (*cols).max(1) };
                    let c = (0..n).map(|_| Column { label: String::new(), width: 0, align: Align::Left, custom: false }).collect();
                    let t = TableWriter::new(c, width, false);
                    for r in items.chunks(n) {
                        t.row(r, emit);
                    }
                }
                emit("");
            }
        }
    }
}

/// A column whose label is not a property of the object gets its own style.
pub fn custom_label(sh: &mut Shell, s: &Selector, v: &Value) -> bool {
    match &s.get {
        SelGet::Name(_) => false,
        SelGet::Block(_) => false,
        _ => !matches!(sh.try_member(v, &s.label), Ok(Some(_))),
    }
}

fn fit(cols: &mut [Column], rows: &[Vec<String>], hide: bool) {
    for (i, c) in cols.iter_mut().enumerate() {
        if c.width == 0 {
            let head = if hide { 0 } else { display_width(&c.label) };
            c.width = rows
                .iter()
                .filter_map(|r| r.get(i))
                .map(|s| match s.split_once('\n') {
                    Some((a, _)) => display_width(a.trim_end_matches('\r')) + 1,
                    None => display_width(s),
                })
                .max()
                .unwrap_or(0)
                .max(head)
                .max(1);
        }
    }
}

// ---- default output --------------------------------------------------------------

struct Table {
    /// Type names the view applies to; empty accepts every object.
    types: Vec<Rc<str>>,
    sels: Vec<Selector>,
    cols: Vec<Column>,
    group: Option<(&'static str, Get)>,
    group_key: Option<String>,
    autosize: bool,
    /// Rows waiting for column widths.
    held: Vec<Vec<String>>,
    wrap: bool,
    writer: Option<TableWriter>,
    since: std::time::Instant,
    first_row: bool,
}

enum State {
    Idle,
    Table(Box<Table>),
    /// Sequence of lists for this type.
    List(Vec<Rc<str>>, Option<&'static [ColDef]>),
    /// Free text of this type.
    Text(Vec<Rc<str>>),
    /// Cells of a wide view: types, columns, source, texts so far.
    Wide(Vec<Rc<str>>, usize, Get, Vec<String>),
}

pub struct Formatter {
    pub width: usize,
    /// Where long values of a list are broken.
    pub list_width: usize,
    /// Keep long lines of lists and running text in one piece.
    pub wide: bool,
    /// Messages of other streams get their prefix.
    pub host: bool,
    /// See `Doc::render`.
    sized: bool,
    state: State,
}

impl Formatter {
    pub fn new(width: usize) -> Self {
        Formatter { width: width.max(1), list_width: width.max(1), wide: false, host: false, sized: false, state: State::Idle }
    }
    /// For files and strings without a given width: lists are not broken.
    pub fn unbounded(width: usize) -> Self {
        Formatter { list_width: usize::MAX, wide: true, ..Self::new(width) }
    }
    pub fn is_idle(&self) -> bool {
        matches!(self.state, State::Idle)
    }

    pub fn write(&mut self, sh: &mut Shell, v: &Value, emit: Emit) -> R<()> {
        let old = (WIDE.replace(self.wide), HOST.replace(self.host));
        let r = self.write_item(sh, v, emit);
        WIDE.set(old.0);
        HOST.set(old.1);
        r
    }

    fn write_item(&mut self, sh: &mut Shell, v: &Value, emit: Emit) -> R<()> {
        if let Some(d) = v.as_native::<FormatDoc>() {
            self.finish(sh, emit)?;
            d.0.render(self.width, self.list_width, &mut self.sized, emit);
            return Ok(());
        }
        if let Some(e) = v.as_native::<ErrorRecord>() {
            self.release(emit);
            let t = error_view(sh, e);
            t.split('\n').for_each(|l| emit(l));
            return Ok(());
        }
        if v.is_null() {
            return Ok(());
        }
        if let Value::Date(d) = v.unwrap_base() {
            // `Get-Date -DisplayHint` limits what is shown.
            let hint = if let Value::Obj(o) = v { o.note("DisplayHint").map(|h| h.to_str()) } else { None };
            let f = match hint.as_deref() {
                Some("Date") => "D",
                Some("Time") => "T",
                _ => "F",
            };
            return self.text_object(sh, v, &crate::datetime::format(&d, f, &current()), emit);
        }
        if let Some(t) = scalar_text(sh, v)? {
            // Scalars are written in place, even inside a table.
            self.release(emit);
            emit(&t);
            return Ok(());
        }
        if let Value::Hash(h) = v {
            let pair = matches!(h.kind, HashKind::Dictionary | HashKind::SortedDictionary);
            for (k, x) in h.entries() {
                self.write_object(sh, &entry(k, x, pair), emit)?;
            }
            return Ok(());
        }
        if let Some(l) = v.as_entries() {
            let pair = v.type_name().contains("Dictionary");
            for (k, x) in l {
                let e = entry(k, x, pair);
                self.write_object(sh, &e, emit)?;
            }
            return Ok(());
        }
        if let Some(items) = v.enumerate() {
            for x in items {
                // Only one level is unrolled; deeper arrays are objects.
                match &x {
                    Value::Array(a) if !a.items.borrow().is_empty() => self.write_object(sh, &x, emit)?,
                    Value::Array(_) => {}
                    x => self.write(sh, x, emit)?,
                }
            }
            return Ok(());
        }
        self.write_object(sh, v, emit)
    }

    /// Objects with a text view: the first starts after a blank line.
    fn text_object(&mut self, sh: &mut Shell, v: &Value, t: &str, emit: Emit) -> R<()> {
        let types = v.type_names();
        match &self.state {
            State::Idle => {
                emit("");
                self.state = State::Text(types);
            }
            State::Text(t) if t.first() == types.first() => {}
            _ => return self.write_object(sh, v, emit),
        }
        t.split('\n').for_each(|l| emit(l.trim_end_matches('\r')));
        Ok(())
    }

    fn write_object(&mut self, sh: &mut Shell, v: &Value, emit: Emit) -> R<()> {
        let types = v.type_names();
        match &mut self.state {
            State::Table(t) => {
                if t.types.is_empty() || types.iter().any(|x| t.types.iter().any(|y| x == y)) {
                    return self.table_row(sh, v, emit);
                }
                // Foreign objects appear as a list between the rows.
                self.release(emit);
                emit("");
                return self.list_item(sh, v, None, emit);
            }
            State::List(t, cols) => {
                // Generated lists take every object, defined ones their types.
                let same = cols.is_none() || t.first().is_some_and(|t| types.contains(t));
                let cols = if same { *cols } else { None };
                if !same {
                    emit("");
                }
                return self.list_item(sh, v, cols, emit);
            }
            State::Text(t) => {
                if t.first() == types.first() {
                    let get = match find_view(&types).map(|d| &d.kind) {
                        Some(ViewKind::Text(f)) => Some(Get::F(*f)),
                        Some(ViewKind::Custom(g)) => Some(*g),
                        _ => None,
                    };
                    if let Some(g) = get {
                        let t = group_text(sh, v, g)?;
                        t.split('\n').for_each(|l| emit(l));
                        return Ok(());
                    }
                }
                emit("");
                return self.list_item(sh, v, None, emit);
            }
            State::Wide(t, _, g, cells) => {
                if t.first() == types.first() {
                    let g = *g;
                    let c = group_text(sh, v, g)?;
                    if let State::Wide(.., cells) = &mut self.state {
                        cells.push(c);
                    }
                    return Ok(());
                }
                let _ = cells;
                self.release(emit);
                return self.list_item(sh, v, None, emit);
            }
            State::Idle => {}
        }
        let view = find_view(&types);
        let mut sels = Vec::new();
        let mut group = None;
        let mut autosize = true;
        let mut wrap = false;
        let mut applies: Vec<Rc<str>> = Vec::new();
        if let Some(d) = view {
            match &d.kind {
                ViewKind::Line(f) => {
                    let t = f(sh, v)?;
                    t.split('\n').for_each(|l| emit(l));
                    return Ok(());
                }
                ViewKind::Text(f) => {
                    let t = f(sh, v)?;
                    return self.text_object(sh, v, &t, emit);
                }
                ViewKind::Custom(g) => {
                    let t = group_text(sh, v, *g)?;
                    return self.text_object(sh, v, &t, emit);
                }
                ViewKind::Wide(n, g) => {
                    let c = group_text(sh, v, *g)?;
                    self.state = State::Wide(types, *n, *g, vec![c]);
                    return Ok(());
                }
                ViewKind::List(c) => {
                    self.state = State::List(types, (!c.is_empty()).then_some(*c));
                    emit("");
                    return self.list_item(sh, v, (!c.is_empty()).then_some(*c), emit);
                }
                ViewKind::Table { cols, .. } | ViewKind::Wrapped(cols) if !cols.is_empty() => {
                    for c in *cols {
                        sels.push(Selector { label: c.label.into(), get: SelGet::View(c.get), width: c.width, align: c.align, format: None });
                    }
                    group = d.group;
                    autosize = matches!(d.kind, ViewKind::Table { autosize: true, .. });
                    wrap = matches!(d.kind, ViewKind::Wrapped(_));
                    applies = d.types.iter().map(|t| Rc::from(*t)).collect();
                }
                _ => {}
            }
        }
        if sels.is_empty() {
            let names = display_props(sh, v)?;
            if names.is_empty() {
                // Objects without properties show their text, custom ones nothing.
                if matches!(v, Value::Obj(o) if o.is_custom()) {
                    return Ok(());
                }
                emit(&sh.to_text(v)?);
                return Ok(());
            }
            if names.len() > 4 || matches!(v, Value::Obj(o) if o.note("PSShowComputerName").is_some()) {
                self.state = State::List(types, None);
                emit("");
                return self.list_item(sh, v, None, emit);
            }
            sels = names.into_iter().map(|n| Selector { label: n.clone(), get: SelGet::Name(n), width: 0, align: Align::Auto, format: None }).collect();
        }
        let mut cols: Vec<Column> = sels.iter().map(|s| Column { label: s.label.to_string(), width: s.width, align: s.align, custom: custom_label(sh, s, v) }).collect();
        self.sized |= autosize || cols.first().is_some_and(|c| c.width == 0);
        let autosize = self.sized;
        if autosize {
            cols.iter_mut().for_each(|c| c.width = 0);
        }
        self.state = State::Table(Box::new(Table {
            types: applies,
            sels,
            cols,
            group,
            group_key: None,
            autosize,
            held: vec![],
            wrap,
            writer: None,
            since: std::time::Instant::now(),
            first_row: true,
        }));
        self.table_row(sh, v, emit)
    }

    fn table_row(&mut self, sh: &mut Shell, v: &Value, emit: Emit) -> R<()> {
        let width = self.width;
        let State::Table(t) = &mut self.state else { return Ok(()) };
        let sels = t.sels.clone();
        let group = t.group;
        let mut cells = Vec::with_capacity(sels.len());
        let mut nums = Vec::with_capacity(sels.len());
        for s in &sels {
            let (c, n) = s.eval(sh, v)?;
            cells.push(c);
            nums.push(n);
        }
        // Objects without the grouping property get no header.
        let key = match group {
            Some((_, g)) => Some(group_text(sh, v, g)?).filter(|k| !k.is_empty()),
            None => None,
        };
        let State::Table(t) = &mut self.state else { return Ok(()) };
        if t.first_row {
            for (c, n) in t.cols.iter_mut().zip(&nums) {
                if c.align == Align::Auto {
                    c.align = if *n { Align::Right } else { Align::Left };
                }
            }
        }
        let new_group = t.first_row || key != t.group_key;
        if new_group {
            if !t.first_row {
                self.release(emit);
            }
            let State::Table(t) = &mut self.state else { return Ok(()) };
            emit("");
            if let (Some((l, _)), Some(k)) = (group, &key) {
                emit(&format!("{l}{k}"));
                emit("");
            }
            t.group_key = key;
            t.first_row = false;
            t.writer = None;
            if !t.autosize {
                // Long file names and registry values continue on the next line.
                let w = TableWriter::new(t.cols.clone(), width, t.wrap || t.types.iter().any(|t| matches!(&**t, "System.IO.FileInfo" | "Microsoft.Win32.RegistryKey")));
                w.header(emit);
                t.writer = Some(w);
            }
            t.since = std::time::Instant::now();
        }
        let State::Table(t) = &mut self.state else { return Ok(()) };
        match &t.writer {
            Some(w) => w.row(&cells, emit),
            None => {
                t.held.push(cells);
                // Do not hold back a slow stream forever.
                if t.since.elapsed().as_millis() > 300 {
                    self.release(emit);
                }
            }
        }
        Ok(())
    }

    /// Prints rows that were waiting for their column widths.
    fn release(&mut self, emit: Emit) {
        if let State::Wide(_, n, _, cells) = &mut self.state {
            let cells = std::mem::take(cells);
            if !cells.is_empty() {
                Doc::Wide { groups: vec![(None, cells)], cols: if *n == 0 { 2 } else { *n }, autosize: false }.render(self.width, self.list_width, &mut self.sized, emit);
            }
            return;
        }
        if let State::Table(t) = &mut self.state {
            if t.held.is_empty() {
                return;
            }
            let mut c = t.cols.clone();
            fit(&mut c, &t.held, false);
            let w = TableWriter::new(c, self.width, false);
            w.header(emit);
            for r in t.held.drain(..) {
                w.row(&r, emit);
            }
            t.writer = Some(w);
        }
    }

    fn list_item(&mut self, sh: &mut Shell, v: &Value, cols: Option<&'static [ColDef]>, emit: Emit) -> R<()> {
        let items = match cols {
            Some(c) => list_items(sh, v, c)?,
            None => list_props(sh, v, true)?,
        };
        list_lines(&items, self.list_width, emit);
        emit("");
        Ok(())
    }

    pub fn finish(&mut self, _sh: &mut Shell, emit: Emit) -> R<()> {
        self.release(emit);
        if let State::Table(_) | State::Text(_) = self.state {
            emit("");
        }
        self.state = State::Idle;
        Ok(())
    }

    /// Prints held rows without ending the table.
    pub fn sync(&mut self, emit: Emit) {
        self.release(emit);
    }
}

/// Names shown by default: the display set if there is one, else everything.
pub fn display_props(sh: &mut Shell, v: &Value) -> R<Vec<Rc<str>>> {
    if let Value::Obj(o) = v {
        if let Some(Member::PropertySet(p)) = o.members.borrow().get("DefaultDisplayPropertySet") {
            return Ok(p.to_vec());
        }
    }
    let types = v.type_names();
    for t in &types {
        if let Some(d) = sh.state.display_sets.get(&t.to_ascii_lowercase()) {
            return Ok(d.clone());
        }
    }
    const SETS: &[(&str, &[&str])] = &[
        ("System.Diagnostics.Process", &["Id", "Handles", "CPU", "SI", "Name"]),
        ("System.ServiceProcess.ServiceController", &["Name", "DisplayName", "Status", "DependentServices", "ServicesDependedOn", "CanPauseAndContinue", "CanShutdown", "CanStop", "ServiceType"]),
    ];
    for t in &types {
        if let Some((_, p)) = SETS.iter().find(|s| *s.0 == **t) {
            return Ok(p.iter().map(|x| Rc::from(*x)).collect());
        }
    }
    if let Value::Native(n) = v {
        if let Some(p) = n.shown() {
            return Ok(p);
        }
    }
    let mut names = sh.shown_names(v)?;
    if let Value::Obj(o) = v {
        // Set by remoting and jobs to keep the computer name out of the output.
        if o.note("PSShowComputerName").is_some_and(|x| !x.truthy()) {
            names.retain(|n| !matches!(&**n, "PSComputerName" | "PSShowComputerName"));
        }
    }
    Ok(names)
}

pub fn list_props(sh: &mut Shell, v: &Value, default_set: bool) -> R<Vec<(String, String)>> {
    let names = if default_set { display_props(sh, v)? } else { sh.prop_names(v)? };
    let mut o = Vec::with_capacity(names.len());
    for n in names {
        let x = match sh.try_member(v, &n) {
            Ok(x) => x.unwrap_or(Value::Null),
            Err(Flow::Throw(_)) => Value::Null,
            Err(e) => return Err(e),
        };
        o.push((n.to_string(), cell(sh, &x)?));
    }
    Ok(o)
}

// ---- errors ------------------------------------------------------------------------

/// Compact error display in the style of ConciseView.
pub fn error_view(sh: &mut Shell, e: &ErrorRecord) -> String {
    #[allow(non_snake_case)]
    let (RED, CYAN) = (style().get(ST_ERROR), style().get(ST_ERROR_ACCENT));
    let view = sh.get_var("ErrorView").map(|v| v.to_str().to_ascii_lowercase()).unwrap_or_default();
    let msg = e.message();
    if view == "categoryview" {
        return format!("{RED}{}{RESET}", e.category_info());
    }
    let reason: String = if e.parse {
        "ParserError".into()
    } else if let Some(c) = e.command.borrow().as_ref().filter(|c| !c.is_empty() && !c.starts_with('<')) {
        c.to_string()
    } else if e.command.borrow().as_ref().is_some_and(|c| c.is_empty()) && !e.activity.borrow().is_empty() {
        e.activity.borrow().to_string()
    } else if e.is(crate::error::THROWN) && e.pos.borrow().is_some() {
        "Exception".into()
    } else if &*e.category != "NotSpecified" {
        e.category.to_string()
    } else {
        e.reason.to_string()
    };
    // Missing commands are titled with their own name.
    let reason = if &*e.id == "CommandNotFoundException" && e.command.borrow().as_ref().is_none_or(|c| c.is_empty()) && e.pos.borrow().is_some() { e.target.to_string_lossy() } else { reason };
    let pos = e.pos.borrow().clone();
    let shown = pos.as_ref().filter(|p| !p.src.text.is_empty()).map(|p| (p.clone(), p.src.line_col(p.span.0)));
    let with_line = match &shown {
        Some((p, (l, _))) => p.src.file.is_some() || *l > 1 || e.parse,
        None => false,
    };
    if !with_line || view == "normalview" && false {
        return format!("{RED}{reason}: {msg}{RESET}");
    }
    let (p, (line, col)) = shown.unwrap();
    let mut o = match &p.src.file {
        Some(f) => format!("{RED}{reason}: {RESET}{f}:{line}\n"),
        None => format!("{RED}{reason}: {RESET}\n"),
    };
    let (part, c0, n) = position_line(p.src.line_text(line), col - 1, p.span, &p.src);
    let head = format!("{line:>4}");
    let pad = " ".repeat(head.len() - 4);
    o.push_str(&format!("{CYAN}{pad}Line |{RESET}\n"));
    let w = sh.host.width().max(40);
    let (a, rest): (String, String) = (part.chars().take(c0).collect(), part.chars().skip(c0).collect());
    let (b, c): (String, String) = (rest.chars().take(n).collect(), rest.chars().skip(n).collect());
    o.push_str(&format!("{CYAN}{head} | {RESET} {a}{CYAN}{b}{RESET}{c}\n"));
    o.push_str(&format!("{CYAN}{pad}     | {RED} {}{}{RESET}\n", " ".repeat(c0), "~".repeat(n)));
    let lead = pad.len() + 7;
    let words: String = msg.replace("\r\n", " ").replace(['\n', '\t'], " ");
    let mut lines: Vec<String> = Vec::new();
    let mut rest: Vec<char> = words.chars().collect();
    // Cuts at the last blank that fits, as ConciseView does.
    while rest.len() + lead > w {
        let k = match rest.iter().take(w - lead).rposition(|c| c.is_whitespace()) {
            Some(k) if k > 0 => k,
            _ => break,
        };
        lines.push(rest[..k].iter().collect());
        rest.drain(..k);
        let t: String = rest.iter().collect();
        rest = t.trim().chars().collect();
    }
    lines.push(rest.into_iter().collect());
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            o.push('\n');
        }
        o.push_str(&format!("{CYAN}{pad}     | {RED}{l}{RESET}"));
    }
    o.push('\n');
    if view == "detailedview" {
        for (k, v) in [("Exception", e.exception.type_name().to_string()), ("ErrorId", e.id.to_string()), ("Category", e.category_info()), ("StackTrace", e.stack.borrow().to_string())] {
            o.push_str(&format!("{k:<12}: {v}\n"));
        }
    }
    o
}

/// The part of a source line shown with an error: at most 69 characters
/// around the marked text, with its start and length.
pub fn position_line(line: &str, at: usize, span: crate::ast::Span, src: &crate::ast::Source) -> (String, usize, usize) {
    const MAX: usize = 69;
    let chars: Vec<char> = line.trim_end().chars().collect();
    let at = at.min(chars.len());
    let hit = src.text.get(span.0 as usize..(span.1.max(span.0)) as usize).unwrap_or("");
    let hit = hit.split(['\n', '\r']).next().unwrap_or("").chars().count().min(chars.len() - at);
    let tabs = |c: &[char]| c.iter().collect::<String>().replace('\t', "    ").chars().collect::<Vec<char>>();
    let (before, mark, after) = (tabs(&chars[..at]), tabs(&chars[at..at + hit]), tabs(&chars[at + hit..]));
    let (mut lead, mut len) = (before.len(), mark.len());
    let all: Vec<char> = before.iter().chain(&mark).chain(&after).copied().collect();
    if all.len() <= MAX {
        return (all.into_iter().collect(), lead, len.max(1));
    }
    let mut prefix = lead.min(12);
    let mut suffix = after.len().min(8);
    let mut total = prefix + len + suffix;
    let dots_after;
    if total >= MAX {
        if prefix + len >= MAX {
            len = MAX - prefix;
        }
        dots_after = true;
    } else {
        prefix += (lead - prefix).min(MAX - total);
        total = prefix + len + suffix;
        if total < MAX {
            suffix += after.len().min(MAX - total);
        }
        dots_after = suffix < after.len();
    }
    let dots_before = prefix < lead;
    let start = lead - prefix;
    let mut s: String = all.iter().skip(start).take(MAX).collect();
    lead = prefix;
    len = len.min(MAX - lead);
    if dots_before {
        s.insert_str(0, "\u{2026} ");
        lead += 2;
    }
    if dots_after {
        s.push_str(" \u{2026}");
    }
    (s, lead, len.max(1))
}

/// Renders values the way they would appear on the console.
pub fn to_text(sh: &mut Shell, vals: &[Value], width: usize) -> R<Vec<String>> {
    let mut f = Formatter::new(width);
    let mut l = Vec::new();
    for v in vals {
        f.write(sh, v, &mut |s: &str| l.push(s.to_string()))?;
    }
    f.finish(sh, &mut |s: &str| l.push(s.to_string()))?;
    Ok(l)
}

/// Final output of a pipeline: formats objects onto the console.
pub struct HostSink {
    fmt: Formatter,
    buf: String,
}

impl HostSink {
    pub fn new(sh: &Shell) -> Self {
        // The last column stays free, so that a full line does not wrap.
        HostSink { fmt: Formatter { host: true, ..Formatter::new(sh.host.width().saturating_sub(1).max(1)) }, buf: String::new() }
    }
    fn flush(&mut self, sh: &mut Shell) {
        if !self.buf.is_empty() {
            sh.host.write(&self.buf);
            self.buf.clear();
        }
    }
    /// Closes an open table or list.
    pub fn finish(&mut self, sh: &mut Shell) -> R<()> {
        let buf = &mut self.buf;
        let r = self.fmt.finish(sh, &mut |l| {
            buf.push_str(l);
            buf.push_str(NL);
        });
        self.flush(sh);
        r
    }
}
const NL: &str = if cfg!(windows) { "\r\n" } else { "\n" };

impl crate::pipeline::Sink for HostSink {
    fn write(&mut self, sh: &mut Shell, v: Value) -> R<()> {
        // Strings are by far the most common case.
        if let (Value::Str(s), true) = (&v, self.fmt.is_idle()) {
            sh.host.write_line(s);
            return Ok(());
        }
        let buf = &mut self.buf;
        let r = self.fmt.write(sh, &v, &mut |l| {
            buf.push_str(l);
            buf.push_str(NL);
        });
        self.flush(sh);
        r
    }
    fn is_host(&self) -> bool {
        true
    }
}

/// True when the default table of an object shows all lines of its cells.
pub fn view_wraps(v: &Value) -> bool {
    matches!(find_view(&v.type_names()), Some(ViewDef { kind: ViewKind::Wrapped(_), .. }))
}

/// Columns, group header and autosize flag of the default table view.
pub fn table_view(sh: &mut Shell, v: &Value) -> R<(Vec<Selector>, Option<(&'static str, Get)>, bool)> {
    if let Some(ViewDef { group, kind: ViewKind::Table { cols, autosize }, .. }) = find_kind(&v.type_names(), |k| matches!(k, ViewKind::Table { .. })) {
        if !cols.is_empty() {
            let s = cols.iter().map(|c| Selector { label: c.label.into(), get: SelGet::View(c.get), width: c.width, align: c.align, format: None }).collect();
            return Ok((s, *group, *autosize));
        }
    }
    if let Some(ViewDef { group, kind: ViewKind::Wrapped(cols), .. }) = find_view(&v.type_names()) {
        let s = cols.iter().map(|c| Selector { label: c.label.into(), get: SelGet::View(c.get), width: c.width, align: c.align, format: None }).collect();
        return Ok((s, *group, false));
    }
    let names = display_props(sh, v)?;
    Ok((names.into_iter().take(10).map(|n| Selector { label: n.clone(), get: SelGet::Name(n), width: 0, align: Align::Auto, format: None }).collect(), None, true))
}

/// Columns of a table view.
pub fn view_columns(cols: &[ColDef]) -> Vec<Selector> {
    cols.iter().map(|c| Selector { label: c.label.into(), get: SelGet::View(c.get), width: c.width, align: c.align, format: None }).collect()
}

/// Labels and texts of a list view.
pub fn list_items(sh: &mut Shell, v: &Value, cols: &[ColDef]) -> R<Vec<(String, String)>> {
    let mut o = Vec::with_capacity(cols.len());
    for x in cols {
        let t = group_text(sh, v, x.get)?;
        if t != SKIP {
            o.push((x.label.to_string(), t));
        }
    }
    Ok(o)
}

/// Items of the default list view.
pub fn list_view(sh: &mut Shell, v: &Value) -> R<Vec<(String, String)>> {
    if let Some(ViewDef { kind: ViewKind::List(c), .. }) = find_list(&v.type_names()) {
        if !c.is_empty() {
            return list_items(sh, v, c);
        }
    }
    list_props(sh, v, true)
}

pub fn group_text(sh: &mut Shell, v: &Value, g: Get) -> R<String> {
    match g {
        Get::P(p) => prop_str(sh, v, p),
        Get::F(f) => f(sh, v),
        Get::X(i) => Ok(compute(sh, v, i)?.0),
    }
}

fn compute(sh: &mut Shell, v: &Value, i: usize) -> R<(String, bool)> {
    let f = COMPUTED.with(|t| t.borrow()[i].clone());
    f(sh, v)
}
