//! Authenticode signatures through WinTrust and CryptUI.

use crate::cert::{wide, Cert};
use crate::sock::os_text;
use rsh_core::dotnet::names;
use rsh_core::error::throw;
use rsh_core::format::{col, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::enum_value;
use rsh_core::value::*;
use schannel::cert_context::CertContext;
use std::path::Path;
use std::rc::Rc;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::Cryptography::Catalog::*;
use windows_sys::Win32::Security::Cryptography::UI::*;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::Security::WinTrust::*;

const NO_SIGNATURE: u32 = 0x800B_0100;
const BAD_DIGEST: u32 = 0x8009_6010;
const DISTRUST: u32 = 0x800B_0111;

pub struct Signature {
    path: String,
    error: u32,
    signer: Option<CertContext>,
    stamper: Option<CertContext>,
    kind: &'static str,
    os: bool,
}
impl Signature {
    fn new(path: &str, error: u32) -> Self {
        Signature { path: path.into(), error, signer: None, stamper: None, kind: "None", os: false }
    }
    fn status(&self) -> &'static str {
        match self.error {
            0 => "Valid",
            0x8009_0008 => "Incompatible",
            NO_SIGNATURE => "NotSigned",
            BAD_DIGEST | 0x8009_200D => "HashMismatch",
            0x800B_0001 => "NotSupportedFileFormat",
            DISTRUST => "NotTrusted",
            _ => "UnknownError",
        }
    }
    pub fn valid(&self) -> bool {
        self.error == 0
    }
    pub fn message(&self) -> String {
        let p = &self.path;
        match self.status() {
            "Valid" => "Signature verified.".into(),
            "Incompatible" => "The signature cannot be verified because it is incompatible with the current system. The hash algorithm is not valid.".into(),
            "NotSigned" => format!("The file {p} is not digitally signed. You cannot run this script on the current system. For more information about running scripts and setting execution policy, see about_Execution_Policies at https://go.microsoft.com/fwlink/?LinkID=135170"),
            "HashMismatch" => format!("The contents of file {p} might have been changed by an unauthorized user or process, because the hash of the file does not match the hash stored in the digital signature. The script cannot run on the specified system. For more information, run Get-Help about_Signing."),
            "NotTrusted" => format!("File {p} is signed but the signer is not trusted on this system."),
            "NotSupportedFileFormat" => match Path::new(p).extension() {
                Some(e) => format!("Cannot sign the file because the system does not support signing operations on .{} files.", e.to_string_lossy()),
                None => "Cannot sign the file because the system does not support signing operations on files that do not have a file name extension.".into(),
            },
            _ => os_text(&std::io::Error::from_raw_os_error(self.error as i32)),
        }
    }
}
impl NativeObj for Signature {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.Signature".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["SignerCertificate", "TimeStamperCertificate", "Status", "StatusMessage", "Path", "SignatureType", "IsOSBinary", "SubjectAlternativeName"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let cert = |c: &Option<CertContext>| c.clone().map_or(Value::Null, Cert::value);
        Some(match n.to_ascii_lowercase().as_str() {
            "signercertificate" => cert(&self.signer),
            "timestampercertificate" => cert(&self.stamper),
            "status" => enum_value("System.Management.Automation.SignatureStatus", self.status()),
            "statusmessage" => Value::string(self.message()),
            "path" => Value::str(&self.path),
            "signaturetype" => enum_value("System.Management.Automation.SignatureType", self.kind),
            "isosbinary" => Value::Bool(self.os),
            "subjectalternativename" => match self.signer.as_ref().map(|c| Cert::new(c.clone()).dns_names()).filter(|d| !d.is_empty()) {
                Some(d) if self.signer.as_ref().is_some_and(|c| Cert::new(c.clone()).extensions().iter().any(|e| e.oid == "2.5.29.17")) => Value::strings(d.into_iter().map(|d| format!("DNS-Name={d}"))),
                _ => Value::Null,
            },
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[repr(C)]
struct SignatureInfo {
    size: u32,
    state: i32,
    kind: i32,
    available: u32,
    info: u32,
    display: *mut u16,
    display_len: u32,
    publisher: *mut u16,
    publisher_len: u32,
    url: *mut u16,
    url_len: u32,
    hash: *mut u8,
    hash_len: u32,
    os_binary: i32,
}
#[link(name = "wintrust", kind = "raw-dylib")]
extern "system" {
    fn WTGetSignatureInfo(file: *const u16, handle: HANDLE, flags: u32, info: *mut SignatureInfo, cert: *mut *const CERT_CONTEXT, state: *mut HANDLE) -> i32;
}

/// Signer and time stamp certificates of a finished verification.
unsafe fn signers(state: HANDLE) -> (Option<CertContext>, Option<CertContext>) {
    let d = WTHelperProvDataFromStateData(state);
    if d.is_null() {
        return (None, None);
    }
    let s = WTHelperGetProvSignerFromChain(d, 0, 0, 0);
    if s.is_null() {
        return (None, None);
    }
    let cert = |s: *mut CRYPT_PROVIDER_SGNR| {
        let c = WTHelperGetProvCertFromChain(s, 0);
        if c.is_null() { None } else { Cert::from_raw((*c).pCert) }
    };
    (cert(s), if (*s).csCounterSigners == 1 { cert((*s).pasCounterSigners) } else { None })
}

unsafe fn trust(w: &mut WINTRUST_DATA) -> i32 {
    let mut a = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    WinVerifyTrust(std::ptr::null_mut(), &mut a, w as *mut _ as _)
}

/// Looks at system catalogs first, then at an embedded signature.
fn from_system(path: &str) -> Option<Signature> {
    use std::os::windows::io::AsRawHandle;
    let f = std::fs::File::open(path).ok()?;
    let w = wide(path);
    // SAFETY: out-parameters are initialised; the state is closed below.
    unsafe {
        let mut i: SignatureInfo = std::mem::zeroed();
        i.size = std::mem::size_of::<SignatureInfo>() as u32;
        let (mut c, mut st) = (std::ptr::null(), std::ptr::null_mut());
        // Embedded and catalog signatures, base checks, system file flag.
        let hr = WTGetSignatureInfo(w.as_ptr(), f.as_raw_handle() as HANDLE, 0x1 | 0x2 | 0x800 | 0x1000 | 0x2000, &mut i, &mut c, &mut st);
        if hr < 0 {
            return None;
        }
        let error = match i.state {
            5 | 6 => 0,
            7 => DISTRUST,
            3 | 4 => BAD_DIGEST,
            _ => NO_SIGNATURE,
        };
        let mut s = Signature::new(path, error);
        s.signer = Cert::from_raw(c);
        if !st.is_null() {
            s.stamper = signers(st).1;
            let mut d: WINTRUST_DATA = std::mem::zeroed();
            d.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
            d.dwUIChoice = WTD_UI_NONE;
            d.dwStateAction = WTD_STATEACTION_CLOSE;
            d.hWVTStateData = st;
            trust(&mut d);
        }
        if !c.is_null() {
            CertFreeCertificateContext(c);
        }
        s.kind = match i.kind {
            1 => "Authenticode",
            2 => "Catalog",
            _ => "None",
        };
        s.os = i.os_binary != 0;
        Some(s)
    }
}

fn from_wintrust(path: &str, content: Option<&[u8]>) -> Signature {
    let w = wide(path);
    // SAFETY: all structures outlive the calls that use them.
    unsafe {
        let mut d: WINTRUST_DATA = std::mem::zeroed();
        d.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        d.dwUIChoice = WTD_UI_NONE;
        d.dwStateAction = WTD_STATEACTION_VERIFY;
        let mut f: WINTRUST_FILE_INFO = std::mem::zeroed();
        let mut b: WINTRUST_BLOB_INFO = std::mem::zeroed();
        match content {
            None => {
                f.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
                f.pcwszFilePath = w.as_ptr();
                d.dwUnionChoice = WTD_CHOICE_FILE;
                d.Anonymous.pFile = &mut f;
            }
            Some(c) => {
                b.cbStruct = std::mem::size_of::<WINTRUST_BLOB_INFO>() as u32;
                // Subject provider for PowerShell scripts.
                b.gSubject = windows_sys::core::GUID::from_u128(0x603BCC1F_4B59_4E08_B724_D2C6297EF351);
                b.pcwszDisplayName = w.as_ptr();
                b.cbMemObject = c.len() as u32;
                b.pbMemObject = c.as_ptr() as *mut u8;
                d.dwUnionChoice = WTD_CHOICE_BLOB;
                d.Anonymous.pBlob = &mut b;
            }
        }
        let mut s = Signature::new(path, trust(&mut d) as u32);
        if !d.hWVTStateData.is_null() {
            (s.signer, s.stamper) = signers(d.hWVTStateData);
        }
        if s.signer.is_some() {
            s.kind = "Authenticode";
        }
        d.dwStateAction = WTD_STATEACTION_CLOSE;
        trust(&mut d);
        s
    }
}

pub fn signature(path: &str, content: Option<&[u8]>) -> Signature {
    if content.is_none() {
        if let Some(s) = from_system(path).filter(|s| s.error == 0) {
            return s;
        }
    }
    from_wintrust(path, content)
}

/// Whether a script carries a trusted signature, for the execution policy.
pub fn script_state(path: &str) -> Result<(), String> {
    let s = signature(path, None);
    if s.error != 0 {
        return Err(s.message().trim_end_matches('.').to_string());
    }
    // A valid signature is enough only for publishers the user trusts.
    let Some(c) = &s.signer else { return Ok(()) };
    let t = Cert::new(c.clone()).thumbprint();
    let has = |st: &str| [false, true].iter().any(|m| crate::cert::store_certs(st, *m).unwrap_or_default().iter().any(|x| Cert::new(x.clone()).thumbprint() == t));
    if s.os || has("TrustedPublisher") && !has("Disallowed") {
        Ok(())
    } else {
        Err(format!("The file is published by {} and is not trusted on your system", Cert::new(c.clone()).subject()))
    }
}

/// Files behind `-FilePath`/`-LiteralPath`; reports missing ones and folders.
fn files(cx: &mut Cx, cmd: &str) -> R<Vec<String>> {
    let literal = cx.args.has("LiteralPath");
    let list = cx.args.strs(if literal { "LiteralPath" } else { "FilePath" });
    let mut out = vec![];
    for p in list {
        let l = cx.sh.expand_path(&p, literal, true).unwrap_or_default();
        if l.is_empty() || !l.iter().any(|l| Path::new(&l.display()).exists()) {
            cx.err("System.IO.FileNotFoundException", format!("File {p} was not found."), &format!("{cmd}FileNotFound"), "ObjectNotFound", Value::Null)?;
            continue;
        }
        for f in l.iter().map(|l| l.display()) {
            if Path::new(&f).is_dir() {
                cx.err("System.IO.FileNotFoundException", format!("The {} cmdlet does not support directories. Supply a path to a file and retry.", if cmd.starts_with("Get") { "Get-AuthenticodeSignature" } else { "Set-AuthenticodeSignature" }), &format!("{cmd}FileNotFound"), "ObjectNotFound", Value::Null)?;
            } else {
                out.push(f);
            }
        }
    }
    Ok(out)
}

fn get(cx: &mut Cx) -> R<()> {
    if cx.args.has("Content") {
        let v = cx.args.val("Content");
        let b = rsh_core::dotnet::bytes(cx.sh, &v)?;
        for p in cx.args.strs("SourcePathOrExtension") {
            cx.write(Value::native(signature(&p, Some(&b))))?;
        }
        return Ok(());
    }
    for f in files(cx, "GetAuthenticodeSignatureCommand")? {
        cx.write(Value::native(signature(&f, None)))?;
    }
    Ok(())
}

fn sign(path: &str, c: &Cert, chain: u32, stamp: Option<&str>, hash: &str) -> Result<Signature, String> {
    // SHA-1 has no place in new signatures, but stays available on request.
    let oid = match hash.to_ascii_uppercase().as_str() {
        "SHA1" => "1.3.14.3.2.26\0",
        "SHA256" => "2.16.840.1.101.3.4.2.1\0",
        "SHA384" => "2.16.840.1.101.3.4.2.2\0",
        "SHA512" => "2.16.840.1.101.3.4.2.3\0",
        "MD5" => "1.2.840.113549.2.5\0",
        _ => return Err("Cannot sign code. The hash algorithm is not supported.".into()),
    };
    let (w, url) = (wide(path), stamp.map(wide));
    let key = c.stored().map_err(|e| os_text(&e))?;
    let signer = Cert::new(key.cx.clone());
    let empty = [0u16];
    // SAFETY: the structures reference locals that live until the call ends.
    unsafe {
        let mut e: CRYPTUI_WIZ_DIGITAL_SIGN_EXTENDED_INFO = std::mem::zeroed();
        e.dwSize = std::mem::size_of_val(&e) as u32;
        e.pwszDescription = empty.as_ptr();
        e.pwszMoreInfoLocation = empty.as_ptr();
        e.pszHashAlg = oid.as_ptr();
        e.pwszSigningCertDisplayString = std::ptr::null();
        let mut i: CRYPTUI_WIZ_DIGITAL_SIGN_INFO = std::mem::zeroed();
        i.dwSize = std::mem::size_of_val(&i) as u32;
        i.dwSubjectChoice = CRYPTUI_WIZ_DIGITAL_SIGN_SUBJECT_FILE;
        i.Anonymous1.pwszFileName = w.as_ptr();
        i.dwSigningCertChoice = CRYPTUI_WIZ_DIGITAL_SIGN_CERT;
        i.Anonymous2.pSigningCertContext = signer.ptr();
        i.pwszTimestampURL = url.as_ref().map_or(std::ptr::null(), |u| u.as_ptr());
        i.dwAdditionalCertChoice = chain;
        i.pSignExtInfo = &mut e;
        if CryptUIWizDigitalSign(CRYPTUI_WIZ_NO_UI, std::ptr::null_mut(), std::ptr::null(), &i, std::ptr::null_mut()) == 0 {
            let code = windows_sys::Win32::Foundation::GetLastError();
            // These codes concern the time stamp; the file is signed.
            if !matches!(code, 0x8000_4005 | 0x8007_0001 | 0x8007_2EE7) {
                return Ok(Signature::new(path, code));
            }
        }
    }
    Ok(signature(path, None))
}

fn set(cx: &mut Cx) -> R<()> {
    let c = cx.args.val("Certificate");
    let Some(c) = Cert::of(&c) else { return rsh_core::error::invalid_arg("A certificate was expected.") };
    if !c.good_for_signing() {
        return throw("System.Management.Automation.PSArgumentException", "Cannot sign code. The specified certificate is not suitable for code signing.", "Argument", "InvalidArgument", Value::Null);
    }
    if cx.args.has("Content") {
        return throw("System.NotImplementedException", "The method or operation is not implemented.", "NotImplemented", "NotImplemented", Value::Null);
    }
    let chain = match cx.str("IncludeChain").map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("signer") => 0,
        Some("all") => CRYPTUI_WIZ_DIGITAL_SIGN_ADD_CHAIN,
        _ => CRYPTUI_WIZ_DIGITAL_SIGN_ADD_CHAIN_NO_ROOT,
    };
    let stamp = cx.str("TimestampServer").filter(|s| !s.is_empty());
    if let Some(u) = &stamp {
        let l = u.to_ascii_lowercase();
        if !l.starts_with("http://") && !l.starts_with("https://") {
            return throw("System.Management.Automation.PSArgumentException", "Cannot sign code. The TimeStamp server URL must be fully qualified, and in the format http://<server url> or https://<server url>.", "Argument", "InvalidArgument", Value::Null);
        }
    }
    let hash = cx.str("HashAlgorithm").unwrap_or_else(|| "SHA256".into());
    for f in files(cx, "SetAuthenticodeSignatureCommand")? {
        if !cx.should_process(&f, "Set-AuthenticodeSignature")? {
            continue;
        }
        let meta = rsh_core::error::io(std::fs::metadata(&f), &f)?;
        let mut perm = meta.permissions();
        let locked = perm.readonly();
        if locked {
            if !cx.switch("Force") {
                cx.err("System.UnauthorizedAccessException", format!("Access to the path '{f}' is denied."), "SetAuthenticodeSignatureCommandUnauthorizedAccess", "PermissionDenied", Value::Null)?;
                continue;
            }
            perm.set_readonly(false);
            rsh_core::error::io(std::fs::set_permissions(&f, perm.clone()), &f)?;
        }
        let r = if meta.len() < 4 {
            Err(format!("Cannot sign the file {f} because it is too small."))
        } else {
            sign(&f, &c, chain, stamp.as_deref(), &hash)
        };
        if locked {
            perm.set_readonly(true);
            let _ = std::fs::set_permissions(&f, perm);
        }
        match r {
            Ok(s) => cx.write(Value::native(s))?,
            Err(m) => cx.err("System.Management.Automation.PSArgumentException", m, "Argument", "InvalidArgument", Value::Null)?,
        }
    }
    Ok(())
}

// ---- file catalogs ----------------------------------------------------------

/// Every file below the given paths with its name inside the catalog.
fn catalog_files(paths: &[String]) -> std::io::Result<Vec<(String, String)>> {
    fn walk(d: &Path, rel: &str, o: &mut Vec<(String, String)>) -> std::io::Result<()> {
        let mut v: Vec<_> = std::fs::read_dir(d)?.collect::<Result<_, _>>()?;
        v.sort_by_key(|e| e.file_name());
        for e in v {
            let n = if rel.is_empty() { e.file_name().to_string_lossy().into_owned() } else { format!("{rel}\\{}", e.file_name().to_string_lossy()) };
            if e.file_type()?.is_dir() {
                walk(&e.path(), &n, o)?;
            } else {
                o.push((n, e.path().to_string_lossy().into_owned()));
            }
        }
        Ok(())
    }
    let mut o = vec![];
    for p in paths {
        let q = Path::new(p);
        if q.is_dir() {
            walk(q, "", &mut o)?;
        } else {
            o.push((q.file_name().unwrap_or_default().to_string_lossy().into_owned(), p.clone()));
        }
    }
    Ok(o)
}

/// Whether the system hashes a file as a program image.
fn is_image(path: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let test = || -> std::io::Result<bool> {
        let mut f = std::fs::File::open(path)?;
        let (mut h, mut s) = ([0u8; 64], [0u8; 4]);
        f.read_exact(&mut h)?;
        f.seek(SeekFrom::Start(u32::from_le_bytes([h[60], h[61], h[62], h[63]]) as u64))?;
        f.read_exact(&mut s)?;
        Ok(&h[..2] == b"MZ" && &s == b"PE\0\0")
    };
    test().unwrap_or(false)
}

/// Hash that catalogs store for a file (the Authenticode hash of programs);
/// empty files have none.
fn member_hash(path: &str, sha256: bool) -> std::io::Result<Vec<u8>> {
    use std::os::windows::io::AsRawHandle;
    let f = std::fs::File::open(path)?;
    if f.metadata()?.len() == 0 {
        return Ok(vec![]);
    }
    let alg = wide(if sha256 { "SHA256" } else { "SHA1" });
    // SAFETY: the context is released; the buffer length is passed along.
    unsafe {
        let mut a = 0isize;
        if CryptCATAdminAcquireContext2(&mut a, std::ptr::null(), alg.as_ptr(), std::ptr::null(), 0) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut b = [0u8; 64];
        let mut n = 64u32;
        let ok = CryptCATAdminCalcHashFromFileHandle2(a, f.as_raw_handle() as HANDLE, &mut n, b.as_mut_ptr(), 0);
        let e = std::io::Error::last_os_error();
        CryptCATAdminReleaseContext(a, 0);
        if ok == 0 { Err(e) } else { Ok(b[..n as usize].to_vec()) }
    }
}

/// Writes an unsigned catalog: a certificate trust list inside a PKCS#7 shell.
fn write_catalog(target: &str, members: &[(String, String)], sha256: bool) -> std::io::Result<()> {
    use crate::der::wrap;
    let oid = |b: &[u8]| wrap(6, b);
    let seq = |p: &[Vec<u8>]| wrap(0x30, &p.concat());
    let set = |p: &[Vec<u8>]| {
        let mut p = p.to_vec();
        p.sort();
        wrap(0x31, &p.concat())
    };
    let null = vec![5u8, 0];
    // 1.3.6.1.4.1.311.x
    let ms = |t: &[u8]| oid(&[&[0x2b, 6, 1, 4, 1, 0x82, 0x37], t].concat());
    let sha = if sha256 { oid(&[0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 1]) } else { oid(&[0x2b, 0x0e, 3, 2, 0x1a]) };
    let bmp = |s: &str| s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect::<Vec<u8>>();
    let utf16z = |s: &str| s.encode_utf16().chain([0]).flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>();
    // CAT_NAMEVALUE: name, flags and value of a catalog attribute.
    let pair = |k: &str, v: &str| seq(&[wrap(0x1e, &bmp(k)), wrap(2, &[0x10, 1, 0, 1]), wrap(4, &utf16z(v))]);
    let (mut subjects, mut general) = (vec![], vec![]);
    for (name, path) in members {
        let h = member_hash(path, sha256)?;
        if h.is_empty() {
            // Empty files are attributes of the catalog itself.
            general.push(seq(&[ms(&[12, 2, 1]), wrap(4, &pair("FilePath", name))]));
            continue;
        }
        let image = is_image(path);
        let kind = if image { seq(&[ms(&[2, 1, 15]), seq(&[wrap(3, &[5, 0xa0]), wrap(0xa0, &wrap(0xa2, &wrap(0x80, &[])))])]) } else { seq(&[ms(&[2, 1, 25]), wrap(0xa2, &wrap(0x80, &[]))]) };
        let digest = seq(&[seq(&[sha.clone(), null.clone()]), wrap(4, &h)]);
        let content = seq(&[ms(&[2, 1, 4]), set(&[seq(&[kind, digest])])]);
        let label = seq(&[ms(&[12, 2, 1]), set(&[pair("FilePath", name)])]);
        let info = if sha256 {
            seq(&[ms(&[12, 2, 3]), set(&[wrap(if image { 0x80 } else { 0x82 }, &[])])])
        } else {
            let id = if image { "{C689AAB8-8E78-11D0-8C47-00C04FC295EE}" } else { "{DE351A42-8E59-11D0-8C47-00C04FC295EE}" };
            seq(&[ms(&[12, 2, 2]), set(&[seq(&[wrap(0x1e, &bmp(id)), wrap(2, &[2, 0])])])])
        };
        if sha256 {
            // A second entry lets older systems find the file by its SHA-1.
            let old = member_hash(path, false)?;
            subjects.push((old.clone(), seq(&[wrap(4, &old), set(&[info.clone(), label.clone()])])));
        }
        let tag = if sha256 { h } else { utf16z(&crate::auth::hex(&h).to_uppercase()) };
        subjects.push((tag.clone(), seq(&[wrap(4, &tag), set(&[info, label, content])])));
    }
    // The system searches entries in the order of their tags.
    subjects.sort();
    let now = rsh_core::datetime::DateTime::utc_now();
    let time = rsh_core::datetime::format(&now, "yyMMddHHmmss", &rsh_core::culture::invariant()) + "Z";
    let member_alg = if sha256 { ms(&[12, 1, 3]) } else { ms(&[12, 1, 2]) };
    let mut list = vec![
        seq(&[ms(&[12, 1, 1])]),
        wrap(4, &rsh_core::dotnet::new_guid()),
        wrap(0x17, time.as_bytes()),
        seq(&[member_alg, null]),
        seq(&subjects.into_iter().map(|s| s.1).collect::<Vec<_>>()),
    ];
    if !general.is_empty() {
        list.push(wrap(0xa0, &seq(&general)));
    }
    let list = seq(&list);
    let signed_data = seq(&[wrap(2, &[1]), wrap(0x31, &[]), seq(&[ms(&[10, 1]), wrap(0xa0, &list)]), wrap(0x31, &[])]);
    let all = seq(&[oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 7, 2]), wrap(0xa0, &signed_data)]);
    std::fs::write(target, all)
}

/// Names and hashes stored in a catalog, and whether it uses SHA-256.
fn read_catalog(path: &str) -> std::io::Result<(Vec<(String, String)>, bool)> {
    let w = wide(path);
    let text = |p: *const u16| (0..).take_while(|i| unsafe { *p.add(*i) } != 0).map(|i| unsafe { *p.add(i) }).collect::<Vec<u16>>();
    // SAFETY: the handle is closed after the walk; pointers stay valid until then.
    unsafe {
        let h = CryptCATOpen(w.as_ptr() as *mut u16, CRYPTCAT_OPEN_EXISTING, 0, 0, 0);
        if h.is_null() || h as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let store = CryptCATStoreFromHandle(h);
        let sha256 = !store.is_null() && (*store).dwPublicVersion >= 0x200;
        let mut v = vec![];
        let file_path = |a: *mut CRYPTCATATTRIBUTE| {
            let name = String::from_utf16_lossy(&text((*a).pwszReferenceTag));
            name.eq_ignore_ascii_case("FilePath").then(|| {
                let b = std::slice::from_raw_parts((*a).pbValue, (*a).cbValue as usize);
                crate::cert::unwide(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
            })
        };
        // Empty files are attributes of the catalog.
        let mut a = CryptCATEnumerateCatAttr(h, std::ptr::null_mut());
        while !a.is_null() {
            v.extend(file_path(a).map(|n| (n, String::new())));
            a = CryptCATEnumerateCatAttr(h, a);
        }
        let mut m = CryptCATEnumerateMember(h, std::ptr::null_mut());
        while !m.is_null() {
            let hash = if (*m).pIndirectData.is_null() {
                String::from_utf16_lossy(&text((*m).pwszReferenceTag))
            } else {
                let d = &(*(*m).pIndirectData).Digest;
                crate::auth::hex(std::slice::from_raw_parts(d.pbData, d.cbData as usize)).to_uppercase()
            };
            let mut name = String::new();
            let mut a = CryptCATEnumerateAttr(h, m, std::ptr::null_mut());
            while !a.is_null() {
                if let Some(n) = file_path(a) {
                    name = n;
                }
                a = CryptCATEnumerateAttr(h, m, a);
            }
            if !(sha256 && hash.len() == 40) {
                v.push((name, hash));
            }
            m = CryptCATEnumerateMember(h, m);
        }
        CryptCATClose(h);
        Ok((v, sha256))
    }
}

fn catalog_paths(cx: &mut Cx) -> R<Vec<String>> {
    let mut v = vec![];
    let list = cx.args.strs("Path");
    let list = if list.is_empty() { vec![Rc::from(".")] } else { list };
    for p in list {
        v.extend(cx.sh.expand_path(&p, false, true)?.iter().map(|l| l.display()));
    }
    Ok(v)
}

fn weak(cx: &mut Cx, t: &str) -> R<()> {
    cx.sh.warn(&format!("'{t}' is a version 1 catalog that uses the weak SHA-1 hash algorithm. Consider regenerating this catalog with '-CatalogVersion 2'."))
}

fn new_catalog(cx: &mut Cx) -> R<()> {
    let version = cx.int("CatalogVersion").unwrap_or(2);
    if !matches!(version, 1 | 2) {
        return throw("System.InvalidOperationException", "Catalog version is not valid. We only support catalog version 1.0 and version 2.0.", "UnKnownCatalogVersion", "InvalidOperation", Value::Null);
    }
    let paths = catalog_paths(cx)?;
    let t = cx.str("CatalogFilePath").unwrap_or_default();
    let mut t = cx.sh.resolve_fs_path(&t);
    if Path::new(&t).is_dir() {
        t = Path::new(&t).join("catalog.cat").to_string_lossy().into_owned();
    }
    if cx.sh.cmd.common.what_if == Some(true) {
        for p in &paths {
            cx.sh.host.write_line(&format!("What if: Including path {p}"));
        }
    }
    if !cx.should_process(&t, "New-FileCatalog")? {
        return Ok(());
    }
    if version == 1 {
        weak(cx, &t)?;
    }
    let own = t.to_lowercase();
    let list: Vec<_> = rsh_core::error::io(catalog_files(&paths), &t)?.into_iter().filter(|f| f.1.to_lowercase() != own).collect();
    let mut seen = std::collections::HashSet::new();
    for f in &list {
        if !seen.insert(f.0.to_lowercase()) {
            return throw("System.InvalidOperationException", format!("Paths for catalog contains multiple files with same relative path {}. ", f.0), "FoundDuplicateFilesRelativePath", "InvalidOperation", Value::Null);
        }
        cx.sh.verbose(&format!("Adding file '{}' to the catalog. Relative path of file in catalog is '{}'.", f.1, f.0))?;
    }
    rsh_core::error::io(write_catalog(&t, &list, version == 2), &t)?;
    cx.write(rsh_core::dotnet::FsItem::value(&t, Some(false)))
}

fn test_catalog(cx: &mut Cx) -> R<()> {
    let t = cx.str("CatalogFilePath").unwrap_or_default();
    let t = cx.sh.resolve_fs_path(&t);
    if !Path::new(&t).is_file() {
        return throw("System.InvalidOperationException", format!("Unable to open catalog file {t}."), "UnableToOpenCatalogFile", "InvalidOperation", Value::Null);
    }
    let paths = catalog_paths(cx)?;
    if !cx.should_process(&t, "Test-FileCatalog")? {
        return Ok(());
    }
    let skip: Vec<_> = cx.args.strs("FilesToSkip").iter().map(|p| rsh_core::text::Wildcard::new(p, true)).collect();
    let skipped = |n: &str| skip.iter().any(|w| w.is_match(Path::new(n).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default().as_str()));
    let (cat, sha256) = match read_catalog(&t) {
        Ok(c) => c,
        Err(_) => return throw("System.InvalidOperationException", format!("Unable to open catalog file {t}."), "UnableToOpenCatalogFile", "InvalidOperation", Value::Null),
    };
    if !sha256 {
        weak(cx, &t)?;
    }
    let own = t.to_lowercase();
    let table = || {
        let mut d = PsHash::new(HashKind::Dictionary);
        d.ci = true;
        d.kv = Some(Box::new((rsh_core::types::Ty::String, rsh_core::types::Ty::String)));
        d
    };
    let (items, disk) = (table(), table());
    let mut have = vec![];
    for (n, h) in cat.iter().filter(|x| !skipped(&x.0)) {
        items.set_str(n, Value::str(h));
    }
    for (n, p) in rsh_core::error::io(catalog_files(&paths), &t)? {
        if p.to_lowercase() == own || skipped(&n) {
            continue;
        }
        let h = crate::auth::hex(&rsh_core::error::io(member_hash(&p, sha256), &p)?).to_uppercase();
        disk.set_str(&n, Value::str(&h));
        have.push((n, h));
    }
    let mut want: Vec<_> = cat.into_iter().filter(|x| !skipped(&x.0)).map(|x| (x.0.to_lowercase(), x.1)).collect();
    let mut got: Vec<_> = have.into_iter().map(|x| (x.0.to_lowercase(), x.1)).collect();
    want.sort();
    got.sort();
    let ok = want == got;
    let status = enum_value("System.Management.Automation.CatalogValidationStatus", if ok { "Valid" } else { "ValidationFailed" });
    if !cx.switch("Detailed") {
        return cx.write(status);
    }
    cx.write(obj(
        "System.Management.Automation.CatalogInformation",
        [("Status", status), ("HashAlgorithm", Value::str(if sha256 { "SHA256" } else { "SHA1" })), ("CatalogItems", Value::hash(items)), ("PathItems", Value::hash(disk)), ("Signature", Value::native(signature(&t, None)))],
    ))
}

fn leaf(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}
static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["System.Management.Automation.Signature"],
    group: Some(("    Directory: ", Get::F(|sh, v| {
        let p = sh.get_member(v, "Path")?.to_string_lossy();
        Ok(p[..p.len() - leaf(&p).len()].trim_end_matches('\\').to_string())
    }))),
    kind: ViewKind::Table {
        cols: &[
            col("SignerCertificate", 41, Get::F(|sh, v| {
                let c = sh.get_member(v, "SignerCertificate")?;
                Ok(sh.get_member(&c, "Thumbprint")?.to_string_lossy())
            })),
            col("Status", 0, Get::P("Status")),
            col("StatusMessage", 0, Get::P("StatusMessage")),
            col("Path", 0, Get::F(|sh, v| Ok(leaf(&sh.get_member(v, "Path")?.to_string_lossy()).to_string()))),
        ],
        autosize: false,
    },
}];

pub fn register(sh: &mut Shell) {
    crate::add(
        sh,
        &[
            ("get-authenticodesignature", CmdletEntry::Proc(get)),
            ("set-authenticodesignature", CmdletEntry::Proc(set)),
            ("new-filecatalog", CmdletEntry::Proc(new_catalog)),
            ("test-filecatalog", CmdletEntry::Proc(test_catalog)),
        ],
    );
    rsh_core::format::register_views(VIEWS);
}
