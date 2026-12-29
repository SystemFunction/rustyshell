//! DateTime and TimeSpan with .NET tick semantics.

use crate::culture::Culture;

pub const TICKS_SEC: i64 = 10_000_000;
pub const TICKS_MIN: i64 = 60 * TICKS_SEC;
pub const TICKS_HOUR: i64 = 60 * TICKS_MIN;
pub const TICKS_DAY: i64 = 24 * TICKS_HOUR;
/// 1970-01-01 in ticks since 0001-01-01.
pub const UNIX_EPOCH: i64 = 621_355_968_000_000_000;
/// 1601-01-01, the FILETIME epoch.
pub const FILETIME_EPOCH: i64 = 504_911_232_000_000_000;
pub const MAX_TICKS: i64 = 3_155_378_975_999_999_999;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Unspecified,
    Utc,
    Local,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DateTime {
    pub ticks: i64,
    pub kind: Kind,
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 306
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 306;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m as u32, (doy - (153 * mp + 2) / 5 + 1) as u32)
}

pub fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}
pub fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 => 28 + is_leap(y) as i64,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl DateTime {
    pub fn new(ticks: i64, kind: Kind) -> Self {
        DateTime { ticks, kind }
    }
    pub fn ymd(y: i64, m: i64, d: i64) -> Option<Self> {
        Self::ymd_hms(y, m, d, 0, 0, 0)
    }
    pub fn ymd_hms(y: i64, m: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<Self> {
        if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) || !(0..24).contains(&h) || !(0..60).contains(&mi) || !(0..60).contains(&s) {
            return None;
        }
        Some(DateTime { ticks: days_from_civil(y, m, d) * TICKS_DAY + h * TICKS_HOUR + mi * TICKS_MIN + s * TICKS_SEC, kind: Kind::Unspecified })
    }
    pub fn utc_now() -> Self {
        Self::from_system(std::time::SystemTime::now()).to_utc()
    }
    pub fn local(ticks: i64) -> Self {
        DateTime { ticks, kind: Kind::Local }
    }
    pub fn now() -> Self {
        Self::utc_now().to_local()
    }
    /// Local time of a system timestamp.
    pub fn from_system(t: std::time::SystemTime) -> Self {
        let n = match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_nanos() / 100) as i64,
            Err(e) => -((e.duration().as_nanos() / 100) as i64),
        };
        DateTime { ticks: UNIX_EPOCH + n, kind: Kind::Utc }.to_local()
    }
    pub fn to_system(self) -> std::time::SystemTime {
        let n = self.to_utc().ticks - UNIX_EPOCH;
        let d = std::time::Duration::from_nanos(n.unsigned_abs() * 100);
        if n >= 0 {
            std::time::UNIX_EPOCH + d
        } else {
            std::time::UNIX_EPOCH - d
        }
    }
    pub fn from_filetime(ft: i64) -> Self {
        DateTime { ticks: FILETIME_EPOCH + ft, kind: Kind::Utc }
    }
    pub fn date(&self) -> (i64, u32, u32) {
        civil_from_days(self.ticks.div_euclid(TICKS_DAY))
    }
    pub fn year(&self) -> i64 {
        self.date().0
    }
    pub fn month(&self) -> u32 {
        self.date().1
    }
    pub fn day(&self) -> u32 {
        self.date().2
    }
    pub fn time_of_day(&self) -> i64 {
        self.ticks.rem_euclid(TICKS_DAY)
    }
    pub fn hour(&self) -> i64 {
        self.time_of_day() / TICKS_HOUR
    }
    pub fn minute(&self) -> i64 {
        self.time_of_day() / TICKS_MIN % 60
    }
    pub fn second(&self) -> i64 {
        self.time_of_day() / TICKS_SEC % 60
    }
    pub fn millisecond(&self) -> i64 {
        self.ticks.rem_euclid(TICKS_SEC) / 10_000
    }
    /// 0 = Sunday
    pub fn day_of_week(&self) -> i64 {
        (self.ticks.div_euclid(TICKS_DAY) + 1).rem_euclid(7)
    }
    pub fn day_of_year(&self) -> i64 {
        self.ticks.div_euclid(TICKS_DAY) - days_from_civil(self.year(), 1, 1) + 1
    }
    pub fn add_ticks(&self, t: i64) -> Option<Self> {
        let n = self.ticks.checked_add(t)?;
        (0..=MAX_TICKS).contains(&n).then_some(DateTime { ticks: n, kind: self.kind })
    }
    pub fn add_months(&self, n: i64) -> Option<Self> {
        let (y, m, d) = self.date();
        let t = y * 12 + m as i64 - 1 + n;
        let (y, m) = (t.div_euclid(12), t.rem_euclid(12) + 1);
        let base = Self::ymd(y, m, (d as i64).min(days_in_month(y, m)))?;
        Some(DateTime { ticks: base.ticks + self.time_of_day(), kind: self.kind })
    }
    /// Offset of local time from UTC at this instant, in ticks.
    pub fn local_offset(&self) -> i64 {
        match self.kind {
            Kind::Utc => 0,
            _ => local_offset_at(self.ticks, false),
        }
    }
    pub fn to_local(self) -> Self {
        if self.kind == Kind::Local {
            return self;
        }
        DateTime { ticks: self.ticks + local_offset_at(self.ticks, true), kind: Kind::Local }
    }
    pub fn to_utc(self) -> Self {
        if self.kind == Kind::Utc {
            return self;
        }
        DateTime { ticks: self.ticks - local_offset_at(self.ticks, false), kind: Kind::Utc }
    }
    /// ISO 8601 week number.
    pub fn iso_week(&self) -> (i64, i64) {
        let dow = (self.day_of_week() + 6) % 7;
        let thursday = DateTime { ticks: self.ticks + (3 - dow) * TICKS_DAY, kind: self.kind };
        (thursday.year(), (thursday.day_of_year() - 1) / 7 + 1)
    }
}

#[cfg(windows)]
fn local_offset_at(ticks: i64, from_utc: bool) -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::{SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime};
    let d = DateTime { ticks, kind: Kind::Unspecified };
    let (y, m, day) = d.date();
    if y < 1601 {
        return 0;
    }
    let st = SYSTEMTIME {
        wYear: y as u16,
        wMonth: m as u16,
        wDayOfWeek: 0,
        wDay: day as u16,
        wHour: d.hour() as u16,
        wMinute: d.minute() as u16,
        wSecond: d.second() as u16,
        wMilliseconds: 0,
    };
    let mut o: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        if from_utc {
            SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut o)
        } else {
            TzSpecificLocalTimeToSystemTime(std::ptr::null(), &st, &mut o)
        }
    };
    if ok == 0 {
        return 0;
    }
    let conv = DateTime::ymd_hms(o.wYear as i64, o.wMonth as i64, o.wDay as i64, o.wHour as i64, o.wMinute as i64, o.wSecond as i64);
    let base = ticks - ticks.rem_euclid(TICKS_SEC);
    conv.map_or(0, |c| if from_utc { c.ticks - base } else { base - c.ticks })
}

#[cfg(not(windows))]
fn local_offset_at(_ticks: i64, _from_utc: bool) -> i64 {
    0
}

fn fmt_offset(off: i64, n: usize) -> String {
    let s = if off < 0 { '-' } else { '+' };
    let a = off.abs();
    let (h, m) = (a / TICKS_HOUR, a / TICKS_MIN % 60);
    match n {
        1 => format!("{s}{h}"),
        2 => format!("{s}{h:02}"),
        _ => format!("{s}{h:02}:{m:02}"),
    }
}

/// Formats with a standard (single letter) or custom .NET format string.
pub fn format(d: &DateTime, f: &str, c: &Culture) -> String {
    let utc_iso = |d: &DateTime| format_custom(d, "yyyy'-'MM'-'dd'T'HH':'mm':'ss'.'fffffffK", c);
    let mut chars = f.chars();
    if let (Some(one), None) = (chars.next(), chars.next()) {
        let p = match one {
            'd' => c.short_date.clone(),
            'D' => c.long_date.clone(),
            't' => c.short_time.clone(),
            'T' => c.long_time.clone(),
            'f' => format!("{} {}", c.long_date, c.short_time),
            'F' => format!("{} {}", c.long_date, c.long_time),
            'g' => format!("{} {}", c.short_date, c.short_time),
            'G' => format!("{} {}", c.short_date, c.long_time),
            'm' | 'M' => c.month_day.clone(),
            'y' | 'Y' => c.year_month.clone(),
            'o' | 'O' => return utc_iso(d),
            's' => "yyyy'-'MM'-'dd'T'HH':'mm':'ss".into(),
            'u' => "yyyy'-'MM'-'dd HH':'mm':'ss'Z'".into(),
            'U' => return format(&d.to_utc(), "F", c),
            'r' | 'R' => return format_custom(d, "ddd, dd MMM yyyy HH':'mm':'ss 'GMT'", &crate::culture::invariant()),
            x => x.to_string(),
        };
        return format_custom(d, &p, c);
    }
    format_custom(d, f, c)
}

/// Whether the day number stands nearest to the month at `i`, before or after
/// it; such dates use another form of the month name in many languages.
fn day_near(f: &[char], i: usize, len: usize) -> bool {
    let run = |mut it: Box<dyn Iterator<Item = &char> + '_>| {
        let found = it.by_ref().any(|c| *c == 'd');
        found && it.take_while(|c| **c == 'd').count() < 2
    };
    run(Box::new(f[..i].iter().rev())) || run(Box::new(f[i + len..].iter()))
}

fn format_custom(d: &DateTime, f: &str, c: &Culture) -> String {
    let ch: Vec<char> = f.chars().collect();
    let (y, m, day) = d.date();
    let (h, mi, s) = (d.hour(), d.minute(), d.second());
    let mut out = String::with_capacity(f.len() + 8);
    let mut i = 0;
    while i < ch.len() {
        let k = ch[i];
        let mut n = 1;
        while i + n < ch.len() && ch[i + n] == k {
            n += 1;
        }
        let two = |v: i64| if n >= 2 { format!("{v:02}") } else { v.to_string() };
        match k {
            'y' => out.push_str(&match n {
                1 => (y % 100).to_string(),
                2 => format!("{:02}", y % 100),
                _ => format!("{:0n$}", y),
            }),
            'M' => out.push_str(&match n {
                1 | 2 => two(m as i64),
                3 if day_near(&ch, i, n) => c.names().months_abbr_gen[m as usize - 1].clone(),
                3 => c.names().months_abbr[m as usize - 1].clone(),
                _ if day_near(&ch, i, n) => c.names().months_gen[m as usize - 1].clone(),
                _ => c.names().months[m as usize - 1].clone(),
            }),
            'd' => out.push_str(&match n {
                1 | 2 => two(day as i64),
                3 => c.names().days_abbr[d.day_of_week() as usize].clone(),
                _ => c.names().days[d.day_of_week() as usize].clone(),
            }),
            'H' => out.push_str(&two(h)),
            'h' => out.push_str(&two(if h % 12 == 0 { 12 } else { h % 12 })),
            'm' => out.push_str(&two(mi)),
            's' => out.push_str(&two(s)),
            'f' | 'F' => {
                let frac = format!("{:07}", d.ticks.rem_euclid(TICKS_SEC));
                let part = &frac[..n.min(7)];
                if k == 'f' {
                    out.push_str(part);
                } else {
                    let t = part.trim_end_matches('0');
                    if t.is_empty() && out.ends_with('.') {
                        out.pop();
                    }
                    out.push_str(t);
                }
            }
            't' => {
                let a = if h < 12 { &c.am } else { &c.pm };
                if n == 1 {
                    out.extend(a.chars().next());
                } else {
                    out.push_str(a);
                }
            }
            'z' => out.push_str(&fmt_offset(if d.kind == Kind::Utc { 0 } else { d.local_offset() }, n)),
            'K' => {
                n = 1;
                match d.kind {
                    Kind::Utc => out.push('Z'),
                    Kind::Local => out.push_str(&fmt_offset(d.local_offset(), 3)),
                    Kind::Unspecified => {}
                }
            }
            'g' => out.push_str("A.D."),
            '/' => {
                n = 1;
                out.push_str(&c.date_sep)
            }
            ':' => {
                n = 1;
                out.push_str(&c.time_sep)
            }
            '\'' | '"' => {
                let mut j = i + 1;
                while j < ch.len() && ch[j] != k {
                    out.push(ch[j]);
                    j += 1;
                }
                i = j + 1;
                continue;
            }
            '\\' => {
                if let Some(x) = ch.get(i + 1) {
                    out.push(*x);
                }
                i += 2;
                continue;
            }
            '%' => {
                n = 1;
            }
            x => {
                n = 1;
                out.push(x)
            }
        }
        i += n;
    }
    out
}

pub fn format_span(t: i64, f: &str) -> String {
    let a = t.unsigned_abs();
    let (d, h, m, s, fr) = (
        a / TICKS_DAY as u64,
        a / TICKS_HOUR as u64 % 24,
        a / TICKS_MIN as u64 % 60,
        a / TICKS_SEC as u64 % 60,
        a % TICKS_SEC as u64,
    );
    let sign = if t < 0 { "-" } else { "" };
    match f {
        "" | "c" | "t" | "T" => {
            let mut o = String::from(sign);
            if d > 0 {
                o.push_str(&format!("{d}."));
            }
            o.push_str(&format!("{h:02}:{m:02}:{s:02}"));
            if fr > 0 {
                o.push_str(&format!(".{fr:07}"));
            }
            o
        }
        "g" | "G" => {
            let dec = &crate::culture::current().decimal;
            if f == "G" {
                format!("{sign}{d}:{h:02}:{m:02}:{s:02}{dec}{fr:07}")
            } else {
                let mut o = String::from(sign);
                if d > 0 {
                    o.push_str(&format!("{d}:"));
                }
                o.push_str(&format!("{h}:{m:02}:{s:02}"));
                if fr > 0 {
                    o.push_str(dec);
                    o.push_str(format!("{fr:07}").trim_end_matches('0'));
                }
                o
            }
        }
        _ => {
            let ch: Vec<char> = f.chars().collect();
            let mut o = String::new();
            let mut i = 0;
            while i < ch.len() {
                let k = ch[i];
                let mut n = 1;
                while i + n < ch.len() && ch[i + n] == k {
                    n += 1;
                }
                match k {
                    'd' => o.push_str(&format!("{d:0n$}")),
                    'h' => o.push_str(&format!("{h:0n$}")),
                    'm' => o.push_str(&format!("{m:0n$}")),
                    's' => o.push_str(&format!("{s:0n$}")),
                    'f' => o.push_str(&format!("{fr:07}")[..n.min(7)]),
                    'F' => o.push_str(format!("{fr:07}")[..n.min(7)].trim_end_matches('0')),
                    '\\' => {
                        o.extend(ch.get(i + 1));
                        i += 2;
                        continue;
                    }
                    '\'' | '"' => {
                        let mut j = i + 1;
                        while j < ch.len() && ch[j] != k {
                            o.push(ch[j]);
                            j += 1;
                        }
                        i = j + 1;
                        continue;
                    }
                    '%' => n = 1,
                    x => {
                        n = 1;
                        o.push(x)
                    }
                }
                i += n;
            }
            o
        }
    }
}

pub fn parse_span(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let parts: Vec<&str> = s.split(':').collect();
    let int = |x: &str| x.parse::<i64>().ok().filter(|v| *v >= 0);
    let frac = |x: &str| -> Option<i64> {
        let (a, b) = x.split_once('.').unwrap_or((x, ""));
        if b.len() > 7 {
            return None;
        }
        Some(int(a)? * TICKS_SEC + if b.is_empty() { 0 } else { int(&format!("{b:0<7}"))? })
    };
    let day_hour = |x: &str| -> Option<i64> {
        match x.split_once('.') {
            Some((d, h)) => Some(int(d)? * TICKS_DAY + int(h).filter(|h| *h < 24)? * TICKS_HOUR),
            None => Some(int(x).filter(|h| *h < 24)? * TICKS_HOUR),
        }
    };
    let min = |x: &str| int(x).filter(|m| *m < 60).map(|m| m * TICKS_MIN);
    let t = match parts.as_slice() {
        [d] => int(d)?.checked_mul(TICKS_DAY)?,
        [h, m] => day_hour(h)? + min(m)?,
        [h, m, s] => day_hour(h)? + min(m)? + frac(s).filter(|t| *t < TICKS_MIN)?,
        [d, h, m, s] => int(d)? * TICKS_DAY + int(h)? * TICKS_HOUR + min(m)? + frac(s)?,
        _ => return None,
    };
    Some(if neg { -t } else { t })
}

/// Lenient date parsing. Numeric dates follow the order of `c.short_date`.
pub fn parse(s: &str, c: &Culture) -> Option<DateTime> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut nums: Vec<(i64, usize)> = Vec::new();
    let mut seps: Vec<char> = Vec::new();
    let mut month_name: Option<i64> = None;
    let mut month_pos = 0;
    let mut time: Option<i64> = None;
    let mut pm: Option<bool> = None;
    let mut offset: Option<i64> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            let st = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let v: i64 = s[st..i].parse().ok()?;
            if bytes.get(i) == Some(&b':') && time.is_none() {
                let mut t = v * TICKS_HOUR;
                if v > 24 {
                    return None;
                }
                let mut unit = TICKS_MIN;
                while bytes.get(i) == Some(&b':') {
                    i += 1;
                    let st = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let n: i64 = s[st..i].parse().ok()?;
                    if n > 59 || unit == 0 {
                        return None;
                    }
                    t += n * unit;
                    unit = if unit == TICKS_MIN { TICKS_SEC } else { 0 };
                }
                if matches!(bytes.get(i), Some(b'.' | b',')) && unit == 0 {
                    i += 1;
                    let st = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let f: String = s[st..i].chars().take(7).collect();
                    t += format!("{f:0<7}").parse::<i64>().ok()?;
                }
                time = Some(t);
            } else {
                nums.push((v, i - st));
            }
        } else if time.is_some() && matches!(b, b'+' | b'-') {
            let sign = if b == b'-' { -1 } else { 1 };
            let rest: String = s[i + 1..].chars().filter(|c| c.is_ascii_digit()).collect();
            if rest.len() < 2 {
                return None;
            }
            let h: i64 = rest[..2].parse().ok()?;
            let m: i64 = rest.get(2..4).map_or(Some(0), |x| x.parse().ok())?;
            offset = Some(sign * (h * TICKS_HOUR + m * TICKS_MIN));
            break;
        } else if b.is_ascii_alphabetic() || b >= 0x80 {
            let st = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] >= 0x80) {
                i += 1;
            }
            let w = s[st..i].to_lowercase();
            if w == "t" && !nums.is_empty() {
                continue;
            }
            if w == "z" || w == "gmt" || w == "utc" {
                offset = Some(0);
                continue;
            }
            if w == "am" || w == "pm" || w == "a" || w == "p" {
                pm = Some(w.starts_with('p'));
                continue;
            }
            let inv = crate::culture::invariant();
            let find = |full: &[String], abbr: &[String]| {
                full.iter().zip(abbr).position(|(f, a)| f.to_lowercase() == w || a.to_lowercase().trim_end_matches('.') == w)
            };
            if let Some(m) = find(&inv.names().months, &inv.names().months_abbr).or_else(|| find(&c.names().months, &c.names().months_abbr)) {
                month_name = Some(m as i64 + 1);
                month_pos = nums.len();
            } else if find(&inv.names().days, &inv.names().days_abbr).or_else(|| find(&c.names().days, &c.names().days_abbr)).is_none() {
                return None;
            }
        } else {
            if matches!(b, b'/' | b'-' | b'.') {
                seps.push(b as char);
            } else if !matches!(b, b' ' | b',') {
                return None;
            }
            i += 1;
        }
    }
    if let (Some(p), None, [(h, _)]) = (pm, time, nums.as_slice()) {
        if month_name.is_none() {
            time = Some(h * TICKS_HOUR);
            let _ = p;
            nums.clear();
        }
    }
    if let (Some(p), Some(t)) = (pm, time) {
        let h = t / TICKS_HOUR;
        if h == 0 || h > 12 {
            return None;
        }
        time = Some(t + if p && h < 12 { 12 * TICKS_HOUR } else if !p && h == 12 { -12 * TICKS_HOUR } else { 0 });
    }
    let year = |(v, len): (i64, usize)| if len <= 2 { v + if v < 50 { 2000 } else { 1900 } } else { v };
    let today = DateTime::now();
    let date = match (month_name, nums.as_slice()) {
        (Some(m), [a, b]) => {
            if a.1 > 2 || (month_pos == 1 && a.0 > 31) {
                DateTime::ymd(year(*a), m, b.0)?
            } else {
                DateTime::ymd(year(*b), m, a.0)?
            }
        }
        (Some(m), [a]) => {
            if a.1 > 2 {
                DateTime::ymd(a.0, m, 1)?
            } else {
                DateTime::ymd(today.year(), m, a.0)?
            }
        }
        (None, [a, b, d]) => {
            if a.1 > 2 {
                DateTime::ymd(a.0, b.0, d.0)?
            } else {
                let f = &c.short_date;
                let (pd, pm, py) = (f.find('d'), f.find('M'), f.find('y'));
                if py < pd && py < pm {
                    DateTime::ymd(year(*a), b.0, d.0)?
                } else if pd < pm {
                    DateTime::ymd(year(*d), b.0, a.0)?
                } else {
                    DateTime::ymd(year(*d), a.0, b.0)?
                }
            }
        }
        (None, [a, b]) if !seps.is_empty() => {
            if a.1 > 2 {
                DateTime::ymd(a.0, b.0, 1)?
            } else if b.1 > 2 {
                DateTime::ymd(b.0, a.0, 1)?
            } else if c.short_date.find('d') < c.short_date.find('M') {
                DateTime::ymd(today.year(), b.0, a.0)?
            } else {
                DateTime::ymd(today.year(), a.0, b.0)?
            }
        }
        (None, []) if time.is_some() => DateTime { ticks: today.ticks - today.time_of_day(), kind: Kind::Unspecified },
        _ => return None,
    };
    let r = DateTime { ticks: date.ticks + time.unwrap_or(0), kind: Kind::Unspecified };
    Some(match offset {
        Some(o) => DateTime { ticks: r.ticks - o, kind: Kind::Utc }.to_local(),
        None => r,
    })
}

/// Strict parsing against a custom or standard format string.
pub fn parse_exact(s: &str, f: &str, c: &Culture) -> Option<DateTime> {
    let f = match f {
        "d" => c.short_date.clone(),
        "D" => c.long_date.clone(),
        "t" => c.short_time.clone(),
        "T" => c.long_time.clone(),
        "g" => format!("{} {}", c.short_date, c.short_time),
        "G" => format!("{} {}", c.short_date, c.long_time),
        "s" => "yyyy-MM-ddTHH:mm:ss".into(),
        "u" => "yyyy-MM-dd HH:mm:ssZ".into(),
        "o" | "O" => "yyyy-MM-ddTHH:mm:ss.fffffffK".into(),
        "r" | "R" => "ddd, dd MMM yyyy HH:mm:ss GMT".into(),
        f => f.to_string(),
    };
    let fc: Vec<char> = f.chars().collect();
    let sc: Vec<char> = s.chars().collect();
    let (mut y, mut m, mut d, mut h, mut mi, mut se, mut fr) = (None, 1i64, 1i64, 0i64, 0i64, 0i64, 0i64);
    let mut pm = None;
    let mut off = None;
    let (mut i, mut p) = (0, 0);
    let digits = |p: &mut usize, min: usize, max: usize| -> Option<i64> {
        let st = *p;
        while *p < sc.len() && *p - st < max && sc[*p].is_ascii_digit() {
            *p += 1;
        }
        if *p - st < min {
            return None;
        }
        sc[st..*p].iter().collect::<String>().parse().ok()
    };
    let name = |p: &mut usize, names: &[String]| -> Option<i64> {
        let rest: String = sc[*p..].iter().collect::<String>().to_lowercase();
        let (idx, n) = names.iter().enumerate().filter(|(_, n)| !n.is_empty() && rest.starts_with(&n.to_lowercase())).max_by_key(|(_, n)| n.len())?;
        *p += n.chars().count();
        Some(idx as i64)
    };
    while i < fc.len() {
        let k = fc[i];
        let mut n = 1;
        while i + n < fc.len() && fc[i + n] == k {
            n += 1;
        }
        let two = |n: usize| if n >= 2 { (2, 2) } else { (1, 2) };
        match k {
            'y' => {
                let v = if n <= 2 { digits(&mut p, 1, 2)? } else { digits(&mut p, n.min(4), 4)? };
                y = Some(if n <= 2 { v + if v < 50 { 2000 } else { 1900 } } else { v });
            }
            'M' if n >= 4 => m = name(&mut p, &c.names().months)? + 1,
            'M' if n == 3 => m = name(&mut p, &c.names().months_abbr_gen).or_else(|| name(&mut p, &c.names().months_abbr))? + 1,
            'M' => m = digits(&mut p, two(n).0, 2)?,
            'd' if n >= 4 => {
                name(&mut p, &c.names().days)?;
            }
            'd' if n == 3 => {
                name(&mut p, &c.names().days_abbr)?;
            }
            'd' => d = digits(&mut p, two(n).0, 2)?,
            'H' | 'h' => h = digits(&mut p, two(n).0, 2)?,
            'm' => mi = digits(&mut p, two(n).0, 2)?,
            's' => se = digits(&mut p, two(n).0, 2)?,
            'f' | 'F' => {
                let st = p;
                let v = digits(&mut p, if k == 'f' { n } else { 0 }, n).unwrap_or(0);
                fr = v * 10i64.pow(7 - (p - st).min(7) as u32);
            }
            't' => {
                let up: String = sc[p..].iter().take(2).collect::<String>().to_uppercase();
                pm = Some(up.starts_with('P'));
                p += n.min(2);
            }
            'z' | 'K' => {
                if k == 'K' {
                    n = 1;
                }
                if sc.get(p) == Some(&'Z') {
                    p += 1;
                    off = Some(0);
                } else if let Some(sg @ ('+' | '-')) = sc.get(p) {
                    p += 1;
                    let hh = digits(&mut p, 1, 2)?;
                    if sc.get(p) == Some(&':') {
                        p += 1;
                    }
                    let mm = digits(&mut p, 2, 2).unwrap_or(0);
                    off = Some((hh * TICKS_HOUR + mm * TICKS_MIN) * if *sg == '-' { -1 } else { 1 });
                } else if k == 'z' {
                    return None;
                }
            }
            '\'' | '"' => {
                let mut j = i + 1;
                while j < fc.len() && fc[j] != k {
                    if sc.get(p) != Some(&fc[j]) {
                        return None;
                    }
                    p += 1;
                    j += 1;
                }
                i = j + 1;
                continue;
            }
            '%' => n = 1,
            _ => {
                let lit = if k == '\\' {
                    i += 1;
                    *fc.get(i)?
                } else {
                    k
                };
                n = 1;
                if sc.get(p) != Some(&lit) {
                    return None;
                }
                p += 1;
            }
        }
        i += n;
    }
    if p != sc.len() {
        return None;
    }
    match pm {
        Some(true) if h < 12 => h += 12,
        Some(false) if h == 12 => h = 0,
        _ => {}
    }
    let r = DateTime::ymd_hms(y.unwrap_or_else(|| DateTime::now().year()), m, d, h, mi, se)?;
    let r = DateTime { ticks: r.ticks + fr, kind: Kind::Unspecified };
    Some(match off {
        Some(o) => DateTime { ticks: r.ticks - o, kind: Kind::Utc }.to_local(),
        None => r,
    })
}
