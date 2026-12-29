//! Security descriptors, access rules and accounts: `Get-Acl`, `Set-Acl` and
//! the classes of `System.Security.AccessControl` and `.Principal`.

use crate::cert::{unwide, wide};
use crate::message::raise;
use crate::sock::os_text;
use rsh_core::dotnet::{bytes, names, s};
use rsh_core::error::Exception;
use rsh_core::format::{col, Get::*, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::provider::decorate;
use rsh_core::provider::Loc;
use rsh_core::types::{enum_def, enum_int};
use rsh_core::value::*;
use rsh_core::text::Wildcard;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Error;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

type Sid = Vec<u8>;

const UNKNOWN: &str = "Some or all identity references could not be translated.";
const ACCESS: &str = "System.Security.AccessControl.";
const PRINCIPAL: &str = "System.Security.Principal.";

// ---- accounts ------------------------------------------------------------------

thread_local! {
    static ACCOUNTS: RefCell<HashMap<Sid, Option<String>>> = RefCell::default();
}

/// Length of the SID at the start of `b`.
fn sid_len(b: &[u8]) -> Option<usize> {
    let n = 8 + 4 * *b.get(1)? as usize;
    (b[0] == 1 && (1..=15).contains(&b[1]) && b.len() >= n).then_some(n)
}
fn sid_text(sid: &[u8]) -> String {
    let auth = sid[2..8].iter().fold(0u64, |a, b| a << 8 | *b as u64);
    let mut t = format!("S-1-{auth}");
    for p in sid[8..].chunks_exact(4) {
        t += &format!("-{}", u32::from_le_bytes(p.try_into().unwrap()));
    }
    t
}
/// Reads `S-1-5-18` as well as the two-letter names of SDDL.
fn parse_sid(t: &str) -> Option<Sid> {
    let w = wide(t);
    let mut p: PSID = null_mut();
    // SAFETY: the system allocates a valid SID, which is copied and released.
    unsafe {
        if ConvertStringSidToSidW(w.as_ptr(), &mut p) == 0 {
            return None;
        }
        let n = GetLengthSid(p) as usize;
        let v = std::slice::from_raw_parts(p as *const u8, n).to_vec();
        LocalFree(p as _);
        Some(v)
    }
}
/// `DOMAIN\name` of a SID.
fn account_of(sid: &[u8]) -> Option<String> {
    if let Some(r) = ACCOUNTS.with(|a| a.borrow().get(sid).cloned()) {
        return r;
    }
    let (mut n, mut d) = ([0u16; 256], [0u16; 256]);
    let (mut nl, mut dl, mut kind) = (256, 256, 0);
    // SAFETY: the buffers match the lengths passed.
    let ok = unsafe { LookupAccountSidW(null(), sid.as_ptr() as _, n.as_mut_ptr(), &mut nl, d.as_mut_ptr(), &mut dl, &mut kind) } != 0;
    let r = ok.then(|| {
        let (n, d) = (unwide(&n), unwide(&d));
        if d.is_empty() { n } else { format!("{d}\\{n}") }
    });
    ACCOUNTS.with(|a| a.borrow_mut().insert(sid.to_vec(), r.clone()));
    r
}
fn sid_of(name: &str) -> Option<Sid> {
    let w = wide(name);
    let (mut b, mut d) = (vec![0u8; 68], [0u16; 256]);
    let (mut bl, mut dl, mut kind) = (68, 256, 0);
    // SAFETY: the buffers match the lengths passed.
    let ok = unsafe { LookupAccountNameW(null(), w.as_ptr(), b.as_mut_ptr() as _, &mut bl, d.as_mut_ptr(), &mut dl, &mut kind) } != 0;
    if !ok || kind == SidTypeDomain && !name.contains('\\') && !name.is_empty() && sid_len(&b).is_none() {
        return None;
    }
    b.truncate(sid_len(&b)?);
    Some(b)
}

/// `NTAccount` or `SecurityIdentifier`
struct Identity {
    account: bool,
    text: String,
}
impl Identity {
    fn sid(b: &[u8]) -> Value {
        Value::native(Identity { account: false, text: sid_text(b) })
    }
    fn account(t: impl Into<String>) -> Value {
        Value::native(Identity { account: true, text: t.into() })
    }
    /// The account when there is one, otherwise the SID.
    fn shown(b: &[u8]) -> Value {
        account_of(b).map_or_else(|| Self::sid(b), Self::account)
    }
}
fn unmapped<T>() -> R<T> {
    net_err("System.Security.Principal.IdentityNotMappedException", UNKNOWN)
}
/// SID of an account, SID object or name.
fn to_sid(v: &Value) -> R<Sid> {
    let r = match v.as_native::<Identity>() {
        Some(i) if !i.account => parse_sid(&i.text),
        Some(i) => sid_of(&i.text),
        None => sid_of(&v.to_string_lossy()),
    };
    r.map_or_else(unmapped, Ok)
}
impl NativeObj for Identity {
    fn type_name(&self) -> Rc<str> {
        format!("{PRINCIPAL}{}", if self.account { "NTAccount" } else { "SecurityIdentifier" }).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), format!("{PRINCIPAL}IdentityReference").into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(if self.account { &["Value"] } else { &["BinaryLength", "AccountDomainSid", "Value"] })
    }
    fn methods(&self) -> &'static [&'static str] {
        if self.account { &["IsValidTargetType", "Translate"] } else { &["CompareTo", "GetBinaryForm", "IsAccountSid", "IsEqualDomainSid", "IsValidTargetType", "IsWellKnown", "Translate"] }
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "value" => Value::str(&self.text),
            "binarylength" if !self.account => Value::Int(parse_sid(&self.text)?.len() as i32),
            "accountdomainsid" if !self.account => match self.text.strip_prefix("S-1-5-21-") {
                Some(r) => Value::native(Identity { account: false, text: format!("S-1-5-21-{}", r.split('-').take(3).collect::<Vec<_>>().join("-")) }),
                None => Value::Null,
            },
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("translate", 1) => {
                let t = a[0].to_string_lossy();
                if t.ends_with("SecurityIdentifier") {
                    if self.account { to_sid(me).map(|b| Identity::sid(&b)) } else { Ok(me.clone()) }
                } else if t.ends_with("NTAccount") {
                    if self.account { Ok(me.clone()) } else { to_sid(me).and_then(|b| account_of(&b).map_or_else(unmapped, |t| Ok(Identity::account(t)))) }
                } else {
                    net_err("System.ArgumentException", "The targetType parameter must be of IdentityReference type. (Parameter 'targetType')")
                }
            }
            ("isvalidtargettype", 1) => Ok(Value::Bool(["SecurityIdentifier", "NTAccount"].iter().any(|t| a[0].to_string_lossy().ends_with(t)))),
            ("isaccountsid", 0) if !self.account => Ok(Value::Bool(self.text.starts_with("S-1-5-21-"))),
            ("isequaldomainsid", 1) if !self.account => Ok(Value::Bool(self.text.rsplit_once('-').map(|x| x.0) == a[0].to_string_lossy().rsplit_once('-').map(|x| x.0))),
            ("iswellknown", 1) if !self.account => Ok(Value::Bool(match (parse_sid(&self.text), a[0].as_i64()) {
                // SAFETY: the SID was just validated.
                (Some(b), Some(k)) => unsafe { IsWellKnownSid(b.as_ptr() as _, k as i32) != 0 },
                _ => false,
            })),
            ("getbinaryform", 2) if !self.account => {
                let b = parse_sid(&self.text).unwrap_or_default();
                let off = a[1].as_i64().unwrap_or(0) as usize;
                if let Value::Array(t) = &a[0] {
                    for (i, x) in b.iter().enumerate() {
                        if let Some(c) = t.items.borrow_mut().get_mut(off + i) {
                            *c = Value::Byte(*x);
                        }
                    }
                }
                Ok(Value::Empty)
            }
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.text.clone()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Identity>().is_some_and(|o| o.account == self.account && o.text.eq_ignore_ascii_case(&self.text))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- security descriptors ---------------------------------------------------------

#[derive(Clone, PartialEq, Debug)]
struct Ace {
    /// 0 allow, 1 deny, 2 audit; others are kept as they are.
    kind: u8,
    flags: u8,
    mask: u32,
    sid: Sid,
    /// Whole record of kinds this module does not interpret.
    raw: Option<Vec<u8>>,
}
const OI: u8 = 1;
const CI: u8 = 2;
const NP: u8 = 4;
const IO: u8 = 8;
const INHERITED: u8 = 16;

#[derive(Clone, Default, Debug)]
struct Sd {
    control: u16,
    owner: Option<Sid>,
    group: Option<Sid>,
    dacl: Option<Vec<Ace>>,
    sacl: Option<Vec<Ace>>,
}
const DACL_PRESENT: u16 = 4;
const SACL_PRESENT: u16 = 0x10;
const DACL_AUTO: u16 = 0x400;
const DACL_PROTECTED: u16 = 0x1000;
const SACL_PROTECTED: u16 = 0x2000;
const SELF_RELATIVE: u16 = 0x8000;

fn le32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?))
}
fn le16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

impl Sd {
    /// Reads the self-relative form.
    fn parse(b: &[u8]) -> Option<Sd> {
        let control = le16(b, 2)?;
        let sid = |i: usize| -> Option<Option<Sid>> {
            match le32(b, i)? as usize {
                0 => Some(None),
                o => {
                    let r = b.get(o..)?;
                    Some(Some(r[..sid_len(r)?].to_vec()))
                }
            }
        };
        let acl = |i: usize, present: bool| -> Option<Option<Vec<Ace>>> {
            let o = le32(b, i)? as usize;
            if o == 0 || !present {
                return Some(None);
            }
            let (n, mut p, mut v) = (le16(b, o + 4)?, o + 8, vec![]);
            for _ in 0..n {
                let len = le16(b, p + 2)? as usize;
                let r = b.get(p..p + len).filter(|r| r.len() >= 8)?;
                let plain = matches!(r[0], 0..=2) && len >= 16;
                let sid = if plain { r[8..8 + sid_len(&r[8..])?].to_vec() } else { vec![] };
                v.push(Ace { kind: r[0], flags: r[1], mask: le32(r, 4)?, sid, raw: (!plain).then(|| r.to_vec()) });
                p += len;
            }
            Some(Some(v))
        };
        Some(Sd { control, owner: sid(4)?, group: sid(8)?, sacl: acl(12, control & SACL_PRESENT != 0)?, dacl: acl(16, control & DACL_PRESENT != 0)? })
    }
    /// Puts lists the system considers ordered into the order .NET shows.
    fn sorted(mut self) -> Sd {
        for l in [&mut self.dacl, &mut self.sacl].into_iter().flatten() {
            if canonical(l) {
                sort(l);
            }
        }
        self
    }
    fn acl_bytes(l: &[Ace]) -> Vec<u8> {
        let mut body = vec![];
        for a in l {
            match &a.raw {
                Some(r) => body.extend(r),
                None => {
                    body.extend([a.kind, a.flags]);
                    body.extend((8 + a.sid.len() as u16).to_le_bytes());
                    body.extend(a.mask.to_le_bytes());
                    body.extend(&a.sid);
                }
            }
        }
        let rev = if l.iter().any(|a| a.raw.is_some()) { 4 } else { 2 };
        let mut o = vec![rev, 0];
        o.extend((8 + body.len() as u16).to_le_bytes());
        o.extend((l.len() as u16).to_le_bytes());
        o.extend([0, 0]);
        o.extend(body);
        o
    }
    fn bytes(&self) -> Vec<u8> {
        let mut c = self.control & !(DACL_PRESENT | SACL_PRESENT) | SELF_RELATIVE;
        let mut o = vec![0; 20];
        let mut put = |at: usize, b: Option<Vec<u8>>| {
            if let Some(b) = b {
                let n = (o.len() as u32).to_le_bytes();
                o[at..at + 4].copy_from_slice(&n);
                o.extend(b);
                o.resize(o.len().next_multiple_of(4), 0);
            }
        };
        put(12, self.sacl.as_ref().map(|l| Self::acl_bytes(l)));
        put(16, self.dacl.as_ref().map(|l| Self::acl_bytes(l)));
        put(4, self.owner.clone());
        put(8, self.group.clone());
        if self.dacl.is_some() {
            c |= DACL_PRESENT;
        }
        if self.sacl.is_some() {
            c |= SACL_PRESENT;
        }
        o[0] = 1;
        o[2..4].copy_from_slice(&c.to_le_bytes());
        o
    }
    fn sddl(&self, info: u32) -> String {
        let b = self.bytes();
        let (mut p, mut n) = (null_mut(), 0);
        // SAFETY: `b` is a well-formed descriptor; the text is copied and released.
        unsafe {
            if ConvertSecurityDescriptorToStringSecurityDescriptorW(b.as_ptr() as _, 1, info, &mut p, &mut n) == 0 {
                return String::new();
            }
            let t = unwide(std::slice::from_raw_parts(p, n as usize));
            LocalFree(p as _);
            t
        }
    }
    fn from_sddl(t: &str) -> Option<Sd> {
        let w = wide(t);
        let (mut p, mut n) = (null_mut(), 0);
        // SAFETY: as above.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), 1, &mut p, &mut n) == 0 {
                return None;
            }
            let r = Sd::parse(std::slice::from_raw_parts(p as *const u8, n as usize));
            LocalFree(p as _);
            r.map(Sd::sorted)
        }
    }
    /// Reads the descriptor of a file, folder or key.
    fn read(name: &str, kind: SE_OBJECT_TYPE, audit: bool) -> Result<Sd, u32> {
        let w = wide(name);
        let mut p = null_mut();
        let info = OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | if audit { SACL_SECURITY_INFORMATION } else { 0 };
        // SAFETY: the descriptor is copied before it is released.
        unsafe {
            let e = GetNamedSecurityInfoW(w.as_ptr(), kind, info, null_mut(), null_mut(), null_mut(), null_mut(), &mut p);
            if e != 0 {
                return Err(e);
            }
            // Named objects return the self-relative form.
            let n = GetSecurityDescriptorLength(p) as usize;
            let r = Sd::parse(std::slice::from_raw_parts(p as *const u8, n));
            LocalFree(p as _);
            r.map(Sd::sorted).ok_or(1338)
        }
    }
    /// Writes the parts named in `info`.
    fn write(&self, name: &str, kind: SE_OBJECT_TYPE, info: u32) -> Result<(), u32> {
        let mut w = wide(name);
        let aligned = |b: Vec<u8>| -> Vec<u32> { b.chunks(4).map(|c| { let mut x = [0; 4]; x[..c.len()].copy_from_slice(c); u32::from_le_bytes(x) }).collect() };
        let (own, grp) = (self.owner.clone().map(aligned), self.group.clone().map(aligned));
        let (d, a) = (self.dacl.as_ref().map(|l| aligned(Self::acl_bytes(l))), self.sacl.as_ref().map(|l| aligned(Self::acl_bytes(l))));
        let ptr = |v: &Option<Vec<u32>>| v.as_ref().map_or(null(), |v| v.as_ptr());
        // SAFETY: all buffers are valid, aligned and outlive the call.
        let e = unsafe { SetNamedSecurityInfoW(w.as_mut_ptr(), kind, info, ptr(&own) as _, ptr(&grp) as _, ptr(&d) as _, ptr(&a) as _) };
        if e == 0 { Ok(()) } else { Err(e) }
    }
}

/// Whom an entry reaches: the object itself, child folders, child files.
fn reach(f: u8) -> u8 {
    (if f & IO == 0 { 4 } else { 0 }) | f & (OI | CI)
}
fn flags_for(r: u8, np: u8) -> u8 {
    let kids = r & (OI | CI);
    kids | if r & 4 == 0 { IO } else { 0 } | if kids != 0 { np } else { 0 }
}

/// Denied, allowed, then inherited entries.
fn rank(a: &Ace) -> u8 {
    if a.flags & INHERITED != 0 { 2 } else { u8::from(a.kind != 1) }
}
fn canonical(l: &[Ace]) -> bool {
    l.windows(2).all(|w| rank(&w[0]) <= rank(&w[1]))
}
/// Sorts explicit entries by account and joins equal ones.
fn sort(l: &mut Vec<Ace>) {
    fn key(a: &Ace) -> (u8, &[u8], u8, Vec<u32>) {
        let r = rank(a);
        if r == 2 || a.raw.is_some() {
            return (r, &[], 0, vec![]);
        }
        (r, &a.sid[2..8], a.sid[1], a.sid[8..].chunks_exact(4).map(|p| u32::from_le_bytes(p.try_into().unwrap())).collect())
    }
    l.sort_by(|a, b| key(a).cmp(&key(b)));
    l.dedup_by(|b, a| {
        let same = a.raw.is_none() && b.raw.is_none() && (a.flags | b.flags) & INHERITED == 0 && a.kind == b.kind && a.sid == b.sid;
        same && join(a, b)
    });
}
/// Merges `n` into an entry of the same kind and account if one can express both.
fn join(a: &mut Ace, n: &Ace) -> bool {
    const KIDS: u8 = OI | CI | IO;
    if a.flags == n.flags {
        a.mask |= n.mask;
    } else if a.mask == n.mask && a.flags & !KIDS == n.flags & !KIDS {
        a.flags = flags_for(reach(a.flags) | reach(n.flags), n.flags & NP) | a.flags & 0xc0;
    } else {
        return false;
    }
    true
}

/// Changes of an access list, as `CommonAcl` makes them.
fn insert(l: &mut Vec<Ace>, n: Ace) {
    let same = |a: &Ace| a.raw.is_none() && a.flags & INHERITED == 0 && a.kind == n.kind && a.sid == n.sid;
    if !l.iter_mut().filter(|a| same(a)).any(|a| join(a, &n)) {
        l.insert(0, n);
    }
    sort(l);
}
fn remove(l: &mut Vec<Ace>, n: &Ace) {
    let old = std::mem::take(l);
    for a in old {
        let hit = a.raw.is_none() && a.flags & INHERITED == 0 && a.kind == n.kind && a.sid == n.sid && a.mask & n.mask != 0 && reach(a.flags) & reach(n.flags) != 0;
        if !hit {
            l.push(a);
            continue;
        }
        let rest = reach(a.flags) & !reach(n.flags);
        if a.mask & !n.mask != 0 {
            l.push(Ace { mask: a.mask & !n.mask, ..a.clone() });
        }
        if rest != 0 {
            l.push(Ace { mask: a.mask & n.mask, flags: flags_for(rest, a.flags & NP) | a.flags & 0xc0, ..a });
        }
    }
}

// ---- rules -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    File,
    Dir,
    Key,
}
impl Kind {
    fn rights(self) -> &'static str {
        if self == Kind::Key { "RegistryRights" } else { "FileSystemRights" }
    }
    fn prefix(self) -> &'static str {
        if self == Kind::Key { "Registry" } else { "FileSystem" }
    }
}

struct Rule {
    key: bool,
    audit: bool,
    who: Value,
    ace: Ace,
}
impl Rule {
    fn value(k: Kind, audit: bool, who: Value, ace: Ace) -> Value {
        Value::native(Rule { key: k == Kind::Key, audit, who, ace })
    }
    fn kind(&self) -> Kind {
        if self.key { Kind::Key } else { Kind::File }
    }
}
impl NativeObj for Rule {
    fn type_name(&self) -> Rc<str> {
        format!("{ACCESS}{}{}Rule", self.kind().prefix(), if self.audit { "Audit" } else { "Access" }).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), format!("{ACCESS}{}Rule", if self.audit { "Audit" } else { "Access" }).into(), format!("{ACCESS}AuthorizationRule").into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(match (self.key, self.audit) {
            (false, false) => &["FileSystemRights", "AccessControlType", "IdentityReference", "IsInherited", "InheritanceFlags", "PropagationFlags"],
            (true, false) => &["RegistryRights", "AccessControlType", "IdentityReference", "IsInherited", "InheritanceFlags", "PropagationFlags"],
            (false, true) => &["FileSystemRights", "AuditFlags", "IdentityReference", "IsInherited", "InheritanceFlags", "PropagationFlags"],
            (true, true) => &["RegistryRights", "AuditFlags", "IdentityReference", "IsInherited", "InheritanceFlags", "PropagationFlags"],
        })
    }
    fn get(&self, n: &str) -> Option<Value> {
        let e = |t: &str, v: i64| enum_int(&format!("{ACCESS}{t}"), v);
        let f = self.ace.flags;
        Some(match n.to_ascii_lowercase().as_str() {
            "filesystemrights" if !self.key => e("FileSystemRights", self.ace.mask as i32 as i64),
            "registryrights" if self.key => e("RegistryRights", self.ace.mask as i32 as i64),
            "accesscontroltype" if !self.audit => e("AccessControlType", self.ace.kind as i64),
            "auditflags" if self.audit => e("AuditFlags", (f >> 6) as i64),
            "identityreference" => self.who.clone(),
            "isinherited" => Value::Bool(f & INHERITED != 0),
            "inheritanceflags" => e("InheritanceFlags", (if f & CI != 0 { 1 } else { 0 }) | if f & OI != 0 { 2 } else { 0 }),
            "propagationflags" => e("PropagationFlags", (if f & NP != 0 { 1 } else { 0 }) | if f & IO != 0 { 2 } else { 0 }),
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn enum_arg(sh: &mut Shell, ty: &str, v: &Value) -> R<i64> {
    if let Some(i) = v.as_i64() {
        return Ok(i);
    }
    let t = match enum_def(&format!("{ACCESS}{ty}")) {
        Some(d) => rsh_core::types::Ty::Enum(d),
        None => return net_err("System.ArgumentException", format!("Unknown enumeration {ty}.")),
    };
    Ok(sh.convert(v, &t)?.as_i64().unwrap_or(0))
}

/// `(identity, rights, type)` or `(identity, rights, inheritance, propagation, type)`
fn new_rule(sh: &mut Shell, key: bool, audit: bool, a: &[Value]) -> R<Value> {
    if !matches!(a.len(), 3 | 5) {
        return net_err("System.Management.Automation.MethodException", format!("Cannot find an overload for \"new\" and the argument count: \"{}\".", a.len()));
    }
    let who = match a[0].as_native::<Identity>() {
        Some(_) => a[0].clone(),
        None => Identity::account(a[0].to_string_lossy()),
    };
    let k = if key { Kind::Key } else { Kind::File };
    let mut mask = enum_arg(sh, k.rights(), &a[1])? as u32;
    let (mut inh, mut prop) = (0, 0);
    if a.len() == 5 {
        inh = enum_arg(sh, "InheritanceFlags", &a[2])?;
        prop = enum_arg(sh, "PropagationFlags", &a[3])?;
    }
    let ty = enum_arg(sh, if audit { "AuditFlags" } else { "AccessControlType" }, &a[a.len() - 1])?;
    if !key && !audit {
        const FULL: u32 = 2_032_127;
        if ty == 0 {
            mask |= 0x10_0000;
        } else if mask != FULL && mask != FULL & !0x40 {
            mask &= !0x10_0000;
        }
    }
    let mut f = (if inh & 1 != 0 { CI } else { 0 }) | if inh & 2 != 0 { OI } else { 0 };
    if f != 0 {
        f |= (if prop & 1 != 0 { NP } else { 0 }) | if prop & 2 != 0 { IO } else { 0 };
    }
    let ace = if audit { Ace { kind: 2, flags: f | (ty as u8) << 6, mask, sid: vec![], raw: None } } else { Ace { kind: ty as u8, flags: f, mask, sid: vec![], raw: None } };
    Ok(Rule::value(k, audit, who, ace))
}

// ---- FileSecurity and friends --------------------------------------------------------

struct Security {
    kind: Kind,
    sd: RefCell<Sd>,
}

fn section(v: &Value) -> u32 {
    let n = v.as_i64().or_else(|| enum_def("System.Security.AccessControl.AccessControlSections")?.parse(&v.to_string_lossy())).unwrap_or(15);
    (if n & 1 != 0 { SACL_SECURITY_INFORMATION } else { 0 })
        | if n & 2 != 0 { DACL_SECURITY_INFORMATION } else { 0 }
        | if n & 4 != 0 { OWNER_SECURITY_INFORMATION } else { 0 }
        | if n & 8 != 0 { GROUP_SECURITY_INFORMATION } else { 0 }
}
const ALL_PARTS: u32 = 15;

impl Security {
    fn new(kind: Kind, sd: Sd) -> Value {
        Value::native(Security { kind, sd: RefCell::new(sd) })
    }
    fn rules(&self, audit: bool, explicit: bool, inherited: bool, sids: bool) -> Vec<Value> {
        let sd = self.sd.borrow();
        let l = if audit { &sd.sacl } else { &sd.dacl };
        l.iter()
            .flatten()
            .filter(|a| a.raw.is_none() && (a.kind == 2) == audit && if a.flags & INHERITED != 0 { inherited } else { explicit })
            .map(|a| Rule::value(self.kind, audit, if sids { Identity::sid(&a.sid) } else { Identity::shown(&a.sid) }, a.clone()))
            .collect()
    }
    fn text(&self, audit: bool) -> String {
        self.rules(audit, true, true, false)
            .iter()
            .map(|r| {
                let g = |n: &str| r.as_native::<Rule>().and_then(|r| r.get(n)).unwrap_or(Value::Null).to_string_lossy();
                format!("{} {}  {}", g("IdentityReference"), g(if audit { "AuditFlags" } else { "AccessControlType" }), g(self.kind.rights()))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn party(&self, group: bool, sid: bool) -> Value {
        let sd = self.sd.borrow();
        match if group { &sd.group } else { &sd.owner } {
            Some(b) if sid => Identity::sid(b),
            Some(b) => Identity::shown(b),
            None => Value::Null,
        }
    }
    fn protect(&self, audit: bool, on: bool, keep: bool) {
        let mut sd = self.sd.borrow_mut();
        let bit = if audit { SACL_PROTECTED } else { DACL_PROTECTED };
        if on {
            sd.control |= bit;
        } else {
            sd.control &= !bit;
        }
        if on {
            if let Some(l) = if audit { &mut sd.sacl } else { &mut sd.dacl } {
                if keep {
                    l.iter_mut().for_each(|a| a.flags &= !INHERITED);
                } else {
                    l.retain(|a| a.flags & INHERITED == 0);
                }
            }
        }
    }
    /// Rule argument with its account resolved.
    fn ace(&self, v: Option<&Value>, audit: bool) -> R<Ace> {
        let Some(r) = v.and_then(|v| v.as_native::<Rule>()).filter(|r| r.audit == audit && r.key == (self.kind == Kind::Key)) else {
            return net_err("System.ArgumentNullException", "Value cannot be null. (Parameter 'rule')");
        };
        if self.kind == Kind::File && r.ace.flags & 15 != 0 {
            return net_err("System.ArgumentException", "No flags can be set. (Parameter 'inheritanceFlags')");
        }
        let sid = to_sid(&r.who)?;
        Ok(Ace { sid, flags: r.ace.flags & !INHERITED, ..r.ace.clone() })
    }
    fn change(&self, verb: &str, audit: bool, v: Option<&Value>) -> R<Value> {
        let mut n = self.ace(v, audit)?;
        let mut sd = self.sd.borrow_mut();
        let slot = if audit { &mut sd.sacl } else { &mut sd.dacl };
        let l = slot.get_or_insert_with(Vec::new);
        if !canonical(l) {
            return net_err("System.InvalidOperationException", "This access control list is not in canonical form and therefore cannot be modified.");
        }
        let own = |a: &Ace| a.raw.is_none() && a.flags & INHERITED == 0 && a.sid == n.sid;
        // Allowing adds Synchronize; taking rights away leaves it unless the
        // same rule is listed.
        const SYNC: u32 = 0x10_0000;
        if matches!(verb, "remove" | "removespecific") && self.kind != Kind::Key && !audit && n.mask & !0x40 != 0x1f_01ff & !0x40 && !l.iter().any(|a| a.raw.is_none() && a.sid == n.sid && a.kind == n.kind && a.mask == n.mask) {
            n.mask &= !SYNC;
        }
        match verb {
            "add" => insert(l, n),
            "remove" => {
                remove(l, &n);
                return Ok(Value::Bool(true));
            }
            "removeall" => l.retain(|a| !(own(a) && a.kind == n.kind)),
            "removespecific" => l.retain(|a| !(own(a) && a.kind == n.kind && a.mask == n.mask && a.flags == n.flags)),
            "set" => {
                l.retain(|a| !(own(a) && a.kind == n.kind));
                insert(l, n);
            }
            _ => {
                l.retain(|a| !own(a));
                insert(l, n);
            }
        }
        sort(l);
        Ok(Value::Empty)
    }
}
impl NativeObj for Security {
    fn type_name(&self) -> Rc<str> {
        format!("{ACCESS}{}Security", match self.kind { Kind::File => "File", Kind::Dir => "Directory", Kind::Key => "Registry" }).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = vec![self.type_name()];
        if self.kind != Kind::Key {
            v.push(format!("{ACCESS}FileSystemSecurity").into());
        }
        v.extend(["NativeObjectSecurity", "CommonObjectSecurity", "ObjectSecurity"].map(|t| format!("{ACCESS}{t}").into()));
        v.push("System.Object".into());
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&[
            "Path", "Owner", "Group", "Access", "Sddl", "AccessToString", "AuditToString", "AccessRightType", "AccessRuleType", "AuditRuleType", "AreAccessRulesProtected", "AreAuditRulesProtected", "AreAccessRulesCanonical", "AreAuditRulesCanonical",
        ])
    }
    fn methods(&self) -> &'static [&'static str] {
        &[
            "AccessRuleFactory", "AddAccessRule", "AddAuditRule", "AuditRuleFactory", "GetAccessRules", "GetAuditRules", "GetGroup", "GetOwner", "GetSecurityDescriptorBinaryForm", "GetSecurityDescriptorSddlForm", "ModifyAccessRule", "ModifyAuditRule", "PurgeAccessRules", "PurgeAuditRules",
            "RemoveAccessRule", "RemoveAccessRuleAll", "RemoveAccessRuleSpecific", "RemoveAuditRule", "RemoveAuditRuleAll", "RemoveAuditRuleSpecific", "ResetAccessRule", "SetAccessRule", "SetAccessRuleProtection", "SetAuditRule",
            "SetAuditRuleProtection", "SetGroup", "SetOwner", "SetSecurityDescriptorBinaryForm", "SetSecurityDescriptorSddlForm",
        ]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let ty = |t: String| Value::Type(Rc::new(rsh_core::types::Ty::Named(t.into())));
        let sd = self.sd.borrow();
        // Accounts that no longer exist are shown in SDDL form.
        let party = |b: &Option<Sid>, info: u32| match b {
            Some(b) => account_of(b).map_or_else(|| Value::string(sd.sddl(info)), Value::string),
            None => Value::Null,
        };
        Some(match n.to_ascii_lowercase().as_str() {
            "owner" => party(&sd.owner, OWNER_SECURITY_INFORMATION),
            "group" => party(&sd.group, GROUP_SECURITY_INFORMATION),
            "access" => Value::array(self.rules(false, true, true, false)),
            "audit" if sd.sacl.is_some() => Value::array(self.rules(true, true, true, false)),
            "sddl" => Value::string(sd.sddl(ALL_PARTS)),
            "accesstostring" => Value::string(self.text(false)),
            "audittostring" => Value::string(self.text(true)),
            "accessrighttype" => match enum_def(&format!("{ACCESS}{}", self.kind.rights())) {
                Some(d) => Value::Type(Rc::new(rsh_core::types::Ty::Enum(d))),
                None => Value::Null,
            },
            "accessruletype" => ty(format!("{ACCESS}{}AccessRule", self.kind.prefix())),
            "auditruletype" => ty(format!("{ACCESS}{}AuditRule", self.kind.prefix())),
            "areaccessrulesprotected" => Value::Bool(sd.control & DACL_PROTECTED != 0),
            "areauditrulesprotected" => Value::Bool(sd.control & SACL_PROTECTED != 0),
            "areaccessrulescanonical" => Value::Bool(sd.dacl.as_ref().is_none_or(|l| canonical(l))),
            "areauditrulescanonical" => Value::Bool(true),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        if l == "get_path" {
            return Some(sh.get_member(me, "PSPath"));
        }
        let sids = |v: Option<&Value>| v.is_some_and(|v| v.to_string_lossy().ends_with("SecurityIdentifier"));
        let is = |i: usize| a.get(i).is_some_and(|v| v.truthy());
        let audit = l.contains("audit");
        let plain = l.replace("audit", "access");
        Some(match (plain.as_str(), a.len()) {
            ("addaccessrule", 1) => self.change("add", audit, a.first()),
            ("removeaccessrule", 1) => self.change("remove", audit, a.first()),
            ("removeaccessruleall", 1) => self.change("removeall", audit, a.first()),
            ("removeaccessrulespecific", 1) => self.change("removespecific", audit, a.first()),
            ("setaccessrule", 1) => self.change("set", audit, a.first()),
            ("resetaccessrule", 1) if !audit => self.change("reset", audit, a.first()),
            ("modifyaccessrule", 3) => enum_arg(sh, "AccessControlModification", &a[0]).and_then(|m| {
                let verb = ["add", "set", "reset", "remove", "removeall", "removespecific"].get(m as usize).copied().unwrap_or("add");
                self.change(verb, audit, a.get(1))?;
                let _ = sh.set_member(&a[2], "Value", Value::Bool(true));
                Ok(Value::Bool(true))
            }),
            ("purgeaccessrules", 1) => to_sid(&a[0]).map(|sid| {
                let mut sd = self.sd.borrow_mut();
                if let Some(l) = if audit { &mut sd.sacl } else { &mut sd.dacl } {
                    l.retain(|a| a.flags & INHERITED != 0 || a.raw.is_some() || a.sid != sid);
                }
                Value::Empty
            }),
            ("getaccessrules", 3) => Ok(Value::array(self.rules(audit, is(0), is(1), sids(a.get(2))))),
            ("setaccessruleprotection", 2) => {
                self.protect(audit, is(0), is(1));
                Ok(Value::Empty)
            }
            ("accessrulefactory", 6) => new_rule(sh, self.kind == Kind::Key, audit, &[a[0].clone(), a[1].clone(), a[3].clone(), a[4].clone(), a[5].clone()]),
            ("getowner" | "getgroup", 1) => {
                let v = self.party(plain == "getgroup", sids(a.first()));
                match v.as_native::<Identity>() {
                    Some(i) if !i.account && !sids(a.first()) => unmapped(),
                    _ => Ok(v),
                }
            }
            ("setowner" | "setgroup", 1) => to_sid(&a[0]).map(|b| {
                let mut sd = self.sd.borrow_mut();
                if plain == "setowner" {
                    sd.owner = Some(b);
                } else {
                    sd.group = Some(b);
                }
                Value::Empty
            }),
            ("getsecuritydescriptorsddlform", 1) => Ok(Value::string(self.sd.borrow().sddl(section(&a[0])))),
            ("getsecuritydescriptorbinaryform", 0) => Ok(Value::bytes(&self.sd.borrow().bytes())),
            ("setsecuritydescriptorsddlform" | "setsecuritydescriptorbinaryform", 1 | 2) => {
                let new = if plain.contains("sddl") { Sd::from_sddl(&s(a, 0)) } else { bytes(sh, &a[0]).ok().and_then(|b| Sd::parse(&b)) };
                let Some(new) = new else { return Some(net_err("System.ArgumentException", if plain.contains("sddl") { "The SDDL form of a security descriptor object is invalid. (Parameter 'sddlForm')" } else { "The binary form of the security descriptor is invalid. (Parameter 'binaryForm')" })) };
                let part = a.get(1).map_or(ALL_PARTS, section);
                let mut sd = self.sd.borrow_mut();
                if part & OWNER_SECURITY_INFORMATION != 0 {
                    sd.owner = new.owner;
                }
                if part & GROUP_SECURITY_INFORMATION != 0 {
                    sd.group = new.group;
                }
                if part & DACL_SECURITY_INFORMATION != 0 {
                    sd.dacl = new.dacl;
                    sd.control = sd.control & !(DACL_PROTECTED | DACL_AUTO) | new.control & (DACL_PROTECTED | DACL_AUTO);
                }
                if part & SACL_SECURITY_INFORMATION != 0 {
                    sd.sacl = new.sacl;
                    sd.control = sd.control & !SACL_PROTECTED | new.control & SACL_PROTECTED;
                }
                Ok(Value::Empty)
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- WindowsIdentity ------------------------------------------------------------------

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this object.
        unsafe { CloseHandle(self.0) };
    }
}
impl Token {
    fn own() -> std::io::Result<Token> {
        let mut h = null_mut();
        // SAFETY: plain query of the own process token.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(Token(h))
    }
    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> Vec<u64> {
        let mut n = 0;
        // SAFETY: the first call reports the size the second one needs.
        unsafe {
            GetTokenInformation(self.0, class, null_mut(), 0, &mut n);
            let mut b = vec![0u64; n as usize / 8 + 1];
            if GetTokenInformation(self.0, class, b.as_mut_ptr() as _, (b.len() * 8) as u32, &mut n) == 0 {
                b.clear();
            }
            b
        }
    }
    /// SID behind a pointer inside token information.
    unsafe fn copy(p: PSID) -> Sid {
        unsafe { std::slice::from_raw_parts(p as *const u8, GetLengthSid(p) as usize).to_vec() }
    }
    fn user(&self) -> Option<Sid> {
        let b = self.info(TokenUser);
        // SAFETY: a non-empty buffer holds a TOKEN_USER.
        (!b.is_empty()).then(|| unsafe { Self::copy((*(b.as_ptr() as *const TOKEN_USER)).User.Sid) })
    }
    fn groups(&self) -> Vec<Sid> {
        let b = self.info(TokenGroups);
        if b.is_empty() {
            return vec![];
        }
        // SAFETY: the buffer holds a TOKEN_GROUPS with the stated number of entries.
        unsafe {
            let g = &*(b.as_ptr() as *const TOKEN_GROUPS);
            std::slice::from_raw_parts(g.Groups.as_ptr(), g.GroupCount as usize).iter().filter(|x| x.Attributes & 0xC000_0000 != 0xC000_0000 && x.Attributes & 4 != 0).map(|x| Self::copy(x.Sid)).collect()
        }
    }
}

fn identity() -> R<Value> {
    let t = Token::own().map_err(|e| raise(Value::native(Exception::new("System.Security.SecurityException", &os_text(&e)))))?;
    let user = t.user().unwrap_or_default();
    let name = account_of(&user).unwrap_or_else(|| sid_text(&user));
    let own = t.info(TokenOwner);
    // SAFETY: a non-empty buffer holds a TOKEN_OWNER.
    let owner = if own.is_empty() { user.clone() } else { unsafe { Token::copy((*(own.as_ptr() as *const TOKEN_OWNER)).Owner) } };
    let is = |s: &str| Value::Bool(sid_text(&user) == s);
    Ok(obj(
        "System.Security.Principal.WindowsIdentity",
        [
            ("AuthenticationType", Value::str("NTLM")),
            ("ImpersonationLevel", Value::str("None")),
            ("IsAuthenticated", Value::Bool(true)),
            ("IsGuest", Value::Bool(sid_text(&user).ends_with("-501"))),
            ("IsSystem", is("S-1-5-18")),
            ("IsAnonymous", is("S-1-5-7")),
            ("Name", Value::string(name)),
            ("Owner", Identity::sid(&owner)),
            ("User", Identity::sid(&user)),
            ("Groups", Value::array(t.groups().iter().map(|g| Identity::sid(g)).collect())),
        ],
    ))
}

struct Principal(Value);
impl NativeObj for Principal {
    fn type_name(&self) -> Rc<str> {
        "System.Security.Principal.WindowsPrincipal".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Identity"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["IsInRole"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Identity").then(|| self.0.clone())
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !n.eq_ignore_ascii_case("IsInRole") || a.len() != 1 {
            return None;
        }
        let role = enum_def("System.Security.Principal.WindowsBuiltInRole");
        let sid = match &a[0] {
            v if v.as_native::<Identity>().is_some() => to_sid(v).ok(),
            Value::Str(t) => match role.and_then(|d| d.parse(t)) {
                Some(rid) => parse_sid(&format!("S-1-5-32-{rid}")),
                None => sid_of(t),
            },
            v => v.as_i64().and_then(|rid| parse_sid(&format!("S-1-5-32-{rid}"))),
        };
        let mut r = 0;
        if let Some(b) = sid {
            // SAFETY: a valid SID; no token means the one of this thread.
            unsafe { CheckTokenMembership(null_mut(), b.as_ptr() as _, &mut r) };
        }
        Some(Ok(Value::Bool(r != 0)))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- constructors ------------------------------------------------------------------------

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    if let Some(t) = ty.strip_prefix(ACCESS) {
        let kind = match t {
            "FileSystemAccessRule" => return Some(new_rule(sh, false, false, a)),
            "FileSystemAuditRule" => return Some(new_rule(sh, false, true, a)),
            "RegistryAccessRule" => return Some(new_rule(sh, true, false, a)),
            "RegistryAuditRule" => return Some(new_rule(sh, true, true, a)),
            "FileSecurity" => Kind::File,
            "DirectorySecurity" => Kind::Dir,
            "RegistrySecurity" => Kind::Key,
            _ => return None,
        };
        if a.len() == 2 {
            let p = sh.resolve_fs_path(&s(a, 0));
            return Some(Sd::read(&p, SE_FILE_OBJECT, false).map(|d| Security::new(kind, d)).or_else(|e| net_err("System.IO.IOException", os_text(&Error::from_raw_os_error(e as i32)))));
        }
        return Some(Ok(Security::new(kind, Sd { dacl: Some(vec![]), ..Default::default() })));
    }
    let t = ty.strip_prefix(PRINCIPAL)?;
    Some(match (t, a.len()) {
        ("NTAccount", 1) if s(a, 0).is_empty() => net_err("System.ArgumentException", "Value cannot be an empty string. (Parameter 'name')"),
        ("NTAccount", 1) => Ok(Identity::account(&*s(a, 0))),
        ("NTAccount", 2) => Ok(Identity::account(format!("{}\\{}", s(a, 0), s(a, 1)))),
        ("SecurityIdentifier", 1) => match parse_sid(&s(a, 0)) {
            Some(b) => Ok(Identity::sid(&b)),
            None => net_err("System.ArgumentException", "Value was invalid. (Parameter 'sddlForm')"),
        },
        ("SecurityIdentifier", 2) => match &a[0] {
            Value::Array(_) => bytes(sh, &a[0]).and_then(|b| {
                let b = &b[(a[1].as_i64().unwrap_or(0) as usize).min(b.len())..];
                match sid_len(b) {
                    Some(n) => Ok(Identity::sid(&b[..n])),
                    None => net_err("System.ArgumentException", "Invalid value. (Parameter 'binaryForm')"),
                }
            }),
            v => {
                let k = v.as_i64().or_else(|| enum_def("System.Security.Principal.WellKnownSidType")?.parse(&v.to_string_lossy())).unwrap_or(-1);
                let dom = if a[1].is_null() { None } else { parse_sid(&a[1].to_string_lossy()) };
                let (mut b, mut n) = (vec![0u8; 68], 68u32);
                // SAFETY: the buffer has the maximum size of a SID.
                let ok = unsafe { CreateWellKnownSid(k as i32, dom.as_ref().map_or(null_mut(), |d| d.as_ptr() as _), b.as_mut_ptr() as _, &mut n) } != 0;
                if ok { Ok(Identity::sid(&b[..n as usize])) } else { net_err("System.ArgumentException", os_text(&Error::last_os_error())) }
            }
        },
        ("WindowsPrincipal", 1) => Ok(Value::native(Principal(a[0].clone()))),
        _ => return None,
    })
}

fn statics(_: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    match (ty.strip_prefix(PRINCIPAL)?, m.to_ascii_lowercase().as_str(), a) {
        ("WindowsIdentity", "getcurrent", Some(_)) => Some(identity()),
        ("SecurityIdentifier", "maxbinarylength", None) => Some(Ok(Value::Int(68))),
        ("SecurityIdentifier", "minbinarylength", None) => Some(Ok(Value::Int(8))),
        _ => None,
    }
}

// ---- the commands ----------------------------------------------------------------------------

/// Holds privileges the user may enable for one call; none if not granted.
struct Privileges(Token, Vec<TOKEN_PRIVILEGES>);
impl Privileges {
    fn take(l: &[&str]) -> Option<Self> {
        let mut h = null_mut();
        // SAFETY: works on the token of this process; the earlier state is kept for `drop`.
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES, &mut h) == 0 {
                return None;
            }
            let mut p = Privileges(Token(h), vec![]);
            for n in l {
                let mut new: TOKEN_PRIVILEGES = std::mem::zeroed();
                new.PrivilegeCount = 1;
                new.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
                if LookupPrivilegeValueW(null(), wide(n).as_ptr(), &mut new.Privileges[0].Luid) == 0 {
                    continue;
                }
                let (mut old, mut len): (TOKEN_PRIVILEGES, u32) = (std::mem::zeroed(), 0);
                if AdjustTokenPrivileges(h, 0, &new, size_of::<TOKEN_PRIVILEGES>() as u32, &mut old, &mut len) != 0 && old.PrivilegeCount == 1 {
                    p.1.push(old);
                }
            }
            Some(p)
        }
    }
}
impl Drop for Privileges {
    fn drop(&mut self) {
        for p in &self.1 {
            // SAFETY: restores what `take` changed.
            unsafe { AdjustTokenPrivileges(self.0.0, 0, p, 0, null_mut(), null_mut()) };
        }
    }
}

/// Name and object kind of a location for the security functions.
fn object_name(l: &Loc) -> Option<(String, SE_OBJECT_TYPE)> {
    match l.prov.name() {
        "FileSystem" => Some((l.path.clone(), SE_FILE_OBJECT)),
        "Registry" => {
            let (hive, rest) = l.path.split_once('\\').unwrap_or((&l.path, ""));
            let h = match hive.to_ascii_uppercase().as_str() {
                "HKEY_LOCAL_MACHINE" => "MACHINE",
                "HKEY_CURRENT_USER" => "CURRENT_USER",
                "HKEY_CLASSES_ROOT" => "CLASSES_ROOT",
                "HKEY_USERS" => "USERS",
                "HKEY_CURRENT_CONFIG" => "CONFIG",
                _ => return None,
            };
            Some((if rest.is_empty() { h.into() } else { format!("{h}\\{rest}") }, SE_REGISTRY_KEY))
        }
        _ => None,
    }
}

fn chosen(cx: &Cx, l: &Loc) -> bool {
    let n = l.name();
    let hit = |p: &Rc<str>| Wildcard::new(p, true).is_match(&n);
    let inc = cx.args.strs("Include");
    (inc.is_empty() || inc.iter().any(hit)) && !cx.args.strs("Exclude").iter().any(hit) && cx.str("Filter").is_none_or(|f| hit(&f))
}

/// Paths named by the arguments or by an input object.
fn targets(cx: &mut Cx) -> (Vec<Rc<str>>, bool) {
    if let Some(o) = cx.args.get("InputObject").cloned() {
        for n in ["PSPath", "FullName", "Path"] {
            if let Ok(Some(p)) = cx.sh.try_member(&o, n) {
                if !p.is_null() {
                    return (vec![p.to_str()], true);
                }
            }
        }
        return (vec![o.to_str()], true);
    }
    let (mut p, lit) = cx.paths();
    if p.is_empty() {
        p.push(".".into());
    }
    (p, lit)
}

fn read_acl(l: &Loc, audit: bool) -> Option<Result<Value, u32>> {
    let (name, kind) = object_name(l)?;
    let _held = audit.then(|| Privileges::take(&["SeSecurityPrivilege"]));
    Some(Sd::read(&name, kind, audit).map(|d| {
        let dir = kind == SE_FILE_OBJECT && std::path::Path::new(&name).is_dir();
        let v = Security::new(if kind == SE_REGISTRY_KEY { Kind::Key } else if dir { Kind::Dir } else { Kind::File }, d);
        decorate(&v, l, dir);
        if let Value::Native(n) = &v {
            if let Some(m) = &mut *n.0.extra.borrow_mut() {
                m.0.retain(|x| &*x.0 != "PSIsContainer");
            }
        }
        v
    }))
}

fn denied(cx: &mut Cx, code: u32, l: &Loc, id: &str) -> R<()> {
    const PRIVILEGE_NOT_HELD: u32 = 1314;
    let e = Error::from_raw_os_error(code as i32);
    match code {
        PRIVILEGE_NOT_HELD => cx.err("System.Security.AccessControl.PrivilegeNotHeldException", "The process does not possess the 'SeSecurityPrivilege' privilege which is required for this operation.", "System.Security.AccessControl.PrivilegeNotHeldException", "PermissionDenied", Value::string(l.display())),
        5 if id == "SetAcl_OperationNotSupported" => cx.err("System.UnauthorizedAccessException", "Attempted to perform an unauthorized operation.", "System.UnauthorizedAccessException", "PermissionDenied", Value::string(l.display())),
        5 => cx.err("System.UnauthorizedAccessException", "Attempted to perform an unauthorized operation.", "System.UnauthorizedAccessException", "OpenError", Value::Null),
        _ => cx.err("System.InvalidOperationException", os_text(&e), id, "InvalidOperation", Value::string(l.display())),
    }
}

fn get_acl(cx: &mut Cx) -> R<()> {
    let (paths, literal) = targets(cx);
    let audit = cx.switch("Audit");
    for p in paths {
        let found = match cx.sh.expand_path(&p, literal, false) {
            Ok(l) => l,
            Err(Flow::Throw(e)) => {
                let m = e.message();
                cx.err("System.Management.Automation.ItemNotFoundException", m, "GetAcl_PathNotFound_Exception", "ObjectNotFound", Value::Null)?;
                continue;
            }
            Err(e) => return Err(e),
        };
        for l in found.into_iter().filter(|l| chosen(cx, l)).collect::<Vec<_>>() {
            match read_acl(&l, audit) {
                Some(Ok(v)) => cx.write(v)?,
                Some(Err(e)) => denied(cx, e, &l, "GetAcl_OperationNotSupported")?,
                None => cx.err("System.Management.Automation.PSNotSupportedException", format!("Cannot perform the operation because it is not supported on the object found in path {}.", l.display()), "GetAcl_OperationNotSupported", "NotImplemented", Value::Null)?,
            }
        }
    }
    Ok(())
}

fn set_acl(cx: &mut Cx) -> R<()> {
    let given = if cx.args.has("AclObject") { cx.args.val("AclObject") } else { cx.input.clone() };
    let text = match &given {
        Value::Str(t) => Some(t.to_string()),
        _ => None,
    };
    let from = given.as_native::<Security>();
    let new = match (&from, &text) {
        (Some(s), _) => s.sd.borrow().clone(),
        // A bare SDDL text is accepted as well.
        (None, Some(t)) => match Sd::from_sddl(t) {
            Some(d) => d,
            None => return cx.err("System.ArgumentException", "AclObject", "SetAcl_AclObject", "InvalidArgument", given.clone()),
        },
        _ => return cx.err("System.ArgumentException", "AclObject", "SetAcl_AclObject", "InvalidArgument", given.clone()),
    };
    let (paths, literal) = targets(cx);
    for p in paths {
        let found = match cx.sh.expand_path(&p, literal, false) {
            Ok(l) => l,
            r => match cx.soften(r)? {
                Some(l) => l,
                None => continue,
            },
        };
        for l in found.into_iter().filter(|l| chosen(cx, l)).collect::<Vec<_>>() {
            let Some((name, kind)) = object_name(&l) else {
                cx.err("System.Management.Automation.PSNotSupportedException", format!("Cannot perform the operation because it is not supported on the object found in path {}.", l.display()), "SetAcl_OperationNotSupported", "NotImplemented", Value::Null)?;
                continue;
            };
            if !cx.should_process(&l.display(), "Set-Acl")? {
                continue;
            }
            // Only parts that differ are written: owner and audit entries need privileges.
            let old = Sd::read(&name, kind, false).unwrap_or_default();
            let mut info = 0;
            if new.dacl.is_some() {
                info |= DACL_SECURITY_INFORMATION | if new.control & DACL_PROTECTED != 0 { PROTECTED_DACL_SECURITY_INFORMATION } else { UNPROTECTED_DACL_SECURITY_INFORMATION };
            }
            if new.owner.is_some() && new.owner != old.owner {
                info |= OWNER_SECURITY_INFORMATION;
            }
            if new.group.is_some() && new.group != old.group {
                info |= GROUP_SECURITY_INFORMATION;
            }
            if new.sacl.is_some() {
                info |= SACL_SECURITY_INFORMATION | if new.control & SACL_PROTECTED != 0 { PROTECTED_SACL_SECURITY_INFORMATION } else { UNPROTECTED_SACL_SECURITY_INFORMATION };
            }
            let held = Privileges::take(if new.sacl.is_some() { &["SeRestorePrivilege", "SeSecurityPrivilege"] } else { &["SeRestorePrivilege"] });
            let done = new.write(&name, kind, info);
            drop(held);
            if let Err(e) = done {
                if e == 1307 {
                    cx.err("System.InvalidOperationException", "The security identifier is not allowed to be the owner of this object.", "System.InvalidOperationException", "InvalidOperation", Value::string(l.display()))?;
                } else {
                    denied(cx, e, &l, "SetAcl_OperationNotSupported")?;
                }
                continue;
            }
            if cx.switch("Passthru") {
                cx.write(given.clone())?;
            }
        }
    }
    Ok(())
}

fn leaf(sh: &mut Shell, v: &Value) -> R<String> {
    Ok(sh.get_member(v, "PSChildName")?.to_string_lossy())
}
fn folder(sh: &mut Shell, v: &Value) -> R<String> {
    let p = sh.get_member(v, "PSParentPath")?.to_string_lossy();
    Ok(p.rsplit_once("::").map_or(p.clone(), |x| x.1.to_string()))
}

const SECURITY: &[&str] = &["System.Security.AccessControl.FileSecurity", "System.Security.AccessControl.DirectorySecurity", "System.Security.AccessControl.RegistrySecurity"];
static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: SECURITY,
        group: None,
        kind: ViewKind::List(&[col("Path", 0, P("Path")), col("Owner", 0, P("Owner")), col("Group", 0, P("Group")), col("Access", 0, P("AccessToString")), col("Audit", 0, P("AuditToString")), col("Sddl", 0, P("Sddl"))]),
    },
    ViewDef { types: SECURITY, group: Some(("    Directory: ", F(folder))), kind: ViewKind::Table { cols: &[col("Path", 0, F(leaf)), col("Owner", 0, P("Owner")), col("Access", 0, P("AccessToString"))], autosize: true } },
];

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("get-acl", CmdletEntry::Proc(get_acl)), ("set-acl", CmdletEntry::Proc(set_acl))]);
    rsh_core::format::register_views(VIEWS);
    sh.ext.statics.push(Rc::new(statics));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(t: &str) -> Vec<Ace> {
        Sd::from_sddl(t).unwrap().dacl.unwrap()
    }
    fn shown(l: Vec<Ace>) -> String {
        Sd { dacl: Some(l), ..Default::default() }.sddl(DACL_SECURITY_INFORMATION)
    }

    #[test]
    fn descriptors_survive_a_round_trip() {
        let t = "O:BAG:SYD:PAI(D;;FR;;;BG)(A;OICI;FA;;;BA)(A;OICIID;0x1200a9;;;BU)";
        let d = Sd::from_sddl(t).unwrap();
        assert_eq!(Sd::parse(&d.bytes()).unwrap().sddl(ALL_PARTS), t);
    }

    #[test]
    fn rules_merge_and_split() {
        let mut l = acl("D:(A;ID;FA;;;SY)");
        insert(&mut l, acl("D:(A;;FR;;;WD)").remove(0));
        insert(&mut l, acl("D:(D;;FW;;;BG)").remove(0));
        insert(&mut l, acl("D:(A;;0x2;;;WD)").remove(0));
        assert_eq!(shown(l.clone()), "D:(D;;FW;;;BG)(A;;0x12008b;;;WD)(A;ID;FA;;;SY)");
        remove(&mut l, &acl("D:(A;;0x2;;;WD)")[0]);
        assert_eq!(shown(l), "D:(D;;FW;;;BG)(A;;FR;;;WD)(A;ID;FA;;;SY)");
        // Taking away the entry for child files leaves the rest.
        let mut l = acl("D:(A;OICI;FA;;;BA)");
        remove(&mut l, &acl("D:(A;OIIO;FA;;;BA)")[0]);
        assert_eq!(shown(l), "D:(A;CI;FA;;;BA)");
    }

    #[test]
    fn entries_are_sorted_by_account() {
        assert_eq!(shown(acl("D:(A;;FA;;;BA)(A;;FR;;;SY)(A;;FW;;;SY)(A;;FR;;;WD)(A;ID;FA;;;BA)(A;ID;FA;;;SY)")), "D:(A;;FR;;;WD)(A;;0x12019f;;;SY)(A;;FA;;;BA)(A;ID;FA;;;BA)(A;ID;FA;;;SY)");
        // Out of order: left alone.
        let odd = "D:(A;;FA;;;WD)(D;;FR;;;BG)";
        assert_eq!(shown(acl(odd)), odd);
    }

    #[test]
    fn broken_descriptors_are_rejected() {
        let b = Sd::from_sddl("O:BAD:(A;;FA;;;WD)").unwrap().bytes();
        for n in 0..b.len() {
            let _ = Sd::parse(&b[..n]);
        }
        for i in 0..b.len() {
            let mut x = b.clone();
            x[i] = 0xff;
            let _ = Sd::parse(&x);
        }
    }
}
