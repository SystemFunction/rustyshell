//! Runs the cases in `tests/golden` and compares them with the recorded output
//! of PowerShell. `tools/golden.py --record` refreshes the recordings.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const PRELUDE: &str = "\u{feff}[Threading.Thread]::CurrentThread.CurrentCulture='en-US';[Threading.Thread]::CurrentThread.CurrentUICulture='en-US';[Console]::OutputEncoding=[Text.UTF8Encoding]::new()\n";

struct Case {
    name: String,
    script: String,
    expect: String,
}

fn load(file: &Path) -> Vec<Case> {
    let topic = file.file_stem().unwrap().to_string_lossy().into_owned();
    let text = std::fs::read_to_string(file).unwrap().replace("\r\n", "\n");
    let mut out = Vec::new();
    for part in format!("\n{text}").split("\n#### case ").skip(1) {
        let (name, rest) = part.split_once('\n').unwrap();
        let (script, expect) = rest.split_once("\n#### expect\n").unwrap();
        out.push(Case { name: format!("{topic}/{name}"), script: script.into(), expect: expect.into() });
    }
    out
}

fn replace_ci(s: &str, what: &str, with: &str) -> String {
    let (low, what) = (s.to_ascii_lowercase(), what.to_ascii_lowercase());
    let (mut o, mut i) = (String::new(), 0);
    while let Some(p) = low[i..].find(&what) {
        o.push_str(&s[i..i + p]);
        o.push_str(with);
        i += p + what.len();
    }
    o + &s[i..]
}

fn run(case: &Case, dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("case.ps1");
    std::fs::write(&file, format!("{PRELUDE}{}", case.script)).unwrap();
    let r = Command::new(env!("CARGO_BIN_EXE_rustyshell"))
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(&file)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let mut o = String::from_utf8_lossy(&r.stdout).into_owned();
    if !r.stderr.is_empty() {
        write!(o, "\n[err]\n{}", String::from_utf8_lossy(&r.stderr)).unwrap();
    }
    write!(o, "\n[exit {}]", r.status.code().unwrap_or(-1)).unwrap();
    replace_ci(&o.replace("\r\n", "\n"), &dir.to_string_lossy(), "<dir>")
}

#[test]
fn matches_recorded_output() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/golden");
    let mut files: Vec<PathBuf> = std::fs::read_dir(root).unwrap().map(|f| f.unwrap().path()).filter(|f| f.extension().is_some_and(|e| e == "txt")).collect();
    files.sort();
    let cases: Vec<Case> = files.iter().flat_map(|f| load(f)).collect();
    assert!(!cases.is_empty());
    let tmp = std::env::temp_dir().canonicalize().map_or_else(|_| std::env::temp_dir(), |p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\"))).join(format!("rustyshell-golden-{}", std::process::id()));
    let next = AtomicUsize::new(0);
    let bad = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(c) = cases.get(i) else { return };
                // As long as the folder in the recordings: messages wrap.
                let top = PathBuf::from(format!("{}-{i}", tmp.display()));
                let pad = 66usize.saturating_sub(top.to_string_lossy().len()).max(1);
                let got = run(c, &top.join("d".repeat(pad)).join("case"));
                let _ = std::fs::remove_dir_all(&top);
                if got != c.expect {
                    bad.lock().unwrap().push(format!("=== {}\n--- expected\n{}\n--- got\n{got}", c.name, c.expect));
                }
            });
        }
    });
    let bad = bad.into_inner().unwrap();
    assert!(bad.is_empty(), "{} of {} cases differ\n{}", bad.len(), cases.len(), bad.join("\n"));
}
