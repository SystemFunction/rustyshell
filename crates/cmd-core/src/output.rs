//! `Write-*`, `Out-*`, `Format-*` and `Read-Host`.

use crate::add;
use rsh_core::encoding::Enc;
use rsh_core::ast::Source;
use rsh_core::error::{io, throw, ErrorRecord, Exception, Position};
use crate::formatdata::named;
use rsh_core::format::{self, cell, group_text, list_view, scalar_text, table_view, Align, Column, Doc, FormatDoc, Formatter, HostSink, Selector, ViewDef, ViewKind};
use rsh_core::host::{color_code, style};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry::*, Cx, Sink};
use rsh_core::propexpr::{PropExpr, PropKind};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::io::Write;

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("write-host", Proc(write_host)),
        ("write-error", Proc(write_error)),
        ("write-warning", Proc(|cx| message(cx, 3))),
        ("write-verbose", Proc(|cx| message(cx, 4))),
        ("write-debug", Proc(|cx| message(cx, 5))),
        ("write-information", Proc(write_information)),
        ("write-progress", Proc(write_progress)),
        ("read-host", Proc(read_host)),
        ("out-host", New(|| Box::new(OutHost(None)))),
        ("out-default", New(|| Box::new(OutHost(None)))),
        ("out-string", New(|| Box::new(OutString::default()))),
        ("out-file", New(|| Box::new(OutFile::default()))),
        ("format-table", All(format_table)),
        ("format-list", All(format_list)),
        ("format-wide", All(format_wide)),
        ("format-custom", All(format_custom)),
    ]);
}

// ---- Write-* --------------------------------------------------------------------

/// Text of `Write-Host` arguments: elements joined by the separator.
fn host_text(sh: &mut Shell, v: &Value, sep: &str) -> R<String> {
    if let Value::Hash(h) = v {
        let mut o = Vec::new();
        for (k, x) in h.entries() {
            o.push(format!("[{}, {}]", sh.to_text(&k)?, sh.to_text(&x)?));
        }
        return Ok(o.join(sep));
    }
    match v.enumerate() {
        Some(items) => {
            let mut o = Vec::new();
            for x in items {
                o.push(if x.enumerate().is_some() || matches!(x, Value::Hash(_)) { host_text(sh, &x, sep)? } else { sh.to_text(&x)?.to_string() });
            }
            Ok(o.join(sep))
        }
        None => Ok(sh.to_text(v)?.to_string()),
    }
}

fn write_host(cx: &mut Cx) -> R<()> {
    let v = if cx.piped { cx.input.clone() } else { cx.args.val("Object") };
    let sep = match cx.args.get("Separator") {
        Some(s) => {
            let s = s.clone();
            host_text(cx.sh, &s, " ")?
        }
        None => " ".into(),
    };
    let t = host_text(cx.sh, &v, &sep)?;
    let mut s = String::with_capacity(t.len() + 16);
    let col = |n: &str, cx: &Cx| cx.args.get(n).and_then(|c| c.as_i64());
    let (fg, bg) = (col("ForegroundColor", cx), col("BackgroundColor", cx));
    if let Some(c) = fg {
        s.push_str(&color_code(c as u8, false));
    }
    if let Some(c) = bg {
        s.push_str(&color_code(c as u8, true));
    }
    s.push_str(&t);
    if fg.or(bg).is_some() {
        s.push_str("\x1b[0m");
    }
    if !cx.switch("NoNewline") {
        s.push_str("\r\n");
    }
    cx.sh.write_host_text(&s, &t)
}

fn message(cx: &mut Cx, n: usize) -> R<()> {
    let m = cx.str("Message").unwrap_or_else(|| "".into());
    match n {
        3 => cx.sh.warn(&m),
        4 => cx.sh.verbose(&m),
        _ => cx.sh.debug(&m),
    }
}

fn write_information(cx: &mut Cx) -> R<()> {
    let d = cx.args.val("MessageData");
    let t = cx.sh.to_str(&d)?;
    let tags = Value::array(cx.args.strs("Tags").into_iter().map(Value::Str).collect());
    let rec = info_record(d, tags, "Write-Information");
    cx.sh.write_stream(6, &t, rec)
}

pub fn info_record(d: Value, tags: Value, source: &str) -> Value {
    obj("System.Management.Automation.InformationRecord", [
        ("MessageData", d.clone()),
        ("Source", Value::str(source)),
        ("TimeGenerated", Value::Date(rsh_core::datetime::DateTime::now())),
        ("Tags", tags),
        ("User", Value::string(std::env::var("USERNAME").unwrap_or_default())),
        ("Computer", Value::string(std::env::var("COMPUTERNAME").unwrap_or_default())),
        ("ProcessId", Value::Int(std::process::id() as i32)),
        ("ToString", Value::Str(d.to_str())),
    ])
}

fn write_error(cx: &mut Cx) -> R<()> {
    let e = if let Some(r) = cx.args.get("ErrorRecord").and_then(rsh_core::types::as_error_record) {
        let mut r = (*r).clone();
        r.fatal = std::cell::Cell::new(false);
        r.serial = rsh_core::pipeline::next_serial();
        r
    } else {
        let msg = cx.str("Message");
        let ex = match cx.args.get("Exception") {
            Some(x) => x.clone(),
            None => Value::native(Exception::new("Microsoft.PowerShell.Commands.WriteErrorException", msg.as_deref().unwrap_or(""))),
        };
        let cat = cx.args.get("Category").map_or_else(|| "NotSpecified".into(), |c| c.to_str());
        let id = cx.str("ErrorId").unwrap_or_else(|| ex.type_name());
        let mut e = ErrorRecord::from_exception(ex, &id, &cat, cx.args.val("TargetObject"));
        if let (Some(m), true) = (msg, cx.args.has("Exception")) {
            *e.details.borrow_mut() = Some(m);
        }
        if let Some(a) = cx.str("CategoryActivity") {
            *e.activity.borrow_mut() = a;
        }
        if let Some(a) = cx.str("CategoryReason") {
            e.reason = a;
        }
        e
    };
    // Reported on behalf of the function that called Write-Error.
    let mut e = e;
    let frame = cx.sh.frames.last().cloned();
    if let Some(f) = &frame {
        if !f.is_script && &*f.name != "<ScriptBlock>" {
            *e.command.borrow_mut() = Some(f.name.clone());
        }
        if !e.id.contains(',') {
            e.id = format!("{},{}", e.id, f.name).into();
        }
    }
    if e.activity.borrow().is_empty() {
        *e.activity.borrow_mut() = "Write-Error".into();
    }
    // The position is the call of that function; at the top there is none.
    let pos = match &frame {
        Some(f) if !f.src.text.is_empty() => Position { src: f.src.clone(), span: f.call_span },
        _ => Position { src: Source::new("", None), span: (0, 0) },
    };
    *e.pos.borrow_mut() = Some(pos);
    cx.error(e)
}

fn write_progress(cx: &mut Cx) -> R<()> {
    if cx.switch("Completed") {
        cx.sh.host.clear_progress();
        return Ok(());
    }
    if !matches!(cx.sh.pref(cx.sh.syms.progress), rsh_core::binder::Pref::Continue) {
        return Ok(());
    }
    let (a, s) = (cx.str("Activity").unwrap_or_else(|| "".into()), cx.str("Status").unwrap_or_else(|| "Processing".into()));
    let p = cx.int("PercentComplete").unwrap_or(-1);
    cx.sh.host.progress(&a, &s, p);
    Ok(())
}

fn read_host(cx: &mut Cx) -> R<()> {
    let p = cx.args.vec("Prompt").iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>().join(" ");
    if cx.sh.host.noninteractive {
        return throw("System.Management.Automation.PSInvalidOperationException", "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.", "InvalidOperation,Microsoft.PowerShell.Commands.ReadHostCommand", "InvalidOperation", Value::Null);
    }
    let p = if p.is_empty() { p } else { format!("{p}: ") };
    if cx.switch("AsSecureString") {
        let s = cx.sh.host.read_secret(&p).unwrap_or_default();
        return cx.write(Value::native(rsh_core::dotnet::Secure::new(&s)));
    }
    let l = if cx.switch("MaskInput") { cx.sh.host.read_secret(&p) } else { cx.sh.host.read_line(&p) };
    match l {
        Some(l) => cx.write(Value::string(l)),
        None => {
            cx.sh.check_interrupt()?;
            cx.write(Value::Null)
        }
    }
}

// ---- Out-* ---------------------------------------------------------------------------

struct OutHost(Option<HostSink>);
impl Cmdlet for OutHost {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.0 = Some(HostSink::new(cx.sh));
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if !cx.piped && v.is_null() {
            return Ok(());
        }
        self.0.as_mut().unwrap().write(cx.sh, v)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        self.0.as_mut().unwrap().finish(cx.sh)
    }
}

#[derive(Default)]
struct OutString {
    fmt: Option<Formatter>,
    buf: String,
}
impl OutString {
    fn drain(&mut self, cx: &mut Cx, all: bool) -> R<()> {
        if cx.switch("Stream") {
            while let Some(i) = self.buf.find('\n') {
                let l: String = self.buf.drain(..=i).collect();
                cx.write(Value::str(l.trim_end_matches(['\n', '\r'])))?;
            }
        } else if all {
            let s = std::mem::take(&mut self.buf);
            cx.write(Value::string(s))?;
        }
        Ok(())
    }
}
impl Cmdlet for OutString {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.fmt = Some(match cx.int("Width") {
            Some(w) => Formatter::new(w.max(1) as usize),
            None => Formatter::unbounded(cx.sh.host.width()),
        });
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if !cx.piped && v.is_null() {
            return Ok(());
        }
        let nl = if cx.switch("NoNewline") { "" } else { "\r\n" };
        let buf = &mut self.buf;
        self.fmt.as_mut().unwrap().write(cx.sh, &v, &mut |l| {
            buf.push_str(&style().plain(l));
            buf.push_str(nl);
        })?;
        self.drain(cx, false)
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let nl = if cx.switch("NoNewline") { "" } else { "\r\n" };
        let buf = &mut self.buf;
        self.fmt.as_mut().unwrap().finish(cx.sh, &mut |l| {
            buf.push_str(&style().plain(l));
            buf.push_str(nl);
        })?;
        self.drain(cx, true)
    }
}

#[derive(Default)]
struct OutFile {
    fmt: Option<Formatter>,
    file: Option<std::io::BufWriter<std::fs::File>>,
    path: String,
    enc: Option<Enc>,
}
impl OutFile {
    fn put(&mut self, cx: &mut Cx, v: Option<Value>) -> R<()> {
        let nl = if cx.switch("NoNewline") { "" } else { "\r\n" };
        let mut b = String::new();
        let mut emit = |l: &str| {
            b.push_str(&style().plain(l));
            b.push_str(nl);
        };
        let f = self.fmt.as_mut().unwrap();
        match v {
            Some(v) => f.write(cx.sh, &v, &mut emit)?,
            None => f.finish(cx.sh, &mut emit)?,
        }
        if let Some(o) = &mut self.file {
            io(o.write_all(&self.enc.unwrap_or(Enc::Utf8).encode(&b)), &self.path)?;
        }
        Ok(())
    }
}
impl Cmdlet for OutFile {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        let p = cx.str("LiteralPath").or_else(|| cx.str("FilePath")).unwrap_or_else(|| "".into());
        self.path = cx.sh.resolve_fs_path(&p);
        self.fmt = Some(match cx.int("Width") {
            Some(w) => Formatter::new(w.max(1) as usize),
            None => Formatter::unbounded(cx.sh.host.width()),
        });
        self.enc = cx.args.get("Encoding").and_then(Enc::from_value);
        if !cx.should_process(&self.path.clone(), "Output to File")? {
            return Ok(());
        }
        self.file = Some(open_for_write(&self.path, cx.switch("Append"), cx.switch("NoClobber"), cx.switch("Force"), &mut self.enc)?);
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if !cx.piped && v.is_null() {
            return Ok(());
        }
        self.put(cx, Some(v))
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        self.put(cx, None)?;
        if let Some(f) = &mut self.file {
            io(f.flush(), &self.path)?;
        }
        Ok(())
    }
}

/// Opens an output file, writes the byte order mark where one belongs and,
/// when appending, keeps the encoding the file already has.
pub fn open_for_write(p: &str, append: bool, no_clobber: bool, force: bool, enc: &mut Option<Enc>) -> R<std::io::BufWriter<std::fs::File>> {
    let old = std::fs::metadata(p).ok();
    if no_clobber && !append && old.is_some() {
        return throw("System.IO.IOException", format!("The file '{p}' already exists."), "NoClobber", "ResourceExists", Value::str(p));
    }
    if let (true, Some(m)) = (force, &old) {
        let mut a = m.permissions();
        if a.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            a.set_readonly(false);
            let _ = std::fs::set_permissions(p, a);
        }
    }
    let fresh = !append || old.as_ref().is_none_or(|m| m.len() == 0);
    if !fresh && enc.is_none() {
        let mut head = [0u8; 4];
        if let Ok(mut f) = std::fs::File::open(p) {
            use std::io::Read;
            let n = f.read(&mut head).unwrap_or(0);
            *enc = rsh_core::encoding::detect_bom(&head[..n]).map(|x| x.0);
        }
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    let f = match o.open(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return throw("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'."), "FileOpenFailure", "OpenError", Value::str(p));
        }
        r => io(r, p)?,
    };
    let mut w = std::io::BufWriter::with_capacity(1 << 16, f);
    if fresh {
        io(w.write_all(enc.unwrap_or(Enc::Utf8).bom()), p)?;
    }
    Ok(w)
}

// ---- Format-* ----------------------------------------------------------------------------

struct Grouping {
    by: Option<PropExpr>,
    view: Option<(&'static str, format::Get)>,
    last: Option<String>,
}
impl Grouping {
    fn new(cx: &mut Cx, view: Option<(&'static str, format::Get)>) -> R<Self> {
        let by = match cx.args.get("GroupBy").cloned() {
            Some(v) => Some(PropExpr::parse(cx.sh, &v)?),
            None => None,
        };
        Ok(Grouping { by, view, last: None })
    }
    /// Header text when `v` starts a new group.
    fn next(&mut self, cx: &mut Cx, v: &Value) -> R<Option<String>> {
        let t = if let Some(p) = &self.by {
            let x = p.eval(cx.sh, v)?.unwrap_or(Value::Null);
            format!("   {}: {}", p.label, cell(cx.sh, &x)?)
        } else if let Some((l, g)) = self.view {
            format!("{l}{}", group_text(cx.sh, v, g)?)
        } else {
            return Ok(None);
        };
        if self.last.as_ref() == Some(&t) {
            return Ok(None);
        }
        self.last = Some(t.clone());
        Ok(Some(t))
    }
}

fn unroll(items: Vec<Value>) -> Vec<Value> {
    items
        .into_iter()
        .flat_map(|v| match &v {
            Value::Hash(h) => h.entries().into_iter().map(|(k, x)| obj("System.Collections.DictionaryEntry", [("Name", k.clone()), ("Key", k), ("Value", x)])).collect(),
            Value::Array(a) => a.items.borrow().clone(),
            _ => vec![v],
        })
        .collect()
}

/// `-Property` and `-ExcludeProperty`, with wildcards resolved on `first`.
fn selectors(cx: &mut Cx, first: &Value) -> R<Option<Vec<PropExpr>>> {
    let mut p = cx.args.vec("Property");
    let ex: Vec<Wildcard> = cx.args.strs("ExcludeProperty").iter().map(|s| Wildcard::new(s, true)).collect();
    if p.is_empty() {
        if ex.is_empty() {
            return Ok(None);
        }
        p.push(Value::str("*"));
    }
    let mut o: Vec<PropExpr> = Vec::new();
    for e in PropExpr::parse_all(cx.sh, &p)? {
        for q in e.expand(cx.sh, first)? {
            let dup = matches!(e.kind, PropKind::Wild(_)) && o.iter().any(|x| eq_ci(&x.label, &q.label));
            if !dup && !ex.iter().any(|w| w.is_match(&q.label)) {
                o.push(q);
            }
        }
    }
    Ok(Some(o))
}

/// Text instead of a table for strings and numbers without `-Property`.
fn all_scalar(cx: &mut Cx, items: &[Value]) -> R<Option<Vec<String>>> {
    let mut o = Vec::new();
    for v in items {
        match scalar_text(cx.sh, v)? {
            Some(t) => o.extend(t.split('\n').map(|l| l.trim_end_matches('\r').to_string())),
            None => return Ok(None),
        }
    }
    Ok(Some(o))
}

fn format_table(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items = unroll(items).into_iter().filter(|v| !v.is_null()).collect();
    table_of(cx, items)
}

/// Cell of a calculated column; `-DisplayError` marks the ones that failed.
fn checked(cx: &mut Cx, text: String, failed: &mut Vec<String>) -> String {
    match cx.sh.state.column_failed.take() {
        Some(t) => {
            if cx.switch("ShowError") {
                failed.push(t);
            }
            if cx.switch("DisplayError") { "#ERR".into() } else { text }
        }
        None => text,
    }
}

/// `-ShowError` lists the expressions that failed.
fn report(cx: &mut Cx, failed: Vec<String>) -> R<()> {
    for t in failed {
        let r = ErrorRecord::new("System.Management.Automation.RuntimeException", format!("Failed to evaluate expression \"{t}\"."), "mshExpressionError", "NotSpecified", Value::Null);
        cx.sh.write_error(std::rc::Rc::new(r))?;
    }
    Ok(())
}

fn table_of(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let Some(first) = items.first().cloned() else { return Ok(()) };
    // Text and numbers have no columns, whatever properties are asked for.
    {
        if let Some(t) = all_scalar(cx, &items)? {
            return cx.write(Value::native(FormatDoc(Doc::Text(t))));
        }
        // Text and numbers are written between the tables of other objects.
        let mut runs: Vec<(bool, Vec<Value>)> = Vec::new();
        for v in &items {
            let plain = scalar_text(cx.sh, v)?.is_some();
            match runs.last_mut() {
                Some(r) if r.0 == plain => r.1.push(v.clone()),
                _ => runs.push((plain, vec![v.clone()])),
            }
        }
        if runs.len() > 1 {
            for (_, r) in runs {
                table_of(cx, r)?;
            }
            return Ok(());
        }
    }
    let sel = selectors(cx, &first)?;
    if cx.args.has("Property") {
        named(cx, &first, "Table", |_| false)?;
    }
    let plain = sel.is_none();
    let (sels, view, auto): (Vec<Selector>, _, bool) = match sel {
        Some(p) => (p.iter().map(|p| p.selector()).collect(), None, false),
        None => match named(cx, &first, "Table", |k| matches!(k, ViewKind::Table { .. }))? {
            Some(ViewDef { group, kind: ViewKind::Table { cols, autosize }, .. }) => (format::view_columns(cols), *group, *autosize),
            _ => table_view(cx.sh, &first)?,
        },
    };
    let wrap = cx.switch("Wrap") || plain && format::view_wraps(&first);
    let auto = auto || cx.switch("AutoSize");
    let mut cols: Vec<Column> = sels.iter().map(|s| Column { label: s.label.to_string(), width: if cx.switch("AutoSize") { 0 } else { s.width }, align: s.align, custom: format::custom_label(cx.sh, s, &first) }).collect();
    let mut g = Grouping::new(cx, view)?;
    let mut groups: Vec<(Option<String>, Vec<Vec<String>>)> = Vec::new();
    let mut failed = Vec::new();
    cx.sh.state.column_failed = None;
    for (i, v) in items.iter().enumerate() {
        let mut row = Vec::with_capacity(sels.len());
        for (k, s) in sels.iter().enumerate() {
            let (t, num) = s.eval(cx.sh, v)?;
            let t = checked(cx, t, &mut failed);
            if i == 0 && cols[k].align == Align::Auto {
                cols[k].align = if num { Align::Right } else { Align::Left };
            }
            row.push(t);
        }
        match g.next(cx, v)? {
            Some(h) => groups.push((Some(h), vec![row])),
            None if groups.is_empty() => groups.push((None, vec![row])),
            None => groups.last_mut().unwrap().1.push(row),
        }
    }
    // Columns given by name keep their full width unless space runs out.
    let doc = Doc::Table { cols, groups, autosize: auto, wrap, hide_headers: cx.switch("HideTableHeaders"), repeat: cx.switch("RepeatHeader") };
    cx.write(Value::native(FormatDoc(doc)))?;
    report(cx, failed)
}

fn format_list(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items: Vec<Value> = unroll(items).into_iter().filter(|v| !v.is_null()).collect();
    let mut groups: Vec<(Option<String>, Vec<Vec<(String, String)>>)> = Vec::new();
    let mut g = Grouping::new(cx, None)?;
    let mut text = Vec::new();
    let mut failed = Vec::new();
    cx.sh.state.column_failed = None;
    for v in &items {
        if let Some(t) = scalar_text(cx.sh, v)? {
            text.extend(t.split('\n').map(|l| l.trim_end_matches('\r').to_string()));
            continue;
        }
        let sel = selectors(cx, v)?;
        let rows = match sel {
            Some(p) => {
                let mut o = Vec::new();
                for q in p {
                    let s = q.selector();
                    let t = s.item(cx.sh, v)?;
                    o.push((s.label.to_string(), checked(cx, t, &mut failed)));
                }
                o
            }
            None => {
                if let Some(ViewDef { kind: ViewKind::List(c), .. }) = named(cx, v, "List", |k| matches!(k, ViewKind::List(c) if !c.is_empty()))? {
                    format::list_items(cx.sh, v, c)?
                } else {
                    list_view(cx.sh, v)?
                }
            }
        };
        match g.next(cx, v)? {
            Some(h) => groups.push((Some(h), vec![rows])),
            None if groups.is_empty() => groups.push((None, vec![rows])),
            None => groups.last_mut().unwrap().1.push(rows),
        }
    }
    if !text.is_empty() {
        cx.write(Value::native(FormatDoc(Doc::Text(text))))?;
    }
    if groups.is_empty() {
        return Ok(());
    }
    cx.write(Value::native(FormatDoc(Doc::List { groups })))?;
    report(cx, failed)
}

fn format_wide(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let items: Vec<Value> = unroll(items).into_iter().filter(|v| !v.is_null()).collect();
    let p = match cx.args.get("Property").cloned() {
        Some(v) => Some(PropExpr::parse(cx.sh, &v)?),
        None => None,
    };
    if !items.is_empty() {
        // Plain values are printed one per line.
        if let Some(t) = all_scalar(cx, &items)? {
            return cx.write(Value::native(FormatDoc(Doc::Text(t))));
        }
    }
    let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
    let mut g = Grouping::new(cx, None)?;
    let mut n = cx.int("Column").unwrap_or(0).max(0) as usize;
    let is_wide = |k: &ViewKind| matches!(k, ViewKind::Wide(..));
    for v in &items {
        let view = match named(cx, v, "Wide", is_wide)? {
            None if p.is_none() => format::find_kind(&v.type_names(), is_wide),
            d => d,
        };
        let t = match &p {
            None if view.is_some() => {
                let Some(ViewDef { kind: ViewKind::Wide(c, get), .. }) = view else { continue };
                if n == 0 {
                    n = *c;
                }
                group_text(cx.sh, v, *get)?
            }
            Some(p) => match p.expand(cx.sh, v)?.first() {
                Some(q) => q.selector().eval(cx.sh, v)?.0,
                None => String::new(),
            },
            None => match scalar_text(cx.sh, v)? {
                Some(t) => t,
                None => {
                    let names = cx.sh.prop_names(v)?;
                    let n = names.iter().find(|n| n.eq_ignore_ascii_case("Name")).or_else(|| names.iter().find(|n| n.to_ascii_lowercase().ends_with("name"))).or(names.first()).cloned();
                    match n {
                        Some(n) => {
                            let x = cx.sh.get_member(v, &n)?;
                            let t = cell(cx.sh, &x)?;
                            if &*v.type_name() == "System.IO.DirectoryInfo" { format!("[{t}]") } else { t }
                        }
                        None => v.to_string_lossy(),
                    }
                }
            },
        };
        match g.next(cx, v)? {
            Some(h) => groups.push((Some(h), vec![t])),
            None if groups.is_empty() => groups.push((None, vec![t])),
            None => groups.last_mut().unwrap().1.push(t),
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    let doc = Doc::Wide { groups, cols: if n == 0 { 2 } else { n }, autosize: cx.switch("AutoSize") };
    cx.write(Value::native(FormatDoc(doc)))
}

fn format_custom(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let depth = cx.int("Depth").unwrap_or(5).max(1) as usize;
    let mut o = vec![String::new()];
    let is_custom = |k: &ViewKind| matches!(k, ViewKind::Custom(_));
    for v in items.iter().filter(|v| !v.is_null()) {
        let sel = selectors(cx, v)?;
        let view = match named(cx, v, "Custom", is_custom)? {
            None if sel.is_none() => format::find_kind(&v.type_names(), is_custom),
            d => d,
        };
        if let Some(ViewDef { kind: ViewKind::Custom(g), .. }) = view {
            let t = group_text(cx.sh, v, *g)?;
            o.extend(t.split('\n').map(String::from));
            o.push(String::new());
            continue;
        }
        custom(cx.sh, v, sel, 0, depth, &mut o)?;
        o.push(String::new());
    }
    cx.write(Value::native(FormatDoc(Doc::Text(o))))
}

/// Nested `class X { Name = Value }` notation.
fn custom(sh: &mut Shell, v: &Value, sel: Option<Vec<PropExpr>>, ind: usize, depth: usize, o: &mut Vec<String>) -> R<()> {
    let pad = "  ".repeat(ind);
    if let Some(t) = scalar_text(sh, v)? {
        o.push(format!("{pad}{t}"));
        return Ok(());
    }
    let t = v.type_name();
    o.push(format!("{pad}class {}", t.rsplit('.').next().unwrap_or(&t)));
    o.push(format!("{pad}{{"));
    let props = match sel {
        Some(p) => p,
        None => sh.prop_names(v)?.iter().map(|n| PropExpr::name(n)).collect(),
    };
    for p in props {
        let x = p.eval(sh, v)?.unwrap_or(Value::Null);
        match (&x, x.enumerate()) {
            (Value::Null, _) => o.push(format!("{pad}  {} = ", p.label)),
            (_, Some(items)) => {
                o.push(format!("{pad}  {} = ", p.label));
                o.push(format!("{pad}    ["));
                for i in items.iter().take(4) {
                    if depth > ind + 1 {
                        custom(sh, i, None, ind + 3, depth, o)?;
                    } else {
                        o.push(format!("{pad}      {}", cell(sh, i)?));
                    }
                }
                if items.len() > 4 {
                    o.push(format!("{pad}      …"));
                }
                o.push(format!("{pad}    ]"));
                o.push(format!("{pad}    "));
            }
            (Value::Obj(_) | Value::Native(_), _) if depth > ind + 1 && scalar_text(sh, &x)?.is_none() => {
                o.push(format!("{pad}  {} = ", p.label));
                custom(sh, &x, None, ind + 2, depth, o)?;
            }
            _ => o.push(format!("{pad}  {} = {}", p.label, cell(sh, &x)?)),
        }
    }
    o.push(format!("{pad}}}"));
    Ok(())
}
