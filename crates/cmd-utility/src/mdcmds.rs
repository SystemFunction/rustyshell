//! ConvertFrom-Markdown, Show-Markdown, Get- and Set-MarkdownOption.

use crate::add;
use crate::markdown::{self, Style};
use rsh_core::dotnet::io::FsItem;
use rsh_core::error::throw;
use rsh_core::format::{col, register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::cell::RefCell;

const INFO: &str = "Microsoft.PowerShell.MarkdownRender.MarkdownInfo";
const OPTION: &str = "Microsoft.PowerShell.MarkdownRender.PSMarkdownOptionInfo";

thread_local! {
    static STYLE: RefCell<Style> = RefCell::new(Style::dark());
}

fn info(text: &str, vt: bool) -> Value {
    let d = markdown::parse(text, !vt);
    let tokens = d.blocks.iter().map(|b| obj(b.class(), [])).collect();
    let (h, v) = if vt { (Value::Null, Value::string(STYLE.with(|s| markdown::vt(&d, &s.borrow())))) } else { (Value::string(markdown::html(&d)), Value::Null) };
    obj(INFO, [("Html", h), ("VT100EncodedString", v), ("Tokens", Value::list(ArrKind::Array, Ty::Object, tokens))])
}

/// Files named by the parameters; missing ones are reported.
fn read(cx: &mut Cx, vt: bool, out: &mut Vec<Value>) -> R<()> {
    let (paths, literal) = cx.paths();
    for p in paths {
        let full = cx.sh.resolve_fs_path(&p);
        let list = if literal || !rsh_core::text::Wildcard::has_wildcards(&p) { vec![full] } else { cx.sh.expand_files(&[p], false).unwrap_or_default() };
        for f in list {
            file(cx, &f, vt, out)?;
        }
    }
    Ok(())
}

fn file(cx: &mut Cx, f: &str, vt: bool, out: &mut Vec<Value>) -> R<()> {
    match std::fs::read(f) {
        Ok(b) => out.push(info(&rsh_core::encoding::decode_auto(&b), vt)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), "FileNotFound", "ResourceUnavailable", Value::str(f))?,
        Err(e) => cx.err("System.UnauthorizedAccessException", format!("Access to the path '{f}' is denied: {}", crate::os_text(&e)), "FileUnauthorizedAccess", "SecurityError", Value::str(f))?,
    }
    Ok(())
}

fn convert(cx: &mut Cx, vt: bool) -> R<Vec<Value>> {
    let mut out = vec![];
    let input = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
    if input.is_null() || !cx.piped && !cx.args.has("InputObject") {
        read(cx, vt, &mut out)?;
        return Ok(out);
    }
    let base = input.unwrap_base();
    if let Some(f) = base.as_native::<FsItem>() {
        let p = f.path.borrow().to_string_lossy().into_owned();
        file(cx, &p, vt, &mut out)?;
    } else if let Value::Str(s) = &base {
        out.push(info(s, vt));
    } else if base.type_name().eq_ignore_ascii_case(INFO) {
        out.push(input);
    } else {
        cx.err("System.IO.InvalidDataException", format!("The type of the input object '{}' is invalid.", base.type_name()), "InvalidInputObject", "InvalidData", input)?;
    }
    Ok(out)
}

fn from_markdown(cx: &mut Cx) -> R<()> {
    let vt = cx.switch("AsVT100EncodedString");
    for v in convert(cx, vt)? {
        cx.write(v)?;
    }
    Ok(())
}

fn show(cx: &mut Cx) -> R<()> {
    let browser = cx.switch("UseBrowser");
    for v in convert(cx, !browser)? {
        let name = if browser { "Html" } else { "VT100EncodedString" };
        let t = cx.sh.get_member(&v, name)?;
        if !t.truthy() {
            cx.err("System.IO.InvalidDataException", format!("The property {name} of the given object is null or empty."), &format!("{name}IsNullOrEmpty"), "InvalidData", t)?;
            continue;
        }
        if !browser {
            cx.write(t)?;
            continue;
        }
        let f = format!("{}{}.html", rsh_core::dotnet::statics::temp_dir(), rsh_core::num::fmt_guid(&rsh_core::dotnet::new_guid()));
        if let Err(e) = std::fs::write(&f, t.to_str().as_bytes()) {
            cx.err("System.IO.IOException", crate::os_text(&e), "ErrorWritingTempFile", "WriteError", Value::string(f))?;
            continue;
        }
        if let Err(e) = open(&f) {
            cx.err("System.ComponentModel.Win32Exception", crate::os_text(&e), "ErrorLaunchingDefaultApplication", "InvalidOperation", Value::Null)?;
        }
    }
    Ok(())
}

/// Opens a file with the program that is registered for it.
fn open(f: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let mut c = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", f]);
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(f);
        c
    };
    c.spawn().map(|_| ())
}

fn option() -> Value {
    let v = STYLE.with(|s| s.borrow().0.clone());
    let o = PsObject::typed(OPTION);
    for (n, t) in v {
        o.members.borrow_mut().set(n.into(), Member::Prop(Value::Str(t)));
    }
    o.members.borrow_mut().set("EnableVT100Encoding".into(), Member::Prop(Value::Bool(true)));
    Value::Obj(std::rc::Rc::new(o))
}

fn set_option(cx: &mut Cx) -> R<()> {
    let mut s = Style::dark();
    if let Some(t) = cx.str("Theme") {
        if t.eq_ignore_ascii_case("Light") {
            s = Style::light();
        }
    } else if cx.piped || cx.args.has("InputObject") {
        let v = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") };
        if !v.type_name().eq_ignore_ascii_case(OPTION) {
            return throw("System.ArgumentException", format!("The type of the input object '{}' is invalid.", v.type_name()), "InvalidObject", "InvalidArgument", v);
        }
        for e in &mut s.0 {
            e.1 = cx.sh.get_member(&v, e.0)?.to_str();
        }
    } else {
        for (i, p) in ["Header1Color", "Header2Color", "Header3Color", "Header4Color", "Header5Color", "Header6Color", "Code", "LinkForegroundColor", "ImageAltTextForegroundColor", "BoldForegroundColor", "ItalicsForegroundColor"].iter().enumerate() {
            if let Some(t) = cx.str(p).filter(|t| !t.is_empty()) {
                s.0[i].1 = t;
            }
        }
    }
    STYLE.with(|x| *x.borrow_mut() = s);
    if cx.switch("PassThru") { cx.write(option()) } else { Ok(()) }
}

/// Shows a colour with its own escape sequence.
macro_rules! colour {
    ($n:literal) => {
        col($n, 0, Get::F(|sh, v| {
            let t = sh.get_member(v, $n)?.to_str();
            Ok(format!("\x1b{t}{t}\x1b[0m"))
        }))
    };
}

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &[OPTION],
    group: None,
    kind: ViewKind::List(&[
        colour!("Header1"),
        colour!("Header2"),
        colour!("Header3"),
        colour!("Header4"),
        colour!("Header5"),
        colour!("Header6"),
        colour!("Code"),
        colour!("Link"),
        colour!("Image"),
        colour!("EmphasisBold"),
        colour!("EmphasisItalics"),
    ]),
}];

pub fn register(sh: &mut Shell) {
    add(
        sh,
        &[
            ("convertfrom-markdown", CmdletEntry::Proc(from_markdown)),
            ("show-markdown", CmdletEntry::Proc(show)),
            ("get-markdownoption", CmdletEntry::Proc(|cx| cx.write(option()))),
            ("set-markdownoption", CmdletEntry::Proc(set_option)),
        ],
    );
    register_views(VIEWS);
}
