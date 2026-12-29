//! .NET composite formatting (`-f`) and `ToString(format)`.

use crate::culture::{current, Culture};
use crate::num;
use crate::value::Value;
use num_traits::{Signed, ToPrimitive};
use rust_decimal::Decimal;

/// `"{0,-10:N2}" -f ...`; `Err` carries the message for a malformed string.
pub fn composite(f: &str, args: &[Value], to_s: &mut dyn FnMut(&Value) -> String) -> Result<String, String> {
    let bad = || "Input string was not in a correct format.".to_string();
    // Everything that matters here is ASCII, so bytes will do.
    let c = f.as_bytes();
    let mut out = String::with_capacity(f.len() + 16);
    let mut culture = None;
    let mut i = 0;
    let digits = |i: &mut usize| {
        let st = *i;
        while c.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        f[st..*i].parse::<usize>().map_err(|_| bad())
    };
    let spaces = |i: &mut usize| {
        while c.get(*i) == Some(&b' ') {
            *i += 1;
        }
    };
    while i < c.len() {
        match c[i] {
            b @ (b'{' | b'}') if c.get(i + 1) == Some(&b) => {
                out.push(b as char);
                i += 2;
            }
            b'{' => {
                i += 1;
                let idx = digits(&mut i)?;
                spaces(&mut i);
                let (mut width, mut left) = (0, false);
                if c.get(i) == Some(&b',') {
                    i += 1;
                    spaces(&mut i);
                    left = c.get(i) == Some(&b'-');
                    i += left as usize;
                    width = digits(&mut i)?;
                    if width >= 1_000_000 {
                        return Err(bad());
                    }
                    spaces(&mut i);
                }
                let mut spec = "";
                if c.get(i) == Some(&b':') {
                    let st = i + 1;
                    i = c[st..].iter().position(|b| *b == b'}').map_or(c.len(), |n| st + n);
                    spec = &f[st..i];
                }
                if c.get(i) != Some(&b'}') {
                    return Err(bad());
                }
                i += 1;
                let v = args.get(idx).ok_or("Index (zero based) must be greater than or equal to zero and less than the size of the argument list.")?;
                let st = out.len();
                match (v, whole_spec(spec)) {
                    (Value::Str(s), _) => out.push_str(s),
                    (Value::Int(n), Some(min)) if *n >= 0 => {
                        use std::fmt::Write;
                        let _ = write!(out, "{n:0min$}");
                    }
                    _ => match format_value(v, spec, culture.get_or_insert_with(current)) {
                        Some(r) => out.push_str(&r?),
                        None => out.push_str(&to_s(v)),
                    },
                }
                if width > 0 {
                    let pad = width.saturating_sub(crate::text::utf16_len(&out[st..]));
                    let gap = std::iter::repeat_n(' ', pad);
                    if left {
                        out.extend(gap);
                    } else if pad > 0 {
                        out.insert_str(st, &gap.collect::<String>());
                    }
                }
            }
            b'}' => return Err(bad()),
            _ => {
                let n = c[i..].iter().position(|b| matches!(b, b'{' | b'}')).unwrap_or(c.len() - i);
                out.push_str(&f[i..i + n]);
                i += n;
            }
        }
    }
    Ok(out)
}

/// The least number of digits when a format asks for a plain whole number.
fn whole_spec(s: &str) -> Option<usize> {
    match s.as_bytes() {
        [] | [b'd' | b'D'] => Some(0),
        [b'd' | b'D', n] if n.is_ascii_digit() => Some((n - b'0') as usize),
        _ => None,
    }
}

/// Culture-aware rendering of formattable values; `None` for other types.
pub fn format_value(v: &Value, spec: &str, c: &Culture) -> Option<Result<String, String>> {
    Some(match v {
        Value::Date(d) => Ok(crate::datetime::format(d, if spec.is_empty() { "G" } else { spec }, c)),
        Value::Span(t) => Ok(crate::datetime::format_span(*t, spec)),
        Value::Enum(d, n) => Ok(match spec {
            "" | "g" | "G" | "f" | "F" => d.to_name(*n),
            "d" | "D" => n.to_string(),
            "x" | "X" => format!("{:08X}", *n as u32),
            _ => return Some(Err("Format string can be only \"G\", \"g\", \"X\", \"x\", \"F\", \"f\", \"D\" or \"d\".".into())),
        }),
        Value::Guid(g) => {
            let s = num::fmt_guid(g);
            Ok(match spec {
                "" | "D" | "d" => s,
                "N" | "n" => s.replace('-', ""),
                "B" | "b" => format!("{{{s}}}"),
                "P" | "p" => format!("({s})"),
                _ => return Some(Err("Format string can be only \"D\", \"d\", \"N\", \"n\", \"P\", \"p\", \"B\", \"b\", \"X\" or \"x\".".into())),
            })
        }
        v if v.is_number() => number(v, spec, c),
        _ => return None,
    })
}

/// Puts separators between groups of digits; the last size repeats.
fn group_by(int: &str, sep: &str, sizes: &[u32]) -> String {
    let (n, mut cuts) = (int.len(), Vec::new());
    let mut at = n;
    let mut size = sizes.iter();
    let mut cur = 0;
    loop {
        cur = size.next().map_or(cur, |s| *s as usize);
        if cur == 0 || at <= cur {
            break;
        }
        at -= cur;
        cuts.push(at);
    }
    let mut o = String::with_capacity(n + cuts.len() * sep.len());
    for (i, ch) in int.chars().enumerate() {
        if cuts.last() == Some(&i) {
            cuts.pop();
            o.push_str(sep);
        }
        o.push(ch);
    }
    o
}

/// Absolute value as plain decimal digits with `prec` fraction digits,
/// rounded half away from zero, plus the sign.
fn fixed(v: &Value, prec: usize) -> (bool, String) {
    match v {
        Value::Double(_) | Value::Single(_) => {
            let d = num::to_f64(v).unwrap_or(0.0);
            // Rounds the exact binary value; exact ties go to the even digit.
            let s = format!("{:.*}", prec, d.abs());
            let neg = d < 0.0 && s.bytes().any(|b| b.is_ascii_digit() && b != b'0');
            (neg, s)
        }
        Value::Decimal(d) => {
            let r = d.round_dp_with_strategy(prec as u32, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
            let s = r.abs().to_string();
            let (i, f) = s.split_once('.').unwrap_or((&s, ""));
            let mut o = i.to_string();
            if prec > 0 {
                o.push('.');
                o.push_str(&format!("{f:0<prec$}"));
            }
            (r.is_sign_negative() && !r.is_zero(), o)
        }
        v => {
            let b = num::to_big(v).unwrap_or_default();
            let mut o = b.abs().to_string();
            if prec > 0 {
                o.push('.');
                o.extend(std::iter::repeat_n('0', prec));
            }
            (b.is_negative(), o)
        }
    }
}

fn localize(s: &str, c: &Culture, grouped: bool) -> String {
    let (i, f) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
    let mut o = if grouped { group_by(i, &c.group, &c.group_sizes) } else { i.to_string() };
    if let Some(f) = f {
        o.push_str(&c.decimal);
        o.push_str(f);
    }
    o
}

fn number(v: &Value, spec: &str, c: &Culture) -> Result<String, String> {
    let bad = || Err("Format specifier was invalid.".to_string());
    if spec.is_empty() {
        let s = match v {
            Value::Double(d) => num::fmt_double(*d),
            Value::Single(d) => num::fmt_single(*d),
            v => v.to_string_lossy(),
        };
        return Ok(if c.decimal == "." { s } else { s.replace('.', &c.decimal) });
    }
    let mut it = spec.chars();
    let k = it.next().unwrap();
    let rest = it.as_str();
    if !k.is_ascii_alphabetic() || !rest.bytes().all(|b| b.is_ascii_digit()) || rest.len() > 3 {
        return Ok(custom(v, spec, c));
    }
    let prec: Option<usize> = rest.parse().ok();
    let sign = |neg: bool| if neg { "-" } else { "" };
    Ok(match k {
        'n' | 'N' => {
            let (neg, s) = fixed(v, prec.unwrap_or(c.digits as usize));
            format!("{}{}", sign(neg), localize(&s, c, true))
        }
        'f' | 'F' => {
            let (neg, s) = fixed(v, prec.unwrap_or(c.digits as usize));
            format!("{}{}", sign(neg), localize(&s, c, false))
        }
        'c' | 'C' => {
            let (neg, s) = fixed(v, prec.unwrap_or(c.currency_digits as usize));
            let n = localize(&s, c, true);
            let p = if neg { &c.currency_neg } else { &c.currency_pos };
            p.replace('n', &n).replace('C', &c.currency)
        }
        'p' | 'P' => {
            let hundred = Decimal::from(100);
            let scaled = match v {
                Value::Double(d) => num::shown_decimal(v).and_then(|x| x.checked_mul(hundred)).map_or(Value::Double(d * 100.0), Value::Decimal),
                v => num::shown_decimal(v).and_then(|x| x.checked_mul(hundred)).map_or(Value::Double(num::to_f64(v).unwrap_or(0.0) * 100.0), Value::Decimal),
            };
            let (neg, s) = fixed(&scaled, prec.unwrap_or(c.percent_digits as usize));
            let n = localize(&s, c, true);
            if neg { &c.percent_neg } else { &c.percent_pos }.replace('n', &n)
        }
        'd' | 'D' => {
            if !v.is_integer() && !matches!(v, Value::Big(_)) {
                return bad();
            }
            let (neg, s) = fixed(v, 0);
            format!("{}{s:0>w$}", sign(neg), w = prec.unwrap_or(0))
        }
        'x' | 'X' | 'b' | 'B' => {
            let (n, bits) = match v {
                Value::Byte(n) => (*n as u64, 8),
                Value::SByte(n) => (*n as u8 as u64, 8),
                Value::Short(n) => (*n as u16 as u64, 16),
                Value::UShort(n) => (*n as u64, 16),
                Value::Int(n) => (*n as u32 as u64, 32),
                Value::UInt(n) => (*n as u64, 32),
                Value::Long(n) => (*n as u64, 64),
                Value::ULong(n) => (*n, 64),
                Value::Big(b) => {
                    let s = if b.is_negative() {
                        let w = (b.bits() / 8 + 1) as usize;
                        let m = num_bigint::BigInt::from(1) << (w * 8);
                        format!("{:x}", m + &**b)
                    } else {
                        let s = format!("{:x}", **b);
                        if s.as_bytes()[0] > b'7' {
                            format!("0{s}")
                        } else {
                            s
                        }
                    };
                    let s = format!("{s:0>w$}", w = prec.unwrap_or(0));
                    return Ok(if k == 'X' { s.to_uppercase() } else { s });
                }
                _ => return bad(),
            };
            let _ = bits;
            let w = prec.unwrap_or(0);
            match k {
                'x' => format!("{n:0>w$x}"),
                'X' => format!("{n:0>w$X}"),
                _ => format!("{n:0>w$b}"),
            }
        }
        'e' | 'E' => {
            let d = num::to_f64(v).unwrap_or(0.0);
            exp_form(d, prec.unwrap_or(6), k, 3, c)
        }
        'g' | 'G' => match prec {
            None | Some(0) => return number(v, "", c),
            Some(p) => {
                let d = num::to_f64(v).unwrap_or(0.0);
                if d == 0.0 {
                    return Ok("0".into());
                }
                let e = format!("{:.*e}", p - 1, d);
                let (m, x) = e.split_once('e').unwrap();
                let x: i32 = x.parse().unwrap();
                let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
                if x >= p as i32 || x <= -5 {
                    format!("{}{}{}{:02}", trim(m), k.to_string().replace('g', "e").replace('G', "E"), if x < 0 { '-' } else { '+' }, x.abs())
                } else {
                    trim(&format!("{:.*}", (p as i32 - 1 - x).max(0) as usize, d))
                }
                .replace('.', &c.decimal)
            }
        },
        'r' | 'R' => return number(v, "", c),
        _ => return bad(),
    })
}

fn exp_form(d: f64, prec: usize, k: char, min_exp: usize, c: &Culture) -> String {
    let s = format!("{:.*e}", prec, d);
    let (m, x) = s.split_once('e').unwrap();
    let x: i32 = x.parse().unwrap();
    format!("{}{k}{}{:0w$}", m.replace('.', &c.decimal), if x < 0 { '-' } else { '+' }, x.abs(), w = min_exp)
}

/// Custom numeric format such as `#,##0.00`, `000`, `0.0%` with sections.
fn custom(v: &Value, spec: &str, c: &Culture) -> String {
    let mut sections: Vec<String> = vec![String::new()];
    let mut quote = None;
    let mut esc = false;
    for ch in spec.chars() {
        if esc {
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == ';' {
            sections.push(String::new());
            continue;
        }
        sections.last_mut().unwrap().push(ch);
    }
    let d = num::to_f64(v).unwrap_or(0.0);
    let (sec, strip_sign) = if d < 0.0 && sections.len() > 1 && !sections[1].is_empty() {
        (&sections[1], true)
    } else if d == 0.0 && sections.len() > 2 {
        (&sections[2], false)
    } else {
        (&sections[0], false)
    };
    // Tokenize into placeholders and literals.
    enum T {
        Zero,
        Hash,
        Dot,
        Lit(String),
        Exp(String, usize),
    }
    let ch: Vec<char> = sec.chars().collect();
    let mut toks = Vec::new();
    let (mut int_p, mut frac_p, mut int_zero, mut dot) = (0usize, 0usize, 0usize, false);
    let (mut grouped, mut scale, mut pending_commas) = (false, 0i32, 0);
    let mut frac_min = 0;
    let mut exp = false;
    let mut i = 0;
    while i < ch.len() {
        match ch[i] {
            '0' | '#' => {
                if pending_commas > 0 && !dot {
                    grouped = true;
                    pending_commas = 0;
                }
                if dot {
                    frac_p += 1;
                    if ch[i] == '0' {
                        frac_min = frac_p;
                    }
                } else {
                    int_p += 1;
                    if ch[i] == '0' || int_zero > 0 {
                        int_zero += 1;
                    }
                }
                toks.push(if ch[i] == '0' { T::Zero } else { T::Hash });
            }
            '.' if !dot => {
                dot = true;
                scale -= 3 * pending_commas;
                pending_commas = 0;
                toks.push(T::Dot);
            }
            ',' => {
                if int_p > 0 && !dot {
                    pending_commas += 1
                }
            }
            '%' => {
                scale += 2;
                toks.push(T::Lit("%".into()));
            }
            '‰' => {
                scale += 3;
                toks.push(T::Lit("‰".into()));
            }
            'e' | 'E' if matches!(ch.get(i + 1), Some('0' | '+' | '-')) => {
                let mut j = i + 1;
                let mut head = ch[i].to_string();
                if matches!(ch[j], '+' | '-') {
                    head.push(ch[j]);
                    j += 1;
                }
                let st = j;
                while ch.get(j) == Some(&'0') {
                    j += 1;
                }
                exp = true;
                toks.push(T::Exp(head, j - st));
                i = j;
                continue;
            }
            '\\' => {
                i += 1;
                if let Some(x) = ch.get(i) {
                    toks.push(T::Lit(x.to_string()));
                }
            }
            q @ ('\'' | '"') => {
                let mut s = String::new();
                i += 1;
                while i < ch.len() && ch[i] != q {
                    s.push(ch[i]);
                    i += 1;
                }
                toks.push(T::Lit(s));
            }
            x => toks.push(T::Lit(x.to_string())),
        }
        i += 1;
    }
    scale -= 3 * pending_commas;
    let mut exp10 = 0i32;
    let scaled = if exp && d != 0.0 {
        exp10 = d.abs().log10().floor() as i32 - (int_p as i32 - 1).max(0);
        Value::Double(d / 10f64.powi(exp10))
    } else if scale == 0 {
        v.clone()
    } else {
        num::shown_decimal(v)
            .and_then(|x| {
                let p = Decimal::from(10i64.pow(scale.unsigned_abs()));
                if scale > 0 {
                    x.checked_mul(p)
                } else {
                    x.checked_div(p)
                }
            })
            .map_or(Value::Double(d * 10f64.powi(scale)), Value::Decimal)
    };
    // Pictures work on the 15 digits a double shows.
    let scaled = match &scaled {
        Value::Double(_) | Value::Single(_) => num::shown_decimal(&scaled).map_or(scaled, Value::Decimal),
        _ => scaled,
    };
    let (neg, s) = fixed(&scaled, frac_p);
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let int = int.trim_start_matches('0');
    let int = format!("{int:0>int_zero$}");
    let mut frac = frac.to_string();
    while frac.len() > frac_min && frac.ends_with('0') {
        frac.pop();
    }
    let int_chars: Vec<char> = int.chars().collect();
    let mut out = String::new();
    if neg && !strip_sign {
        out.push('-');
    }
    let total = int_chars.len();
    let mut written = 0;
    let mut slot = 0;
    let mut in_frac = false;
    let mut fi = frac.chars();
    let push_digit = |out: &mut String, written: &mut usize| {
        if *written > 0 && grouped && (total - *written) % 3 == 0 {
            out.push_str(&c.group);
        }
        out.push(int_chars[*written]);
        *written += 1;
    };
    for t in &toks {
        match t {
            T::Zero | T::Hash if !in_frac => {
                slot += 1;
                // The first slot absorbs surplus digits; later ones map one to one.
                let remaining_slots = int_p - slot;
                while written < total && total - written > remaining_slots {
                    push_digit(&mut out, &mut written);
                }
            }
            T::Zero | T::Hash => out.extend(fi.next()),
            T::Dot => {
                if int_p == 0 {
                    while written < total {
                        push_digit(&mut out, &mut written);
                    }
                }
                in_frac = true;
                if !frac.is_empty() {
                    out.push_str(&c.decimal);
                }
            }
            T::Lit(s) => out.push_str(s),
            T::Exp(h, w) => {
                out.push(h.chars().next().unwrap());
                if exp10 < 0 {
                    out.push('-');
                } else if h.contains('+') {
                    out.push('+');
                }
                out.push_str(&format!("{:0w$}", exp10.abs(), w = *w));
            }
        }
    }
    out
}

pub fn to_i128(v: &Value) -> Option<i128> {
    num::to_big(v)?.to_i128()
}
