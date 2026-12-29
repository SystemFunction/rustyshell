//! Small operating system queries used across the engine.

use crate::datetime::DateTime;
use crate::error::io;
use crate::types::enum_int;
use crate::value::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub fn from_wide(w: &[u16]) -> String {
    let n = w.iter().position(|c| *c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// Expands `%NAME%`.
pub fn expand_env(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut r = s;
    while let Some(i) = r.find('%') {
        o.push_str(&r[..i]);
        let rest = &r[i + 1..];
        match rest.find('%') {
            Some(j) => match std::env::var(&rest[..j]) {
                Ok(v) if j > 0 => {
                    o.push_str(&v);
                    r = &rest[j + 1..];
                }
                _ => {
                    o.push('%');
                    o.push_str(&rest[..j]);
                    r = &rest[j..];
                }
            },
            None => {
                o.push('%');
                r = rest;
            }
        }
    }
    o.push_str(r);
    o
}

#[cfg(windows)]
mod imp {
    use super::super::registry::{Key, RegData};
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Time::*;

    pub fn logical_drives() -> Vec<String> {
        let m = unsafe { GetLogicalDrives() };
        (0..26).filter(|i| m & (1 << i) != 0).map(|i| format!("{}:\\", (b'A' + i as u8) as char)).collect()
    }

    /// Total and free bytes of a volume.
    pub fn volume_space(root: &str) -> Option<(u64, u64)> {
        let w = wide(root);
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        (unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } != 0).then_some((total, free))
    }

    /// Label, file system, serial number.
    pub fn volume_info(root: &str) -> Option<(String, String, u32)> {
        let w = wide(root);
        let (mut l, mut f, mut s, mut a, mut b) = ([0u16; 261], [0u16; 261], 0u32, 0u32, 0u32);
        (unsafe { GetVolumeInformationW(w.as_ptr(), l.as_mut_ptr(), 261, &mut s, &mut a, &mut b, f.as_mut_ptr(), 261) } != 0).then(|| (from_wide(&l), from_wide(&f), s))
    }
    pub fn drive_type(root: &str) -> u32 {
        unsafe { GetDriveTypeW(wide(root).as_ptr()) }
    }

    pub fn special_folder(name: &str) -> Option<String> {
        const F: &[(&str, i32)] = &[
            ("Desktop", 0), ("Programs", 2), ("MyDocuments", 5), ("Personal", 5), ("Favorites", 6), ("Startup", 7), ("Recent", 8), ("SendTo", 9), ("StartMenu", 11), ("MyMusic", 13),
            ("MyVideos", 14), ("DesktopDirectory", 16), ("MyComputer", 17), ("NetworkShortcuts", 19), ("Fonts", 20), ("Templates", 21), ("CommonStartMenu", 22), ("CommonPrograms", 23),
            ("CommonStartup", 24), ("CommonDesktopDirectory", 25), ("ApplicationData", 26), ("PrinterShortcuts", 27), ("LocalApplicationData", 28), ("InternetCache", 32), ("Cookies", 33),
            ("History", 34), ("CommonApplicationData", 35), ("Windows", 36), ("System", 37), ("ProgramFiles", 38), ("MyPictures", 39), ("UserProfile", 40), ("SystemX86", 41),
            ("ProgramFilesX86", 42), ("CommonProgramFiles", 43), ("CommonProgramFilesX86", 44), ("CommonTemplates", 45), ("CommonDocuments", 46), ("CommonAdminTools", 47),
            ("AdminTools", 48), ("CommonMusic", 53), ("CommonPictures", 54), ("CommonVideos", 55), ("Resources", 56), ("CDBurning", 59),
        ];
        let id = name.parse().ok().or_else(|| F.iter().find(|x| x.0.eq_ignore_ascii_case(name)).map(|x| x.1))?;
        let mut b = [0u16; 260];
        (unsafe { windows_sys::Win32::UI::Shell::SHGetFolderPathW(std::ptr::null_mut(), id, std::ptr::null_mut(), 0, b.as_mut_ptr()) } == 0).then(|| from_wide(&b))
    }

    /// The Documents folder of the user. The registry answers without
    /// shell32, which takes several milliseconds to load.
    pub fn documents() -> Option<String> {
        #[link(name = "kernel32", kind = "raw-dylib")]
        extern "system" {
            fn RegGetValueW(key: isize, sub: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut u16, len: *mut u32) -> u32;
        }
        const HKCU: isize = 0x8000_0001_u32 as i32 as isize;
        const TEXT: u32 = 2;
        let mut b = [0u16; 1024];
        let mut n = std::mem::size_of_val(&b) as u32;
        let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\User Shell Folders");
        let r = unsafe { RegGetValueW(HKCU, key.as_ptr(), wide("Personal").as_ptr(), TEXT, std::ptr::null_mut(), b.as_mut_ptr(), &mut n) };
        let d = from_wide(&b);
        if r == 0 && !d.is_empty() && !d.contains('%') { Some(d) } else { special_folder("MyDocuments") }
    }

    pub fn working_set() -> u64 {
        use windows_sys::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
        unsafe {
            let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
            c.WorkingSetSize as u64
        }
    }

    pub fn symlink(target: &str, link: &str, dir: bool) -> R<()> {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let r = if dir { symlink_dir(target, link) } else { symlink_file(target, link) };
        match r {
            Err(e) if e.raw_os_error() == Some(1314) => crate::error::throw(
                "System.UnauthorizedAccessException",
                "Administrator privilege required for this operation.",
                "NewItemSymbolicLinkElevationRequired",
                "PermissionDenied",
                Value::str(link),
            ),
            r => io(r, link),
        }
    }

    const MACHINE_ENV: &str = r"HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";
    const USER_ENV: &str = r"HKEY_CURRENT_USER\Environment";

    /// Persistent environment variables of the machine or the user.
    pub fn env_scope(machine: bool) -> Vec<(String, String)> {
        let Ok(k) = Key::open(if machine { MACHINE_ENV } else { USER_ENV }, false) else { return vec![] };
        k.values()
            .into_iter()
            .filter_map(|(n, d)| match d {
                RegData::Str(s) => Some((n, s)),
                RegData::Expand(s) => Some((n, expand_env(&s))),
                _ => None,
            })
            .collect()
    }
    pub fn set_env_scope(machine: bool, name: &str, v: &str) -> R<()> {
        let p = if machine { MACHINE_ENV } else { USER_ENV };
        let k = match Key::open(p, true) {
            Ok(k) => k,
            Err(_) => return crate::error::throw("System.Security.SecurityException", "Requested registry access is not allowed.", "SecurityException", "PermissionDenied", Value::Null),
        };
        if v.is_empty() {
            let _ = k.delete_value(name);
        } else {
            io(k.set(name, &if v.contains('%') { RegData::Expand(v.into()) } else { RegData::Str(v.into()) }), p)?;
        }
        // Tell running programs, as .NET does.
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let w = wide("Environment");
        let mut r = 0;
        unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, w.as_ptr() as isize, SMTO_ABORTIFHUNG, 1000, &mut r) };
        Ok(())
    }

    const TZ: &str = r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Time Zones";

    /// Id, display name, standard name, daylight name, bias in minutes.
    pub fn time_zones() -> Vec<(String, String, String, String, i32)> {
        let Ok(k) = Key::open(TZ, false) else { return vec![] };
        let mut o: Vec<_> = k
            .subkeys()
            .into_iter()
            .filter_map(|id| {
                let z = Key::open(&format!("{TZ}\\{id}"), false).ok()?;
                let g = |n: &str| match z.get(n) {
                    Some(RegData::Str(s)) => s,
                    _ => String::new(),
                };
                let bias = match z.get("TZI") {
                    Some(RegData::Binary(b)) if b.len() >= 4 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    _ => 0,
                };
                Some((id.clone(), g("Display"), g("Std"), g("Dlt"), bias))
            })
            .collect();
        o.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.1.cmp(&b.1)));
        o
    }
    pub fn local_zone_id() -> String {
        unsafe {
            let mut d: DYNAMIC_TIME_ZONE_INFORMATION = std::mem::zeroed();
            GetDynamicTimeZoneInformation(&mut d);
            from_wide(&d.TimeZoneKeyName)
        }
    }
    fn zone(id: &str) -> Option<DYNAMIC_TIME_ZONE_INFORMATION> {
        for i in 0.. {
            unsafe {
                let mut d: DYNAMIC_TIME_ZONE_INFORMATION = std::mem::zeroed();
                if EnumDynamicTimeZoneInformation(i, &mut d) != 0 {
                    return None;
                }
                if from_wide(&d.TimeZoneKeyName).eq_ignore_ascii_case(id) {
                    return Some(d);
                }
            }
        }
        None
    }
    /// Changes the time zone of the computer. Needs `SeTimeZonePrivilege`.
    pub fn set_local_zone(id: &str) -> std::io::Result<()> {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let z = zone(id).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        unsafe {
            if SetDynamicTimeZoneInformation(&z) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Open windows show the new time.
            SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, wide("intl").as_ptr() as isize, SMTO_ABORTIFHUNG, 5000, std::ptr::null_mut());
        }
        Ok(())
    }
    pub fn zone_has_dst(id: &str) -> bool {
        zone(id).is_some_and(|z| z.DaylightDate.wMonth != 0)
    }
    /// Offset from UTC in ticks at a moment given in UTC.
    pub fn zone_offset(id: &str, utc: &DateTime) -> Option<i64> {
        let z = zone(id)?;
        let (y, m, d) = utc.date();
        unsafe {
            let mut s: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
            s.wYear = y as u16;
            s.wMonth = m as u16;
            s.wDay = d as u16;
            s.wHour = utc.hour() as u16;
            s.wMinute = utc.minute() as u16;
            s.wSecond = utc.second() as u16;
            let mut l = std::mem::zeroed();
            if SystemTimeToTzSpecificLocalTimeEx(&z, &s, &mut l) == 0 {
                return None;
            }
            let a = DateTime::ymd_hms(l.wYear as i64, l.wMonth as i64, l.wDay as i64, l.wHour as i64, l.wMinute as i64, l.wSecond as i64)?;
            let b = DateTime::ymd_hms(y, m as i64, d as i64, utc.hour(), utc.minute(), utc.second())?;
            Some(a.ticks - b.ticks)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn logical_drives() -> Vec<String> {
        vec!["/".into()]
    }
    pub fn volume_space(_: &str) -> Option<(u64, u64)> {
        None
    }
    pub fn volume_info(_: &str) -> Option<(String, String, u32)> {
        None
    }
    pub fn drive_type(_: &str) -> u32 {
        3
    }
    pub fn special_folder(_: &str) -> Option<String> {
        None
    }
    pub fn documents() -> Option<String> {
        None
    }
    pub fn working_set() -> u64 {
        0
    }
    pub fn symlink(target: &str, link: &str, _: bool) -> R<()> {
        io(std::os::unix::fs::symlink(target, link), link)
    }
    pub fn env_scope(_: bool) -> Vec<(String, String)> {
        vec![]
    }
    pub fn set_env_scope(_: bool, _: &str, _: &str) -> R<()> {
        Ok(())
    }
}
pub use imp::*;

/// `System.IO.DriveInfo`
pub fn drive_info(name: &str) -> Value {
    let root = format!("{}:\\", name.trim_end_matches(['\\', '/', ':']).to_ascii_uppercase());
    let sp = volume_space(&root);
    let vi = volume_info(&root);
    let n = |v: Option<u64>| v.map_or(Value::Null, |v| Value::Long(v as i64));
    obj(
        "System.IO.DriveInfo",
        [
            ("Name", Value::str(&root)),
            ("DriveType", enum_int("System.IO.DriveType", drive_type(&root) as i64)),
            ("DriveFormat", Value::opt_str(vi.as_ref().map(|v| v.1.clone()))),
            ("IsReady", Value::Bool(vi.is_some())),
            ("AvailableFreeSpace", n(sp.map(|s| s.1))),
            ("TotalFreeSpace", n(sp.map(|s| s.1))),
            ("TotalSize", n(sp.map(|s| s.0))),
            ("RootDirectory", crate::dotnet::FsItem::value(&root, Some(true))),
            ("VolumeLabel", Value::opt_str(vi.map(|v| v.0))),
            ("ToString", Value::str(&root)),
        ],
    )
}
