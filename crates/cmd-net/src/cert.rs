//! `X509Certificate2` on top of the Windows certificate API.

use crate::auth::hex;
use crate::der;
use crate::sock::os_text;
use rsh_core::datetime::{DateTime, Kind};
use rsh_core::dotnet::{bytes, names, s, Secure};
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use schannel::cert_context::CertContext;
use schannel::cert_store::{CertStore, PfxImportOptions};
use schannel::RawPointer;
use std::rc::Rc;
use windows_sys::Win32::Security::Cryptography::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub fn unwide(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())])
}

/// Bytes and password of a pfx file.
type Pfx = Rc<(Vec<u8>, String)>;

pub struct Cert {
    pub cx: CertContext,
    pfx: Option<Pfx>,
}

/// Extension of a certificate.
#[derive(Clone)]
pub struct Ext {
    pub oid: String,
    pub critical: bool,
    pub data: Vec<u8>,
}

/// Localised name of an object identifier.
pub fn oid_name(oid: &str) -> Option<String> {
    let z = format!("{oid}\0");
    // SAFETY: the returned record is static data of the system.
    unsafe {
        let p = CryptFindOIDInfo(CRYPT_OID_INFO_OID_KEY, z.as_ptr() as _, 0);
        if p.is_null() || (*p).pwszName.is_null() {
            return None;
        }
        let n = (0..).take_while(|i| *(*p).pwszName.add(*i) != 0).count();
        Some(String::from_utf16_lossy(std::slice::from_raw_parts((*p).pwszName, n))).filter(|s| !s.is_empty())
    }
}
pub fn oid_value(oid: &str) -> Value {
    obj("System.Security.Cryptography.Oid", [("Value", Value::str(oid)), ("FriendlyName", Value::opt_str(oid_name(oid)))])
}

impl Cert {
    /// The certificate behind an object, also one of the `Cert:` drive.
    pub fn of(v: &Value) -> Option<Cert> {
        if let Some(c) = v.as_native::<Cert>() {
            return Some(Cert { cx: c.cx.clone(), pfx: c.pfx.clone() });
        }
        let Value::Native(n) = v.unwrap_base() else { return None };
        if !n.type_name().starts_with("System.Security.Cryptography.X509Certificates.X509Certificate") {
            return None;
        }
        let p = n.get("Handle")?.as_i64().filter(|p| *p != 0)?;
        // SAFETY: the object keeps its context alive during the call, which
        // takes a reference of its own.
        unsafe { Cert::from_raw(p as *const CERT_CONTEXT) }.map(Cert::new)
    }
    pub fn new(cx: CertContext) -> Cert {
        Cert { cx, pfx: None }
    }
    pub fn value(cx: CertContext) -> Value {
        Value::native(Cert::new(cx))
    }
    pub fn ptr(&self) -> *const CERT_CONTEXT {
        // SAFETY: only hands out the pointer that `cx` keeps alive.
        unsafe { self.cx.as_ptr() as _ }
    }
    /// Takes a new reference to a certificate owned by the system.
    pub unsafe fn from_raw(p: *const CERT_CONTEXT) -> Option<CertContext> {
        (!p.is_null()).then(|| CertContext::from_ptr(CertDuplicateCertificateContext(p) as _))
    }
    fn info(&self) -> &CERT_INFO {
        // SAFETY: valid for the life of the context.
        unsafe { &*(*self.ptr()).pCertInfo }
    }

    /// Reads a pfx, cer, der, pem or p7b file.
    pub fn read(data: &[u8], pw: Option<&str>) -> std::io::Result<Cert> {
        if let Ok(c) = CertContext::new(data) {
            return Ok(Cert::new(c));
        }
        if let Some(c) = std::str::from_utf8(data).ok().filter(|t| t.contains("-----BEGIN CERTIFICATE")).and_then(|t| CertContext::from_pem(t).ok()) {
            return Ok(Cert::new(c));
        }
        let pw = pw.unwrap_or("");
        let c = import(data, pw, false)?;
        Ok(Cert { cx: c, pfx: Some(Rc::new((data.to_vec(), pw.to_string()))) })
    }

    /// Certificate whose private key other system services can reach. A key
    /// that came from a pfx file is stored until the guard goes away.
    pub fn stored(&self) -> std::io::Result<Stored> {
        Ok(match &self.pfx {
            Some(p) => Stored { cx: import(&p.0, &p.1, true)?, temporary: true },
            None => Stored { cx: self.cx.clone(), temporary: false },
        })
    }

    fn prop(&self, id: u32) -> Option<Vec<u8>> {
        let mut n = 0;
        // SAFETY: the buffer has the size the first call reported.
        unsafe {
            if CertGetCertificateContextProperty(self.ptr(), id, std::ptr::null_mut(), &mut n) == 0 {
                return None;
            }
            let mut b = vec![0u64; n as usize / 8 + 1];
            if CertGetCertificateContextProperty(self.ptr(), id, b.as_mut_ptr() as _, &mut n) == 0 {
                return None;
            }
            Some(std::slice::from_raw_parts(b.as_ptr() as *const u8, n as usize).to_vec())
        }
    }
    pub fn has_key(&self) -> bool {
        self.pfx.is_some() || [CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_CONTEXT_PROP_ID, CERT_NCRYPT_KEY_HANDLE_PROP_ID].iter().any(|p| self.prop(*p).is_some())
    }
    pub fn friendly_name(&self) -> String {
        self.prop(CERT_FRIENDLY_NAME_PROP_ID).map(|b| unwide(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())).unwrap_or_default()
    }
    fn dn(b: &CRYPT_INTEGER_BLOB) -> String {
        let f = CERT_X500_NAME_STR | CERT_NAME_STR_REVERSE_FLAG;
        // SAFETY: sized by the first call.
        unsafe {
            let n = CertNameToStrW(X509_ASN_ENCODING, b, f, std::ptr::null_mut(), 0);
            let mut o = vec![0u16; n as usize];
            CertNameToStrW(X509_ASN_ENCODING, b, f, o.as_mut_ptr(), n);
            unwide(&o)
        }
    }
    /// Text of an encoded distinguished name.
    pub fn name_text(der: &[u8]) -> String {
        Cert::dn(&CRYPT_INTEGER_BLOB { cbData: der.len() as u32, pbData: der.as_ptr() as _ })
    }
    pub fn simple_name(&self) -> String {
        self.name(CERT_NAME_SIMPLE_DISPLAY_TYPE, false)
    }
    pub fn subject(&self) -> String {
        Cert::dn(&self.info().Subject)
    }
    pub fn issuer(&self) -> String {
        Cert::dn(&self.info().Issuer)
    }
    fn name(&self, kind: u32, issuer: bool) -> String {
        let mut b = vec![0u16; 1024];
        let f = if issuer { CERT_NAME_ISSUER_FLAG } else { 0 };
        // SAFETY: the buffer length is passed along.
        unsafe { CertGetNameStringW(self.ptr(), kind, f, std::ptr::null(), b.as_mut_ptr(), 1024) };
        unwide(&b)
    }
    pub fn serial(&self) -> String {
        let s = &self.info().SerialNumber;
        // SAFETY: the blob belongs to the context.
        let mut v = unsafe { std::slice::from_raw_parts(s.pbData, s.cbData as usize) }.to_vec();
        v.reverse();
        hex(&v).to_uppercase()
    }
    pub fn thumbprint(&self) -> String {
        self.cx.fingerprint(schannel::cert_context::HashAlgorithm::sha1()).map(|h| hex(&h).to_uppercase()).unwrap_or_default()
    }
    fn date(f: windows_sys::Win32::Foundation::FILETIME) -> DateTime {
        let t = (f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64;
        DateTime::new(t + 504_911_232_000_000_000, Kind::Utc).to_local()
    }
    pub fn not_before(&self) -> DateTime {
        Cert::date(self.info().NotBefore)
    }
    pub fn not_after(&self) -> DateTime {
        Cert::date(self.info().NotAfter)
    }
    fn sig_oid(&self) -> String {
        // SAFETY: a zero-terminated string inside the context.
        unsafe { std::ffi::CStr::from_ptr(self.info().SignatureAlgorithm.pszObjId as _) }.to_string_lossy().into_owned()
    }
    /// Algorithm identifier and bits of the public key.
    fn public_key(&self) -> (String, Vec<u8>, Vec<u8>) {
        let k = &self.info().SubjectPublicKeyInfo;
        // SAFETY: strings and blobs live as long as the context.
        unsafe {
            let o = std::ffi::CStr::from_ptr(k.Algorithm.pszObjId as _).to_string_lossy().into_owned();
            let p = &k.Algorithm.Parameters;
            let part = |p: *mut u8, n: u32| if p.is_null() { vec![] } else { std::slice::from_raw_parts(p, n as usize).to_vec() };
            (o, part(k.PublicKey.pbData, k.PublicKey.cbData), part(p.pbData, p.cbData))
        }
    }
    pub fn extensions(&self) -> Vec<Ext> {
        let i = self.info();
        // SAFETY: arrays described by the context itself.
        unsafe {
            (0..i.cExtension as usize)
                .map(|n| {
                    let e = &*i.rgExtension.add(n);
                    Ext { oid: std::ffi::CStr::from_ptr(e.pszObjId as _).to_string_lossy().into_owned(), critical: e.fCritical != 0, data: std::slice::from_raw_parts(e.Value.pbData, e.Value.cbData as usize).to_vec() }
                })
                .collect()
        }
    }
    fn ext(&self, oid: &str) -> Option<Ext> {
        self.extensions().into_iter().find(|e| e.oid == oid)
    }
    /// Identifiers of the extended key usage, `None` when unrestricted.
    pub fn usages(&self) -> Option<Vec<String>> {
        let e = self.ext("2.5.29.37")?;
        Some(der::read(&e.data)?.0.items().iter().map(|o| o.oid()).collect())
    }
    pub fn key_usage(&self) -> Option<u32> {
        let e = self.ext("2.5.29.15")?;
        let b = der::read(&e.data)?.0.body;
        Some(*b.get(1)? as u32 | (*b.get(2).unwrap_or(&0) as u32) << 8)
    }
    pub fn dns_names(&self) -> Vec<String> {
        let mut v = vec![];
        let s = self.subject();
        if let Some(n) = s.strip_prefix("CN=").filter(|n| !n.contains(',')) {
            v.push(n.to_string());
        }
        if let Some(e) = self.ext("2.5.29.17") {
            for n in der::read(&e.data).map(|t| t.0.items()).unwrap_or_default() {
                let t = String::from_utf8_lossy(n.body).into_owned();
                if n.tag == 0x82 && !v.iter().any(|x| x.eq_ignore_ascii_case(&t)) {
                    v.push(t);
                }
            }
        }
        v
    }
    /// Builds and checks the chain like `X509Certificate2.Verify()`.
    fn verify(&self) -> bool {
        // SAFETY: structures are zeroed and sized as the API demands.
        unsafe {
            let mut p: CERT_CHAIN_PARA = std::mem::zeroed();
            p.cbSize = std::mem::size_of::<CERT_CHAIN_PARA>() as u32;
            let mut c = std::ptr::null_mut();
            if CertGetCertificateChain(0 as _, self.ptr(), std::ptr::null(), 0 as _, &p, CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, std::ptr::null(), &mut c) == 0 {
                return false;
            }
            let mut q: CERT_CHAIN_POLICY_PARA = std::mem::zeroed();
            q.cbSize = std::mem::size_of::<CERT_CHAIN_POLICY_PARA>() as u32;
            let mut st: CERT_CHAIN_POLICY_STATUS = std::mem::zeroed();
            st.cbSize = std::mem::size_of::<CERT_CHAIN_POLICY_STATUS>() as u32;
            let ok = CertVerifyCertificateChainPolicy(CERT_CHAIN_POLICY_BASE, c, &q, &mut st) != 0 && st.dwError == 0;
            CertFreeCertificateChain(c);
            ok
        }
    }
    /// Whether the certificate may sign code and its key is available.
    pub fn good_for_signing(&self) -> bool {
        self.has_key() && self.key_usage().is_none_or(|k| k & 0x80 != 0) && self.usages().is_some_and(|u| u.iter().any(|o| o == "1.3.6.1.5.5.7.3.3"))
    }
    fn pem(&self) -> String {
        let b = rsh_core::dotnet::statics::base64(self.cx.to_der());
        let l: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
        format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----", l.join("\n"))
    }
}

/// Removes the key container of a temporary import again.
pub struct Stored {
    pub cx: CertContext,
    temporary: bool,
}
impl Stored {
    pub fn ptr(&self) -> *const CERT_CONTEXT {
        // SAFETY: only hands out the pointer that `cx` keeps alive.
        unsafe { self.cx.as_ptr() as _ }
    }
}
impl Drop for Stored {
    fn drop(&mut self) {
        if !self.temporary {
            return;
        }
        // SAFETY: the buffer is large enough and its pointers lead into itself.
        unsafe {
            let mut n = 0;
            CertGetCertificateContextProperty(self.cx.as_ptr() as _, CERT_KEY_PROV_INFO_PROP_ID, std::ptr::null_mut(), &mut n);
            let mut b = vec![0u64; n as usize / 8 + 1];
            if CertGetCertificateContextProperty(self.cx.as_ptr() as _, CERT_KEY_PROV_INFO_PROP_ID, b.as_mut_ptr() as _, &mut n) == 0 {
                return;
            }
            let i = &*(b.as_ptr() as *const CRYPT_KEY_PROV_INFO);
            if i.dwProvType == 0 {
                let (mut p, mut k) = (Default::default(), Default::default());
                if NCryptOpenStorageProvider(&mut p, i.pwszProvName, 0) == 0 {
                    if NCryptOpenKey(p, &mut k, i.pwszContainerName, i.dwKeySpec, NCRYPT_SILENT_FLAG) == 0 {
                        NCryptDeleteKey(k, 0);
                    }
                    NCryptFreeObject(p);
                }
            } else {
                let mut h = 0;
                CryptAcquireContextW(&mut h, i.pwszContainerName, i.pwszProvName, i.dwProvType, CRYPT_DELETEKEYSET | CRYPT_SILENT);
            }
        }
    }
}

fn import(data: &[u8], pw: &str, persist: bool) -> std::io::Result<CertContext> {
    let mut o = PfxImportOptions::new();
    o.password(pw).no_persist_key(!persist).exportable_private_key(!persist);
    let st = o.import(data)?;
    let certs: Vec<CertContext> = st.certs().collect();
    let with_key = certs.iter().position(|c| Cert::new(c.clone()).has_key());
    certs.into_iter().nth(with_key.unwrap_or(0)).ok_or_else(|| std::io::Error::other("The certificate data cannot be read with the provided password, the password may be incorrect."))
}

/// Text of an extension as the system formats it.
fn format_ext(e: &Ext, multi: bool) -> String {
    let o = format!("{}\0", e.oid);
    let f = if multi { CRYPT_FORMAT_STR_MULTI_LINE } else { 0 };
    let mut n = 0;
    // SAFETY: sized by the first call.
    unsafe {
        let call = |b: *mut core::ffi::c_void, n: &mut u32| CryptFormatObject(X509_ASN_ENCODING, 0, f, std::ptr::null(), o.as_ptr() as _, e.data.as_ptr(), e.data.len() as u32, b, n);
        if call(std::ptr::null_mut(), &mut n) == 0 {
            return hex(&e.data).to_uppercase();
        }
        let mut b = vec![0u16; n as usize / 2 + 1];
        call(b.as_mut_ptr() as _, &mut n);
        unwide(&b)
    }
}

fn ext_value(e: Ext) -> Value {
    Value::native(ExtObj(e))
}
struct ExtObj(Ext);
impl ExtObj {
    fn list(&self) -> Vec<(&'static str, Value)> {
        let t = der::read(&self.0.data).map(|x| x.0);
        match self.0.oid.as_str() {
            "2.5.29.14" => {
                let h = t.map(|t| t.body.to_vec()).unwrap_or_default();
                vec![("SubjectKeyIdentifier", Value::string(hex(&h).to_uppercase())), ("SubjectKeyIdentifierBytes", memory(&h))]
            }
            "2.5.29.35" => {
                let id = t.and_then(|t| t.items().into_iter().find(|x| x.tag == 0x80)).map(|x| memory(x.body));
                vec![("KeyIdentifier", id.unwrap_or(Value::Null)), ("NamedIssuer", Value::Null), ("RawIssuer", Value::Null), ("SerialNumber", Value::Null)]
            }
            "2.5.29.19" => {
                let i = t.map(|t| t.items()).unwrap_or_default();
                let len = i.iter().find(|x| x.tag == 2).map(|x| x.int());
                vec![("CertificateAuthority", Value::Bool(i.iter().any(|x| x.tag == 1 && x.body.first() == Some(&0xff)))), ("HasPathLengthConstraint", Value::Bool(len.is_some())), ("PathLengthConstraint", Value::Int(len.unwrap_or(0) as i32))]
            }
            "2.5.29.37" => vec![("EnhancedKeyUsages", Value::array(t.map(|t| t.items()).unwrap_or_default().iter().map(|o| {
                let v = o.oid();
                obj("System.Security.Cryptography.Oid", [("Value", Value::str(&v)), ("FriendlyName", Value::opt_str(oid_name(&v))), ("ToString", Value::string(oid_name(&v).unwrap_or(v)))])
            }).collect()))],
            "2.5.29.15" => {
                let b = t.map(|t| t.body.to_vec()).unwrap_or_default();
                let n = *b.get(1).unwrap_or(&0) as u32 | (*b.get(2).unwrap_or(&0) as u32) << 8;
                vec![("KeyUsages", key_usages(n))]
            }
            _ => vec![],
        }
    }
}
fn memory(b: &[u8]) -> Value {
    obj("System.ReadOnlyMemory`1[System.Byte]", [("Length", Value::Int(b.len() as i32)), ("IsEmpty", Value::Bool(b.is_empty())), ("Bytes", Value::bytes(b)), ("ToString", Value::string(format!("System.ReadOnlyMemory<Byte>[{}]", b.len())))])
}
fn key_usages(n: u32) -> Value {
    const N: [(u32, &str); 9] = [(1, "EncipherOnly"), (2, "CrlSign"), (4, "KeyCertSign"), (8, "KeyAgreement"), (16, "DataEncipherment"), (32, "KeyEncipherment"), (64, "NonRepudiation"), (128, "DigitalSignature"), (32768, "DecipherOnly")];
    let v: Vec<&str> = N.iter().filter(|x| n & x.0 != 0).map(|x| x.1).collect();
    Value::string(if v.is_empty() { "None".into() } else { v.join(", ") })
}
impl NativeObj for ExtObj {
    fn type_name(&self) -> Rc<str> {
        format!(
            "System.Security.Cryptography.X509Certificates.{}",
            match self.0.oid.as_str() {
                "2.5.29.14" => "X509SubjectKeyIdentifierExtension",
                "2.5.29.35" => "X509AuthorityKeyIdentifierExtension",
                "2.5.29.19" => "X509BasicConstraintsExtension",
                "2.5.29.37" => "X509EnhancedKeyUsageExtension",
                "2.5.29.15" => "X509KeyUsageExtension",
                "2.5.29.17" => "X509SubjectAlternativeNameExtension",
                _ => "X509Extension",
            }
        )
        .into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.list().iter().map(|x| Rc::from(x.0)).chain(names(&["Critical", "Oid", "RawData"])).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["CopyFrom", "Format"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "critical" => Value::Bool(self.0.critical),
            "oid" => oid_value(&self.0.oid),
            "rawdata" => Value::bytes(&self.0.data),
            _ => return self.list().into_iter().find(|x| x.0.eq_ignore_ascii_case(n)).map(|x| x.1),
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("Format").then(|| Ok(Value::string(format_ext(&self.0, a.first().is_some_and(|x| x.truthy())))))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn usage_value(oid: &str) -> Value {
    let n = oid_name(oid);
    let t = match &n {
        Some(n) => format!("{n} ({oid})"),
        None => oid.to_string(),
    };
    obj("Microsoft.PowerShell.Commands.EnhancedKeyUsageRepresentation", [("FriendlyName", Value::opt_str(n)), ("ObjectId", Value::str(oid)), ("ToString", Value::string(t))])
}

impl NativeObj for Cert {
    fn type_name(&self) -> Rc<str> {
        "System.Security.Cryptography.X509Certificates.X509Certificate2".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Security.Cryptography.X509Certificates.X509Certificate".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&[
            "EnhancedKeyUsageList", "DnsNameList", "SendAsTrustedIssuer", "Archived", "Extensions", "FriendlyName", "HasPrivateKey", "PrivateKey", "IssuerName", "NotAfter", "NotBefore", "PublicKey", "RawData", "RawDataMemory",
            "SerialNumber", "SignatureAlgorithm", "SubjectName", "Thumbprint", "Version", "Handle", "Issuer", "Subject", "SerialNumberBytes",
        ])
    }
    fn methods(&self) -> &'static [&'static str] {
        &[
            "Dispose", "Export", "ExportCertificatePem", "GetCertHash", "GetCertHashString", "GetEffectiveDateString", "GetExpirationDateString", "GetFormat", "GetIssuerName", "GetKeyAlgorithm", "GetKeyAlgorithmParameters",
            "GetKeyAlgorithmParametersString", "GetName", "GetNameInfo", "GetPublicKey", "GetPublicKeyString", "GetRawCertData", "GetRawCertDataString", "GetSerialNumber", "GetSerialNumberString", "Reset", "Verify",
        ]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let dn = |t: String, b: &CRYPT_INTEGER_BLOB| {
            // SAFETY: the blob belongs to the context.
            let raw = unsafe { std::slice::from_raw_parts(b.pbData, b.cbData as usize) };
            obj("System.Security.Cryptography.X509Certificates.X500DistinguishedName", [("Name", Value::str(&t)), ("Oid", Value::Null), ("RawData", Value::bytes(raw))])
        };
        Some(match n.to_ascii_lowercase().as_str() {
            "subject" => Value::string(self.subject()),
            "issuer" => Value::string(self.issuer()),
            "subjectname" => dn(self.subject(), &self.info().Subject),
            "issuername" => dn(self.issuer(), &self.info().Issuer),
            "thumbprint" => Value::string(self.thumbprint()),
            "serialnumber" => Value::string(self.serial()),
            "serialnumberbytes" => Value::bytes(&self.serial().as_bytes().chunks_exact(2).filter_map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect::<Vec<_>>()),
            "notbefore" => Value::Date(self.not_before()),
            "notafter" => Value::Date(self.not_after()),
            "friendlyname" => Value::string(self.friendly_name()),
            "hasprivatekey" => Value::Bool(self.has_key()),
            "privatekey" => {
                if !self.has_key() {
                    return Some(Value::Null);
                }
                obj("System.Security.Cryptography.RSACng", [("KeySize", Value::Int(self.key_size())), ("SignatureAlgorithm", Value::str("RSA"))])
            }
            "version" => Value::Int(self.info().dwVersion as i32 + 1),
            "archived" | "sendastrustedissuer" => Value::Bool(false),
            "handle" => Value::Long(self.ptr() as i64),
            "rawdata" | "rawdatamemory" => Value::bytes(self.cx.to_der()),
            "signaturealgorithm" => oid_value(&self.sig_oid()),
            "publickey" => {
                let (o, k, p) = self.public_key();
                let v = |b: &[u8]| obj("System.Security.Cryptography.AsnEncodedData", [("Oid", oid_value(&o)), ("RawData", Value::bytes(b))]);
                let key = obj("System.Security.Cryptography.RSABCrypt", [("KeySize", Value::Int(self.key_size()))]);
                obj("System.Security.Cryptography.X509Certificates.PublicKey", [("EncodedKeyValue", v(&k)), ("EncodedParameters", v(&p)), ("Key", key), ("Oid", oid_value(&o))])
            }
            "extensions" => Value::array(self.extensions().into_iter().map(ext_value).collect()),
            "enhancedkeyusagelist" => Value::array(self.usages().unwrap_or_default().iter().map(|o| usage_value(o)).collect()),
            "dnsnamelist" => Value::array(self.dns_names().iter().map(|d| obj("Microsoft.PowerShell.Commands.DnsNameRepresentation", [("Punycode", Value::str(d)), ("Unicode", Value::str(d)), ("ToString", Value::str(d))])).collect()),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let date = |d: DateTime| Value::string(rsh_core::datetime::format(&d, "G", &rsh_core::culture::current()));
        Some(Ok(match n.to_ascii_lowercase().as_str() {
            "getcerthashstring" if a.is_empty() => Value::string(self.thumbprint()),
            "getcerthashstring" => Value::string(hex(&crate::auth::hash(&s(a, 0).to_uppercase(), self.cx.to_der())).to_uppercase()),
            "getcerthash" => Value::bytes(&crate::auth::hash(&if a.is_empty() { "SHA1".into() } else { s(a, 0).to_uppercase() }, self.cx.to_der())),
            "getserialnumberstring" => Value::string(self.serial()),
            "getserialnumber" => match self.get("SerialNumberBytes") {
                Some(v) => {
                    let mut b = bytes(sh, &v).unwrap_or_default();
                    b.reverse();
                    Value::bytes(&b)
                }
                None => Value::Null,
            },
            "getexpirationdatestring" => date(self.not_after()),
            "geteffectivedatestring" => date(self.not_before()),
            "getformat" => Value::str("X509"),
            "getname" => Value::string(self.subject()),
            "getissuername" => Value::string(self.issuer()),
            "getkeyalgorithm" => Value::string(self.public_key().0),
            "getkeyalgorithmparameters" => Value::bytes(&self.public_key().2),
            "getkeyalgorithmparametersstring" => Value::string(hex(&self.public_key().2).to_uppercase()),
            "getpublickey" => Value::bytes(&self.public_key().1),
            "getpublickeystring" => Value::string(hex(&self.public_key().1).to_uppercase()),
            "getrawcertdata" => Value::bytes(self.cx.to_der()),
            "getrawcertdatastring" => Value::string(hex(self.cx.to_der()).to_uppercase()),
            "getnameinfo" => {
                let k = match s(a, 0).to_ascii_lowercase().as_str() {
                    "simplename" | "0" => 4,
                    "emailname" | "1" => 1,
                    "upnname" | "2" => 8,
                    "urlname" | "5" => 7,
                    _ => 6,
                };
                Value::string(self.name(k, a.get(1).is_some_and(|x| x.truthy())))
            }
            "verify" => Value::Bool(self.verify()),
            "exportcertificatepem" => Value::string(self.pem()),
            "export" => {
                let kind = a.first().map(|k| k.as_i64().map_or_else(|| k.to_string_lossy().to_ascii_lowercase(), |i| i.to_string())).unwrap_or_default();
                match kind.as_str() {
                    "cert" | "1" => Value::bytes(self.cx.to_der()),
                    "pfx" | "pkcs12" | "3" => {
                        let pw = a.get(1).map(|p| p.as_native::<Secure>().map_or_else(|| p.to_string_lossy(), |x| x.reveal())).unwrap_or_default();
                        let r = schannel::cert_store::Memory::new().map(|m| m.into_store()).and_then(|mut st| {
                            st.add_cert(&self.cx, schannel::cert_store::CertAdd::Always)?;
                            st.export_pkcs12(&pw)
                        });
                        match r {
                            Ok(b) => Value::bytes(&b),
                            Err(e) => return Some(net_err("System.Security.Cryptography.CryptographicException", os_text(&e))),
                        }
                    }
                    k => return Some(net_err("System.Security.Cryptography.CryptographicException", format!("Export of the format '{k}' is not supported."))),
                }
            }
            "dispose" | "reset" => Value::Empty,
            _ => return None,
        }))
    }
    fn to_str(&self) -> String {
        let d = |d: DateTime| rsh_core::datetime::format(&d, "G", &rsh_core::culture::current());
        format!(
            "[Subject]\r\n  {}\r\n\r\n[Issuer]\r\n  {}\r\n\r\n[Serial Number]\r\n  {}\r\n\r\n[Not Before]\r\n  {}\r\n\r\n[Not After]\r\n  {}\r\n\r\n[Thumbprint]\r\n  {}\r\n",
            self.subject(),
            self.issuer(),
            self.serial(),
            d(self.not_before()),
            d(self.not_after()),
            self.thumbprint()
        )
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
impl Cert {
    fn key_size(&self) -> i32 {
        // SAFETY: reads the key description of the context.
        unsafe { CertGetPublicKeyLength(X509_ASN_ENCODING, &self.info().SubjectPublicKeyInfo) as i32 }
    }
}

pub fn store_certs(name: &str, machine: bool) -> std::io::Result<Vec<CertContext>> {
    let mut o = CertStoreRead::new();
    o.read_only();
    let st = if machine { o.open_local_machine(name)? } else { o.open_current_user(name)? };
    Ok(st.certs().collect())
}
use schannel::cert_store::CertStoreBuilder as CertStoreRead;
#[allow(unused)]
type AnyStore = CertStore;

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    match ty.strip_prefix("System.Security.Cryptography.X509Certificates.")? {
        "X509Certificate" | "X509Certificate2" => Some((|| {
            if let Some(c) = a.first().and_then(Cert::of) {
                return Ok(Value::native(c));
            }
            let data = match a.first() {
                Some(v @ Value::Array(_)) => bytes(sh, v)?,
                Some(p) => {
                    let p = sh.resolve_fs_path(&p.to_string_lossy());
                    match std::fs::read(&p) {
                        Ok(d) => d,
                        Err(e) => return net_err("System.Security.Cryptography.CryptographicException", os_text(&e)),
                    }
                }
                None => return net_err("System.Security.Cryptography.CryptographicException", "m_safeCertContext is an invalid handle."),
            };
            let pw = a.get(1).filter(|p| !p.is_null()).map(|p| p.as_native::<Secure>().map_or_else(|| p.to_string_lossy(), |x| x.reveal()));
            Cert::read(&data, pw.as_deref()).map(Value::native).or_else(|e| net_err("System.Security.Cryptography.CryptographicException", os_text(&e)))
        })()),
        _ => None,
    }
}

fn get_pfx(cx: &mut Cx) -> R<()> {
    let literal = cx.args.has("LiteralPath");
    let paths = if literal { cx.args.strs("LiteralPath") } else { cx.args.strs("FilePath") };
    let mut pw = cx.args.get("Password").and_then(|p| p.as_native::<Secure>()).map(|p| p.reveal());
    let mut missing = vec![];
    for p in &paths {
        let files: Vec<String> = cx.sh.expand_path(p, literal, true).unwrap_or_default().iter().map(|l| l.display()).filter(|f| std::path::Path::new(f).is_file()).collect();
        if files.is_empty() {
            missing.push(p.clone());
        }
        for f in files {
            let d = rsh_core::error::io(std::fs::read(&f), &f)?;
            let mut r = Cert::read(&d, pw.as_deref());
            if r.is_err() && pw.is_none() && !cx.switch("NoPromptForPassword") {
                if cx.sh.host.noninteractive {
                    return throw("System.Management.Automation.PSInvalidOperationException", "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.", "InvalidOperation", "InvalidOperation", Value::Null);
                }
                pw = cx.sh.host.read_secret("Enter password: ");
                r = Cert::read(&d, pw.as_deref());
            }
            match r {
                Ok(c) => cx.write(Value::native(c))?,
                Err(e) => cx.err("System.Security.Cryptography.CryptographicException", os_text(&e), "GetPfxCertificateUnknownCryptoError", "NotSpecified", Value::Null)?,
            }
        }
    }
    if !missing.is_empty() && missing.len() == paths.len() {
        return throw("System.IO.FileNotFoundException", "Command cannot find any of the specified files.", "GetPfxCertCommandNoneOfTheFilesFound", "ObjectNotFound", Value::Null);
    }
    for m in missing {
        cx.err("System.IO.FileNotFoundException", format!("File {m} was not found."), "GetPfxCertCommandFileNotFound", "ObjectNotFound", Value::Null)?;
    }
    Ok(())
}

pub fn crypto_error(e: &std::io::Error) -> Flow {
    let x = Value::native(Exception::new("System.Security.Cryptography.CryptographicException", &os_text(e)));
    Flow::Throw(Rc::new(ErrorRecord::from_exception(x, "CryptographicException", "NotSpecified", Value::Null)))
}

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("get-pfxcertificate", CmdletEntry::Proc(get_pfx))]);
}
