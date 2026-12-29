//! Clipboard, time zone, recycle bin and computer commands.

use crate::common::*;
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::pipeline::{Cmdlet, Cx};
use rsh_core::provider::filesystem::os_text;
use rsh_core::provider::{from_wide, wide};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::io::{Error, Result as IoResult};
use std::rc::Rc;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::SystemInformation::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

fn done(ok: i32) -> IoResult<()> {
    if ok == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

// ---- clipboard -----------------------------------------------------------------------------------

const TEXT: u32 = 13;

/// The clipboard belongs to one program at a time, so opening is retried.
struct Clip;
impl Clip {
    fn open() -> IoResult<Clip> {
        for i in 0..10 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Ok(Clip);
            }
            std::thread::sleep(std::time::Duration::from_millis(10 + i * 10));
        }
        Err(Error::last_os_error())
    }
}
impl Drop for Clip {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

pub fn clip_text() -> IoResult<String> {
    unsafe {
        if IsClipboardFormatAvailable(TEXT) == 0 {
            return Ok(String::new());
        }
        let _c = Clip::open()?;
        let h = GetClipboardData(TEXT);
        if h.is_null() {
            return Ok(String::new());
        }
        let p = GlobalLock(h) as *const u16;
        if p.is_null() {
            return Err(Error::last_os_error());
        }
        let max = GlobalSize(h) / 2;
        let n = (0..max).take_while(|i| *p.add(*i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        GlobalUnlock(h);
        Ok(s)
    }
}

fn set_clip(t: &str) -> IoResult<()> {
    unsafe {
        let _c = Clip::open()?;
        done(EmptyClipboard())?;
        if t.is_empty() {
            return Ok(());
        }
        let w = wide(t);
        let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        if h.is_null() {
            return Err(Error::last_os_error());
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            GlobalFree(h);
            return Err(Error::last_os_error());
        }
        std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
        GlobalUnlock(h);
        // From here on the memory belongs to the system.
        if SetClipboardData(TEXT, h).is_null() {
            let e = Error::last_os_error();
            GlobalFree(h);
            return Err(e);
        }
        Ok(())
    }
}

fn clip_error<T>(e: Error) -> R<T> {
    throw("System.ComponentModel.Win32Exception", os_text(&e), "ClipboardError", "ResourceUnavailable", Value::Null)
}

pub fn get_clipboard(cx: &mut Cx) -> R<()> {
    let t = clip_text().or_else(clip_error)?;
    if cx.switch("Raw") {
        return cx.write(Value::string(t));
    }
    let mut seps: Vec<Rc<str>> = cx.args.strs("Delimiter").into_iter().filter(|d| !d.is_empty()).collect();
    if seps.is_empty() && !cx.args.has("Delimiter") {
        seps.push("\r\n".into());
    }
    for s in split_any(&t, &seps) {
        cx.write(Value::str(s))?;
    }
    Ok(())
}

/// Splits at whichever separator comes first.
fn split_any<'a>(t: &'a str, seps: &[Rc<str>]) -> Vec<&'a str> {
    let (mut o, mut from) = (Vec::new(), 0);
    while let Some((i, n)) = seps.iter().filter_map(|s| t[from..].find(&**s).map(|i| (i, s.len()))).min_by_key(|x| x.0) {
        o.push(&t[from..from + i]);
        from += i + n;
    }
    o.push(&t[from..]);
    o
}

#[derive(Default)]
pub struct SetClipboard(Vec<Rc<str>>);
pub fn set_clipboard() -> Box<dyn Cmdlet> {
    Box::<SetClipboard>::default()
}
impl Cmdlet for SetClipboard {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = cx.args.strs("Value");
        if cx.switch("PassThru") {
            for s in &v {
                cx.write(Value::Str(s.clone()))?;
            }
        }
        self.0.extend(v);
        Ok(())
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let append = cx.switch("Append");
        if self.0.is_empty() && !append {
            if cx.should_process("The Clipboard has been cleared.", "Set-Clipboard")? {
                set_clip("").or_else(clip_error)?;
            }
            return Ok(());
        }
        let first = self.0.first().cloned().unwrap_or_default();
        let shown = if first.chars().count() >= 20 { format!("{} ...", first.chars().take(20).collect::<String>()) } else { first.to_string() };
        let what = if append { format!("Append string '{shown}' to the clipboard.") } else { format!("Set string '{shown}' to the clipboard.") };
        if !cx.should_process(&what, "Set-Clipboard")? {
            return Ok(());
        }
        let mut t = String::new();
        if append {
            t = clip_text().or_else(clip_error)? + "\r\n";
        }
        t.push_str(&self.0.join("\r\n"));
        if cx.switch("AsOSC52") {
            // The terminal sets the clipboard, which also works over SSH.
            let b = rsh_core::dotnet::statics::base64(t.as_bytes());
            cx.sh.host.write(&format!("\x1b]52;;{b}\x07"));
            return Ok(());
        }
        set_clip(&t).or_else(clip_error)
    }
}

// ---- time zone --------------------------------------------------------------------------------------

fn zone_missing<T>(what: &str, n: &str) -> ErrorRecordOr<T> {
    let msg = if what == "Name" { format!("The time zone name '{n}' was not found on the local computer.") } else { format!("The time zone ID '{n}' was not found on the local computer.") };
    Err(ErrorRecord::new("System.TimeZoneNotFoundException", msg, "TimeZoneNotFound", "InvalidArgument", Value::str(what)))
}
type ErrorRecordOr<T> = Result<T, ErrorRecord>;

fn zone_by_id(id: &str) -> ErrorRecordOr<Value> {
    rsh_core::dotnet::statics::time_zone(Some(id)).map_or_else(|| zone_missing("Id", id), Ok)
}
fn zones_by_name(n: &str) -> ErrorRecordOr<Vec<Value>> {
    let w = Wildcard::new(n, true);
    let v: Vec<Value> = rsh_core::provider::time_zones().into_iter().filter(|z| w.is_match(&z.2) || w.is_match(&z.3)).filter_map(|z| rsh_core::dotnet::statics::time_zone(Some(&z.0))).collect();
    if v.is_empty() { zone_missing("Name", n) } else { Ok(v) }
}

pub fn get_time_zone(cx: &mut Cx) -> R<()> {
    if cx.switch("ListAvailable") {
        for z in rsh_core::provider::time_zones() {
            if let Some(v) = rsh_core::dotnet::statics::time_zone(Some(&z.0)) {
                cx.write(v)?;
            }
        }
        return Ok(());
    }
    if cx.args.has("Id") {
        for i in cx.args.strs("Id") {
            match zone_by_id(&i) {
                Ok(v) => cx.write(v)?,
                Err(e) => cx.error(e)?,
            }
        }
        return Ok(());
    }
    if cx.args.has("Name") {
        for n in cx.args.strs("Name") {
            match zones_by_name(&n) {
                Ok(v) => cx.write_all(v)?,
                Err(e) => cx.error(e)?,
            }
        }
        return Ok(());
    }
    match rsh_core::dotnet::statics::time_zone(None) {
        Some(v) => cx.write(v),
        None => Ok(()),
    }
}

pub fn set_time_zone(cx: &mut Cx) -> R<()> {
    let stop = |e: ErrorRecord| Flow::Throw(Rc::new(e));
    let zone = if let Some(z) = cx.args.get("InputObject").cloned() {
        let id = cx.sh.get_member(&z, "Id")?.to_str();
        zone_by_id(&id).map_err(stop)?
    } else if let Some(i) = cx.str("Id") {
        zone_by_id(&i).map_err(stop)?
    } else {
        let n = cx.str("Name").unwrap_or_default();
        let mut v = zones_by_name(&n).map_err(stop)?;
        if v.len() > 1 {
            return throw("System.Management.Automation.PSArgumentException", format!("Cannot set the local time zone because the name '{n}' resolves to multiple entries. (Parameter 'Name')"), "MultipleMatchingTimeZones", "InvalidArgument", Value::str("Name"));
        }
        v.remove(0)
    };
    let id = cx.sh.get_member(&zone, "Id")?.to_str();
    if !cx.should_process("Local System", "Set-TimeZone")? {
        return Ok(());
    }
    if let Err(e) = privilege("SeTimeZonePrivilege").and_then(|_| rsh_core::provider::set_local_zone(&id)) {
        return throw("System.ComponentModel.Win32Exception", os_text(&e), if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) { "InsufficientPermissions" } else { "SetTimeZoneFailed" }, "PermissionDenied", Value::Null);
    }
    if cx.switch("PassThru") {
        cx.write(zone)?;
    }
    Ok(())
}

/// Switches a right on that the account has but that is off by default.
fn privilege(name: &str) -> IoResult<()> {
    unsafe {
        let mut t = std::ptr::null_mut();
        done(OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut t))?;
        let mut p: TOKEN_PRIVILEGES = std::mem::zeroed();
        p.PrivilegeCount = 1;
        p.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        let r = done(LookupPrivilegeValueW(std::ptr::null(), wide(name).as_ptr(), &mut p.Privileges[0].Luid)).and_then(|_| {
            done(AdjustTokenPrivileges(t, 0, &p, 0, std::ptr::null_mut(), std::ptr::null_mut()))?;
            // The call also succeeds when the account lacks the right.
            match GetLastError() {
                0 => Ok(()),
                e => Err(Error::from_raw_os_error(e as i32)),
            }
        });
        CloseHandle(t);
        r
    }
}

// ---- recycle bin ----------------------------------------------------------------------------------------

pub fn clear_recycle_bin(cx: &mut Cx) -> R<()> {
    let bad = |ty: &str, msg: String, id: &str, v: &str| ErrorRecord::new(ty, msg, id, "InvalidArgument", Value::str(v));
    let mut roots: Vec<Option<String>> = Vec::new();
    for d in cx.args.strs("DriveLetter") {
        let b = d.as_bytes();
        if !(b.first().is_some_and(|c| c.is_ascii_alphabetic()) && matches!(&b[1..], [] | [b':'] | [b':', b'\\'])) {
            cx.error(bad("System.ArgumentException", "Invalid input. The following formats are supported: 'C', 'C:' or 'C:\\'.".into(), "InvalidDriveNameFormat", &d))?;
            continue;
        }
        let root = format!("{}:\\", b[0] as char);
        match unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide(&root).as_ptr()) } {
            3 => roots.push(Some(root)),
            0 | 1 => cx.error(bad("System.IO.DriveNotFoundException", format!("Cannot find drive. A drive with the name '{root}' does not exist. Please run the 'Get-Volume' cmdlet to see the available Fixed drives in the system."), "DriveNotFound", &root))?,
            _ => cx.error(bad("System.ArgumentException", format!("The drive with the name '{root}' is not a Fixed drive and does not support the Recycle Bin. Please run the 'Get-Volume' cmdlet to see the available Fixed drives in the system."), "InvalidDriveType", &root))?,
        }
    }
    if !cx.args.has("DriveLetter") {
        roots.push(None);
    }
    for r in roots {
        let what = match &r {
            Some(r) => format!("All of the contents of the Recycle Bin for the '{r}' drive"),
            None => "All of the contents of the Recycle Bin".into(),
        };
        // `-Force` only answers the question; `-WhatIf` still counts.
        let forced = cx.switch("Force") && !cx.sh.what_if();
        if forced || cx.should_process(&what, "Clear-RecycleBin")? {
            use windows_sys::Win32::UI::Shell::*;
            let w = r.as_deref().map(wide);
            // An empty bin is reported as an error, which nobody needs.
            unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), w.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()), SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND) };
        }
    }
    Ok(())
}

// ---- computer ----------------------------------------------------------------------------------------------

fn computer(kind: COMPUTER_NAME_FORMAT) -> String {
    let mut b = [0u16; 256];
    let mut n = 256;
    unsafe { GetComputerNameExW(kind, b.as_mut_ptr(), &mut n) };
    from_wide(&b)
}

fn is_local(n: &str) -> bool {
    n == "." || n.eq_ignore_ascii_case("localhost") || n == "127.0.0.1" || n == "::1" || n.eq_ignore_ascii_case(&computer(ComputerNamePhysicalDnsHostname)) || n.eq_ignore_ascii_case(&computer(ComputerNamePhysicalDnsFullyQualified))
}

fn shut_down(cx: &mut Cx, restart: bool) -> R<()> {
    use windows_sys::Win32::System::Shutdown::*;
    let (verb, name) = if restart { ("restart", "Restart-Computer") } else { ("stop", "Stop-Computer") };
    let force = cx.switch("Force");
    let mut names = cx.args.strs("ComputerName");
    if names.is_empty() {
        names.push(".".into());
    }
    if restart && !cx.switch("Wait") && ["Timeout", "For", "Delay"].iter().any(|n| cx.args.has(n)) {
        return throw("System.InvalidOperationException", "The parameters Timeout, For, and Delay are valid only when the parameter Wait is specified.", "RestartComputerInvalidParameter", "InvalidOperation", Value::Null);
    }
    let mut local = false;
    for n in names {
        if is_local(&n) {
            local = true;
            continue;
        }
        cx.err("System.InvalidOperationException", format!("Failed to {verb} the computer {n} with the following error message: Remote computers are not supported."), if restart { "RestartcomputerFailed" } else { "StopComputerException" }, "OperationStopped", Value::Str(n))?;
    }
    if !local {
        return Ok(());
    }
    let me = computer(ComputerNameNetBIOS);
    if restart && cx.switch("Wait") {
        return cx.err("System.InvalidOperationException", "Cannot wait for the local computer to restart. The local computer is ignored when the Wait parameter is specified.", "CannotWaitLocalComputer", "InvalidOperation", Value::Str(me.into()));
    }
    let action = if restart { "Enable the Local shutdown access rights and restart the computer." } else { name };
    if !cx.should_process(&format!("localhost ({me})"), action)? {
        return Ok(());
    }
    if let Err(e) = privilege("SeShutdownPrivilege") {
        return cx.err("System.InvalidOperationException", format!("Failed to {verb} the computer {me}. Access rights Local shutdown access rights cannot be enabled for the calling process. {}", os_text(&e)), "PrivilegeNotEnabled", "OperationStopped", Value::Str(me.into()));
    }
    let mode = if restart { EWX_REBOOT } else { EWX_POWEROFF } | if force { EWX_FORCE } else { 0 };
    let ok = unsafe { ExitWindowsEx(mode, SHTDN_REASON_MAJOR_OTHER | SHTDN_REASON_MINOR_OTHER | SHTDN_REASON_FLAG_PLANNED) };
    if let Err(e) = done(ok) {
        return cx.err("System.InvalidOperationException", format!("Failed to {verb} the computer {me} with the following error message: {}.", os_text(&e)), if restart { "RestartcomputerFailed" } else { "StopComputerException" }, "OperationStopped", Value::Str(me.into()));
    }
    Ok(())
}
pub fn restart_computer(cx: &mut Cx) -> R<()> {
    shut_down(cx, true)
}
pub fn stop_computer(cx: &mut Cx) -> R<()> {
    shut_down(cx, false)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 63 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && !n.chars().all(|c| c.is_ascii_digit())
}

pub fn rename_computer(cx: &mut Cx) -> R<()> {
    let Some(new) = cx.str("NewName") else { return Ok(()) };
    let me = computer(ComputerNamePhysicalDnsHostname);
    let target = cx.str("ComputerName").unwrap_or_else(|| ".".into());
    let invalid = |m: String, id: &str, cat: &str, v: &str| ErrorRecord::new("System.InvalidOperationException", m, id, cat, Value::str(v));
    let shown = if is_local(&target) { me.as_str() } else { &target };
    if !valid_name(&new) {
        return cx.error(invalid(format!("Skip computer '{shown}' with new name '{new}' because the new name is not valid. The new computer name entered is not properly formatted. Standard names may contain letters (a-z, A-Z), numbers (0-9), and hyphens (-), but no spaces or periods (.). The name may not consist entirely of digits, and may not be longer than 63 characters."), "InvalidNewName", "InvalidArgument", &new));
    }
    if !cx.should_process(shown, "Rename-Computer")? {
        return Ok(());
    }
    if !is_local(&target) {
        return cx.error(invalid(format!("Cannot establish the WMI connection to the computer '{target}' with the following error message: Remote computers are not supported."), "RenameComputerException", "OperationStopped", &target));
    }
    if new.len() > 15 && !cx.switch("Force") {
        let q = format!("The NetBIOS name of the computer is limited to 15 bytes, which is 15 characters in this case. The NetBIOS name will be shortened to \"{}\", which may cause conflicts under NetBIOS name resolution. Do you wish to continue?", &new[..15]);
        if !should_continue(cx, &q, &mut None)? {
            return Ok(());
        }
    }
    if new.eq_ignore_ascii_case(&me) {
        return cx.error(invalid(format!("Skip computer '{me}' with new name '{new}' because the new name is the same as the current name."), "NewNameIsOldName", "InvalidArgument", &new));
    }
    let r = done(unsafe { SetComputerNameExW(ComputerNamePhysicalDnsHostname, wide(&new).as_ptr()) });
    let ok = r.is_ok();
    if let Err(e) = r {
        cx.error(invalid(format!("Fail to rename computer '{me}' to '{new}' due to the following exception: {}.", os_text(&e)), "FailToRenameComputer", "OperationStopped", &me))?;
    }
    if cx.switch("PassThru") {
        cx.write(obj(
            "Microsoft.PowerShell.Commands.RenameComputerChangeInfo",
            [("HasSucceeded", Value::Bool(ok)), ("OldComputerName", Value::str(&me)), ("NewComputerName", Value::Str(if ok { new.clone() } else { me.as_str().into() }))],
        ))?;
    }
    if ok {
        if cx.switch("Restart") {
            return cx.sh.call_command("Restart-Computer", &[("Force", Value::Bool(true))], None).map(|_| ());
        }
        cx.sh.warn(&format!("The changes will take effect after you restart the computer {me}."))?;
    }
    Ok(())
}
