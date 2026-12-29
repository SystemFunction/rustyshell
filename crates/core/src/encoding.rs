//! Text encodings by their PowerShell names.

use crate::value::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Enc {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
    Ascii,
    Latin1,
    /// A Windows code page.
    Cp(u32),
}

impl Enc {
    pub fn parse(s: &str) -> Option<Enc> {
        Some(match s.to_ascii_lowercase().as_str() {
            "utf8" | "utf-8" | "default" | "utf8nobom" | "utf-8nobom" => Enc::Utf8,
            "utf8bom" => Enc::Utf8Bom,
            "unicode" | "utf-16" | "utf-16le" | "utf16" | "string" | "unknown" => Enc::Utf16Le,
            "bigendianunicode" | "utf-16be" => Enc::Utf16Be,
            "utf32" | "utf-32" => Enc::Utf32Le,
            "bigendianutf32" | "utf-32be" => Enc::Utf32Be,
            "ascii" | "us-ascii" => Enc::Ascii,
            "latin1" | "iso-8859-1" => Enc::Latin1,
            "ansi" => Enc::Cp(acp()),
            "oem" => Enc::Cp(oemcp()),
            x => match x.strip_prefix("windows-").or(x.strip_prefix("cp")).or(x.strip_prefix("ibm")).unwrap_or(x).parse::<u32>() {
                Ok(65001) => Enc::Utf8,
                Ok(1200) => Enc::Utf16Le,
                Ok(1201) => Enc::Utf16Be,
                Ok(20127) => Enc::Ascii,
                Ok(28591) => Enc::Latin1,
                Ok(n) => Enc::Cp(n),
                Err(_) => return None,
            },
        })
    }
    pub fn from_value(v: &Value) -> Option<Enc> {
        if let Some(e) = v.as_native::<crate::dotnet::EncodingObj>() {
            return Some(e.0);
        }
        Enc::parse(&v.to_str())
    }
    pub fn bom(self) -> &'static [u8] {
        match self {
            Enc::Utf8Bom => &[0xEF, 0xBB, 0xBF],
            Enc::Utf16Le => &[0xFF, 0xFE],
            Enc::Utf16Be => &[0xFE, 0xFF],
            Enc::Utf32Le => &[0xFF, 0xFE, 0, 0],
            Enc::Utf32Be => &[0, 0, 0xFE, 0xFF],
            _ => &[],
        }
    }
    pub fn name(self) -> (String, String, u32) {
        let (w, n, c) = match self {
            Enc::Utf8 | Enc::Utf8Bom => ("utf-8", "Unicode (UTF-8)", 65001),
            Enc::Utf16Le => ("utf-16", "Unicode", 1200),
            Enc::Utf16Be => ("utf-16BE", "Unicode (Big-Endian)", 1201),
            Enc::Utf32Le => ("utf-32", "Unicode (UTF-32)", 12000),
            Enc::Utf32Be => ("utf-32BE", "Unicode (UTF-32 Big-Endian)", 12001),
            Enc::Ascii => ("us-ascii", "US-ASCII", 20127),
            Enc::Latin1 => ("iso-8859-1", "Western European (ISO)", 28591),
            Enc::Cp(n) => return (format!("windows-{n}"), format!("Code page {n}"), n),
        };
        (w.into(), n.into(), c)
    }
    pub fn encode(self, s: &str) -> Vec<u8> {
        match self {
            Enc::Utf8 | Enc::Utf8Bom => s.as_bytes().to_vec(),
            Enc::Utf16Le => s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect(),
            Enc::Utf16Be => s.encode_utf16().flat_map(|c| c.to_be_bytes()).collect(),
            Enc::Utf32Le => s.chars().flat_map(|c| (c as u32).to_le_bytes()).collect(),
            Enc::Utf32Be => s.chars().flat_map(|c| (c as u32).to_be_bytes()).collect(),
            Enc::Ascii => s.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect(),
            Enc::Latin1 => s.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect(),
            Enc::Cp(n) => cp_encode(n, s),
        }
    }
    pub fn decode(self, b: &[u8]) -> String {
        match self {
            Enc::Utf8 | Enc::Utf8Bom => String::from_utf8_lossy(b).into_owned(),
            Enc::Utf16Le => String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
            Enc::Utf16Be => String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect::<Vec<_>>()),
            Enc::Utf32Le => b.chunks_exact(4).map(|c| char::from_u32(u32::from_le_bytes(c.try_into().unwrap())).unwrap_or('\u{fffd}')).collect(),
            Enc::Utf32Be => b.chunks_exact(4).map(|c| char::from_u32(u32::from_be_bytes(c.try_into().unwrap())).unwrap_or('\u{fffd}')).collect(),
            Enc::Ascii => b.iter().map(|c| if *c < 128 { *c as char } else { '\u{fffd}' }).collect(),
            Enc::Latin1 => b.iter().map(|c| *c as char).collect(),
            Enc::Cp(n) => cp_decode(n, b),
        }
    }
}

/// Encoding announced by a byte order mark and its length.
pub fn detect_bom(b: &[u8]) -> Option<(Enc, usize)> {
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        Some((Enc::Utf8Bom, 3))
    } else if b.starts_with(&[0xFF, 0xFE, 0, 0]) {
        Some((Enc::Utf32Le, 4))
    } else if b.starts_with(&[0xFF, 0xFE]) {
        Some((Enc::Utf16Le, 2))
    } else if b.starts_with(&[0xFE, 0xFF]) {
        Some((Enc::Utf16Be, 2))
    } else {
        None
    }
}

/// BOM if present, otherwise UTF-8.
pub fn decode_auto(b: &[u8]) -> String {
    match detect_bom(b) {
        Some((e, n)) => e.decode(&b[n..]),
        None => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Program output: UTF-8 when valid, otherwise the console code page.
pub fn decode_native(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => cp_decode(oemcp(), b),
    }
}

#[cfg(windows)]
pub fn acp() -> u32 {
    unsafe { windows_sys::Win32::Globalization::GetACP() }
}
#[cfg(windows)]
pub fn oemcp() -> u32 {
    unsafe { windows_sys::Win32::Globalization::GetOEMCP() }
}
#[cfg(windows)]
fn cp_decode(cp: u32, b: &[u8]) -> String {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    if b.is_empty() {
        return String::new();
    }
    unsafe {
        let n = MultiByteToWideChar(cp, 0, b.as_ptr(), b.len() as i32, std::ptr::null_mut(), 0);
        let mut w = vec![0u16; n.max(0) as usize];
        MultiByteToWideChar(cp, 0, b.as_ptr(), b.len() as i32, w.as_mut_ptr(), n);
        String::from_utf16_lossy(&w)
    }
}
#[cfg(windows)]
fn cp_encode(cp: u32, s: &str) -> Vec<u8> {
    use windows_sys::Win32::Globalization::WideCharToMultiByte;
    let w: Vec<u16> = s.encode_utf16().collect();
    if w.is_empty() {
        return vec![];
    }
    unsafe {
        let n = WideCharToMultiByte(cp, 0, w.as_ptr(), w.len() as i32, std::ptr::null_mut(), 0, std::ptr::null(), std::ptr::null_mut());
        let mut b = vec![0u8; n.max(0) as usize];
        WideCharToMultiByte(cp, 0, w.as_ptr(), w.len() as i32, b.as_mut_ptr(), n, std::ptr::null(), std::ptr::null_mut());
        b
    }
}
#[cfg(not(windows))]
pub fn acp() -> u32 {
    65001
}
#[cfg(not(windows))]
pub fn oemcp() -> u32 {
    65001
}
#[cfg(not(windows))]
fn cp_decode(_: u32, b: &[u8]) -> String {
    b.iter().map(|c| *c as char).collect()
}
#[cfg(not(windows))]
fn cp_encode(_: u32, s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}
