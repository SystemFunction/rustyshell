//! Number parsing and .NET-compatible number rendering.

use crate::value::Value;
use num_bigint::BigInt;
use num_traits::ToPrimitive;
use rust_decimal::Decimal;
use std::rc::Rc;

/// Shortest round-trip form with .NET's switch to scientific notation.
pub fn fmt_double(d: f64) -> String {
    if d.is_nan() {
        return "NaN".into();
    }
    if d.is_infinite() {
        return if d > 0.0 { "∞" } else { "-∞" }.into();
    }
    sci_or_plain(&format!("{:e}", d), d == 0.0 && d.is_sign_negative(), 17)
}

/// Text PowerShell shows for a double: at most 15 significant digits.
pub fn show_double(d: f64) -> String {
    if d == 0.0 || !d.is_finite() {
        return fmt_double(d);
    }
    short(&format!("{d:.14e}"), 15)
}
/// Same for a single, with 7 digits.
pub fn show_single(d: f32) -> String {
    if d == 0.0 || !d.is_finite() {
        return fmt_single(d);
    }
    short(&format!("{d:.6e}"), 7)
}
/// Drops trailing zeros of the mantissa before laying out the digits.
fn short(s: &str, limit: i32) -> String {
    let (m, e) = s.split_once('e').unwrap();
    let m = m.trim_end_matches('0').trim_end_matches('.');
    sci_or_plain(&format!("{m}e{e}"), false, limit)
}

/// Exact decimal value of a double, cut to the 28 digits a decimal holds.
fn exact_decimal(f: f64) -> Option<Decimal> {
    if !f.is_finite() || f.abs() >= 7.9228162514264337e28 {
        return None;
    }
    if f == 0.0 {
        return Some(Decimal::ZERO);
    }
    // Number of fractional digits of the exact value.
    let bits = f.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i32;
    let m = (bits & ((1 << 52) - 1)) | if e == 0 { 0 } else { 1 << 52 };
    let need = (1075 - e.max(1) - m.trailing_zeros() as i32).max(0) as usize;
    for scale in (0..=need.min(28)).rev() {
        let s = format!("{f:.scale$}");
        let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        let n: i128 = digits.parse().ok()?;
        if n < 1 << 96 {
            return Decimal::try_from_i128_with_scale(if f < 0.0 { -n } else { n }, scale as u32).ok();
        }
    }
    None
}

/// Decimal with the digits a double shows; used for picture formats.
pub fn shown_decimal(v: &Value) -> Option<Decimal> {
    match v {
        Value::Double(f) => {
            let d = Decimal::from_scientific(&format!("{f:e}")).ok()?;
            Some(d.round_sf(15).unwrap_or(d).normalize())
        }
        Value::Single(f) => Some(Decimal::from_f32_retain(*f)?.round_sf(7)?.normalize()),
        v => to_decimal(v),
    }
}

pub fn fmt_single(d: f32) -> String {
    if d.is_nan() || d.is_infinite() {
        return fmt_double(d as f64);
    }
    sci_or_plain(&format!("{:e}", d), d == 0.0 && d.is_sign_negative(), 9)
}

fn sci_or_plain(s: &str, neg_zero: bool, limit: i32) -> String {
    if neg_zero {
        return "-0".into();
    }
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let (sign, mant) = match mant.strip_prefix('-') {
        Some(m) => ("-", m),
        None => ("", mant),
    };
    if exp >= limit || exp <= -5 {
        return format!("{sign}{mant}E{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let mut out = String::from(sign);
    if exp < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-exp - 1) as usize));
        out.push_str(&digits);
    } else {
        let int = exp as usize + 1;
        if digits.len() <= int {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', int - digits.len()));
        } else {
            out.push_str(&digits[..int]);
            out.push('.');
            out.push_str(&digits[int..]);
        }
    }
    out
}

pub fn fmt_guid(g: &[u8; 16]) -> String {
    let h: String = g.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub fn parse_guid(s: &str) -> Option<[u8; 16]> {
    let s = s.trim().trim_start_matches(['{', '(']).trim_end_matches(['}', ')']);
    let h: String = s.chars().filter(|c| *c != '-').collect();
    if h.len() != 32 || !h.is_ascii() || !(s.len() == 32 || s.len() == 36) {
        return None;
    }
    let mut g = [0u8; 16];
    for i in 0..16 {
        g[i] = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(g)
}

fn multiplier(s: &str) -> (&str, i64) {
    if s.len() > 2 && s.is_ascii() {
        let (head, tail) = s.split_at(s.len() - 2);
        let m = match tail.to_ascii_lowercase().as_str() {
            "kb" => 1 << 10,
            "mb" => 1 << 20,
            "gb" => 1 << 30,
            "tb" => 1i64 << 40,
            "pb" => 1i64 << 50,
            _ => return (s, 1),
        };
        return (head, m);
    }
    (s, 1)
}

/// Parses a PowerShell number token: `10`, `0xff`, `0b101`, `1.5e3`, `10kb`,
/// and the type suffixes `l d u ul y uy s us n`.
pub fn parse_literal(tok: &str) -> Option<Value> {
    let first = tok.bytes().find(|b| !matches!(b, b'+' | b'-'))?;
    if !(first.is_ascii_digit() || first == b'.') || !tok.is_ascii() {
        return None;
    }
    let (neg, body) = match tok.as_bytes()[0] {
        b'-' => (true, &tok[1..]),
        b'+' => (false, &tok[1..]),
        _ => (false, tok),
    };
    // Plain small integers are by far the most common case.
    if body.len() <= 9 && body.bytes().all(|b| b.is_ascii_digit()) {
        let v: i32 = body.parse().ok()?;
        return Some(Value::Int(if neg { -v } else { v }));
    }
    let (num, mult) = multiplier(body);
    let lower = num.to_ascii_lowercase();
    let radix = if lower.starts_with("0x") {
        16
    } else if lower.starts_with("0b") {
        2
    } else {
        10
    };
    let (digits, suffix) = split_suffix(&lower, radix);
    if radix != 10 {
        let d = &digits[2..];
        if d.is_empty() || !d.bytes().all(|b| (b as char).is_digit(radix)) {
            return None;
        }
        let big = BigInt::parse_bytes(d.as_bytes(), radix)?;
        // Hex literals wrap into the signed type of their width.
        let bits = d.len() * if radix == 16 { 4 } else { 1 };
        let v = match suffix {
            "" if bits <= 32 => BigInt::from(big.to_u32()? as i32),
            "" | "l" if bits <= 64 => BigInt::from(big.to_u64()? as i64),
            _ => big,
        };
        return int_with_suffix(v * mult * if neg { -1 } else { 1 }, suffix);
    }
    let is_real = digits.contains(['.', 'e']);
    if suffix == "d" {
        let dec = if digits.contains('e') { Decimal::from_scientific(digits).ok()? } else { digits.trim_end_matches('.').parse::<Decimal>().ok()? };
        let r = dec.checked_mul(Decimal::from(mult))?;
        return Some(Value::Decimal(if neg { -r } else { r }));
    }
    if is_real {
        if digits.bytes().filter(|b| *b == b'.').count() > 1 {
            return None;
        }
        let d: f64 = parse_f64(digits)?;
        let d = d * mult as f64 * if neg { -1.0 } else { 1.0 };
        return match suffix {
            "" => Some(Value::Double(d)),
            _ => {
                let r = round_even(d);
                int_with_suffix(num_bigint::ToBigInt::to_bigint(&(r as i128))?, suffix)
            }
        };
    }
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let big = BigInt::parse_bytes(digits.as_bytes(), 10)? * mult * if neg { -1 } else { 1 };
    int_with_suffix(big, suffix)
}

fn split_suffix(s: &str, radix: u32) -> (&str, &str) {
    const SUF: [&str; 9] = ["ul", "uy", "us", "l", "u", "y", "s", "n", "d"];
    for x in SUF {
        if radix == 16 && x == "d" {
            continue;
        }
        if let Some(h) = s.strip_suffix(x) {
            if !h.is_empty() && h.bytes().last().is_some_and(|b| b.is_ascii_hexdigit() || b == b'.') {
                return (h, x);
            }
        }
    }
    (s, "")
}

fn int_with_suffix(v: BigInt, suffix: &str) -> Option<Value> {
    Some(match suffix {
        "" => {
            if let Some(i) = v.to_i32() {
                Value::Int(i)
            } else if let Some(i) = v.to_i64() {
                Value::Long(i)
            } else if let Ok(d) = v.to_string().parse::<Decimal>() {
                Value::Decimal(d)
            } else {
                Value::Double(v.to_f64()?)
            }
        }
        "l" => Value::Long(v.to_i64()?),
        "u" => match v.to_u32() {
            Some(u) => Value::UInt(u),
            None => Value::ULong(v.to_u64()?),
        },
        "ul" => Value::ULong(v.to_u64()?),
        "y" => Value::SByte(v.to_i8()?),
        "uy" => Value::Byte(v.to_u8()?),
        "s" => Value::Short(v.to_i16()?),
        "us" => Value::UShort(v.to_u16()?),
        "n" => Value::Big(Rc::new(v)),
        _ => return None,
    })
}

pub fn parse_f64(s: &str) -> Option<f64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.is_empty() || !b.iter().any(|c| c.is_ascii_digit()) || b.iter().any(|c| !matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')) {
        return match s.to_ascii_lowercase().as_str() {
            "nan" => Some(f64::NAN),
            "∞" | "infinity" => Some(f64::INFINITY),
            "-∞" | "-infinity" => Some(f64::NEG_INFINITY),
            _ => None,
        };
    }
    s.parse().ok()
}

/// String to number the way arithmetic operators do it: empty is 0, digit
/// group commas are allowed, and literal suffixes such as `kb` work.
pub fn parse_loose(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return Some(Value::Int(0));
    }
    if let Some(v) = parse_literal(t) {
        return Some(v);
    }
    let cleaned: String = t.chars().filter(|c| *c != ',').collect();
    if cleaned.len() != t.len() && t.as_bytes()[0] != b',' {
        if let Some(v) = parse_literal(&cleaned) {
            return Some(v);
        }
    }
    parse_f64(&cleaned).map(Value::Double)
}

/// Banker's rounding, used by every real-to-integer conversion.
pub fn round_even(d: f64) -> f64 {
    d.round_ties_even()
}

pub fn to_f64(v: &Value) -> Option<f64> {
    Some(match v {
        Value::Single(f) => *f as f64,
        Value::Double(f) => *f,
        Value::Decimal(d) => d.to_f64()?,
        Value::Big(b) => b.to_f64()?,
        Value::ULong(u) => *u as f64,
        v => v.as_i64()? as f64,
    })
}

pub fn to_decimal(v: &Value) -> Option<Decimal> {
    Some(match v {
        Value::Decimal(d) => *d,
        Value::Single(f) => exact_decimal(*f as f64)?,
        Value::Double(f) => exact_decimal(*f)?,
        Value::ULong(u) => Decimal::from(*u),
        Value::Big(b) => b.to_string().parse().ok()?,
        v => Decimal::from(v.as_i64()?),
    })
}

pub fn to_big(v: &Value) -> Option<BigInt> {
    Some(match v {
        Value::Big(b) => (**b).clone(),
        Value::ULong(u) => BigInt::from(*u),
        Value::Single(_) | Value::Double(_) => BigInt::from(to_f64(v)?.trunc() as i128),
        Value::Decimal(d) => d.trunc().to_string().parse().ok()?,
        v => BigInt::from(v.as_i64()?),
    })
}
