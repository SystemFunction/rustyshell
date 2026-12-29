//! Get-FileHash and the hash classes of `System.Security.Cryptography`.

use crate::{add, files};
use rsh_core::as_any;
use rsh_core::dotnet::{bytes, names, Stream};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Alg {
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Alg {
    pub fn parse(s: &str) -> Option<Alg> {
        Some(match s.to_ascii_uppercase().replace('-', "").as_str() {
            "MD5" => Alg::Md5,
            "SHA1" | "SHA" => Alg::Sha1,
            "SHA256" => Alg::Sha256,
            "SHA384" => Alg::Sha384,
            "SHA512" => Alg::Sha512,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        ["MD5", "SHA1", "SHA256", "SHA384", "SHA512"][self as usize]
    }
    fn size(self) -> usize {
        [16, 20, 32, 48, 64][self as usize]
    }
    /// Block size, which is also the size of generated keys.
    fn block(self) -> usize {
        if matches!(self, Alg::Sha384 | Alg::Sha512) { 128 } else { 64 }
    }
}

/// A running hash, computed by the operating system.
pub struct Hasher {
    alg: Alg,
    #[cfg(windows)]
    h: windows_sys::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE,
}

#[cfg(windows)]
mod os {
    use super::*;
    use windows_sys::Win32::Security::Cryptography::*;

    impl Hasher {
        pub fn new(alg: Alg, key: Option<&[u8]>) -> Hasher {
            let i = alg as usize;
            let provider = if key.is_some() {
                [BCRYPT_HMAC_MD5_ALG_HANDLE, BCRYPT_HMAC_SHA1_ALG_HANDLE, BCRYPT_HMAC_SHA256_ALG_HANDLE, BCRYPT_HMAC_SHA384_ALG_HANDLE, BCRYPT_HMAC_SHA512_ALG_HANDLE][i]
            } else {
                [BCRYPT_MD5_ALG_HANDLE, BCRYPT_SHA1_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCRYPT_SHA384_ALG_HANDLE, BCRYPT_SHA512_ALG_HANDLE][i]
            };
            let mut h = std::ptr::null_mut();
            let (k, n) = key.map_or((std::ptr::null(), 0), |k| (k.as_ptr(), k.len() as u32));
            let r = unsafe { BCryptCreateHash(provider, &mut h, std::ptr::null_mut(), 0, k, n, 0) };
            assert!(r >= 0, "the hash provider is not available");
            Hasher { alg, h }
        }
        pub fn update(&mut self, b: &[u8]) {
            for c in b.chunks(1 << 30) {
                unsafe { BCryptHashData(self.h, c.as_ptr(), c.len() as u32, 0) };
            }
        }
        pub fn finish(self) -> Vec<u8> {
            let mut o = vec![0u8; self.alg.size()];
            unsafe { BCryptFinishHash(self.h, o.as_mut_ptr(), o.len() as u32, 0) };
            o
        }
    }
    impl Drop for Hasher {
        fn drop(&mut self) {
            unsafe { BCryptDestroyHash(self.h) };
        }
    }
}

#[cfg(not(windows))]
impl Hasher {
    pub fn new(_: Alg, _: Option<&[u8]>) -> Hasher {
        unimplemented!("hashes use the cryptography of Windows")
    }
    pub fn update(&mut self, _: &[u8]) {}
    pub fn finish(self) -> Vec<u8> {
        vec![]
    }
}

pub fn digest(alg: Alg, key: Option<&[u8]>, data: &[u8]) -> Vec<u8> {
    let mut h = Hasher::new(alg, key);
    h.update(data);
    h.finish()
}

fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789ABCDEF";
    b.iter().flat_map(|x| [D[(x >> 4) as usize] as char, D[(x & 15) as usize] as char]).collect()
}

/// An object of a hash class.
struct HashObj {
    alg: Alg,
    ty: Rc<str>,
    key: Option<RefCell<Vec<u8>>>,
    run: RefCell<Option<Hasher>>,
    last: RefCell<Option<Vec<u8>>>,
    gone: Cell<bool>,
}

impl HashObj {
    fn value(alg: Alg, ty: String, key: Option<Vec<u8>>) -> Value {
        Value::native(HashObj { alg, ty: ty.into(), key: key.map(RefCell::new), run: RefCell::new(None), last: RefCell::new(None), gone: Cell::new(false) })
    }
    fn start(&self) -> Hasher {
        match &self.key {
            Some(k) => Hasher::new(self.alg, Some(&k.borrow())),
            None => Hasher::new(self.alg, None),
        }
    }
}

/// Bytes of an array or everything left in a stream.
fn data(sh: &mut Shell, v: &Value) -> R<Vec<u8>> {
    if let Some(s) = v.as_native::<Stream>() {
        return rsh_core::error::io(s.read_all(), "");
    }
    if v.is_null() {
        return net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'buffer')");
    }
    bytes(sh, v)
}

fn part(sh: &mut Shell, a: &[Value], at: usize) -> R<Vec<u8>> {
    let b = data(sh, &a[at])?;
    let (o, n) = (a[at + 1].as_i64().unwrap_or(-1), a[at + 2].as_i64().unwrap_or(-1));
    if o < 0 || n < 0 || (o + n) as usize > b.len() {
        return net_err("System.ArgumentException", "Offset and length were out of bounds for the array or count is greater than the number of elements from index to the end of the source collection.");
    }
    Ok(b[o as usize..(o + n) as usize].to_vec())
}

impl NativeObj for HashObj {
    fn type_name(&self) -> Rc<str> {
        self.ty.clone()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = vec![self.ty.clone()];
        if let Some((b, _)) = self.ty.split_once('+') {
            v.push(b.into());
        }
        if self.key.is_some() {
            v.push("System.Security.Cryptography.HMAC".into());
            v.push("System.Security.Cryptography.KeyedHashAlgorithm".into());
        }
        v.push("System.Security.Cryptography.HashAlgorithm".into());
        v.push("System.Object".into());
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v = names(&["HashSize", "Hash", "InputBlockSize", "OutputBlockSize", "CanTransformMultipleBlocks", "CanReuseTransform"]);
        if self.key.is_some() {
            v.splice(0..0, names(&["HashName", "Key"]));
        }
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Clear", "ComputeHash", "Dispose", "Initialize", "TransformBlock", "TransformFinalBlock"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "hashsize" => Value::Int(self.alg.size() as i32 * 8),
            "hash" => self.last.borrow().as_ref().map_or(Value::Null, |h| Value::bytes(h)),
            "inputblocksize" | "outputblocksize" => Value::Int(1),
            "cantransformmultipleblocks" | "canreusetransform" => Value::Bool(true),
            "key" => Value::bytes(&self.key.as_ref()?.borrow()),
            "hashname" if self.key.is_some() => Value::str(self.alg.name()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let k = self.key.as_ref().filter(|_| n.eq_ignore_ascii_case("Key"))?;
        *k.borrow_mut() = v.to_vec().iter().map(|b| b.as_i64().unwrap_or(0) as u8).collect();
        Some(Ok(()))
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let n = n.to_ascii_lowercase();
        if self.gone.get() && matches!(n.as_str(), "computehash" | "transformblock" | "transformfinalblock") {
            return Some(net_err("System.ObjectDisposedException", format!("Cannot access a disposed object.\r\nObject name: '{}'.", self.ty)));
        }
        let mut go = || -> R<Value> {
            Ok(match (n.as_str(), a.len()) {
                ("computehash", 1 | 3) => {
                    let b = if a.len() == 1 { data(sh, &a[0])? } else { part(sh, a, 0)? };
                    let mut h = self.start();
                    h.update(&b);
                    let r = h.finish();
                    let v = Value::bytes(&r);
                    *self.last.borrow_mut() = Some(r);
                    v
                }
                ("transformblock", 5) | ("transformfinalblock", 3) => {
                    let b = part(sh, a, 0)?;
                    let mut run = self.run.borrow_mut();
                    run.get_or_insert_with(|| self.start()).update(&b);
                    if a.len() == 5 {
                        return Ok(Value::Int(b.len() as i32));
                    }
                    *self.last.borrow_mut() = run.take().map(|h| h.finish());
                    Value::bytes(&b)
                }
                ("initialize", 0) => {
                    self.run.borrow_mut().take();
                    Value::Empty
                }
                ("dispose" | "clear", 0) => {
                    self.gone.set(true);
                    Value::Empty
                }
                _ => return rsh_core::members::no_overload(&n, a.len()),
            })
        };
        if !matches!(n.as_str(), "computehash" | "transformblock" | "transformfinalblock" | "initialize" | "dispose" | "clear") {
            return None;
        }
        Some(go())
    }
    as_any!();
}

/// `IncrementalHash`
struct Running {
    alg: Alg,
    key: Option<Vec<u8>>,
    data: RefCell<Vec<u8>>,
}
impl NativeObj for Running {
    fn type_name(&self) -> Rc<str> {
        "System.Security.Cryptography.IncrementalHash".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["HashLengthInBytes", "AlgorithmName"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AppendData", "Dispose", "GetCurrentHash", "GetHashAndReset"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "hashlengthinbytes" => Value::Int(self.alg.size() as i32),
            "algorithmname" => Value::string(format!("{}{}", if self.key.is_some() { "HMAC" } else { "" }, self.alg.name())),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(Ok(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("appenddata", 1 | 3) => {
                let b = match if a.len() == 1 { data(sh, &a[0]) } else { part(sh, a, 0) } {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                self.data.borrow_mut().extend(b);
                Value::Empty
            }
            ("gethashandreset" | "getcurrenthash", 0) => {
                let r = digest(self.alg, self.key.as_deref(), &self.data.borrow());
                if n.eq_ignore_ascii_case("GetHashAndReset") {
                    self.data.borrow_mut().clear();
                }
                Value::bytes(&r)
            }
            ("dispose", 0) => Value::Empty,
            _ => return None,
        }))
    }
    as_any!();
}

fn fresh_key(alg: Alg) -> Vec<u8> {
    let mut k = vec![0u8; alg.block()];
    rsh_core::dotnet::random_bytes(&mut k);
    k
}

const NS: &str = "System.Security.Cryptography.";

/// Class name to algorithm; true for the keyed classes.
fn class(ty: &str) -> Option<(Alg, bool)> {
    let n = ty.strip_prefix(NS)?;
    let n = n.trim_end_matches("CryptoServiceProvider").trim_end_matches("Managed").trim_end_matches("Cng");
    match n.strip_prefix("HMAC") {
        Some(a) => Alg::parse(a).map(|a| (a, true)),
        None => Alg::parse(n).map(|a| (a, false)),
    }
}

fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    if !ty.starts_with(NS) {
        return None;
    }
    let l = m.to_ascii_lowercase();
    let short = &ty[NS.len()..];
    if short == "HashAlgorithmName" && a.is_none() {
        return Alg::parse(m).map(|x| {
            let o = obj("System.Security.Cryptography.HashAlgorithmName", [("Name", Value::str(x.name()))]);
            if let Value::Obj(p) = &o {
                p.members.borrow_mut().set("ToString".into(), Member::Note(Value::str(x.name())));
            }
            Ok(o)
        });
    }
    if matches!(short, "HashAlgorithm" | "HMAC") && l == "create" {
        let n = a?.first().map(|v| v.to_str()).unwrap_or_else(|| "SHA1".into());
        let keyed = short == "HMAC" || n.to_ascii_uppercase().starts_with("HMAC");
        let Some(x) = Alg::parse(n.trim_start_matches("System.Security.Cryptography.").trim_start_matches("HMAC")) else { return Some(Ok(Value::Null)) };
        return Some(Ok(create(x, keyed)));
    }
    if short == "IncrementalHash" {
        let a = a?;
        let alg = Alg::parse(&a.first()?.to_str());
        let Some(alg) = alg else { return Some(net_err("System.Security.Cryptography.CryptographicException", format!("'{}' is not a known hash algorithm.", a[0].to_str()))) };
        let key = match (l.as_str(), a.len()) {
            ("createhash", 1) => None,
            ("createhmac", 2) => match bytes(sh, &a[1]) {
                Ok(k) => Some(k),
                Err(e) => return Some(Err(e)),
            },
            _ => return None,
        };
        return Some(Ok(Value::native(Running { alg, key, data: RefCell::default() })));
    }
    let (alg, keyed) = class(ty)?;
    let Some(a) = a else {
        return match l.as_str() {
            "hashsizeinbits" => Some(Ok(Value::Int(alg.size() as i32 * 8))),
            "hashsizeinbytes" => Some(Ok(Value::Int(alg.size() as i32))),
            _ => None,
        };
    };
    Some(match (l.as_str(), a.len()) {
        ("create", 0 | 1) => Ok(create(alg, keyed)),
        ("hashdata", 1) if !keyed => data(sh, &a[0]).map(|b| Value::bytes(&digest(alg, None, &b))),
        ("hashdata", 2) if keyed => bytes(sh, &a[0]).and_then(|k| data(sh, &a[1]).map(|b| Value::bytes(&digest(alg, Some(&k), &b)))),
        _ => return None,
    })
}

fn create(alg: Alg, keyed: bool) -> Value {
    if keyed { HashObj::value(alg, format!("{NS}HMAC{}", alg.name()), Some(fresh_key(alg))) } else { HashObj::value(alg, format!("{NS}{}+Implementation", alg.name()), None) }
}

fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let (alg, keyed) = class(ty)?;
    if !keyed {
        // The plain classes are abstract.
        return ty.ends_with(alg.name()).then(|| net_err("System.Management.Automation.MethodException", format!("Cannot find an appropriate constructor to initialize type \"{ty}\"."))).or_else(|| Some(Ok(HashObj::value(alg, ty.into(), None))));
    }
    let key = match a {
        [] => Ok(fresh_key(alg)),
        [k, ..] => bytes(sh, k),
    };
    Some(key.map(|k| HashObj::value(alg, ty.into(), Some(k))))
}

fn info(alg: Alg, hash: &[u8], path: Option<&str>) -> Value {
    obj("Microsoft.PowerShell.Commands.FileHashInfo", [("Algorithm", Value::str(alg.name())), ("Hash", Value::string(hex(hash))), ("Path", path.map_or(Value::Null, Value::str))])
}

fn file_hash(cx: &mut Cx) -> R<()> {
    let alg = cx.str("Algorithm").and_then(|a| Alg::parse(&a)).unwrap_or(Alg::Sha256);
    if cx.args.has("InputStream") {
        let s = cx.args.val("InputStream");
        let b = data(cx.sh, &s)?;
        return cx.write(info(alg, &digest(alg, None, &b), None));
    }
    let (paths, literal) = cx.paths();
    for p in paths {
        let full = cx.sh.resolve_fs_path(&p);
        let list_all = literal || !rsh_core::text::Wildcard::has_wildcards(&p);
        let list = if literal || !rsh_core::text::Wildcard::has_wildcards(&p) {
            vec![full.clone()]
        } else {
            cx.sh.expand_files(&[p.clone()], false).unwrap_or_default()
        };
        for f in list {
            let path = std::path::Path::new(&f);
            if !path.exists() {
                cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), "FileNotFound", "ObjectNotFound", Value::string(f.clone()))?;
                continue;
            }
            if path.is_dir() {
                // Folders that a pattern matches are passed over.
                if list_all {
                    cx.err("System.UnauthorizedAccessException", format!("Access to the path '{f}' is denied."), "UnauthorizedAccessError", "InvalidData", Value::string(f.clone()))?;
                }
                continue;
            }
            let run = || -> std::io::Result<Vec<u8>> {
                let mut r = std::fs::File::open(&f)?;
                let mut h = Hasher::new(alg, None);
                let mut b = vec![0u8; 1 << 18];
                loop {
                    match r.read(&mut b)? {
                        0 => return Ok(h.finish()),
                        n => h.update(&b[..n]),
                    }
                }
            };
            match run() {
                Ok(h) => cx.write(info(alg, &h, Some(&f)))?,
                Err(e) => cx.err("System.IO.FileLoadException", format!("The file '{f}' cannot be read: {e}"), "FileReadError", "ReadError", Value::string(f.clone()))?,
            }
        }
    }
    Ok(())
}

pub fn register(sh: &mut Shell) {
    add(sh, &[("get-filehash", CmdletEntry::Proc(file_hash))]);
    sh.ext.statics.push(Rc::new(statics));
    sh.ext.constructors.push(Rc::new(construct));
}

// ---- Format-Hex ------------------------------------------------------------------

pub mod dump {
    use super::*;
    use rsh_core::format::{col, rcol, register_views, Get, ViewDef, ViewKind};
    use rsh_core::error::throw;
    use rsh_core::pipeline::Cmdlet;

    fn wide(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
    }
    /// Printable characters; the others get a replacement sign.
    fn ascii(b: &[u8]) -> String {
        b.iter()
            .map(|c| match c {
                0 => ' ',
                0x20..=0x7e | 0xa0..=0xff => *c as char,
                _ => '\u{fffd}',
            })
            .collect()
    }

    fn row(offset: u64, b: &[u8], label: &Rc<str>, path: Option<&Rc<str>>) -> Value {
        let v = obj(
            "Microsoft.PowerShell.Commands.ByteCollection",
            [
                ("Offset64", Value::ULong(offset)),
                ("Offset", Value::UInt(offset as u32)),
                ("Bytes", Value::bytes(b)),
                ("Path", path.map_or(Value::Null, |p| Value::Str(p.clone()))),
                ("HexOffset", Value::string(format!("{offset:016X}"))),
                ("HexBytes", Value::string(wide(b))),
                ("Ascii", Value::string(ascii(b))),
                ("Label", Value::Str(label.clone())),
            ],
        );
        if let Value::Obj(o) = &v {
            o.members.borrow_mut().set("ToString".into(), Member::Note(Value::string(format!("{offset:016X}   {:<49}{:<16}", wide(b), ascii(b)))));
        }
        v
    }

    fn rows(cx: &mut Cx, b: &[u8], at: u64, label: Rc<str>, path: Option<Rc<str>>) -> R<()> {
        for (i, c) in b.chunks(16).enumerate() {
            cx.write(row(at + i as u64 * 16, c, &label, path.as_ref()))?;
        }
        Ok(())
    }

    fn tag(ty: &str) -> Rc<str> {
        let n = rsh_core::dotnet::random_u64() as u32 >> 1;
        format!("{} ({ty}) <{n:08X}>", ty.rsplit('.').next().unwrap_or(ty)).into()
    }

    #[derive(Default)]
    struct Hex {
        buf: Vec<u8>,
        ty: String,
        /// The buffer came from an array and stands alone.
        whole: bool,
    }

    /// Memory of a simple value.
    fn raw(v: &Value) -> Option<(&'static str, Vec<u8>)> {
        Some(match v {
            Value::Byte(n) => ("System.Byte", vec![*n]),
            Value::SByte(n) => ("System.SByte", vec![*n as u8]),
            Value::Bool(b) => ("System.Boolean", (*b as i32).to_le_bytes().to_vec()),
            Value::Char(c) => ("System.Char", vec![*c as u32 as u8]),
            Value::Short(n) => ("System.Int16", n.to_le_bytes().to_vec()),
            Value::UShort(n) => ("System.UInt16", n.to_le_bytes().to_vec()),
            Value::Int(n) => ("System.Int32", n.to_le_bytes().to_vec()),
            Value::UInt(n) => ("System.UInt32", n.to_le_bytes().to_vec()),
            Value::Long(n) => ("System.Int64", n.to_le_bytes().to_vec()),
            Value::ULong(n) => ("System.UInt64", n.to_le_bytes().to_vec()),
            Value::Single(n) => ("System.Single", n.to_le_bytes().to_vec()),
            Value::Double(n) => ("System.Double", n.to_le_bytes().to_vec()),
            Value::Enum(_, n) => ("System.Int32", (*n as i32).to_le_bytes().to_vec()),
            _ => return None,
        })
    }

    impl Hex {
        fn window(cx: &Cx) -> (u64, u64) {
            let n = |k: &str, d: u64| cx.int(k).map_or(d, |v| v.max(0) as u64);
            (n("Offset", 0), n("Count", u64::MAX))
        }
        fn show(cx: &mut Cx, b: &[u8], ty: &str) -> R<()> {
            let (o, c) = Self::window(cx);
            let o = (o as usize).min(b.len());
            let n = c.min((b.len() - o) as u64) as usize;
            rows(cx, &b[o..o + n], 0, tag(ty), None)
        }
        fn flush(&mut self, cx: &mut Cx) -> R<()> {
            let b = std::mem::take(&mut self.buf);
            self.whole = false;
            if b.is_empty() { Ok(()) } else { Self::show(cx, &b, &self.ty) }
        }
        fn file(cx: &mut Cx, f: &str) -> R<()> {
            use std::io::{Seek, SeekFrom};
            let (at, count) = Self::window(cx);
            let path: Rc<str> = f.into();
            let open = std::fs::File::open(f).and_then(|mut h| h.seek(SeekFrom::Start(at)).map(|_| h));
            let mut h = match open {
                Ok(h) => h.take(count),
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        return throw("System.UnauthorizedAccessException", format!("Access to the path '{f}' is denied."), "System.UnauthorizedAccessException", "NotSpecified", Value::Null);
                    }
                    let (ty, m) = if e.kind() == std::io::ErrorKind::NotFound {
                        ("System.IO.FileNotFoundException", format!("Could not find file '{f}'."))
                    } else {
                        ("System.IO.IOException", crate::os_text(&e))
                    };
                    return cx.err(ty, m, "FormatHexIOError", "WriteError", Value::str(f));
                }
            };
            let mut at = at;
            let mut b = vec![0u8; 1 << 16];
            loop {
                let mut n = 0;
                while n < b.len() {
                    match rsh_core::error::io(h.read(&mut b[n..]), f)? {
                        0 => break,
                        k => n += k,
                    }
                }
                rows(cx, &b[..n], at, path.clone(), Some(path.clone()))?;
                at += n as u64;
                if n < b.len() {
                    return Ok(());
                }
            }
        }
    }

    impl Cmdlet for Hex {
        fn begin(&mut self, cx: &mut Cx) -> R<()> {
            if cx.switch("Raw") {
                cx.sh.warn("Parameter 'Raw' is obsolete. Raw parameter is deprecated.")?;
            }
            Ok(())
        }
        fn process(&mut self, cx: &mut Cx) -> R<()> {
            if cx.args.has("Path") || cx.args.has("LiteralPath") {
                let (paths, literal) = cx.paths();
                for p in paths {
                    let list = if literal { vec![cx.sh.resolve_fs_path(&p)] } else {
                        match cx.sh.expand_files(&[p.clone()], false) {
                            Ok(v) => v,
                            Err(Flow::Throw(_)) => {
                                cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{}' because it does not exist.", cx.sh.resolve_fs_path(&p)), "FileNotFound", "ObjectNotFound", Value::Str(p))?;
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    for f in list {
                        Self::file(cx, &f)?;
                    }
                }
                return Ok(());
            }
            let v = if cx.piped { cx.input.clone() } else { cx.args.val("InputObject") }.unwrap_base();
            if v.is_null() {
                return cx.err("System.Management.Automation.ParameterBindingValidationException", "Cannot bind argument to parameter 'InputObject' because it is null.", "ParameterArgumentValidationErrorNullNotAllowed", "InvalidData", Value::Null);
            }
            if let Some(f) = v.as_native::<rsh_core::dotnet::io::FsItem>() {
                self.flush(cx)?;
                let p = f.path.borrow().to_string_lossy().into_owned();
                return Self::file(cx, &p);
            }
            if let Value::Str(s) = &v {
                self.flush(cx)?;
                let b = files::encoding(cx).map_or_else(|| s.as_bytes().to_vec(), |e| e.encode(s));
                return Self::show(cx, &b, "System.String");
            }
            if let Value::Array(a) = &v {
                let parts: Option<Vec<_>> = a.items.borrow().iter().map(raw).collect();
                if let Some(p) = parts.filter(|_| a.kind == ArrKind::Array && !matches!(a.elem, rsh_core::types::Ty::Object)) {
                    self.flush(cx)?;
                    self.buf = p.into_iter().flat_map(|x| x.1).collect();
                    self.ty = v.type_name().to_string();
                    return self.flush(cx);
                }
            }
            match raw(&v) {
                Some((ty, b)) => {
                    if self.ty != ty {
                        self.flush(cx)?;
                    }
                    self.ty = ty.into();
                    self.buf.extend(b);
                    Ok(())
                }
                None => {
                    self.flush(cx)?;
                    cx.err("System.ArgumentException", format!("Cannot convert input of type '{}' to hexadecimal. To view the hexadecimal formatting of its string representation, pipe it to the Out-String cmdlet before piping it to Format-Hex.", v.type_name()), "FormatHexTypeNotSupported", "InvalidArgument", Value::Type(Rc::new(v.ty())))
                }
            }
        }
        fn end(&mut self, cx: &mut Cx) -> R<()> {
            self.flush(cx)
        }
    }

    static VIEWS: &[ViewDef] = &[ViewDef {
        types: &["Microsoft.PowerShell.Commands.ByteCollection"],
        group: Some(("   Label: ", Get::P("Label"))),
        kind: ViewKind::Table { autosize: false, cols: &[
            rcol("Offset", 16, Get::P("HexOffset")),
            col("Bytes\n00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F", 47, Get::P("HexBytes")),
            col("Ascii", 16, Get::P("Ascii")),
        ] },
    }];

    pub fn register(sh: &mut Shell) {
        add(sh, &[("format-hex", CmdletEntry::New(|| Box::<Hex>::default()))]);
        register_views(VIEWS);
    }
}
