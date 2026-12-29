//! Wildcards, regular expressions and linguistic string comparison.

use crate::value::fold;
use fancy_regex::Regex;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;

/// Collation position of an ASCII character: blanks, punctuation, digits, letters.
const fn ascii_weights() -> [u8; 128] {
    let order = b"\t\n\x0b\x0c\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789";
    let mut t = [0u8; 128];
    let mut i = 0;
    while i < order.len() {
        t[order[i] as usize] = i as u8 + 1;
        i += 1;
    }
    let mut c = 0;
    while c < 26 {
        t[b'a' as usize + c] = 80 + c as u8;
        t[b'A' as usize + c] = 80 + c as u8;
        c += 1;
    }
    t
}
static WEIGHT: [u8; 128] = ascii_weights();

/// Base letter and accent rank for the Latin ranges.
fn decompose(c: char) -> (char, u8) {
    let b = match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' | 'À'..='Å' | 'Ā' | 'Ă' | 'Ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => 'c',
        'ď' | 'đ' | 'Ď' | 'Đ' => 'd',
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È'..='Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => 'g',
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì'..='Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => 'i',
        'ł' | 'ĺ' | 'ļ' | 'ľ' | 'Ł' | 'Ĺ' | 'Ļ' | 'Ľ' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò'..='Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => 's',
        'ţ' | 'ť' | 'Ţ' | 'Ť' => 't',
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù'..='Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'u',
        'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => 'z',
        _ => return (c, 0),
    };
    (b, (fold(c) as u32 % 251 + 1) as u8)
}

fn weight(c: char) -> u32 {
    if c.is_ascii() {
        return WEIGHT[c as usize] as u32;
    }
    let (b, a) = decompose(c);
    if a > 0 {
        WEIGHT[b as usize] as u32
    } else {
        256 + fold(c) as u32
    }
}

/// Culture-style comparison: alphabetical first, then accents, then case
/// (lowercase before uppercase) unless `ci` is set.
pub fn compare(a: &str, b: &str, ci: bool) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    if a.is_ascii() && b.is_ascii() {
        let (x, y) = (a.as_bytes(), b.as_bytes());
        for i in 0..x.len().min(y.len()) {
            let o = WEIGHT[x[i] as usize].cmp(&WEIGHT[y[i] as usize]);
            if o != Ordering::Equal {
                return o;
            }
        }
        let o = x.len().cmp(&y.len());
        if o != Ordering::Equal || ci {
            return o;
        }
        for i in 0..x.len() {
            if x[i] != y[i] {
                // Same letter, different case: ASCII lowercase is larger.
                return y[i].cmp(&x[i]);
            }
        }
        return Ordering::Equal;
    }
    let o = a.chars().map(weight).cmp(b.chars().map(weight));
    if o != Ordering::Equal {
        return o;
    }
    let o = a.chars().map(|c| decompose(c).1).cmp(b.chars().map(|c| decompose(c).1));
    if o != Ordering::Equal || ci {
        return o;
    }
    b.cmp(a)
}

/// Compiled wildcard pattern: `*`, `?`, `[a-z]`, backtick escapes.
pub struct Wildcard {
    toks: Vec<W>,
    ci: bool,
    /// Fast path for patterns without special characters.
    lit: Option<String>,
}
enum W {
    Any,
    One,
    Ch(char),
    Set(Vec<(char, char)>),
}

impl Wildcard {
    pub fn new(p: &str, ci: bool) -> Self {
        let c: Vec<char> = p.chars().collect();
        let mut toks = Vec::with_capacity(c.len());
        let mut i = 0;
        let mut special = false;
        while i < c.len() {
            match c[i] {
                '*' => {
                    special = true;
                    if !matches!(toks.last(), Some(W::Any)) {
                        toks.push(W::Any);
                    }
                }
                '?' => {
                    special = true;
                    toks.push(W::One)
                }
                '`' if i + 1 < c.len() => {
                    i += 1;
                    toks.push(W::Ch(c[i]));
                }
                '[' => match c[i + 1..].iter().position(|x| *x == ']') {
                    Some(n) if n > 0 => {
                        special = true;
                        let s = &c[i + 1..i + 1 + n];
                        let mut set = Vec::new();
                        let mut j = 0;
                        while j < s.len() {
                            if s[j] == '`' && j + 1 < s.len() {
                                j += 1;
                            }
                            if j + 2 < s.len() && s[j + 1] == '-' {
                                set.push((s[j], s[j + 2]));
                                j += 3;
                            } else {
                                set.push((s[j], s[j]));
                                j += 1;
                            }
                        }
                        toks.push(W::Set(set));
                        i += n + 1;
                    }
                    _ => toks.push(W::Ch('[')),
                },
                x => toks.push(W::Ch(x)),
            }
            i += 1;
        }
        let lit = (!special).then(|| toks.iter().map(|t| if let W::Ch(c) = t { *c } else { ' ' }).collect());
        if ci {
            for t in &mut toks {
                if let W::Ch(c) = t {
                    *c = fold(*c);
                }
            }
        }
        Wildcard { toks, ci, lit }
    }

    pub fn has_wildcards(p: &str) -> bool {
        let mut esc = false;
        for c in p.chars() {
            if esc {
                esc = false;
            } else if c == '`' {
                esc = true;
            } else if matches!(c, '*' | '?' | '[') {
                return true;
            }
        }
        false
    }

    pub fn is_match(&self, s: &str) -> bool {
        if let Some(l) = &self.lit {
            return if self.ci { crate::value::eq_ci(l, s) } else { l == s };
        }
        if let [W::Any] = self.toks.as_slice() {
            return true;
        }
        let c: Vec<char> = if self.ci { s.chars().map(fold).collect() } else { s.chars().collect() };
        let (mut t, mut i) = (0, 0);
        let mut star: Option<(usize, usize)> = None;
        loop {
            if t < self.toks.len() {
                match &self.toks[t] {
                    W::Any => {
                        star = Some((t, i));
                        t += 1;
                        continue;
                    }
                    x if i < c.len() && self.one(x, c[i]) => {
                        t += 1;
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
            } else if i == c.len() {
                return true;
            }
            match star {
                Some((st, si)) if si < c.len() => {
                    star = Some((st, si + 1));
                    t = st + 1;
                    i = si + 1;
                }
                _ => return false,
            }
        }
    }
    fn one(&self, t: &W, c: char) -> bool {
        match t {
            W::One | W::Any => true,
            W::Ch(x) => *x == c,
            W::Set(s) => s.iter().any(|(a, b)| {
                (*a..=*b).contains(&c) || self.ci && ((*a..=*b).contains(&c.to_ascii_uppercase()) || (fold(*a)..=fold(*b)).contains(&c))
            }),
        }
    }
}

pub fn wild_match(p: &str, s: &str) -> bool {
    Wildcard::new(p, true).is_match(s)
}

pub fn wildcard_escape(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']') {
            o.push('`');
        }
        o.push(c);
    }
    o
}

thread_local! {
    static CACHE: RefCell<FxHashMap<(Rc<str>, u32), Rc<Regex>>> = RefCell::default();
}

/// `RegexOptions` bits understood by `regex`.
pub const RX_IGNORECASE: u32 = 1;
pub const RX_MULTILINE: u32 = 2;
pub const RX_EXPLICIT: u32 = 4;
pub const RX_SINGLELINE: u32 = 16;
pub const RX_VERBOSE: u32 = 32;
/// Internal: `$` must also match before a trailing newline.
const RX_NL: u32 = 1 << 30;

/// Compiles for a given subject. .NET lets `$` match before a final newline,
/// which needs a look-ahead; only pay for it when the subject ends in one.
pub fn regex_for(p: &str, opts: u32, subject: &str) -> Result<Rc<Regex>, String> {
    let nl = subject.ends_with('\n') && p.contains('$') && opts & RX_MULTILINE == 0;
    regex(p, if nl { opts | RX_NL } else { opts })
}

/// The error for a pattern that does not parse.
pub fn bad_regex<T>(m: String) -> crate::value::R<T> {
    const T: &str = "System.Text.RegularExpressions.RegexParseException";
    crate::error::throw(T, m, T, "OperationStopped", crate::value::Value::Null)
}

/// Finds what is wrong with a pattern and words it the way .NET does.
fn complain(p: &str) -> Option<String> {
    let c: Vec<char> = p.chars().collect();
    let at = |n: usize, what: &str| Some(format!("Invalid pattern '{p}' at offset {n}. {what}"));
    let quant = |i: usize| -> Option<(usize, Option<(u64, u64)>)> {
        match c.get(i)? {
            '*' | '+' | '?' => Some((i + 1, None)),
            '{' => {
                let end = i + c[i..].iter().position(|x| *x == '}')?;
                let t: String = c[i + 1..end].iter().collect();
                let (a, b) = t.split_once(',').map_or((&*t, None), |(a, b)| (a, Some(b)));
                let a: u64 = a.parse().ok()?;
                let b = match b {
                    None => a,
                    Some("") => u64::MAX,
                    Some(b) => b.parse().ok()?,
                };
                Some((end + 1, Some((a, b))))
            }
            _ => None,
        }
    };
    let (mut i, mut open) = (0, 0usize);
    // Whether something precedes that a quantifier can repeat.
    let mut item = false;
    while i < c.len() {
        match c[i] {
            '\\' => {
                let Some(n) = c.get(i + 1) else { return at(i + 1, "Illegal \\ at end of pattern.") };
                let digits = match n {
                    'x' => 2,
                    'u' => 4,
                    _ => 0,
                };
                i += 2;
                if digits > 0 && c.len() - i < digits {
                    return at(i, "Insufficient or invalid hexadecimal digits.");
                }
                item = true;
            }
            '[' => {
                let mut k = i + 1;
                if c.get(k) == Some(&'^') {
                    k += 1;
                }
                let first = k;
                let mut closed = false;
                while k < c.len() {
                    match c[k] {
                        ']' if k > first => {
                            closed = true;
                            break;
                        }
                        '\\' => k += 1,
                        '-' if k > first && c.get(k + 1).is_some_and(|x| *x != ']' && *x != '[' && *x != '\\') && c[k - 1] > c[k + 1] && c.get(k.wrapping_sub(2)) != Some(&'\\') => {
                            return at(k + 2, "[x-y] range in reverse order.");
                        }
                        _ => {}
                    }
                    k += 1;
                }
                if !closed {
                    return at(c.len(), "Unterminated [] set.");
                }
                i = k + 1;
                item = true;
            }
            '(' => {
                open += 1;
                i += 1;
                item = false;
                if c.get(i) == Some(&'?') {
                    let rest: String = c[i + 1..].iter().collect();
                    let known = [":", "=", "!", ">", "<=", "<!", "#", "("].iter().any(|k| rest.starts_with(k));
                    let named = rest.starts_with(['<', '\'']);
                    let flags = rest.chars().take_while(|x| "imnsx-+IMNSX".contains(*x)).count();
                    if named && !known {
                        let name = rest[1..].chars().next();
                        if name.is_some_and(|n| n.is_ascii_digit()) && rest[1..].chars().take_while(|x| x.is_alphanumeric()).any(|x| !x.is_ascii_digit()) {
                            return at(i + 3, "Invalid group name: Group names must begin with a word character.");
                        }
                        if !rest[1..].contains(['>', '\'']) {
                            return at(c.len(), "Unrecognized grouping construct.");
                        }
                    } else if !known && !matches!(rest.chars().nth(flags), Some(')' | ':')) {
                        return at(i + 1 + (flags + 1).min(rest.chars().count()), "Unrecognized grouping construct.");
                    }
                    i += 2;
                    // Skip the marker, so that `?` is not taken for a quantifier.
                    while i < c.len() && matches!(c[i], '=' | '!' | '<' | ':') {
                        i += 1;
                    }
                }
            }
            ')' => {
                if open == 0 {
                    return at(i + 1, "Too many )'s.");
                }
                open -= 1;
                i += 1;
                item = true;
            }
            '|' | '^' => {
                i += 1;
                item = c[i - 1] == '^';
            }
            x => match quant(i) {
                Some((_, _)) if !item => return at(i + 1, &format!("Quantifier '{x}' following nothing.")),
                Some((end, range)) => {
                    if range.is_some_and(|(a, b)| a > b) {
                        return at(end, "Illegal {x,y} with x > y.");
                    }
                    i = end;
                    if c.get(i) == Some(&'?') {
                        i += 1;
                    }
                    if quant(i).is_some() {
                        return at(i + 1, &format!("Nested quantifier '{}'.", c[i]));
                    }
                }
                None => {
                    i += 1;
                    item = true;
                }
            },
        }
    }
    if open > 0 {
        return at(c.len(), "Not enough )'s.");
    }
    None
}

/// Compiles (and caches) a .NET-flavoured pattern.
pub fn regex(p: &str, opts: u32) -> Result<Rc<Regex>, String> {
    let key = (Rc::<str>::from(p), opts);
    if let Some(r) = CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(r);
    }
    let mut flags = String::new();
    for (bit, f) in [(RX_IGNORECASE, 'i'), (RX_MULTILINE, 'm'), (RX_SINGLELINE, 's'), (RX_VERBOSE, 'x')] {
        if opts & bit != 0 {
            flags.push(f);
        }
    }
    let body = translate(p, opts & RX_NL == 0);
    let full = if flags.is_empty() { body } else { format!("(?{flags}){body}") };
    let r = fancy_regex::RegexBuilder::new(&full)
        .backtrack_limit(10_000_000)
        .build()
        .map_err(|e| complain(p).unwrap_or_else(|| format!("Invalid pattern '{p}'. {e}")))?;
    let r = Rc::new(r);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 512 {
            c.clear();
        }
        c.insert(key, r.clone());
    });
    Ok(r)
}

/// Adjusts .NET syntax that the regex engine spells differently.
fn translate(p: &str, plain_dollar: bool) -> String {
    let c: Vec<char> = p.chars().collect();
    let mut o = String::with_capacity(p.len() + 8);
    let mut i = 0;
    let mut in_set = false;
    while i < c.len() {
        match c[i] {
            '\\' if i + 1 < c.len() => {
                match c[i + 1] {
                    // `\Z` allows a trailing newline.
                    'Z' => o.push_str(r"(?=\n?\z)"),
                    'e' => o.push_str(r"\x1b"),
                    'u' if i + 5 < c.len() => {
                        o.push_str(r"\x{");
                        o.extend(&c[i + 2..i + 6]);
                        o.push('}');
                        i += 4;
                    }
                    // Escaped punctuation that needs no escape is an error here.
                    x if !x.is_ascii_alphanumeric() && !r"\.+*?()|[]{}^$#&-~/ ".contains(x) => o.push(x),
                    ' ' if !in_set => o.push_str(r"\x20"),
                    '/' => o.push('/'),
                    x => {
                        o.push('\\');
                        o.push(x);
                    }
                }
                i += 2;
                continue;
            }
            '[' if !in_set => {
                in_set = true;
                o.push('[');
                if c.get(i + 1) == Some(&'^') {
                    o.push('^');
                    i += 1;
                }
                if c.get(i + 1) == Some(&']') {
                    o.push_str(r"\]");
                    i += 1;
                }
            }
            // A `[` inside a set is literal in .NET.
            '[' if in_set && c.get(i + 1) != Some(&':') => o.push_str(r"\["),
            '&' | '~' if in_set && c.get(i + 1) == Some(&c[i]) => {
                o.push('\\');
                o.push(c[i]);
            }
            ']' if in_set => {
                in_set = false;
                o.push(']');
            }
            '(' if !in_set && c.get(i + 1) == Some(&'?') && c.get(i + 2) == Some(&'<') && !matches!(c.get(i + 3), Some('=' | '!')) => {
                o.push_str("(?P<");
                i += 3;
                continue;
            }
            '(' if !in_set && c.get(i + 1) == Some(&'?') && c.get(i + 2) == Some(&'\'') => {
                o.push_str("(?P<");
                i += 3;
                while i < c.len() && c[i] != '\'' {
                    o.push(c[i]);
                    i += 1;
                }
                o.push('>');
            }
            // `$` matches before a final newline too.
            '$' if !in_set && !plain_dollar => o.push_str(r"(?=\n?\z)"),
            x => o.push(x),
        }
        i += 1;
    }
    o
}

/// Expands `$1`, `${name}`, `$&`, `` $` ``, `$'` and `$$` in a replacement.
pub fn expand(rep: &str, caps: &fancy_regex::Captures, text: &str, out: &mut String) {
    let c: Vec<char> = rep.chars().collect();
    let mut i = 0;
    let whole = caps.get(0).unwrap();
    while i < c.len() {
        if c[i] != '$' || i + 1 >= c.len() {
            out.push(c[i]);
            i += 1;
            continue;
        }
        match c[i + 1] {
            '$' => {
                out.push('$');
                i += 2;
            }
            '&' => {
                out.push_str(whole.as_str());
                i += 2;
            }
            '`' => {
                out.push_str(&text[..whole.start()]);
                i += 2;
            }
            '\'' => {
                out.push_str(&text[whole.end()..]);
                i += 2;
            }
            d if d.is_ascii_digit() => {
                let mut j = i + 1;
                while j < c.len() && c[j].is_ascii_digit() {
                    j += 1;
                }
                // Longest group number that exists.
                let mut k = j;
                loop {
                    let n: usize = c[i + 1..k].iter().collect::<String>().parse().unwrap_or(usize::MAX);
                    if n < caps.len() {
                        out.push_str(caps.get(n).map_or("", |m| m.as_str()));
                        i = k;
                        break;
                    }
                    k -= 1;
                    if k == i + 1 {
                        out.push('$');
                        i += 1;
                        break;
                    }
                }
            }
            '{' => {
                let end = c[i..].iter().position(|x| *x == '}').map(|n| n + i);
                let name: String = end.map(|e| c[i + 2..e].iter().collect()).unwrap_or_default();
                let m = match name.parse::<usize>() {
                    Ok(n) if n < caps.len() => Some(caps.get(n)),
                    Ok(_) => None,
                    Err(_) if !name.is_empty() => caps.name(&name).map(Some),
                    Err(_) => None,
                };
                match (m, end) {
                    (Some(m), Some(e)) => {
                        out.push_str(m.map_or("", |m| m.as_str()));
                        i = e + 1;
                    }
                    _ => {
                        out.push('$');
                        i += 1;
                    }
                }
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
}

pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    }
}

/// Substring by UTF-16 offsets, the unit .NET strings use.
pub fn utf16_slice(s: &str, start: usize, len: usize) -> Option<String> {
    if s.is_ascii() {
        return s.get(start..start.checked_add(len)?).map(String::from);
    }
    let u: Vec<u16> = s.encode_utf16().collect();
    u.get(start..start.checked_add(len)?).map(String::from_utf16_lossy)
}

/// UTF-16 offset of a byte offset.
pub fn utf16_offset(s: &str, byte: usize) -> usize {
    utf16_len(&s[..byte])
}
