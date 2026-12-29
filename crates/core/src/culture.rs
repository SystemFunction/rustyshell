//! Culture data for number and date formatting. The current culture is read
//! from the operating system once per thread.

use crate::icu::{self, Names};
use std::cell::OnceCell;
use std::rc::Rc;

pub struct Culture {
    pub name: String,
    /// Name in English, in the language of the user and in its own language.
    pub display: String,
    pub local_display: String,
    pub native_display: String,
    pub iso3: String,
    pub lcid: u32,
    pub decimal: String,
    pub group: String,
    pub currency: String,
    pub digits: u32,
    pub currency_digits: u32,
    pub percent_digits: u32,
    pub group_sizes: Vec<u32>,
    /// Patterns with `n` for the number and `C` for the symbol.
    pub currency_pos: String,
    pub currency_neg: String,
    pub percent_pos: String,
    pub percent_neg: String,
    pub list_sep: String,
    pub date_sep: String,
    pub time_sep: String,
    pub short_date: String,
    pub long_date: String,
    pub short_time: String,
    pub long_time: String,
    pub month_day: String,
    pub year_month: String,
    pub am: String,
    pub pm: String,
    /// 0 = Sunday
    pub first_day: u32,
    pub week_rule: u32,
    names: OnceCell<Names>,
}

const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December",
];

fn english_names() -> Names {
    let abbr = |v: &[&str], n: usize| v.iter().map(|s| s[..n].to_string()).collect::<Vec<_>>();
    Names {
        days: DAYS.map(String::from).to_vec(),
        days_abbr: abbr(&DAYS, 3),
        days_narrow: abbr(&DAYS, 2),
        months: MONTHS.map(String::from).to_vec(),
        months_gen: MONTHS.map(String::from).to_vec(),
        months_abbr: abbr(&MONTHS, 3),
        months_abbr_gen: abbr(&MONTHS, 3),
    }
}

fn build_invariant() -> Culture {
    Culture {
        name: String::new(),
        display: "Invariant Language (Invariant Country)".into(),
        local_display: "Invariant Language (Invariant Country)".into(),
        native_display: "Invariant Language (Invariant Country)".into(),
        iso3: "ivl".into(),
        lcid: 127,
        decimal: ".".into(),
        group: ",".into(),
        currency: "¤".into(),
        digits: 2,
        currency_digits: 2,
        percent_digits: 2,
        group_sizes: vec![3],
        currency_pos: "Cn".into(),
        currency_neg: "(Cn)".into(),
        percent_pos: "n %".into(),
        percent_neg: "-n %".into(),
        list_sep: ",".into(),
        date_sep: "/".into(),
        time_sep: ":".into(),
        short_date: "MM/dd/yyyy".into(),
        long_date: "dddd, dd MMMM yyyy".into(),
        short_time: "HH:mm".into(),
        long_time: "HH:mm:ss".into(),
        month_day: "MMMM dd".into(),
        year_month: "yyyy MMMM".into(),
        am: "AM".into(),
        pm: "PM".into(),
        first_day: 0,
        week_rule: 0,
        names: OnceCell::from(english_names()),
    }
}

thread_local! {
    static INVARIANT: Rc<Culture> = Rc::new(build_invariant());
    static UI: std::cell::RefCell<Option<Rc<Culture>>> = const { std::cell::RefCell::new(None) };
    static CURRENT: std::cell::RefCell<Rc<Culture>> = std::cell::RefCell::new(load("").unwrap_or_else(invariant));
}

pub fn invariant() -> Rc<Culture> {
    INVARIANT.with(|c| c.clone())
}
pub fn current() -> Rc<Culture> {
    CURRENT.with(|c| c.borrow().clone())
}
pub fn set_current(c: Rc<Culture>) {
    CURRENT.with(|x| *x.borrow_mut() = c);
}
/// Language for texts, which can differ from the one for formats.
pub fn ui() -> Rc<Culture> {
    UI.with(|c| c.borrow_mut().get_or_insert_with(|| load(&ui_name()).unwrap_or_else(current)).clone())
}
pub fn set_ui(c: Rc<Culture>) {
    UI.with(|x| *x.borrow_mut() = Some(c));
}
#[cfg(windows)]
fn ui_name() -> String {
    use windows_sys::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};
    let mut buf = [0u16; 86];
    // SAFETY: the buffer has the documented maximum length.
    let n = unsafe { LCIDToLocaleName(GetUserDefaultUILanguage() as u32, buf.as_mut_ptr(), buf.len() as i32, 0) };
    String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize])
}
#[cfg(not(windows))]
fn ui_name() -> String {
    String::new()
}
/// Every culture installed on the system.
pub fn all() -> Vec<Rc<Culture>> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::*;
        unsafe extern "system" fn add(name: *const u16, _: u32, data: isize) -> i32 {
            let v = &mut *(data as *mut Vec<String>);
            let n = (0..).take_while(|i| *name.add(*i) != 0).count();
            v.push(String::from_utf16_lossy(std::slice::from_raw_parts(name, n)));
            1
        }
        let mut v: Vec<String> = Vec::new();
        unsafe { EnumSystemLocalesEx(Some(add), LOCALE_WINDOWS, &mut v as *mut _ as isize, std::ptr::null()) };
        v.iter().filter_map(|n| get(n)).collect()
    }
    #[cfg(not(windows))]
    vec![current()]
}
pub fn get(name: &str) -> Option<Rc<Culture>> {
    if name.is_empty() || name.eq_ignore_ascii_case("invariant") {
        return Some(invariant());
    }
    // The user's own culture keeps the changes made in the system settings.
    thread_local!(static USER: Rc<Culture> = load("").unwrap_or_else(invariant));
    USER.with(|u| if u.name.eq_ignore_ascii_case(name) { Some(u.clone()) } else { load(name) })
}

/// Loads a culture by name; the empty name is the user default.
#[cfg(windows)]
fn load(name: &str) -> Option<Rc<Culture>> {
    use windows_sys::Win32::Globalization::*;
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let ptr = if name.is_empty() { std::ptr::null() } else { wide.as_ptr() };
    if !name.is_empty() && unsafe { IsValidLocaleName(ptr) } == 0 {
        return None;
    }
    let info = |t: u32| -> String {
        let mut buf = [0u16; 256];
        let n = unsafe { GetLocaleInfoEx(ptr, t, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize])
    };
    let num = |t: u32| info(t).parse::<u32>().unwrap_or(0);
    let real = info(LOCALE_SNAME);
    let named = !name.is_empty();
    let (dates, numbers) = if named { (icu::dates(&real), icu::numbers(&real)) } else { (None, None) };
    let d = dates.unwrap_or_else(|| icu::Dates {
        short_date: info(LOCALE_SSHORTDATE),
        long_date: info(LOCALE_SLONGDATE),
        short_time: info(LOCALE_SSHORTTIME),
        long_time: info(LOCALE_STIMEFORMAT),
        month_day: info(LOCALE_SMONTHDAY),
        year_month: info(LOCALE_SYEARMONTH),
        am: info(LOCALE_S1159),
        pm: info(LOCALE_S2359),
    });
    let pick = |t: u32, list: &[&str]| list.get(num(t) as usize).unwrap_or(&list[0]).to_string();
    let n = numbers.unwrap_or_else(|| icu::Numbers {
        decimal: info(LOCALE_SDECIMAL),
        group: info(LOCALE_STHOUSAND),
        currency: info(LOCALE_SCURRENCY),
        digits: num(LOCALE_IDIGITS),
        currency_digits: num(LOCALE_ICURRDIGITS),
        group_sizes: info(LOCALE_SGROUPING).split(';').filter_map(|g| g.parse().ok()).filter(|g| *g > 0).collect(),
        currency_pos: pick(LOCALE_ICURRENCY, &["Cn", "nC", "C n", "n C"]),
        currency_neg: pick(
            LOCALE_INEGCURR,
            &["(Cn)", "-Cn", "C-n", "Cn-", "(nC)", "-nC", "n-C", "nC-", "-n C", "-C n", "n C-", "C n-", "C -n", "n- C", "(C n)", "(n C)"],
        ),
        percent_pos: pick(LOCALE_IPOSITIVEPERCENT, &["n %", "n%", "%n", "% n"]),
        percent_neg: pick(LOCALE_INEGATIVEPERCENT, &["-n %", "-n%", "-%n", "%-n", "%n-", "n-%", "n%-", "-% n", "n %-", "% n-", "% -n", "n- %"]),
    });
    let sep = |p: &str, or: &str| p.chars().find(|c| !c.is_alphanumeric() && *c != '\'').map_or(or.to_string(), |c| c.to_string());
    Some(Rc::new(Culture {
        name: real,
        display: info(LOCALE_SENGLISHDISPLAYNAME),
        local_display: info(LOCALE_SLOCALIZEDDISPLAYNAME),
        native_display: info(LOCALE_SNATIVEDISPLAYNAME),
        iso3: info(LOCALE_SISO639LANGNAME2),
        lcid: unsafe { LocaleNameToLCID(ptr, 0) },
        decimal: n.decimal,
        group: n.group,
        currency: n.currency,
        percent_digits: n.digits,
        digits: n.digits,
        currency_digits: n.currency_digits,
        group_sizes: n.group_sizes,
        currency_pos: n.currency_pos,
        currency_neg: n.currency_neg,
        percent_pos: n.percent_pos,
        percent_neg: n.percent_neg,
        list_sep: info(LOCALE_SLIST),
        date_sep: sep(&d.short_date, "/"),
        time_sep: sep(&d.long_time, ":"),
        short_date: d.short_date,
        long_date: d.long_date,
        short_time: d.short_time,
        long_time: d.long_time,
        month_day: d.month_day,
        year_month: d.year_month,
        am: d.am,
        pm: d.pm,
        first_day: (num(LOCALE_IFIRSTDAYOFWEEK) + 1) % 7,
        week_rule: num(LOCALE_IFIRSTWEEKOFYEAR),
        names: OnceCell::new(),
    }))
}

impl Culture {
    /// Day and month names, looked up when first needed.
    pub fn names(&self) -> &Names {
        self.names.get_or_init(|| icu::names(&self.name).unwrap_or_else(english_names))
    }
}

#[cfg(not(windows))]
fn load(name: &str) -> Option<Rc<Culture>> {
    let mut c = build_invariant();
    c.name = if name.is_empty() { "en-US".into() } else { name.into() };
    c.display = c.name.clone();
    c.currency = "$".into();
    Some(Rc::new(c))
}
