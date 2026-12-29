//! ICMP echo requests: `Test-Connection` and `System.Net.NetworkInformation.Ping`.

use crate::message::{raise, Task};
use crate::sock::{connect, halt_of, os_text, resolve, ConnectError, Ctl, Halt};
use rsh_core::dotnet::{bytes, names, s, IpObj};
use rsh_core::error::{ErrorRecord, Exception};
use rsh_core::format::{col, rcol, Get::*, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::members::net_err;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::enum_int;
use rsh_core::value::*;
use std::net::IpAddr;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const STATUS: &str = "System.Net.NetworkInformation.IPStatus";
const TIMED_OUT: i64 = 11010;
const TTL_EXPIRED: i64 = 11013;

/// Runs slow system calls on a helper thread so that Ctrl+C keeps working.
pub fn background<T: Send + 'static>(sh: &Shell, f: impl FnOnce() -> T + Send + 'static) -> R<T> {
    let ctl = Ctl::of(sh);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || drop(tx.send(f())));
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(v) => return Ok(v),
            Err(mpsc::RecvTimeoutError::Timeout) if ctl.check(start).is_ok() => {}
            Err(_) => return Err(Flow::Interrupt),
        }
    }
}

#[derive(Clone)]
pub struct Reply {
    pub status: i64,
    pub addr: IpAddr,
    pub ms: u32,
    pub data: Vec<u8>,
    pub ttl: u8,
}

/// Sends one echo request.
#[cfg(windows)]
fn echo(to: IpAddr, ms: u32, data: &[u8], ttl: u8, whole: bool) -> std::io::Result<Reply> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::{AF_INET6, SOCKADDR_IN6};
    // Large enough for the reply record, the data and an ICMP error.
    let mut out = vec![0u64; (data.len() + 256) / 8 + 1];
    let size = (out.len() * 8) as u32;
    let opt = IP_OPTION_INFORMATION { Ttl: ttl, Tos: 0, Flags: if whole { 2 } else { 0 }, OptionsSize: 0, OptionsData: std::ptr::null_mut() };
    let failed = |ttl| {
        let e = std::io::Error::last_os_error();
        match e.raw_os_error().unwrap_or(0) as i64 {
            st @ 11001..=11050 => Ok(Reply { status: st, addr: to, ms: 0, data: vec![], ttl }),
            _ => Err(e),
        }
    };
    // SAFETY: all buffers outlive the synchronous calls and carry their sizes.
    unsafe {
        match to {
            IpAddr::V4(a) => {
                let h = IcmpCreateFile();
                if h == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }
                let n = IcmpSendEcho2Ex(h, std::ptr::null_mut(), None, std::ptr::null(), 0, u32::from_ne_bytes(a.octets()), data.as_ptr() as _, data.len() as u16, &opt, out.as_mut_ptr() as _, size, ms);
                let r = if n == 0 {
                    failed(ttl)
                } else {
                    let p = &*(out.as_ptr() as *const ICMP_ECHO_REPLY);
                    let st = p.Status as i64;
                    let ok = st == 0 && !p.Data.is_null();
                    Ok(Reply {
                        status: st,
                        addr: IpAddr::V4(p.Address.to_ne_bytes().into()),
                        ms: if st == 0 { p.RoundTripTime } else { 0 },
                        data: if ok { std::slice::from_raw_parts(p.Data as *const u8, p.DataSize as usize).to_vec() } else { vec![] },
                        ttl: p.Options.Ttl,
                    })
                };
                IcmpCloseHandle(h);
                r
            }
            IpAddr::V6(a) => {
                let h = Icmp6CreateFile();
                if h == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }
                let from: SOCKADDR_IN6 = SOCKADDR_IN6 { sin6_family: AF_INET6, ..std::mem::zeroed() };
                let mut dest: SOCKADDR_IN6 = SOCKADDR_IN6 { sin6_family: AF_INET6, ..std::mem::zeroed() };
                dest.sin6_addr.u.Byte = a.octets();
                let n = Icmp6SendEcho2(h, std::ptr::null_mut(), None, std::ptr::null(), &from, &dest, data.as_ptr() as _, data.len() as u16, &opt, out.as_mut_ptr() as _, size, ms);
                let r = if n == 0 {
                    failed(ttl)
                } else {
                    let p = std::ptr::read_unaligned(out.as_ptr() as *const ICMPV6_ECHO_REPLY_LH);
                    let words = p.Address.sin6_addr;
                    let mut b = [0u8; 16];
                    for (i, w) in words.iter().enumerate() {
                        b[i * 2..i * 2 + 2].copy_from_slice(&w.to_ne_bytes());
                    }
                    let st = p.Status as i64;
                    Ok(Reply { status: st, addr: IpAddr::from(b), ms: if st == 0 { p.RoundTripTime } else { 0 }, data: if st == 0 { data.to_vec() } else { vec![] }, ttl })
                };
                IcmpCloseHandle(h);
                r
            }
        }
    }
}
#[cfg(not(windows))]
fn echo(_: IpAddr, _: u32, _: &[u8], _: u8, _: bool) -> std::io::Result<Reply> {
    Err(std::io::Error::other("ICMP is only available on Windows in this build."))
}

fn send(sh: &Shell, to: IpAddr, ms: u32, data: &[u8], ttl: u8, whole: bool) -> R<std::io::Result<Reply>> {
    let d = data.to_vec();
    background(sh, move || echo(to, ms, &d, ttl, whole))
}

fn fill(n: usize) -> Vec<u8> {
    (0..n).map(|i| b'a' + (i % 23) as u8).collect()
}

pub fn status(v: i64) -> Value {
    enum_int(STATUS, v)
}

fn reply_value(r: &Reply) -> Value {
    let opts = if r.status == 0 { obj("System.Net.NetworkInformation.PingOptions", [("Ttl", Value::Int(r.ttl as i32)), ("DontFragment", Value::Bool(false))]) } else { Value::Null };
    obj(
        "System.Net.NetworkInformation.PingReply",
        [("Status", status(r.status)), ("Address", Value::native(IpObj(r.addr))), ("RoundtripTime", Value::Long(r.ms as i64)), ("Options", opts), ("Buffer", Value::bytes(&r.data))],
    )
}

// ---- names ------------------------------------------------------------------

/// Canonical name and addresses of a host, like `Dns.GetHostEntry`.
#[cfg(windows)]
pub fn host_entry(name: &str) -> std::io::Result<(String, Vec<IpAddr>)> {
    use windows_sys::Win32::Networking::WinSock::*;
    // Starts the socket library.
    let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    // An empty name means this computer.
    let mut look = if name.is_empty() { std::env::var("COMPUTERNAME").unwrap_or_default() } else { name.to_string() };
    if let Ok(ip) = name.parse::<IpAddr>() {
        let mut b = [0u16; 1025];
        // SAFETY: the address record matches its family and length.
        let r = unsafe {
            match ip {
                IpAddr::V4(a) => {
                    let mut k: SOCKADDR_IN = std::mem::zeroed();
                    k.sin_family = AF_INET;
                    k.sin_addr.S_un.S_addr = u32::from_ne_bytes(a.octets());
                    GetNameInfoW(&k as *const _ as _, std::mem::size_of_val(&k) as i32, b.as_mut_ptr(), b.len() as u32, std::ptr::null_mut(), 0, NI_NAMEREQD as i32)
                }
                IpAddr::V6(a) => {
                    let mut k: SOCKADDR_IN6 = std::mem::zeroed();
                    k.sin6_family = AF_INET6;
                    k.sin6_addr.u.Byte = a.octets();
                    GetNameInfoW(&k as *const _ as _, std::mem::size_of_val(&k) as i32, b.as_mut_ptr(), b.len() as u32, std::ptr::null_mut(), 0, NI_NAMEREQD as i32)
                }
            }
        };
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r));
        }
        look = String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(0)]);
    }
    let w: Vec<u16> = look.encode_utf16().chain([0]).collect();
    // SAFETY: the list returned by the system is walked and then released.
    unsafe {
        let mut hints: ADDRINFOW = std::mem::zeroed();
        hints.ai_flags = AI_CANONNAME as i32;
        hints.ai_socktype = SOCK_STREAM;
        let mut res: *mut ADDRINFOW = std::ptr::null_mut();
        let r = GetAddrInfoW(w.as_ptr(), std::ptr::null(), &hints, &mut res);
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r));
        }
        let (mut host, mut ips) = (look.clone(), vec![]);
        let mut p = res;
        while !p.is_null() {
            let i = &*p;
            if !i.ai_canonname.is_null() {
                let n = (0..).take_while(|k| *i.ai_canonname.add(*k) != 0).count();
                host = String::from_utf16_lossy(std::slice::from_raw_parts(i.ai_canonname, n));
            }
            match i.ai_family as u16 {
                AF_INET => ips.push(IpAddr::V4((*(i.ai_addr as *const SOCKADDR_IN)).sin_addr.S_un.S_addr.to_ne_bytes().into())),
                AF_INET6 => ips.push(IpAddr::V6((*(i.ai_addr as *const SOCKADDR_IN6)).sin6_addr.u.Byte.into())),
                _ => {}
            }
            p = i.ai_next;
        }
        FreeAddrInfoW(res);
        Ok((host, ips))
    }
}
#[cfg(not(windows))]
pub fn host_entry(name: &str) -> std::io::Result<(String, Vec<IpAddr>)> {
    Ok((name.to_string(), resolve(name, 0)?.into_iter().map(|a| a.ip()).collect()))
}

fn socket_exception(e: &std::io::Error) -> Exception {
    let mut x = Exception::new("System.Net.Sockets.SocketException", &os_text(e));
    let c = e.raw_os_error().unwrap_or(0);
    x.props.push(("SocketErrorCode".into(), enum_int("System.Net.Sockets.SocketError", c as i64)));
    x.props.push(("ErrorCode".into(), Value::Int(c)));
    x
}

// ---- Ping -------------------------------------------------------------------

struct Ping;
impl NativeObj for Ping {
    fn type_name(&self) -> Rc<str> {
        "System.Net.NetworkInformation.Ping".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Site", "Container"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Dispose", "Send", "SendAsync", "SendAsyncCancel", "SendPingAsync"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        ["Site", "Container"].iter().any(|x| x.eq_ignore_ascii_case(n)).then_some(Value::Null)
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "dispose" | "sendasynccancel" => return Some(Ok(Value::Empty)),
            "sendpingasync" => return self.call(sh, me, "Send", a).map(Task::from),
            "send" if !a.is_empty() => {}
            _ => return None,
        }
        Some((|| {
            let ms = match a.get(1) {
                Some(Value::Span(t)) => t / 10_000,
                Some(v) => v.as_i64().unwrap_or(5000),
                None => 5000,
            };
            if ms < 0 {
                return net_err("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'timeout')");
            }
            let data = match a.get(2) {
                Some(b) => bytes(sh, b)?,
                None => fill(32),
            };
            let (mut ttl, mut whole) = (128, false);
            if let Some(o) = a.get(3).filter(|o| !o.is_null()) {
                ttl = sh.get_member(o, "Ttl")?.as_i64().unwrap_or(128) as u8;
                whole = sh.get_member(o, "DontFragment")?.truthy();
            }
            let failed = |e: Exception| {
                let mut x = Exception::new("System.Net.NetworkInformation.PingException", "An exception occurred during a Ping request.");
                x.inner = Some(Value::native(e));
                raise(Value::native(x))
            };
            let host = a[0].as_native::<IpObj>().map_or_else(|| a[0].to_string_lossy(), |i| i.0.to_string());
            let ips = background(sh, move || resolve(&host, 0))?.map_err(|e| failed(socket_exception(&e)))?;
            let Some(to) = ips.first() else { return Err(failed(Exception::new("System.Net.Sockets.SocketException", "No such host is known."))) };
            let r = send(sh, to.ip(), ms as u32, &data, ttl, whole)?.map_err(|e| failed(Exception::new("System.ComponentModel.Win32Exception", &os_text(&e))))?;
            Ok(reply_value(&r))
        })())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let _ = sh;
    Some(Ok(match ty {
        "System.Net.NetworkInformation.Ping" => Value::native(Ping),
        "System.Net.NetworkInformation.PingOptions" => obj(ty, [("Ttl", Value::Int(a.first().and_then(|v| v.as_i64()).unwrap_or(128) as i32)), ("DontFragment", Value::Bool(a.get(1).is_some_and(|v| v.truthy())))]),
        _ => return None,
    }))
}

pub fn statics(sh: &mut Shell, ty: &str, m: &str, a: Option<&[Value]>) -> Option<R<Value>> {
    if ty != "System.Net.Dns" {
        return None;
    }
    let l = m.to_ascii_lowercase();
    let a = a.filter(|a| !a.is_empty())?;
    if !matches!(l.as_str(), "gethostentry" | "gethostbyname" | "gethostbyaddress" | "resolve") {
        return None;
    }
    let h = a[0].as_native::<IpObj>().map_or_else(|| s(a, 0).to_string(), |i| i.0.to_string());
    Some(match background(sh, move || host_entry(&h)) {
        Ok(Ok((host, ips))) => {
            let ips = ips.into_iter().filter(|i| l != "gethostbyname" || i.is_ipv4()).map(|i| Value::native(IpObj(i))).collect();
            Ok(obj("System.Net.IPHostEntry", [("HostName", Value::string(host)), ("Aliases", Value::array(vec![])), ("AddressList", Value::array(ips))]))
        }
        Ok(Err(e)) => Err(raise(Value::native(socket_exception(&e)))),
        Err(e) => Err(e),
    })
}

// ---- Test-Connection ----------------------------------------------------------

const ID: &str = "TestConnectionException";

fn problem(cx: &mut Cx, cat: &str, target: Value, msg: String, inner: Option<Exception>) -> R<()> {
    let mut x = Exception::new("System.Net.NetworkInformation.PingException", &msg);
    x.inner = inner.map(Value::native);
    cx.error(ErrorRecord::from_exception(Value::native(x), ID, cat, target))
}

struct Target {
    given: String,
    name: String,
    ip: IpAddr,
}

/// Finds the address to test; reports why there is none.
fn target(cx: &mut Cx, t: &str) -> R<Option<Target>> {
    let (v4, v6, names) = (cx.switch("IPv4"), cx.switch("IPv6"), cx.switch("ResolveDestination"));
    let fits = |i: &IpAddr| !(v4 && !i.is_ipv4() || v6 && !i.is_ipv6());
    let fail = |n: &str, w: &str| format!("Testing connection to computer '{n}' failed: {w}");
    let absent = "Target IPv4/IPv6 address absent.";
    let lookup = |cx: &Cx, n: &str| {
        let n = n.to_string();
        background(cx.sh, move || host_entry(&n))
    };
    if let Ok(ip) = t.parse::<IpAddr>() {
        if !fits(&ip) {
            problem(cx, "ResourceUnavailable", Value::str(t), fail(t, absent), None)?;
            return Ok(None);
        }
        let name = if names {
            match lookup(cx, t)? {
                Ok(h) => h.0,
                Err(e) => return Err(raise(Value::native(socket_exception(&e)))),
            }
        } else {
            ip.to_string()
        };
        return Ok(Some(Target { given: t.into(), name, ip }));
    }
    let (host, ips) = match lookup(cx, t)? {
        Ok(h) => h,
        Err(e) => {
            if !cx.switch("Quiet") {
                problem(cx, "ResourceUnavailable", Value::str(t), fail(t, "Cannot resolve the target name."), Some(socket_exception(&e)))?;
            }
            return Ok(None);
        }
    };
    let name = if names { host } else { t.to_string() };
    match ips.iter().find(|i| fits(i)) {
        Some(ip) => Ok(Some(Target { given: t.into(), name, ip: *ip })),
        None => {
            problem(cx, "ResourceUnavailable", Value::str(&name), fail(&name, absent), None)?;
            Ok(None)
        }
    }
}

struct Plan {
    source: String,
    quiet: bool,
    count: i64,
    delay: i64,
    ms: u32,
    hops: u8,
    size: usize,
    whole: bool,
}

fn ping_props(p: &Plan, name: &str, r: &Reply, n: i64) -> [(&'static str, Value); 9] {
    let ok = r.status == 0;
    [
        ("Ping", Value::UInt(n as u32)),
        ("Source", Value::str(&p.source)),
        ("Destination", Value::str(name)),
        ("Address", if ok { Value::native(IpObj(r.addr)) } else { Value::Null }),
        ("DisplayAddress", if ok { Value::string(r.addr.to_string()) } else { Value::str("*") }),
        ("Latency", Value::Long(r.ms as i64)),
        ("Status", status(r.status)),
        ("BufferSize", Value::Int(if p.size == 0 { 32 } else { p.size as i32 })),
        ("Reply", reply_value(r)),
    ]
}

fn ping(cx: &mut Cx, p: &Plan, t: &Target) -> R<()> {
    let data = fill(p.size);
    let mut all = true;
    for i in 1..=p.count {
        match send(cx.sh, t.ip, p.ms, &data, p.hops, p.whole)? {
            Ok(r) => {
                all &= r.status == 0;
                if !p.quiet {
                    cx.write(obj("Microsoft.PowerShell.Commands.TestConnectionCommand+PingStatus", ping_props(p, &t.name, &r, i)))?;
                }
            }
            Err(e) => {
                all = false;
                let m = format!("Testing connection to computer '{}' failed: An exception occurred during a Ping request.", t.name);
                problem(cx, "ResourceUnavailable", Value::str(&t.name), m, Some(Exception::new("System.ComponentModel.Win32Exception", &os_text(&e))))?;
                continue;
            }
        }
        if i < p.count && p.delay > 0 {
            cx.sh.sleep(p.delay as u64 * 1000)?;
        }
    }
    if p.quiet {
        cx.write(Value::Bool(all))?;
    }
    Ok(())
}

fn trace(cx: &mut Cx, p: &Plan, t: &Target) -> R<()> {
    let data = fill(p.size);
    let ms = p.ms;
    let mut hop = 1;
    let gone = |r: &Reply| r.addr.is_unspecified();
    loop {
        // First find out who answers at this distance.
        let mut found = send(cx.sh, t.ip, ms, &data, hop, p.whole)?.unwrap_or(Reply { status: TIMED_OUT, addr: t.ip, ms: 0, data: vec![], ttl: 0 });
        for _ in 0..2 {
            if found.status != TIMED_OUT {
                break;
            }
            if let Ok(r) = send(cx.sh, t.ip, ms, &data, hop, p.whole)? {
                found = r;
            }
        }
        let at = if gone(&found) { t.ip } else { found.addr };
        let shown = found.addr.to_string();
        let router = if found.status == TIMED_OUT {
            shown
        } else if cx.switch("ResolveDestination") {
            let q = shown.clone();
            background(cx.sh, move || host_entry(&q))?.map_or(shown, |h| h.0)
        } else {
            shown
        };
        for i in 1..=3 {
            let start = Instant::now();
            match send(cx.sh, at, ms, &data, hop, p.whole)? {
                Ok(mut r) => {
                    if r.status != 0 {
                        r.ms = start.elapsed().as_millis() as u32;
                    }
                    if !p.quiet {
                        let ok = r.status == 0;
                        cx.write(obj(
                            "Microsoft.PowerShell.Commands.TestConnectionCommand+TraceStatus",
                            [
                                ("Hop", Value::Int(hop as i32)),
                                ("Hostname", Value::str(&router)),
                                ("Ping", Value::UInt(i)),
                                ("HopAddress", if ok { Value::native(IpObj(r.addr)) } else { Value::Null }),
                                ("Latency", Value::Long(r.ms as i64)),
                                ("Status", status(r.status)),
                                ("Source", Value::str(&p.source)),
                                ("Target", Value::str(&t.name)),
                                ("TargetAddress", Value::native(IpObj(t.ip))),
                                ("Reply", reply_value(&r)),
                            ],
                        ))?;
                    }
                }
                Err(e) => {
                    let m = format!("Testing connection to computer '{}' failed: An exception occurred during a Ping request.", t.name);
                    problem(cx, "ResourceUnavailable", Value::str(&t.name), m, Some(Exception::new("System.ComponentModel.Win32Exception", &os_text(&e))))?;
                    continue;
                }
            }
            cx.sh.sleep(50)?;
        }
        if hop >= p.hops || !matches!(found.status, TTL_EXPIRED | TIMED_OUT) {
            let reached = !matches!(found.status, TTL_EXPIRED | TIMED_OUT) && hop < p.hops;
            if p.quiet {
                return cx.write(Value::Bool(reached));
            }
            if hop >= p.hops {
                let m = format!("Cannot complete traceroute to destination '{}': Number of hops required to reach host exceeds MaxHops ({}).", t.name, p.hops);
                problem(cx, "ConnectionError", Value::native(IpObj(t.ip)), m, None)?;
            }
            return Ok(());
        }
        hop += 1;
    }
}

fn mtu(cx: &mut Cx, p: &Plan, t: &Target) -> R<()> {
    let (mut high, mut cur, mut low) = (10000usize, 1473usize, if t.ip.is_ipv6() { 1280 } else { 68 });
    let (mut last, mut best) = (None, None);
    let mut retry = 1;
    while low < high - 1 {
        let r = send(cx.sh, t.ip, p.ms, &fill(cur), p.hops, true)?;
        let word = match r {
            Ok(r) if matches!(r.status, 11009 | TIMED_OUT) => {
                high = cur;
                last = Some(r);
                retry = 1;
                None
            }
            Ok(r) if r.status == 0 => {
                low = cur;
                best = Some(r);
                retry = 1;
                None
            }
            Ok(_) if retry < p.count => {
                retry += 1;
                continue;
            }
            Ok(r) => Some(status(r.status).to_string_lossy()),
            Err(_) => Some("An exception occurred during a Ping request.".into()),
        };
        if let Some(w) = word {
            return problem(cx, "ResourceUnavailable", Value::native(IpObj(t.ip)), format!("Testing connection to computer '{}' failed: {w}", t.ip), None);
        }
        cur = (low + high) / 2;
        cx.sh.sleep(100)?;
    }
    if p.quiet {
        return cx.write(Value::Int(cur as i32));
    }
    match (best, last) {
        (Some(r), _) => {
            let [a, b, c, d, e, f, g, _, h] = ping_props(p, &t.name, &r, 1);
            cx.write(obj("Microsoft.PowerShell.Commands.TestConnectionCommand+PingMtuStatus", [("MtuSize", Value::Int(cur as i32)), a, b, c, d, e, f, g, ("BufferSize", Value::Int(r.data.len() as i32)), h]))
        }
        (None, Some(r)) => cx.err("System.TimeoutException", t.ip.to_string(), ID, "ResourceUnavailable", reply_value(&r)),
        _ => Ok(()),
    }
}

fn tcp(cx: &mut Cx, p: &Plan, t: &Target, port: u16) -> R<()> {
    let detailed = cx.switch("Detailed");
    for i in 1..=p.count {
        let ctl = Ctl::of(cx.sh);
        let start = Instant::now();
        ctl.deadline.set(Some(start + Duration::from_millis(p.ms as u64)));
        let code = match connect(&t.ip.to_string(), port, &ctl) {
            Ok(_) => 0,
            Err(ConnectError::Resolve(e) | ConnectError::Connect(e)) => match halt_of(&e) {
                Some(Halt::Interrupt) => return Err(Flow::Interrupt),
                Some(_) => 10060,
                None => e.raw_os_error().unwrap_or(-1),
            },
        };
        let ms = if code == 0 { start.elapsed().as_millis() as i64 } else { 0 };
        if !detailed {
            return cx.write(Value::Bool(code == 0));
        }
        cx.write(obj(
            "Microsoft.PowerShell.Commands.TestConnectionCommand+TcpPortStatus",
            [
                ("Id", Value::Int(i as i32)),
                ("Source", Value::str(&p.source)),
                ("Target", Value::str(&t.given)),
                ("TargetAddress", Value::native(IpObj(t.ip))),
                ("Port", Value::Int(port as i32)),
                ("Latency", Value::Long(ms)),
                ("Connected", Value::Bool(code == 0)),
                ("Status", enum_int("System.Net.Sockets.SocketError", code as i64)),
            ],
        ))?;
        if i < p.count {
            cx.sh.sleep(p.delay as u64 * 1000)?;
        }
    }
    Ok(())
}

fn test_connection(cx: &mut Cx) -> R<()> {
    let port = cx.int("TcpPort");
    let source = match cx.str("Source") {
        Some(s) => s.to_string(),
        None => std::env::var("COMPUTERNAME").unwrap_or_default(),
    };
    let p = Plan {
        source,
        quiet: cx.switch("Quiet"),
        count: if cx.switch("Repeat") { i32::MAX as i64 } else { cx.int("Count").unwrap_or(if port.is_some() { 1 } else { 4 }) },
        delay: cx.int("Delay").unwrap_or(1),
        ms: (cx.int("TimeoutSeconds").unwrap_or(5) * 1000).min(i32::MAX as i64) as u32,
        hops: cx.int("MaxHops").unwrap_or(128).clamp(1, 255) as u8,
        size: cx.int("BufferSize").unwrap_or(32) as usize,
        whole: cx.switch("DontFragment"),
    };
    for n in cx.args.strs("TargetName") {
        match target(cx, &n)? {
            Some(t) => match port {
                Some(port) => tcp(cx, &p, &t, port as u16)?,
                None if cx.switch("MtuSize") => mtu(cx, &p, &t)?,
                None if cx.switch("Traceroute") => trace(cx, &p, &t)?,
                None => ping(cx, &p, &t)?,
            },
            None if cx.switch("Traceroute") => {
                if !p.quiet {
                    cx.write(Value::Bool(false))?;
                }
            }
            None if p.quiet => cx.write(if cx.switch("MtuSize") { Value::Int(-1) } else { Value::Bool(false) })?,
            None => {}
        }
    }
    Ok(())
}

fn unless_lost(sh: &mut Shell, v: &Value, n: &str) -> R<String> {
    if sh.get_member(v, "Status")?.as_i64() == Some(TIMED_OUT) {
        return Ok("*".into());
    }
    let x = sh.get_member(v, n)?;
    Ok(sh.to_str(&x)?.to_string())
}
fn latency(sh: &mut Shell, v: &Value) -> R<String> {
    unless_lost(sh, v, "Latency")
}
fn size(sh: &mut Shell, v: &Value) -> R<String> {
    unless_lost(sh, v, "BufferSize")
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.TestConnectionCommand+PingStatus"],
        group: Some(("   Destination: ", P("Destination"))),
        kind: ViewKind::Table {
            cols: &[rcol("Ping", 4, P("Ping")), col("Source", 16, P("Source")), col("Address", 25, P("DisplayAddress")), rcol("Latency(ms)", 7, F(latency)), rcol("BufferSize(B)", 10, F(size)), col("Status", 16, P("Status"))],
            autosize: false,
        },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.TestConnectionCommand+PingMtuStatus"],
        group: Some(("   Destination: ", P("Destination"))),
        kind: ViewKind::Table { cols: &[col("Source", 16, P("Source")), col("Address", 25, P("DisplayAddress")), rcol("Latency(ms)", 7, F(latency)), col("Status", 16, P("Status")), rcol("MtuSize(B)", 7, P("MtuSize"))], autosize: false },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.TestConnectionCommand+TraceStatus"],
        group: Some(("   Target: ", P("Target"))),
        kind: ViewKind::Table {
            cols: &[rcol("Hop", 3, P("Hop")), col("Hostname", 25, P("Hostname")), rcol("Ping", 4, P("Ping")), rcol("Latency(ms)", 7, F(latency)), col("Status", 16, P("Status")), col("Source", 12, P("Source")), col("TargetAddress", 15, P("TargetAddress"))],
            autosize: false,
        },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.Commands.TestConnectionCommand+TcpPortStatus"],
        group: Some(("   Target: ", P("Target"))),
        kind: ViewKind::Table {
            cols: &[rcol("Id", 4, P("Id")), col("Source", 16, P("Source")), col("Address", 25, P("TargetAddress")), rcol("Port", 7, P("Port")), rcol("Latency(ms)", 7, P("Latency")), col("Connected", 10, P("Connected")), col("Status", 24, P("Status"))],
            autosize: false,
        },
    },
];

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("test-connection", CmdletEntry::Proc(test_connection))]);
    rsh_core::format::register_views(VIEWS);
    sh.ext.statics.push(Rc::new(statics));
}
