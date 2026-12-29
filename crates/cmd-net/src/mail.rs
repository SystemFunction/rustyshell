//! `Send-MailMessage`: a small SMTP client with STARTTLS.

use crate::auth::Login;
use crate::sock::{connect, halt_of, os_text, ConnectError, Ctl, Halt, Sock, Stream, TlsOpts};
use rsh_core::dotnet::statics::base64;
use rsh_core::encoding::Enc;
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;
use rsh_core::interp::Shell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

struct Address {
    name: String,
    addr: String,
}

/// `user@host`, `Name <user@host>` or `"Name" <user@host>`.
fn address(t: &str) -> Option<Address> {
    let t = t.trim();
    let (name, addr) = match t.strip_suffix('>').and_then(|x| x.rsplit_once('<')) {
        Some((n, a)) => (n.trim().trim_matches('"'), a.trim()),
        None => ("", t),
    };
    let (user, host) = addr.rsplit_once('@')?;
    let odd = |c: char| c.is_whitespace() || c.is_control() || "<>(),;:\\\"[]@".contains(c);
    if user.is_empty() || host.is_empty() || user.starts_with('.') || user.ends_with('.') || user.contains(odd) || host.contains(odd) {
        return None;
    }
    Some(Address { name: name.replace(['\r', '\n'], " "), addr: addr.to_string() })
}

/// Encoded words for text outside ASCII, folded into header lines.
fn header_text(t: &str, e: Enc, used: usize) -> String {
    let t = t.replace(['\r', '\n'], " ");
    if t.is_ascii() {
        return t;
    }
    let (open, close) = (format!("=?{}?Q?", e.name().0), "?=");
    let mut out = String::new();
    let mut cur = open.clone();
    let mut room = 76usize.saturating_sub(used);
    for c in t.chars() {
        let mut q = String::new();
        for b in e.encode(&c.to_string()) {
            match b {
                b' ' => q.push('_'),
                b if b.is_ascii_alphanumeric() || b".-!*+/".contains(&b) => q.push(b as char),
                b => q += &format!("={b:02X}"),
            }
        }
        if cur.len() + q.len() + close.len() > room && cur.len() > open.len() {
            out += &cur;
            out += close;
            out += "\r\n ";
            cur = open.clone();
            room = 75;
        }
        cur += &q;
    }
    out + &cur + close
}

fn shown(a: &Address, e: Enc) -> String {
    if a.name.is_empty() {
        a.addr.clone()
    } else if a.name.is_ascii() {
        format!("\"{}\" <{}>", a.name.replace('"', "\\\""), a.addr)
    } else {
        format!("{} <{}>", header_text(&a.name, e, 8), a.addr)
    }
}

fn quoted_printable(b: &[u8]) -> String {
    let mut o = String::new();
    let mut n = 0;
    for (i, c) in b.iter().enumerate() {
        let last = i + 1 == b.len();
        let q = match c {
            b'=' => "=3D".into(),
            b' ' | b'\t' if last => format!("={c:02X}"),
            b' '..=b'~' | b'\t' => (*c as char).to_string(),
            c => format!("={c:02X}"),
        };
        if n + q.len() > 75 {
            o += "=\r\n";
            n = 0;
        }
        n += q.len();
        o += &q;
    }
    o
}

fn base64_lines(b: &[u8]) -> String {
    b.chunks(51).map(base64).collect::<Vec<_>>().join("\r\n")
}

// ---- the connection -----------------------------------------------------------

/// A failed delivery: exception type, text, failed recipient and inner error.
struct Bad {
    ty: &'static str,
    msg: String,
    id: &'static str,
}
fn smtp(msg: impl Into<String>) -> Flow2 {
    Flow2::Bad(Bad { ty: "System.Net.Mail.SmtpException", msg: msg.into(), id: "SmtpException" })
}
enum Flow2 {
    Stop,
    Bad(Bad),
}
fn io_bad(e: std::io::Error) -> Flow2 {
    match halt_of(&e) {
        Some(Halt::Interrupt) => Flow2::Stop,
        Some(_) => smtp("The operation has timed out."),
        None => smtp(os_text(&e)),
    }
}

fn describe(code: u16) -> &'static str {
    match code {
        421 => "Service not available, closing transmission channel.",
        450 | 550 => "Mailbox unavailable.",
        451 => "Error in processing.",
        452 => "Insufficient system storage.",
        454 => "Client does not have permission to submit mail to this server.",
        500 => "Syntax error, command unrecognized.",
        501 => "Syntax error in parameters or arguments.",
        502 => "Command not implemented.",
        503 => "Bad sequence of commands.",
        504 => "Command parameter not implemented.",
        530 => "The SMTP server requires a secure connection or the client was not authenticated.",
        551 => "User not local; please try a different path.",
        552 => "Exceeded storage allocation.",
        553 => "Mailbox name not allowed.",
        554 => "Transaction failed.",
        _ => "The server committed a protocol violation.",
    }
}
fn refused(r: &(u16, Vec<String>)) -> String {
    format!("{} The server response was: {}", describe(r.0), r.1.last().map_or("", |l| l.as_str()))
}

struct Smtp {
    s: Option<Stream>,
    buf: Vec<u8>,
}
type Answer = Result<(u16, Vec<String>), Flow2>;
impl Smtp {
    fn put(&mut self, b: &[u8]) -> Result<(), Flow2> {
        let s = self.s.as_mut().expect("open connection");
        s.write_all(b).and_then(|_| s.flush()).map_err(io_bad)
    }
    /// Reads a reply, which may span several lines.
    fn answer(&mut self) -> Answer {
        let mut lines = vec![];
        loop {
            while let Some(i) = self.buf.iter().position(|b| *b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=i).collect();
                let l = String::from_utf8_lossy(&l).trim_end().to_string();
                let code = l.get(..3).and_then(|c| c.parse().ok());
                let Some(code) = code else { return Err(smtp("The server committed a protocol violation.")) };
                lines.push(l.get(4..).unwrap_or("").to_string());
                if l.as_bytes().get(3) != Some(&b'-') {
                    return Ok((code, lines));
                }
            }
            let mut b = [0u8; 4096];
            let n = self.s.as_mut().expect("open connection").read(&mut b).map_err(io_bad)?;
            if n == 0 || self.buf.len() > 1 << 20 {
                return Err(smtp("Service not available, closing transmission channel. The server response was: "));
            }
            self.buf.extend_from_slice(&b[..n]);
        }
    }
    fn ask(&mut self, line: &str) -> Answer {
        self.put(format!("{line}\r\n").as_bytes())?;
        self.answer()
    }
    /// Sends a command whose reply must be a success.
    fn must(&mut self, line: &str) -> Answer {
        let r = self.ask(line)?;
        if (200..400).contains(&r.0) { Ok(r) } else { Err(smtp(refused(&r))) }
    }
}

struct Mail {
    from: Address,
    to: Vec<String>,
    data: Vec<u8>,
    notify: String,
    login: Option<Login>,
    ssl: bool,
}

fn deliver(host: &str, port: u16, ctl: Rc<Ctl>, m: &Mail) -> Result<(), Flow2> {
    ctl.deadline.set(Some(Instant::now() + Duration::from_secs(100)));
    let sock = match connect(host, port, &ctl) {
        Ok(s) => s,
        Err(ConnectError::Resolve(e)) => return Err(io_bad(e)),
        Err(ConnectError::Connect(e)) if halt_of(&e).is_some() => return Err(io_bad(e)),
        Err(ConnectError::Connect(e)) => {
            let at = match host.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(i)) => format!("[::ffff:{i}]:{port}"),
                Ok(i) => format!("[{i}]:{port}"),
                Err(_) => format!("({host}:{port})"),
            };
            return Err(smtp(format!("{} {at}", os_text(&e))));
        }
    };
    let mut c = Smtp { s: Some(Stream::Plain(Sock::new(sock, ctl).map_err(io_bad)?)), buf: vec![] };
    let r = c.answer()?;
    if r.0 != 220 {
        return Err(smtp(refused(&r)));
    }
    let me = std::env::var("COMPUTERNAME").ok().filter(|n| n.is_ascii() && !n.is_empty()).unwrap_or_else(|| "localhost".into());
    let hello = |c: &mut Smtp| -> Answer {
        let r = c.ask(&format!("EHLO {me}"))?;
        if r.0 == 250 { Ok(r) } else { c.must(&format!("HELO {me}")).map(|r| (r.0, vec![])) }
    };
    let mut can = hello(&mut c)?.1;
    let has = |can: &[String], w: &str| can.iter().any(|l| l.split([' ', '=']).next().is_some_and(|x| x.eq_ignore_ascii_case(w)));
    if m.ssl {
        if !has(&can, "STARTTLS") {
            return Err(smtp("Server does not support secure connections."));
        }
        c.must("STARTTLS")?;
        // Nothing sent before the handshake may count as an answer after it.
        c.buf.clear();
        let s = c.s.take().expect("open connection");
        match s.tls(host, &TlsOpts::default()) {
            Ok(s) => c.s = Some(s),
            Err(e) => return Err(Flow2::Bad(Bad { ty: "System.Security.Authentication.AuthenticationException", msg: os_text(&e), id: "AuthenticationException" })),
        }
        can = hello(&mut c)?.1;
    }
    if let Some(l) = &m.login {
        let ways: Vec<String> = can.iter().filter(|l| l.get(..4).is_some_and(|x| x.eq_ignore_ascii_case("AUTH"))).flat_map(|l| l[4..].split([' ', '=']).map(|x| x.to_uppercase()).collect::<Vec<_>>()).collect();
        let (u, p) = (l.user.as_bytes(), l.pass.as_bytes());
        let r = if ways.iter().any(|w| w == "LOGIN") {
            let r = c.ask(&format!("AUTH login {}", base64(u)))?;
            if r.0 == 334 { Some(c.ask(&base64(p))?) } else { Some(r) }
        } else if ways.iter().any(|w| w == "PLAIN") {
            Some(c.ask(&format!("AUTH PLAIN {}", base64(&[&[0], u, &[0], p].concat())))?)
        } else {
            None
        };
        if let Some(r) = r.filter(|r| r.0 != 235) {
            return Err(smtp(format!("The SMTP server requires a secure connection or the client was not authenticated. The server response was: {}", r.1.last().map_or("", |x| x.as_str()))));
        }
    }
    let wide = !m.from.addr.is_ascii() || m.to.iter().any(|t| !t.is_ascii());
    if wide && !has(&can, "SMTPUTF8") {
        return Err(smtp("The client or server is only configured for E-mail addresses with ASCII local-parts."));
    }
    c.must(&format!("MAIL FROM:<{}>{}", m.from.addr, if wide { " SMTPUTF8" } else { "" }))?;
    let dsn = if !m.notify.is_empty() && has(&can, "DSN") { format!(" NOTIFY={}", m.notify) } else { String::new() };
    let mut lost = vec![];
    for t in &m.to {
        let r = c.ask(&format!("RCPT TO:<{t}>{dsn}"))?;
        if !(200..300).contains(&r.0) {
            lost.push(refused(&r));
        }
    }
    if lost.len() < m.to.len() {
        c.must("DATA")?;
        // A line that starts with a dot gets a second one.
        let mut d = Vec::with_capacity(m.data.len() + 64);
        for l in m.data.split_inclusive(|b| *b == b'\n') {
            if l.first() == Some(&b'.') {
                d.push(b'.');
            }
            d.extend_from_slice(l);
        }
        d.extend_from_slice(b"\r\n.\r\n");
        c.put(&d)?;
        let r = c.answer()?;
        if r.0 != 250 {
            return Err(smtp(refused(&r)));
        }
        let _ = c.ask("QUIT");
    }
    match lost.len() {
        0 => Ok(()),
        1 => Err(Flow2::Bad(Bad { ty: "System.Net.Mail.SmtpFailedRecipientException", msg: lost.remove(0), id: "SmtpException" })),
        n => Err(Flow2::Bad(Bad { ty: "System.Net.Mail.SmtpFailedRecipientsException", msg: if n == m.to.len() { "Unable to send to all recipients." } else { "Unable to send to a recipient." }.into(), id: "SmtpFailedRecipientsException" })),
    }
}

// ---- the command --------------------------------------------------------------

fn send_mail(cx: &mut Cx, _: Vec<Value>) -> R<()> {
    cx.sh.warn("The command 'Send-MailMessage' is obsolete. This cmdlet does not guarantee secure connections to SMTP servers. While there is no immediate replacement available in PowerShell, we recommend you do not use Send-MailMessage at this time. See https://aka.ms/SendMailMessage for more information.")?;
    let enc = cx.args.get("Encoding").and_then(Enc::from_value).unwrap_or(Enc::Ascii);
    let bad = "The specified string is not in the form required for an e-mail address.";
    let from = cx.str("From").unwrap_or_default();
    let Some(from) = address(&from) else { return throw("System.FormatException", bad, "FormatException", "InvalidType", Value::Str(from)) };
    let mut lists: [Vec<Address>; 4] = Default::default();
    for (i, n) in ["To", "Bcc", "Cc", "ReplyTo"].iter().enumerate() {
        for t in cx.args.strs(n) {
            match address(&t) {
                Some(a) => lists[i].push(a),
                None => cx.err("System.FormatException", bad, "FormatException", "InvalidType", Value::Str(t))?,
            }
        }
    }
    let server = match cx.str("SmtpServer") {
        Some(s) => s.to_string(),
        None => cx.sh.get_var("PSEmailServer").map(|v| v.to_string_lossy()).unwrap_or_default(),
    };
    if server.is_empty() {
        let m = "The email cannot be sent because no SMTP server was specified. You must specify an SMTP server by using either the SmtpServer parameter or the $PSEmailServer variable.";
        return throw("System.InvalidOperationException", m, "", "InvalidArgument", Value::Null);
    }
    let mut files = vec![];
    for a in cx.args.strs("Attachments") {
        let p = cx.sh.resolve_fs_path(&a);
        match std::fs::read(&p) {
            Ok(d) => files.push((std::path::Path::new(&p).file_name().unwrap_or_default().to_string_lossy().into_owned(), d)),
            Err(e) => return throw("System.IO.FileNotFoundException", if e.kind() == std::io::ErrorKind::NotFound { format!("Could not find file '{p}'.") } else { os_text(&e) }, "FileOpenFailure", "OpenError", Value::Null),
        }
    }

    let list = |l: &[Address]| l.iter().map(|a| shown(a, enc)).collect::<Vec<_>>().join(", ");
    let now = rsh_core::datetime::DateTime::now();
    let off = now.local_offset() / 600_000_000;
    let mut h = format!("MIME-Version: 1.0\r\nFrom: {}\r\n", shown(&from, enc));
    for (n, l) in [("To", &lists[0]), ("Cc", &lists[2]), ("Reply-To", &lists[3])] {
        if !l.is_empty() {
            h += &format!("{n}: {}\r\n", list(l));
        }
    }
    match cx.str("Priority").map(|p| p.to_lowercase()).as_deref() {
        Some("high") => h += "X-Priority: 1\r\nPriority: urgent\r\nImportance: high\r\n",
        Some("low") => h += "X-Priority: 5\r\nPriority: non-urgent\r\nImportance: low\r\n",
        _ => {}
    }
    let (y, mo, d) = now.date();
    let (hh, mi, s) = (now.hour(), now.minute(), now.second());
    let mon = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][mo as usize - 1];
    h += &format!("Date: {d} {mon} {y} {hh:02}:{mi:02}:{s:02} {}{:02}{:02}\r\n", if off < 0 { '-' } else { '+' }, off.abs() / 60, off.abs() % 60);
    if let Some(s) = cx.str("Subject").filter(|s| !s.is_empty()) {
        h += &format!("Subject: {}\r\n", header_text(&s, enc, 9));
    }
    let body = cx.str("Body").filter(|b| !b.is_empty()).map(|b| {
        let kind = if cx.switch("BodyAsHtml") { "html" } else { "plain" };
        format!("Content-Type: text/{kind}; charset={}\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}\r\n", enc.name().0, quoted_printable(&enc.encode(&b)))
    });
    let mut data = h.into_bytes();
    if files.is_empty() {
        data.extend(body.unwrap_or_else(|| "\r\n\r\n".into()).into_bytes());
    } else {
        let b = {
            let g = crate::auth::hex(&rsh_core::dotnet::new_guid()).to_lowercase();
            format!("--boundary_0_{}-{}-{}-{}-{}", &g[..8], &g[8..12], &g[12..16], &g[16..20], &g[20..])
        };
        data.extend(format!("Content-Type: multipart/mixed;\r\n boundary={b}\r\n\r\n").into_bytes());
        if let Some(t) = body {
            data.extend(format!("\r\n--{b}\r\n{t}").into_bytes());
        }
        for (n, d) in &files {
            let n = if n.is_ascii() { if n.contains([' ', ';', ',', '(', ')']) { format!("\"{n}\"") } else { n.clone() } } else { format!("\"{}\"", header_text(n, Enc::Utf8, 48).replace("\r\n ", "")) };
            data.extend(format!("--{b}\r\nContent-Type: application/octet-stream; name={n}\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment\r\n\r\n{}\r\n", base64_lines(d)).into_bytes());
        }
        data.extend(format!("--{b}--\r\n\r\n").into_bytes());
    }
    let notify = {
        let t = cx.str("DeliveryNotificationOption").unwrap_or_default().to_lowercase();
        let has: Vec<&str> = [("onsuccess", "SUCCESS"), ("onfailure", "FAILURE"), ("delay", "DELAY"), ("never", "NEVER")].iter().filter(|x| t.contains(x.0)).map(|x| x.1).collect();
        has.join(",")
    };
    let cred = cx.args.val("Credential");
    let m = Mail {
        login: crate::web::login_of(cx.sh, &cred),
        ssl: cx.switch("UseSsl"),
        to: lists[..3].iter().flatten().map(|a| a.addr.clone()).collect(),
        from,
        data,
        notify,
    };
    let port = cx.int("Port").filter(|p| *p != 0).unwrap_or(25);
    match deliver(&server, port as u16, Rc::new(Ctl::of(cx.sh)), &m) {
        Ok(()) => Ok(()),
        Err(Flow2::Stop) => Err(Flow::Interrupt),
        Err(Flow2::Bad(b)) => {
            let client = obj("System.Net.Mail.SmtpClient", [("Host", Value::str(&server)), ("Port", Value::Int(port as i32)), ("EnableSsl", Value::Bool(m.ssl))]);
            cx.error(ErrorRecord::from_exception(Value::native(Exception::new(b.ty, &b.msg)), b.id, "InvalidOperation", client))
        }
    }
}

pub fn register(sh: &mut Shell) {
    crate::add(sh, &[("send-mailmessage", CmdletEntry::All(send_mail))]);
}
