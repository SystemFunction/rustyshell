//! File access shared by the import and export commands.

use rsh_core::encoding::{decode_auto, detect_bom, Enc};
use rsh_core::error::{io, throw};
use rsh_core::pipeline::Cx;
use rsh_core::value::*;
use std::fs;
use std::io::Write;

pub type Out = std::io::BufWriter<fs::File>;

/// The single target of `-Path` or `-LiteralPath`.
pub fn target(cx: &mut Cx) -> R<String> {
    let (p, literal) = cx.paths();
    let Some(p) = p.first().cloned() else {
        return throw("System.InvalidOperationException", "You must specify either the -Path or -LiteralPath parameters, but not both.", "CannotSpecifyPathAndLiteralPath", "InvalidData", Value::Null);
    };
    if !literal && rsh_core::text::Wildcard::has_wildcards(&p) {
        let mut v = cx.sh.expand_files(&[p.clone()], false)?;
        if v.len() > 1 {
            return throw("System.Management.Automation.PSInvalidOperationException", "Cannot perform operation because the path resolved to more than one file. This command cannot operate on multiple files.", "ReadWriteMultipleFilesNotSupported", "InvalidArgument", Value::Null);
        }
        if let Some(f) = v.pop() {
            return Ok(f);
        }
    }
    Ok(cx.sh.resolve_fs_path(&p))
}

/// Opens a file for writing and writes the byte order mark of new files. When
/// appending without an encoding, the one of the file is kept.
pub fn create(p: &str, append: bool, no_clobber: bool, force: bool, enc: &mut Option<Enc>) -> R<Out> {
    let old = fs::metadata(p).ok();
    if no_clobber && old.is_some() && !append {
        return throw("System.IO.IOException", format!("The file '{p}' already exists."), "NoClobber", "ResourceExists", Value::str(p));
    }
    if force && old.as_ref().is_some_and(|m| m.permissions().readonly()) {
        let mut a = old.as_ref().unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        a.set_readonly(false);
        let _ = fs::set_permissions(p, a);
    }
    let fresh = !append || old.as_ref().is_none_or(|m| m.len() == 0);
    if !fresh && enc.is_none() {
        let mut head = [0u8; 4];
        if let Ok(mut f) = fs::File::open(p) {
            use std::io::Read;
            let n = f.read(&mut head).unwrap_or(0);
            *enc = detect_bom(&head[..n]).map(|x| x.0);
        }
    }
    let mut o = fs::OpenOptions::new();
    o.create(true).write(true);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    let f = match o.open(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return throw("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{p}'."), "FileOpenFailure", "OpenError", Value::str(p)),
        r => io(r, p)?,
    };
    let mut w = std::io::BufWriter::with_capacity(1 << 16, f);
    if fresh {
        io(w.write_all(enc.unwrap_or(Enc::Utf8).bom()), p)?;
    }
    Ok(w)
}

/// Text of a file, honouring a byte order mark first.
pub fn read(p: &str, enc: Option<Enc>) -> R<String> {
    let b = match fs::read(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return throw("System.IO.FileNotFoundException", format!("Could not find file '{p}'."), "FileOpenFailure", "OpenError", Value::str(p)),
        r => io(r, p)?,
    };
    Ok(match (detect_bom(&b), enc) {
        (None, Some(e)) => e.decode(&b),
        _ => decode_auto(&b),
    })
}

pub fn encoding(cx: &Cx) -> Option<Enc> {
    cx.args.get("Encoding").and_then(Enc::from_value)
}

/// Existing files named by `-Path` or `-LiteralPath`. Missing ones are errors.
pub fn sources(cx: &mut Cx) -> R<Vec<String>> {
    let (p, literal) = cx.paths();
    let mut o = Vec::new();
    for x in p {
        let r = cx.sh.expand_files(&[x], literal);
        if let Some(v) = cx.soften(r)? {
            o.extend(v);
        }
    }
    Ok(o)
}
