//! `Get-Content`, `Set-Content`, `Add-Content` and `Clear-Content`.

use crate::common::*;
use rsh_core::encoding::{detect_bom, Enc};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::{Cmdlet, Cx};
use rsh_core::provider::filesystem::{fs_exception, fs_record};
use rsh_core::provider::Loc;
use rsh_core::text::Wildcard;
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{BufWriter, Read, Result as IoResult, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;

// ---- Get-Content --------------------------------------------------------------------------

struct Want {
    total: Option<u64>,
    tail: Option<u64>,
    /// Items per output object; 0 means everything at once.
    group: usize,
    raw: bool,
    bytes: bool,
    wait: bool,
    delim: Option<Rc<str>>,
    enc: Option<Enc>,
}

fn conflict<T>(msg: String) -> R<T> {
    throw("System.Management.Automation.PSInvalidOperationException", msg, "InvalidOperation", "InvalidOperation", Value::Null)
}

fn encoding(cx: &mut Cx) -> R<Option<Enc>> {
    let Some(v) = cx.args.get("Encoding").filter(|v| !v.is_null()) else { return Ok(None) };
    match Enc::from_value(v) {
        Some(e) => Ok(Some(e)),
        None => {
            let t = v.to_str();
            let m = format!("Cannot process argument transformation on parameter 'Encoding'. '{t}' is not a supported encoding name. For information on defining a custom encoding, see the documentation for the Encoding.RegisterProvider method. (Parameter 'name')");
            throw("System.Management.Automation.ParameterBindingArgumentTransformationException", m, "ParameterArgumentTransformationError", "InvalidData", Value::Null)
        }
    }
}

pub fn get_content(cx: &mut Cx) -> R<()> {
    let count = |n: &str| cx.int(n).filter(|n| *n >= 0).map(|n| n as u64);
    let mut w = Want {
        total: count("TotalCount"),
        tail: count("Tail"),
        group: cx.int("ReadCount").map_or(1, |n| n.max(0) as usize),
        raw: cx.switch("Raw"),
        bytes: cx.switch("AsByteStream"),
        wait: cx.switch("Wait"),
        delim: cx.str("Delimiter").filter(|d| !d.is_empty()),
        enc: None,
    };
    w.enc = encoding(cx)?;
    if w.total.is_some() && w.tail.is_some() {
        return throw(
            "System.InvalidOperationException",
            "The parameters TotalCount and Tail cannot be used together. Please specify only one parameter.",
            "TailAndHeadCannotCoexist",
            "InvalidOperation",
            Value::Null,
        );
    }
    let stream = cx.str("Stream");
    let pick = Pick::from(cx);
    let force = cx.switch("Force");
    let (paths, lit) = cx.paths();
    for p in paths {
        let found = resolve(cx, &p, lit, force, &pick)?;
        if found.is_empty() && (pick.active() || !lit && Wildcard::has_wildcards(&p)) {
            cx.err(
                "System.Management.Automation.ItemNotFoundException",
                format!("An object at the specified path {p} does not exist, or has been filtered by the -Include or -Exclude parameter."),
                "ItemNotFound",
                "ObjectNotFound",
                Value::Str(p),
            )?;
            continue;
        }
        for l in found {
            cx.sh.check_interrupt()?;
            let r = if l.is_fs() { read_file(cx, &l, &w, stream.as_deref()) } else { read_store(cx, &l, &w) };
            cx.soften(r)?;
        }
    }
    Ok(())
}

fn read_store(cx: &mut Cx, l: &Loc, w: &Want) -> R<()> {
    let v = l.prov.clone().get_content(cx.sh, l)?;
    let mut v = v.to_vec();
    if let Some(n) = w.total {
        v.truncate(n as usize);
    }
    if let Some(n) = w.tail {
        v.drain(..v.len().saturating_sub(n as usize));
    }
    let mut g = Groups::new(w);
    for x in v {
        g.put(cx, x)?;
    }
    g.end(cx)
}

fn reader_error(e: &std::io::Error, p: &str) -> ErrorRecord {
    let (ty, msg) = fs_exception(e, p);
    let (id, cat) = match ty {
        "System.IO.FileNotFoundException" => ("GetContentReaderFileNotFoundError", "ObjectNotFound"),
        "System.IO.DirectoryNotFoundException" => ("GetContentReaderDirectoryNotFoundError", "ObjectNotFound"),
        "System.UnauthorizedAccessException" => ("GetContentReaderUnauthorizedAccessError", "PermissionDenied"),
        _ => ("GetContentReaderIOError", "ReadError"),
    };
    ErrorRecord::new(ty, msg, id, cat, Value::str(p))
}

/// Combines items according to `-ReadCount`.
struct Groups {
    size: usize,
    bytes: bool,
    buf: Vec<Value>,
}
impl Groups {
    fn new(w: &Want) -> Self {
        Groups { size: w.group, bytes: w.bytes, buf: vec![] }
    }
    #[inline]
    fn put(&mut self, cx: &mut Cx, v: Value) -> R<()> {
        if self.size == 1 {
            return cx.write(v);
        }
        self.buf.push(v);
        if self.size > 0 && self.buf.len() >= self.size {
            return self.flush(cx);
        }
        Ok(())
    }
    fn flush(&mut self, cx: &mut Cx) -> R<()> {
        let v = std::mem::take(&mut self.buf);
        cx.write(if self.bytes { Value::typed_array(Ty::Byte, v) } else { Value::array(v) })
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if self.buf.is_empty() { Ok(()) } else { self.flush(cx) }
    }
}

fn read_file(cx: &mut Cx, l: &Loc, w: &Want, stream: Option<&str>) -> R<()> {
    let p = &l.path;
    if Path::new(p).is_dir() && stream.is_none() {
        return cx.err("System.InvalidOperationException", format!("Unable to get content because it is a directory: '{p}'. Please use 'Get-ChildItem' instead."), "GetContainerContentException", "InvalidOperation", Value::Null);
    }
    if w.raw {
        for (on, n) in [(w.total.is_some(), "TotalCount"), (w.tail.is_some(), "Tail"), (w.delim.is_some(), "Delimiter")] {
            if on {
                return conflict(format!("The 'Raw' and '{n}' parameters cannot be specified in the same command."));
            }
        }
        if w.wait {
            return conflict("The Raw and Wait parameters cannot be specified in the same command.".into());
        }
    }
    let open = match stream {
        Some(s) => format!("{p}:{}", s.trim_start_matches(':')),
        None => p.clone(),
    };
    let mut f = match File::open(&open) {
        Ok(f) => f,
        Err(e) => {
            if let (Some(s), Some(2)) = (stream, e.raw_os_error()) {
                return cx.err("System.IO.FileNotFoundException", format!("Could not open the alternate data stream '{s}' of the file '{p}'."), "GetContentReaderFileNotFoundError", "ObjectNotFound", Value::str(p));
            }
            return cx.error(reader_error(&e, p));
        }
    };
    let bad = |e: std::io::Error| Flow::Throw(Rc::new(reader_error(&e, p)));
    if w.bytes {
        read_bytes(cx, &mut f, w, &bad)?;
        return if w.wait { follow(cx, f, &open, w, Enc::Utf8, &bad) } else { Ok(()) };
    }
    let mut head = [0u8; 4];
    let n = fill(&mut f, &mut head).map_err(bad)?;
    let (enc, bom) = detect_bom(&head[..n]).unwrap_or((w.enc.unwrap_or(Enc::Utf8), 0));
    f.seek(SeekFrom::Start(bom as u64)).map_err(bad)?;
    if w.raw {
        let mut b = Vec::new();
        f.read_to_end(&mut b).map_err(bad)?;
        // An empty file gives no object at all.
        return if b.is_empty() { Ok(()) } else { cx.write(Value::Str(text(enc, b))) };
    }
    let mut g = Groups::new(w);
    // Two-byte and four-byte encodings need the text before lines can be found.
    let wide = matches!(enc, Enc::Utf16Le | Enc::Utf16Be | Enc::Utf32Le | Enc::Utf32Be);
    if wide || w.delim.is_some() || w.tail.is_some() && w.delim.is_some() {
        let mut b = Vec::new();
        f.read_to_end(&mut b).map_err(bad)?;
        let t = enc.decode(&b);
        let parts: Vec<&str> = match &w.delim {
            Some(d) => {
                let mut v: Vec<&str> = t.split(&**d).collect();
                if v.last() == Some(&"") {
                    v.pop();
                }
                v
            }
            None => lines(&t),
        };
        let from = w.tail.map_or(0, |n| parts.len().saturating_sub(n as usize));
        let to = w.total.map_or(parts.len(), |n| parts.len().min(n as usize));
        for s in &parts[from..to] {
            g.put(cx, Value::str(s))?;
        }
    } else if w.total != Some(0) {
        if let Some(n) = w.tail {
            let at = tail_start(&mut f, bom as u64, n).map_err(bad)?;
            f.seek(SeekFrom::Start(at)).map_err(bad)?;
        }
        if w.tail != Some(0) {
            let mut left = w.total.unwrap_or(u64::MAX);
            each_line(&mut f, &bad, |line| {
                g.put(cx, Value::Str(text_ref(enc, line)))?;
                left -= 1;
                Ok(left > 0)
            })?;
        } else {
            f.seek(SeekFrom::End(0)).map_err(bad)?;
        }
    }
    g.end(cx)?;
    if w.wait && w.total.is_none() { follow(cx, f, &open, w, enc, &bad) } else { Ok(()) }
}

fn text(enc: Enc, b: Vec<u8>) -> Rc<str> {
    if matches!(enc, Enc::Utf8 | Enc::Utf8Bom) {
        return match String::from_utf8(b) {
            Ok(s) => s.into(),
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into(),
        };
    }
    enc.decode(&b).into()
}
#[inline]
fn text_ref(enc: Enc, b: &[u8]) -> Rc<str> {
    match (enc, std::str::from_utf8(b)) {
        (Enc::Utf8 | Enc::Utf8Bom, Ok(s)) => s.into(),
        _ => enc.decode(b).into(),
    }
}

/// Splits at `\r\n`, `\n` and `\r`.
fn lines(t: &str) -> Vec<&str> {
    let b = t.as_bytes();
    let (mut o, mut s, mut i) = (Vec::new(), 0, 0);
    while i < b.len() {
        if b[i] == b'\n' || b[i] == b'\r' {
            o.push(&t[s..i]);
            if b[i] == b'\r' && b.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            s = i + 1;
        }
        i += 1;
    }
    if s < b.len() {
        o.push(&t[s..]);
    }
    o
}

fn fill(f: &mut File, b: &mut [u8]) -> IoResult<usize> {
    let mut n = 0;
    while n < b.len() {
        match f.read(&mut b[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Position of the first `\n` or `\r`, checked eight bytes at a time.
#[inline]
fn line_end(b: &[u8]) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let has = |x: u64, c: u8| {
        let y = x ^ (LO * c as u64);
        y.wrapping_sub(LO) & !y & HI
    };
    let mut i = 0;
    while i + 8 <= b.len() {
        let x = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let m = has(x, b'\n') | has(x, b'\r');
        if m != 0 {
            return Some(i + (m.trailing_zeros() / 8) as usize);
        }
        i += 8;
    }
    b[i..].iter().position(|c| *c == b'\n' || *c == b'\r').map(|p| p + i)
}

/// Streams the lines of a file. `f` returns false to stop.
fn each_line(file: &mut File, bad: &dyn Fn(std::io::Error) -> Flow, mut f: impl FnMut(&[u8]) -> R<bool>) -> R<()> {
    let mut buf = vec![0u8; 1 << 16];
    // Bytes `at..len` are read but not split yet.
    let (mut at, mut len) = (0, 0);
    let mut skip_lf = false;
    loop {
        if at > 0 {
            buf.copy_within(at..len, 0);
            len -= at;
            at = 0;
        }
        if len == buf.len() {
            buf.resize(len * 2, 0);
        }
        let mut seen = len;
        let n = file.read(&mut buf[len..]).map_err(bad)?;
        if n == 0 {
            if len > 0 {
                f(&buf[..len])?;
            }
            return Ok(());
        }
        len += n;
        loop {
            if skip_lf && at < len {
                skip_lf = false;
                if buf[at] == b'\n' {
                    at += 1;
                }
                seen = seen.max(at);
            }
            let Some(e) = line_end(&buf[seen.max(at)..len]).map(|i| i + seen.max(at)) else { break };
            // The `\n` of a `\r\n` may only arrive with the next block.
            skip_lf = buf[e] == b'\r';
            let more = f(&buf[at..e])?;
            at = e + 1;
            seen = at;
            if !more {
                return Ok(());
            }
        }
    }
}

/// Offset where the last `n` lines start.
fn tail_start(f: &mut File, start: u64, n: u64) -> IoResult<u64> {
    let end = f.seek(SeekFrom::End(0))?;
    if n == 0 {
        return Ok(end);
    }
    let mut pos = end;
    let mut left = n;
    let mut buf = vec![0u8; 1 << 16];
    // Byte after the one being looked at; none at the end of the file.
    let mut next: Option<u8> = None;
    while pos > start {
        let size = (pos - start).min(buf.len() as u64) as usize;
        pos -= size as u64;
        f.seek(SeekFrom::Start(pos))?;
        let b = &mut buf[..size];
        f.read_exact(b)?;
        for i in (0..size).rev() {
            let c = b[i];
            let brk = c == b'\n' || c == b'\r' && next != Some(b'\n');
            // The line break at the very end closes the last line.
            if brk && next.is_some() {
                left -= 1;
                if left == 0 {
                    return Ok(pos + i as u64 + 1);
                }
            }
            if c == b'\r' && next == Some(b'\n') && pos + i as u64 + 2 == end {
                // `\r\n` at the end was already skipped.
            }
            next = Some(c);
        }
    }
    Ok(start)
}

fn read_bytes(cx: &mut Cx, f: &mut File, w: &Want, bad: &dyn Fn(std::io::Error) -> Flow) -> R<()> {
    if let Some(n) = w.tail {
        let len = f.seek(SeekFrom::End(0)).map_err(bad)?;
        f.seek(SeekFrom::Start(len.saturating_sub(n))).map_err(bad)?;
    }
    if w.raw || w.group == 0 {
        let mut b = Vec::new();
        f.take(w.total.unwrap_or(u64::MAX)).read_to_end(&mut b).map_err(bad)?;
        return if b.is_empty() && !w.raw { Ok(()) } else { cx.write(Value::bytes(&b)) };
    }
    let mut g = Groups::new(w);
    let mut left = w.total.unwrap_or(u64::MAX);
    let mut buf = vec![0u8; 1 << 16];
    while left > 0 {
        cx.sh.check_interrupt()?;
        let n = f.read(&mut buf).map_err(bad)?.min(left.min(usize::MAX as u64) as usize);
        if n == 0 {
            break;
        }
        left -= n as u64;
        for c in &buf[..n] {
            g.put(cx, Value::Byte(*c))?;
        }
    }
    g.end(cx)
}

/// `-Wait`: writes what is appended to the file until the user interrupts.
fn follow(cx: &mut Cx, mut f: File, path: &str, w: &Want, enc: Enc, bad: &dyn Fn(std::io::Error) -> Flow) -> R<()> {
    let mut pos = f.stream_position().map_err(bad)?;
    let mut rest: Vec<u8> = Vec::new();
    loop {
        rsh_core::host::flush();
        cx.sh.sleep(200)?;
        // Log rotation replaces or empties the file.
        match std::fs::metadata(path) {
            Ok(m) if m.len() < pos => {
                f = File::open(path).map_err(bad)?;
                pos = 0;
                rest.clear();
            }
            Ok(m) if m.len() == pos => continue,
            Ok(_) => {}
            Err(_) => return Ok(()),
        }
        f.seek(SeekFrom::Start(pos)).map_err(bad)?;
        let mut b = Vec::new();
        pos += f.read_to_end(&mut b).map_err(bad)? as u64;
        if w.bytes {
            for c in b {
                cx.write(Value::Byte(c))?;
            }
            continue;
        }
        rest.extend(b);
        // Only whole lines are written.
        let step = match enc {
            Enc::Utf16Le | Enc::Utf16Be => 2,
            Enc::Utf32Le | Enc::Utf32Be => 4,
            _ => 1,
        };
        let end = if step == 1 {
            rest.iter().rposition(|c| *c == b'\n').map(|i| i + 1)
        } else {
            rest.chunks_exact(step).rposition(|c| c.iter().filter(|x| **x != 0).eq([&b'\n'])).map(|i| (i + 1) * step)
        };
        if let Some(e) = end {
            let t = enc.decode(&rest[..e]);
            rest.drain(..e);
            for s in lines(&t) {
                cx.write(Value::str(s))?;
            }
        }
    }
}

// ---- Set-Content, Add-Content ------------------------------------------------------------------

enum Out {
    File {
        w: BufWriter<File>,
        enc: Enc,
        path: String,
        /// Write protection that -Force lifted for the time of writing.
        lock: Option<Permissions>,
    },
    Store(Loc, Vec<Value>),
}

pub struct WriteContent {
    add: bool,
    outs: Vec<Out>,
    opened: Option<Vec<Rc<str>>>,
    line: bool,
    bytes: bool,
    enc: Option<Enc>,
}

pub fn set_content() -> Box<dyn Cmdlet> {
    Box::new(WriteContent { add: false, outs: vec![], opened: None, line: true, bytes: false, enc: None })
}
pub fn add_content() -> Box<dyn Cmdlet> {
    Box::new(WriteContent { add: true, outs: vec![], opened: None, line: true, bytes: false, enc: None })
}

fn writer_error(e: &std::io::Error, p: &str) -> ErrorRecord {
    let (ty, msg) = fs_exception(e, p);
    let (id, cat) = match ty {
        "System.IO.FileNotFoundException" => ("GetContentWriterFileNotFoundError", "ObjectNotFound"),
        "System.IO.DirectoryNotFoundException" => ("GetContentWriterDirectoryNotFoundError", "ObjectNotFound"),
        "System.UnauthorizedAccessException" => ("GetContentWriterUnauthorizedAccessError", "PermissionDenied"),
        _ => ("GetContentWriterIOError", "WriteError"),
    };
    ErrorRecord::new(ty, msg, id, cat, Value::str(p))
}

/// Lifts the write protection and returns it for later.
fn unlock(p: &str) -> Option<Permissions> {
    let old = std::fs::metadata(p).ok()?.permissions();
    if !old.readonly() {
        return None;
    }
    let mut a = old.clone();
    #[allow(clippy::permissions_set_readonly_false)]
    a.set_readonly(false);
    std::fs::set_permissions(p, a).ok()?;
    Some(old)
}

impl WriteContent {
    fn open(&mut self, cx: &mut Cx, paths: &[Rc<str>], lit: bool) -> R<()> {
        let pick = Pick::from(cx);
        let stream = cx.str("Stream");
        for p in paths {
            // Files that do not exist yet are created.
            let at = if !lit && Wildcard::has_wildcards(p) {
                let v = resolve(cx, p, false, true, &pick)?;
                if v.is_empty() {
                    let l = cx.sh.locate_path(p)?;
                    if l.is_fs() {
                        cx.err("System.IO.IOException", format!("An object at the specified path {p} does not exist, or has been filtered by the -Include or -Exclude parameter."), "ItemNotFound", "ObjectNotFound", Value::Str(p.clone()))?;
                    }
                }
                v
            } else {
                let r = cx.sh.locate_path(&if lit { p.to_string() } else { p.replace('`', "") });
                let mut v: Vec<Loc> = cx.soften(r)?.into_iter().collect();
                v.retain(|l| pick.name_ok(&l.name()));
                v
            };
            for l in at {
                let shown = if l.is_fs() { l.path.clone() } else { l.display() };
                if !cx.should_process(&format!("Path: {shown}"), if self.add { "Add Content" } else { "Set Content" })? {
                    continue;
                }
                if !l.is_fs() {
                    self.outs.push(Out::Store(l, vec![]));
                    continue;
                }
                let path = match &stream {
                    Some(s) => format!("{}:{}", l.path, s.trim_start_matches(':')),
                    None => l.path.clone(),
                };
                let locked = if cx.switch("Force") { unlock(&l.path) } else { None };
                if Path::new(&l.path).is_dir() && stream.is_none() {
                    if !self.add {
                        let m = format!("Unable to clear content of '{}' because it is a directory. Clear-Content is only supported on files.", l.path);
                        cx.err("System.NotSupportedException", m, "System.NotSupportedException", "NotSpecified", Value::Null)?;
                        continue;
                    }
                    cx.err("System.InvalidOperationException", format!("Unable to write content because it is a directory: '{}'.", l.path), "WriteContainerContentException", "InvalidOperation", Value::Null)?;
                    continue;
                }
                match self.open_file(&path) {
                    Ok(mut o) => {
                        if let Out::File { lock, .. } = &mut o {
                            *lock = locked;
                        }
                        self.outs.push(o);
                    }
                    Err(e) => {
                        let mut r = writer_error(&e, &l.path);
                        // Set-Content fails while it clears the old content.
                        if !self.add && &*r.reason == "UnauthorizedAccessException" {
                            (r.id, r.category) = ("System.UnauthorizedAccessException".into(), "NotSpecified".into());
                        }
                        cx.error(r)?
                    }
                }
            }
        }
        Ok(())
    }

    fn open_file(&self, path: &str) -> IoResult<Out> {
        let mut enc = self.enc;
        let mut o = OpenOptions::new();
        o.write(true).create(true).read(self.add).truncate(!self.add);
        let mut f = o.open(path)?;
        let mut fresh = true;
        if self.add {
            let mut head = [0u8; 4];
            let n = fill(&mut f, &mut head)?;
            fresh = n == 0;
            // An existing file keeps its encoding.
            enc = enc.or(detect_bom(&head[..n]).map(|x| x.0));
            f.seek(SeekFrom::End(0))?;
        }
        let enc = enc.unwrap_or(Enc::Utf8);
        let mut w = BufWriter::with_capacity(1 << 16, f);
        if fresh && !self.bytes {
            w.write_all(enc.bom())?;
        }
        Ok(Out::File { w, enc, path: path.to_string(), lock: None })
    }

    fn put(&mut self, cx: &mut Cx, v: &Value) -> R<()> {
        if v.is_null() {
            return Ok(());
        }
        if let Value::Array(_) = v {
            for x in v.to_vec() {
                self.put(cx, &x)?;
            }
            return Ok(());
        }
        if self.bytes {
            let Value::Byte(b) = v.unwrap_base() else {
                return throw("System.Management.Automation.PSInvalidOperationException", "Cannot proceed with byte encoding. When using byte encoding the content must be of type byte.", "InvalidOperation", "InvalidOperation", Value::Null);
            };
            for o in &mut self.outs {
                match o {
                    Out::File { w, path, .. } => w.write_all(&[b]).map_err(|e| Flow::Throw(Rc::new(fs_record(&e, path, "WriteContent", "WriteError", Value::str(&*path)))))?,
                    Out::Store(_, all) => all.push(v.clone()),
                }
            }
            return Ok(());
        }
        let t = cx.sh.to_text(v)?;
        for o in &mut self.outs {
            match o {
                Out::File { w, enc, path, .. } => {
                    let r = if matches!(enc, Enc::Utf8 | Enc::Utf8Bom) { w.write_all(t.as_bytes()) } else { w.write_all(&enc.encode(&t)) };
                    let r = r.and_then(|_| match (self.line, *enc) {
                        (false, _) => Ok(()),
                        (_, Enc::Utf8 | Enc::Utf8Bom) => w.write_all(NEWLINE.as_bytes()),
                        (_, e) => w.write_all(&e.encode(NEWLINE)),
                    });
                    r.map_err(|e| Flow::Throw(Rc::new(ErrorRecord::new("System.IO.IOException", fs_exception(&e, path).1, "WriteContentError", "WriteError", Value::str(&*path)))))?;
                }
                Out::Store(_, all) => all.push(v.clone()),
            }
        }
        Ok(())
    }

    fn close(&mut self, cx: &mut Cx) -> R<()> {
        for o in std::mem::take(&mut self.outs) {
            match o {
                Out::File { mut w, path, lock, .. } => {
                    let r = w.flush();
                    drop(w);
                    if let Some(a) = lock {
                        let _ = std::fs::set_permissions(&path, a);
                    }
                    if let Err(e) = r {
                        cx.error(writer_error(&e, &path))?;
                    }
                }
                Out::Store(l, mut v) => {
                    let prov = l.prov.clone();
                    if self.add {
                        let r = prov.get_content(cx.sh, &l);
                        let mut old = cx.soften(r)?.map(|x| x.to_vec()).unwrap_or_default();
                        old.append(&mut v);
                        v = old;
                    }
                    let r = prov.set_content(cx.sh, &l, v);
                    cx.soften(r)?;
                }
            }
        }
        Ok(())
    }
}

const NEWLINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

impl Cmdlet for WriteContent {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        self.line = !cx.switch("NoNewline");
        self.bytes = cx.switch("AsByteStream");
        self.enc = encoding(cx)?;
        Ok(())
    }
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let (paths, lit) = cx.paths();
        // Paths may come with the pipeline objects, so they can change.
        if self.opened.as_ref() != Some(&paths) {
            self.close(cx)?;
            self.open(cx, &paths, lit)?;
            self.opened = Some(paths);
        }
        let v = cx.args.val("Value");
        self.put(cx, &v)?;
        if cx.switch("PassThru") && !v.is_null() {
            rsh_core::pipeline::emit(cx.sh, v, cx.out)?;
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        self.close(cx)
    }
}

// ---- Clear-Content ------------------------------------------------------------------------------

pub fn clear_content(cx: &mut Cx) -> R<()> {
    let stream = cx.str("Stream");
    let force = cx.switch("Force");
    each(cx, true, |cx, l| {
        if !l.is_fs() {
            if cx.should_process(&format!("Item: {}", l.path), "Clear Content")? {
                l.prov.clone().set_content(cx.sh, &l, vec![])?;
            }
            return Ok(());
        }
        if Path::new(&l.path).is_dir() {
            return cx.err("System.NotSupportedException", format!("Unable to clear content of '{}' because it is a directory. Clear-Content is only supported on files.", l.path), "ClearDirectoryContent", "InvalidOperation", Value::str(&l.path));
        }
        if !cx.should_process(&format!("Item: {}", l.path), "Clear Content")? {
            return Ok(());
        }
        let lock = if force { unlock(&l.path) } else { None };
        let p = match &stream {
            Some(s) => format!("{}:{}", l.path, s.trim_start_matches(':')),
            None => l.path.clone(),
        };
        let r = OpenOptions::new().write(true).truncate(true).open(&p).map(drop);
        if let Some(a) = lock {
            let _ = std::fs::set_permissions(&l.path, a);
        }
        if let Err(e) = r {
            return cx.error(fs_record(&e, &l.path, "ClearContent", "WriteError", Value::str(&l.path)));
        }
        Ok(())
    })
}
