//! Answers to HTTP authentication challenges: Basic, Digest and, through the
//! operating system, NTLM and Negotiate.

use rsh_core::dotnet::statics::{base64, unbase64};

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Hash by CNG algorithm name (`MD5`, `SHA1`, `SHA256`, `SHA512`).
#[cfg(windows)]
pub fn hash(alg: &str, data: &[u8]) -> Vec<u8> {
    use windows_sys::Win32::Security::Cryptography::*;
    let (h, n) = match alg {
        "MD5" => (BCRYPT_MD5_ALG_HANDLE, 16),
        "SHA1" => (BCRYPT_SHA1_ALG_HANDLE, 20),
        "SHA384" => (BCRYPT_SHA384_ALG_HANDLE, 48),
        "SHA512" => (BCRYPT_SHA512_ALG_HANDLE, 64),
        _ => (BCRYPT_SHA256_ALG_HANDLE, 32),
    };
    let mut o = vec![0u8; n];
    unsafe { BCryptHash(h, std::ptr::null(), 0, data.as_ptr(), data.len() as u32, o.as_mut_ptr(), n as u32) };
    o
}
#[cfg(not(windows))]
pub fn hash(_: &str, _: &[u8]) -> Vec<u8> {
    vec![]
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Login {
    pub user: String,
    pub pass: String,
}

/// Splits `Digest realm="a, b", nonce=x` into scheme and parameters.
pub fn parse_challenge(h: &str) -> (String, Vec<(String, String)>) {
    let (scheme, rest) = h.trim().split_once(' ').unwrap_or((h.trim(), ""));
    let mut p = Vec::new();
    let mut r = rest.trim();
    while let Some((k, v)) = r.split_once('=') {
        let v = v.trim_start();
        let (val, next) = if let Some(q) = v.strip_prefix('"') {
            let e = q.find('"').unwrap_or(q.len());
            (&q[..e], q.get(e + 1..).unwrap_or(""))
        } else {
            let e = v.find(',').unwrap_or(v.len());
            (v[..e].trim(), &v[e..])
        };
        p.push((k.trim().trim_start_matches(',').trim().to_ascii_lowercase(), val.to_string()));
        r = next.trim_start().trim_start_matches(',').trim_start();
    }
    (scheme.to_ascii_lowercase(), p)
}

pub fn basic(l: &Login) -> String {
    format!("Basic {}", base64(format!("{}:{}", l.user, l.pass).as_bytes()))
}

pub fn digest(l: &Login, p: &[(String, String)], method: &str, uri: &str) -> Option<String> {
    let get = |k: &str| p.iter().find(|x| x.0 == k).map(|x| x.1.as_str());
    let alg = get("algorithm").unwrap_or("MD5");
    let (name, sess) = match alg.to_ascii_uppercase().as_str() {
        "MD5" => ("MD5", false),
        "MD5-SESS" => ("MD5", true),
        "SHA-256" => ("SHA256", false),
        "SHA-256-SESS" => ("SHA256", true),
        _ => return None,
    };
    let h = |s: String| hex(&hash(name, s.as_bytes()));
    let (realm, nonce) = (get("realm").unwrap_or(""), get("nonce")?);
    let mut rnd = [0u8; 16];
    rsh_core::dotnet::random_bytes(&mut rnd);
    let cnonce = hex(&rnd);
    let mut a1 = h(format!("{}:{realm}:{}", l.user, l.pass));
    if sess {
        a1 = h(format!("{a1}:{nonce}:{cnonce}"));
    }
    let a2 = h(format!("{method}:{uri}"));
    let qop = get("qop").filter(|q| q.split(',').any(|x| x.trim().eq_ignore_ascii_case("auth")));
    let answer = match qop {
        Some(_) => h(format!("{a1}:{nonce}:00000001:{cnonce}:auth:{a2}")),
        None => h(format!("{a1}:{nonce}:{a2}")),
    };
    let mut o = format!("Digest username=\"{}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{answer}\"", l.user);
    if let Some(x) = get("opaque") {
        o += &format!(", opaque=\"{x}\"");
    }
    if get("algorithm").is_some() {
        o += &format!(", algorithm={alg}");
    }
    if qop.is_some() {
        o += &format!(", cnonce=\"{cnonce}\", nc=00000001, qop=auth");
    }
    Some(o)
}

/// One NTLM or Negotiate conversation.
#[cfg(windows)]
pub struct Sspi {
    cred: windows_sys::Win32::Security::Credentials::SecHandle,
    ctx: Option<windows_sys::Win32::Security::Credentials::SecHandle>,
    spn: Vec<u16>,
}
#[cfg(windows)]
mod sspi {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Security::Authentication::Identity::*;
    use windows_sys::Win32::Security::Credentials::SecHandle;
    use windows_sys::Win32::System::Rpc::{SEC_WINNT_AUTH_IDENTITY_UNICODE, SEC_WINNT_AUTH_IDENTITY_W};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }
    impl Sspi {
        /// Without a login the signed-in user's identity is used.
        pub fn new(package: &str, host: &str, l: Option<&Login>) -> Option<Sspi> {
            let mut cred = SecHandle { dwLower: 0, dwUpper: 0 };
            let mut exp = 0i64;
            let (d, u) = l.map_or(("", ""), |l| l.user.split_once('\\').unwrap_or(("", &l.user)));
            let (mut d, mut u, mut p) = (wide(d), wide(u), wide(l.map_or("", |l| &l.pass)));
            let id = SEC_WINNT_AUTH_IDENTITY_W {
                User: u.as_mut_ptr(),
                UserLength: u.len() as u32 - 1,
                Domain: d.as_mut_ptr(),
                DomainLength: d.len() as u32 - 1,
                Password: p.as_mut_ptr(),
                PasswordLength: p.len() as u32 - 1,
                Flags: SEC_WINNT_AUTH_IDENTITY_UNICODE,
            };
            let auth = if l.is_some() { &id as *const _ as *const core::ffi::c_void } else { null() };
            let pk = wide(package);
            let r = unsafe { AcquireCredentialsHandleW(null(), pk.as_ptr(), SECPKG_CRED_OUTBOUND, null(), auth, None, null(), &mut cred, &mut exp) };
            p.fill(0);
            (r == 0).then(|| Sspi { cred, ctx: None, spn: wide(&format!("HTTP/{host}")) })
        }
        /// Feeds the server's token (base64) and returns the next answer.
        pub fn step(&mut self, token: &str) -> Option<String> {
            let mut inp = if token.is_empty() { vec![] } else { unbase64(token)? };
            let mut out = vec![0u8; 48000];
            let mut ib = SecBuffer { cbBuffer: inp.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: inp.as_mut_ptr().cast() };
            let mut ob = SecBuffer { cbBuffer: out.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: out.as_mut_ptr().cast() };
            let id = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut ib };
            let mut od = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut ob };
            let mut new = SecHandle { dwLower: 0, dwUpper: 0 };
            let (mut attr, mut exp) = (0u32, 0i64);
            let old = self.ctx.as_ref().map_or(null(), |c| c as *const SecHandle);
            let r = unsafe {
                InitializeSecurityContextW(&self.cred, old, self.spn.as_ptr(), ISC_REQ_CONNECTION, 0, SECURITY_NATIVE_DREP, if inp.is_empty() { null() } else { &id }, 0, &mut new, &mut od, &mut attr, &mut exp)
            };
            if r < 0 {
                return None;
            }
            self.ctx = Some(new);
            let _ = null_mut::<u8>();
            Some(base64(&out[..ob.cbBuffer as usize]))
        }
    }
    impl Drop for Sspi {
        fn drop(&mut self) {
            unsafe {
                if let Some(c) = &self.ctx {
                    DeleteSecurityContext(c);
                }
                FreeCredentialsHandle(&self.cred);
            }
        }
    }
}
#[cfg(not(windows))]
pub struct Sspi;
#[cfg(not(windows))]
impl Sspi {
    pub fn new(_: &str, _: &str, _: Option<&Login>) -> Option<Sspi> {
        None
    }
    pub fn step(&mut self, _: &str) -> Option<String> {
        None
    }
}
