//! Get-Random and Get-SecureRandom.
//!
//! Seeded sequences have to be the ones scripts already rely on, so every
//! number is built from the bytes of the .NET generator in the same way.

use crate::add;
use rsh_core::dotnet::Rng;
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::value::*;
use std::cell::RefCell;

const MAX: i64 = i32::MAX as i64;

thread_local! {
    /// Get-Random continues a seeded sequence for the rest of the session.
    static SESSION: RefCell<Rng> = const { RefCell::new(Rng::System) };
}

struct Source(Rng);

impl Source {
    fn raw(&mut self) -> i64 {
        loop {
            let mut b = [0u8; 4];
            self.0.fill(&mut b);
            let n = i32::from_le_bytes(b);
            if n != i32::MAX {
                return n as i64;
            }
        }
    }
    fn unit(&mut self) -> f64 {
        let n = self.raw();
        (if n < 0 { n + MAX } else { n }) as f64 * (1.0 / MAX as f64)
    }
    /// `lo <= n < hi` for 32-bit limits.
    fn int(&mut self, lo: i64, hi: i64) -> i64 {
        let range = hi - lo;
        if range <= MAX {
            return (self.unit() * range as f64) as i64 + lo;
        }
        let wide = (self.raw() + MAX) as f64 * (1.0 / (2 * MAX) as f64);
        (wide * range as f64) as i64 + lo
    }
    fn long(&mut self, lo: i64, hi: i64) -> i64 {
        let range = hi.wrapping_sub(lo) as u64;
        if range <= MAX as u64 {
            return lo + self.int(0, range as i64);
        }
        let mask = u64::MAX >> range.leading_zeros();
        loop {
            let mut b = [0u8; 8];
            self.0.fill(&mut b);
            let n = u64::from_le_bytes(b) & mask;
            if n < range {
                return (lo as f64 + n as f64) as i64;
            }
        }
    }
    fn double(&mut self, lo: f64, hi: f64) -> f64 {
        let mut range = hi - lo;
        loop {
            let r = self.unit();
            let n = if (hi - lo).is_infinite() { lo + r * hi - r * lo } else { lo + r * range };
            range *= r;
            if n < hi {
                return n;
            }
        }
    }
}

struct Random {
    secure: bool,
    picked: Vec<Value>,
    seen: usize,
}

impl Random {
    fn with<T>(&self, f: impl FnOnce(&mut Source) -> T) -> T {
        if self.secure {
            return f(&mut Source(Rng::System));
        }
        SESSION.with(|s| {
            let mut g = Source(s.replace(Rng::System));
            let r = f(&mut g);
            s.replace(g.0);
            r
        })
    }
    fn list(cx: &Cx) -> bool {
        cx.piped || cx.args.has("InputObject") || cx.switch("Shuffle")
    }
}

fn check<T: PartialOrd>(lo: T, hi: T, a: Value, b: Value) -> R<()> {
    if lo < hi {
        return Ok(());
    }
    throw("System.ArgumentException", format!("The Minimum value ({}) cannot be greater than or equal to the Maximum value ({}).", a.to_str(), b.to_str()), "MinGreaterThanOrEqualMax", "InvalidArgument", Value::Null)
}

impl Cmdlet for Random {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if let Some(seed) = cx.args.get("SetSeed").and_then(|v| v.as_i64()) {
            SESSION.with(|s| *s.borrow_mut() = Rng::seeded(seed as i32));
        }
        if Self::list(cx) {
            return Ok(());
        }
        let limit = |n: &str| {
            let v = cx.args.val(n).unwrap_base();
            match &v {
                Value::Str(s) => rsh_core::num::parse_loose(s).unwrap_or(v),
                _ => v,
            }
        };
        let (lo, hi) = (limit("Minimum"), limit("Maximum"));
        for v in [&lo, &hi] {
            if matches!(v, Value::Str(_)) {
                cx.sh.convert(v, &rsh_core::types::Ty::Int)?;
            }
        }
        let n = cx.int("Count").unwrap_or(1).max(0) as usize;
        let int = |v: &Value| matches!(v, Value::Null | Value::Int(_));
        let long = |v: &Value| int(v) || matches!(v, Value::Long(_));
        for i in 0..n {
            let v = if int(&lo) && int(&hi) {
                let (a, b) = (lo.as_i64().unwrap_or(0), hi.as_i64().unwrap_or(MAX));
                check(a, b, Value::Long(a), Value::Long(b))?;
                Value::Int(self.with(|g| g.int(a, b)) as i32)
            } else if long(&lo) && long(&hi) {
                let (a, b) = (lo.as_i64().unwrap_or(0), hi.as_i64().unwrap_or(i64::MAX));
                check(a, b, Value::Long(a), Value::Long(b))?;
                Value::Long(self.with(|g| g.long(a, b)))
            } else {
                let mut num = |v: &Value, d: f64| match v {
                    Value::Null => Ok(d),
                    v => cx.sh.convert(v, &rsh_core::types::Ty::Double).map(|x| if let Value::Double(x) = x { x } else { d }),
                };
                let (a, b) = (num(&lo, 0.0)?, num(&hi, f64::MAX)?);
                check(a, b, Value::Double(a), Value::Double(b))?;
                Value::Double(self.with(|g| g.double(a, b)))
            };
            cx.write(v)?;
            if i % 1024 == 1023 {
                cx.sh.check_interrupt()?;
            }
        }
        Ok(())
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if !Self::list(cx) {
            return Ok(());
        }
        let items = if cx.piped { vec![std::mem::take(&mut cx.input)] } else { cx.args.vec("InputObject") };
        if cx.switch("Shuffle") {
            self.picked.extend(items);
            return Ok(());
        }
        let count = cx.int("Count").unwrap_or(1).max(1) as usize;
        for v in items {
            if self.seen < count {
                self.picked.push(v);
            } else {
                let (seen, len) = (self.seen as i64, self.picked.len() as i64);
                if let Some(i) = self.with(|g| (g.int(0, seen + 1) < count as i64).then(|| g.int(0, len))) {
                    self.picked[i as usize] = v;
                }
            }
            self.seen += 1;
        }
        Ok(())
    }

    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let n = self.picked.len();
        for i in 0..n {
            let j = self.with(|g| g.int(i as i64, n as i64)) as usize;
            self.picked.swap(i, j);
            cx.write(self.picked[i].clone())?;
        }
        Ok(())
    }
}

pub fn register(sh: &mut Shell) {
    add(
        sh,
        &[
            ("get-random", CmdletEntry::New(|| Box::new(Random { secure: false, picked: vec![], seen: 0 }))),
            ("get-securerandom", CmdletEntry::New(|| Box::new(Random { secure: true, picked: vec![], seen: 0 }))),
        ],
    );
}
