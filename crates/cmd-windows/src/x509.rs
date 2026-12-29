//! X.509 certificates, stores and collections over the Windows certificate API.

use rsh_core::culture;
use rsh_core::datetime::{self, DateTime, Kind, FILETIME_EPOCH};
use rsh_core::dotnet::text::Secure;
use rsh_core::format::{register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::members::{net_err, no_overload};
use rsh_core::script::ScriptBlock;
use rsh_core::types::{enum_int, enum_value, Ty};
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use windows::core::{Error, HSTRING, PCSTR, PCWSTR};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Security::Cryptography::*;

pub const NS: &str = "System.Security.Cryptography.X509Certificates.";
const CRYPTO: &str = "System.Security.Cryptography.CryptographicException";
const COMMANDS_NS: &str = "Microsoft.PowerShell.Commands.";

pub const EKU: &str = "2.5.29.37";
const KEY_USAGE: &str = "2.5.29.15";
const SAN: &str = "2.5.29.17";

type Win<T> = windows::core::Result<T>;

/// Turns a failed call into the exception .NET would throw.
pub fn check<T>(r: Win<T>) -> R<T> {
    r.or_else(|e| net_err(CRYPTO, e.message()))
}

// ---- encoded data --------------------------------------------------------------------

/// First element of DER data: tag, content and what follows.
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (tag, n) = (*b.first()?, *b.get(1)? as usize);
    let (len, at) = if n < 0x80 {
        (n, 2)
    } else {
        let k = n & 0x7f;
        if k == 0 || k > 4 {
            return None;
        }
        (b.get(2..2 + k)?.iter().fold(0usize, |a, x| a << 8 | *x as usize), 2 + k)
    };
    let end = at.checked_add(len)?;
    Some((tag, b.get(at..end)?, &b[end..]))
}

/// Elements of a sequence.
fn sequence(b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut o = Vec::new();
    let mut r = der(b).map_or(&[][..], |x| x.1);
    while let Some((t, c, rest)) = der(r) {
        o.push((t, c));
        r = rest;
    }
    o
}

fn oid_text(b: &[u8]) -> String {
    let mut o = String::new();
    let mut n = 0u64;
    for (i, x) in b.iter().enumerate() {
        n = n << 7 | (x & 0x7f) as u64;
        if x & 0x80 != 0 {
            continue;
        }
        if o.is_empty() && b[..i].iter().all(|x| x & 0x80 != 0) {
            let a = (n / 40).min(2);
            o = format!("{a}.{}", n - a * 40);
        } else {
            o.push_str(&format!(".{n}"));
        }
        n = 0;
    }
    o
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

fn hash(alg: BCRYPT_ALG_HANDLE, len: usize, data: &[u8]) -> Vec<u8> {
    let mut o = vec![0; len];
    let _ = unsafe { BCryptHash(alg, None, data, &mut o) };
    o
}

/// Name of an object identifier in the language of the system.
pub fn oid_name(oid: &str) -> Option<String> {
    let z = format!("{oid}\0");
    unsafe {
        let p = CryptFindOIDInfo(CRYPT_OID_INFO_OID_KEY, z.as_ptr() as _, 0);
        (!p.is_null() && !(*p).pwszName.is_null()).then(|| (*p).pwszName.to_string().unwrap_or_default()).filter(|s| !s.is_empty())
    }
}

fn oid(o: &str) -> Value {
    obj("System.Security.Cryptography.Oid", [("Value", Value::str(o)), ("FriendlyName", Value::opt_str(oid_name(o)))])
}

/// `ReadOnlyMemory<byte>`
struct Memory(Vec<u8>);
impl NativeObj for Memory {
    fn type_name(&self) -> Rc<str> {
        "System.ReadOnlyMemory`1[System.Byte]".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Length", "IsEmpty"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ToArray"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "length" => Some(Value::Int(self.0.len() as i32)),
            "isempty" => Some(Value::Bool(self.0.is_empty())),
            _ => None,
        }
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        (n.eq_ignore_ascii_case("ToArray") && a.is_empty()).then(|| Ok(Value::bytes(&self.0)))
    }
    fn to_str(&self) -> String {
        format!("System.ReadOnlyMemory<Byte>[{}]", self.0.len())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- extensions ------------------------------------------------------------------------

#[derive(Clone)]
pub struct Ext {
    pub oid: String,
    critical: bool,
    data: Vec<u8>,
}

impl Ext {
    fn class(&self) -> &'static str {
        match self.oid.as_str() {
            "2.5.29.10" | "2.5.29.19" => "X509BasicConstraintsExtension",
            "2.5.29.14" => "X509SubjectKeyIdentifierExtension",
            KEY_USAGE => "X509KeyUsageExtension",
            SAN => "X509SubjectAlternativeNameExtension",
            "2.5.29.35" => "X509AuthorityKeyIdentifierExtension",
            EKU => "X509EnhancedKeyUsageExtension",
            "1.3.6.1.5.5.7.1.1" => "X509AuthorityInformationAccessExtension",
            _ => "X509Extension",
        }
    }
    fn own(&self) -> &'static [&'static str] {
        match self.class() {
            "X509BasicConstraintsExtension" => &["CertificateAuthority", "HasPathLengthConstraint", "PathLengthConstraint"],
            "X509SubjectKeyIdentifierExtension" => &["SubjectKeyIdentifier", "SubjectKeyIdentifierBytes"],
            "X509KeyUsageExtension" => &["KeyUsages"],
            "X509AuthorityKeyIdentifierExtension" => &["KeyIdentifier", "NamedIssuer", "RawIssuer", "SerialNumber"],
            "X509EnhancedKeyUsageExtension" => &["EnhancedKeyUsages"],
            _ => &[],
        }
    }
    fn usages(&self) -> Vec<String> {
        sequence(&self.data).iter().filter(|x| x.0 == 6).map(|x| oid_text(x.1)).collect()
    }
    fn key_usage(&self) -> u32 {
        let b = der(&self.data).map_or(&[][..], |x| x.1);
        *b.get(1).unwrap_or(&0) as u32 | (*b.get(2).unwrap_or(&0) as u32) << 8
    }
    /// Names of one kind in an alternative name list.
    fn names(&self, tag: u8) -> Vec<&[u8]> {
        sequence(&self.data).into_iter().filter(|x| x.0 == tag).map(|x| x.1).collect()
    }
    /// Addresses of one access method (OCSP or issuer certificates).
    fn uris(&self, method: &str) -> Vec<Value> {
        let whole = sequence(&self.data);
        let mut o = Vec::new();
        for (_, c) in whole {
            if let Some((6, id, rest)) = der(c) {
                if let Some((0x86, uri, _)) = der(rest).filter(|_| oid_text(id) == method) {
                    o.push(Value::string(String::from_utf8_lossy(uri).into_owned()));
                }
            }
        }
        o
    }
    fn format(&self, lines: bool) -> String {
        let (id, f) = (format!("{}\0", self.oid), if lines { CRYPT_FORMAT_STR_MULTI_LINE } else { 0 });
        let mut n = 0;
        unsafe {
            let r = CryptFormatObject(X509_ASN_ENCODING, 0, f, None, PCSTR(id.as_ptr()), &self.data, None, &mut n);
            if r.is_err() {
                return hex(&self.data);
            }
            let mut b = vec![0u16; n as usize / 2 + 1];
            let _ = CryptFormatObject(X509_ASN_ENCODING, 0, f, None, PCSTR(id.as_ptr()), &self.data, Some(b.as_mut_ptr() as _), &mut n);
            text(&b)
        }
    }
}

fn text(b: &[u16]) -> String {
    String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())])
}

impl NativeObj for Ext {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}{}", self.class()).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut t = vec![self.type_name()];
        if self.class() != "X509Extension" {
            t.push(format!("{NS}X509Extension").into());
        }
        t.extend(["System.Security.Cryptography.AsnEncodedData".into(), "System.Object".into()]);
        t
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.own().iter().chain(&["Critical", "Oid", "RawData"]).map(|p| Rc::from(*p)).collect()
    }
    fn methods(&self) -> &'static [&'static str] {
        match self.class() {
            "X509SubjectAlternativeNameExtension" => &["CopyFrom", "EnumerateDnsNames", "EnumerateIPAddresses", "Format"],
            "X509AuthorityInformationAccessExtension" => &["CopyFrom", "EnumerateCAIssuersUris", "EnumerateOcspUris", "EnumerateUris", "Format"],
            _ => &["CopyFrom", "Format"],
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let l = n.to_ascii_lowercase();
        match l.as_str() {
            "critical" => return Some(Value::Bool(self.critical)),
            "oid" => return Some(oid(&self.oid)),
            "rawdata" => return Some(Value::bytes(&self.data)),
            _ if !self.own().iter().any(|p| p.eq_ignore_ascii_case(n)) => return None,
            _ => {}
        }
        let body = der(&self.data).map_or(&[][..], |x| x.1);
        let items = sequence(&self.data);
        let number = items.iter().find(|x| x.0 == 2).map(|x| x.1.iter().fold(0i32, |a, b| a << 8 | *b as i32));
        let part = |tag: u8| items.iter().find(|x| x.0 == tag).map(|x| x.1);
        Some(match l.as_str() {
            "certificateauthority" => Value::Bool(part(1).is_some_and(|b| b.first().is_some_and(|x| *x != 0))),
            "haspathlengthconstraint" => Value::Bool(number.is_some()),
            "pathlengthconstraint" => Value::Int(number.unwrap_or(0)),
            "subjectkeyidentifier" => Value::string(hex(body)),
            "subjectkeyidentifierbytes" => Value::native(Memory(body.to_vec())),
            "keyusages" => enum_int(&format!("{NS}X509KeyUsageFlags"), self.key_usage() as i64),
            "keyidentifier" => part(0x80).map_or(Value::Null, |b| Value::native(Memory(b.to_vec()))),
            "rawissuer" => part(0xa1).map_or(Value::Null, |b| Value::native(Memory(b.to_vec()))),
            "serialnumber" => part(0x82).map_or(Value::Null, |b| Value::native(Memory(b.to_vec()))),
            "enhancedkeyusages" => Value::native(List { class: "System.Security.Cryptography.OidCollection", items: self.usages().iter().map(|o| oid(o)).collect() }),
            _ => Value::Null,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let list = |v: Vec<Value>| Some(Ok(Value::typed_array(Ty::String, v)));
        match (n.to_ascii_lowercase().as_str(), a) {
            ("format", [m]) => Some(Ok(Value::string(self.format(m.truthy())))),
            ("enumeratednsnames", []) if self.oid == SAN => list(self.names(0x82).iter().map(|b| Value::string(String::from_utf8_lossy(b).into_owned())).collect()),
            ("enumerateipaddresses", []) if self.oid == SAN => list(self.names(0x87).iter().filter_map(|b| address(b)).collect()),
            ("enumerateocspuris", []) => list(self.uris("1.3.6.1.5.5.7.48.1")),
            ("enumeratecaissuersuris", []) => list(self.uris("1.3.6.1.5.5.7.48.2")),
            ("enumerateuris", [m]) => list(self.uris(&m.to_str())),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn address(b: &[u8]) -> Option<Value> {
    let ip: std::net::IpAddr = match b.len() {
        4 => <[u8; 4]>::try_from(b).ok()?.into(),
        16 => <[u8; 16]>::try_from(b).ok()?.into(),
        _ => return None,
    };
    rsh_core::dotnet::parse_native("System.Net.IPAddress", &ip.to_string()).or(Some(Value::string(ip.to_string())))
}

/// Collections whose items are found by number or identifier.
struct List {
    class: &'static str,
    items: Vec<Value>,
}
impl NativeObj for List {
    fn type_name(&self) -> Rc<str> {
        self.class.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Count", "IsSynchronized", "SyncRoot"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "count" => Some(Value::Int(self.items.len() as i32)),
            "issynchronized" => Some(Value::Bool(false)),
            _ => None,
        }
    }
    fn index(&self, i: &Value) -> Option<Value> {
        if let Value::Str(s) = i {
            // Extensions are found by the identifier or name of their type.
            let same = |o: &Value| match o {
                Value::Obj(o) => ["Value", "FriendlyName"].iter().any(|p| o.note(p).is_some_and(|x| eq_ci(&x.to_str(), s))),
                _ => false,
            };
            return Some(self.items.iter().find(|x| x.as_native::<Ext>().map_or_else(|| same(x), |e| same(&oid(&e.oid)))).cloned().unwrap_or(Value::Null));
        }
        let n = i.as_i64()?;
        usize::try_from(if n < 0 { n + self.items.len() as i64 } else { n }).ok().and_then(|n| self.items.get(n)).cloned()
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- certificate -------------------------------------------------------------------------

/// `X509Certificate2`
pub struct Cert(*const CERT_CONTEXT);

impl Clone for Cert {
    fn clone(&self) -> Cert {
        Cert(unsafe { CertDuplicateCertificateContext(Some(self.0)) })
    }
}
impl Drop for Cert {
    fn drop(&mut self) {
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}

impl Cert {
    /// Takes over a context the caller owns.
    pub unsafe fn own(p: *const CERT_CONTEXT) -> Option<Cert> {
        (!p.is_null()).then_some(Cert(p))
    }
    /// The certificate behind an object of this or another library.
    pub fn of(v: &Value) -> Option<Cert> {
        if let Some(c) = v.as_native::<Cert>() {
            return Some(c.clone());
        }
        let Value::Native(n) = v.unwrap_base() else { return None };
        if !n.type_name().starts_with(NS) {
            return None;
        }
        let p = n.get("Handle")?.as_i64().filter(|p| *p != 0)?;
        Some(Cert(unsafe { CertDuplicateCertificateContext(Some(p as *const CERT_CONTEXT)) }))
    }
    pub fn ptr(&self) -> *const CERT_CONTEXT {
        self.0
    }
    fn info(&self) -> &CERT_INFO {
        unsafe { &*(*self.0).pCertInfo }
    }
    fn raw(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts((*self.0).pbCertEncoded, (*self.0).cbCertEncoded as usize) }
    }
    /// A stored property. The buffer is aligned for structures.
    pub fn prop(&self, id: u32) -> Option<(Vec<u64>, usize)> {
        let mut n = 0;
        unsafe {
            CertGetCertificateContextProperty(self.0, id, None, &mut n).ok()?;
            let mut b = vec![0u64; n as usize / 8 + 1];
            CertGetCertificateContextProperty(self.0, id, Some(b.as_mut_ptr() as _), &mut n).ok()?;
            Some((b, n as usize))
        }
    }
    pub fn has(&self, id: u32) -> bool {
        unsafe { CertGetCertificateContextProperty(self.0, id, None, &mut 0).is_ok() }
    }
    pub fn thumbprint(&self) -> String {
        match self.prop(CERT_SHA1_HASH_PROP_ID) {
            Some((b, n)) => hex(unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u8, n) }),
            None => String::new(),
        }
    }
    pub fn has_key(&self) -> bool {
        [CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_CONTEXT_PROP_ID, CERT_NCRYPT_KEY_HANDLE_PROP_ID].iter().any(|p| self.has(*p))
    }
    fn friendly_name(&self) -> String {
        self.prop(CERT_FRIENDLY_NAME_PROP_ID).map_or_else(String::new, |(b, n)| text(unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u16, n / 2) }))
    }
    fn name_text(b: &CRYPT_INTEGER_BLOB, reverse: bool) -> String {
        let f = CERT_STRING_TYPE(CERT_X500_NAME_STR.0 | if reverse { CERT_NAME_STR_REVERSE_FLAG } else { 0 });
        unsafe {
            let mut o = vec![0u16; CertNameToStrW(X509_ASN_ENCODING, b, f, None) as usize];
            CertNameToStrW(X509_ASN_ENCODING, b, f, Some(&mut o));
            text(&o)
        }
    }
    pub fn subject(&self) -> String {
        Cert::name_text(&self.info().Subject, true)
    }
    pub fn issuer(&self) -> String {
        Cert::name_text(&self.info().Issuer, true)
    }
    /// A name by its kind: simple, mail, UPN, DNS or address.
    fn name(&self, kind: u32, issuer: bool) -> String {
        let mut b = vec![0u16; 2048];
        unsafe { CertGetNameStringW(self.0, kind, if issuer { CERT_NAME_ISSUER_FLAG } else { 0 }, None, Some(&mut b)) };
        text(&b)
    }
    fn serial(&self) -> Vec<u8> {
        let s = &self.info().SerialNumber;
        let mut v = unsafe { std::slice::from_raw_parts(s.pbData, s.cbData as usize) }.to_vec();
        v.reverse();
        v
    }
    fn date(f: FILETIME) -> DateTime {
        DateTime::new(((f.dwHighDateTime as i64) << 32 | f.dwLowDateTime as i64) + FILETIME_EPOCH, Kind::Utc).to_local()
    }
    pub fn not_after(&self) -> DateTime {
        Cert::date(self.info().NotAfter)
    }
    fn algorithm(a: &CRYPT_ALGORITHM_IDENTIFIER) -> (String, Vec<u8>) {
        let p = &a.Parameters;
        let d = if p.pbData.is_null() { vec![] } else { unsafe { std::slice::from_raw_parts(p.pbData, p.cbData as usize) }.to_vec() };
        (unsafe { a.pszObjId.to_string() }.unwrap_or_default(), d)
    }
    fn public_key(&self) -> (String, Vec<u8>, Vec<u8>) {
        let k = &self.info().SubjectPublicKeyInfo;
        let (o, p) = Cert::algorithm(&k.Algorithm);
        (o, unsafe { std::slice::from_raw_parts(k.PublicKey.pbData, k.PublicKey.cbData as usize) }.to_vec(), p)
    }
    fn key_size(&self) -> i32 {
        unsafe { CertGetPublicKeyLength(X509_ASN_ENCODING, &self.info().SubjectPublicKeyInfo) as i32 }
    }
    pub fn extensions(&self) -> Vec<Ext> {
        let i = self.info();
        if i.cExtension == 0 {
            return vec![];
        }
        unsafe { std::slice::from_raw_parts(i.rgExtension, i.cExtension as usize) }
            .iter()
            .map(|e| Ext {
                oid: unsafe { e.pszObjId.to_string() }.unwrap_or_default(),
                critical: e.fCritical.as_bool(),
                data: if e.Value.pbData.is_null() { vec![] } else { unsafe { std::slice::from_raw_parts(e.Value.pbData, e.Value.cbData as usize) }.to_vec() },
            })
            .collect()
    }
    fn ext(&self, oid: &str) -> Option<Ext> {
        self.extensions().into_iter().find(|e| e.oid == oid)
    }
    /// Purposes the certificate is issued for.
    pub fn usages(&self) -> Vec<String> {
        self.ext(EKU).map(|e| e.usages()).unwrap_or_default()
    }
    pub fn key_usage(&self) -> u32 {
        self.ext(KEY_USAGE).map_or(0, |e| e.key_usage())
    }
    /// Host names as they are stored and with their national characters.
    pub fn dns_names(&self) -> Vec<(String, String)> {
        let mut o: Vec<(String, String)> = Vec::new();
        let mut add = |n: String| {
            let u = unicode(&n);
            if !o.iter().any(|x| x.1.to_lowercase() == u.to_lowercase()) {
                o.push((n, u));
            }
        };
        let s = self.subject();
        if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("CN=")) && !s.contains(',') {
            add(s[3..].to_string());
        }
        if let Some(e) = self.ext(SAN) {
            e.names(0x82).iter().for_each(|b| add(String::from_utf8_lossy(b).into_owned()));
        }
        o
    }

    /// Builds the chain and checks it the way .NET's `Verify` does.
    fn verify(&self) -> bool {
        unsafe {
            let p = CERT_CHAIN_PARA { cbSize: size_of::<CERT_CHAIN_PARA>() as u32, ..Default::default() };
            let mut c = std::ptr::null_mut();
            if CertGetCertificateChain(None, self.0, None, None, &p, CERT_CHAIN_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, None, &mut c).is_err() {
                return false;
            }
            let q = CERT_CHAIN_POLICY_PARA { cbSize: size_of::<CERT_CHAIN_POLICY_PARA>() as u32, ..Default::default() };
            let mut st = CERT_CHAIN_POLICY_STATUS { cbSize: size_of::<CERT_CHAIN_POLICY_STATUS>() as u32, ..Default::default() };
            let ok = CertVerifyCertificateChainPolicy(CERT_CHAIN_POLICY_BASE, c, &q, &mut st).as_bool() && st.dwError == 0;
            CertFreeCertificateChain(c);
            ok
        }
    }

    fn matches_host(&self, host: &str, wild: bool, common: bool) -> bool {
        let fits = |n: &str| eq_ci(n, host) || wild && n.strip_prefix("*.").is_some_and(|r| host.split_once('.').is_some_and(|h| eq_ci(h.1, r)));
        match self.ext(SAN).map(|e| e.names(0x82).iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect::<Vec<_>>()) {
            Some(n) if !n.is_empty() => n.iter().any(|n| fits(n)),
            _ => common && fits(&self.name(CERT_NAME_SIMPLE_DISPLAY_TYPE, false)),
        }
    }

    pub fn pem(&self) -> String {
        let b = rsh_core::dotnet::statics::base64(self.raw());
        let l: Vec<&str> = b.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
        format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----", l.join("\n"))
    }

    fn set_text_prop(&self, id: u32, t: &str) -> R<()> {
        let mut w: Vec<u16> = t.encode_utf16().chain([0]).collect();
        let b = CRYPT_INTEGER_BLOB { cbData: w.len() as u32 * 2, pbData: w.as_mut_ptr() as _ };
        check(unsafe { CertSetCertificateContextProperty(self.0, id, 0, (!t.is_empty()).then_some(&b as *const _ as _)) })
    }
    /// Properties that count by being there.
    fn set_flag(&self, id: u32, on: bool) -> R<()> {
        let b = CRYPT_INTEGER_BLOB::default();
        check(unsafe { CertSetCertificateContextProperty(self.0, id, 0, on.then_some(&b as *const _ as _)) })
    }

    fn describe(&self, verbose: bool) -> String {
        let when = |d: DateTime| datetime::format(&d, "G", &culture::current());
        let i = self.info();
        let mut o = String::new();
        let mut part = |h: &str, l: Vec<String>| {
            o.push_str(&format!("[{h}]\r\n"));
            l.iter().for_each(|l| o.push_str(&format!("  {l}\r\n")));
            o.push_str("\r\n");
        };
        let who = |issuer: bool, full: String| {
            let mut l = vec![full];
            if verbose {
                for (label, kind) in [("Simple Name", CERT_NAME_SIMPLE_DISPLAY_TYPE), ("Email Name", CERT_NAME_EMAIL_TYPE), ("UPN Name", CERT_NAME_UPN_TYPE), ("DNS Name", CERT_NAME_DNS_TYPE)] {
                    let n = self.name(kind, issuer);
                    if !n.is_empty() {
                        l.push(format!("{label}: {n}"));
                    }
                }
            }
            l
        };
        if verbose {
            part("Version", vec![format!("V{}", i.dwVersion + 1)]);
        }
        part("Subject", who(false, self.subject()));
        part("Issuer", who(true, self.issuer()));
        part("Serial Number", vec![hex(&self.serial())]);
        part("Not Before", vec![when(Cert::date(i.NotBefore))]);
        part("Not After", vec![when(self.not_after())]);
        part("Thumbprint", vec![self.thumbprint()]);
        if !verbose {
            o.truncate(o.len() - 2);
            return o;
        }
        let named = |o: &str| format!("{}({o})", oid_name(o).unwrap_or_default());
        part("Signature Algorithm", vec![named(&Cert::algorithm(&i.SignatureAlgorithm).0)]);
        let (k, blob, par) = self.public_key();
        let spaced = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ");
        // .NET knows the length of RSA and DSA keys only.
        let size = if matches!(&*k, RSA | DSA) { self.key_size().to_string() } else { String::new() };
        part("Public Key", vec![format!("Algorithm: {}", oid_name(&k).unwrap_or(k)), format!("Length: {size}"), format!("Key Blob: {}", spaced(&blob)), format!("Parameters: {}", spaced(&par))]);
        o.push_str("[Extensions]\r\n");
        for e in self.extensions() {
            // The formatted text ends its last line itself.
            o.push_str(&format!("* {}:\r\n  {}\r\n", named(&e.oid), e.format(true)));
        }
        o
    }

    /// Certificate files, PEM text, signed messages and key stores.
    pub fn load(data: &[u8], pw: Option<&str>, flags: i64) -> Win<Vec<Cert>> {
        let mut raw = data.to_vec();
        let blob = CRYPT_INTEGER_BLOB { cbData: raw.len() as u32, pbData: raw.as_mut_ptr() };
        let (mut kind, mut store, mut ctx) = (CERT_QUERY_CONTENT_TYPE::default(), HCERTSTORE::default(), std::ptr::null_mut::<c_void>());
        unsafe {
            CryptQueryObject(CERT_QUERY_OBJECT_BLOB, &blob as *const _ as _, CERT_QUERY_CONTENT_FLAG_ALL, CERT_QUERY_FORMAT_FLAG_ALL, 0, None, Some(&mut kind), None, Some(&mut store), None, Some(&mut ctx))?;
            if kind == CERT_QUERY_CONTENT_CERT {
                let _ = CertCloseStore(Some(store), 0);
                return Ok(Cert::own(ctx as _).into_iter().collect());
            }
            if kind == CERT_QUERY_CONTENT_PFX || kind == CERT_QUERY_CONTENT_PFX_AND_LOAD {
                let has = |b: i64| flags & b != 0;
                let mut f = if has(4) { CRYPT_EXPORTABLE.0 } else { 0 };
                if has(2) {
                    f |= CRYPT_MACHINE_KEYSET.0;
                }
                if has(1) {
                    f |= CRYPT_USER_KEYSET.0;
                }
                // Keys stay in memory unless the caller wants to keep them.
                if !has(16) {
                    f |= PKCS12_NO_PERSIST_KEY.0;
                }
                store = PFXImportCertStore(&blob, &HSTRING::from(pw.unwrap_or("")), CRYPT_KEY_FLAGS(f))?;
            } else if !ctx.is_null() {
                return Err(Error::from_hresult(windows::Win32::Foundation::CRYPT_E_NO_MATCH));
            }
            let mut o: Vec<Cert> = Vec::new();
            let mut p: *const CERT_CONTEXT = std::ptr::null();
            loop {
                p = CertEnumCertificatesInStore(store, (!p.is_null()).then_some(p));
                if p.is_null() {
                    break;
                }
                o.push(Cert(CertDuplicateCertificateContext(Some(p))));
            }
            let _ = CertCloseStore(Some(store), 0);
            Ok(o)
        }
    }

    pub fn export(certs: &[Cert], pfx: bool, pw: &str) -> Win<Vec<u8>> {
        unsafe {
            let mem = Store::memory()?;
            for c in certs {
                CertAddCertificateContextToStore(Some(mem.0), c.0, CERT_STORE_ADD_ALWAYS, None)?;
            }
            let mut b = CRYPT_INTEGER_BLOB::default();
            let pw = HSTRING::from(pw);
            let put = |b: &mut CRYPT_INTEGER_BLOB| {
                if pfx {
                    PFXExportCertStoreEx(mem.0, b, &pw, std::ptr::null(), EXPORT_PRIVATE_KEYS | REPORT_NOT_ABLE_TO_EXPORT_PRIVATE_KEY)
                } else {
                    CertSaveStore(mem.0, X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, CERT_STORE_SAVE_AS_PKCS7, CERT_STORE_SAVE_TO_MEMORY, b as *mut _ as _, 0)
                }
            };
            put(&mut b)?;
            let mut v = vec![0u8; b.cbData as usize];
            b.pbData = v.as_mut_ptr();
            put(&mut b)?;
            v.truncate(b.cbData as usize);
            Ok(v)
        }
    }
}

fn unicode(n: &str) -> String {
    if !n.to_ascii_lowercase().contains("xn--") {
        return n.to_string();
    }
    let w: Vec<u16> = n.encode_utf16().collect();
    let mut b = vec![0u16; 1024];
    let k = unsafe { windows::Win32::Globalization::IdnToUnicode(0, &w, Some(&mut b)) };
    if k > 0 { String::from_utf16_lossy(&b[..k as usize]) } else { n.to_string() }
}

fn password(v: Option<&Value>) -> Option<String> {
    let v = v.filter(|v| !v.is_null())?;
    Some(v.as_native::<Secure>().map_or_else(|| v.to_string_lossy(), |s| s.reveal()))
}

/// Number behind an enum value, a number or a name.
pub fn number(ty: &str, v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| enum_value(&format!("{NS}{ty}"), &v.to_str()).as_i64())
}

fn dn(raw: &CRYPT_INTEGER_BLOB) -> Value {
    let b = unsafe { std::slice::from_raw_parts(raw.pbData, raw.cbData as usize) };
    obj(&format!("{NS}X500DistinguishedName"), [("Name", Value::string(Cert::name_text(raw, true))), ("Oid", obj("System.Security.Cryptography.Oid", [("Value", Value::Null), ("FriendlyName", Value::Null)])), ("RawData", Value::bytes(b))])
}

fn key_object(class: &str, alg: &str, bits: i32) -> Value {
    let sizes = obj("System.Security.Cryptography.KeySizes", [("MinSize", Value::Int(512)), ("MaxSize", Value::Int(16384)), ("SkipSize", Value::Int(64))]);
    obj(
        &format!("System.Security.Cryptography.{class}"),
        [("LegalKeySizes", Value::array(vec![sizes])), ("KeyExchangeAlgorithm", Value::str(alg)), ("SignatureAlgorithm", Value::str(alg)), ("KeySize", Value::Int(bits))],
    )
}

/// Key of the old signature algorithm, as the older .NET class shows it.
fn dsa_key(bits: i32) -> Value {
    let sizes = obj("System.Security.Cryptography.KeySizes", [("MinSize", Value::Int(512)), ("MaxSize", Value::Int(1024)), ("SkipSize", Value::Int(64))]);
    obj(
        "System.Security.Cryptography.DSACryptoServiceProvider",
        [
            ("KeySize", Value::Int(bits)),
            ("LegalKeySizes", Value::array(vec![sizes])),
            ("PersistKeyInCsp", Value::Bool(false)),
            ("PublicOnly", Value::Bool(true)),
            ("KeyExchangeAlgorithm", Value::Null),
            ("SignatureAlgorithm", Value::str("http://www.w3.org/2000/09/xmldsig#dsa-sha1")),
        ],
    )
}

const RSA: &str = "1.2.840.113549.1.1.1";
const DSA: &str = "1.2.840.10040.4.1";

const PROPS: &[(&str, &str)] = &[
    ("Archived", "bool"),
    ("Extensions", "System.Security.Cryptography.X509Certificates.X509ExtensionCollection"),
    ("FriendlyName", "string"),
    ("HasPrivateKey", "bool"),
    ("PrivateKey", "System.Security.Cryptography.AsymmetricAlgorithm"),
    ("IssuerName", "X500DistinguishedName"),
    ("NotAfter", "datetime"),
    ("NotBefore", "datetime"),
    ("PublicKey", "System.Security.Cryptography.X509Certificates.PublicKey"),
    ("RawData", "byte[]"),
    ("RawDataMemory", "System.ReadOnlyMemory[byte]"),
    ("SerialNumber", "string"),
    ("SignatureAlgorithm", "System.Security.Cryptography.Oid"),
    ("SubjectName", "X500DistinguishedName"),
    ("Thumbprint", "string"),
    ("Version", "int"),
    ("Handle", "System.IntPtr"),
    ("Issuer", "string"),
    ("Subject", "string"),
    ("SerialNumberBytes", "System.ReadOnlyMemory[byte]"),
];

const METHODS: &[(&str, &str)] = &[
    ("Dispose", "void Dispose(), void IDisposable.Dispose()"),
    ("Equals", "bool Equals(System.Object obj), bool Equals(X509Certificate other)"),
    ("Export", "byte[] Export(System.Security.Cryptography.X509Certificates.X509ContentType contentType), byte[] Export(System.Security.Cryptography.X509Certificates.X509ContentType contentType, string password), byte[] Export(System.Security.Cryptography.X509Certificates.X509ContentType contentType, securestring password)"),
    ("ExportCertificatePem", "string ExportCertificatePem()"),
    ("ExportPkcs12", "byte[] ExportPkcs12(System.Security.Cryptography.X509Certificates.Pkcs12ExportPbeParameters exportParameters, string password)"),
    ("GetCertHash", "byte[] GetCertHash(), byte[] GetCertHash(System.Security.Cryptography.HashAlgorithmName hashAlgorithm)"),
    ("GetCertHashString", "string GetCertHashString(), string GetCertHashString(System.Security.Cryptography.HashAlgorithmName hashAlgorithm)"),
    ("GetEffectiveDateString", "string GetEffectiveDateString()"),
    ("GetExpirationDateString", "string GetExpirationDateString()"),
    ("GetFormat", "string GetFormat()"),
    ("GetHashCode", "int GetHashCode()"),
    ("GetIssuerName", "string GetIssuerName()"),
    ("GetKeyAlgorithm", "string GetKeyAlgorithm()"),
    ("GetKeyAlgorithmParameters", "byte[] GetKeyAlgorithmParameters()"),
    ("GetKeyAlgorithmParametersString", "string GetKeyAlgorithmParametersString()"),
    ("GetName", "string GetName()"),
    ("GetNameInfo", "string GetNameInfo(System.Security.Cryptography.X509Certificates.X509NameType nameType, bool forIssuer)"),
    ("GetPublicKey", "byte[] GetPublicKey()"),
    ("GetPublicKeyString", "string GetPublicKeyString()"),
    ("GetRawCertData", "byte[] GetRawCertData()"),
    ("GetRawCertDataString", "string GetRawCertDataString()"),
    ("GetSerialNumber", "byte[] GetSerialNumber()"),
    ("GetSerialNumberString", "string GetSerialNumberString()"),
    ("GetType", "type GetType()"),
    ("MatchesHostname", "bool MatchesHostname(string hostname, bool allowWildcards = True, bool allowCommonName = True)"),
    ("Reset", "void Reset()"),
    ("ToString", "string ToString(), string ToString(bool verbose)"),
    ("Verify", "bool Verify()"),
];

impl NativeObj for Cert {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}X509Certificate2").into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), format!("{NS}X509Certificate").into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        PROPS.iter().map(|p| Rc::from(p.0)).collect()
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let mut v: Vec<(String, &'static str, String)> = METHODS.iter().map(|m| (m.0.to_string(), "Method", m.1.to_string())).collect();
        v.extend(PROPS.iter().map(|(n, t)| {
            let set = if matches!(*n, "Archived" | "FriendlyName" | "PrivateKey") { "set;" } else { "" };
            (n.to_string(), "Property", format!("{t} {n} {{get;{set}}}"))
        }));
        Some(v)
    }
    fn methods(&self) -> &'static [&'static str] {
        &[
            "Dispose", "Export", "ExportCertificatePem", "ExportPkcs12", "GetCertHash", "GetCertHashString", "GetEffectiveDateString", "GetExpirationDateString", "GetFormat", "GetIssuerName", "GetKeyAlgorithm",
            "GetKeyAlgorithmParameters", "GetKeyAlgorithmParametersString", "GetName", "GetNameInfo", "GetPublicKey", "GetPublicKeyString", "GetRawCertData", "GetRawCertDataString", "GetSerialNumber",
            "GetSerialNumberString", "MatchesHostname", "Reset", "Verify",
        ]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let i = self.info();
        Some(match n.to_ascii_lowercase().as_str() {
            "archived" => Value::Bool(self.has(CERT_ARCHIVED_PROP_ID)),
            "extensions" => Value::native(List { class: "System.Security.Cryptography.X509Certificates.X509ExtensionCollection", items: self.extensions().into_iter().map(Value::native).collect() }),
            "friendlyname" => Value::string(self.friendly_name()),
            "hasprivatekey" => Value::Bool(self.has_key()),
            "privatekey" => {
                if self.has_key() && self.public_key().0 == RSA { key_object("RSACng", "RSA", self.key_size()) } else { Value::Null }
            }
            "issuername" => dn(&i.Issuer),
            "subjectname" => dn(&i.Subject),
            "notafter" => Value::Date(self.not_after()),
            "notbefore" => Value::Date(Cert::date(i.NotBefore)),
            "publickey" => {
                let (o, k, p) = self.public_key();
                let part = |b: &[u8]| obj("System.Security.Cryptography.AsnEncodedData", [("Oid", oid(&o)), ("RawData", Value::bytes(b))]);
                let key = match &*o {
                    RSA => key_object("RSABCrypt", "RSA", self.key_size()),
                    DSA => dsa_key(self.key_size()),
                    _ => Value::Null,
                };
                obj(&format!("{NS}PublicKey"), [("EncodedKeyValue", part(&k)), ("EncodedParameters", part(&p)), ("Key", key), ("Oid", oid(&o))])
            }
            "rawdata" => Value::bytes(self.raw()),
            "rawdatamemory" => Value::native(Memory(self.raw().to_vec())),
            "serialnumber" => Value::string(hex(&self.serial())),
            "serialnumberbytes" => Value::native(Memory(self.serial())),
            "signaturealgorithm" => oid(&Cert::algorithm(&i.SignatureAlgorithm).0),
            "thumbprint" => Value::string(self.thumbprint()),
            "version" => Value::Int(i.dwVersion as i32 + 1),
            "handle" => Value::Long(self.0 as i64),
            "issuer" => Value::string(self.issuer()),
            "subject" => Value::string(self.subject()),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        match n.to_ascii_lowercase().as_str() {
            "friendlyname" => Some(self.set_text_prop(CERT_FRIENDLY_NAME_PROP_ID, &v.to_str())),
            "archived" => Some(self.set_flag(CERT_ARCHIVED_PROP_ID, v.truthy())),
            _ => None,
        }
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let when = |d: DateTime| Value::string(datetime::format(&d, "G", &culture::current()));
        let digest = |a: &Value| -> R<Vec<u8>> {
            let (h, len) = match a.to_str().to_ascii_uppercase().as_str() {
                "MD5" => (BCRYPT_MD5_ALG_HANDLE, 16),
                "SHA1" => (BCRYPT_SHA1_ALG_HANDLE, 20),
                "SHA256" => (BCRYPT_SHA256_ALG_HANDLE, 32),
                "SHA384" => (BCRYPT_SHA384_ALG_HANDLE, 48),
                "SHA512" => (BCRYPT_SHA512_ALG_HANDLE, 64),
                x => return net_err(CRYPTO, format!("'{x}' is not a known hash algorithm.")),
            };
            Ok(hash(h, len, self.raw()))
        };
        let sha1 = || hash(BCRYPT_SHA1_ALG_HANDLE, 20, self.raw());
        let r = (|| {
            Ok(match (n.to_ascii_lowercase().as_str(), a) {
                ("tostring", []) => Value::string(self.describe(false)),
                ("tostring", [v]) => Value::string(self.describe(v.truthy())),
                ("getcerthash", []) => Value::bytes(&sha1()),
                ("getcerthash", [h]) => Value::bytes(&digest(h)?),
                ("getcerthashstring", []) => Value::string(self.thumbprint()),
                ("getcerthashstring", [h]) => Value::string(hex(&digest(h)?)),
                ("getserialnumberstring", []) => Value::string(hex(&self.serial())),
                ("getserialnumber", []) => Value::bytes(&self.serial().into_iter().rev().collect::<Vec<u8>>()),
                ("geteffectivedatestring", []) => when(Cert::date(self.info().NotBefore)),
                ("getexpirationdatestring", []) => when(self.not_after()),
                ("getformat", []) => Value::str("X509"),
                ("getname", []) => Value::string(Cert::name_text(&self.info().Subject, false)),
                ("getissuername", []) => Value::string(Cert::name_text(&self.info().Issuer, false)),
                ("getkeyalgorithm", []) => Value::string(self.public_key().0),
                ("getkeyalgorithmparameters", []) => Value::bytes(&self.public_key().2),
                ("getkeyalgorithmparametersstring", []) => Value::string(hex(&self.public_key().2)),
                ("getpublickey", []) => Value::bytes(&self.public_key().1),
                ("getpublickeystring", []) => Value::string(hex(&self.public_key().1)),
                ("getrawcertdata", []) => Value::bytes(self.raw()),
                ("getrawcertdatastring", []) => Value::string(hex(self.raw())),
                ("getnameinfo", [k, issuer]) => {
                    let kind = match number("X509NameType", k) {
                        Some(0) => CERT_NAME_SIMPLE_DISPLAY_TYPE,
                        Some(1) => CERT_NAME_EMAIL_TYPE,
                        Some(2) => CERT_NAME_UPN_TYPE,
                        Some(5) => CERT_NAME_URL_TYPE,
                        _ => CERT_NAME_DNS_TYPE,
                    };
                    Value::string(self.name(kind, issuer.truthy()))
                }
                ("verify", []) => Value::Bool(self.verify()),
                ("matcheshostname", [h, rest @ ..]) => Value::Bool(self.matches_host(&h.to_str(), rest.first().is_none_or(|v| v.truthy()), rest.get(1).is_none_or(|v| v.truthy()))),
                ("exportcertificatepem", []) => Value::string(self.pem()),
                ("export", [k, rest @ ..]) if rest.len() < 2 => match number("X509ContentType", k) {
                    Some(1) => Value::bytes(self.raw()),
                    Some(3) => Value::bytes(&check(Cert::export(std::slice::from_ref(self), true, &password(rest.first()).unwrap_or_default()))?),
                    Some(5) => Value::bytes(&check(Cert::export(std::slice::from_ref(self), false, ""))?),
                    _ => return net_err(CRYPTO, "Invalid content type."),
                },
                ("exportpkcs12", [_, pw]) => Value::bytes(&check(Cert::export(std::slice::from_ref(self), true, &password(Some(pw)).unwrap_or_default()))?),
                ("dispose" | "reset", []) => Value::Empty,
                ("equals", [o]) => Value::Bool(Cert::of(o).is_some_and(|c| c.raw() == self.raw())),
                (_, a) if self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) => return no_overload(n, a.len()),
                _ => return Err(Flow::Return),
            })
        })();
        let _ = sh;
        match r {
            // Not a method of this object.
            Err(Flow::Return) => None,
            r => Some(r),
        }
    }
    fn to_str(&self) -> String {
        self.describe(false)
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Cert>().is_some_and(|c| c.raw() == self.raw())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- stores --------------------------------------------------------------------------------

pub const READONLY: u32 = 0x8000;
pub const EXISTING: u32 = 0x4000;
pub const MAXIMUM: u32 = 0x1000;
pub const ARCHIVED: u32 = 0x200;
const CREATE_NEW: u32 = 0x2000;
const DELETE: u32 = 0x10;

fn place(machine: bool) -> u32 {
    if machine { 0x2_0000 } else { 0x1_0000 }
}

/// An open certificate store.
pub struct Store(HCERTSTORE);
impl Drop for Store {
    fn drop(&mut self) {
        let _ = unsafe { CertCloseStore(Some(self.0), 0) };
    }
}

impl Store {
    pub fn open(name: &str, machine: bool, flags: u32) -> Win<Store> {
        let w = HSTRING::from(name);
        unsafe { CertOpenStore(CERT_STORE_PROV_SYSTEM_W, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(place(machine) | flags), Some(w.as_ptr() as _)) }.map(Store)
    }
    pub fn create(name: &str, machine: bool) -> Win<Store> {
        Store::open(name, machine, CREATE_NEW | MAXIMUM)
    }
    /// Removes a store with everything in it.
    pub fn delete(name: &str, machine: bool) -> Win<()> {
        let w = HSTRING::from(name);
        let r = unsafe { CertOpenStore(CERT_STORE_PROV_SYSTEM_W, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(place(machine) | DELETE), Some(w.as_ptr() as _)) };
        // A null handle without an error code is success here.
        match r {
            Err(e) if e.code().is_err() => Err(e),
            _ => Ok(()),
        }
    }
    fn memory() -> Win<Store> {
        unsafe { CertOpenStore(CERT_STORE_PROV_MEMORY, CERT_QUERY_ENCODING_TYPE(0), None, CERT_OPEN_STORE_FLAGS(0), None) }.map(Store)
    }
    pub fn certs(&self) -> Vec<Cert> {
        let mut o = Vec::new();
        let mut p: *const CERT_CONTEXT = std::ptr::null();
        loop {
            p = unsafe { CertEnumCertificatesInStore(self.0, (!p.is_null()).then_some(p)) };
            if p.is_null() {
                return o;
            }
            o.push(Cert(unsafe { CertDuplicateCertificateContext(Some(p)) }));
        }
    }
    /// The certificate with a thumbprint.
    pub fn find(&self, thumb: &str) -> Option<Cert> {
        if thumb.len() != 40 || !thumb.is_ascii() {
            return None;
        }
        let mut h: Vec<u8> = (0..20).map(|i| u8::from_str_radix(&thumb[i * 2..i * 2 + 2], 16).ok()).collect::<Option<_>>()?;
        let b = CRYPT_INTEGER_BLOB { cbData: 20, pbData: h.as_mut_ptr() };
        unsafe { Cert::own(CertFindCertificateInStore(self.0, X509_ASN_ENCODING, 0, CERT_FIND_SHA1_HASH, Some(&b as *const _ as _), None)) }
    }
    pub fn add(&self, c: &Cert, how: u32) -> Win<Cert> {
        let mut p = std::ptr::null_mut();
        unsafe {
            CertAddCertificateContextToStore(Some(self.0), c.0, how, Some(&mut p))?;
            Ok(Cert(p))
        }
    }
    pub fn commit(&self) -> Win<()> {
        unsafe { CertControlStore(self.0, CERT_CONTROL_STORE_FLAGS(0), CERT_STORE_CTRL_COMMIT, None) }
    }
}

/// Takes a certificate out of the store it was read from.
pub fn delete(c: &Cert) -> Win<()> {
    // The call frees the reference it is given.
    unsafe { CertDeleteCertificateFromStore(CertDuplicateCertificateContext(Some(c.0))) }
}

/// Deletes the private key of a certificate.
pub fn delete_key(c: &Cert) -> Win<()> {
    let Some((b, _)) = c.prop(CERT_KEY_PROV_INFO_PROP_ID) else { return Ok(()) };
    unsafe {
        let i = &*(b.as_ptr() as *const CRYPT_KEY_PROV_INFO);
        let machine = i.dwFlags.0 & CRYPT_MACHINE_KEYSET.0;
        if i.dwProvType != 0 {
            let mut h = 0;
            return CryptAcquireContextW(&mut h, i.pwszContainerName, i.pwszProvName, i.dwProvType, CRYPT_DELETEKEYSET | machine);
        }
        let mut p = NCRYPT_PROV_HANDLE::default();
        NCryptOpenStorageProvider(&mut p, i.pwszProvName, 0)?;
        let mut k = NCRYPT_KEY_HANDLE::default();
        let r = NCryptOpenKey(p, &mut k, i.pwszContainerName, CERT_KEY_SPEC(i.dwKeySpec), NCRYPT_FLAGS(machine)).and_then(|_| NCryptDeleteKey(k, 0));
        let _ = NCryptFreeObject(NCRYPT_HANDLE(p.0));
        r
    }
}

/// Stores with a display name belong to the system.
pub fn built_in(name: &str) -> bool {
    !unsafe { CryptFindLocalizedName(&HSTRING::from(name)) }.is_null()
}

/// Names of the stores of the user or the computer.
pub fn store_names(machine: bool) -> Vec<String> {
    unsafe extern "system" fn each(name: *const c_void, _: CERT_SYSTEM_STORE_FLAGS, _: *const CERT_SYSTEM_STORE_INFO, _: *const c_void, arg: *mut c_void) -> windows::core::BOOL {
        (*(arg as *mut Vec<String>)).push(PCWSTR(name as _).to_string().unwrap_or_default());
        true.into()
    }
    let mut v: Vec<String> = Vec::new();
    let _ = unsafe { CertEnumSystemStore(place(machine), None, Some(&mut v as *mut _ as _), Some(each)) };
    v
}

/// `X509Store`
pub struct StoreObj {
    name: String,
    machine: bool,
    open: RefCell<Option<Store>>,
    writable: Cell<bool>,
}

impl StoreObj {
    pub fn new(name: &str, machine: bool) -> StoreObj {
        StoreObj { name: name.into(), machine, open: RefCell::new(None), writable: Cell::new(false) }
    }
}

impl NativeObj for StoreObj {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}X509Store").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["StoreHandle", "Location", "Name", "Certificates", "IsOpen"].map(Rc::from).to_vec()
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let c = "System.Security.Cryptography.X509Certificates.";
        let m = [
            ("Add", format!("void Add({c}X509Certificate2 certificate)")),
            ("AddRange", format!("void AddRange({c}X509Certificate2Collection certificates)")),
            ("Close", "void Close()".into()),
            ("Dispose", "void Dispose(), void IDisposable.Dispose()".into()),
            ("Equals", "bool Equals(System.Object obj)".into()),
            ("GetHashCode", "int GetHashCode()".into()),
            ("GetType", "type GetType()".into()),
            ("Open", format!("void Open({c}OpenFlags flags)")),
            ("Remove", format!("void Remove({c}X509Certificate2 certificate)")),
            ("RemoveRange", format!("void RemoveRange({c}X509Certificate2Collection certificates)")),
            ("ToString", "string ToString()".into()),
        ];
        let p = [("Certificates", format!("{c}X509Certificate2Collection")), ("IsOpen", "bool".into()), ("Location", format!("{c}StoreLocation")), ("Name", "string".into()), ("StoreHandle", "System.IntPtr".into())];
        Some(m.into_iter().map(|(n, d)| (n.to_string(), "Method", d)).chain(p.into_iter().map(|(n, t)| (n.to_string(), "Property", format!("{t} {n} {{get;}}")))).collect())
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "AddRange", "Close", "Dispose", "Open", "Remove", "RemoveRange"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "storehandle" => self.open.borrow().as_ref().map_or(Value::Null, |s| Value::Long(s.0 .0 as i64)),
            "location" => enum_int(&format!("{NS}StoreLocation"), if self.machine { 2 } else { 1 }),
            "name" => Value::str(&self.name),
            "certificates" => collection(self.open.borrow().as_ref().map(|s| s.certs()).unwrap_or_default()),
            "isopen" => Value::Bool(self.open.borrow().is_some()),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let all = |v: &Value| v.to_vec().iter().filter_map(Cert::of).collect::<Vec<_>>();
        Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("open", [f]) => {
                let f = number("OpenFlags", f).unwrap_or(0);
                let mut k = match f & 3 {
                    0 => READONLY,
                    1 => 0,
                    _ => MAXIMUM,
                };
                k |= if f & 4 != 0 { EXISTING } else { 0 } | if f & 8 != 0 { ARCHIVED } else { 0 };
                self.writable.set(f & 3 != 0);
                check(Store::open(&self.name, self.machine, k)).map(|s| {
                    *self.open.borrow_mut() = Some(s);
                    Value::Empty
                })
            }
            ("close" | "dispose", []) => {
                *self.open.borrow_mut() = None;
                Ok(Value::Empty)
            }
            (m @ ("add" | "addrange" | "remove" | "removerange"), [c]) => {
                let g = self.open.borrow();
                let Some(s) = g.as_ref() else { return Some(net_err(CRYPTO, "The X509 certificate store has not been opened.")) };
                if !self.writable.get() {
                    return Some(net_err(CRYPTO, "The X509 certificate store is read-only."));
                }
                (|| {
                    for c in all(c) {
                        if m.starts_with("add") {
                            check(s.add(&c, CERT_STORE_ADD_REPLACE_EXISTING_INHERIT_PROPERTIES))?;
                        } else if let Some(c) = s.find(&c.thumbprint()) {
                            check(delete(&c))?;
                        }
                    }
                    Ok(Value::Empty)
                })()
            }
            _ if self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) => no_overload(n, a.len()),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `X509StoreLocation` of the certificate drive.
pub struct Location(pub bool);
impl NativeObj for Location {
    fn type_name(&self) -> Rc<str> {
        format!("{COMMANDS_NS}X509StoreLocation").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["LocationName", "Location", "StoreNames"].map(Rc::from).to_vec()
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let m = [("Equals", "bool Equals(System.Object obj)"), ("GetHashCode", "int GetHashCode()"), ("GetType", "type GetType()"), ("ToString", "string ToString()")];
        let p = [("Location", "System.Security.Cryptography.X509Certificates.StoreLocation Location {get;set;}"), ("LocationName", "string LocationName {get;}"), ("StoreNames", "hashtable StoreNames {get;}")];
        Some(m.iter().map(|(n, d)| (n.to_string(), "Method", d.to_string())).chain(p.iter().map(|(n, d)| (n.to_string(), "Property", d.to_string()))).collect())
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "locationname" => Value::str(location_name(self.0)),
            "location" => enum_int(&format!("{NS}StoreLocation"), if self.0 { 2 } else { 1 }),
            "storenames" => {
                let h = PsHash::table();
                store_names(self.0).into_iter().for_each(|n| h.set(Value::string(n), Value::Bool(true)));
                Value::Hash(Rc::new(h))
            }
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.type_name().to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn location_name(machine: bool) -> &'static str {
    if machine { "LocalMachine" } else { "CurrentUser" }
}

/// `X509Certificate2Collection`
struct Collection(RefCell<Vec<Value>>);
fn collection(v: Vec<Cert>) -> Value {
    Value::native(Collection(RefCell::new(v.into_iter().map(Value::native).collect())))
}

impl Collection {
    fn certs(&self) -> Vec<Cert> {
        self.0.borrow().iter().filter_map(Cert::of).collect()
    }
    fn find(&self, kind: i64, v: &Value, valid: bool) -> R<Value> {
        let t = v.to_str();
        let has = |s: String| s.to_lowercase().contains(&t.to_lowercase());
        let clean: String = t.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_ascii_uppercase();
        // Dates arrive as such or as text.
        let day = || match v.unwrap_base() {
            Value::Date(d) => Some(d),
            _ => datetime::parse(&t, &culture::current()),
        };
        let usage = |c: &Cert| {
            let id = c.usages();
            id.is_empty() || id.iter().any(|o| **o == *t || oid_name(o).is_some_and(|n| eq_ci(&n, &t)))
        };
        let mut o = Vec::new();
        for c in self.certs() {
            let ok = match kind {
                0 => c.thumbprint() == clean,
                1 => has(c.subject()),
                2 => eq_ci(&c.subject(), &t),
                3 => has(c.issuer()),
                4 => eq_ci(&c.issuer(), &t),
                5 => hex(&c.serial()).trim_start_matches('0') == clean.trim_start_matches('0'),
                6..=8 => match day() {
                    Some(d) => {
                        let (from, to, d) = (Cert::date(c.info().NotBefore).to_utc().ticks, c.not_after().to_utc().ticks, d.to_utc().ticks);
                        match kind {
                            6 => from <= d && d <= to,
                            7 => d < from,
                            _ => d > to,
                        }
                    }
                    None => false,
                },
                10 => usage(&c),
                12 => c.extensions().iter().any(|e| *e.oid == *t || oid_name(&e.oid).is_some_and(|n| eq_ci(&n, &t))),
                13 => {
                    let want = number("X509KeyUsageFlags", v).unwrap_or(0) as u32;
                    c.ext(KEY_USAGE).is_none_or(|e| e.key_usage() & want == want)
                }
                14 => c.ext("2.5.29.14").is_some_and(|e| hex(der(&e.data).map_or(&[][..], |x| x.1)) == clean),
                _ => return net_err(CRYPTO, "The specified X509 find type is not supported."),
            };
            if ok && (!valid || c.verify()) {
                o.push(c);
            }
        }
        Ok(collection(o))
    }
}

impl NativeObj for Collection {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}X509Certificate2Collection").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Capacity", "Count"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Add", "AddRange", "Clear", "Contains", "Export", "Find", "Import", "Remove"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        matches!(n.to_ascii_lowercase().as_str(), "count" | "capacity").then(|| Value::Int(self.0.borrow().len() as i32))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let v = self.0.borrow();
        let n = i.as_i64()?;
        usize::try_from(if n < 0 { n + v.len() as i64 } else { n }).ok().and_then(|n| v.get(n)).cloned()
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.0.borrow().clone())
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let same = |a: &Value, c: &Cert| Cert::of(a).is_some_and(|x| x.raw() == c.raw());
        Some(match (n.to_ascii_lowercase().as_str(), a) {
            ("find", [k, v, valid]) => match number("X509FindType", k) {
                Some(k) => self.find(k, v, valid.truthy()),
                None => net_err(CRYPTO, "The specified X509 find type is not supported."),
            },
            ("add" | "addrange", [c]) => {
                let new: Vec<Value> = c.to_vec().iter().filter_map(Cert::of).map(Value::native).collect();
                self.0.borrow_mut().extend(new);
                Ok(if n.eq_ignore_ascii_case("add") { Value::Int(self.0.borrow().len() as i32 - 1) } else { Value::Empty })
            }
            ("remove", [c]) => {
                if let Some(c) = Cert::of(c) {
                    self.0.borrow_mut().retain(|x| !same(x, &c));
                }
                Ok(Value::Empty)
            }
            ("contains", [c]) => Ok(Value::Bool(Cert::of(c).is_some_and(|c| self.0.borrow().iter().any(|x| same(x, &c))))),
            ("clear", []) => {
                self.0.borrow_mut().clear();
                Ok(Value::Empty)
            }
            ("import", [src, rest @ ..]) => read(sh, src, rest).map(|v| {
                self.0.borrow_mut().extend(v.into_iter().map(Value::native));
                Value::Empty
            }),
            ("export", [k, rest @ ..]) => match number("X509ContentType", k) {
                Some(1) => Ok(self.certs().first().map_or(Value::Null, |c| Value::bytes(c.raw()))),
                Some(3) => check(Cert::export(&self.certs(), true, &password(rest.first()).unwrap_or_default())).map(|b| Value::bytes(&b)),
                Some(5) => check(Cert::export(&self.certs(), false, "")).map(|b| Value::bytes(&b)),
                _ => net_err(CRYPTO, "Invalid content type."),
            },
            _ if self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) => no_overload(n, a.len()),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- constructors and static members ----------------------------------------------------------

/// Certificates from a file name or bytes, with optional password and flags.
fn read(sh: &mut Shell, src: &Value, rest: &[Value]) -> R<Vec<Cert>> {
    let data = match src.unwrap_base() {
        v @ Value::Array(_) => rsh_core::dotnet::bytes(sh, &v)?,
        v => {
            let p = sh.resolve_fs_path(&v.to_str());
            match std::fs::read(&p) {
                Ok(d) => d,
                Err(e) => return net_err(CRYPTO, Error::from_hresult(windows::core::HRESULT::from_win32(e.raw_os_error().unwrap_or(2) as u32)).message()),
            }
        }
    };
    let flags = rest.get(1).and_then(|f| number("X509KeyStorageFlags", f)).unwrap_or(0);
    check(Cert::load(&data, password(rest.first()).as_deref(), flags))
}

/// The certificate a file is about: the one with a key, or the first.
fn main_cert(v: Vec<Cert>) -> R<Value> {
    let i = v.iter().position(|c| c.has_key()).unwrap_or(0);
    match v.into_iter().nth(i) {
        Some(c) => Ok(Value::native(c)),
        None => net_err(CRYPTO, "Cannot find the original signer."),
    }
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    if let Some(t) = ty.strip_prefix(COMMANDS_NS) {
        let c = a.first().and_then(Cert::of);
        return match (t, c) {
            ("EnhancedKeyUsageProperty", Some(c)) => {
                let l = c.usages().iter().map(|o| Value::native(Named { class: "EnhancedKeyUsageRepresentation", first: oid_name(o), second: o.clone() })).collect();
                Some(Ok(obj(ty, [("EnhancedKeyUsageList", Value::list(ArrKind::List, Ty::Named(format!("{COMMANDS_NS}EnhancedKeyUsageRepresentation").into()), l))])))
            }
            ("DnsNameProperty", Some(c)) => {
                let l = c.dns_names().into_iter().map(|(p, u)| Value::native(Named { class: "DnsNameRepresentation", first: Some(p), second: u })).collect();
                Some(Ok(obj(ty, [("DnsNameList", Value::list(ArrKind::List, Ty::Named(format!("{COMMANDS_NS}DnsNameRepresentation").into()), l))])))
            }
            _ => None,
        };
    }
    let t = ty.strip_prefix(NS)?;
    if !matches!(t, "X509Certificate2" | "X509Certificate" | "X509Store" | "X509Certificate2Collection") {
        return None;
    }
    if let Err(e) = prepare(sh) {
        return Some(Err(e));
    }
    match (t, a) {
        ("X509Certificate2" | "X509Certificate", []) => Some(net_err(CRYPTO, "m_safeCertContext is an invalid handle.")),
        ("X509Certificate2" | "X509Certificate", [v, rest @ ..]) => Some(match (Cert::of(v), v.unwrap_base()) {
            (Some(c), _) => Ok(Value::native(c)),
            (None, Value::Long(p)) if p != 0 => Ok(Value::native(Cert(unsafe { CertDuplicateCertificateContext(Some(p as *const CERT_CONTEXT)) }))),
            _ => read(sh, v, rest).and_then(main_cert),
        }),
        ("X509Store", a) => {
            let (mut name, mut machine) = (String::from("MY"), false);
            for v in a {
                let t = v.to_str();
                match &*t.to_ascii_lowercase() {
                    "localmachine" => machine = true,
                    "currentuser" => machine = false,
                    // Only the member of StoreName stands for the short name.
                    "certificateauthority" if matches!(v.unwrap_base(), Value::Enum(..)) => name = "CA".into(),
                    _ if v.is_number() => machine = v.as_i64() == Some(2),
                    _ => name = t.to_string(),
                }
            }
            Some(Ok(Value::native(StoreObj::new(&name, machine))))
        }
        ("X509Certificate2Collection", a) => {
            let v = a.iter().flat_map(|v| v.to_vec()).filter_map(|v| Cert::of(&v)).collect();
            Some(Ok(collection(v)))
        }
        _ => None,
    }
}

/// Pairs of names that the certificate commands show.
struct Named {
    class: &'static str,
    first: Option<String>,
    second: String,
}
impl NativeObj for Named {
    fn type_name(&self) -> Rc<str> {
        format!("{COMMANDS_NS}{}", self.class).into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        (if self.class.starts_with('D') { ["Punycode", "Unicode"] } else { ["FriendlyName", "ObjectId"] }).map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = self.props();
        if eq_ci(&p[0], n) {
            return Some(Value::opt_str(self.first.clone()));
        }
        eq_ci(&p[1], n).then(|| Value::str(&self.second))
    }
    fn to_str(&self) -> String {
        match &self.first {
            Some(f) if self.class.starts_with('D') => if *f == self.second { f.clone() } else { format!("{} ({f})", self.second) },
            Some(f) => format!("{f} ({})", self.second),
            None => self.second.clone(),
        }
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    if ty.strip_prefix(COMMANDS_NS) == Some("SendAsTrustedIssuerProperty") {
        return match (m.to_ascii_lowercase().as_str(), a?) {
            ("readsendastrustedissuerproperty", [c]) => Cert::of(c).map(|c| Ok(Value::Bool(c.has(CERT_SEND_AS_TRUSTED_ISSUER_PROP_ID)))),
            ("writesendastrustedissuerproperty", [c, _, on]) => Cert::of(c).map(|c| c.set_flag(CERT_SEND_AS_TRUSTED_ISSUER_PROP_ID, on.truthy()).map(|_| Value::Empty)),
            _ => None,
        };
    }
    let t = ty.strip_prefix(NS)?;
    let a = a?;
    let r = match (t, m.to_ascii_lowercase().as_str(), a) {
        ("X509CertificateLoader", "loadcertificatefromfile" | "loadcertificate", [v]) => read(sh, v, &[]).and_then(main_cert),
        ("X509CertificateLoader", "loadpkcs12fromfile" | "loadpkcs12", [v, rest @ ..]) => read(sh, v, rest).and_then(main_cert),
        ("X509CertificateLoader", "loadpkcs12collectionfromfile" | "loadpkcs12collection", [v, rest @ ..]) => read(sh, v, rest).map(collection),
        ("X509Certificate2" | "X509Certificate", "createfromcertfile", [v]) => read(sh, v, &[]).and_then(main_cert),
        ("X509Certificate2", "createfrompem", [v]) => check(Cert::load(v.to_str().as_bytes(), None, 0)).and_then(main_cert),
        ("X509Certificate2", "getcertcontenttype", [v]) => content_type(sh, v),
        _ => return None,
    };
    Some(prepare(sh).and(r))
}

fn content_type(sh: &mut Shell, v: &Value) -> R<Value> {
    let mut data = match v.unwrap_base() {
        v @ Value::Array(_) => rsh_core::dotnet::bytes(sh, &v)?,
        v => rsh_core::error::io(std::fs::read(sh.resolve_fs_path(&v.to_str())), &v.to_str())?,
    };
    let blob = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_mut_ptr() };
    let mut kind = CERT_QUERY_CONTENT_TYPE::default();
    check(unsafe { CryptQueryObject(CERT_QUERY_OBJECT_BLOB, &blob as *const _ as _, CERT_QUERY_CONTENT_FLAG_ALL, CERT_QUERY_FORMAT_FLAG_ALL, 0, None, Some(&mut kind), None, None, None, None) })?;
    let n = match kind {
        CERT_QUERY_CONTENT_CERT => 1,
        CERT_QUERY_CONTENT_SERIALIZED_CERT => 2,
        CERT_QUERY_CONTENT_PFX => 3,
        CERT_QUERY_CONTENT_SERIALIZED_STORE => 4,
        CERT_QUERY_CONTENT_PKCS7_SIGNED | CERT_QUERY_CONTENT_PKCS7_UNSIGNED => 5,
        CERT_QUERY_CONTENT_PKCS7_SIGNED_EMBED => 6,
        _ => 0,
    };
    Ok(enum_int(&format!("{NS}X509ContentType"), n))
}

// ---- views -------------------------------------------------------------------------------------

fn purposes(sh: &mut Shell, v: &Value) -> R<String> {
    let l = sh.get_member(v, "EnhancedKeyUsageList")?.to_vec();
    let mut n = Vec::with_capacity(l.len());
    for x in l {
        n.push(sh.get_member(&x, "FriendlyName")?);
    }
    rsh_core::format::cell(sh, &match n.len() {
        0 => Value::Null,
        1 => n.remove(0),
        _ => Value::array(n),
    })
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["System.Security.Cryptography.X509Certificates.X509Certificate2"],
        group: Some(("   PSParentPath: ", Get::P("PSParentPath"))),
        kind: ViewKind::Table {
            cols: &[rsh_core::format::col("Thumbprint", 41, Get::P("Thumbprint")), rsh_core::format::col("Subject", 20, Get::P("Subject")), rsh_core::format::col("EnhancedKeyUsageList", 0, Get::F(purposes))],
            autosize: false,
        },
    },
    ViewDef { types: &["System.Security.Cryptography.X509Certificates.X509Store"], group: None, kind: ViewKind::List(&[rsh_core::format::col("Name", 0, Get::P("Name"))]) },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.X509StoreLocation"],
        group: None,
        kind: ViewKind::List(&[rsh_core::format::col("Location", 0, Get::P("Location")), rsh_core::format::col("StoreNames", 0, Get::P("StoreNames"))]),
    },
];

const TYPE_MEMBERS: &[(&str, &str, &str)] = &[
    ("EnhancedKeyUsageList", ",(new-object Microsoft.Powershell.Commands.EnhancedKeyUsageProperty -argumentlist $this).EnhancedKeyUsageList;", ""),
    ("DnsNameList", ",(new-object Microsoft.Powershell.Commands.DnsNameProperty -argumentlist $this).DnsNameList;", ""),
    (
        "SendAsTrustedIssuer",
        "[Microsoft.Powershell.Commands.SendAsTrustedIssuerProperty]::ReadSendAsTrustedIssuerProperty($this)",
        "[Microsoft.Powershell.Commands.SendAsTrustedIssuerProperty]::WriteSendAsTrustedIssuerProperty($this,$this.PsPath,$args[0])",
    ),
];

/// Views are there from the start: other commands return certificates too.
pub fn views() {
    register_views(VIEWS);
}

/// Loads type data with the first certificate.
pub fn prepare(sh: &mut Shell) -> R<()> {
    if sh.ext.get::<Cell<bool>>("x509-ready").replace(true) {
        return Ok(());
    }
    let key = format!("{NS}X509Certificate2").to_ascii_lowercase();
    sh.state.display_sets.insert(key.clone(), ["Subject", "Issuer", "Thumbprint", "FriendlyName", "NotBefore", "NotAfter", "Extensions"].map(Rc::from).to_vec());
    for (n, get, set) in TYPE_MEMBERS {
        let get = Some(ScriptBlock::new(sh.parse(get, None)?));
        let set = if set.is_empty() { None } else { Some(ScriptBlock::new(sh.parse(set, None)?)) };
        sh.state.type_data.entry(key.clone()).or_default().set((*n).into(), Member::Script { get, set });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert_eq!(oid_text(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 1]), RSA);
        assert_eq!(oid_text(&[0x55, 0x1d, 0x25]), EKU);
        assert_eq!(oid_text(&[0x88, 0x37, 1]), "2.999.1");
    }

    #[test]
    fn encoded_lists() {
        let e = Ext { oid: SAN.into(), critical: false, data: vec![0x30, 7, 0x82, 5, b'a', b'.', b'b', b'.', b'c'] };
        assert_eq!(e.names(0x82), [b"a.b.c"]);
        assert!(sequence(&[0x30, 0x82, 0xff]).is_empty());
        let k = Ext { oid: KEY_USAGE.into(), critical: true, data: vec![3, 2, 1, 0x86] };
        assert_eq!(k.key_usage(), 0x86);
    }
}
