//! Host implementations of the .NET types scripts commonly use.

pub mod collections;
pub mod io;
pub mod linq;
pub mod meta;
pub mod regex;
pub mod statics;
pub mod text;

pub use collections::*;
pub use io::*;
pub use meta::*;
pub use regex::*;
pub use statics::{construct, set_static_prop, static_method, static_prop};
pub use text::*;

use crate::error::invalid_arg;
use crate::interp::Shell;
use crate::types::Ty;
use crate::value::*;
use std::rc::Rc;

pub fn names(n: &[&str]) -> Vec<Rc<str>> {
    n.iter().map(|x| Rc::from(*x)).collect()
}
pub fn s(a: &[Value], i: usize) -> Rc<str> {
    a.get(i).map_or_else(|| "".into(), |v| v.to_str())
}
pub fn int(sh: &mut Shell, a: &[Value], i: usize) -> R<i64> {
    match a.get(i) {
        Some(Value::Int(n)) => Ok(*n as i64),
        Some(v) => Ok(sh.convert(v, &Ty::Long)?.as_i64().unwrap_or(0)),
        None => Ok(0),
    }
}
pub fn f64_arg(sh: &mut Shell, a: &[Value], i: usize) -> R<f64> {
    match a.get(i) {
        Some(v) => match sh.convert(v, &Ty::Double)? {
            Value::Double(d) => Ok(d),
            _ => Ok(0.0),
        },
        None => Ok(0.0),
    }
}
pub fn bytes(sh: &mut Shell, v: &Value) -> R<Vec<u8>> {
    if let Value::Array(a) = v {
        let items = a.items.borrow();
        if matches!(a.elem, Ty::Byte) {
            return Ok(items.iter().map(|x| if let Value::Byte(b) = x { *b } else { 0 }).collect());
        }
    }
    let mut o = Vec::new();
    for x in v.to_vec() {
        if let Value::Byte(b) = sh.convert(&x, &Ty::Byte)? {
            o.push(b);
        }
    }
    Ok(o)
}

/// Parses text into a host type by name.
pub fn parse_native(ty: &str, s: &str) -> Option<Value> {
    match ty {
        "System.Version" => VersionObj::parse(s).map(Value::native),
        "System.Management.Automation.SemanticVersion" => SemVer::parse(s).map(Value::native),
        "System.Uri" => Some(Value::native(UriObj::new(s))),
        "System.Net.IPAddress" => IpObj::parse(s).map(Value::native),
        "System.Globalization.CultureInfo" => crate::culture::get(s).map(|c| Value::native(CultureObj(c))),
        "System.Net.Mail.MailAddress" => s.contains('@').then(|| {
            let (name, addr) = match s.split_once('<') {
                Some((n, a)) => (n.trim().trim_matches('"'), a.trim_end_matches('>').trim()),
                None => ("", s.trim()),
            };
            let (u, h) = addr.split_once('@').unwrap_or((addr, ""));
            obj("System.Net.Mail.MailAddress", [("DisplayName", Value::str(name)), ("User", Value::str(u)), ("Host", Value::str(h)), ("Address", Value::str(addr))])
        }),
        _ => None,
    }
}

/// Casts to host types: `[version]'1.2'`, `[regex]'x'`, `[xml]$text`.
pub fn convert_named(sh: &mut Shell, v: &Value, ty: &Ty) -> Option<R<Value>> {
    let full = ty.full_name();
    let base = full.split('`').next().unwrap();
    if let (Ty::Generic(..), Value::Array(_)) | (Ty::Generic(..), Value::Hash(_)) = (ty, v) {
        return construct(sh, &Rc::new(ty.clone()), std::slice::from_ref(v));
    }
    let bad = |what: &str| {
        // The caller adds the value and the type.
        Some(invalid_arg(what))
    };
    match base {
        "System.Version" => match v {
            Value::Double(_) | Value::Decimal(_) | Value::Str(_) | Value::Int(_) => {
                let t = if let Value::Int(i) = v { format!("{i}.0") } else { v.to_string_lossy() };
                match parse_native(base, &t) {
                    Some(x) => Some(Ok(x)),
                    None => bad("Version string portion was too short or too long. (Parameter 'input')"),
                }
            }
            Value::Native(n) if n.downcast::<SemVer>().is_some() => {
                let x = n.downcast::<SemVer>().unwrap();
                Some(Ok(text::version_from(x)))
            }
            _ => None,
        },
        "System.Management.Automation.SemanticVersion" if v.as_native::<VersionObj>().is_some() => construct(sh, &Rc::new(ty.clone()), std::slice::from_ref(v)),
        "System.Management.Automation.SemanticVersion" | "System.Net.IPAddress" | "System.Globalization.CultureInfo" | "System.Net.Mail.MailAddress" => match parse_native(base, &v.to_str()) {
            Some(x) => Some(Ok(x)),
            None if base.ends_with("IPAddress") => bad("An invalid IP address was specified."),
            None if base.ends_with("SemanticVersion") => bad(if v.to_str().is_empty() { "version" } else { "The input string '' was not in a correct format." }),
            None => bad("The input string was not in a correct format."),
        },
        "System.Uri" => Some(Ok(Value::native(UriObj::new(&v.to_str())))),
        "System.Text.RegularExpressions.Regex" => Some(RegexObj::create(&v.to_str(), 0)),
        // Types with a constructor that takes text.
        "System.Text.StringBuilder" | "System.IO.StringReader" | "System.IO.StreamReader" | "System.IO.StreamWriter" | "System.Threading.Mutex" if matches!(v, Value::Str(_)) => construct(sh, &Rc::new(ty.clone()), std::slice::from_ref(v)),
        "System.Text.Encoding" => match crate::encoding::Enc::from_value(v) {
            Some(e) => Some(Ok(Value::native(EncodingObj(e)))),
            None => bad("The encoding is not supported."),
        },
        "System.IO.FileInfo" => Some(Ok(FsItem::value(&sh.resolve_fs_path(&v.to_str()), Some(false)))),
        "System.IO.DirectoryInfo" => Some(Ok(FsItem::value(&sh.resolve_fs_path(&v.to_str()), Some(true)))),
        "System.Array" => Some(Ok(Value::array(v.to_vec()))),
        "System.Collections.IEnumerable" | "System.Collections.IList" | "System.Collections.ICollection" => Some(Ok(Value::array(v.to_vec()))),
        "System.Collections.IDictionary" => matches!(v, Value::Hash(_)).then(|| Ok(v.clone())),
        "System.IntPtr" | "System.UIntPtr" => v.as_i64().map(|i| Ok(Value::Long(i))),
        "System.Management.Automation.WildcardPattern" => Some(Ok(obj("System.Management.Automation.WildcardPattern", [("Pattern", Value::Str(v.to_str()))]))),
        "System.Management.Automation.ErrorRecord" => {
            if crate::interp::is_exception(v) {
                return Some(Ok(Value::native(crate::error::ErrorRecord::from_exception(v.clone(), "RuntimeException", "NotSpecified", Value::Null))));
            }
            Some(Ok(Value::native(crate::error::ErrorRecord::new("System.Management.Automation.RuntimeException", v.to_str(), "RuntimeException", "NotSpecified", Value::Null))))
        }
        "System.Management.Automation.PSCredential" => match v {
            Value::Str(u) => Some(sh.prompt_credential("PowerShell credential request", "Enter your credentials.", u)),
            _ => None,
        },
        "System.DateTimeOffset" => match sh.convert(v, &Ty::DateTime) {
            Ok(Value::Date(d)) => Some(Ok(Value::native(DateOffset::from_date(&d)))),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        },
        "System.Collections.Specialized.StringCollection" => Some(sh.convert(v, &Ty::List(Rc::new(Ty::String)))),
        n if n.ends_with("Exception") => match v {
            Value::Str(m) => Some(Ok(Value::native(crate::error::Exception::new(n, m)))),
            _ => None,
        },
        _ => {
            for f in sh.ext.statics.clone() {
                if let Some(r) = f(sh, &full, "op_Implicit", Some(std::slice::from_ref(v))) {
                    return Some(r);
                }
            }
            None
        }
    }
}

impl Shell {
    /// Asks for a password, and for the user name when it is empty.
    pub fn prompt_credential(&mut self, caption: &str, message: &str, user: &str) -> R<Value> {
        if self.host.noninteractive {
            return crate::error::throw("System.Management.Automation.PSInvalidOperationException", "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.", "InvalidOperation", "InvalidOperation", Value::Null);
        }
        self.host.write_line("");
        self.host.write_line(caption);
        self.host.write_line(message);
        let u = if user.is_empty() { self.host.read_line("User: ").unwrap_or_default() } else { user.to_string() };
        let p = self.host.read_secret(&format!("Password for user {u}: ")).unwrap_or_default();
        Ok(Value::native(Credential { user: u.into(), pass: p.into() }))
    }
}
