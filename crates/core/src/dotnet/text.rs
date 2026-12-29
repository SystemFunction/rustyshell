//! Text, version, network and other small value-like types.

use super::*;
use crate::culture::Culture;
use crate::datetime::{self, DateTime, Kind};
use crate::encoding::Enc;
use crate::members::net_err;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;

pub struct EncodingObj(pub Enc);
impl NativeObj for EncodingObj {
    fn type_name(&self) -> Rc<str> {
        match self.0 {
            Enc::Utf8 | Enc::Utf8Bom => "System.Text.UTF8Encoding",
            Enc::Utf16Le | Enc::Utf16Be => "System.Text.UnicodeEncoding",
            Enc::Utf32Le | Enc::Utf32Be => "System.Text.UTF32Encoding",
            Enc::Ascii => "System.Text.ASCIIEncoding",
            Enc::Latin1 => "System.Text.Latin1Encoding",
            Enc::Cp(_) => "System.Text.SBCSCodePageEncoding",
        }
        .into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Text.Encoding".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Preamble", "BodyName", "EncodingName", "HeaderName", "WebName", "WindowsCodePage", "IsBrowserDisplay", "IsSingleByte", "CodePage"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetByteCount", "GetBytes", "GetChars", "GetPreamble", "GetString"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let (web, name, cp) = self.0.name();
        Some(match n.to_ascii_lowercase().as_str() {
            "bodyname" | "headername" | "webname" => Value::string(web),
            "encodingname" => Value::string(name),
            "codepage" => Value::Int(cp as i32),
            "windowscodepage" => Value::Int(if cp > 1258 { 1200 } else { cp } as i32),
            "issinglebyte" => Value::Bool(matches!(self.0, Enc::Ascii | Enc::Latin1 | Enc::Cp(_))),
            "isbrowserdisplay" => Value::Bool(true),
            "preamble" => Value::bytes(self.0.bom()),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        Some(match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("getbytes", 1) => {
                let t = if let Value::Array(_) = &a[0] { a[0].to_vec().iter().map(|c| c.to_string_lossy()).collect::<String>().into() } else { s(a, 0) };
                Ok(Value::bytes(&self.0.encode(&t)))
            }
            ("getstring", 1 | 3) => bytes(sh, &a[0]).and_then(|b| {
                let (st, n) = if a.len() == 3 { (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize) } else { (0, b.len()) };
                match b.get(st..st + n) {
                    Some(b) => Ok(Value::string(self.0.decode(b))),
                    None => net_err("System.ArgumentOutOfRangeException", "Index and count must refer to a location within the buffer. (Parameter 'bytes')"),
                }
            }),
            ("getchars", 1) => bytes(sh, &a[0]).map(|b| Value::typed_array(Ty::Char, self.0.decode(&b).chars().map(Value::Char).collect())),
            ("getbytecount", 1) => Ok(Value::Int(self.0.encode(&s(a, 0)).len() as i32)),
            ("getpreamble", 0) => Ok(Value::bytes(self.0.bom())),
            _ => return None,
        })
    }
    as_any!();
}

pub struct CultureObj(pub Rc<Culture>);
impl NativeObj for CultureObj {
    fn type_name(&self) -> Rc<str> {
        "System.Globalization.CultureInfo".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["LCID", "Name", "DisplayName", "IetfLanguageTag", "EnglishName", "NativeName", "TwoLetterISOLanguageName", "NumberFormat", "DateTimeFormat", "TextInfo", "IsReadOnly"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let c = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "lcid" | "keyboardlayoutid" => Value::Int(c.lcid as i32),
            "name" | "ietflanguagetag" => Value::str(&c.name),
            "displayname" => Value::str(&c.local_display),
            "nativename" => Value::str(&c.native_display),
            "englishname" => Value::str(&c.display),
            "threeletterisolanguagename" => Value::str(&c.iso3),
            "useuseroverride" => Value::Bool(true),
            "twoletterisolanguagename" => Value::str(if c.name.is_empty() { "iv" } else { c.name.split('-').next().unwrap() }),
            "isneutralculture" => Value::Bool(!c.name.contains('-')),
            "isreadonly" => Value::Bool(true),
            "parent" => crate::culture::get(c.name.split('-').next().unwrap()).map_or(Value::Null, |p| Value::native(CultureObj(p))),
            "numberformat" => obj(
                "System.Globalization.NumberFormatInfo",
                {
                    let int = |n: u32| Value::Int(n as i32);
                    let sizes = Value::typed_array(crate::types::Ty::Int, c.group_sizes.iter().map(|n| int(*n)).collect());
                    let at = |list: &[&str], p: &str| Value::Int(list.iter().position(|x| *x == p).unwrap_or(0) as i32);
                    [
                        ("CurrencyDecimalDigits", int(c.currency_digits)),
                        ("CurrencyDecimalSeparator", Value::str(&c.decimal)),
                        ("IsReadOnly", Value::Bool(true)),
                        ("CurrencyGroupSizes", sizes.clone()),
                        ("NumberGroupSizes", sizes.clone()),
                        ("PercentGroupSizes", sizes),
                        ("CurrencyGroupSeparator", Value::str(&c.group)),
                        ("CurrencySymbol", Value::str(&c.currency)),
                        ("NaNSymbol", Value::str("NaN")),
                        ("CurrencyNegativePattern", at(&["(Cn)", "-Cn", "C-n", "Cn-", "(nC)", "-nC", "n-C", "nC-", "-n C", "-C n", "n C-", "C n-", "C -n", "n- C", "(C n)", "(n C)"], &c.currency_neg)),
                        ("NumberNegativePattern", Value::Int(1)),
                        ("PercentPositivePattern", at(&["n %", "n%", "%n", "% n"], &c.percent_pos)),
                        ("PercentNegativePattern", at(&["-n %", "-n%", "-%n", "%-n", "%n-", "n-%", "n%-", "-% n", "n %-", "% n-", "% -n", "n- %"], &c.percent_neg)),
                        ("NegativeInfinitySymbol", Value::str("-∞")),
                        ("NegativeSign", Value::str("-")),
                        ("NumberDecimalDigits", int(c.digits)),
                        ("NumberDecimalSeparator", Value::str(&c.decimal)),
                        ("NumberGroupSeparator", Value::str(&c.group)),
                        ("CurrencyPositivePattern", at(&["Cn", "nC", "C n", "n C"], &c.currency_pos)),
                        ("PositiveInfinitySymbol", Value::str("∞")),
                        ("PositiveSign", Value::str("+")),
                        ("PercentDecimalDigits", int(c.percent_digits)),
                        ("PercentDecimalSeparator", Value::str(&c.decimal)),
                        ("PercentGroupSeparator", Value::str(&c.group)),
                        ("PercentSymbol", Value::str("%")),
                        ("PerMilleSymbol", Value::str("‰")),
                    ]
                },
            ),
            "datetimeformat" => obj(
                "System.Globalization.DateTimeFormatInfo",
                [
                    ("ShortDatePattern", Value::str(&c.short_date)),
                    ("LongDatePattern", Value::str(&c.long_date)),
                    ("ShortTimePattern", Value::str(&c.short_time)),
                    ("LongTimePattern", Value::str(&c.long_time)),
                    ("DateSeparator", Value::str(&c.date_sep)),
                    ("TimeSeparator", Value::str(&c.time_sep)),
                    ("AMDesignator", Value::str(&c.am)),
                    ("PMDesignator", Value::str(&c.pm)),
                    ("FirstDayOfWeek", crate::types::enum_int("System.DayOfWeek", c.first_day as i64)),
                    ("CalendarWeekRule", crate::types::enum_int("System.Globalization.CalendarWeekRule", c.week_rule as i64)),
                    ("ShortestDayNames", Value::strings(c.names().days_narrow.iter())),
                    ("DayNames", Value::strings(c.names().days.iter())),
                    ("AbbreviatedDayNames", Value::strings(c.names().days_abbr.iter())),
                    ("MonthNames", Value::strings(c.names().months.iter().map(|s| s.as_str()).chain([""]))),
                    ("AbbreviatedMonthGenitiveNames", Value::strings(c.names().months_abbr_gen.iter().map(|s| s.as_str()).chain([""]))),
                    ("MonthGenitiveNames", Value::strings(c.names().months_gen.iter().map(|s| s.as_str()).chain([""]))),
                    ("AbbreviatedMonthNames", Value::strings(c.names().months_abbr.iter().map(|s| s.as_str()).chain([""]))),
                ],
            ),
            "textinfo" => Value::native(TextInfo(c.clone())),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.0.name.clone()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<CultureObj>().is_some_and(|o| o.0.name == self.0.name)
    }
    as_any!();
}

struct TextInfo(Rc<Culture>);
impl NativeObj for TextInfo {
    fn type_name(&self) -> Rc<str> {
        "System.Globalization.TextInfo".into()
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "culturename" => Some(Value::str(&self.0.name)),
            "listseparator" => Some(Value::str(&self.0.list_sep)),
            _ => None,
        }
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let t = s(a, 0);
        Some(Ok(Value::string(match n.to_ascii_lowercase().as_str() {
            "toupper" => t.to_uppercase(),
            "tolower" => t.to_lowercase(),
            "totitlecase" => {
                // Words entirely in capitals are left alone.
                let mut o = String::new();
                for w in t.split_inclusive(|c: char| !c.is_alphanumeric() && c != '\'') {
                    let core = w.trim_end_matches(|c: char| !c.is_alphanumeric());
                    if core.chars().count() > 1 && core.chars().all(|c| !c.is_lowercase()) {
                        o.push_str(w);
                    } else {
                        let mut c = w.chars();
                        if let Some(f) = c.next() {
                            o.extend(f.to_uppercase());
                            o.push_str(&c.as_str().to_lowercase());
                        }
                    }
                }
                o
            }
            _ => return None,
        })))
    }
    as_any!();
}

/// `System.Version`; missing parts are -1.
#[derive(Clone, Copy)]
pub struct VersionObj(pub [i32; 4]);
impl VersionObj {
    pub fn parse(s: &str) -> Option<Self> {
        let p: Vec<&str> = s.trim().split('.').collect();
        if !(2..=4).contains(&p.len()) {
            return None;
        }
        let mut v = [-1; 4];
        for (i, x) in p.iter().enumerate() {
            v[i] = x.trim().parse::<i32>().ok().filter(|n| *n >= 0)?;
        }
        Some(VersionObj(v))
    }
}
impl NativeObj for VersionObj {
    fn type_name(&self) -> Rc<str> {
        "System.Version".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Major", "Minor", "Build", "Revision", "MajorRevision", "MinorRevision"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let r = self.0[3];
        Some(match n.to_ascii_lowercase().as_str() {
            "major" => Value::Int(self.0[0]),
            "minor" => Value::Int(self.0[1]),
            "build" => Value::Int(self.0[2]),
            "revision" => Value::Int(r),
            "majorrevision" => Value::Short((r >> 16) as i16),
            "minorrevision" => Value::Short(r as i16),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("ToString") && a.len() == 1 {
            return Some(int(sh, a, 0).map(|c| Value::string(self.0.iter().take(c.clamp(0, 4) as usize).map(|n| n.to_string()).collect::<Vec<_>>().join("."))));
        }
        None
    }
    fn to_str(&self) -> String {
        self.0.iter().take_while(|n| **n >= 0).map(|n| n.to_string()).collect::<Vec<_>>().join(".")
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        self.compare(o) == Some(Ordering::Equal)
    }
    fn hash_code(&self) -> Option<u64> {
        Some(self.0.iter().fold(17u64, |h, n| h.wrapping_mul(31).wrapping_add(*n as u64)))
    }
    fn compare(&self, o: &dyn NativeObj) -> Option<Ordering> {
        o.as_any().downcast_ref::<VersionObj>().map(|o| self.0.cmp(&o.0))
    }
    as_any!();
}

#[derive(Clone)]
pub struct SemVer {
    pub major: i32,
    pub minor: i32,
    pub patch: i32,
    pub pre: String,
    pub build: String,
}
impl SemVer {
    pub fn parse(s: &str) -> Option<Self> {
        let part = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.');
        let (s, build) = match s.split_once('+') {
            Some((s, b)) => (s, part(b).then_some(b)?),
            None => (s, ""),
        };
        let (s, pre) = match s.split_once('-') {
            Some((s, p)) => (s, part(p).then_some(p)?),
            None => (s, ""),
        };
        let mut p = s.split('.');
        let num = |x: &str| if x.bytes().all(|c| c.is_ascii_digit()) { x.parse().ok() } else { None };
        let major = num(p.next()?)?;
        let minor = p.next().map_or(Some(0), num)?;
        let patch = p.next().map_or(Some(0), num)?;
        p.next().is_none().then(|| SemVer { major, minor, patch, pre: pre.into(), build: build.into() })
    }
}
/// `[semver]::Parse()`
pub fn semver(t: &str) -> R<Value> {
    match SemVer::parse(t) {
        Some(v) => Ok(Value::native(v)),
        None => crate::members::net_err("System.FormatException", if t.is_empty() { "version" } else { "The input string '' was not in a correct format." }),
    }
}
/// A version without a revision; the labels are notes on it.
pub fn semver_from(v: &Value) -> Option<SemVer> {
    let Value::Native(n) = v else { return None };
    let x = n.downcast::<VersionObj>()?;
    if x.0[3] >= 0 {
        return None;
    }
    let label = |k: &str| match n.extra(k) {
        Some(crate::value::Member::Note(v)) => v.to_string_lossy(),
        _ => String::new(),
    };
    Some(SemVer { major: x.0[0], minor: x.0[1], patch: x.0[2].max(0), pre: label("PSSemVerPreReleaseLabel"), build: label("PSSemVerBuildLabel") })
}
/// `[version]$semver` keeps the labels as notes.
pub fn version_from(x: &SemVer) -> Value {
    let v = Value::native(VersionObj([x.major, x.minor, x.patch, -1]));
    if let Value::Native(n) = &v {
        for (k, t) in [("PSSemVerPreReleaseLabel", &x.pre), ("PSSemVerBuildLabel", &x.build)] {
            if !t.is_empty() {
                n.set_extra(k, crate::value::Member::Note(Value::str(t)));
            }
        }
        if !x.pre.is_empty() || !x.build.is_empty() {
            n.0.tags.borrow_mut().insert(0, "System.Version#IncludeLabel".into());
        }
    }
    v
}

impl NativeObj for SemVer {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.SemanticVersion".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Major", "Minor", "Patch", "PreReleaseLabel", "BuildLabel"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "major" => Value::Int(self.major),
            "minor" => Value::Int(self.minor),
            "patch" => Value::Int(self.patch),
            "prereleaselabel" => Value::opt_str((!self.pre.is_empty()).then_some(&self.pre)),
            "buildlabel" => Value::opt_str((!self.build.is_empty()).then_some(&self.build)),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        let mut o = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if !self.pre.is_empty() {
            o += &format!("-{}", self.pre);
        }
        if !self.build.is_empty() {
            o += &format!("+{}", self.build);
        }
        o
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        self.compare(o) == Some(Ordering::Equal)
    }
    fn hash_code(&self) -> Option<u64> {
        Some(((self.major as u64) << 40) ^ ((self.minor as u64) << 20) ^ self.patch as u64)
    }
    fn compare(&self, o: &dyn NativeObj) -> Option<Ordering> {
        let o = match o.as_any().downcast_ref::<SemVer>() {
            Some(o) => o.clone(),
            None => {
                let v = o.as_any().downcast_ref::<VersionObj>()?;
                SemVer { major: v.0[0], minor: v.0[1], patch: v.0[2].max(0), pre: String::new(), build: String::new() }
            }
        };
        Some((self.major, self.minor, self.patch).cmp(&(o.major, o.minor, o.patch)).then_with(|| match (self.pre.is_empty(), o.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => {
                let (mut a, mut b) = (self.pre.split('.'), o.pre.split('.'));
                loop {
                    let c = match (a.next(), b.next()) {
                        (None, None) => return Ordering::Equal,
                        (None, _) => Ordering::Less,
                        (_, None) => Ordering::Greater,
                        (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                            (Ok(x), Ok(y)) => x.cmp(&y),
                            (Ok(_), _) => Ordering::Less,
                            (_, Ok(_)) => Ordering::Greater,
                            _ => x.cmp(y),
                        },
                    };
                    if c != Ordering::Equal {
                        return c;
                    }
                }
            }
        }))
    }
    as_any!();
}

pub struct UriObj {
    pub original: Rc<str>,
    pub scheme: String,
    pub user: String,
    pub host: String,
    pub port: i32,
    pub path: String,
    pub query: String,
    pub fragment: String,
    pub absolute: bool,
}
pub fn default_port(scheme: &str) -> i32 {
    match scheme {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        "ftp" => 21,
        "ldap" => 389,
        "ssh" | "sftp" => 22,
        _ => -1,
    }
}
impl UriObj {
    pub fn new(t: &str) -> Self {
        let mut u = UriObj { original: t.into(), scheme: String::new(), user: String::new(), host: String::new(), port: -1, path: t.into(), query: String::new(), fragment: String::new(), absolute: false };
        let t = t.trim();
        // Windows paths become file URIs.
        if t.len() > 2 && t.as_bytes()[1] == b':' && matches!(t.as_bytes()[2], b'\\' | b'/') || t.starts_with("\\\\") {
            u.scheme = "file".into();
            u.absolute = true;
            u.path = t.replace('\\', "/");
            if let Some(r) = u.path.strip_prefix("//").map(String::from) {
                let (h, p) = r.split_once('/').unwrap_or((&r, ""));
                u.host = h.into();
                u.path = format!("/{p}");
            }
            return u;
        }
        let Some((sc, rest)) = t.split_once(':') else { return u };
        if sc.is_empty() || !sc.as_bytes()[0].is_ascii_alphabetic() || !sc.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) {
            return u;
        }
        u.scheme = sc.to_ascii_lowercase();
        u.absolute = true;
        let (rest, frag) = match rest.split_once('#') {
            Some((r, f)) => (r, format!("#{f}")),
            None => (rest, String::new()),
        };
        let (rest, q) = match rest.split_once('?') {
            Some((r, q)) => (r, format!("?{}", escape_uri(q, true))),
            None => (rest, String::new()),
        };
        u.fragment = escape_uri(&frag, true);
        u.query = q;
        match rest.strip_prefix("//") {
            Some(r) => {
                let (auth, path) = match r.find('/') {
                    Some(i) => (&r[..i], &r[i..]),
                    None => (r, "/"),
                };
                let (user, hp) = auth.rsplit_once('@').map_or(("", auth), |x| x);
                u.user = user.into();
                let (h, p) = match hp.rsplit_once(':') {
                    Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse().ok()),
                    _ => (hp.trim_end_matches(':'), None),
                };
                u.host = h.to_ascii_lowercase();
                u.port = p.unwrap_or_else(|| default_port(&u.scheme));
                u.path = escape_uri(&collapse_dots(path), true);
            }
            None => u.path = rest.into(),
        }
        u
    }
    pub fn authority(&self) -> String {
        if self.port >= 0 && self.port != default_port(&self.scheme) { format!("{}:{}", self.host, self.port) } else { self.host.clone() }
    }
    pub fn absolute_uri(&self) -> String {
        if !self.absolute {
            return self.original.to_string();
        }
        let user = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
        if self.scheme == "file" && self.host.is_empty() {
            return format!("file:///{}", self.path.trim_start_matches('/'));
        }
        if self.host.is_empty() {
            return format!("{}:{}{}{}", self.scheme, self.path, self.query, self.fragment);
        }
        format!("{}://{user}{}{}{}{}", self.scheme, self.authority(), self.path, self.query, self.fragment)
    }
    /// Resolves a relative reference against this URI.
    pub fn join(&self, rel: &str) -> UriObj {
        let r = UriObj::new(rel);
        if r.absolute {
            return r;
        }
        let root = format!("{}://{}{}", self.scheme, if self.user.is_empty() { String::new() } else { format!("{}@", self.user) }, self.authority());
        if let Some(r) = rel.strip_prefix("//") {
            return UriObj::new(&format!("{}://{r}", self.scheme));
        }
        if rel.starts_with('/') {
            return UriObj::new(&format!("{root}{rel}"));
        }
        if rel.starts_with('?') {
            return UriObj::new(&format!("{root}{}{rel}", self.path));
        }
        let dir = self.path.rsplit_once('/').map_or("", |x| x.0);
        UriObj::new(&format!("{root}{dir}/{rel}"))
    }
}
fn collapse_dots(p: &str) -> String {
    if !p.contains("/.") {
        return p.into();
    }
    let mut o: Vec<&str> = Vec::new();
    let n = p.split('/').count();
    for (i, s) in p.split('/').enumerate() {
        match s {
            "." if i + 1 == n => o.push(""),
            "." => {}
            ".." => {
                if o.len() > 1 {
                    o.pop();
                }
                if i + 1 == n {
                    o.push("");
                }
            }
            s => o.push(s),
        }
    }
    o.join("/")
}
/// Percent-encodes characters that may not appear in a URI. Existing
/// escapes stay as they are when `keep` is set.
pub fn escape_uri(s: &str, keep: bool) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        let ok = b.is_ascii_alphanumeric() || b"-._~".contains(&b) || keep && b":/?#[]@!$&'()*+,;=%".contains(&b);
        if ok {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}
pub fn unescape_uri(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) {
            if let Ok(x) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                o.push(x);
                i += 3;
                continue;
            }
        }
        o.push(if plus && b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&o).into_owned()
}

impl NativeObj for UriObj {
    fn type_name(&self) -> Rc<str> {
        "System.Uri".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&[
            "AbsolutePath", "AbsoluteUri", "LocalPath", "Authority", "HostNameType", "IsDefaultPort", "IsFile", "IsLoopback", "PathAndQuery", "Segments", "IsUnc", "Host", "Port", "Query", "Fragment", "Scheme", "OriginalString",
            "DnsSafeHost", "IdnHost", "IsAbsoluteUri", "UserEscaped", "UserInfo",
        ])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let l = n.to_ascii_lowercase();
        if !self.absolute && !matches!(l.as_str(), "originalstring" | "isabsoluteuri" | "userescaped") {
            return self.props().iter().any(|p| p.eq_ignore_ascii_case(n)).then_some(Value::Null);
        }
        Some(match l.as_str() {
            "absolutepath" => Value::str(&self.path),
            "absoluteuri" => Value::string(self.absolute_uri()),
            "localpath" => Value::string(if self.scheme == "file" {
                let p = unescape_uri(&self.path, false).replace('/', "\\");
                if self.host.is_empty() { p.trim_start_matches('\\').to_string() } else { format!("\\\\{}{p}", self.host) }
            } else {
                unescape_uri(&self.path, false)
            }),
            "authority" => Value::string(self.authority()),
            "hostnametype" => Value::str(if self.host.is_empty() { "Basic" } else if IpObj::parse(&self.host).is_some() { "IPv4" } else { "Dns" }),
            "isdefaultport" => Value::Bool(self.port == default_port(&self.scheme)),
            "isfile" => Value::Bool(self.scheme == "file"),
            "isloopback" => Value::Bool(self.host == "localhost" || self.host.starts_with("127.") || self.scheme == "file" && self.host.is_empty()),
            "pathandquery" => Value::string(format!("{}{}", self.path, self.query)),
            "segments" => Value::strings(self.path.split_inclusive('/')),
            "isunc" => Value::Bool(self.scheme == "file" && !self.host.is_empty()),
            "host" | "dnssafehost" | "idnhost" => Value::str(&self.host),
            "port" => Value::Int(self.port),
            "query" => Value::str(&self.query),
            "fragment" => Value::str(&self.fragment),
            "scheme" => Value::str(&self.scheme),
            "originalstring" => Value::Str(self.original.clone()),
            "isabsoluteuri" => Value::Bool(self.absolute),
            "userescaped" => Value::Bool(false),
            "userinfo" => Value::str(&self.user),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("GetLeftPart") {
            let auth = format!("{}://{}", self.scheme, self.authority());
            return Some(Ok(Value::string(match s(a, 0).to_ascii_lowercase().as_str() {
                "scheme" => format!("{}://", self.scheme),
                "authority" => auth,
                "path" => format!("{auth}{}", self.path),
                _ => format!("{auth}{}{}", self.path, self.query),
            })));
        }
        None
    }
    fn to_str(&self) -> String {
        if self.absolute { unescape_uri(&self.absolute_uri(), false) } else { self.original.to_string() }
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<UriObj>().is_some_and(|o| o.absolute_uri() == self.absolute_uri())
    }
    as_any!();
}

pub struct IpObj(pub std::net::IpAddr);
impl IpObj {
    pub fn parse(s: &str) -> Option<Self> {
        s.trim().split('%').next()?.trim_matches(['[', ']']).parse().ok().map(IpObj)
    }
}
impl NativeObj for IpObj {
    fn type_name(&self) -> Rc<str> {
        "System.Net.IPAddress".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["IPAddressToString", "AddressFamily", "ScopeId", "IsIPv6Multicast", "IsIPv6LinkLocal", "IsIPv6SiteLocal", "IsIPv6Teredo", "IsIPv6UniqueLocal", "IsIPv4MappedToIPv6", "Address"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let v6 = if let std::net::IpAddr::V6(a) = self.0 { Some(a) } else { None };
        Some(match n.to_ascii_lowercase().as_str() {
            "ipaddresstostring" => Value::string(self.0.to_string()),
            "addressfamily" => crate::types::enum_value("System.Net.Sockets.AddressFamily", if v6.is_some() { "InterNetworkV6" } else { "InterNetwork" }),
            "scopeid" => v6.map_or(Value::Null, |_| Value::Long(0)),
            "isipv6multicast" => Value::Bool(v6.is_some_and(|a| a.is_multicast())),
            "isipv6linklocal" => Value::Bool(v6.is_some_and(|a| a.segments()[0] & 0xffc0 == 0xfe80)),
            "isipv6sitelocal" => Value::Bool(v6.is_some_and(|a| a.segments()[0] & 0xffc0 == 0xfec0)),
            "isipv6teredo" => Value::Bool(v6.is_some_and(|a| a.segments()[0] == 0x2001 && a.segments()[1] == 0)),
            "isipv6uniquelocal" => Value::Bool(v6.is_some_and(|a| a.segments()[0] & 0xfe00 == 0xfc00)),
            "isipv4mappedtoipv6" => Value::Bool(v6.is_some_and(|a| a.to_ipv4_mapped().is_some())),
            "address" => match self.0 {
                std::net::IpAddr::V4(a) => Value::Long(u32::from_le_bytes(a.octets()) as i64),
                _ => Value::Null,
            },
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("GetAddressBytes").then(|| {
            Ok(match self.0 {
                std::net::IpAddr::V4(a) => Value::bytes(&a.octets()),
                std::net::IpAddr::V6(a) => Value::bytes(&a.octets()),
            })
        })
    }
    fn to_str(&self) -> String {
        self.0.to_string()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<IpObj>().is_some_and(|o| o.0 == self.0)
    }
    fn hash_code(&self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let mut h = rustc_hash::FxHasher::default();
        self.0.hash(&mut h);
        Some(h.finish())
    }
    as_any!();
}

#[derive(Default)]
pub struct StringBuilder(pub RefCell<String>);
impl NativeObj for StringBuilder {
    fn type_name(&self) -> Rc<str> {
        "System.Text.StringBuilder".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Capacity", "MaxCapacity", "Length"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Append", "AppendFormat", "AppendJoin", "AppendLine", "Clear", "EnsureCapacity", "Insert", "Remove", "Replace"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let b = self.0.borrow();
        Some(match n.to_ascii_lowercase().as_str() {
            "length" => Value::Int(crate::text::utf16_len(&b) as i32),
            "capacity" => Value::Int(b.capacity().max(16) as i32),
            "maxcapacity" => Value::Int(i32::MAX),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("Length") {
            let len = v.as_i64()? as usize;
            let mut b = self.0.borrow_mut();
            let cur = crate::text::utf16_len(&b);
            if len <= cur {
                *b = crate::text::utf16_slice(&b, 0, len).unwrap_or_default();
            } else {
                b.push_str(&"\0".repeat(len - cur));
            }
            return Some(Ok(()));
        }
        n.eq_ignore_ascii_case("Capacity").then_some(Ok(()))
    }
    fn index(&self, i: &Value) -> Option<Value> {
        let (b, n) = (self.0.borrow(), i.as_i64()?);
        let n = if n < 0 { n + b.chars().count() as i64 } else { n };
        b.chars().nth(usize::try_from(n).ok()?).map(Value::Char)
    }
    fn call(&self, sh: &mut Shell, me: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if let ([Value::Str(s)], true) = (a, n.eq_ignore_ascii_case("Append")) {
            self.0.borrow_mut().push_str(s);
            return Some(Ok(me.clone()));
        }
        Some((|| {
            let mut b = self.0.borrow_mut();
            match (n.to_ascii_lowercase().as_str(), a.len()) {
                ("append", 1) => match &a[0] {
                    Value::Str(s) => b.push_str(s),
                    Value::Array(x) if matches!(x.elem, Ty::Char) => x.items.borrow().iter().for_each(|c| b.push_str(&c.to_str())),
                    v => {
                        drop(b);
                        let t = sh.to_str(v)?;
                        self.0.borrow_mut().push_str(&t);
                    }
                },
                ("append", 2) => b.push_str(&s(a, 0).repeat(int(sh, a, 1)?.max(0) as usize)),
                ("append", 3) => {
                    let (i, c) = (int(sh, a, 1)? as usize, int(sh, a, 2)? as usize);
                    b.push_str(&crate::text::utf16_slice(&s(a, 0), i, c).unwrap_or_default());
                }
                ("appendline", 0) => b.push_str("\r\n"),
                ("appendline", 1) => {
                    b.push_str(&s(a, 0));
                    b.push_str("\r\n");
                }
                ("appendformat", 2..) => {
                    let args = if let (2, Value::Array(x)) = (a.len(), &a[1]) { x.items.borrow().clone() } else { a[1..].to_vec() };
                    match crate::fmtstr::composite(&s(a, 0), &args, &mut |v| v.to_string_lossy()) {
                        Ok(t) => b.push_str(&t),
                        Err(e) => return net_err("System.FormatException", e),
                    }
                }
                ("appendjoin", 2) => b.push_str(&a[1].to_vec().iter().map(|v| v.to_string_lossy()).collect::<Vec<_>>().join(&s(a, 0))),
                ("insert", 2) => {
                    let i = int(sh, a, 0)? as usize;
                    let at = crate::text::utf16_slice(&b, 0, i).map(|x| x.len());
                    match at {
                        Some(at) => b.insert_str(at, &s(a, 1)),
                        None => return net_err("System.ArgumentOutOfRangeException", "Specified argument was out of the range of valid values. (Parameter 'index')"),
                    }
                }
                ("remove", 2) => {
                    let (i, c) = (int(sh, a, 0)? as usize, int(sh, a, 1)? as usize);
                    let st = crate::text::utf16_slice(&b, 0, i).map(|x| x.len());
                    let en = crate::text::utf16_slice(&b, 0, i + c).map(|x| x.len());
                    match (st, en) {
                        (Some(s), Some(e)) => b.replace_range(s..e, ""),
                        _ => return net_err("System.ArgumentOutOfRangeException", "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'startIndex')"),
                    }
                }
                ("replace", 2) => {
                    let t = b.replace(&*s(a, 0), &s(a, 1));
                    *b = t;
                }
                ("clear", 0) => b.clear(),
                ("ensurecapacity", 1) => return Ok(Value::Int(b.capacity() as i32)),
                ("tostring", 0) => return Ok(Value::str(&*b)),
                ("tostring", 2) => {
                    let (i, c) = (int(sh, a, 0)? as usize, int(sh, a, 1)? as usize);
                    return Ok(Value::string(crate::text::utf16_slice(&b, i, c).unwrap_or_default()));
                }
                _ => return crate::members::no_overload(n, a.len()),
            }
            Ok(me.clone())
        })())
        .filter(|_| self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) || n.eq_ignore_ascii_case("ToString"))
    }
    fn to_str(&self) -> String {
        self.0.borrow().clone()
    }
    as_any!();
}

pub struct Stopwatch {
    started: Cell<Option<std::time::Instant>>,
    acc: Cell<std::time::Duration>,
}
impl Stopwatch {
    pub fn new(run: bool) -> Self {
        Stopwatch { started: Cell::new(run.then(std::time::Instant::now)), acc: Default::default() }
    }
    fn ticks(&self) -> i64 {
        ((self.acc.get() + self.started.get().map_or(Default::default(), |s| s.elapsed())).as_nanos() / 100) as i64
    }
}
impl NativeObj for Stopwatch {
    fn type_name(&self) -> Rc<str> {
        "System.Diagnostics.Stopwatch".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["IsRunning", "Elapsed", "ElapsedMilliseconds", "ElapsedTicks"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["Reset", "Restart", "Start", "Stop"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "isrunning" => Value::Bool(self.started.get().is_some()),
            "elapsed" => Value::Span(self.ticks()),
            "elapsedmilliseconds" => Value::Long(self.ticks() / 10_000),
            "elapsedticks" => Value::Long(self.ticks()),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "start" => {
                if self.started.get().is_none() {
                    self.started.set(Some(std::time::Instant::now()));
                }
            }
            "stop" => {
                if let Some(s) = self.started.take() {
                    self.acc.set(self.acc.get() + s.elapsed());
                }
            }
            "reset" => {
                self.started.set(None);
                self.acc.set(Default::default());
            }
            "restart" => {
                self.acc.set(Default::default());
                self.started.set(Some(std::time::Instant::now()));
            }
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    fn to_str(&self) -> String {
        datetime::format_span(self.ticks(), "c")
    }
    as_any!();
}

pub struct DateOffset {
    /// Clock time at the given offset.
    pub ticks: i64,
    pub offset: i64,
}
impl DateOffset {
    pub fn from_date(d: &DateTime) -> Self {
        let off = if d.kind == Kind::Utc { 0 } else { d.local_offset() };
        DateOffset { ticks: d.ticks, offset: off }
    }
    fn utc(&self) -> DateTime {
        DateTime::new(self.ticks - self.offset, Kind::Utc)
    }
}
impl NativeObj for DateOffset {
    fn type_name(&self) -> Rc<str> {
        "System.DateTimeOffset".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&[
            "DateTime", "UtcDateTime", "LocalDateTime", "Date", "Day", "DayOfWeek", "DayOfYear", "Hour", "Millisecond", "Microsecond", "Nanosecond", "Minute", "Month", "Offset", "TotalOffsetMinutes", "Second", "Ticks", "UtcTicks",
            "TimeOfDay", "Year",
        ])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let d = DateTime::new(self.ticks, Kind::Unspecified);
        Some(match n.to_ascii_lowercase().as_str() {
            "datetime" => Value::Date(d),
            "utcdatetime" => Value::Date(self.utc()),
            "localdatetime" => Value::Date(self.utc().to_local()),
            "offset" => Value::Span(self.offset),
            "totaloffsetminutes" => Value::Int((self.offset / datetime::TICKS_MIN) as i32),
            "utcticks" => Value::Long(self.ticks - self.offset),
            "kind" => return None,
            _ => return crate::members::core_prop(&Value::Date(d), n),
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let l = n.to_ascii_lowercase();
        let wrap = |t: i64| Ok(Value::native(DateOffset { ticks: t, offset: self.offset }));
        Some(match l.as_str() {
            "tounixtimeseconds" => Ok(Value::Long((self.ticks - self.offset - datetime::UNIX_EPOCH).div_euclid(datetime::TICKS_SEC))),
            "tounixtimemilliseconds" => Ok(Value::Long((self.ticks - self.offset - datetime::UNIX_EPOCH).div_euclid(10_000))),
            "touniversaltime" => Ok(Value::native(DateOffset { ticks: self.ticks - self.offset, offset: 0 })),
            "tolocaltime" => {
                let u = self.utc().to_local();
                Ok(Value::native(DateOffset::from_date(&u)))
            }
            "tooffset" => match sh.convert(a.first()?, &Ty::TimeSpan) {
                Ok(Value::Span(o)) => Ok(Value::native(DateOffset { ticks: self.ticks - self.offset + o, offset: o })),
                Ok(_) => return None,
                Err(e) => Err(e),
            },
            "tostring" => {
                let f = if a.is_empty() { "".into() } else { s(a, 0) };
                Ok(Value::string(self.fmt(&f)))
            }
            "subtract" => match a.first()? {
                Value::Native(x) => {
                    let o = x.downcast::<DateOffset>()?;
                    Ok(Value::Span((self.ticks - self.offset) - (o.ticks - o.offset)))
                }
                Value::Span(t) => wrap(self.ticks - t),
                _ => return None,
            },
            "add" => match a.first()? {
                Value::Span(t) => wrap(self.ticks + t),
                _ => return None,
            },
            _ if l.starts_with("add") => {
                let r = sh.call_member(&Value::Date(DateTime::new(self.ticks, Kind::Unspecified)), n, a);
                match r {
                    Ok(Value::Date(d)) => wrap(d.ticks),
                    Ok(_) => return None,
                    Err(e) => Err(e),
                }
            }
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        format!("{} {}", datetime::format(&DateTime::new(self.ticks, Kind::Unspecified), "MM/dd/yyyy HH:mm:ss", &crate::culture::invariant()), self.off())
    }
    fn cell_text(&self) -> Option<String> {
        Some(self.fmt(""))
    }
    fn compare(&self, o: &dyn NativeObj) -> Option<Ordering> {
        o.as_any().downcast_ref::<DateOffset>().map(|o| (self.ticks - self.offset).cmp(&(o.ticks - o.offset)))
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        self.compare(o) == Some(Ordering::Equal)
    }
    as_any!();
}
impl DateOffset {
    fn off(&self) -> String {
        let m = self.offset / datetime::TICKS_MIN;
        format!("{}{:02}:{:02}", if m < 0 { '-' } else { '+' }, m.abs() / 60, m.abs() % 60)
    }
    pub fn fmt(&self, f: &str) -> String {
        let d = DateTime::new(self.ticks, Kind::Unspecified);
        let c = crate::culture::current();
        match f {
            "" => format!("{} {}", datetime::format(&d, "G", &c), self.off()),
            "o" | "O" => format!("{}{}", datetime::format(&d, "yyyy-MM-ddTHH:mm:ss.fffffff", &c), self.off()),
            "r" | "R" | "u" => datetime::format(&self.utc(), f, &c),
            f if f.len() == 1 => datetime::format(&d, f, &c),
            f => datetime::format(&d, &f.replace("zzz", &format!("'{}'", self.off())).replace('K', &format!("'{}'", self.off())), &c),
        }
    }
}

/// `SecureString`: kept XOR-masked so that it does not sit in memory as text.
pub struct Secure {
    data: RefCell<Vec<u8>>,
    key: [u8; 32],
}
impl Secure {
    pub fn new(s: &str) -> Self {
        let mut key = [0u8; 32];
        super::random_bytes(&mut key);
        let data = s.bytes().enumerate().map(|(i, b)| b ^ key[i % 32]).collect();
        Secure { data: RefCell::new(data), key }
    }
    pub fn reveal(&self) -> String {
        String::from_utf8_lossy(&self.data.borrow().iter().enumerate().map(|(i, b)| b ^ self.key[i % 32]).collect::<Vec<_>>()).into_owned()
    }
}
impl Drop for Secure {
    fn drop(&mut self) {
        self.data.borrow_mut().iter_mut().for_each(|b| *b = 0);
    }
}
impl NativeObj for Secure {
    fn type_name(&self) -> Rc<str> {
        "System.Security.SecureString".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Length"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["AppendChar", "Clear", "Copy", "MakeReadOnly"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("Length").then(|| Value::Int(self.reveal().chars().count() as i32))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        match n.to_ascii_lowercase().as_str() {
            "appendchar" => {
                let t = self.reveal() + &s(a, 0);
                *self.data.borrow_mut() = t.bytes().enumerate().map(|(i, b)| b ^ self.key[i % 32]).collect();
            }
            "clear" => self.data.borrow_mut().clear(),
            "copy" => return Some(Ok(Value::native(Secure::new(&self.reveal())))),
            "makereadonly" | "dispose" => {}
            _ => return None,
        }
        Some(Ok(Value::Empty))
    }
    as_any!();
}

pub struct Credential {
    pub user: Rc<str>,
    pub pass: Rc<str>,
}
impl NativeObj for Credential {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.PSCredential".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["UserName", "Password"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetNetworkCredential"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        match n.to_ascii_lowercase().as_str() {
            "username" => Some(Value::Str(self.user.clone())),
            "password" => Some(Value::native(Secure::new(&self.pass))),
            _ => None,
        }
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        n.eq_ignore_ascii_case("GetNetworkCredential").then(|| {
            let (d, u) = self.user.split_once('\\').unwrap_or(("", &self.user));
            Ok(obj("System.Net.NetworkCredential", [("UserName", Value::str(u)), ("Password", Value::Str(self.pass.clone())), ("SecurePassword", Value::native(Secure::new(&self.pass))), ("Domain", Value::str(d))]))
        })
    }
    as_any!();
}

/// The thread of the session; only its cultures can be changed.
pub struct ThreadObj;
impl NativeObj for ThreadObj {
    fn type_name(&self) -> Rc<str> {
        "System.Threading.Thread".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["CurrentCulture", "CurrentUICulture", "ExecutionContext", "ManagedThreadId", "IsAlive", "IsBackground", "IsThreadPoolThread", "Priority", "ThreadState", "Name", "ApartmentState"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "currentculture" => Value::native(CultureObj(crate::culture::current())),
            "currentuiculture" => Value::native(CultureObj(crate::culture::ui())),
            "managedthreadid" => Value::Int(1),
            "isalive" => Value::Bool(true),
            "isbackground" | "isthreadpoolthread" => Value::Bool(false),
            "priority" => Value::str("Normal"),
            "threadstate" => Value::str("Running"),
            "apartmentstate" => Value::str("STA"),
            "name" | "executioncontext" => Value::Null,
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        let ui = match n.to_ascii_lowercase().as_str() {
            "currentculture" => false,
            "currentuiculture" => true,
            _ => return None,
        };
        let Some(c) = crate::members::culture_arg(v).or_else(|| crate::culture::get(&v.to_str())) else {
            return Some(invalid_arg(format!("Culture is not supported. (Parameter 'name')\r\n{} is an invalid culture identifier.", v.to_str())));
        };
        if ui { crate::culture::set_ui(c) } else { crate::culture::set_current(c) }
        Some(Ok(()))
    }
    as_any!();
}
