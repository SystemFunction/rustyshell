//! Get-Date, Set-Date, New-TimeSpan, Get-Uptime and Start-Sleep.

use crate::add;
use rsh_core::culture;
use rsh_core::datetime::{self, DateTime, Kind};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

const TICKS: i64 = 10_000_000;
const EPOCH: i64 = 621_355_968_000_000_000;

fn hinted(d: DateTime, hint: Value) -> Value {
    let v = Value::Date(d);
    let o = PsObject { types: RefCell::new(Rc::from(vec![])), members: Default::default(), class: None, base: RefCell::new(v) };
    o.set("DisplayHint", if hint.is_null() { enum_value("Microsoft.PowerShell.Commands.DisplayHintType", "DateTime") } else { hint });
    Value::Obj(Rc::new(o))
}

/// Text for a format in the style of the Unix `date` command.
fn ufmt(d: &DateTime, f: &str) -> String {
    let c = culture::current();
    let mut o = String::with_capacity(f.len() * 2);
    let mut it = f.strip_prefix('+').unwrap_or(f).chars();
    let hour = d.hour();
    let h12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    while let Some(ch) = it.next() {
        if ch != '%' {
            o.push(ch);
            continue;
        }
        let Some(x) = it.next() else { break };
        let pattern = match x {
            'A' => "dddd",
            'a' => "ddd",
            'B' => "MMMM",
            'b' | 'h' => "MMM",
            'D' | 'x' => "MM/dd/yy",
            'd' => "dd",
            'F' => "yyyy-MM-dd",
            'H' => "HH",
            'I' => "hh",
            'M' => "mm",
            'm' => "MM",
            'p' => "tt",
            'R' => "HH:mm",
            'r' => "hh:mm:ss tt",
            'S' => "ss",
            'T' | 'X' => "HH:mm:ss",
            'Y' => "yyyy",
            'y' => "yy",
            'Z' => "zz",
            _ => "",
        };
        if !pattern.is_empty() {
            // A single letter alone would name a standard format.
            o.push_str(&datetime::format(d, pattern, &c));
            continue;
        }
        let week = d.iso_week();
        o.push_str(&match x {
            // Joined from parts: a month alone has another form in some languages.
            'c' => ["ddd", "dd", "MMM", "yyyy", "HH:mm:ss"].map(|p| datetime::format(d, p, &c)).join(" "),
            'C' => (d.year() / 100).to_string(),
            'e' => format!("{:>2}", d.day()),
            'G' => format!("{:04}", week.0),
            'g' => format!("{:02}", week.0 % 100),
            'j' => format!("{:03}", d.day_of_year()),
            'k' => format!("{hour:>2}"),
            'l' => format!("{h12:>2}"),
            'n' => "\n".into(),
            't' => "\t".into(),
            's' => ((d.to_utc().ticks - EPOCH).div_euclid(TICKS)).to_string(),
            'U' | 'W' => (d.day_of_year() / 7).to_string(),
            'u' => (if d.day_of_week() == 0 { 7 } else { d.day_of_week() }).to_string(),
            'V' => format!("{:02}", week.1),
            'w' => d.day_of_week().to_string(),
            x => x.to_string(),
        });
    }
    o
}

fn get_date(cx: &mut Cx) -> R<()> {
    let mut d = match (cx.args.get("UnixTimeSeconds"), cx.args.get("Date")) {
        (Some(s), _) => match s.as_i64().and_then(|s| s.checked_mul(TICKS)).and_then(|t| DateTime::new(EPOCH, Kind::Utc).add_ticks(t)) {
            Some(d) => d.to_local(),
            None => return throw("System.ArgumentOutOfRangeException", "The value cannot be shown as a date. (Parameter 'seconds')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null),
        },
        (_, Some(v)) => match v.unwrap_base() {
            Value::Date(d) => d,
            _ => DateTime::now(),
        },
        _ => DateTime::now(),
    };
    let parts = ["Year", "Month", "Day", "Hour", "Minute", "Second", "Millisecond"];
    for p in parts {
        let Some(n) = cx.args.get(p).and_then(|v| v.as_i64()) else { continue };
        let by = |unit: i64, now: i64| d.add_ticks((n - now) * unit);
        let r = match p {
            "Year" => d.add_months((n - d.year()) * 12),
            "Month" => d.add_months(n - d.month() as i64),
            "Day" => by(864_000_000_000, d.day() as i64),
            "Hour" => by(36_000_000_000, d.hour()),
            "Minute" => by(600_000_000, d.minute()),
            "Second" => by(TICKS, d.second()),
            // Fractions below a millisecond go, too.
            _ => d.add_ticks(n * 10_000 - d.ticks % TICKS),
        };
        let Some(r) = r else {
            return throw("System.ArgumentOutOfRangeException", "The added or subtracted value results in an un-representable DateTime. (Parameter 'value')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null);
        };
        d = r;
    }
    if cx.switch("AsUTC") {
        d = d.to_utc();
    }
    if let Some(f) = cx.str("UFormat") {
        return cx.write(Value::string(ufmt(&d, &f)));
    }
    if let Some(f) = cx.str("Format") {
        let (d, f) = match f.to_ascii_lowercase().as_str() {
            "filedate" => (d, "yyyyMMdd"),
            "filedateuniversal" => (d.to_utc(), "yyyyMMddZ"),
            "filedatetime" => (d, "yyyyMMddTHHmmssffff"),
            "filedatetimeuniversal" => (d.to_utc(), "yyyyMMddTHHmmssffffZ"),
            _ => {
                let c = culture::current();
                let t = rsh_core::fmtstr::format_value(&Value::Date(d), &f, &c);
                return match t {
                    Some(Ok(t)) => cx.write(Value::string(t)),
                    _ => throw("System.FormatException", "Input string was not in a correct format.", "FormatException", "NotSpecified", Value::Null),
                };
            }
        };
        return cx.write(Value::string(datetime::format(&d, f, &culture::current())));
    }
    let hint = cx.args.val("DisplayHint");
    cx.write(hinted(d, hint))
}

fn set_date(cx: &mut Cx) -> R<()> {
    let d = match (cx.args.val("Adjust"), cx.args.val("Date").unwrap_base()) {
        (Value::Span(s), _) => match DateTime::now().add_ticks(s) {
            Some(d) => d,
            None => return throw("System.ArgumentOutOfRangeException", "The added or subtracted value results in an un-representable DateTime. (Parameter 'value')", "ArgumentOutOfRangeException", "NotSpecified", Value::Null),
        },
        (_, Value::Date(d)) => d,
        _ => return Ok(()),
    };
    let text = datetime::format(&d, "G", &culture::current());
    if cx.should_process(&text, "Set-Date")? {
        set_clock(&d)?;
    }
    let hint = cx.args.val("DisplayHint");
    cx.write(hinted(d, hint))
}

#[cfg(windows)]
fn set_clock(d: &DateTime) -> R<()> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::SetLocalTime;
    let t = SYSTEMTIME {
        wYear: d.year() as u16,
        wMonth: d.month() as u16,
        wDayOfWeek: d.day_of_week() as u16,
        wDay: d.day() as u16,
        wHour: d.hour() as u16,
        wMinute: d.minute() as u16,
        wSecond: d.second() as u16,
        wMilliseconds: d.millisecond() as u16,
    };
    // Twice, because the first call may still use the old daylight saving rule.
    for _ in 0..2 {
        if unsafe { SetLocalTime(&t) } == 0 {
            let e = std::io::Error::last_os_error();
            return throw("System.ComponentModel.Win32Exception", crate::os_text(&e), "System.ComponentModel.Win32Exception", "NotSpecified", Value::Null);
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn set_clock(_: &DateTime) -> R<()> {
    throw("System.PlatformNotSupportedException", "The clock can only be set on Windows.", "PlatformNotSupported", "NotImplemented", Value::Null)
}

fn new_timespan(cx: &mut Cx) -> R<()> {
    let n = |k: &str| cx.int(k).unwrap_or(0);
    if ["Days", "Hours", "Minutes", "Seconds", "Milliseconds"].iter().any(|k| cx.args.has(k)) {
        let ms = (((n("Days") as i128 * 24 + n("Hours") as i128) * 60 + n("Minutes") as i128) * 60 + n("Seconds") as i128) * 1000 + n("Milliseconds") as i128;
        let Ok(t) = i64::try_from(ms * 10_000) else {
            return throw("System.ArgumentOutOfRangeException", "TimeSpan overflowed because the duration is too long.", "ArgumentOutOfRangeException", "NotSpecified", Value::Null);
        };
        return cx.write(Value::Span(t));
    }
    let now = DateTime::now();
    let at = |k: &str| match cx.args.val(k).unwrap_base() {
        Value::Date(d) => d,
        _ => now,
    };
    let t = at("End").ticks - at("Start").ticks;
    cx.write(Value::Span(t))
}

fn uptime(cx: &mut Cx) -> R<()> {
    // Whole seconds, as the original counts them.
    let t = rsh_core::dotnet::statics::uptime_ms() / 1000 * TICKS;
    let v = if cx.switch("Since") { Value::Date(DateTime::now().add_ticks(-t).unwrap_or_else(DateTime::now)) } else { Value::Span(t) };
    cx.write(v)
}

fn sleep(cx: &mut Cx) -> R<()> {
    let ms = if let Some(v) = cx.args.get("Milliseconds") {
        v.as_i64().unwrap_or(0)
    } else if let Some(Value::Span(t)) = cx.args.get("Duration") {
        if *t / 10_000 > i32::MAX as i64 {
            return throw("System.Management.Automation.PSArgumentException", format!("The '-Duration' parameter value must not exceed '24.20:31:23.6470000', provided value was '{}'.", datetime::format_span(*t, "c")), "MaximumDurationExceeded", "InvalidArgument", Value::Null);
        }
        t.div_euclid(10_000)
    } else {
        match cx.args.val("Seconds") {
            Value::Double(s) => (s * 1000.0) as i64,
            v => v.as_i64().unwrap_or(0) * 1000,
        }
    };
    cx.sh.sleep(ms.max(0) as u64)
}

pub fn register(sh: &mut Shell) {
    add(
        sh,
        &[
            ("get-date", CmdletEntry::Proc(get_date)),
            ("set-date", CmdletEntry::Proc(set_date)),
            ("new-timespan", CmdletEntry::Proc(new_timespan)),
            ("get-uptime", CmdletEntry::Proc(uptime)),
            ("start-sleep", CmdletEntry::Proc(sleep)),
        ],
    );
}
