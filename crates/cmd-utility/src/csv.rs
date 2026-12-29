//! ConvertTo-, ConvertFrom-, Export- and Import-Csv.

use crate::{add, files, net_text};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::value::*;
use std::io::Write;
use std::rc::Rc;

fn delimiter(cx: &Cx) -> char {
    if cx.switch("UseCulture") {
        return rsh_core::culture::current().list_sep.chars().next().unwrap_or(',');
    }
    match cx.args.get("Delimiter") {
        Some(Value::Char(c)) => *c,
        Some(v) => v.to_str().chars().next().unwrap_or(','),
        None => ',',
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Quotes {
    Never,
    Always,
    Needed,
}

struct Writer {
    delim: char,
    quotes: Quotes,
    /// Columns to quote; the others stay plain.
    fields: Option<Vec<String>>,
    names: Option<Vec<Rc<str>>>,
}

impl Writer {
    fn new(cx: &mut Cx) -> R<Writer> {
        let fields = cx.args.has("QuoteFields").then(|| cx.args.strs("QuoteFields").iter().map(|s| s.to_lowercase()).collect());
        if fields.is_some() && cx.args.has("UseQuotes") {
            return throw("System.InvalidOperationException", "You must specify either the -UseQuotes or -QuoteFields parameters, but not both.", "CannotSpecifyQuoteFieldsAndUseQuotes", "InvalidData", Value::Null);
        }
        if cx.switch("IncludeTypeInformation") && cx.switch("NoTypeInformation") {
            return throw("System.InvalidOperationException", "You must specify either the -IncludeTypeInformation or -NoTypeInformation parameters, but not both.", "CannotSpecifyIncludeTypeInformationAndNoTypeInformation", "InvalidData", Value::Null);
        }
        let quotes = match cx.str("UseQuotes").as_deref().map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("never") => Quotes::Never,
            Some("asneeded") => Quotes::Needed,
            _ => Quotes::Always,
        };
        Ok(Writer { delim: delimiter(cx), quotes, fields, names: None })
    }

    fn field(&self, name: &str, v: &str, o: &mut String) {
        let quote = match &self.fields {
            Some(f) => f.iter().any(|x| *x == name.to_lowercase()),
            None => match self.quotes {
                Quotes::Always => true,
                Quotes::Never => false,
                Quotes::Needed => v.contains([self.delim, '\n', '"']),
            },
        };
        if !quote {
            o.push_str(v);
            return;
        }
        o.push('"');
        if v.contains('"') {
            o.push_str(&v.replace('"', "\"\""));
        } else {
            o.push_str(v);
        }
        o.push('"');
    }

    fn header(&self) -> String {
        let mut o = String::new();
        for (i, n) in self.names.iter().flatten().enumerate() {
            if i > 0 {
                o.push(self.delim);
            }
            self.field(n, n, &mut o);
        }
        o
    }

    fn row(&self, sh: &mut Shell, v: &Value, o: &mut String) -> R<()> {
        for (i, n) in self.names.iter().flatten().enumerate() {
            if i > 0 {
                o.push(self.delim);
            }
            let x = member(sh, v, n)?;
            if let Some(t) = net_text(sh, &x)? {
                self.field(n, &t, o);
            }
        }
        Ok(())
    }
}

/// A column value; missing and failing properties are null.
fn member(sh: &mut Shell, v: &Value, n: &str) -> R<Value> {
    // Plain records need no lookup through the interpreter.
    if let Value::Obj(o) = v {
        if let Some(Member::Note(x)) = o.members.borrow().get(n) {
            return Ok(x.clone());
        }
    }
    if let Value::Hash(h) = v {
        if let Some(x) = h.get_str(n) {
            return Ok(x);
        }
    }
    match sh.try_member(v, n) {
        Ok(x) => Ok(x.unwrap_or(Value::Null)),
        Err(Flow::Throw(_)) => Ok(Value::Null),
        Err(e) => Err(e),
    }
}

fn columns(sh: &mut Shell, v: &Value) -> R<Vec<Rc<str>>> {
    Ok(match v {
        Value::Hash(h) => h.keys().iter().map(|k| k.to_str()).collect(),
        _ => sh.prop_names(v)?.into_iter().filter(|n| &**n != "ToString").collect(),
    })
}

fn type_line(v: &Value) -> String {
    match v.type_names().first() {
        Some(t) => format!("#TYPE {}", t.strip_prefix("CSV:").unwrap_or(t)),
        None => "#TYPE".into(),
    }
}

fn input(cx: &mut Cx) -> R<Option<Value>> {
    let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
    if v.is_null() {
        cx.err("System.Management.Automation.ParameterBindingValidationException", "Cannot bind argument to parameter 'InputObject' because it is null.", "ParameterArgumentValidationErrorNullNotAllowed", "InvalidData", Value::Null)?;
        return Ok(None);
    }
    Ok(Some(v))
}

#[derive(Default)]
struct ToCsv(Option<Writer>);
impl Cmdlet for ToCsv {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.0 = Some(Writer::new(cx)?);
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let Some(v) = input(cx)? else { return Ok(()) };
        let w = self.0.as_mut().unwrap();
        if w.names.is_none() {
            w.names = Some(columns(cx.sh, &v)?);
            if cx.switch("IncludeTypeInformation") {
                cx.write(Value::string(type_line(&v)))?;
            }
            if !cx.switch("NoHeader") {
                let h = w.header();
                if !h.is_empty() {
                    cx.write(Value::string(h))?;
                }
            }
        }
        let mut o = String::new();
        w.row(cx.sh, &v, &mut o)?;
        if o.is_empty() { Ok(()) } else { cx.write(Value::string(o)) }
    }
}

#[derive(Default)]
struct Export {
    w: Option<Writer>,
    out: Option<files::Out>,
    enc: Option<rsh_core::encoding::Enc>,
    path: String,
    /// Columns that the file already has.
    old: Option<Vec<Rc<str>>>,
}
impl Export {
    fn put(&mut self, line: &str) -> R<()> {
        let enc = self.enc.unwrap_or(rsh_core::encoding::Enc::Utf8);
        let f = self.out.as_mut().unwrap();
        let r = if enc.bom().is_empty() && enc == rsh_core::encoding::Enc::Utf8 { f.write_all(line.as_bytes()).and_then(|_| f.write_all(b"\r\n")) } else { f.write_all(&enc.encode(&format!("{line}\r\n"))) };
        rsh_core::error::io(r, &self.path)
    }
}
impl Cmdlet for Export {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("Path") == cx.args.has("LiteralPath") {
            return throw("System.InvalidOperationException", "You must specify either the -Path or -LiteralPath parameters, but not both.", "CannotSpecifyPathAndLiteralPath", "InvalidData", Value::Null);
        }
        let append = cx.switch("Append");
        if append && cx.switch("NoHeader") {
            return throw("System.InvalidOperationException", "You must specify either the -Append or -NoHeader parameters, but not both.", "CannotSpecifyBothAppendAndNoHeader", "InvalidData", Value::Null);
        }
        let w = Writer::new(cx)?;
        let given = cx.paths().0.first().cloned().unwrap_or_default();
        if !cx.should_process(&given, "Export-Csv")? {
            return Ok(());
        }
        self.path = files::target(cx)?;
        self.enc = files::encoding(cx);
        if append && std::fs::metadata(&self.path).is_ok_and(|m| m.len() > 0) {
            let t = files::read(&self.path, self.enc)?;
            let mut p = Parser::new(&t, w.delim);
            p.type_line();
            self.old = p.header()?;
        }
        self.out = Some(files::create(&self.path, append, cx.switch("NoClobber"), cx.switch("Force"), &mut self.enc)?);
        self.w = Some(w);
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let Some(v) = input(cx)? else { return Ok(()) };
        if self.w.is_none() {
            return Ok(());
        }
        if self.w.as_ref().unwrap().names.is_none() {
            let names = columns(cx.sh, &v)?;
            if let Some(old) = self.old.take() {
                if !cx.switch("Force") {
                    if let Some(miss) = old.iter().find(|o| !names.iter().any(|n| eq_ci(n, o))) {
                        let p = cx.paths().0.first().cloned().unwrap_or_default();
                        return throw(
                            "System.InvalidOperationException",
                            format!("Cannot append CSV content to the following file: {p}. The appended object does not have a property that corresponds to the following column: {miss}. To continue with mismatched properties, add the -Force parameter, and then retry the command."),
                            "CannotAppendCsvWithMismatchedPropertyNames",
                            "InvalidData",
                            v,
                        );
                    }
                }
                self.w.as_mut().unwrap().names = Some(old);
            } else {
                self.w.as_mut().unwrap().names = Some(names);
                if cx.switch("IncludeTypeInformation") {
                    self.put(&type_line(&v))?;
                }
                if !cx.switch("NoHeader") {
                    let h = self.w.as_ref().unwrap().header();
                    self.put(&h)?;
                }
            }
        }
        let mut o = String::new();
        self.w.as_ref().unwrap().row(cx.sh, &v, &mut o)?;
        self.put(&o)
    }
    fn end(&mut self, _: &mut Cx) -> R<()> {
        match self.out.take() {
            Some(mut f) => rsh_core::error::io(f.flush(), &self.path),
            None => Ok(()),
        }
    }
}

// ---- reading ---------------------------------------------------------------------

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    delim: char,
    ty: Option<Rc<str>>,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str, delim: char) -> Self {
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        Parser { s, b: s.as_bytes(), i: 0, delim, ty: None }
    }

    /// An optional first line `#TYPE name`.
    fn type_line(&mut self) {
        if self.b.first() != Some(&b'#') {
            return;
        }
        let end = self.s.find(['\r', '\n']).unwrap_or(self.s.len());
        let line = &self.s[..end];
        self.i = end + if self.b[end..].starts_with(b"\r\n") { 2 } else { (end < self.s.len()) as usize };
        if line.get(..5).is_some_and(|t| t.eq_ignore_ascii_case("#type")) {
            self.ty = Some(line[5..].trim()).filter(|t| !t.is_empty()).map(Rc::from);
        }
    }

    /// The first record that is not a comment.
    fn header(&mut self) -> R<Option<Vec<Rc<str>>>> {
        let mut rec = Vec::new();
        while self.record(&mut rec) {
            while rec.len() > 1 && rec.last().is_some_and(|x| x.is_empty()) {
                rec.pop();
            }
            if let Some(f) = rec[0].strip_prefix("#Fields: ") {
                rec[0] = f.to_string().into();
            } else if rec[0].starts_with('#') {
                continue;
            }
            let names: Vec<Rc<str>> = rec.iter().map(|x| Rc::from(&**x)).collect();
            unique(&names)?;
            return Ok(Some(names));
        }
        Ok(None)
    }

    fn newline(&mut self) -> bool {
        match self.b.get(self.i) {
            Some(b'\r') => {
                self.i += if self.b.get(self.i + 1) == Some(&b'\n') { 2 } else { 1 };
                true
            }
            Some(b'\n') => {
                self.i += 1;
                true
            }
            _ => false,
        }
    }

    /// Reads one record; false at the end of the text.
    fn record(&mut self, out: &mut Vec<std::borrow::Cow<'a, str>>) -> bool {
        out.clear();
        if self.i >= self.b.len() {
            return false;
        }
        let mut dbuf = [0u8; 4];
        let d = self.delim.encode_utf8(&mut dbuf).as_bytes().to_vec();
        let (d0, dn) = (d[0], d.len());
        loop {
            // Blanks before a value do not count.
            while matches!(self.b.get(self.i), Some(b' ' | b'\t')) && !self.b[self.i..].starts_with(&d) {
                self.i += 1;
            }
            if self.b.get(self.i) == Some(&b'"') && d0 != b'"' {
                self.i += 1;
                let mut t = String::new();
                loop {
                    let st = self.i;
                    while self.i < self.b.len() && self.b[self.i] != b'"' {
                        self.i += 1;
                    }
                    t.push_str(&self.s[st..self.i]);
                    if self.i >= self.b.len() {
                        // The end of the text closes the quote.
                        if !t.is_empty() {
                            out.push(t.into());
                        }
                        return !out.is_empty();
                    }
                    self.i += 1;
                    if self.b.get(self.i) == Some(&b'"') {
                        t.push('"');
                        self.i += 1;
                    } else {
                        break;
                    }
                }
                let st = self.i;
                while self.i < self.b.len() && !matches!(self.b[self.i], b'\r' | b'\n') && !self.b[self.i..].starts_with(&d) {
                    self.i += 1;
                }
                let rest = &self.s[st..self.i];
                if !rest.trim_matches([' ', '\t']).is_empty() {
                    t.push_str(rest);
                }
                out.push(t.into());
            } else {
                let st = self.i;
                while self.i < self.b.len() && !matches!(self.b[self.i], b'\r' | b'\n') && !(self.b[self.i] == d0 && self.b[self.i..].starts_with(&d)) {
                    self.i += 1;
                }
                let mut t = &self.s[st..self.i];
                // Only blanks after a plain word survive when something follows.
                if let Some(p) = t.find([' ', '\t']) {
                    if t[p + 1..].trim_matches([' ', '\t']).is_empty() {
                        t = &t[..p + 1];
                    }
                }
                if self.i >= self.b.len() && t.is_empty() {
                    // A delimiter at the very end adds nothing.
                    return !out.is_empty();
                }
                out.push(t.into());
            }
            if self.i >= self.b.len() || self.newline() {
                return true;
            }
            self.i += dn;
        }
    }
}

fn unique(names: &[Rc<str>]) -> R<()> {
    let mut seen = rustc_hash::FxHashSet::default();
    for n in names.iter().filter(|n| !n.is_empty()) {
        if !seen.insert(n.to_lowercase()) {
            return throw("System.Management.Automation.ExtendedTypeSystemException", format!("The member \"{n}\" is already present."), "AlreadyPresentPSMemberInfoInternalCollectionAdd", "NotSpecified", Value::Null);
        }
    }
    Ok(())
}

/// What stays the same between pieces of input.
#[derive(Default)]
struct Shape {
    names: Option<Vec<Rc<str>>>,
    ty: Option<Rc<str>>,
    warned: bool,
}

impl Shape {
    fn from_args(cx: &mut Cx) -> R<Shape> {
        let names = cx.args.has("Header").then(|| cx.args.strs("Header"));
        if let Some(n) = &names {
            unique(n)?;
        }
        let (names, gaps) = names.map(fill).unzip();
        Ok(Shape { names, ty: None, warned: gaps == Some(false) })
    }

    fn objects(&mut self, cx: &mut Cx, t: &str, delim: char) -> R<()> {
        let mut p = Parser::new(t, delim);
        if self.ty.is_none() {
            p.type_line();
            self.ty = p.ty.take();
        }
        if self.names.is_none() {
            let Some(n) = p.header()? else { return Ok(()) };
            let (n, gaps) = fill(n);
            self.names = Some(n);
            self.warned = !gaps;
        }
        let names = self.names.clone().unwrap();
        let mut rec = Vec::new();
        while p.record(&mut rec) {
            if rec.is_empty() || rec.len() == 1 && rec[0].is_empty() {
                continue;
            }
            let o = PsObject::custom();
            {
                let mut m = o.members.borrow_mut();
                m.0.reserve(names.len());
                for (i, n) in names.iter().enumerate() {
                    m.0.push((n.clone(), Member::Note(rec.get(i).map_or(Value::Null, |x| Value::str(x)))));
                }
            }
            if let Some(t) = &self.ty {
                *o.types.borrow_mut() = [t.clone(), format!("CSV:{t}").into()].into();
            }
            if !std::mem::replace(&mut self.warned, true) {
                cx.sh.warn("One or more headers were not specified. Default names starting with \"H\" have been used in place of any missing headers.")?;
            }
            cx.write(Value::Obj(Rc::new(o)))?;
        }
        Ok(())
    }
}

/// Names empty columns `H1`, `H2` and so on.
fn fill(names: Vec<Rc<str>>) -> (Vec<Rc<str>>, bool) {
    let mut k = 0;
    let v = names
        .into_iter()
        .map(|n| {
            if n.is_empty() {
                k += 1;
                format!("H{k}").into()
            } else {
                n
            }
        })
        .collect();
    (v, k > 0)
}

#[derive(Default)]
struct FromCsv(Shape, bool);
impl Cmdlet for FromCsv {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.0 = Shape::from_args(cx)?;
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        let d = delimiter(cx);
        for x in v.to_vec() {
            let t = cx.sh.to_str(&x)?;
            // Every string is a text of its own; the header comes from the first.
            if std::mem::replace(&mut self.1, true) && t.starts_with('#') && self.0.ty.is_none() && self.0.names.is_some() {
                self.0.objects(cx, &format!("\"{}\"", t.replace('"', "\"\"")), d)?;
                continue;
            }
            self.0.objects(cx, &t, d)?;
        }
        Ok(())
    }
}

fn import(cx: &mut Cx) -> R<()> {
    if cx.args.has("Path") && cx.args.has("LiteralPath") || cx.args.vec(if cx.args.has("Path") { "Path" } else { "LiteralPath" }).is_empty() {
        return throw("System.InvalidOperationException", "You must specify either the -Path or -LiteralPath parameters, but not both.", "CannotSpecifyPathAndLiteralPath", "InvalidData", Value::Null);
    }
    let d = delimiter(cx);
    let enc = files::encoding(cx);
    let (paths, literal) = cx.paths();
    for p in paths {
        let found = if !literal && rsh_core::text::Wildcard::has_wildcards(&p) { cx.sh.expand_files(&[p.clone()], false)? } else { vec![cx.sh.resolve_fs_path(&p)] };
        for f in found {
            let t = files::read(&f, enc)?;
            Shape::from_args(cx)?.objects(cx, &t, d)?;
        }
    }
    Ok(())
}

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("convertto-csv", CmdletEntry::New(|| Box::<ToCsv>::default())),
        ("export-csv", CmdletEntry::New(|| Box::<Export>::default())),
        ("convertfrom-csv", CmdletEntry::New(|| Box::<FromCsv>::default())),
        ("import-csv", CmdletEntry::Proc(import)),
    ]);
}
