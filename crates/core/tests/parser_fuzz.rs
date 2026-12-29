//! The parser must return an error for broken input, never panic or hang, and
//! the tree of what it could read must be usable.
//! Scripts from the golden tests are damaged in random but repeatable ways.
//! `FUZZ_ROUNDS` raises the number of variants, `FUZZ_SEED` changes them and
//! `FUZZ_DIR` adds scripts.

use std::path::Path;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

const BITS: &[&str] = &[
    "{", "}", "(", ")", "[", "]", "$", "@", "\"", "'", "`", "@\"\n", "\n\"@", "@'\n", "\n'@", "<#", "#>", "#", ";", "|", "||", "&&", "&", ",", ".", "..", "::", "?.", "?[", "??", "?", ":", "=", "+=", "++", "--", "-", "$(", "@(",
    "@{", "${", "`u{", "%", "--%", ">", "2>&1", "*>", "<", "é", "\u{1F600}", "\u{2013}", "\u{201c}", "\0", "\r", "\r\n", "if", "else", "function", "class", "enum", "param", "switch", "try", "catch", "0x", "1e", "1kb", "[int[]]", "\\", "~", "!",
];

fn floor(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn damage(src: &str, r: &mut Rng) -> String {
    let mut s = src.to_string();
    // Short windows reach the end-of-input paths more often.
    if r.next(3) == 0 {
        let a = floor(&s, r.next(s.len()));
        let b = floor(&s, (a + r.next(200)).min(s.len()));
        s = s[a..b].to_string();
    }
    for _ in 0..=r.next(4) {
        let a = floor(&s, r.next(s.len() + 1));
        match r.next(4) {
            0 => {
                let b = floor(&s, (a + 1 + r.next(12)).min(s.len())).max(a);
                s.replace_range(a..b, "");
            }
            1 => s.truncate(a),
            _ => s.insert_str(a, BITS[r.next(BITS.len())]),
        }
    }
    s
}

fn scripts(dir: &Path, out: &mut Vec<String>) {
    for f in std::fs::read_dir(dir).unwrap().flatten() {
        let p = f.path();
        if p.is_dir() {
            scripts(&p, out);
        } else if p.extension().is_some_and(|e| e == "ps1" || e == "psm1" || e == "txt") && f.metadata().is_ok_and(|m| m.len() < 60_000) {
            if let Ok(t) = std::fs::read_to_string(&p) {
                out.extend(t.replace("\r\n", "\n").split("#### ").map(String::from).filter(|s| s.len() > 3));
            }
        }
    }
}

#[test]
fn never_panics() {
    let rounds: usize = std::env::var("FUZZ_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let seed: u64 = std::env::var("FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mut seeds = Vec::new();
    scripts(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden"), &mut seeds);
    if let Ok(d) = std::env::var("FUZZ_DIR") {
        scripts(Path::new(&d), &mut seeds);
    }
    let threads = 4;
    let seeds = &seeds;
    std::thread::scope(|s| {
        for t in 0..threads {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, move || {
                    let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ ((t as u64 + 1) << 32) ^ (seed << 8));
                    for _ in 0..rounds / threads {
                        let src = damage(&seeds[r.next(seeds.len())], &mut r);
                        let t0 = std::time::Instant::now();
                        let ok = std::panic::catch_unwind(|| {
                            let ok = rsh_core::parser::parse(&src, None).is_ok();
                            let (b, errs) = rsh_core::parser::parse_all(&src, None, &|_| Some(rsh_core::types::Ty::Object));
                            assert_eq!(ok, errs.is_empty(), "{errs:?}");
                            rsh_core::astobj::measure(&b);
                        });
                        assert!(ok.is_ok(), "panic for input:\n{src}");
                        assert!(t0.elapsed().as_secs() < 5, "slow input:\n{src}");
                    }
                })
                .unwrap();
        }
    });
}
