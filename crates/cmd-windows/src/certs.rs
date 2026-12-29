//! The `Cert:` drive: store locations, stores and certificates.

use crate::x509::*;
use rsh_core::binder::{provider_params, ProviderArgs};
use rsh_core::datetime::{DateTime, TICKS_SEC};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::provider::{decorate, not_found_error, unsupported, Drive, Loc, Provider};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;
use windows::Win32::Security::Cryptography::{CERT_KEY_PROV_INFO_PROP_ID, CERT_STORE_ADD_ALWAYS};

const FILTERS: &str = "CodeSigningCert|switch||*::|;DocumentEncryptionCert|switch||*::|;SSLServerAuthentication|switch||*::|;DnsName|string||*::|;Eku|string[]||*::|;ExpiringInDays|int||*::|";

pub fn register(sh: &mut Shell) {
    provider_params("get-childitem", FILTERS);
    provider_params("get-item", FILTERS);
    provider_params("remove-item", "DeleteKey|switch||*::|");
    sh.ext.providers.push(Rc::new(Certs));
    let mut d = Drive::new("Cert", "Certificate", "");
    d.description = "X509 Certificate Provider".into();
    sh.state.drives.push(d);
}

/// What the provider parameters of the running command ask for.
struct Filter {
    archived: bool,
    code: bool,
    document: bool,
    server: bool,
    dns: Option<Wildcard>,
    eku: Option<Vec<Wildcard>>,
    /// Last moment in ticks of universal time.
    expiring: Option<i64>,
}

fn args(sh: &mut Shell) -> Rc<RefCell<ProviderArgs>> {
    sh.ext.get::<RefCell<ProviderArgs>>("provider-args")
}
fn on(a: &ProviderArgs, n: &str) -> bool {
    a.iter().any(|x| *x.0 == *n && x.1.truthy())
}

impl Filter {
    fn of(sh: &mut Shell) -> R<Filter> {
        let a = args(sh);
        let a = a.borrow();
        let val = |n: &str| a.iter().find(|x| *x.0 == *n).map(|x| x.1.clone());
        let expiring = match val("ExpiringInDays").and_then(|v| v.as_i64()) {
            Some(d) if d < 0 => {
                return throw(
                    "System.Management.Automation.ParameterBindingValidationException",
                    format!("Cannot validate argument on parameter 'ExpiringInDays'. The argument \"{d}\" cannot be validated because its value is not greater than or equal to zero."),
                    "ParameterArgumentValidationError",
                    "InvalidData",
                    Value::Null,
                )
            }
            d => d.map(|d| DateTime::now().to_utc().ticks + d * 86_400 * TICKS_SEC),
        };
        Ok(Filter {
            archived: on(&a, "Force"),
            code: on(&a, "CodeSigningCert"),
            document: on(&a, "DocumentEncryptionCert"),
            server: on(&a, "SSLServerAuthentication"),
            dns: val("DnsName").map(|v| Wildcard::new(&v.to_str(), true)),
            eku: val("Eku").map(|v| v.to_vec().iter().map(|v| Wildcard::new(&v.to_str(), true)).collect()),
            expiring,
        })
    }
    /// Only certificates can pass; containers are left out.
    fn active(&self) -> bool {
        self.code || self.document || self.server || self.dns.is_some() || self.eku.is_some() || self.expiring.is_some()
    }
    fn ok(&self, c: &Cert) -> bool {
        if !self.active() {
            return true;
        }
        let u = c.usages();
        let has = |o: &str| u.iter().any(|x| x == o);
        !(self.expiring.is_some_and(|t| c.not_after().to_utc().ticks >= t)
            || self.dns.as_ref().is_some_and(|w| !c.dns_names().iter().any(|n| w.is_match(&n.1)))
            || self.eku.as_ref().is_some_and(|w| u.is_empty() || w.first().is_some_and(|w| !u.iter().any(|o| w.is_match(o) || oid_name(o).is_some_and(|n| w.is_match(&n)))))
            || self.server && !has("1.3.6.1.5.5.7.3.1")
            || self.code && !(c.has_key() && has("1.3.6.1.5.5.7.3.3"))
            || self.document && !(has("1.3.6.1.4.1.311.80.1") && c.key_usage() & 0x30 != 0))
    }
}

fn parts(p: &str) -> Vec<&str> {
    p.split(['\\', '/']).filter(|s| !s.is_empty()).collect()
}
/// True for the computer, false for the user.
fn machine(p: &str) -> Option<bool> {
    [false, true].into_iter().find(|m| location_name(*m).eq_ignore_ascii_case(p))
}
fn has_store(m: bool, name: &str) -> bool {
    store_names(m).iter().any(|n| eq_ci(n, name))
}
fn open(m: bool, name: &str, archived: bool) -> R<Store> {
    check(Store::open(name, m, EXISTING | MAXIMUM | if archived { ARCHIVED } else { 0 }))
}

/// Refusals of the provider.
fn refuse<T>(msg: &str) -> R<T> {
    throw("System.InvalidOperationException", msg, "System.InvalidOperationException", "NotSpecified", Value::Null)
}
fn missing<T>(l: &Loc) -> R<T> {
    Err(Flow::Throw(Rc::new(not_found_error(&l.display()))))
}

/// The user's root store asks for consent in a window.
fn need_window(m: bool, store: &str) -> R<()> {
    let hidden = unsafe { windows::Win32::System::Console::GetConsoleWindow().is_invalid() };
    if !m && store.eq_ignore_ascii_case("Root") && hidden {
        return refuse("The operation is on user root store and UI is not allowed. ");
    }
    Ok(())
}

fn finish(v: Value, l: &Loc, container: bool) -> Value {
    decorate(&v, l, container);
    if parts(&l.path).len() == 1 {
        if let Value::Native(n) = &v {
            n.set_extra("PSParentPath", Member::Note(Value::str("")));
        }
    }
    v
}

pub struct Certs;

impl Certs {
    /// The certificate at a path, archived or not.
    fn cert(&self, l: &Loc) -> R<(bool, Cert)> {
        if let [m, s, t] = parts(&l.path)[..] {
            if let Some(m) = machine(m).filter(|m| has_store(*m, s)) {
                if let Some(c) = open(m, s, true)?.find(t) {
                    return Ok((m, c));
                }
            }
        }
        missing(l)
    }
}

impl Provider for Certs {
    fn name(&self) -> &'static str {
        "Certificate"
    }
    fn module(&self) -> &'static str {
        "Microsoft.PowerShell.Security"
    }
    fn nested(&self) -> bool {
        true
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool {
        match parts(p)[..] {
            [] => true,
            [m] => machine(m).is_some(),
            [m, s] => machine(m).is_some_and(|m| has_store(m, s)),
            [m, s, t] => {
                let old = on(&args(sh).borrow(), "Force");
                machine(m).is_some_and(|m| has_store(m, s) && open(m, s, old).is_ok_and(|s| s.find(t).is_some()))
            }
            _ => false,
        }
    }
    fn is_container(&self, _: &mut Shell, p: &str) -> bool {
        parts(p).len() < 3
    }
    fn names(&self, sh: &mut Shell, p: &str) -> R<Vec<(String, bool)>> {
        Ok(match parts(p)[..] {
            [] => vec![(location_name(false).into(), true), (location_name(true).into(), true)],
            [m] => machine(m).map(store_names).unwrap_or_default().into_iter().map(|n| (n, true)).collect(),
            [m, s] => {
                let Some(m) = machine(m) else { return Ok(vec![]) };
                let f = Filter::of(sh)?;
                open(m, s, f.archived)?.certs().iter().filter(|c| f.ok(c)).map(|c| (c.thumbprint(), false)).collect()
            }
            _ => vec![],
        })
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        prepare(sh)?;
        let f = Filter::of(sh)?;
        let p = parts(&l.path);
        // A filter hides every container.
        if p.len() < 3 && f.active() {
            return Ok(Value::Empty);
        }
        match p[..] {
            [] => Ok(Value::Empty),
            [m] => match machine(m) {
                Some(m) => Ok(finish(Value::native(Location(m)), l, true)),
                None => missing(l),
            },
            [m, s] => match machine(m) {
                Some(m) if has_store(m, s) => Ok(finish(Value::native(StoreObj::new(s, m)), l, true)),
                _ => missing(l),
            },
            [m, s, t] => {
                let Some(c) = machine(m).map(|m| open(m, s, f.archived)).transpose()?.and_then(|s| s.find(t)) else { return missing(l) };
                Ok(if f.ok(&c) { finish(Value::native(c), l, false) } else { Value::Empty })
            }
            _ => missing(l),
        }
    }
    fn children(&self, sh: &mut Shell, l: &Loc) -> R<Vec<Value>> {
        if let [m, s] = parts(&l.path)[..] {
            prepare(sh)?;
            let f = Filter::of(sh)?;
            let Some(m) = machine(m) else { return Ok(vec![]) };
            return Ok(open(m, s, f.archived)?.certs().into_iter().filter(|c| f.ok(c)).map(|c| finish(Value::native(c.clone()), &l.child(&c.thumbprint()), false)).collect());
        }
        let mut o = Vec::new();
        for (n, _) in self.names(sh, &l.path)? {
            o.push(self.item(sh, &l.child(&n))?);
        }
        Ok(o)
    }
    fn plan(&self, sh: &mut Shell, op: &str, l: &Loc, to: Option<&Loc>) -> R<Option<(String, String)>> {
        let p = parts(&l.path);
        let say = |a: &str, t: String| Ok(Some((a.to_string(), t)));
        match (op, &p[..]) {
            ("New", [m, _]) if machine(m) == Some(false) => refuse("Creating certificate stores under CurrentUser is not supported. "),
            ("New", [_, _]) => Ok(None),
            ("New", _) => refuse("You cannot create an item other than certificate store. "),
            ("Remove", [m, s, _]) => {
                need_window(machine(m) == Some(true), s)?;
                let keys = on(&args(sh).borrow(), "DeleteKey");
                say(if keys { "Remove certificate and its private key." } else { "Remove certificate" }, format!("Item: {} ", l.path))
            }
            ("Remove", [m, _]) if machine(m) != Some(true) => refuse("Deleting certificate stores under CurrentUser is not supported. "),
            // Stores that ship with the system stay.
            ("Remove", [_, s]) if built_in(s) => refuse(&format!("The store {s} is a built-in system store and cannot be deleted.")),
            ("Remove", [_, _]) => Ok(None),
            ("Remove", _) => refuse("You cannot remove a certificate container. "),
            ("Move", [m, s, t]) => {
                let to = to.unwrap_or(l);
                let b = parts(&to.path);
                if b.len() != 2 && !(b.len() == 3 && eq_ci(t, b[2])) {
                    return refuse("The destination is not a valid store. ");
                }
                if !eq_ci(m, b[0]) {
                    return refuse("You cannot move a certificate from user store to or from machine. ");
                }
                if eq_ci(s, b[1]) {
                    return refuse("You cannot move a certificate to the same store. ");
                }
                let m = machine(m) == Some(true);
                need_window(m, s)?;
                need_window(m, b[1])?;
                if !has_store(m, b[1]) {
                    return missing(to);
                }
                say("Move certificate", format!("Item: {} Destination: {}\\{} ", l.path, b[0], b[1]))
            }
            ("Move", _) => refuse("You cannot move a certificate container. "),
            _ => unsupported(),
        }
    }
    fn new_item(&self, sh: &mut Shell, l: &Loc, _: Option<&str>, _: Option<&Value>, _: bool) -> R<Value> {
        self.plan(sh, "New", l, None)?;
        check(Store::create(parts(&l.path)[1], true))?;
        self.item(sh, l)
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        self.plan(sh, "Remove", l, None)?;
        let keys = on(&args(sh).borrow(), "DeleteKey");
        let wipe = |sh: &mut Shell, m: bool, c: &Cert| -> R<()> {
            if keys && !c.has(CERT_KEY_PROV_INFO_PROP_ID) {
                sh.verbose("Private key skipped. The certificate has no private key association. ")?;
            }
            check(delete(c))?;
            if l.path.contains("UserDS") {
                check(open(m, "UserDS", true)?.commit())?;
            }
            if keys { check(delete_key(c)) } else { Ok(()) }
        };
        if let [_, s] = parts(&l.path)[..] {
            for c in open(true, s, true)?.certs() {
                wipe(sh, true, &c)?;
            }
            return check(Store::delete(s, true));
        }
        let (m, c) = self.cert(l)?;
        wipe(sh, m, &c)
    }
    /// The first half of a move; copies are not offered.
    fn copy(&self, sh: &mut Shell, from: &Loc, to: &Loc, _: bool) -> R<()> {
        if !sh.cmd.name.eq_ignore_ascii_case("Move-Item") {
            return unsupported();
        }
        self.plan(sh, "Move", from, Some(to))?;
        let (m, c) = self.cert(from)?;
        let s = open(m, parts(&to.path)[1], true)?;
        check(s.add(&c, CERT_STORE_ADD_ALWAYS))?;
        if to.path.contains("UserDS") { check(s.commit()) } else { Ok(()) }
    }
    fn props(&self, _: &mut Shell, _: &Loc) -> R<Vec<(String, Value)>> {
        no_props()
    }
    fn set_prop(&self, _: &mut Shell, _: &Loc, _: &str, _: &Value, _: Option<&str>) -> R<()> {
        no_props()
    }
    fn remove_prop(&self, _: &mut Shell, _: &Loc, _: &str) -> R<()> {
        no_props()
    }
}

fn no_props<T>() -> R<T> {
    throw(
        "System.Management.Automation.PSNotSupportedException",
        "Cannot use interface. The IPropertyCmdletProvider interface is not supported by this provider.",
        "NotSupported",
        "NotImplemented",
        Value::Null,
    )
}
