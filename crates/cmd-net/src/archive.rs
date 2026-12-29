//! `Compress-Archive`, `Expand-Archive` and `System.IO.Compression`.

use crate::zip::{self, dos_time, Entry, Level, Source, Writer};
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use rsh_core::datetime::DateTime;
use rsh_core::dotnet::text::DateOffset;
use rsh_core::dotnet::{bytes, names, s, FsItem, Stream};
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;

const NOT_FOUND: &str = "either does not exist or is not a valid file system path.";

/// Ctrl+C or a stopped job ends long copies.
fn running(sh: &Shell) -> impl FnMut() -> bool {
    let c = sh.state.cancel.clone();
    move || !c.as_ref().map_or_else(|| rsh_core::interp::INTERRUPT.load(Relaxed), |c| c.load(Relaxed))
}

fn fail<T>(id: &str, cat: &str, msg: String, target: &str) -> R<T> {
    throw("System.IO.IOException", msg, id, cat, Value::str(target))
}

fn clean(p: &str) -> String {
    let t = p.trim_end_matches(['\\', '/']);
    if t.ends_with(':') { format!("{t}\\") } else { t.to_string() }
}

fn resolve(cx: &mut Cx, p: &str, literal: bool) -> R<Vec<String>> {
    let r = cx.sh.expand_path(p, literal, false);
    match r {
        Ok(l) if !l.is_empty() => Ok(l.iter().map(|x| if x.is_fs() { clean(&x.path) } else { x.display().to_string() }).collect()),
        Err(e) if !matches!(e, Flow::Throw(_)) => Err(e),
        _ => throw("System.InvalidOperationException", format!("The path '{p}' {NOT_FOUND}"), "ArchiveCmdletPathNotFound", "InvalidArgument", Value::str(p)),
    }
}

/// Files below a folder in the order of `Get-ChildItem -Recurse`; folders
/// without files are listed with a trailing separator.
fn walk(dir: &Path, out: &mut Vec<PathBuf>, empty: &mut Vec<usize>) -> std::io::Result<()> {
    let (mut dirs, mut files) = (vec![], vec![]);
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let m = e.metadata()?;
        #[cfg(windows)]
        let hidden = std::os::windows::fs::MetadataExt::file_attributes(&m) & 2 != 0;
        #[cfg(not(windows))]
        let hidden = e.file_name().to_string_lossy().starts_with('.');
        if hidden {
            continue;
        }
        // Links to folders are listed but not followed.
        if m.is_dir() || m.file_type().is_symlink() && e.path().is_dir() {
            dirs.push((e.path(), m.is_dir()));
        } else {
            files.push(e.path());
        }
    }
    let order = |a: &PathBuf, b: &PathBuf| rsh_core::text::compare(&a.to_string_lossy(), &b.to_string_lossy(), true);
    dirs.sort_by(|a, b| order(&a.0, &b.0));
    files.sort_by(order);
    for (d, _) in &dirs {
        let bare = std::fs::read_dir(d).map_or(true, |mut l| !l.any(|e| e.is_ok_and(|e| e.path().is_file())));
        if bare {
            empty.push(out.len());
            out.push(d.clone());
        }
    }
    out.extend(files);
    for (d, real) in dirs {
        if real {
            walk(&d, out, empty)?;
        }
    }
    Ok(())
}

struct Item {
    path: PathBuf,
    name: String,
    dir: bool,
}

fn compress(cx: &mut Cx) -> R<()> {
    let literal = cx.args.has("LiteralPath");
    let kind = if literal { "LiteralPath" } else { "Path" };
    let mut given: Vec<String> = vec![];
    cx.args.strs(kind).iter().for_each(|p| given.push(p.to_string()));
    compress_all(cx, given, literal)
}

/// Collects piped paths, then builds the archive.
#[derive(Default)]
struct Compress {
    paths: Vec<String>,
    literal: bool,
}
impl rsh_core::pipeline::Cmdlet for Compress {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        self.literal = cx.args.has("LiteralPath");
        let n = if self.literal { "LiteralPath" } else { "Path" };
        self.paths.extend(cx.args.strs(n).iter().map(|p| p.to_string()));
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if self.paths.is_empty() {
            return compress(cx);
        }
        compress_all(cx, std::mem::take(&mut self.paths), self.literal)
    }
}

fn compress_all(cx: &mut Cx, given: Vec<String>, literal: bool) -> R<()> {
    let (force, update) = (cx.switch("Force"), cx.switch("Update"));
    let dest = cx.sh.resolve_fs_path(&cx.str("DestinationPath").unwrap_or_default());
    let dp = Path::new(&dest);
    let (Some(parent), Some(leaf)) = (dp.parent(), dp.file_name()) else {
        return fail("InvalidArchiveFilePath", "InvalidArgument", format!("The destination path '{dest}' does not contain a valid archive file name."), &dest);
    };
    let parent = parent.to_string_lossy().into_owned();
    if !Path::new(&parent).is_dir() {
        return throw("System.InvalidOperationException", format!("The path '{parent}' {NOT_FOUND}"), "ArchiveCmdletPathNotFound", "InvalidArgument", Value::string(parent));
    }
    let mut dest = Path::new(&parent).join(leaf).to_string_lossy().into_owned();
    if Path::new(&dest).extension().is_none() {
        let old = dest.clone();
        dest.push_str(".zip");
        cx.sh.verbose(&format!("The archive file path '{old}' supplied to the DestinationPath parameter does not include .zip extension. Hence .zip is appended to the supplied DestinationPath path and the archive file would be created at '{dest}'."))?;
    }
    let exists = Path::new(&dest).is_file();
    if exists && !force && !update {
        return fail("ArchiveFileExists", "InvalidArgument", format!("The archive file {dest} already exists. Use the -Update parameter to update the existing archive file or use the -Force parameter to overwrite the existing archive file."), &dest);
    }
    if exists && update && std::fs::metadata(&dest).is_ok_and(|m| m.permissions().readonly()) {
        let m = format!("The attributes of the archive file {dest} is set to 'ReadOnly' hence it cannot be updated. If you intend to update the existing archive file, remove the 'ReadOnly' attribute on the archive file else use -Force parameter to override and create a new archive file.");
        return fail("ArchiveFileIsReadOnly", "InvalidOperation", m, &dest);
    }
    cx.sh.verbose("Preparing to compress...")?;
    if exists && force {
        cx.should_process(&dest, "Remove File")?;
    }
    let set = format!("{}{}", if literal { "LiteralPath" } else { "Path" }, if force { "WithForce" } else if update { "WithUpdate" } else { "" });
    for (i, p) in given.iter().enumerate() {
        if given[..i].iter().any(|q| q.to_uppercase() == p.to_uppercase()) {
            return fail("DuplicatePathFound", "InvalidArgument", format!("The input to {set} parameter contains a duplicate path '{p}'. Provide a unique set of paths as input to {set} parameter."), p);
        }
    }
    let mut sources = vec![];
    for p in &given {
        sources.extend(resolve(cx, p, literal)?);
    }
    if let Some(p) = sources.iter().find(|p| !Path::new(p).exists()) {
        return fail("PathNotFound", "InvalidArgument", format!("The path '{p}' {NOT_FOUND}"), p);
    }
    let shown = if sources.len() == 1 { sources[0].clone() } else { format!("\n{}", sources.join("\n")) };
    if !cx.should_process(&shown, "Compress-Archive")? {
        return Ok(());
    }

    // Folders come first, then single files.
    let mut items = vec![];
    for d in sources.iter().filter(|p| !Path::new(p).is_file()) {
        let base = Path::new(d).parent().unwrap_or(Path::new(d)).to_path_buf();
        let (mut l, mut bare) = (vec![], vec![]);
        if let Err(e) = walk(Path::new(d), &mut l, &mut bare) {
            cx.error(ErrorRecord::from_exception(Value::native(Exception::new("System.IO.IOException", &crate::sock::os_text(&e))), "DirIOError", "ReadError", Value::str(d)))?;
        }
        for (i, p) in l.into_iter().enumerate() {
            let dir = bare.contains(&i);
            let mut name = p.strip_prefix(&base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            if dir {
                name.push('/');
            }
            items.push(Item { path: p, name, dir });
        }
    }
    for f in sources.iter().filter(|p| Path::new(p).is_file()) {
        let p = PathBuf::from(f);
        items.push(Item { name: p.file_name().unwrap_or_default().to_string_lossy().into_owned(), path: p, dir: false });
    }
    // The archive itself never becomes part of itself.
    items.retain(|i| i.dir || !i.path.to_string_lossy().eq_ignore_ascii_case(&dest));

    let level = Level::named(&cx.str("CompressionLevel").unwrap_or_else(|| "Optimal".into()));
    // Build next to the target, so that a failure keeps the old archive.
    let temp = format!("{dest}.{}.tmp", std::process::id());
    let r = build(cx, &items, &dest, &temp, level, exists && update);
    cx.sh.host.clear_progress();
    let n = match r {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
    };
    if n == 0 {
        let _ = std::fs::remove_file(&temp);
        if exists && force {
            let _ = std::fs::remove_file(&dest);
        }
        return cx.sh.verbose(&format!("The partially created archive file '{dest}' is deleted as it is not usable."));
    }
    if exists && force {
        // -Force also replaces read-only files.
        if let Ok(m) = std::fs::metadata(&dest) {
            let mut p = m.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            let _ = std::fs::set_permissions(&dest, p);
        }
    }
    if let Err(e) = std::fs::rename(&temp, &dest) {
        let _ = std::fs::remove_file(&temp);
        return fail("ArchiveFileIsInUse", "WriteError", crate::sock::os_text(&e), &dest);
    }
    if cx.switch("PassThru") {
        cx.write(FsItem::value(&dest, Some(false)))?;
    }
    Ok(())
}

fn build(cx: &mut Cx, items: &[Item], dest: &str, temp: &str, level: Level, update: bool) -> R<usize> {
    let oops = |e: std::io::Error| match e.kind() {
        ErrorKind::Other if e.to_string() == "interrupted" => Flow::Interrupt,
        _ => match throw::<()>("System.IO.IOException", crate::sock::os_text(&e), "CompressArchiveError", "WriteError", Value::str(dest)) {
            Err(f) => f,
            Ok(()) => Flow::Interrupt,
        },
    };
    let mut w = Writer::new(std::io::BufWriter::with_capacity(1 << 17, std::fs::File::create(temp).map_err(oops)?));
    if update {
        let mut old = zip::open(dest).map_err(oops)?;
        let (l, c) = zip::read_directory(&mut old).map_err(oops)?;
        w.comment = c;
        let new: std::collections::HashSet<String> = items.iter().map(|i| i.name.to_lowercase()).collect();
        for e in l.iter().filter(|e| !new.contains(&e.name.replace('\\', "/").to_lowercase())) {
            w.copy(&mut old, e).map_err(oops)?;
        }
    }
    let mut n = 0;
    let status = format!("The archive file '{dest}' creation is in progress...");
    for (i, it) in items.iter().enumerate() {
        let shown = it.path.to_string_lossy().into_owned();
        let mut e = Entry { name: it.name.clone(), time: dos_time(&DateTime::now()), ..Default::default() };
        if it.dir {
            w.add(e, &mut std::io::empty(), 0, level, &mut || true).map_err(oops)?;
        } else {
            let f = match std::fs::File::open(&it.path) {
                Ok(f) => f,
                Err(x) => {
                    cx.err("System.IO.IOException", match rsh_core::error::io::<()>(Err(x), &shown) {
                        Err(Flow::Throw(r)) => r.message(),
                        _ => "".into(),
                    }, "CompressArchiveUnauthorizedAccessError", "PermissionDenied", Value::str(&shown))?;
                    continue;
                }
            };
            let m = f.metadata().map_err(oops)?;
            let t = m.modified().map(DateTime::from_system).unwrap_or_else(|_| DateTime::now()).to_local();
            if t.year() < 1980 {
                cx.sh.warn(&format!("'{shown}' has LastWriteTime earlier than 1980. Compress-Archive will store any files with LastWriteTime values earlier than 1980 as 1/1/1980 00:00."))?;
            }
            e.time = dos_time(&t);
            w.add(e, &mut &f, m.len(), level, &mut running(cx.sh)).map_err(oops)?;
        }
        n += 1;
        cx.sh.verbose(&format!("Adding '{shown}{}'.", if it.dir { "\\" } else { "" }))?;
        cx.sh.host.progress("Compress-Archive", &status, ((i + 1) * 100 / items.len()) as i64);
    }
    w.finish().map_err(oops)?;
    Ok(n)
}

// ---- Expand-Archive -----------------------------------------------------------

const DEVICES: [&str; 28] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT¹", "LPT²", "LPT³",
];

fn expand(cx: &mut Cx) -> R<()> {
    let literal = cx.args.has("LiteralPath");
    let kind = if literal { "LiteralPath" } else { "Path" };
    let given = cx.str(kind).unwrap_or_default();
    let mut found = resolve(cx, &given, literal)?;
    if found.len() > 1 {
        return fail("InvalidArchiveFilePath", "InvalidArgument", format!("The archive file path '{given}' specified as input to the {kind} parameter is resolving to multiple file system paths. Provide a unique path to the {kind} parameter where the archive file has to be created."), &given);
    }
    let file = found.remove(0);
    let given_dest = cx.str("DestinationPath").filter(|d| !d.is_empty());
    let make = |cx: &mut Cx, d: &str| -> R<bool> {
        if Path::new(d).is_dir() {
            return Ok(true);
        }
        if !cx.should_process(&format!("Destination: {d}"), "Create Directory")? {
            return Ok(false);
        }
        rsh_core::error::io(std::fs::create_dir_all(d), d)?;
        Ok(true)
    };
    let mut dest = String::new();
    if let Some(d) = &given_dest {
        dest = match cx.sh.expand_path(d, false, true) {
            Ok(l) if l.len() > 1 => {
                return fail("InvalidDestinationPath", "InvalidArgument", format!("The directory path '{d}' specified as input to the DestinationPath parameter is resolving to multiple file system paths. Provide a unique path to the Destination parameter where the archive file contents have to be expanded."), d);
            }
            Ok(l) if l.len() == 1 && !l[0].is_fs() => return fail("InvalidDirectoryPath", "InvalidArgument", format!("The path '{d}' is not a valid file system directory path."), d),
            Ok(l) if l.len() == 1 => l[0].path.to_string(),
            _ => cx.sh.resolve_fs_path(d),
        };
        make(cx, &dest)?;
    }
    cx.sh.verbose("Preparing to expand...")?;
    if !Path::new(&file).is_file() {
        return fail("PathNotFound", "InvalidArgument", format!("The path '{file}' {NOT_FOUND}"), &file);
    }
    if !cx.should_process(&file, "Expand-Archive")? {
        return Ok(());
    }
    if given_dest.is_none() {
        let here = cx.sh.resolve_fs_path(".");
        dest = Path::new(&here).join(Path::new(&file).file_stem().unwrap_or_default()).to_string_lossy().into_owned();
        make(cx, &dest)?;
    }
    let r = expand_into(cx, &file, &dest);
    cx.sh.host.clear_progress();
    match r {
        Ok(items) => {
            if cx.switch("PassThru") {
                for i in items {
                    let i = clean(&i);
                    cx.write(FsItem::value(&i, None))?;
                }
            }
            Ok(())
        }
        Err(e) => {
            cx.sh.verbose(&format!("Failed to expand the archive file. If there was an error while extracting the archive, the archive will remain partially extracted at '{dest}'."))?;
            Err(e)
        }
    }
}

fn bad_archive<T>(file: &str) -> R<T> {
    let m = format!("File '{file}' does not appear to be a valid zip archive.");
    throw("System.IO.FileFormatException", &m, &m, "OperationStopped", Value::Null)
}

fn expand_into(cx: &mut Cx, file: &str, dest: &str) -> R<Vec<String>> {
    let force = cx.switch("Force");
    let mut src = rsh_core::error::io(zip::open(file), file)?;
    let Ok((entries, _)) = zip::read_directory(&mut src) else { return bad_archive(file) };
    if entries.is_empty() {
        cx.sh.verbose(&format!("The archive file {file} is empty."))?;
        return Ok(vec![]);
    }
    cx.sh.verbose("Evaluating the archive file entries for potential issues before expansion.")?;
    let base = Path::new(dest);
    let mut made: Vec<String> = vec![];
    let mut stop = false;
    let complain = |cx: &mut Cx, m: String| cx.err("Microsoft.PowerShell.Commands.WriteErrorException", m, "Microsoft.PowerShell.Commands.WriteErrorException", "NotSpecified", Value::Null);
    for e in &entries {
        if cfg!(windows) {
            let n = &e.name;
            let device = ["\\\\.\\", "\\\\?\\", "//./", "//?/", "\\\\./", "\\\\?/", "//.\\", "//?\\"].iter().any(|p| n.starts_with(p));
            if device || n.contains(':') {
                complain(cx, format!("Can not process invalid archive entry '{n}'."))?;
                stop = true;
                continue;
            }
            let parts: Vec<&str> = n.split(['/', '\\']).collect();
            let reserved = |p: &str| DEVICES.iter().any(|d| d.eq_ignore_ascii_case(p.trim_end_matches([' ', '.'])));
            if parts.iter().any(|p| reserved(p)) {
                let better: Vec<String> = parts.iter().map(|p| if reserved(p) { format!("_{}", p.trim_end_matches([' ', '.'])) } else { p.to_string() }).collect();
                complain(cx, format!("The archive entry '{n}' contains a Windows reserved device name as one of its segments which is not supported. Rename it to '{}' and run the command again.", better.join("\\")))?;
                stop = true;
                continue;
            }
        }
        let Some(p) = zip::target(base, &e.name) else {
            complain(cx, format!("Can not process invalid archive entry '{}'.", e.name))?;
            stop = true;
            continue;
        };
        if e.is_dir() || p.extension().is_none() {
            continue;
        }
        let shown = p.to_string_lossy().into_owned();
        if let Some(d) = p.parent().filter(|d| !d.is_dir()) {
            let d = d.to_string_lossy().into_owned();
            if !made.iter().any(|m| m.eq_ignore_ascii_case(&d)) {
                made.push(d);
            }
        }
        if p.is_file() && !force {
            let m = format!("Failed to create file '{shown}' while expanding the archive file '{file}' contents as the file '{shown}' already exists. Use the -Force parameter if you want to overwrite the existing directory '{shown}' contents when expanding the archive file.");
            cx.err("System.IO.IOException", m, "ExpandArchiveFileExists", "InvalidOperation", Value::str(&shown))?;
            stop = true;
        }
        made.push(shown);
    }
    cx.sh.verbose("Completed evaluating the archive file entries for potential issues before expansion.")?;
    if stop {
        return Ok(vec![]);
    }
    let status = format!("The archive file '{file}' entries were evaluated and expansion is in progress...");
    for (i, e) in entries.iter().enumerate() {
        let r = zip::extract(&mut src, e, base, force, &mut running(cx.sh));
        if let Err(x) = r {
            return Err(io_flow(x, "ExtractToDirectory", 3));
        }
        cx.sh.host.progress("Expand-Archive", &status, ((i + 1) * 100 / entries.len()) as i64);
    }
    Ok(made)
}

/// Turns an I/O failure into the exception .NET throws.
fn io_error(e: std::io::Error) -> Flow {
    if e.kind() == ErrorKind::Interrupted {
        return Flow::Interrupt;
    }
    let ty = match e.kind() {
        ErrorKind::InvalidData => "System.IO.InvalidDataException",
        ErrorKind::PermissionDenied => "System.UnauthorizedAccessException",
        ErrorKind::NotFound => "System.IO.FileNotFoundException",
        _ => "System.IO.IOException",
    };
    match net_err::<()>(ty, crate::sock::os_text(&e)) {
        Err(f) => f,
        Ok(()) => Flow::Interrupt,
    }
}
fn io_flow(e: std::io::Error, method: &str, args: usize) -> Flow {
    match io_error(e) {
        Flow::Throw(r) => {
            let m = r.exception.as_native::<Exception>().map(|x| x.message.borrow().to_string()).unwrap_or_default();
            let mut x = Exception::new("System.Management.Automation.MethodInvocationException", &format!("Exception calling \"{method}\" with \"{args}\" argument(s): \"{m}\""));
            let id = r.exception.type_name().rsplit('.').next().unwrap_or("").to_string();
            x.inner = Some(r.exception.clone());
            Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(x), &id, "NotSpecified", Value::Null)))
        }
        f => f,
    }
}

// ---- streams --------------------------------------------------------------------

/// What happens to written bytes when the stream is closed.
struct Pack {
    inner: Value,
    kind: Kind,
    level: Level,
    leave: bool,
}
#[derive(Clone, Copy)]
enum Kind {
    Deflate,
    Gzip,
    Zlib,
}

/// Buffered stream: unpacked data, the content of an entry or data to pack.
pub struct MemStream {
    ty: &'static str,
    data: Rc<RefCell<Vec<u8>>>,
    pos: Cell<usize>,
    write: bool,
    pack: RefCell<Option<Pack>>,
}
impl MemStream {
    fn reader(ty: &'static str, d: Vec<u8>) -> Value {
        Value::native(MemStream { ty, data: Rc::new(RefCell::new(d)), pos: Cell::new(0), write: false, pack: RefCell::new(None) })
    }
    pub fn read(&self, b: &mut [u8]) -> usize {
        let d = self.data.borrow();
        let n = b.len().min(d.len().saturating_sub(self.pos.get()));
        b[..n].copy_from_slice(&d[self.pos.get()..self.pos.get() + n]);
        self.pos.set(self.pos.get() + n);
        n
    }
    pub fn write(&self, b: &[u8]) -> R<()> {
        if !self.write {
            return net_err("System.NotSupportedException", "Writing to the compression stream is not supported.");
        }
        let mut d = self.data.borrow_mut();
        let p = self.pos.get();
        let n = (d.len() - p.min(d.len())).min(b.len());
        d[p..p + n].copy_from_slice(&b[..n]);
        d.extend_from_slice(&b[n..]);
        self.pos.set(p + b.len());
        Ok(())
    }
    fn close(&self, sh: &mut Shell) -> R<()> {
        let Some(p) = self.pack.borrow_mut().take() else { return Ok(()) };
        if self.write {
            let d = std::mem::take(&mut *self.data.borrow_mut());
            let c = p.level.deflate();
            let packed = match p.kind {
                Kind::Deflate => finish(DeflateEncoder::new(vec![], c), &d, |e| e.finish()),
                Kind::Zlib => finish(ZlibEncoder::new(vec![], c), &d, |e| e.finish()),
                Kind::Gzip => finish(GzEncoder::new(vec![], c), &d, |e| e.finish()),
            }
            .map_err(io_error)?;
            put(sh, &p.inner, &packed)?;
        }
        if !p.leave {
            sh.call_member(&p.inner, "Close", &[])?;
        }
        Ok(())
    }
}
fn finish<W: Write>(mut e: W, d: &[u8], f: impl FnOnce(W) -> std::io::Result<Vec<u8>>) -> std::io::Result<Vec<u8>> {
    e.write_all(d)?;
    f(e)
}
/// Writes to any stream object.
pub fn put(sh: &mut Shell, to: &Value, b: &[u8]) -> R<()> {
    if let Some(s) = to.as_native::<Stream>() {
        return rsh_core::error::io(s.write_bytes(b), "stream");
    }
    if let Some(s) = to.as_native::<MemStream>() {
        return s.write(b);
    }
    sh.call_member(to, "Write", &[Value::bytes(b), Value::Int(0), Value::Int(b.len() as i32)]).map(|_| ())
}
/// Reads the rest of any stream object.
fn slurp(sh: &mut Shell, v: &Value) -> R<Vec<u8>> {
    if let Some(s) = v.as_native::<Stream>() {
        return rsh_core::error::io(s.read_all(), "stream");
    }
    let mut o = vec![];
    if let Some(s) = v.as_native::<MemStream>() {
        let mut b = vec![0; 1 << 16];
        loop {
            match s.read(&mut b) {
                0 => return Ok(o),
                n => o.extend_from_slice(&b[..n]),
            }
        }
    }
    loop {
        let buf = Value::bytes(&vec![0; 1 << 16]);
        let n = sh.call_member(v, "Read", &[buf.clone(), Value::Int(0), Value::Int(1 << 16)])?.as_i64().unwrap_or(0) as usize;
        if n == 0 {
            return Ok(o);
        }
        o.extend_from_slice(&bytes(sh, &buf)?[..n]);
    }
}
impl NativeObj for MemStream {
    fn type_name(&self) -> Rc<str> {
        self.ty.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.ty.into(), "System.IO.Stream".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["BaseStream", "CanRead", "CanWrite", "CanSeek", "Length", "Position"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Close", "CopyTo", "Dispose", "Flush", "Read", "ReadByte", "Write", "WriteByte"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "basestream" => self.pack.borrow().as_ref().map_or(Value::Null, |p| p.inner.clone()),
            "canread" => Value::Bool(!self.write),
            "canwrite" => Value::Bool(self.write),
            "canseek" => Value::Bool(false),
            "length" => Value::Long(self.data.borrow().len() as i64),
            "position" => Value::Long(self.pos.get() as i64),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        Some(match (l.as_str(), a.len()) {
            ("close" | "dispose", 0) => self.close(sh).map(|_| Value::Empty),
            ("flush", 0) => Ok(Value::Empty),
            ("readbyte", 0) => {
                let mut b = [0];
                Ok(Value::Int(if self.read(&mut b) == 0 { -1 } else { b[0] as i32 }))
            }
            ("read", 1 | 3) => {
                let Value::Array(arr) = &a[0] else { return Some(net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'buffer')")) };
                let size = arr.items.borrow().len();
                let off = (a.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as usize).min(size);
                let mut b = vec![0; (a.get(2).and_then(|v| v.as_i64()).map_or(size - off, |n| n as usize)).min(size - off)];
                let k = self.read(&mut b);
                let mut it = arr.items.borrow_mut();
                for (i, x) in b[..k].iter().enumerate() {
                    it[off + i] = Value::Byte(*x);
                }
                Ok(Value::Int(k as i32))
            }
            ("write", 1 | 3) => bytes(sh, &a[0]).and_then(|b| {
                let off = (a.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as usize).min(b.len());
                let len = (a.get(2).and_then(|v| v.as_i64()).map_or(b.len() - off, |n| n as usize)).min(b.len() - off);
                self.write(&b[off..off + len]).map(|_| Value::Empty)
            }),
            ("writebyte", 1) => self.write(&[a[0].as_i64().unwrap_or(0) as u8]).map(|_| Value::Empty),
            ("copyto", 1 | 2) => {
                let d = self.data.borrow()[self.pos.get().min(self.data.borrow().len())..].to_vec();
                self.pos.set(self.pos.get() + d.len());
                put(sh, &a[0], &d).map(|_| Value::Empty)
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- ZipArchive --------------------------------------------------------------------

const MODE: &str = "System.IO.Compression.ZipArchiveMode";

struct Zip {
    /// Where changes go: a file or a stream object.
    path: Option<String>,
    stream: Option<Value>,
    leave: bool,
    mode: &'static str,
    src: RefCell<Option<Source>>,
    entries: RefCell<Vec<Value>>,
    comment: RefCell<String>,
    open: Cell<bool>,
}
struct ZipEntry {
    owner: RefCell<std::rc::Weak<Handle>>,
    e: RefCell<Entry>,
    level: Level,
    /// Content of new or opened entries of a writable archive.
    data: RefCell<Option<Rc<RefCell<Vec<u8>>>>>,
    /// Added directly from a file.
    gone: Cell<bool>,
}
/// Keeps the archive alive while entries refer to it.
struct Handle(Zip);

struct ArchiveObj(Rc<Handle>);

impl Zip {
    fn entry(&self, i: usize) -> Value {
        self.entries.borrow()[i].clone()
    }
    fn live(&self) -> R<()> {
        if self.open.get() { Ok(()) } else { net_err("System.ObjectDisposedException", "Cannot access a disposed object.\r\nObject name: 'ZipArchive'.") }
    }
    fn close(&self, sh: &mut Shell) -> R<()> {
        if !self.open.replace(false) {
            return Ok(());
        }
        if self.mode != "Read" {
            let mut w = Writer::new(std::io::Cursor::new(vec![]));
            w.comment = self.comment.borrow().clone();
            let mut src = self.src.borrow_mut();
            for v in self.entries.borrow().iter() {
                let Some(z) = v.as_native::<ZipEntry>() else { continue };
                let e = z.e.borrow().clone();
                match (&*z.data.borrow(), &mut *src) {
                    (Some(d), _) => {
                        let d = d.borrow();
                        w.add(e, &mut &d[..], d.len() as u64, z.level, &mut || true).map_err(io_error)?;
                    }
                    (None, Some(s)) if e.offset != u64::MAX => w.copy(s, &e).map_err(io_error)?,
                    _ => w.add(e, &mut std::io::empty(), 0, z.level, &mut || true).map_err(io_error)?,
                }
            }
            // Release the old file before it is replaced.
            *src = None;
            let out = w.finish().map_err(io_error)?.into_inner();
            if let Some(p) = &self.path {
                rsh_core::error::io(std::fs::write(p, &out), p)?;
            } else if let Some(s) = &self.stream {
                if self.mode == "Update" {
                    sh.call_member(s, "SetLength", &[Value::Long(0)])?;
                    sh.call_member(s, "Seek", &[Value::Long(0), Value::str("Begin")])?;
                }
                put(sh, s, &out)?;
            }
        }
        *self.src.borrow_mut() = None;
        match &self.stream {
            Some(s) if !self.leave => sh.call_member(s, "Close", &[]).map(|_| ()),
            _ => Ok(()),
        }
    }
    fn load(&self, me: &Rc<Handle>) -> R<()> {
        let mut src = self.src.borrow_mut();
        let Some(s) = &mut *src else { return Ok(()) };
        let (l, c) = zip::read_directory(s).map_err(io_error)?;
        *self.comment.borrow_mut() = c;
        *self.entries.borrow_mut() = l.into_iter().map(|e| Value::native(ZipEntry { owner: RefCell::new(Rc::downgrade(me)), e: RefCell::new(e), level: Level::Optimal, data: RefCell::new(None), gone: Cell::new(false) })).collect();
        Ok(())
    }
    fn create(&self, me: &Rc<Handle>, name: &str, level: Level) -> R<usize> {
        self.live()?;
        if self.mode == "Read" {
            return net_err("System.NotSupportedException", "Cannot create entries on an archive opened in read mode.");
        }
        if name.is_empty() {
            return net_err("System.ArgumentException", "The value cannot be an empty string. (Parameter 'entryName')");
        }
        let e = Entry { name: name.into(), time: dos_time(&DateTime::now()), offset: u64::MAX, ..Default::default() };
        self.entries.borrow_mut().push(Value::native(ZipEntry { owner: RefCell::new(Rc::downgrade(me)), e: RefCell::new(e), level, data: RefCell::new(Some(Rc::default())), gone: Cell::new(false) }));
        Ok(self.entries.borrow().len() - 1)
    }
}

fn mode_of(v: Option<&Value>) -> &'static str {
    match v.map(|v| v.to_string_lossy().to_lowercase()).as_deref() {
        Some("create" | "1") => "Create",
        Some("update" | "2") => "Update",
        _ => "Read",
    }
}

fn open_file(sh: &Shell, p: &str, mode: &'static str) -> R<Value> {
    let p = sh.resolve_fs_path(p);
    let there = Path::new(&p).exists();
    let src = match mode {
        "Create" => {
            // Reserves the name, like opening the file for writing does.
            rsh_core::error::io(std::fs::OpenOptions::new().write(true).create_new(true).open(&p), &p)?;
            None
        }
        "Update" if !there => {
            rsh_core::error::io(std::fs::File::create(&p), &p)?;
            None
        }
        "Update" if std::fs::metadata(&p).is_ok_and(|m| m.len() == 0) => None,
        // The whole archive is kept in memory while it is changed.
        "Update" => Some(zip::memory(rsh_core::error::io(std::fs::read(&p), &p)?)),
        _ => Some(rsh_core::error::io(zip::open(&p), &p)?),
    };
    archive(Zip { path: Some(p), stream: None, leave: false, mode, src: RefCell::new(src), entries: RefCell::default(), comment: RefCell::default(), open: Cell::new(true) })
}
fn archive(z: Zip) -> R<Value> {
    let h = Rc::new(Handle(z));
    h.0.load(&h)?;
    Ok(Value::native(ArchiveObj(h)))
}

impl NativeObj for ArchiveObj {
    fn type_name(&self) -> Rc<str> {
        "System.IO.Compression.ZipArchive".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Comment", "Entries", "Mode"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["CreateEntry", "Dispose", "DisposeAsync", "GetEntry"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let z = &self.0 .0;
        Some(match n.to_ascii_lowercase().as_str() {
            "entries" => Value::array(z.entries.borrow().clone()),
            "mode" => enum_value(MODE, z.mode),
            "comment" => Value::str(&*z.comment.borrow()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if !n.eq_ignore_ascii_case("Comment") {
            return None;
        }
        *self.0 .0.comment.borrow_mut() = v.to_string_lossy();
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let z = &self.0 .0;
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("dispose" | "disposeasync", 0) => z.close(sh).map(|_| Value::Empty),
            ("getentry", 1) => {
                let k = s(a, 0);
                z.live().map(|_| z.entries.borrow().iter().find(|e| e.as_native::<ZipEntry>().is_some_and(|e| *e.e.borrow().name == *k)).cloned().unwrap_or(Value::Null))
            }
            ("createentry", 1 | 2) => z.create(&self.0, &s(a, 0), a.get(1).map_or(Level::Optimal, |l| Level::named(&l.to_string_lossy()))).map(|i| z.entry(i)),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ZipEntry {
    fn with<T>(&self, f: impl FnOnce(&Rc<Handle>) -> R<T>) -> R<T> {
        match self.owner.borrow().upgrade() {
            Some(h) if !self.gone.get() => {
                h.0.live()?;
                f(&h)
            }
            _ => net_err("System.InvalidOperationException", "Cannot modify deleted entry."),
        }
    }
    fn content(&self) -> R<Vec<u8>> {
        if let Some(d) = &*self.data.borrow() {
            return Ok(d.borrow().clone());
        }
        self.with(|h| match &mut *h.0.src.borrow_mut() {
            Some(s) => zip::unpack_vec(s, &self.e.borrow()).map_err(io_error),
            None => Ok(vec![]),
        })
    }
}
impl NativeObj for ZipEntry {
    fn type_name(&self) -> Rc<str> {
        "System.IO.Compression.ZipArchiveEntry".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Archive", "Crc32", "IsEncrypted", "CompressionMethod", "CompressedLength", "ExternalAttributes", "Comment", "FullName", "LastWriteTime", "Length", "Name"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Delete", "Open"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let e = self.e.borrow();
        Some(match n.to_ascii_lowercase().as_str() {
            "archive" => self.owner.borrow().upgrade().map_or(Value::Null, |h| Value::native(ArchiveObj(h))),
            "crc32" => Value::UInt(e.crc),
            "isencrypted" => Value::Bool(e.encrypted()),
            "compressionmethod" => Value::str(if e.method == 0 { "Stored" } else { "Deflate" }),
            "compressedlength" => Value::Long(e.packed as i64),
            "externalattributes" => Value::Int(e.attrs as i32),
            "comment" => Value::str(&e.comment),
            "fullname" => Value::str(&e.name),
            "name" => Value::str(e.name.rsplit(['/', '\\']).next().unwrap_or("")),
            "length" => Value::Long(self.data.borrow().as_ref().map_or(e.size, |d| d.borrow().len() as u64) as i64),
            "lastwritetime" => Value::native(DateOffset::from_date(&DateTime::local(e.modified()))),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "lastwritetime" => {
                let d = match v {
                    Value::Date(d) => *d,
                    v => match v.as_native::<DateOffset>() {
                        Some(o) => DateTime::local(o.ticks),
                        None => return Some(net_err("System.ArgumentException", "A date was expected.")),
                    },
                };
                if !(1980..=2107).contains(&d.year()) {
                    return Some(net_err("System.ArgumentOutOfRangeException", "The DateTimeOffset specified cannot be converted into a Zip file timestamp. (Parameter 'value')"));
                }
                self.e.borrow_mut().time = dos_time(&d);
            }
            "externalattributes" => self.e.borrow_mut().attrs = v.as_i64().unwrap_or(0) as u32,
            "comment" => self.e.borrow_mut().comment = v.to_string_lossy(),
            _ => return None,
        }
        Some(Ok(()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("open", 0 | 1) => self.with(|h| {
                if h.0.mode == "Read" {
                    if self.e.borrow().encrypted() {
                        return net_err("System.IO.InvalidDataException", "The archive entry is encrypted, which is not supported.");
                    }
                    let d = match &mut *h.0.src.borrow_mut() {
                        Some(s) => zip::unpack_vec(s, &self.e.borrow()).map_err(io_error)?,
                        None => vec![],
                    };
                    return Ok(MemStream::reader("System.IO.Compression.DeflateStream", d));
                }
                if self.data.borrow().is_none() {
                    let d = match &mut *h.0.src.borrow_mut() {
                        Some(s) => zip::unpack_vec(s, &self.e.borrow()).map_err(io_error)?,
                        None => vec![],
                    };
                    *self.data.borrow_mut() = Some(Rc::new(RefCell::new(d)));
                }
                let d = self.data.borrow().clone().unwrap_or_default();
                Ok(Value::native(MemStream { ty: "System.IO.Compression.WrappedStream", data: d, pos: Cell::new(0), write: true, pack: RefCell::new(None) }))
            }),
            ("delete", 0) => self.with(|h| {
                if h.0.mode != "Update" {
                    return net_err("System.NotSupportedException", "Delete can only be used when the archive is in Update mode.");
                }
                let same = |v: &Value| v.as_native::<ZipEntry>().is_some_and(|z| std::ptr::eq(z, self));
                h.0.entries.borrow_mut().retain(|v| !same(v));
                self.gone.set(true);
                Ok(Value::Empty)
            }),
            ("tostring", 0) => Ok(Value::str(&self.e.borrow().name)),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.e.borrow().name.clone()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- static methods and constructors ---------------------------------------------------

fn from_directory(sh: &mut Shell, a: &[Value]) -> R<Value> {
    let (src, dest) = (sh.resolve_fs_path(&s(a, 0)), sh.resolve_fs_path(&s(a, 1)));
    let level = a.get(2).map_or(Level::Optimal, |l| Level::named(&l.to_string_lossy()));
    let with_base = a.get(3).is_some_and(|v| v.truthy());
    let root = PathBuf::from(clean(&src));
    if !root.is_dir() {
        return net_err("System.IO.DirectoryNotFoundException", format!("Could not find a part of the path '{src}'."));
    }
    let base = if with_base { root.parent().unwrap_or(&root).to_path_buf() } else { root.clone() };
    let f = rsh_core::error::io(std::fs::OpenOptions::new().write(true).create_new(true).open(&dest), &dest)?;
    let mut run = running(sh);
    let r = (|| -> std::io::Result<()> {
        let mut w = Writer::new(std::io::BufWriter::new(f));
        // Folders without any content get an entry of their own.
        let mut todo = std::collections::VecDeque::from([root.clone()]);
        while let Some(d) = todo.pop_front() {
            let mut l: Vec<_> = std::fs::read_dir(&d)?.collect::<std::io::Result<_>>()?;
            l.sort_by_key(|e| e.file_name().to_string_lossy().to_uppercase());
            let name = |p: &Path| p.strip_prefix(&base).unwrap_or(p).to_string_lossy().replace('\\', "/");
            if l.is_empty() && (d != root || with_base) {
                let e = Entry { name: name(&d) + "/", time: dos_time(&DateTime::from_system(std::fs::metadata(&d)?.modified()?).to_local()), ..Default::default() };
                w.add(e, &mut std::io::empty(), 0, level, &mut || true)?;
            }
            for e in l {
                let p = e.path();
                if p.is_dir() {
                    todo.push_back(p);
                } else if p != Path::new(&dest) {
                    let f = std::fs::File::open(&p)?;
                    let m = f.metadata()?;
                    let e = Entry { name: name(&p), time: dos_time(&DateTime::from_system(m.modified()?).to_local()), ..Default::default() };
                    w.add(e, &mut &f, m.len(), level, &mut run)?;
                }
            }
        }
        w.finish().map(|_| ())
    })();
    match r {
        Ok(()) => Ok(Value::Empty),
        Err(e) => {
            let _ = std::fs::remove_file(&dest);
            Err(io_error(e))
        }
    }
}

fn to_directory(sh: &mut Shell, a: &[Value]) -> R<Value> {
    let dest = sh.resolve_fs_path(&s(a, 1));
    let over = a[2..].iter().any(|v| matches!(v, Value::Bool(true)));
    let mut run = running(sh);
    if let Some(z) = a[0].as_native::<ArchiveObj>() {
        for v in z.0 .0.entries.borrow().iter() {
            let Some(e) = v.as_native::<ZipEntry>() else { continue };
            z.0 .0.live()?;
            if let Some(src) = &mut *z.0 .0.src.borrow_mut() {
                zip::extract(src, &e.e.borrow(), Path::new(&dest), over, &mut run).map_err(io_error)?;
            }
        }
        return Ok(Value::Empty);
    }
    let mut src = match a[0].as_native::<Stream>() {
        Some(st) => zip::memory(rsh_core::error::io(st.read_all(), "stream")?),
        None => {
            let p = sh.resolve_fs_path(&s(a, 0));
            rsh_core::error::io(zip::open(&p), &p)?
        }
    };
    let (l, _) = zip::read_directory(&mut src).map_err(io_error)?;
    std::fs::create_dir_all(&dest).map_err(io_error)?;
    for e in &l {
        zip::extract(&mut src, e, Path::new(&dest), over, &mut run).map_err(io_error)?;
    }
    Ok(Value::Empty)
}

fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let a = a?;
    let l = m.to_ascii_lowercase();
    match (ty, l.as_str(), a.len()) {
        ("System.IO.Compression.ZipFile", "createfromdirectory", 2..=5) => Some(from_directory(sh, a)),
        ("System.IO.Compression.ZipFile" | "System.IO.Compression.ZipFileExtensions", "extracttodirectory", 2..=4) => Some(to_directory(sh, a)),
        ("System.IO.Compression.ZipFile", "openread", 1) => Some(open_file(sh, &s(a, 0), "Read")),
        ("System.IO.Compression.ZipFile", "open", 2 | 3) => Some(open_file(sh, &s(a, 0), mode_of(a.get(1)))),
        ("System.IO.Compression.ZipFileExtensions", "extracttofile", 2 | 3) => {
            let e = a[0].as_native::<ZipEntry>()?;
            let p = sh.resolve_fs_path(&s(a, 1));
            let over = a.get(2).is_some_and(|v| v.truthy());
            Some((|| {
                if !over && Path::new(&p).exists() {
                    return net_err("System.IO.IOException", format!("The file '{p}' already exists."));
                }
                let d = e.content()?;
                rsh_core::error::io(std::fs::write(&p, d), &p)?;
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&p) {
                    let _ = f.set_times(std::fs::FileTimes::new().set_modified(DateTime::local(e.e.borrow().modified()).to_system()));
                }
                Ok(Value::Empty)
            })())
        }
        ("System.IO.Compression.ZipFileExtensions", "createentryfromfile", 3 | 4) => {
            let z = a[0].as_native::<ArchiveObj>()?;
            let p = sh.resolve_fs_path(&s(a, 1));
            Some((|| {
                let d = rsh_core::error::io(std::fs::read(&p), &p)?;
                let i = z.0 .0.create(&z.0, &s(a, 2), a.get(3).map_or(Level::Optimal, |l| Level::named(&l.to_string_lossy())))?;
                let v = z.0 .0.entry(i);
                if let Some(e) = v.as_native::<ZipEntry>() {
                    *e.data.borrow_mut() = Some(Rc::new(RefCell::new(d)));
                    if let Ok(t) = std::fs::metadata(&p).and_then(|m| m.modified()) {
                        e.e.borrow_mut().time = dos_time(&DateTime::from_system(t).to_local());
                    }
                }
                Ok(v)
            })())
        }
        _ => None,
    }
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let short = ty.strip_prefix("System.IO.Compression.")?;
    let (kind, name) = match short {
        "GZipStream" => (Kind::Gzip, "System.IO.Compression.GZipStream"),
        "DeflateStream" => (Kind::Deflate, "System.IO.Compression.DeflateStream"),
        "ZLibStream" => (Kind::Zlib, "System.IO.Compression.ZLibStream"),
        "ZipArchive" if !a.is_empty() => {
            let mode = mode_of(a.get(1));
            let leave = a.get(2).is_some_and(|v| v.truthy());
            return Some((|| {
                let src = if mode == "Create" {
                    None
                } else {
                    let d = slurp(sh, &a[0])?;
                    (mode == "Read" || !d.is_empty()).then(|| zip::memory(d))
                };
                archive(Zip { path: None, stream: Some(a[0].clone()), leave, mode, src: RefCell::new(src), entries: RefCell::default(), comment: RefCell::default(), open: Cell::new(true) })
            })());
        }
        _ => return None,
    };
    if a.len() < 2 {
        return None;
    }
    let how = a[1].to_string_lossy();
    let leave = a.get(2).is_some_and(|v| v.truthy());
    let is_level = matches!(&a[1], Value::Enum(d, _) if d.name.ends_with("CompressionLevel")) || matches!(how.to_ascii_lowercase().as_str(), "optimal" | "fastest" | "nocompression" | "smallestsize");
    let write = is_level || matches!(how.to_ascii_lowercase().as_str(), "compress" | "1");
    Some((|| {
        let data = if write {
            vec![]
        } else {
            let d = slurp(sh, &a[0])?;
            let mut o = vec![];
            let r = match kind {
                Kind::Gzip if d.is_empty() => Ok(0),
                Kind::Gzip => MultiGzDecoder::new(&d[..]).read_to_end(&mut o),
                Kind::Zlib => ZlibDecoder::new(&d[..]).read_to_end(&mut o),
                Kind::Deflate => DeflateDecoder::new(&d[..]).read_to_end(&mut o),
            };
            if r.is_err() {
                return net_err("System.IO.InvalidDataException", if matches!(kind, Kind::Gzip) { "The archive entry was compressed using an unsupported compression method." } else { "Found invalid data while decoding." });
            }
            o
        };
        let level = if is_level { Level::named(&how) } else { Level::Optimal };
        Ok(Value::native(MemStream { ty: name, data: Rc::new(RefCell::new(data)), pos: Cell::new(0), write, pack: RefCell::new(Some(Pack { inner: a[0].clone(), kind, level, leave })) }))
    })())
}

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("compress-archive", CmdletEntry::New(|| Box::new(Compress::default()))), ("expand-archive", CmdletEntry::Proc(expand))]);
    sh.ext.statics.push(Rc::new(statics));
}
