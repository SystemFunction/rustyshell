//! `Protect-CmsMessage`, `Unprotect-CmsMessage` and `Get-CmsMessage`.

use crate::cert::{crypto_error, oid_value, store_certs, Cert, Stored};
use crate::der::{self, Tlv};
use rsh_core::dotnet::{names, statics::{base64, unbase64}};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_value, Ty};
use rsh_core::value::*;
use std::cell::RefCell;
use std::io::{Error, Result as Io};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use windows_sys::Win32::Security::Cryptography::*;

const BEGIN: &str = "-----BEGIN CMS-----";
const END: &str = "-----END CMS-----";
const ENCODING: u32 = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;

// ---- text form -----------------------------------------------------------------

fn find_ci(t: &str, what: &str, from: usize) -> Option<usize> {
    let (b, w) = (t.as_bytes(), what.as_bytes());
    (from..(b.len() + 1).saturating_sub(w.len())).find(|i| b[*i..*i + w.len()].eq_ignore_ascii_case(w))
}
/// Bytes between two markers and the range the whole block takes.
fn unarmor(t: &str, begin: &str, end: &str) -> Option<(Result<Vec<u8>, ()>, std::ops::Range<usize>)> {
    let a = find_ci(t, begin, 0)?;
    let b = find_ci(t, end, a + begin.len())?;
    let text: String = t[a + begin.len()..b].chars().filter(|c| !c.is_whitespace()).collect();
    Some((unbase64(&text).ok_or(()), a..b + end.len()))
}
fn armor(b: &[u8]) -> String {
    let t = base64(b);
    let lines: Vec<&str> = (0..t.len()).step_by(76).map(|i| &t[i..(i + 76).min(t.len())]).collect();
    format!("{BEGIN}\r\n{}\r\n{END}", lines.join("\r\n"))
}

// ---- encryption by the system ------------------------------------------------------

fn encrypt(data: &[u8], to: &[Value]) -> Io<Vec<u8>> {
    let certs: Vec<*const CERT_CONTEXT> = to.iter().filter_map(|v| Cert::of(v).map(|c| c.ptr())).collect();
    // SAFETY: the certificates in `to` outlive both calls; the first one
    // reports the size the second one fills.
    unsafe {
        let mut p: CRYPT_ENCRYPT_MESSAGE_PARA = std::mem::zeroed();
        p.cbSize = size_of::<CRYPT_ENCRYPT_MESSAGE_PARA>() as u32;
        p.dwMsgEncodingType = ENCODING;
        p.ContentEncryptionAlgorithm.pszObjId = c"2.16.840.1.101.3.4.1.42".as_ptr() as _;
        let mut n = 0;
        if CryptEncryptMessage(&p, certs.len() as u32, certs.as_ptr() as _, data.as_ptr(), data.len() as u32, null_mut(), &mut n) == 0 {
            return Err(Error::last_os_error());
        }
        let mut o = vec![0; n as usize];
        if CryptEncryptMessage(&p, certs.len() as u32, certs.as_ptr() as _, data.as_ptr(), data.len() as u32, o.as_mut_ptr(), &mut n) == 0 {
            return Err(Error::last_os_error());
        }
        o.truncate(n as usize);
        Ok(o)
    }
}

/// Decrypts with the given certificates and those of the personal stores.
fn decrypt(msg: &[u8], with: &[Value]) -> Io<Vec<u8>> {
    let mut keys: Vec<Stored> = vec![];
    for c in with.iter().filter_map(Cert::of) {
        keys.push(c.stored()?);
    }
    let mut own = vec![];
    for machine in [false, true] {
        own.extend(store_certs("My", machine).unwrap_or_default().into_iter().map(Cert::new).filter(|c| c.has_key()));
    }
    // SAFETY: the store is closed before the certificates are released.
    unsafe {
        let store = CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, 0, null());
        if store.is_null() {
            return Err(Error::last_os_error());
        }
        for c in keys.iter().map(|k| k.ptr()).chain(own.iter().map(|c| c.ptr())) {
            CertAddCertificateContextToStore(store, c, CERT_STORE_ADD_ALWAYS, null_mut());
        }
        let mut stores = [store];
        let mut p: CRYPT_DECRYPT_MESSAGE_PARA = std::mem::zeroed();
        p.cbSize = size_of::<CRYPT_DECRYPT_MESSAGE_PARA>() as u32;
        p.dwMsgAndCertEncodingType = ENCODING;
        p.cCertStore = 1;
        p.rghCertStore = stores.as_mut_ptr();
        // The plain text is never longer than the message.
        let mut o = vec![0u8; msg.len() + 16];
        let mut n = o.len() as u32;
        let ok = CryptDecryptMessage(&p, msg.as_ptr(), msg.len() as u32, o.as_mut_ptr(), &mut n, null_mut()) != 0;
        let e = Error::last_os_error();
        CertCloseStore(store, 0);
        if !ok {
            return Err(e);
        }
        o.truncate(n as usize);
        Ok(o)
    }
}

// ---- recipients ----------------------------------------------------------------------

/// `CmsMessageRecipient`
struct Recipient {
    id: Value,
    certs: RefCell<Vec<Value>>,
}
impl NativeObj for Recipient {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.CmsMessageRecipient".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Certificates"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Resolve"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Certificates").then(|| Value::array(self.certs.borrow().clone()))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

const DOCUMENT_ENCRYPTION: &str = "1.3.6.1.4.1.311.80.1";
fn good_for_encryption(c: &Cert) -> bool {
    const KEY_ENCIPHERMENT: u32 = 0x20;
    const DATA_ENCIPHERMENT: u32 = 0x10;
    c.usages().is_some_and(|u| u.iter().any(|o| o == DOCUMENT_ENCRYPTION)) && c.key_usage().is_some_and(|k| k & (KEY_ENCIPHERMENT | DATA_ENCIPHERMENT) != 0)
}

/// Certificates a recipient stands for: the object itself, PEM text, a file
/// or folder, a thumbprint or a subject name.
fn resolve(sh: &mut Shell, r: &Value, decrypt: bool) -> R<Vec<Value>> {
    let id = r.as_native::<Recipient>().map_or(r.clone(), |x| x.id.clone());
    if Cert::of(&id).is_some() {
        let v = usable(vec![id.clone()], &id.to_string_lossy(), decrypt)?;
        return if v.is_empty() { not_found(&id.to_string_lossy()) } else { Ok(v) };
    }
    let t = id.to_string_lossy();
    if let Some((Ok(b), _)) = unarmor(&t, "-----BEGIN CERTIFICATE-----", "-----END CERTIFICATE-----") {
        if let Ok(c) = Cert::read(&b, None) {
            let v = usable(vec![Value::native(c)], &t, decrypt)?;
            if !v.is_empty() {
                return Ok(v);
            }
        }
    }
    let mut files = vec![];
    if !t.contains("-----") {
        match sh.expand_path(&t, false, false) {
            Ok(l) => {
                for l in l {
                    if !l.is_fs() {
                        return throw("System.ArgumentException", format!("Cannot load certificate. '{t}' must resolve to a file system path."), "CertificatePathMustBeFileSystemPath", "ObjectNotFound", Value::Null);
                    }
                    let p = std::path::Path::new(&l.path);
                    if p.is_dir() {
                        files.extend(std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file()));
                    } else {
                        files.push(p.to_path_buf());
                    }
                }
            }
            Err(Flow::Throw(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let found = files.iter().filter_map(|f| Cert::read(&std::fs::read(f).ok()?, None).ok()).map(Value::native).collect();
    let v = usable(found, &t, decrypt)?;
    if !v.is_empty() {
        return Ok(v);
    }
    let all: Vec<Cert> = [false, true].iter().flat_map(|m| store_certs("My", *m).unwrap_or_default()).map(Cert::new).collect();
    let (by_print, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|c| c.thumbprint().eq_ignore_ascii_case(t.trim()));
    let hits = if by_print.is_empty() {
        let w = Wildcard::new(&t, true);
        rest.into_iter().filter(|c| w.is_match(&c.subject()) || w.is_match(&c.simple_name())).collect()
    } else {
        by_print
    };
    let v = usable(hits.into_iter().map(Value::native).collect(), &t, decrypt)?;
    if v.is_empty() && !(decrypt && Wildcard::has_wildcards(&t)) {
        return not_found(&t);
    }
    Ok(v)
}
fn not_found<T>(t: &str) -> R<T> {
    throw(
        "System.ArgumentException",
        format!("Cannot load encryption certificate. The certificate setting '{t}' does not represent a valid base-64 encoded certificate, nor does it represent a valid certificate by file, directory, thumbprint, or subject name."),
        "NoCertificateFound",
        "ObjectNotFound",
        Value::str(t),
    )
}
fn usable(l: Vec<Value>, id: &str, decrypt: bool) -> R<Vec<Value>> {
    let (mut o, mut seen) = (vec![], vec![]);
    for v in l {
        let Some(c) = Cert::of(&v) else { continue };
        let print = c.thumbprint();
        if !good_for_encryption(&c) {
            if Wildcard::has_wildcards(id) {
                continue;
            }
            return throw(
                "System.ArgumentException",
                format!("Certificate '{print}' cannot be used for encryption. Encryption certificates must contain the Data Encipherment or Key Encipherment key usage, and include the Document Encryption Enhanced Key Usage ({DOCUMENT_ENCRYPTION})."),
                "CertificateCannotBeUsedForEncryption",
                "InvalidData",
                v.clone(),
            );
        }
        if decrypt && !c.has_key() || seen.contains(&print) {
            continue;
        }
        if !decrypt && !o.is_empty() {
            return throw("System.ArgumentException", format!("Cannot load certificate. The identifier '{id}' matches multiple certificates. To encrypt to multiple recipients, provide multiple specific values to the 'To' parameter, rather than a wildcard that matches multiple certificates."), "IdentifierMustReferenceSingleCertificate", "LimitsExceeded", Value::Null);
        }
        seen.push(print);
        o.push(v);
    }
    Ok(o)
}

fn recipients(cx: &mut Cx, decrypt: bool) -> R<Vec<Value>> {
    let mut o = vec![];
    for r in cx.args.vec("To") {
        o.extend(resolve(cx.sh, &r, decrypt)?);
    }
    Ok(o)
}

pub fn construct(_: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    match (ty, a) {
        ("System.Management.Automation.CmsMessageRecipient", [x]) => Some(Ok(Value::native(Recipient { id: x.clone(), certs: RefCell::default() }))),
        ("System.Security.Cryptography.Pkcs.EnvelopedCms", []) => Some(Ok(Value::native(Enveloped { raw: RefCell::default(), plain: RefCell::default() }))),
        _ => None,
    }
}

// ---- the message object -----------------------------------------------------------------

/// `EnvelopedCms`
#[derive(Default)]
struct Enveloped {
    raw: RefCell<Vec<u8>>,
    plain: RefCell<Option<Vec<u8>>>,
}
struct Parts {
    version: i64,
    /// Issuer, serial (or key identifier), algorithm, encrypted key, version.
    to: Vec<(Result<(String, String), String>, String, Vec<u8>, i64)>,
    kind: String,
    algorithm: String,
    content: Vec<u8>,
}

fn parse(raw: &[u8]) -> Option<Parts> {
    let (outer, _) = der::read(raw)?;
    let l = outer.items();
    if l.first()?.oid() != "1.2.840.113549.1.7.3" {
        return None;
    }
    let (data, _) = der::read(l.get(1)?.body)?;
    let l = data.items();
    let version = l.first()?.int();
    let set = l.iter().find(|t| t.tag == 0x31)?;
    let info = l.iter().rev().find(|t| t.tag == 0x30)?.items();
    let algorithm = |t: &Tlv| t.items().first().map(|o| o.oid()).unwrap_or_default();
    let mut to = vec![];
    for r in set.items().iter().filter(|r| r.tag == 0x30) {
        let f = r.items();
        let id = f.get(1)?;
        let who = if id.tag == 0x30 {
            let i = id.items();
            Ok((Cert::name_text(i.first()?.whole), crate::auth::hex(i.get(1)?.body.strip_prefix(&[0]).unwrap_or(i[1].body)).to_uppercase()))
        } else {
            Err(crate::auth::hex(der::read(id.body).map_or(id.body, |t| if t.0.whole.len() == id.body.len() { t.0.body } else { id.body })).to_uppercase())
        };
        to.push((who, algorithm(f.get(2)?), f.get(3)?.body.to_vec(), f.first()?.int()));
    }
    let content = match info.get(2) {
        Some(t) if t.tag & 0x20 != 0 => t.items().iter().flat_map(|x| x.body.to_vec()).collect(),
        Some(t) => t.body.to_vec(),
        None => vec![],
    };
    Some(Parts { version, to, kind: info.first()?.oid(), algorithm: algorithm(info.get(1)?), content })
}

fn algorithm(oid: &str) -> Value {
    obj("System.Security.Cryptography.Pkcs.AlgorithmIdentifier", [("Oid", oid_value(oid)), ("KeyLength", Value::Int(0)), ("Parameters", Value::bytes(&[]))])
}
fn identifier(r: &Result<(String, String), String>) -> Value {
    match r {
        Ok((i, s)) => obj("System.Security.Cryptography.Xml.X509IssuerSerial", [("IssuerName", Value::str(i)), ("SerialNumber", Value::str(s))]),
        Err(k) => Value::str(k),
    }
}

impl Enveloped {
    fn parts(&self) -> Parts {
        parse(&self.raw.borrow()).unwrap_or(Parts { version: 2, to: vec![], kind: "1.2.840.113549.1.7.1".into(), algorithm: "2.16.840.1.101.3.4.1.42".into(), content: vec![] })
    }
}
impl NativeObj for Enveloped {
    fn type_name(&self) -> Rc<str> {
        "System.Security.Cryptography.Pkcs.EnvelopedCms".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Version", "ContentInfo", "ContentEncryptionAlgorithm", "Certificates", "UnprotectedAttributes", "RecipientInfos"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Decode", "Decrypt", "Encode", "Encrypt"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = self.parts();
        Some(match n.to_ascii_lowercase().as_str() {
            "version" => Value::Int(p.version as i32),
            "contentinfo" => {
                let b = self.plain.borrow().clone().unwrap_or(p.content);
                obj("System.Security.Cryptography.Pkcs.ContentInfo", [("ContentType", oid_value(&p.kind)), ("Content", Value::bytes(&b))])
            }
            "contentencryptionalgorithm" => algorithm(&p.algorithm),
            "certificates" | "unprotectedattributes" => Value::array(vec![]),
            "recipientinfos" => Value::array(
                p.to.iter()
                    .map(|(who, alg, key, v)| {
                        let kind = enum_value("System.Security.Cryptography.Pkcs.SubjectIdentifierType", if who.is_ok() { "IssuerAndSerialNumber" } else { "SubjectKeyIdentifier" });
                        obj(
                            "System.Security.Cryptography.Pkcs.KeyTransRecipientInfo",
                            [
                                ("Version", Value::Int(*v as i32)),
                                ("RecipientIdentifier", obj("System.Security.Cryptography.Pkcs.SubjectIdentifier", [("Type", kind), ("Value", identifier(who))])),
                                ("KeyEncryptionAlgorithm", algorithm(alg)),
                                ("EncryptedKey", Value::bytes(key)),
                                ("Type", enum_value("System.Security.Cryptography.Pkcs.RecipientInfoType", "KeyTransport")),
                            ],
                        )
                    })
                    .collect(),
            ),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("decode", [b]) => rsh_core::dotnet::bytes(sh, b).and_then(|b| {
                if parse(&b).is_none() {
                    return net_err("System.Security.Cryptography.CryptographicException", "ASN1 corrupted data.");
                }
                *self.raw.borrow_mut() = b;
                *self.plain.borrow_mut() = None;
                Ok(Value::Empty)
            }),
            ("encode", []) => Ok(Value::bytes(&self.raw.borrow())),
            ("decrypt", []) => self.open(&[]).map(|_| Value::Empty),
            ("decrypt", [c]) => self.open(&c.to_vec()).map(|_| Value::Empty),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
impl Enveloped {
    fn open(&self, with: &[Value]) -> R<Vec<u8>> {
        const NO_KEY: i32 = 0x8009_200Cu32 as i32;
        const NOT_FOUND: i32 = 0x8009_200Eu32 as i32;
        match decrypt(&self.raw.borrow(), with) {
            Ok(b) => {
                *self.plain.borrow_mut() = Some(b.clone());
                Ok(b)
            }
            Err(e) if matches!(e.raw_os_error(), Some(NO_KEY | NOT_FOUND)) => net_err("System.Security.Cryptography.CryptographicException", "The enveloped-data message does not contain the specified recipient."),
            Err(e) => Err(crypto_error(&e)),
        }
    }
}

// ---- the commands ----------------------------------------------------------------------------

/// File named by `-Path` or `-LiteralPath`.
fn source(cx: &mut Cx) -> R<Option<String>> {
    let (p, literal) = match (cx.str("Path"), cx.str("LiteralPath")) {
        (Some(p), _) => (p, false),
        (_, Some(p)) => (p, true),
        _ => return Ok(None),
    };
    let l = cx.sh.expand_path(&p, literal, true)?;
    match &l[..] {
        [l] if l.is_fs() => Ok(Some(l.path.clone())),
        _ => throw("System.ArgumentException", format!("The path '{p}' must refer to a single file system path."), "FilePathMustBeFileSystemPath", "ObjectNotFound", Value::Null),
    }
}
fn read_text(p: &str) -> R<String> {
    let b = rsh_core::error::io(std::fs::read(p), p)?;
    let b = b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b);
    Ok(if let Some(u) = b.strip_prefix(b"\xff\xfe") { String::from_utf16_lossy(&u.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()) } else { String::from_utf8_lossy(b).into_owned() })
}

#[derive(Default)]
struct Protect(Vec<Value>);
impl Cmdlet for Protect {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("Content") {
            self.0.push(cx.args.val("Content"));
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let data = match source(cx)? {
            Some(p) => rsh_core::error::io(std::fs::read(&p), &p)?,
            None => {
                let l = cx.sh.call_command("Out-String", &[("Stream", Value::Bool(true))], Some(std::mem::take(&mut self.0)))?;
                l.iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join("\r\n").trim_start_matches("\r\n").to_string().into_bytes()
            }
        };
        let to = recipients(cx, false)?;
        let o = if data.is_empty() { String::new() } else { armor(&encrypt(&data, &to).map_err(|e| crypto_error(&e))?) };
        match cx.str("OutFile") {
            Some(f) => {
                let f = cx.sh.resolve_fs_path(&f);
                rsh_core::error::io(std::fs::write(&f, o), &f)
            }
            None => cx.write(Value::string(o)),
        }
    }
}

/// Collects piped lines, then hands the whole text on.
struct Reader(Vec<String>, fn(&mut Cx, String) -> R<()>);
impl Cmdlet for Reader {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(r) = cx.args.get("EventLogRecord").cloned() {
            let t = cx.sh.get_member(&r, "Message")?.to_string_lossy();
            let plain = open(cx, &t)?;
            if cx.switch("IncludeContext") {
                if let Value::Native(n) = &r {
                    n.set_extra("Message", Member::Note(Value::string(plain)));
                } else {
                    cx.sh.set_member(&r, "Message", Value::string(plain))?;
                }
                return cx.write(r);
            }
            return cx.write(Value::string(plain));
        }
        if cx.args.has("Content") {
            self.0.push(cx.str("Content").unwrap_or_default().to_string());
        }
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("EventLogRecord") {
            return Ok(());
        }
        let t = match source(cx)? {
            Some(p) => read_text(&p)?,
            None => self.0.join("\r\n"),
        };
        self.1(cx, t)
    }
}

fn message(t: &str) -> R<Option<(Enveloped, std::ops::Range<usize>)>> {
    let Some((b, r)) = unarmor(t, BEGIN, END) else { return Ok(None) };
    let Ok(b) = b else {
        return net_err("System.FormatException", "The input is not a valid Base-64 string as it contains a non-base 64 character, more than two padding characters, or an illegal character among the padding characters.");
    };
    if parse(&b).is_none() {
        return net_err("System.Security.Cryptography.CryptographicException", "ASN1 corrupted data.");
    }
    Ok(Some((Enveloped { raw: RefCell::new(b), plain: RefCell::default() }, r)))
}

fn show(cx: &mut Cx, t: String) -> R<()> {
    let Some((m, _)) = message(&t)? else {
        return throw("System.ArgumentException", "Cannot unprotect message. The input contained no encrypted content.", "InputContainedNoEncryptedContent", "ObjectNotFound", Value::Null);
    };
    let to = m.parts().to.iter().map(|r| identifier(&r.0)).collect();
    let v = Value::native(m);
    if let Value::Native(n) = &v {
        n.set_extra("Recipients", Member::Note(Value::list(ArrKind::List, Ty::Object, to)));
        n.set_extra("Content", Member::Note(Value::string(t)));
    }
    cx.write(v)
}

fn open(cx: &mut Cx, t: &str) -> R<String> {
    let context = cx.switch("IncludeContext");
    let m = message(t)?;
    if m.is_none() && !context {
        return throw(
            "System.ArgumentException",
            "Cannot unprotect message. The input contained no encrypted content. Specify the '-IncludeContext' parameter if you wish to output the original content when no encrypted content is detected.",
            "InputContainedNoEncryptedContentIncludeContext",
            "ObjectNotFound",
            Value::Null,
        );
    }
    let with = recipients(cx, true)?;
    let Some((m, r)) = m else { return Ok(t.to_string()) };
    let plain = String::from_utf8_lossy(&m.open(&with)?).into_owned();
    Ok(if context { format!("{}{plain}{}", &t[..r.start], &t[r.end..]) } else { plain })
}

pub fn register(sh: &mut Shell) {
    crate::add(
        sh,
        &[
            ("protect-cmsmessage", CmdletEntry::New(|| Box::new(Protect::default()))),
            ("get-cmsmessage", CmdletEntry::New(|| Box::new(Reader(vec![], show)))),
            ("unprotect-cmsmessage", CmdletEntry::New(|| Box::new(Reader(vec![], |cx, t| open(cx, &t).and_then(|p| cx.write(Value::string(p))))))),
        ],
    );
}
