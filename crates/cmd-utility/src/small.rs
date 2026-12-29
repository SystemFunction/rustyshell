//! Small commands: identifiers, temporary files, verbs, cultures, text joining,
//! timing, list updates and plain stand-ins for the graphical output.

use crate::add;
use rsh_core::culture;
use rsh_core::dotnet::{io::FsItem, statics::temp_dir, CultureObj};
use rsh_core::error::throw;
use rsh_core::format::{col, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx, Sink};
use rsh_core::propexpr::PropExpr;
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::rc::Rc;

// ---- Join-String -------------------------------------------------------------------

#[derive(Default)]
struct Join {
    text: String,
    sep: String,
    prop: Option<PropExpr>,
    quote: Option<char>,
    format: Option<Rc<str>>,
    local: bool,
    any: bool,
}

impl Cmdlet for Join {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.sep = match cx.args.get("Separator") {
            Some(s) => s.to_str().to_string(),
            None => match cx.sh.get_var("OFS") {
                Some(v) if !v.is_null() => cx.sh.to_str(&v)?.to_string(),
                _ => String::new(),
            },
        };
        if let Some(p) = cx.args.get("Property").cloned() {
            self.prop = Some(PropExpr::parse(cx.sh, &p)?);
        }
        self.quote = if cx.switch("SingleQuote") { Some('\'') } else { cx.switch("DoubleQuote").then_some('"') };
        self.format = cx.str("FormatString").filter(|f| !f.is_empty());
        self.local = cx.switch("UseCulture");
        self.text = cx.str("OutputPrefix").map(|p| p.to_string()).unwrap_or_default();
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let items = if cx.piped { vec![std::mem::take(&mut cx.input)] } else { cx.args.vec("InputObject") };
        for v in items {
            if v.is_null() {
                continue;
            }
            let v = match &self.prop {
                Some(p) => p.eval(cx.sh, &v)?.unwrap_or(Value::Null),
                None => v,
            };
            if self.any {
                self.text.push_str(&self.sep);
            }
            self.any = true;
            let c = if self.local { culture::current() } else { culture::invariant() };
            if let (Some(f), None) = (&self.format, self.quote) {
                let old = culture::current();
                culture::set_current(c);
                let r = rsh_core::fmtstr::composite(f, &[v], &mut |v| cx.sh.to_str(v).map_or_else(|_| v.to_string_lossy(), |t| t.to_string()));
                culture::set_current(old);
                match r {
                    Ok(t) => self.text.push_str(&t),
                    Err(m) => return throw("System.FormatException", m, "FormatError", "InvalidOperation", Value::Null),
                }
                continue;
            }
            let t = match (&v, self.local) {
                (Value::Double(_) | Value::Single(_) | Value::Decimal(_) | Value::Date(_), true) => crate::net_text(cx.sh, &v)?.unwrap_or_default(),
                _ => cx.sh.to_str(&v)?,
            };
            self.text.extend(self.quote);
            self.text.push_str(&t);
            self.text.extend(self.quote);
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(s) = cx.str("OutputSuffix") {
            self.text.push_str(&s);
        }
        cx.write(Value::string(std::mem::take(&mut self.text)))
    }
}

// ---- identifiers and temporary files -------------------------------------------------

/// Version 7: the time first, so that new ones sort last.
fn guid7() -> [u8; 16] {
    let mut g = rsh_core::dotnet::new_guid();
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    g[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    g[6] = g[6] & 0x0F | 0x70;
    g
}

fn new_guid(cx: &mut Cx) -> R<()> {
    let text = if cx.piped { Some(cx.input.to_str()) } else { cx.str("InputObject") };
    if let Some(t) = text {
        return match rsh_core::num::parse_guid(&t) {
            Some(g) => cx.write(Value::Guid(g)),
            None => {
                cx.err("System.FormatException", "Unrecognized Guid format.", "StringNotRecognizedAsGuid", "InvalidArgument", Value::Null)?;
                cx.write(Value::Null)
            }
        };
    }
    cx.write(Value::Guid(if cx.switch("Empty") { [0; 16] } else { guid7() }))
}

fn letters(n: usize) -> String {
    let mut r = rsh_core::dotnet::random_u64();
    (0..n)
        .map(|_| {
            let c = b"abcdefghijklmnopqrstuvwxyz0123456789"[(r % 36) as usize] as char;
            r /= 36;
            c
        })
        .collect()
}

fn temp_file(cx: &mut Cx) -> R<()> {
    let dir = temp_dir();
    if !cx.should_process(&dir, "New-TemporaryFile")? {
        return Ok(());
    }
    loop {
        let p = format!("{dir}tmp{}.tmp", letters(6));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => return cx.write(FsItem::value(&p, Some(false))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return throw("System.IO.IOException", crate::os_text(&e), "NewTemporaryFileWriteError", "WriteError", Value::string(dir)),
        }
    }
}

fn temp_folder(cx: &mut Cx) -> R<()> {
    let dir = temp_dir();
    let prefix = cx.str("Prefix").unwrap_or_default();
    if prefix.contains(|c: char| "\"<>|:*?\\/".contains(c) || c < ' ') {
        return throw("System.ArgumentException", "The prefix contains invalid characters. (Parameter 'Prefix')", "NewTemporaryDirectoryInvalidPrefix", "InvalidArgument", Value::Str(prefix));
    }
    let what = if prefix.is_empty() { format!("temporary directory under '{dir}'") } else { format!("temporary directory under '{dir}' with prefix '{prefix}'") };
    if !cx.should_process(&what, "Create temporary directory")? {
        return Ok(());
    }
    loop {
        let p = format!("{dir}{prefix}{}", letters(6));
        match std::fs::create_dir(&p) {
            Ok(()) => return cx.write(FsItem::value(&p, Some(true))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                let cat = if e.kind() == std::io::ErrorKind::PermissionDenied { "PermissionDenied" } else { "WriteError" };
                return throw("System.IO.IOException", crate::os_text(&e), "NewTemporaryDirectoryWriteError", cat, Value::string(what));
            }
        }
    }
}

fn unblock(cx: &mut Cx) -> R<()> {
    let (paths, literal) = cx.paths();
    for p in paths {
        let list = if literal || !Wildcard::has_wildcards(&p) { vec![cx.sh.resolve_fs_path(&p)] } else { cx.sh.expand_files(&[p], false).unwrap_or_default() };
        for f in list {
            let path = std::path::Path::new(&f);
            if path.is_dir() {
                continue;
            }
            if !path.exists() {
                if literal {
                    cx.err("System.IO.FileNotFoundException", &f, "FileNotFound", "ObjectNotFound", Value::str(&f))?;
                } else {
                    cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), "FileNotFound", "ObjectNotFound", Value::str(&f))?;
                }
                continue;
            }
            if !cx.should_process(&f, "Unblock-File")? {
                continue;
            }
            match std::fs::remove_file(format!("{f}:Zone.Identifier")) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => cx.err("System.ComponentModel.Win32Exception", crate::os_text(&e), "RemoveItemUnableToAccessFile", "ResourceUnavailable", Value::str(&f))?,
                _ => {}
            }
        }
    }
    Ok(())
}

// ---- verbs and cultures ----------------------------------------------------------------

fn verbs(cx: &mut Cx) -> R<()> {
    let names: Vec<Wildcard> = match cx.args.strs("Verb") {
        v if v.is_empty() => vec![Wildcard::new("*", true)],
        v => v.iter().map(|p| Wildcard::new(p, true)).collect(),
    };
    let groups = cx.args.strs("Group");
    for l in include_str!("../data/verbs.tsv").lines() {
        let f: Vec<&str> = l.split('\t').collect();
        let [verb, alias, group, text] = f[..] else { continue };
        if !names.iter().any(|w| w.is_match(verb)) || !groups.is_empty() && !groups.iter().any(|g| g.eq_ignore_ascii_case(group)) {
            continue;
        }
        cx.write(obj("System.Management.Automation.VerbInfo", [("Verb", Value::str(verb)), ("AliasPrefix", Value::str(alias)), ("Group", Value::str(group)), ("Description", Value::str(text))]))?;
    }
    Ok(())
}

fn get_culture(cx: &mut Cx) -> R<()> {
    if cx.switch("ListAvailable") {
        for c in culture::all() {
            cx.write(Value::native(CultureObj(c)))?;
        }
        return Ok(());
    }
    let names = if cx.piped { vec![cx.input.to_str()] } else { cx.args.strs("Name") };
    if names.is_empty() && !cx.args.has("Name") {
        return cx.write(Value::native(CultureObj(culture::current())));
    }
    for n in names {
        match culture::get(&n) {
            Some(c) => cx.write(Value::native(CultureObj(c)))?,
            None => cx.err("System.Globalization.CultureNotFoundException", format!("Culture is not supported. (Parameter 'name')\r\n{n} is an invalid culture identifier."), "ItemNotFoundException", "ObjectNotFound", Value::Str(n))?,
        }
    }
    Ok(())
}

// ---- running code ----------------------------------------------------------------------

struct Discard;
impl Sink for Discard {
    fn write(&mut self, _: &mut Shell, _: Value) -> R<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Measure(std::time::Duration);
impl Cmdlet for Measure {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let Value::Block(b) = cx.args.val("Expression") else { return Ok(()) };
        let item = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        let t = std::time::Instant::now();
        let r = cx.sh.run_block_with(&b, Some(item), &[], &mut Discard);
        self.0 += t.elapsed();
        r
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        cx.write(Value::Span((self.0.as_nanos() / 100) as i64))
    }
}

fn expression(cx: &mut Cx) -> R<()> {
    let t = if cx.piped { cx.input.to_str() } else { cx.str("Command").unwrap_or_default() };
    cx.sh.run_text(&t, None, cx.out)
}

// ---- Update-List -----------------------------------------------------------------------

fn update_list(cx: &mut Cx) -> R<()> {
    let Some(prop) = cx.str("Property") else { return Ok(()) };
    let input = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
    if input.is_null() {
        return cx.err("System.InvalidOperationException", "You must specify the InputObject parameter when the Property parameter is specified.", "MissingInputObjectParameter", "InvalidOperation", Value::Null);
    }
    let Some(v) = cx.sh.try_member(&input, &prop)? else {
        return cx.err("System.InvalidOperationException", format!("The property '{prop}' cannot be found on this object"), "MemberDoesntExist", "InvalidOperation", input);
    };
    let v = v.unwrap_base();
    if !matches!(&v, Value::Array(_)) && !matches!(&v, Value::Native(n) if n.0.obj.methods().iter().any(|m| m.eq_ignore_ascii_case("Add"))) {
        return cx.err("System.Management.Automation.PSInvalidOperationException", "Cannot apply the update because the object is not a supported collection type.", "ApplyFailed", "InvalidOperation", Value::Null);
    }
    let mut call = |m: &str, a: &[Value]| match cx.sh.call_member(&v, m, a) {
        // The reason itself, not that a method failed.
        Err(Flow::Throw(e)) => {
            let inner = cx.sh.get_member(&e.exception, "InnerException")?;
            let x = if inner.is_null() { e.exception.clone() } else { inner };
            let m = cx.sh.get_member(&x, "Message")?.to_str();
            let ty = x.type_name();
            throw(&ty, m, &ty, "NotSpecified", Value::Null)
        }
        r => r.map(|_| ()),
    };
    let list = |n: &str| cx.args.vec(n).iter().map(|x| x.unwrap_base()).collect::<Vec<_>>();
    let new = list("Replace");
    if !new.is_empty() {
        call("Clear", &[])?;
        for x in new {
            call("Add", &[x])?;
        }
    } else {
        for x in list("Remove") {
            call("Remove", &[x])?;
        }
        for x in list("Add") {
            call("Add", &[x])?;
        }
    }
    cx.write(input)
}

struct Update(bool);
impl Cmdlet for Update {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        self.0 |= cx.piped && !cx.input.is_null() || cx.args.has("InputObject");
        update_list(cx)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("Property") {
            return Ok(());
        }
        if self.0 {
            return throw("System.InvalidOperationException", "You must specify the Property parameter when the InputObject parameter is specified.", "MissingPropertyParameter", "InvalidOperation", Value::Null);
        }
        let h = PsHash::table();
        for k in ["Add", "Remove", "Replace"] {
            if cx.args.has(k) {
                h.set_str(k, cx.args.val(k));
            }
        }
        cx.write(Value::hash(h))
    }
}

// ---- Out-GridView and Out-Printer --------------------------------------------------------

/// Numbers in a selection such as `1,3-5`.
fn chosen(s: &str, n: usize) -> Option<Vec<usize>> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("all") || s == "*" {
        return Some((0..n).collect());
    }
    let mut v = vec![];
    for p in s.split([',', ' ']).filter(|p| !p.is_empty()) {
        let (a, b) = p.split_once('-').unwrap_or((p, p));
        let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        if a == 0 || b > n || a > b {
            return None;
        }
        v.extend(a - 1..b);
    }
    Some(v)
}

/// There is no window: a table in the console, with a question for `-PassThru`.
fn grid(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items = if cx.piped { items } else { cx.args.val("InputObject").enumerate().map_or_else(|| cx.args.vec("InputObject"), |v| v) };
    let mode = if cx.switch("PassThru") { "Multiple".into() } else { cx.args.get("OutputMode").map_or("None".into(), |m| m.to_str()) };
    if let Some(t) = cx.str("Title") {
        cx.sh.host.write_line(&t);
    }
    if items.is_empty() {
        return Ok(());
    }
    if &*mode == "None" {
        cx.sh.call_command("Out-Host", &[], Some(items))?;
        return Ok(());
    }
    if cx.sh.host.noninteractive || !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return throw("System.InvalidOperationException", "Out-GridView shows a list in the console and cannot ask for a selection in a session that is not interactive.", "OutGridViewNotInteractive", "InvalidOperation", Value::Null);
    }
    for (i, v) in items.iter().enumerate() {
        let names = cx.sh.prop_names(v)?;
        let mut line = String::new();
        if names.is_empty() || matches!(v, Value::Str(_)) || v.is_number() {
            line = cx.sh.to_str(v)?.to_string();
        } else {
            for n in names.iter().take(6) {
                let x = cx.sh.get_member(v, n)?;
                line.push_str(&format!("{n}={}  ", cx.sh.to_str(&x)?));
            }
        }
        cx.sh.host.write_line(&format!("{:>4}  {line}", i + 1));
    }
    let single = mode.eq_ignore_ascii_case("Single");
    loop {
        let q = if single { "Number of the item (Enter for none): " } else { "Numbers of the items, e.g. 1,3-5 or all (Enter for none): " };
        let Some(a) = cx.sh.host.read_line(q) else { return Ok(()) };
        match chosen(&a, items.len()) {
            Some(v) if !single || v.len() < 2 => {
                for i in v {
                    cx.write(items[i].clone())?;
                }
                return Ok(());
            }
            _ => cx.sh.host.write_line("That is not a valid selection."),
        }
    }
}

fn printer(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items = if cx.piped { items } else { vec![cx.args.val("InputObject")] };
    let lines: Vec<String> = cx.sh.call_command("Out-String", &[("Stream", Value::Bool(true)), ("Width", Value::Int(80))], Some(items))?.iter().map(|l| rsh_core::host::strip_ansi(&l.to_str())).collect();
    let name = cx.str("Name");
    match print::text(name.as_deref(), &lines) {
        Ok(()) => Ok(()),
        Err(m) => throw("System.Drawing.Printing.InvalidPrinterException", m, "InvalidPrinterException", "NotSpecified", Value::Null),
    }
}

#[cfg(windows)]
mod print {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::Graphics::Printing::GetDefaultPrinterW;
    use windows_sys::Win32::Storage::Xps::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Prints lines in a fixed font with a margin on every side.
    pub fn text(name: Option<&str>, lines: &[String]) -> Result<(), String> {
        unsafe {
            let printer = match name {
                Some(n) => wide(n),
                None => {
                    let mut b = vec![0u16; 512];
                    let mut n = b.len() as u32;
                    if GetDefaultPrinterW(b.as_mut_ptr(), &mut n) == 0 {
                        return Err("No printers are installed.".into());
                    }
                    b
                }
            };
            let dc = CreateDCW(wide("WINSPOOL").as_ptr(), printer.as_ptr(), std::ptr::null(), std::ptr::null());
            if dc.is_null() {
                return Err(format!("Settings to access printer '{}' are not valid.", name.unwrap_or("")));
            }
            let title = wide("RustyShell");
            let doc = DOCINFOW { cbSize: std::mem::size_of::<DOCINFOW>() as i32, lpszDocName: title.as_ptr(), lpszOutput: std::ptr::null(), lpszDatatype: std::ptr::null(), fwType: 0 };
            if StartDocW(dc, &doc) <= 0 {
                DeleteDC(dc);
                return Err("The document could not be started.".into());
            }
            let dpi = GetDeviceCaps(dc, LOGPIXELSY as i32);
            let font = CreateFontW(-10 * dpi / 72, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 0, 49, wide("Courier New").as_ptr());
            let (height, top, left) = (dpi * 12 / 72, dpi * 3 / 4, dpi * 3 / 4);
            let bottom = GetDeviceCaps(dc, VERTRES as i32) - top;
            let right = GetDeviceCaps(dc, HORZRES as i32) - left / 2;
            let mut y = bottom;
            let mut open = false;
            for l in lines {
                if y + height > bottom {
                    if open {
                        EndPage(dc);
                    }
                    StartPage(dc);
                    SelectObject(dc, font as _);
                    open = true;
                    y = top;
                }
                let w: Vec<u16> = l.encode_utf16().collect();
                let r = RECT { left, top: y, right, bottom: y + height };
                ExtTextOutW(dc, left, y, ETO_CLIPPED, &r, w.as_ptr(), w.len() as u32, std::ptr::null());
                y += height;
            }
            if open {
                EndPage(dc);
            }
            let ok = EndDoc(dc) > 0;
            DeleteObject(font as _);
            DeleteDC(dc);
            if ok { Ok(()) } else { Err("The document could not be printed.".into()) }
        }
    }
}
#[cfg(not(windows))]
mod print {
    pub fn text(_: Option<&str>, _: &[String]) -> Result<(), String> {
        Err("Printing needs Windows.".into())
    }
}

static VIEWS: &[ViewDef] = &[
    ViewDef { types: &["System.Enum"], group: None, kind: ViewKind::List(&[col("Value", 0, Get::F(|sh, v| Ok(sh.to_str(v)?.to_string())))]) },
    ViewDef { types: &["System.Guid"], group: None, kind: ViewKind::Table { autosize: false, cols: &[col("Guid", 36, Get::F(|sh, v| Ok(sh.to_str(v)?.to_string())))] } },
    ViewDef {
        types: &["System.Globalization.CultureInfo"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[col("LCID", 16, Get::P("LCID")), col("Name", 16, Get::P("Name")), col("DisplayName", 0, Get::P("DisplayName"))] },
    },
];

pub fn register(sh: &mut Shell) {
    register_views(VIEWS);
    add(
        sh,
        &[
            ("join-string", CmdletEntry::New(|| Box::<Join>::default())),
            ("new-guid", CmdletEntry::Proc(new_guid)),
            ("new-temporaryfile", CmdletEntry::Proc(temp_file)),
            ("new-temporarydirectory", CmdletEntry::Proc(temp_folder)),
            ("unblock-file", CmdletEntry::Proc(unblock)),
            ("get-verb", CmdletEntry::Proc(verbs)),
            ("get-culture", CmdletEntry::Proc(get_culture)),
            ("get-uiculture", CmdletEntry::Proc(|cx| cx.write(Value::native(CultureObj(culture::ui()))))),
            ("measure-command", CmdletEntry::New(|| Box::<Measure>::default())),
            ("invoke-expression", CmdletEntry::Proc(expression)),
            ("update-list", CmdletEntry::New(|| Box::new(Update(false)))),
            ("out-gridview", CmdletEntry::All(grid)),
            ("out-printer", CmdletEntry::All(printer)),
        ],
    );
}
