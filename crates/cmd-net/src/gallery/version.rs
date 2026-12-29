//! Package versions and version ranges in NuGet notation.

use rsh_core::dotnet::VersionObj;
use rsh_core::value::Value;
use std::cmp::Ordering;
use std::fmt;

/// `1.2.3[.4][-label][+build]`
#[derive(Clone, Debug, Default)]
pub struct Ver {
    pub num: [i32; 4],
    /// How many numbers were written.
    pub parts: usize,
    pub pre: String,
}

impl Ver {
    pub fn parse(t: &str) -> Option<Ver> {
        let t = t.trim();
        let t = t.split_once('+').map_or(t, |x| x.0);
        let (n, pre) = t.split_once('-').map_or((t, ""), |(a, b)| (a, b));
        if t.contains('-') && (pre.is_empty() || !pre.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')) {
            return None;
        }
        let mut v = Ver { pre: pre.into(), ..Default::default() };
        for p in n.split('.') {
            if v.parts == 4 || p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            v.num[v.parts] = p.parse().ok()?;
            v.parts += 1;
        }
        Some(v)
    }
    /// Three numbers, a fourth only when it is not zero, and the label.
    pub fn norm(&self) -> String {
        let [a, b, c, d] = self.num;
        let mut s = format!("{a}.{b}.{c}");
        if d > 0 {
            s += &format!(".{d}");
        }
        self.labelled(s)
    }
    /// The numbers as they were written.
    pub fn plain(&self) -> String {
        self.num[..self.parts.max(2)].iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
    }
    /// Numbers as written and the label.
    pub fn full(&self) -> String {
        self.labelled(self.plain())
    }
    fn labelled(&self, mut s: String) -> String {
        if !self.pre.is_empty() {
            s.push('-');
            s += &self.pre;
        }
        s
    }
    /// `[version]` without the label.
    pub fn value(&self) -> Value {
        let mut n = [-1; 4];
        let k = self.parts.max(2);
        n[..k].copy_from_slice(&self.num[..k]);
        Value::native(VersionObj(n))
    }
}

impl fmt::Display for Ver {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.norm())
    }
}

impl Ord for Ver {
    fn cmp(&self, o: &Ver) -> Ordering {
        self.num.cmp(&o.num).then_with(|| match (self.pre.is_empty(), o.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => labels(&self.pre, &o.pre),
        })
    }
}
impl PartialOrd for Ver {
    fn partial_cmp(&self, o: &Ver) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for Ver {
    fn eq(&self, o: &Ver) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Ver {}

fn labels(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.split('.'), b.split('.'));
    loop {
        let r = match (x.next(), y.next()) {
            (None, None) => return Ordering::Equal,
            (None, _) => Ordering::Less,
            (_, None) => Ordering::Greater,
            (Some(p), Some(q)) => match (p.parse::<u64>(), q.parse::<u64>()) {
                (Ok(m), Ok(n)) => m.cmp(&n),
                (Ok(_), _) => Ordering::Less,
                (_, Ok(_)) => Ordering::Greater,
                _ => p.to_ascii_lowercase().cmp(&q.to_ascii_lowercase()),
            },
        };
        if r != Ordering::Equal {
            return r;
        }
    }
}

/// `[1.0, 2.0)`; a missing end is open.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Range {
    pub min: Option<Ver>,
    pub max: Option<Ver>,
    pub min_in: bool,
    pub max_in: bool,
}

impl Range {
    pub fn exact(v: Ver) -> Range {
        Range { min: Some(v.clone()), max: Some(v), min_in: true, max_in: true }
    }
    pub fn from(min: Option<Ver>, max: Option<Ver>) -> Range {
        Range { min_in: min.is_some(), max_in: max.is_some(), min, max }
    }
    /// A bare version means "at least" here, as in package dependencies.
    pub fn parse(t: &str) -> Option<Range> {
        let t = t.trim();
        if t.is_empty() {
            return Some(Range::default());
        }
        if !t.starts_with(['[', '(']) {
            return Ver::parse(t).map(|v| Range::from(Some(v), None));
        }
        let (min_in, max_in) = (t.starts_with('['), t.ends_with(']'));
        let body = t.get(1..t.len() - 1).filter(|_| t.len() > 2 && t.ends_with([']', ')']))?;
        let one = |s: &str| if s.trim().is_empty() { Some(None) } else { Ver::parse(s).map(Some) };
        match body.split_once(',') {
            None => {
                let v = Ver::parse(body)?;
                (min_in && max_in).then(|| Range::exact(v))
            }
            Some((a, b)) => {
                let (min, max) = (one(a)?, one(b)?);
                if let (Some(a), Some(b)) = (&min, &max) {
                    if a > b || a == b && !(min_in && max_in) {
                        return None;
                    }
                }
                Some(Range { min_in: min_in && min.is_some(), max_in: max_in && max.is_some(), min, max })
            }
        }
    }
    pub fn holds(&self, v: &Ver) -> bool {
        self.min.as_ref().is_none_or(|m| v > m || self.min_in && v == m) && self.max.as_ref().is_none_or(|m| v < m || self.max_in && v == m)
    }
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let t = |v: &Option<Ver>| v.as_ref().map(|v| v.norm()).unwrap_or_default();
        write!(f, "{}{}, {}{}", if self.min_in { '[' } else { '(' }, t(&self.min), t(&self.max), if self.max_in { ']' } else { ')' })
    }
}

/// What a `-Version` argument asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Want {
    Latest,
    Exact(Ver),
    Any(Range),
}

impl Want {
    /// `1.2`, `[1.0,2.0)`, `*`, `1.*`
    pub fn parse(t: &str) -> Option<Want> {
        let t = t.trim();
        if t.is_empty() {
            return Some(Want::Latest);
        }
        if t == "*" {
            return Some(Want::Any(Range::default()));
        }
        if let Some(p) = t.strip_suffix(".*") {
            let low = Ver::parse(p)?;
            if low.parts > 3 || !low.pre.is_empty() {
                return None;
            }
            // Ends before the first prerelease of the next version.
            let mut high = low.clone();
            high.num[low.parts - 1] += 1;
            high.pre = "0".into();
            return Some(Want::Any(Range { min: Some(low), max: Some(high), min_in: true, max_in: false }));
        }
        if t.starts_with(['[', '(']) {
            let r = Range::parse(t)?;
            return Some(match (&r.min, &r.max) {
                (Some(a), Some(b)) if a == b => Want::Exact(a.clone()),
                _ => Want::Any(r),
            });
        }
        Ver::parse(t).map(Want::Exact)
    }
    pub fn holds(&self, v: &Ver) -> bool {
        match self {
            Want::Latest => true,
            Want::Exact(x) => x == v,
            Want::Any(r) => r.holds(v),
        }
    }
    /// The request names a prerelease itself.
    pub fn pre(&self) -> bool {
        match self {
            Want::Exact(v) => !v.pre.is_empty(),
            Want::Any(r) => r.min.as_ref().is_some_and(|v| !v.pre.is_empty()),
            Want::Latest => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(t: &str) -> Ver {
        Ver::parse(t).unwrap()
    }

    #[test]
    fn versions_compare() {
        assert!(v("1.0") == v("1.0.0.0"));
        let l = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.0.1", "1.0.1"];
        assert!(l.windows(2).all(|w| v(w[0]) < v(w[1])));
        assert_eq!((v("1.4").norm(), v("1.4").full(), v("1.2.3.0-b").norm()), ("1.4.0".into(), "1.4".into(), "1.2.3-b".into()));
        assert!(["", "a", "1..2", "1.2.3.4.5", "1.0-", "1.0-a/b", "99999999999"].iter().all(|t| Ver::parse(t).is_none()));
    }

    #[test]
    fn ranges() {
        let r = |t: &str| Range::parse(t).unwrap();
        assert_eq!(r("1.0").to_string(), "[1.0.0, )");
        assert_eq!(r("[1.0]").to_string(), "[1.0.0, 1.0.0]");
        assert_eq!(r("(,2.0]").to_string(), "(, 2.0.0]");
        assert!(r("[1.0,2.0)").holds(&v("1.9")) && !r("[1.0,2.0)").holds(&v("2.0")) && !r("(1.0,)").holds(&v("1.0")));
        assert!(["[", "[]", "[1.0", "(1.0)", "[2.0,1.0]", "[1,2,3]"].iter().all(|t| Range::parse(t).is_none()));
        let w = |t: &str| Want::parse(t).unwrap();
        assert!(w("1.*").holds(&v("1.9.9")) && !w("1.*").holds(&v("2.0.0")) && !w("1.*").holds(&v("2.0.0-a")));
        assert!(w("2.0.*").holds(&v("2.0.5")) && !w("2.0.*").holds(&v("2.1")));
        assert_eq!(w("[1.0,1.0]"), w("1.0"));
        assert!(Want::parse("abc").is_none() && Want::parse("*.1").is_none());
    }
}
