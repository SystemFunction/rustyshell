//! `SecurityIdentifier` and `NTAccount`.

use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::value::*;
use std::rc::Rc;
use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::*;

const SID: &str = "System.Security.Principal.SecurityIdentifier";
const ACCOUNT: &str = "System.Security.Principal.NTAccount";

/// A security identifier in its binary form.
#[derive(Clone, PartialEq, Eq)]
pub struct Sid(pub Vec<u8>);

impl Sid {
    /// Copies the identifier behind a pointer from Windows.
    pub fn from_ptr(p: PSID) -> Option<Sid> {
        unsafe {
            if p.0.is_null() || !IsValidSid(p).as_bool() {
                return None;
            }
            Some(Sid(std::slice::from_raw_parts(p.0 as *const u8, GetLengthSid(p) as usize).to_vec()))
        }
    }
    pub fn parse(s: &str) -> Option<Sid> {
        if !s.get(..2)?.eq_ignore_ascii_case("S-") {
            return None;
        }
        unsafe {
            let mut p = PSID::default();
            ConvertStringSidToSidW(&HSTRING::from(s), &mut p).ok()?;
            let r = Sid::from_ptr(p);
            LocalFree(Some(HLOCAL(p.0)));
            r
        }
    }
    fn ptr(&self) -> PSID {
        PSID(self.0.as_ptr() as *mut _)
    }
    pub fn text(&self) -> String {
        unsafe {
            let mut s = PWSTR::null();
            if ConvertSidToStringSidW(self.ptr(), &mut s).is_err() {
                return String::new();
            }
            let r = s.to_string().unwrap_or_default();
            LocalFree(Some(HLOCAL(s.0 as *mut _)));
            r
        }
    }
    /// `DOMAIN\name` of the account.
    pub fn account(&self) -> Option<String> {
        let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
        let (mut n, mut d) = (256u32, 256u32);
        let mut kind = SID_NAME_USE::default();
        unsafe { LookupAccountSidW(None, self.ptr(), Some(PWSTR(name.as_mut_ptr())), &mut n, Some(PWSTR(domain.as_mut_ptr())), &mut d, &mut kind).ok()? };
        let (n, d) = (String::from_utf16_lossy(&name[..n as usize]), String::from_utf16_lossy(&domain[..d as usize]));
        Some(if d.is_empty() { n } else { format!("{d}\\{n}") })
    }
    pub fn of_account(name: &str) -> Option<Sid> {
        let mut sid = [0u8; 68];
        let mut domain = [0u16; 256];
        let (mut n, mut d) = (sid.len() as u32, 256u32);
        let mut kind = SID_NAME_USE::default();
        unsafe { LookupAccountNameW(None, &HSTRING::from(name), Some(PSID(sid.as_mut_ptr() as *mut _)), &mut n, Some(PWSTR(domain.as_mut_ptr())), &mut d, &mut kind).ok()? };
        Sid::from_ptr(PSID(sid.as_mut_ptr() as *mut _))
    }
}

fn unmapped<T>() -> R<T> {
    throw("System.Security.Principal.IdentityNotMappedException", "Some or all identity references could not be translated.", "IdentityNotMappedException", "NotSpecified", Value::Null)
}

/// Name of the type a script passes to `Translate`.
fn wanted(v: &Value) -> String {
    match v {
        Value::Type(t) => t.full_name(),
        v => v.to_string_lossy(),
    }
}

impl NativeObj for Sid {
    fn type_name(&self) -> Rc<str> {
        SID.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        [SID, "System.Security.Principal.IdentityReference", "System.Object"].map(Rc::from).to_vec()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["BinaryLength", "AccountDomainSid", "Value"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["IsAccountSid", "Translate"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "binarylength" => Value::Int(self.0.len() as i32),
            "value" => Value::string(self.text()),
            "accountdomainsid" => {
                let t = self.text();
                match (t.starts_with("S-1-5-21-"), t.rsplit_once('-')) {
                    (true, Some((d, _))) if t.matches('-').count() == 7 => Sid::parse(d).map_or(Value::Null, Value::native),
                    _ => Value::Null,
                }
            }
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("isaccountsid", []) => Some(Ok(Value::Bool(self.text().starts_with("S-1-5-21-")))),
            ("translate", [t]) => Some(if wanted(t).ends_with("SecurityIdentifier") {
                Ok(Value::native(self.clone()))
            } else {
                self.account().map_or_else(unmapped, |a| Ok(Value::native(Account(a.into()))))
            }),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        self.text()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Sid>().is_some_and(|o| o == self)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub struct Account(pub Rc<str>);

impl NativeObj for Account {
    fn type_name(&self) -> Rc<str> {
        ACCOUNT.into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        [ACCOUNT, "System.Security.Principal.IdentityReference", "System.Object"].map(Rc::from).to_vec()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["Value".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Translate"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Value").then(|| Value::Str(self.0.clone()))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match (n.to_ascii_lowercase().as_str(), a) {
            ("translate", [t]) => Some(if wanted(t).ends_with("NTAccount") {
                Ok(Value::native(Account(self.0.clone())))
            } else {
                Sid::of_account(&self.0).map_or_else(unmapped, |s| Ok(Value::native(s)))
            }),
            _ => None,
        }
    }
    fn to_str(&self) -> String {
        self.0.to_string()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<Account>().is_some_and(|o| o.0.eq_ignore_ascii_case(&self.0))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn construct(_: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    match (ty, a) {
        (SID, [Value::Str(s)]) => Some(match Sid::parse(s) {
            Some(s) => Ok(Value::native(s)),
            None => throw("System.ArgumentException", "Value was invalid. (Parameter 'sddlForm')", "ArgumentException", "NotSpecified", Value::Null),
        }),
        (SID, [Value::Array(b), i]) => {
            let bytes: Vec<u8> = b.items.borrow().iter().filter_map(|x| x.as_i64()).map(|x| x as u8).skip(i.as_i64()? as usize).collect();
            // Revision, count of parts, authority, parts.
            let len = 8 + 4 * *bytes.get(1)? as usize;
            if bytes.len() < len {
                return Some(throw("System.ArgumentException", "Value was invalid. (Parameter 'binaryForm')", "ArgumentException", "NotSpecified", Value::Null));
            }
            Some(Ok(Value::native(Sid(bytes[..len].to_vec()))))
        }
        (ACCOUNT, [n]) => Some(Ok(Value::native(Account(n.to_str())))),
        (ACCOUNT, [d, n]) => Some(Ok(Value::native(Account(format!("{}\\{}", d.to_str(), n.to_str()).into())))),
        _ => None,
    }
}

pub fn statics(sh: &mut Shell, ty: &str, name: &str, args: Option<&[Value]>) -> Option<R<Value>> {
    match (name, args) {
        ("op_Implicit", Some([v @ Value::Str(s)])) => Some(construct(sh, ty, std::slice::from_ref(v))?.or_else(|e| {
            let why = match &e {
                Flow::Throw(e) => e.exception_message(),
                _ => return Err(e),
            };
            throw("System.Management.Automation.PSInvalidCastException", format!("Cannot convert value \"{s}\" to type \"{ty}\". Error: \"{why}\""), "InvalidCastConstructorException", "InvalidArgument", Value::Null)
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let s = Sid::parse("S-1-5-32-544").unwrap();
        assert_eq!(s.text(), "S-1-5-32-544");
        assert_eq!(s.0.len(), 16);
        assert!(Sid::parse("BA").is_none());
        let name = Sid::parse("S-1-5-18").unwrap().account().unwrap();
        assert_eq!(Sid::of_account(&name).unwrap().text(), "S-1-5-18");
    }
}
