//! ConvertFrom-StringData, Import-PowerShellDataFile and Import-LocalizedData.

use crate::{add, files};
use rsh_core::ast::*;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use std::path::Path;

fn string_data(cx: &mut Cx) -> R<()> {
    let v = if cx.piped { cx.input.clone() } else { cx.args.val("StringData") };
    let t = cx.sh.to_str(&v)?;
    let d = match cx.args.get("Delimiter") {
        Some(v) => v.to_str().chars().next().unwrap_or('='),
        None => '=',
    };
    let h = PsHash::table();
    for l in t.split('\n') {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((k, x)) = l.split_once(d) else {
            return throw("System.Management.Automation.PSInvalidOperationException", format!("Data line '{l}' is not in 'name=value' format. "), "InvalidOperation", "InvalidOperation", Value::Null);
        };
        let k = k.trim();
        if h.get_str(k).is_some() {
            return throw("System.Management.Automation.PSInvalidOperationException", format!("Data item '{k}' in line '{l}' is already defined. "), "InvalidOperation", "InvalidOperation", Value::Null);
        }
        let x = rsh_core::dotnet::regex::unescape(x.trim());
        h.set(Value::str(k), Value::string(x));
    }
    cx.write(Value::hash(h))
}

/// Whether an expression only builds plain data.
fn safe(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Const(_) | ExprKind::Block(_) => true,
        ExprKind::Var(v) => {
            matches!(v.scope, Scoped::None) && ["true", "false", "null", "psculture", "psuiculture"].contains(&v.name.to_ascii_lowercase().as_str())
        }
        ExprKind::Expand(p) => p.iter().all(|p| match p {
            StrPart::Expr(e) => safe(e),
            _ => true,
        }),
        ExprKind::Comma(v) => v.iter().all(safe),
        ExprKind::ArrayExpr(b) | ExprKind::SubExpr(b) => b.iter().all(safe_stmt),
        ExprKind::Paren(s) => safe_stmt(s),
        ExprKind::Hash(kv) => kv.iter().all(|(k, v)| safe(k) && safe_stmt(v)),
        ExprKind::Unary(o, x) => matches!(o, UnOp::Neg | UnOp::Plus | UnOp::BNot | UnOp::Comma) && safe(x),
        ExprKind::Not(x) => safe(x),
        ExprKind::Index { obj, idx, .. } => safe(obj) && safe(idx),
        ExprKind::Ternary(t) => safe(&t.0) && safe(&t.1) && safe(&t.2),
        ExprKind::Cast(t, x) => ["string", "int", "int32", "long", "int64", "double", "single", "float", "decimal", "bool", "boolean", "char", "byte", "sbyte", "datetime", "version", "guid", "uint", "ulong", "short", "ushort"].contains(&t.name.trim_start_matches("System.").to_ascii_lowercase().as_str()) && safe(x),
        _ => false,
    }
}

fn pure(s: &Stmt) -> Option<&Expr> {
    match &s.kind {
        StmtKind::Pipe(p) => match p.elems.as_slice() {
            [PipeElem::Expr(e, r)] if r.is_empty() => Some(e),
            _ => None,
        },
        _ => None,
    }
}
fn safe_stmt(s: &Stmt) -> bool {
    pure(s).is_some_and(safe)
}

fn eval(sh: &mut Shell, text: &str) -> R<Value> {
    let b = sh.parse(text, None)?;
    sh.call_block(&rsh_core::script::ScriptBlock::new(b), &[])
}

/// The first table of a file, evaluated without running code.
fn table(sh: &mut Shell, path: &str) -> R<Option<Value>> {
    let t = files::read(path, None)?;
    let Ok(b) = sh.parse(&t, Some(path.into())) else { return Ok(None) };
    let first = b.end.iter().flat_map(|b| b.iter()).filter_map(pure).find_map(|e| match &e.kind {
        ExprKind::Hash(_) => Some(e),
        ExprKind::Comma(v) => v.iter().find(|x| matches!(x.kind, ExprKind::Hash(_))),
        _ => None,
    });
    let Some(e) = first else { return Ok(None) };
    let text = b.src.slice(e.span).to_string();
    if !safe(e) {
        return throw("System.InvalidOperationException", format!("Cannot generate a PowerShell object for a ScriptBlock evaluating dynamic expressions. Dynamic expression: {text}."), "System.InvalidOperationException", "NotSpecified", Value::Null);
    }
    eval(sh, &text).map(Some)
}

fn import_data(cx: &mut Cx) -> R<()> {
    let (paths, literal) = cx.paths();
    for p in paths {
        let missing = |cx: &mut Cx| cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{p}' because it does not exist."), "PathNotFound", "ObjectNotFound", Value::Str(p.clone()));
        let f = if literal || !rsh_core::text::Wildcard::has_wildcards(&p) {
            cx.sh.resolve_fs_path(&p)
        } else {
            let mut v = cx.sh.expand_files(&[p.clone()], false).unwrap_or_default();
            if v.len() > 1 {
                return throw("System.Management.Automation.PSInvalidOperationException", "Cannot perform operation because the path resolved to more than one file. This command cannot operate on multiple files.", "ReadWriteMultipleFilesNotSupported", "InvalidArgument", Value::Null);
            }
            match v.pop() {
                Some(f) => f,
                None => {
                    missing(cx)?;
                    continue;
                }
            }
        };
        if !Path::new(&f).is_file() {
            missing(cx)?;
            continue;
        }
        match table(cx.sh, &f)? {
            Some(v) => cx.write(v)?,
            None => cx.err("System.InvalidOperationException", format!("The file '{f}' could not be parsed as a PowerShell Data File."), "CouldNotParseAsPowerShellDataFile", "InvalidData", Value::string(f.clone()))?,
        }
    }
    Ok(())
}

fn localized(cx: &mut Cx) -> R<()> {
    let here = cx.sh.get_var("PSCommandPath").map(|v| v.to_str()).filter(|s| !s.is_empty());
    let dir = match cx.str("BaseDirectory") {
        Some(d) => cx.sh.resolve_fs_path(&d),
        None => match &here {
            Some(p) => Path::new(&**p).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            None => return throw("System.InvalidOperationException", "The BaseDirectory parameter must be specified when this command is not run from a script file.", "NotCalledFromAScriptFile", "InvalidOperation", Value::Null),
        },
    };
    let name = match cx.str("FileName") {
        Some(n) => {
            if n.contains(['\\', '/']) {
                return throw("System.InvalidOperationException", "The argument for the FileName parameter should not contain a path.", "FileNameParameterCannotHavePath", "InvalidOperation", Value::Null);
            }
            n.to_string()
        }
        None => match &here {
            Some(p) => Path::new(&**p).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            None => return throw("System.InvalidOperationException", "The FileName parameter must be specified when this command is not run from a script file.", "NotCalledFromAScriptFile", "InvalidOperation", Value::Null),
        },
    };
    let file = if name.to_ascii_lowercase().ends_with(".psd1") { name } else { name + ".psd1" };
    let culture = match cx.str("UICulture") {
        Some(c) => c.to_string(),
        None => cx.sh.get_var("PSUICulture").map(|v| v.to_string_lossy()).unwrap_or_default(),
    };
    // From the exact culture to its parents, then the folder itself.
    let mut c = culture.as_str();
    let mut found = None;
    loop {
        let p = Path::new(&dir).join(c).join(&file);
        if p.is_file() {
            found = Some(p.to_string_lossy().into_owned());
            break;
        }
        if c.is_empty() {
            break;
        }
        c = c.rfind('-').map_or("", |i| &c[..i]);
    }
    let Some(path) = found else {
        let first = Path::new(&dir).join(&culture);
        return cx.err("System.Management.Automation.PSInvalidOperationException", format!("Cannot find the PowerShell data file '{file}' in directory '{}{}', or in any parent culture directories.", first.display(), if culture.is_empty() { "\\" } else { "" }), "ImportLocalizedData", "ObjectNotFound", Value::string(first.to_string_lossy().into_owned()));
    };
    let text = files::read(&path, None)?;
    let allowed: Vec<String> = cx.args.strs("SupportedCommand").iter().map(|s| s.to_ascii_lowercase()).chain(["convertfrom-stringdata".to_string()]).collect();
    let why = match cx.sh.parse(&text, Some(path.as_str().into())) {
        Err(Flow::Throw(e)) => Some(e.exception.to_string_lossy()),
        Err(e) => return Err(e),
        Ok(b) => forbidden(&b, &allowed),
    };
    if let Some(m) = why {
        return throw("System.InvalidOperationException", format!("The following error occurred while PowerShell was loading the '{path}' script data file:\r\n{m}."), "InvalidOperation", "InvalidOperation", Value::Null);
    }
    let v = eval(cx.sh, &text)?;
    match cx.str("BindingVariable") {
        None => cx.write(v),
        Some(n) => {
            cx.sh.set_var(&n, v)
        }
    }
}

/// What a localized file may not contain, or nothing.
fn forbidden(b: &BlockAst, allowed: &[String]) -> Option<String> {
    let mut o: Vec<String> = vec![];
    let mut at = |s: Span, m: String| {
        let (l, c) = b.src.line_col(s.0);
        let line = b.src.line_text(l);
        let first = b.src.slice(s).lines().next().unwrap_or("").chars().count();
        o.push(format!("At line:{l} char:{c}\r\n+ {line}\r\n+ {}{}\r\n{m}", " ".repeat(c - 1), "~".repeat(first.max(1))));
    };
    if b.params.is_some() || b.begin.is_some() || b.process.is_some() {
        let text = b.src.slice(b.span);
        let head = text.find(')').map_or(b.span, |i| (b.span.0, b.span.0 + i as u32 + 1));
        at(head, "A Begin statement block, Process statement block, or Param statement is not allowed in a Data section.".into());
    }
    for s in b.end.iter().flat_map(|b| b.iter()) {
        let StmtKind::Pipe(p) = &s.kind else {
            at(s.span, "This statement is not allowed in a Data section.".into());
            continue;
        };
        for e in &p.elems {
            match e {
                PipeElem::Expr(e, _) if !data_expr(e, allowed) => at(e.span, "This expression is not allowed in restricted language mode or a Data section.".into()),
                PipeElem::Command(c) => {
                    let n = b.src.slice(c.span).split_whitespace().next().unwrap_or("").to_string();
                    if !allowed.contains(&n.to_ascii_lowercase()) {
                        at(c.span, format!("The command '{n}' is not allowed in RestrictedLanguage mode or a Data section."));
                    }
                }
                _ => {}
            }
        }
    }
    (!o.is_empty()).then(|| o.join("\r\n\r\n"))
}

fn data_expr(e: &Expr, allowed: &[String]) -> bool {
    match &e.kind {
        ExprKind::Binary(_, a, b) => data_expr(a, allowed) && data_expr(b, allowed),
        _ => safe(e),
    }
}

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("convertfrom-stringdata", CmdletEntry::Proc(string_data)),
        ("import-powershelldatafile", CmdletEntry::Proc(import_data)),
        ("import-localizeddata", CmdletEntry::Proc(localized)),
    ]);
}
