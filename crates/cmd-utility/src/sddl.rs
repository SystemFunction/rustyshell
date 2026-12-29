//! ConvertFrom-SddlString.

use crate::add;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use std::rc::Rc;

/// Named access rights: type, then value and name in ascending order.
const RIGHTS: &[(&str, &str)] = &[
    ("FileSystemRights", "1 ReadData,2 WriteData,4 AppendData,8 ReadExtendedAttributes,16 WriteExtendedAttributes,32 ExecuteFile,64 DeleteSubdirectoriesAndFiles,128 ReadAttributes,256 WriteAttributes,278 Write,65536 Delete,131072 ReadPermissions,131209 Read,131241 ReadAndExecute,197055 Modify,262144 ChangePermissions,524288 TakeOwnership,1048576 Synchronize,2032127 FullControl"),
    ("RegistryRights", "1 QueryValues,2 SetValue,4 CreateSubKey,8 EnumerateSubKeys,16 Notify,32 CreateLink,65536 Delete,131072 ReadPermissions,131078 WriteKey,131097 ExecuteKey,262144 ChangePermissions,524288 TakeOwnership,983103 FullControl"),
    ("ActiveDirectoryRights", "1 CreateChild,2 DeleteChild,4 ListChildren,8 Self,16 ReadProperty,32 WriteProperty,64 DeleteTree,128 ListObject,256 ExtendedRight,65536 Delete,131072 ReadControl,131076 GenericExecute,131112 GenericWrite,131220 GenericRead,262144 WriteDacl,524288 WriteOwner,983551 GenericAll,1048576 Synchronize,16777216 AccessSystemSecurity"),
    ("MutexRights", "1 Modify,65536 Delete,131072 ReadPermissions,262144 ChangePermissions,524288 TakeOwnership,1048576 Synchronize,2031617 FullControl"),
    ("SemaphoreRights", "2 Modify,65536 Delete,131072 ReadPermissions,262144 ChangePermissions,524288 TakeOwnership,1048576 Synchronize,2031619 FullControl"),
    ("EventWaitHandleRights", "2 Modify,65536 Delete,131072 ReadPermissions,262144 ChangePermissions,524288 TakeOwnership,1048576 Synchronize,2031619 FullControl"),
];

/// Names of all rights a mask contains; equal values count once.
fn rights(mask: u32, only: Option<&str>) -> Vec<&'static str> {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut v = vec![];
    for (ty, list) in RIGHTS {
        if only.is_some_and(|o| !o.eq_ignore_ascii_case(ty)) {
            continue;
        }
        for e in list.split(',') {
            let Some((n, name)) = e.split_once(' ') else { continue };
            let n: u32 = n.parse().unwrap_or(0);
            if seen.insert(n) && mask & n == n {
                v.push(name);
            }
        }
    }
    v.sort_by_key(|n| n.to_ascii_uppercase());
    v
}

#[derive(Clone, PartialEq)]
struct Ace {
    kind: u8,
    flags: u8,
    mask: u32,
    sid: Vec<u8>,
}

impl Ace {
    fn qualifier(&self) -> &'static str {
        ["AccessAllowed", "AccessDenied", "SystemAudit", "SystemAlarm"].get(self.kind as usize).copied().unwrap_or("AccessAllowed")
    }
    fn flag_text(&self) -> String {
        let mut v = vec![];
        let mut f = self.flags;
        for (n, name) in [(1, "ObjectInherit"), (2, "ContainerInherit"), (4, "NoPropagateInherit"), (8, "InheritOnly"), (16, "Inherited"), (64, "SuccessfulAccess"), (128, "FailedAccess")] {
            if f & 192 == 192 && n == 64 {
                v.push("AuditFlags");
                f &= !192;
            } else if f & n != 0 {
                v.push(name);
            }
        }
        v.join(", ")
    }
}

/// Order and merging that .NET applies to a list for objects without children.
fn canonical(list: Vec<Ace>) -> Vec<Ace> {
    let mut v: Vec<Ace> = vec![];
    for mut a in list {
        if a.flags & 8 != 0 {
            continue;
        }
        a.flags &= !15;
        if a.mask == 0 {
            continue;
        }
        match v.iter_mut().find(|b| b.kind == a.kind && b.flags == a.flags && b.sid == a.sid) {
            Some(b) => b.mask |= a.mask,
            None => v.push(a),
        }
    }
    let inherited = |a: &Ace| a.flags & 16 != 0;
    let (mut own, rest): (Vec<_>, Vec<_>) = v.into_iter().partition(|a| !inherited(a));
    own.sort_by(|a, b| (a.kind != 1, &a.sid).cmp(&(b.kind != 1, &b.sid)));
    own.extend(rest);
    own
}

struct Descriptor {
    owner: Option<Vec<u8>>,
    group: Option<Vec<u8>>,
    dacl: Vec<Ace>,
    sacl: Vec<Ace>,
    control: u16,
}

#[cfg(windows)]
mod os {
    use super::*;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW};
    use windows_sys::Win32::Security::*;

    unsafe fn sid(p: PSID) -> Option<Vec<u8>> {
        (!p.is_null() && IsValidSid(p) != 0).then(|| std::slice::from_raw_parts(p as *const u8, GetLengthSid(p) as usize).to_vec())
    }

    unsafe fn aces(acl: *const ACL) -> Vec<Ace> {
        let mut v = vec![];
        if acl.is_null() {
            return v;
        }
        for i in 0..(*acl).AceCount as u32 {
            let mut p = std::ptr::null_mut();
            if GetAce(acl, i, &mut p) == 0 {
                break;
            }
            let h = &*(p as *const ACE_HEADER);
            // Kinds 0 to 3 share one layout; object entries carry up to two ids first.
            let body = p as *const u8;
            let mask = (body.add(4) as *const u32).read_unaligned();
            let (kind, at) = match h.AceType {
                k @ 0..=3 => (k, 8),
                k @ 5..=8 => {
                    let f = (body.add(8) as *const u32).read_unaligned();
                    (k - 5, 12 + 16 * (f & 1) as usize + 16 * (f >> 1 & 1) as usize)
                }
                k @ 9..=10 => (k - 9, 8),
                _ => continue,
            };
            if let Some(s) = sid(body.add(at) as PSID) {
                v.push(Ace { kind, flags: h.AceFlags, mask, sid: s });
            }
        }
        v
    }

    pub fn parse(text: &str) -> std::io::Result<Descriptor> {
        let w: Vec<u16> = text.encode_utf16().chain([0]).collect();
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), 1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let (mut o, mut g, mut d, mut s) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            let (mut present, mut default, mut control, mut rev) = (0, 0, 0u16, 0u32);
            GetSecurityDescriptorOwner(sd, &mut o, &mut default);
            GetSecurityDescriptorGroup(sd, &mut g, &mut default);
            GetSecurityDescriptorDacl(sd, &mut present, &mut d, &mut default);
            GetSecurityDescriptorSacl(sd, &mut present, &mut s, &mut default);
            GetSecurityDescriptorControl(sd, &mut control, &mut rev);
            let r = Descriptor { owner: sid(o), group: sid(g), dacl: canonical(aces(d)), sacl: canonical(aces(s)), control };
            LocalFree(sd as _);
            Ok(r)
        }
    }

    /// `DOMAIN\name` of an identifier.
    pub fn account(s: &[u8]) -> Option<String> {
        let (mut n, mut d) = ([0u16; 256], [0u16; 256]);
        let (mut nl, mut dl, mut u) = (256u32, 256u32, 0);
        let ok = unsafe { LookupAccountSidW(std::ptr::null(), s.as_ptr() as PSID, n.as_mut_ptr(), &mut nl, d.as_mut_ptr(), &mut dl, &mut u) };
        if ok == 0 {
            return None;
        }
        let (n, d) = (String::from_utf16_lossy(&n[..nl as usize]), String::from_utf16_lossy(&d[..dl as usize]));
        Some(if d.is_empty() { n } else { format!("{d}\\{n}") })
    }

    pub fn text(s: &[u8]) -> String {
        unsafe {
            let mut p = std::ptr::null_mut();
            if ConvertSidToStringSidW(s.as_ptr() as PSID, &mut p) == 0 {
                return String::new();
            }
            let n = (0..).take_while(|i| *p.add(*i) != 0).count();
            let t = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            LocalFree(p as _);
            t
        }
    }
}
#[cfg(not(windows))]
mod os {
    use super::*;
    pub fn parse(_: &str) -> std::io::Result<Descriptor> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn account(_: &[u8]) -> Option<String> {
        None
    }
    pub fn text(_: &[u8]) -> String {
        String::new()
    }
}

fn sid_obj(s: &Option<Vec<u8>>) -> Value {
    let Some(s) = s else { return Value::Null };
    let t = Value::string(os::text(s));
    let o = obj("System.Security.Principal.SecurityIdentifier", [("BinaryLength", Value::Int(s.len() as i32)), ("AccountDomainSid", Value::Null), ("Value", t.clone())]);
    with_text(&o, t);
    o
}

fn with_text(o: &Value, t: Value) {
    if let Value::Obj(p) = o {
        p.members.borrow_mut().set("ToString".into(), Member::Note(t));
    }
}

fn acl_obj(list: &[Ace], ty: &str) -> Value {
    let v = list
        .iter()
        .map(|a| {
            obj(
                "System.Security.AccessControl.CommonAce",
                [("AceQualifier", Value::str(a.qualifier())), ("AccessMask", Value::Int(a.mask as i32)), ("SecurityIdentifier", sid_obj(&Some(a.sid.clone()))), ("AceFlags", Value::string(if a.flags == 0 { "None".into() } else { a.flag_text() }))],
            )
        })
        .collect();
    Value::typed_array(rsh_core::types::Ty::Named(ty.into()), v)
}

fn convert(cx: &mut Cx) -> R<()> {
    let text = if cx.piped { cx.input.to_str() } else { cx.str("Sddl").unwrap_or_default() };
    let d = match os::parse(&text) {
        Ok(d) => d,
        Err(_) => {
            return throw("System.InvalidOperationException", "Cannot construct a security descriptor from the given SDDL due to the following error: The SDDL form of a security descriptor object is invalid. (Parameter 'sddlForm')", "InvalidSDDL", "InvalidArgument", Value::Str(text));
        }
    };
    let only = cx.args.has("Type").then(|| cx.args.val("Type").to_str());
    let name = |s: &Option<Vec<u8>>| s.as_deref().and_then(os::account).map_or(Value::Null, Value::string);
    let lines = |l: &[Ace]| {
        let v = l
            .iter()
            .map(|a| {
                let mut t = format!("{}: {}", os::account(&a.sid).unwrap_or_default(), a.qualifier());
                if a.flags != 0 {
                    t.push(' ');
                    t.push_str(&a.flag_text());
                }
                let r = rights(a.mask, only.as_deref());
                if !r.is_empty() {
                    t.push_str(&format!(" ({})", r.join(", ")));
                }
                Rc::from(t)
            })
            .map(Value::Str)
            .collect();
        Value::typed_array(rsh_core::types::Ty::String, v)
    };
    let raw = obj(
        "System.Security.AccessControl.CommonSecurityDescriptor",
        [
            ("IsContainer", Value::Bool(false)),
            ("IsDS", Value::Bool(false)),
            ("ControlFlags", Value::Int(d.control as i32)),
            ("Owner", sid_obj(&d.owner)),
            ("Group", sid_obj(&d.group)),
            ("SystemAcl", acl_obj(&d.sacl, "System.Security.AccessControl.SystemAcl")),
            ("DiscretionaryAcl", acl_obj(&d.dacl, "System.Security.AccessControl.DiscretionaryAcl")),
        ],
    );
    let (o, g, da, sa) = (name(&d.owner), name(&d.group), lines(&d.dacl), lines(&d.sacl));
    cx.write(obj("Microsoft.PowerShell.Commands.SecurityDescriptorInfo", [("Owner", o), ("Group", g), ("DiscretionaryAcl", da), ("SystemAcl", sa), ("RawDescriptor", raw)]))
}

pub fn register(sh: &mut Shell) {
    add(sh, &[("convertfrom-sddlstring", CmdletEntry::Proc(convert))]);
}
