//! Culture data from the ICU library that ships with Windows. .NET takes its
//! names and patterns from there, except for the user's own settings.

use std::ffi::c_void;
use std::sync::OnceLock;

type Open = unsafe extern "C" fn(i32, i32, *const u8, *const u16, i32, *const u16, i32, *mut i32) -> *mut c_void;
type Symbols = unsafe extern "C" fn(*const c_void, i32, i32, *mut u16, i32, *mut i32) -> i32;
type Pattern = unsafe extern "C" fn(*const c_void, i8, *mut u16, i32, *mut i32) -> i32;
type Close = unsafe extern "C" fn(*mut c_void);
type GenOpen = unsafe extern "C" fn(*const u8, *mut i32) -> *mut c_void;
type GenBest = unsafe extern "C" fn(*mut c_void, *const u16, i32, *mut u16, i32, *mut i32) -> i32;
type NumOpen = unsafe extern "C" fn(i32, *const u16, i32, *const u8, *mut c_void, *mut i32) -> *mut c_void;
type NumSymbol = unsafe extern "C" fn(*const c_void, i32, *mut u16, i32, *mut i32) -> i32;
type NumAttr = unsafe extern "C" fn(*const c_void, i32) -> i32;

struct Lib {
    open: Open,
    symbols: Symbols,
    pattern: Pattern,
    close: Close,
    gen_open: GenOpen,
    gen_best: GenBest,
    gen_close: Close,
    num_open: NumOpen,
    num_symbol: NumSymbol,
    num_attr: NumAttr,
    num_pattern: Pattern,
    num_close: Close,
}

fn lib() -> Option<&'static Lib> {
    static LIB: OnceLock<Option<Lib>> = OnceLock::new();
    LIB.get_or_init(load).as_ref()
}

#[cfg(not(windows))]
fn load() -> Option<Lib> {
    None
}
#[cfg(windows)]
fn load() -> Option<Lib> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    let dll: Vec<u16> = "icu.dll".encode_utf16().chain([0]).collect();
    // SAFETY: the function types above match icu.h.
    unsafe {
        let m = LoadLibraryExW(dll.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if m.is_null() {
            return None;
        }
        macro_rules! f {
            ($n:literal) => {
                std::mem::transmute(GetProcAddress(m, $n.as_ptr().cast())?)
            };
        }
        Some(Lib {
            open: f!(c"udat_open"),
            symbols: f!(c"udat_getSymbols"),
            pattern: f!(c"udat_toPattern"),
            close: f!(c"udat_close"),
            gen_open: f!(c"udatpg_open"),
            gen_best: f!(c"udatpg_getBestPattern"),
            gen_close: f!(c"udatpg_close"),
            num_open: f!(c"unum_open"),
            num_symbol: f!(c"unum_getSymbol"),
            num_attr: f!(c"unum_getAttribute"),
            num_pattern: f!(c"unum_toPattern"),
            num_close: f!(c"unum_close"),
        })
    }
}

fn locale(name: &str) -> Vec<u8> {
    name.bytes().map(|b| if b == b'-' { b'_' } else { b }).chain([0]).collect()
}

/// Calls `f` with a buffer; negative or oversized results mean failure.
fn text(f: impl FnOnce(*mut u16, i32, *mut i32) -> i32) -> Option<String> {
    let mut buf = [0u16; 160];
    let mut st = 0;
    let n = f(buf.as_mut_ptr(), buf.len() as i32, &mut st);
    (st <= 0 && (0..buf.len() as i32).contains(&n)).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

pub struct Names {
    pub days: Vec<String>,
    pub days_abbr: Vec<String>,
    pub days_narrow: Vec<String>,
    pub months: Vec<String>,
    /// Month names next to a day number (`28 Feb.`).
    pub months_gen: Vec<String>,
    pub months_abbr: Vec<String>,
    pub months_abbr_gen: Vec<String>,
}

pub fn names(name: &str) -> Option<Names> {
    let l = lib()?;
    let loc = locale(name);
    let mut st = 0;
    // SAFETY: the handle is checked, used on this thread only and closed below.
    unsafe {
        let f = (l.open)(2, 2, loc.as_ptr(), std::ptr::null(), 0, std::ptr::null(), 0, &mut st);
        if st > 0 || f.is_null() {
            return None;
        }
        let list = |kind: i32, first: i32, n: i32| (first..first + n).map(|i| text(|b, c, s| (l.symbols)(f, kind, i, b, c, s))).collect::<Option<Vec<_>>>();
        let r = (|| {
            Some(Names {
                days: list(13, 1, 7)?,
                days_abbr: list(14, 1, 7)?,
                days_narrow: list(15, 1, 7)?,
                months: list(10, 0, 12)?,
                months_gen: list(1, 0, 12)?,
                months_abbr: list(11, 0, 12)?,
                months_abbr_gen: list(2, 0, 12)?,
            })
        })();
        (l.close)(f);
        r
    }
}

pub struct Dates {
    pub short_date: String,
    pub long_date: String,
    pub short_time: String,
    pub long_time: String,
    pub month_day: String,
    pub year_month: String,
    pub am: String,
    pub pm: String,
}

pub fn dates(name: &str) -> Option<Dates> {
    const FULL: i32 = 0;
    const MEDIUM: i32 = 2;
    const SHORT: i32 = 3;
    const NONE: i32 = -1;
    let l = lib()?;
    let loc = locale(name);
    // SAFETY: as in `names`.
    let style = |time: i32, date: i32, get: &dyn Fn(*mut c_void) -> Option<String>| unsafe {
        let mut st = 0;
        let f = (l.open)(time, date, loc.as_ptr(), std::ptr::null(), 0, std::ptr::null(), 0, &mut st);
        if st > 0 || f.is_null() {
            return None;
        }
        let r = get(f);
        (l.close)(f);
        r
    };
    let pat = |f: *mut c_void| text(|b, c, s| unsafe { (l.pattern)(f, 0, b, c, s) });
    let best = |skeleton: &str| unsafe {
        let mut st = 0;
        let g = (l.gen_open)(loc.as_ptr(), &mut st);
        if st > 0 || g.is_null() {
            return None;
        }
        let k: Vec<u16> = skeleton.encode_utf16().collect();
        let r = text(|b, c, s| (l.gen_best)(g, k.as_ptr(), k.len() as i32, b, c, s));
        (l.gen_close)(g);
        r
    };
    let half = |i: i32| style(2, 2, &|f| text(|b, c, s| unsafe { (l.symbols)(f, 5, i, b, c, s) }));
    let mut short_date = date_pattern(&style(NONE, SHORT, &pat)?);
    if !short_date.contains("yyyy") {
        short_date = short_date.replace("yy", "yyyy");
    }
    Some(Dates {
        short_date,
        long_date: date_pattern(&style(NONE, FULL, &pat)?),
        short_time: time_pattern(&style(SHORT, NONE, &pat)?),
        long_time: time_pattern(&style(MEDIUM, NONE, &pat)?),
        month_day: date_pattern(&best("MMMMd")?),
        year_month: date_pattern(&best("yMMMM")?),
        am: half(0)?,
        pm: half(1)?,
    })
}

/// ICU date pattern to .NET pattern.
fn date_pattern(p: &str) -> String {
    let c: Vec<char> = p.chars().collect();
    let (mut o, mut i) = (String::new(), 0);
    while i < c.len() {
        let n = c[i..].iter().take_while(|x| **x == c[i]).count();
        let (ch, k) = match c[i] {
            '\'' => {
                let end = c[i + 1..].iter().position(|x| *x == '\'').map_or(c.len(), |e| i + e + 2);
                o.extend(&c[i..end]);
                i = end;
                continue;
            }
            'E' | 'e' | 'c' => ('d', if n == 4 { 4 } else { 3 }),
            'L' | 'M' => ('M', if n > 4 { 3 } else { n }),
            'G' => ('g', 1),
            'y' => ('y', if n == 1 { 4 } else { n }),
            x => (x, n),
        };
        o.extend(std::iter::repeat_n(ch, k));
        i += n;
    }
    o
}

fn time_pattern(p: &str) -> String {
    let (mut o, mut quoted, mut half) = (String::new(), false, false);
    for c in p.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                o.push(c);
            }
            c if quoted => o.push(c),
            ':' | '.' | 'H' | 'h' | 'm' | 's' => o.push(c),
            ' ' | '\u{a0}' | '\u{202f}' => o.push(' '),
            'a' if !half => {
                half = true;
                o.push_str("tt");
            }
            _ => {}
        }
    }
    o
}

pub struct Numbers {
    pub decimal: String,
    pub group: String,
    pub currency: String,
    pub digits: u32,
    pub currency_digits: u32,
    pub group_sizes: Vec<u32>,
    /// `n` stands for the number, `C` for the currency symbol.
    pub currency_pos: String,
    pub currency_neg: String,
    pub percent_pos: String,
    pub percent_neg: String,
}

pub fn numbers(name: &str) -> Option<Numbers> {
    const DECIMAL: i32 = 1;
    const CURRENCY: i32 = 2;
    const PERCENT: i32 = 3;
    let l = lib()?;
    let loc = locale(name);
    // SAFETY: as in `names`.
    let with = |style: i32, get: &dyn Fn(*mut c_void) -> Option<(String, String)>| unsafe {
        let mut st = 0;
        let f = (l.num_open)(style, std::ptr::null(), 0, loc.as_ptr(), std::ptr::null_mut(), &mut st);
        if st > 0 || f.is_null() {
            return None;
        }
        let r = get(f).map(|r| (r, (l.num_attr)(f, 6), (l.num_attr)(f, 10), (l.num_attr)(f, 15)));
        (l.num_close)(f);
        r
    };
    let symbol = |f: *mut c_void, i: i32| text(|b, c, s| unsafe { (l.num_symbol)(f, i, b, c, s) });
    let pats = |f: *mut c_void| text(|b, c, s| unsafe { (l.num_pattern)(f, 0, b, c, s) }).map(|p| number_patterns(&p));
    let ((decimal, group), digits, size, second) = with(DECIMAL, &|f| Some((symbol(f, 0)?, symbol(f, 1)?)))?;
    let ((currency, _), currency_digits, ..) = with(CURRENCY, &|f| Some((symbol(f, 8)?, String::new())))?;
    let ((currency_pos, currency_neg), ..) = with(CURRENCY, &pats)?;
    let ((percent_pos, percent_neg), ..) = with(PERCENT, &pats)?;
    let mut group_sizes = vec![size.max(0) as u32];
    if second > 0 && second != size {
        group_sizes.push(second as u32);
    }
    Some(Numbers { decimal, group, currency, digits: digits.max(0) as u32, currency_digits: currency_digits.max(0) as u32, group_sizes, currency_pos, currency_neg, percent_pos, percent_neg })
}

/// Reduces `#,##0.00 ¤` to `n C`, with the negative form after it.
fn number_patterns(p: &str) -> (String, String) {
    let short = |p: &str| {
        let mut o = String::new();
        for c in p.chars() {
            match c {
                '#' | '0' | ',' | '.' => {
                    if !o.contains('n') {
                        o.push('n');
                    }
                }
                '\u{a4}' => {
                    if !o.contains('C') {
                        o.push('C');
                    }
                }
                '%' | '(' | ')' => o.push(c),
                '-' | '\u{2212}' => o.push('-'),
                ' ' | '\u{a0}' | '\u{202f}' => o.push(' '),
                _ => {}
            }
        }
        o
    };
    match p.split_once(';') {
        Some((a, b)) => (short(a), short(b)),
        None => (short(p), format!("-{}", short(p))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(date_pattern("EEEE, d. MMMM y"), "dddd, d. MMMM yyyy");
        assert_eq!(date_pattern("EEEE, d 'de' MMMM 'de' y"), "dddd, d 'de' MMMM 'de' yyyy");
        assert_eq!(time_pattern("h:mm:ss\u{202f}a"), "h:mm:ss tt");
        assert_eq!(number_patterns("#,##,##0.00\u{a0}\u{a4}"), ("n C".into(), "-n C".into()));
        assert_eq!(number_patterns("\u{a4}#,##0.00;(\u{a4}#,##0.00)"), ("Cn".into(), "(Cn)".into()));
    }
}
