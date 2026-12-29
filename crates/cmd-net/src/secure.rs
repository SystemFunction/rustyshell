//! SecureString conversion, credentials and the execution policy.

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use rsh_core::dotnet::statics::{base64, unbase64};
use rsh_core::dotnet::{bytes, random_bytes, Credential, Secure};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::rc::Rc;

const HEADER: &str = "76492d1116743f0423413b16050a5345";

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}
fn from_utf16(b: &[u8]) -> String {
    String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
}

/// AES in CBC mode with PKCS#7 padding.
enum Aes {
    K16(aes::Aes128),
    K24(aes::Aes192),
    K32(aes::Aes256),
}
impl Aes {
    fn new(k: &[u8]) -> Option<Aes> {
        Some(match k.len() {
            16 => Aes::K16(aes::Aes128::new(GenericArray::from_slice(k))),
            24 => Aes::K24(aes::Aes192::new(GenericArray::from_slice(k))),
            32 => Aes::K32(aes::Aes256::new(GenericArray::from_slice(k))),
            _ => return None,
        })
    }
    fn encrypt(&self, iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
        let mut d = data.to_vec();
        let pad = 16 - d.len() % 16;
        d.resize(d.len() + pad, pad as u8);
        let mut prev = *iv;
        for b in d.chunks_exact_mut(16) {
            b.iter_mut().zip(prev).for_each(|(x, p)| *x ^= p);
            let g = GenericArray::from_mut_slice(b);
            match self {
                Aes::K16(c) => c.encrypt_block(g),
                Aes::K24(c) => c.encrypt_block(g),
                Aes::K32(c) => c.encrypt_block(g),
            }
            prev.copy_from_slice(b);
        }
        d
    }
    fn decrypt(&self, iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, &'static str> {
        if data.len() % 16 != 0 {
            return Err("The input data is not a complete block.");
        }
        let mut d = data.to_vec();
        let mut prev = *iv;
        for b in d.chunks_exact_mut(16) {
            let mut c = [0u8; 16];
            c.copy_from_slice(b);
            let g = GenericArray::from_mut_slice(b);
            match self {
                Aes::K16(c) => c.decrypt_block(g),
                Aes::K24(c) => c.decrypt_block(g),
                Aes::K32(c) => c.decrypt_block(g),
            }
            b.iter_mut().zip(prev).for_each(|(x, p)| *x ^= p);
            prev = c;
        }
        let Some(&n) = d.last() else { return Ok(d) };
        let n = n as usize;
        if n == 0 || n > 16 || d[d.len() - n..].iter().any(|x| *x as usize != n) {
            return Err("Padding is invalid and cannot be removed.");
        }
        d.truncate(d.len() - n);
        Ok(d)
    }
}

/// Protects data for the current user or machine with the Data Protection API.
#[cfg(windows)]
pub fn dpapi(data: &[u8], entropy: &[u8], machine: bool, protect: bool) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::*;
    let blob = |b: &[u8]| CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as *mut u8 };
    let (i, e) = (blob(data), blob(entropy));
    let e = if entropy.is_empty() { std::ptr::null() } else { &e as *const _ };
    let mut o = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let fl = CRYPTPROTECT_UI_FORBIDDEN | if machine { CRYPTPROTECT_LOCAL_MACHINE } else { 0 };
    // SAFETY: the blobs point to live slices; the result is copied and freed.
    unsafe {
        let ok = if protect {
            CryptProtectData(&i, [0u16].as_ptr(), e, std::ptr::null(), std::ptr::null(), fl, &mut o)
        } else {
            CryptUnprotectData(&i, std::ptr::null_mut(), e, std::ptr::null(), std::ptr::null(), fl, &mut o)
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let r = std::slice::from_raw_parts(o.pbData, o.cbData as usize).to_vec();
        std::ptr::write_bytes(o.pbData, 0, o.cbData as usize);
        LocalFree(o.pbData as _);
        Ok(r)
    }
}
#[cfg(not(windows))]
pub fn dpapi(data: &[u8], _: &[u8], _: bool, _: bool) -> std::io::Result<Vec<u8>> {
    // Like PowerShell on Unix: only encoded, not encrypted.
    Ok(data.to_vec())
}

fn unhex(s: &str) -> Result<Vec<u8>, String> {
    let c: Vec<char> = s.chars().collect();
    c.chunks_exact(2).map(|p| p[0].to_digit(16).zip(p[1].to_digit(16)).map(|(a, b)| (a * 16 + b) as u8).ok_or_else(|| format!("The input string '{}{}' was not in a correct format.", p[0], p[1]))).collect()
}

fn key(cx: &mut Cx) -> R<Option<Vec<u8>>> {
    if let Some(k) = cx.args.get("SecureKey").and_then(|k| k.as_native::<Secure>()) {
        return Ok(Some(utf16(&k.reveal())));
    }
    match cx.args.get("Key").filter(|k| !k.is_null()).cloned() {
        Some(k) => bytes(cx.sh, &k).map(Some),
        None => Ok(None),
    }
}
const BAD_KEY: &str = "The specified key is not valid. Valid key length settings are either 128 bits, 192 bits, or 256 bits.";
fn bad_arg(n: &str) -> String {
    format!("Cannot process argument because the value of argument \"{n}\" is not valid. Change the value of the \"{n}\" argument and run the operation again.")
}

fn from_secure(cx: &mut Cx) -> R<()> {
    let v = cx.args.val("SecureString");
    let t = v.as_native::<Secure>().map(|s| s.reveal()).unwrap_or_default();
    if t.is_empty() {
        return throw("System.Management.Automation.PSArgumentException", bad_arg("SecureString"), "Argument", "InvalidArgument", Value::Null);
    }
    let out = if let Some(k) = key(cx)? {
        let Some(a) = Aes::new(&k) else { return throw("System.Management.Automation.PSArgumentException", BAD_KEY, "Argument", "InvalidArgument", Value::Null) };
        let mut iv = [0u8; 16];
        random_bytes(&mut iv);
        let e = a.encrypt(&iv, &utf16(&t));
        format!("{HEADER}{}", base64(&utf16(&format!("2|{}|{}", base64(&iv), crate::auth::hex(&e)))))
    } else if cx.switch("AsPlainText") {
        t
    } else {
        crate::auth::hex(&rsh_core::error::io(dpapi(&utf16(&t), &[], false, true), "")?)
    };
    cx.write(Value::string(out))
}

fn to_secure(cx: &mut Cx) -> R<()> {
    let t = cx.args.str("String").unwrap_or_default();
    if t.is_empty() {
        return throw("System.Management.Automation.ParameterBindingValidationException", "Cannot bind argument to parameter 'String' because it is an empty string.", "ParameterArgumentValidationErrorEmptyStringNotAllowed", "InvalidData", Value::Null);
    }
    if cx.switch("AsPlainText") {
        return cx.write(Value::native(Secure::new(&t)));
    }
    let k = key(cx)?;
    let arg = |m: String| ("System.Management.Automation.PSArgumentException", m, "ImportSecureString_InvalidArgument");
    let crypt = |m: String| ("System.Security.Cryptography.CryptographicException", m, "ImportSecureString_InvalidArgument_CryptographicError");
    let format_error = |m: String| throw::<()>("System.FormatException", m, "System.FormatException", "NotSpecified", Value::Null);
    let r = if let Some(k) = k {
        let (mut data, mut iv) = (t.to_string(), None);
        if t.get(..32).is_some_and(|h| h.eq_ignore_ascii_case(HEADER)) {
            let p = unbase64(&t[32..]).map(|b| from_utf16(&b));
            if let Some(p) = p {
                let p: Vec<&str> = p.split('|').collect();
                if let [_, i, d] = p[..] {
                    data = d.to_string();
                    iv = unbase64(i).and_then(|i| <[u8; 16]>::try_from(i).ok());
                }
            }
        }
        if data.is_empty() {
            Err(arg(bad_arg("input")))
        } else if let Some(a) = Aes::new(&k) {
            match unhex(&data) {
                Ok(d) => a.decrypt(&iv.unwrap_or_default(), &d).map_err(|m| crypt(m.into())),
                Err(m) => return format_error(m),
            }
        } else {
            Err(arg(BAD_KEY.into()))
        }
    } else if t.encode_utf16().count() % 2 != 0 {
        Err(arg(format!("The parameter value \"{t}\" is not a valid encrypted string.")))
    } else {
        match unhex(&t) {
            Ok(d) => dpapi(&d, &[], false, false).map_err(|_| crypt("Error occurred during a cryptographic operation.".into())),
            Err(m) => return format_error(m),
        }
    };
    match r {
        Ok(d) => cx.write(Value::native(Secure::new(&from_utf16(&d)))),
        Err((ty, m, id)) => cx.err(ty, m, id, "InvalidArgument", Value::Null),
    }
}

fn get_credential(cx: &mut Cx) -> R<()> {
    let c = cx.args.val("Credential");
    if !c.is_null() {
        return cx.write(c);
    }
    let title = cx.str("Title").unwrap_or_else(|| "PowerShell credential request".into());
    let msg = cx.str("Message").unwrap_or_else(|| "Enter your credentials.".into());
    let user = cx.str("UserName").unwrap_or_default();
    let v = cx.sh.prompt_credential(&title, &msg, &user)?;
    if v.as_native::<Credential>().is_some_and(|c| !c.user.is_empty()) {
        cx.write(v)?;
    }
    Ok(())
}

// ---- execution policy -------------------------------------------------------

const SCOPES: [&str; 5] = ["MachinePolicy", "UserPolicy", "Process", "CurrentUser", "LocalMachine"];
const PROPERTY: &str = "Microsoft.PowerShell:ExecutionPolicy";
const POLICIES: [&str; 6] = ["Unrestricted", "RemoteSigned", "AllSigned", "Restricted", "Bypass", "Undefined"];

fn config_file(scope: &str) -> Option<std::path::PathBuf> {
    let dir = if scope == "CurrentUser" {
        std::path::PathBuf::from(rsh_core::provider::special_folder("MyDocuments")?).join("RustyShell")
    } else {
        std::env::current_exe().ok()?.parent()?.to_path_buf()
    };
    Some(dir.join("rustyshell.config.json"))
}

fn read_policy(scope: &str) -> String {
    let known = |t: &str| {
        let t = if t.eq_ignore_ascii_case("Default") { "Restricted" } else { t };
        POLICIES.iter().find(|p| p.eq_ignore_ascii_case(t)).map(|p| p.to_string())
    };
    let r = match scope {
        "Process" => std::env::var("PSExecutionPolicyPreference").ok().and_then(|t| known(&t)),
        #[cfg(windows)]
        "MachinePolicy" | "UserPolicy" => {
            use rsh_core::provider::registry::{reg_string, Key, RegData};
            let p = format!(r"{}\Software\Policies\Microsoft\PowerShellCore", if scope == "UserPolicy" { "HKEY_CURRENT_USER" } else { "HKEY_LOCAL_MACHINE" });
            match Key::open(&p, false).ok().and_then(|k| k.get("EnableScripts")) {
                Some(RegData::Dword(0)) => known("Restricted"),
                Some(RegData::Dword(1)) => reg_string(&p, "ExecutionPolicy").and_then(|t| known(&t)),
                _ => None,
            }
        }
        "CurrentUser" | "LocalMachine" => {
            let set = config_file(scope).and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| crate::json::parse(&t)).and_then(|j| j.get(PROPERTY).map(|v| v.text())).and_then(|t| known(&t));
            // PowerShell is delivered with this machine-wide setting.
            set.or_else(|| (scope == "LocalMachine").then(|| "RemoteSigned".into()))
        }
        _ => None,
    };
    r.unwrap_or_else(|| "Undefined".into())
}

pub fn effective_policy() -> String {
    SCOPES.iter().map(|s| read_policy(s)).find(|p| p != "Undefined").unwrap_or_else(|| if cfg!(windows) { "Restricted" } else { "Unrestricted" }.into())
}

fn write_policy(scope: &str, policy: &str) -> std::io::Result<()> {
    let undefined = policy == "Undefined";
    if scope == "Process" {
        if undefined {
            std::env::remove_var("PSExecutionPolicyPreference");
        } else {
            std::env::set_var("PSExecutionPolicyPreference", policy);
        }
        return Ok(());
    }
    let f = config_file(scope).ok_or(std::io::ErrorKind::NotFound)?;
    let old = std::fs::read_to_string(&f).ok();
    let mut j = match old.as_deref().map(crate::json::parse) {
        Some(Some(crate::json::J::Obj(o))) => o,
        // Never replace a file that cannot be read back.
        Some(_) if old.as_deref().is_some_and(|t| !t.trim().is_empty()) => return Err(std::io::Error::other(format!("The configuration file '{}' is not valid JSON.", f.display()))),
        _ => vec![],
    };
    j.retain(|x| x.0 != PROPERTY);
    if !undefined {
        j.push((PROPERTY.into(), crate::json::J::Str(policy.into())));
    } else if old.is_none() {
        return Ok(());
    }
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&f, crate::json::J::Obj(j).pretty())
}

fn policy_value(p: &str) -> Value {
    enum_value("Microsoft.PowerShell.ExecutionPolicy", p)
}

fn detailed<T>(ty: &str, id: &str, cat: &str, msg: &str) -> R<T> {
    throw(ty, msg, id, cat, Value::Null)
}

fn get_policy(cx: &mut Cx) -> R<()> {
    let scope = cx.args.str("Scope");
    if cx.switch("List") {
        if scope.is_some() {
            return detailed("System.InvalidOperationException", "ListAndScopeSpecified", "InvalidOperation", "Cannot get execution policy. Specify only the List or Scope parameters.");
        }
        for s in SCOPES {
            let o = PsObject::custom();
            o.add("Scope", enum_value("Microsoft.PowerShell.ExecutionPolicyScope", s));
            o.add("ExecutionPolicy", policy_value(&read_policy(s)));
            cx.write(Value::Obj(Rc::new(o)))?;
        }
        return Ok(());
    }
    let p = match scope {
        Some(s) => read_policy(&s),
        None => effective_policy(),
    };
    cx.write(policy_value(&p))
}

fn set_policy(cx: &mut Cx) -> R<()> {
    let scope = cx.args.str("Scope").unwrap_or_else(|| "LocalMachine".into());
    if matches!(&*scope, "UserPolicy" | "MachinePolicy") {
        return detailed("System.InvalidOperationException", "CantSetGroupPolicy", "InvalidOperation", "Cannot set execution policy. Execution policies at the MachinePolicy or UserPolicy scopes must be set through Group Policy.");
    }
    let p = cx.args.val("ExecutionPolicy").to_string_lossy();
    let p = if p == "Default" { "Restricted".to_string() } else { p };
    if !cx.should_process(&p, "Set-ExecutionPolicy")? {
        return Ok(());
    }
    if let Err(e) = write_policy(&scope, &p) {
        let f = config_file(&scope).map(|f| f.display().to_string()).unwrap_or_default();
        let r = rsh_core::error::io_error(&e, &f);
        let msg = r.message().to_string() + if scope.as_ref() == "LocalMachine" && e.kind() == std::io::ErrorKind::PermissionDenied { "\nTo change the execution policy for the default (LocalMachine) scope, start PowerShell with the \"Run as administrator\" option. To change the execution policy for the current user, run \"Set-ExecutionPolicy -Scope CurrentUser\"." } else { "" };
        return detailed("System.UnauthorizedAccessException", "System.UnauthorizedAccessException", "PermissionDenied", &msg);
    }
    let now = effective_policy();
    if p != "Undefined" && now != p {
        return detailed(
            "System.Security.SecurityException",
            "ExecutionPolicyOverride",
            "PermissionDenied",
            &format!("PowerShell updated your execution policy successfully, but the setting is overridden by a policy defined at a more specific scope.  Due to the override, your shell will retain its current effective execution policy of {now}. Type \"Get-ExecutionPolicy -List\" to view your execution policy settings. For more information please see \"Get-Help Set-ExecutionPolicy\"."),
        );
    }
    Ok(())
}

/// Zone of a downloaded file (`Zone.Identifier` stream or a network path).
fn from_internet(path: &str) -> bool {
    std::fs::read_to_string(format!("{path}:Zone.Identifier")).is_ok_and(|t| t.lines().any(|l| l.trim().strip_prefix("ZoneId=").and_then(|z| z.trim().parse::<u32>().ok()).is_some_and(|z| z >= 3)))
}

/// Stops scripts that the execution policy forbids.
fn gate(_: &mut Shell, path: &str) -> R<()> {
    let about = "about_Execution_Policies at https://go.microsoft.com/fwlink/?LinkID=135170";
    let deny = |m: String| Err(Flow::Throw(Rc::new(ErrorRecord::new("System.Management.Automation.PSSecurityException", m, "UnauthorizedAccess", "SecurityError", Value::Null))));
    let p = effective_policy();
    let check = match &*p {
        "Bypass" | "Unrestricted" => return Ok(()),
        "Restricted" => {
            if !std::path::Path::new(path).exists() {
                return Ok(());
            }
            return deny(format!("File {path} cannot be loaded because running scripts is disabled on this system. For more information, see {about}."));
        }
        "AllSigned" => true,
        _ => cfg!(windows) && from_internet(path),
    };
    if check {
        #[cfg(windows)]
        let state = crate::sign::script_state(path);
        #[cfg(not(windows))]
        let state = Err(format!("The file {path} is not digitally signed. You cannot run this script on the current system. For more information about running scripts and setting execution policy, see {about}"));
        if let Err(m) = state {
            return deny(format!("File {path} cannot be loaded. {m}."));
        }
    }
    Ok(())
}

/// `[System.Security.Cryptography.ProtectedData]`
fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    let a = a.filter(|a| a.len() >= 3 && ty == "System.Security.Cryptography.ProtectedData")?;
    let protect = match m.to_ascii_lowercase().as_str() {
        "protect" => true,
        "unprotect" => false,
        _ => return None,
    };
    Some((|| {
        let d = bytes(sh, &a[0])?;
        let e = if a[1].is_null() { vec![] } else { bytes(sh, &a[1])? };
        let machine = a[2].to_string_lossy().eq_ignore_ascii_case("LocalMachine") || a[2].as_i64() == Some(1);
        match dpapi(&d, &e, machine, protect) {
            Ok(b) => Ok(Value::bytes(&b)),
            Err(e) => rsh_core::members::net_err("System.Security.Cryptography.CryptographicException", crate::sock::os_text(&e)),
        }
    })())
}

pub fn register(sh: &mut Shell) {
    crate::add(
        sh,
        &[
            ("convertfrom-securestring", CmdletEntry::Proc(from_secure)),
            ("convertto-securestring", CmdletEntry::Proc(to_secure)),
            ("get-credential", CmdletEntry::Proc(get_credential)),
            ("get-executionpolicy", CmdletEntry::Proc(get_policy)),
            ("set-executionpolicy", CmdletEntry::Proc(set_policy)),
        ],
    );
    sh.ext.statics.push(Rc::new(statics));
    sh.ext.script_gate = Some(Rc::new(gate));
}
