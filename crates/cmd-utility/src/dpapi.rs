//! Protection of secrets for the current user (DPAPI).

#[cfg(windows)]
fn run(b: &[u8], protect: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
    let i = CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as *mut u8 };
    let mut o = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    // SAFETY: both blobs outlive the call; the result is copied before it is freed.
    unsafe {
        let ok = if protect {
            CryptProtectData(&i, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut o)
        } else {
            CryptUnprotectData(&i, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut o)
        };
        if ok == 0 || o.pbData.is_null() {
            return None;
        }
        let r = std::slice::from_raw_parts(o.pbData, o.cbData as usize).to_vec();
        LocalFree(o.pbData as _);
        Some(r)
    }
}
/// Without DPAPI the text is only encoded, as in PowerShell on Unix.
#[cfg(not(windows))]
fn run(b: &[u8], _: bool) -> Option<Vec<u8>> {
    Some(b.to_vec())
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from_digit((x >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((x & 15) as u32, 16).unwrap());
    }
    s
}
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    b.chunks(2).map(|p| Some(((p[0] as char).to_digit(16)? * 16 + (p[1] as char).to_digit(16)?) as u8)).collect()
}

/// Encrypts text; the result is lower case hex.
pub fn protect(t: &str) -> Option<String> {
    let b: Vec<u8> = t.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    run(&b, true).map(|b| hex(&b))
}
pub fn unprotect(h: &str) -> Option<String> {
    let b = run(&unhex(h.trim())?, false)?;
    let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16(&u).ok()
}
