//! Blocking connections that notice Ctrl+C and deadlines, with optional TLS
//! from the operating system.

use std::cell::Cell;
use std::io::{Error, ErrorKind, Read, Result as IoResult, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Why a transfer stopped early; travels inside `io::Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    Interrupt,
    Timeout,
    ReadTimeout,
}
impl std::fmt::Display for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Halt::Interrupt => "The operation was canceled.",
            _ => "The operation has timed out.",
        })
    }
}
impl std::error::Error for Halt {}

pub fn halt_of(e: &Error) -> Option<Halt> {
    e.get_ref().and_then(|x| x.downcast_ref::<Halt>()).copied()
}

/// Limits of the request that currently uses a connection.
#[derive(Default)]
pub struct Ctl {
    pub cancel: Option<Arc<AtomicBool>>,
    pub deadline: Cell<Option<Instant>>,
    pub per_read: Cell<Option<Duration>>,
}

impl Ctl {
    pub fn of(sh: &rsh_core::interp::Shell) -> Ctl {
        Ctl { cancel: sh.state.cancel.clone(), ..Default::default() }
    }
    pub fn check(&self, since: Instant) -> IoResult<()> {
        let stop = match &self.cancel {
            Some(c) => c.load(Relaxed),
            None => rsh_core::interp::INTERRUPT.load(Relaxed),
        };
        if stop {
            return Err(Error::other(Halt::Interrupt));
        }
        if self.deadline.get().is_some_and(|d| Instant::now() >= d) {
            return Err(Error::other(Halt::Timeout));
        }
        if self.per_read.get().is_some_and(|d| since.elapsed() >= d) {
            return Err(Error::other(Halt::ReadTimeout));
        }
        Ok(())
    }
}

/// Waits until the socket is ready, at most for `ms`.
#[cfg(windows)]
fn wait(s: &TcpStream, write: bool, ms: i32) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, POLLWRNORM, WSAPOLLFD};
    let mut f = WSAPOLLFD { fd: s.as_raw_socket() as _, events: if write { POLLWRNORM } else { POLLRDNORM }, revents: 0 };
    unsafe { WSAPoll(&mut f, 1, ms) };
}
#[cfg(not(windows))]
fn wait(_: &TcpStream, _: bool, _: i32) {
    std::thread::sleep(Duration::from_millis(2));
}

pub struct Sock {
    pub s: TcpStream,
    pub ctl: Rc<Ctl>,
}
impl Sock {
    pub fn new(s: TcpStream, ctl: Rc<Ctl>) -> IoResult<Sock> {
        s.set_nonblocking(true)?;
        let _ = s.set_nodelay(true);
        Ok(Sock { s, ctl })
    }
    /// The peer closed the connection or sent something unasked.
    pub fn stale(&self) -> bool {
        !matches!(self.s.peek(&mut [0]), Err(e) if e.kind() == ErrorKind::WouldBlock)
    }
    fn retry<T>(&self, write: bool, mut f: impl FnMut() -> IoResult<T>) -> IoResult<T> {
        let start = Instant::now();
        loop {
            match f() {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.ctl.check(start)?;
                    wait(&self.s, write, 100);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => return r,
            }
        }
    }
}
impl Read for Sock {
    fn read(&mut self, b: &mut [u8]) -> IoResult<usize> {
        self.retry(false, || (&self.s).read(b))
    }
}
impl Write for Sock {
    fn write(&mut self, b: &[u8]) -> IoResult<usize> {
        self.retry(true, || (&self.s).write(b))
    }
    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

/// Resolves a host name, in brackets or not.
pub fn resolve(host: &str, port: u16) -> IoResult<Vec<SocketAddr>> {
    use std::net::ToSocketAddrs;
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = h.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    Ok((h, port).to_socket_addrs()?.collect())
}

#[derive(Debug)]
pub enum ConnectError {
    Resolve(Error),
    Connect(Error),
}

/// Connects to the first address that answers. Name lookup and connection
/// attempts run on helper threads so that they can be abandoned.
pub fn connect(host: &str, port: u16, ctl: &Ctl) -> Result<TcpStream, ConnectError> {
    use ConnectError::*;
    let (tx, rx) = mpsc::channel::<Result<TcpStream, ConnectError>>();
    let h = host.to_string();
    std::thread::spawn(move || {
        let addrs = match resolve(&h, port) {
            Ok(a) if a.is_empty() => return drop(tx.send(Err(Resolve(Error::other("No such host is known."))))),
            Ok(a) => a,
            Err(e) => return drop(tx.send(Err(Resolve(e)))),
        };
        // Give each address a head start, then try the next one in parallel.
        let gap = Duration::from_millis(if addrs[0].ip().is_loopback() { 20 } else { 250 });
        let (atx, arx) = mpsc::channel();
        let (mut open, mut last) = (0, None);
        let mut it = addrs.into_iter();
        loop {
            let more = it.next();
            if let Some(a) = more {
                let atx = atx.clone();
                open += 1;
                std::thread::spawn(move || drop(atx.send(TcpStream::connect(a))));
            } else if open == 0 {
                break;
            }
            let r = if it.len() > 0 { arx.recv_timeout(gap).ok() } else { arx.recv().ok() };
            match r {
                Some(Ok(s)) => return drop(tx.send(Ok(s))),
                Some(Err(e)) => {
                    open -= 1;
                    last = Some(e);
                }
                None => {}
            }
        }
        let _ = tx.send(Err(Connect(last.unwrap_or_else(|| Error::other("No address")))));
    });
    let start = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Timeout) => ctl.check(start).map_err(Connect)?,
            Err(_) => return Err(Connect(Error::other("The connection attempt failed."))),
        }
    }
}

/// How to set up TLS.
#[derive(Clone, Default)]
pub struct TlsOpts {
    pub insecure: bool,
    /// Bits of `SslProtocols`: 192, 768, 3072, 12288.
    pub protocols: u32,
    #[cfg(windows)]
    pub client_cert: Option<schannel::cert_context::CertContext>,
}

pub enum Stream {
    Plain(Sock),
    #[cfg(windows)]
    Tls(Box<schannel::tls_stream::TlsStream<Sock>>),
}

impl Stream {
    fn sock(&mut self) -> &mut Sock {
        match self {
            Stream::Plain(s) => s,
            #[cfg(windows)]
            Stream::Tls(t) => t.get_mut(),
        }
    }
    pub fn set_ctl(&mut self, c: &Rc<Ctl>) {
        self.sock().ctl = c.clone();
    }
    pub fn stale(&mut self) -> bool {
        self.sock().stale()
    }
    pub fn socket(&mut self) -> &TcpStream {
        &self.sock().s
    }

    /// Upgrades a plain connection. The error text names the reason a
    /// certificate was rejected.
    #[cfg(windows)]
    pub fn tls(self, host: &str, o: &TlsOpts) -> IoResult<Stream> {
        use schannel::schannel_cred::{Direction, Protocol, SchannelCred};
        use schannel::tls_stream::{Builder, HandshakeError};
        let Stream::Plain(sock) = self else { return Ok(self) };
        let mut cb = SchannelCred::builder();
        if o.protocols != 0 {
            let all = [(192, Protocol::Tls10), (768, Protocol::Tls11), (3072, Protocol::Tls12), (12288, Protocol::Tls13)];
            cb.enabled_protocols(&all.iter().filter(|(b, _)| o.protocols & b != 0).map(|x| x.1).collect::<Vec<_>>());
        }
        if let Some(c) = &o.client_cert {
            cb.cert(c.clone());
        }
        let cred = cb.acquire(Direction::Outbound)?;
        let mut b = Builder::new();
        b.domain(host.trim_start_matches('[').trim_end_matches(']'));
        b.use_sni(host.parse::<IpAddr>().is_err() && !host.starts_with('['));
        if o.insecure {
            b.accept_invalid_hostnames(true).verify_callback(|_| Ok(()));
        } else {
            b.verify_callback(|r| r.result().map_err(|e| Error::other(cert_problem(&e))));
        }
        match b.connect(cred, sock) {
            Ok(t) => Ok(Stream::Tls(Box::new(t))),
            Err(HandshakeError::Failure(e)) => Err(e),
            Err(HandshakeError::Interrupted(_)) => Err(Error::other("The TLS handshake was interrupted.")),
        }
    }
    #[cfg(not(windows))]
    pub fn tls(self, _: &str, _: &TlsOpts) -> IoResult<Stream> {
        Err(Error::other("TLS is only available on Windows in this build."))
    }
}

/// Words a failed chain check the way .NET does.
#[cfg(windows)]
fn cert_problem(e: &Error) -> String {
    let chain = |w: &str| format!("The remote certificate is invalid because of errors in the certificate chain: {w}");
    match e.raw_os_error().unwrap_or(0) as u32 {
        0x800B0109 => chain("UntrustedRoot"),
        0x800B010A => chain("PartialChain"),
        0x800B0101 => chain("NotTimeValid"),
        0x800B010C | 0x80092010 => chain("Revoked"),
        0x800B0110 => chain("NotValidForUsage"),
        0x800B010F => "The remote certificate is invalid according to the validation procedure: RemoteCertificateNameMismatch".into(),
        _ => format!("The remote certificate was rejected: {}", os_text(e)),
    }
}

/// The system's message without Rust's error number suffix.
pub fn os_text(e: &Error) -> String {
    let t = e.to_string();
    t.split(" (os error").next().unwrap_or("").trim().to_string()
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> IoResult<usize> {
        match self {
            Stream::Plain(s) => s.read(b),
            #[cfg(windows)]
            Stream::Tls(t) => t.read(b),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> IoResult<usize> {
        match self {
            Stream::Plain(s) => s.write(b),
            #[cfg(windows)]
            Stream::Tls(t) => t.write(b),
        }
    }
    fn flush(&mut self) -> IoResult<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            #[cfg(windows)]
            Stream::Tls(t) => t.flush(),
        }
    }
}
