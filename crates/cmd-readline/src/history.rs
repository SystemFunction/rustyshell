//! Command history of the editor. The file has one entry per line; a
//! backtick at the end of a line means that the entry goes on. Several
//! sessions can share the file: each one appends its own entries and picks
//! up what the others wrote in the meantime.

use crate::lex::Class;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub text: String,
    /// Typed in another session that runs at the same time.
    pub other: bool,
    /// Already in the file, or never to be written.
    pub saved: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SaveStyle {
    #[default]
    Incrementally,
    AtExit,
    Nothing,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keep {
    Skip,
    Memory,
    MemoryAndFile,
}

#[derive(Default)]
pub struct History {
    pub items: Vec<Item>,
    pub path: Option<PathBuf>,
    pub style: SaveStyle,
    pub max: usize,
    /// Length of the file as far as it was read or written here.
    seen: u64,
    loaded: bool,
}

fn encode(t: &str) -> String {
    let mut o = t.replace("\r\n", "\n").replace('\n', "`\n");
    o.push('\n');
    o
}

fn decode(t: &str) -> Vec<String> {
    let mut o = Vec::new();
    let mut cur = String::new();
    for l in t.lines() {
        match l.strip_suffix('`') {
            Some(p) => {
                cur.push_str(p);
                cur.push('\n');
            }
            None => {
                cur.push_str(l);
                o.push(std::mem::take(&mut cur));
            }
        }
    }
    if !cur.is_empty() {
        o.push(cur.trim_end_matches('\n').to_string());
    }
    o.retain(|l| !l.is_empty());
    o
}

const SECRETS: [&str; 5] = ["password", "asplaintext", "token", "apikey", "secret"];

/// Commands that name secrets without showing them.
const SAFE: [&str; 10] = [
    "get-secret", "get-secretinfo", "get-secretvault", "register-secretvault", "remove-secret", "set-secretinfo", "set-secretvaultdefault", "test-secretvault", "unlock-secretvault", "unregister-secretvault",
];

/// Whether a command line probably contains a secret. Such lines stay out
/// of the file. Naming a secret is fine as long as its value is not there,
/// as in `$password = Read-Host` or `-Password $p`.
pub fn sensitive(line: &str) -> bool {
    let has = |t: &str| {
        let l = t.to_ascii_lowercase();
        SECRETS.iter().any(|w| l.contains(w))
    };
    if !has(line) {
        return false;
    }
    let t: Vec<char> = line.chars().collect();
    let l = crate::lex::lex(&t);
    let text = |a: usize, b: usize| t[a..b].iter().collect::<String>();
    let is = |i: usize, c: Class| l.class[i] == c as u8;
    let mut safe_command = false;
    let mut arguments = false;
    for &(a, b, _) in &l.tokens {
        let w = text(a, b);
        let low = w.to_ascii_lowercase();
        if is(a, Class::Command) {
            safe_command = SAFE.contains(&low.as_str());
            arguments = false;
            if has(&w) && !safe_command {
                return true;
            }
            continue;
        }
        let rest = text(b, t.len());
        let rest = rest.trim_start();
        if !has(&w) {
            arguments |= !is(a, Class::Parameter);
        } else if is(a, Class::Variable) || is(a, Class::Member) {
            // Only a value that is written here is a secret.
            let value = rest.trim_start_matches(['+', '-', '*', '/', '%', '?']).strip_prefix('=').map_or("", str::trim_start);
            if value.starts_with(['"', '\'']) || value.starts_with(|c: char| c.is_ascii_digit()) || value.starts_with('$') && value.contains(['"', '\'']) {
                return true;
            }
        } else if is(a, Class::Parameter) {
            let value = !rest.is_empty() && !rest.starts_with(['$', '(', '@', '-', '|', ';', ')', '}', '\n']);
            if value && !safe_command || low.contains("asplaintext") && arguments && !safe_command {
                return true;
            }
        } else {
            return true;
        }
    }
    false
}

impl History {
    pub fn new(path: Option<PathBuf>) -> Self {
        History { path, max: 4096, ..Default::default() }
    }

    /// Reads the file on first use.
    pub fn load(&mut self) {
        if std::mem::replace(&mut self.loaded, true) || self.style == SaveStyle::Nothing {
            return;
        }
        let Some(p) = &self.path else { return };
        let Ok(mut f) = File::open(p) else { return };
        let mut b = Vec::new();
        if f.read_to_end(&mut b).is_err() {
            return;
        }
        self.seen = b.len() as u64;
        let lines = decode(&String::from_utf8_lossy(&b));
        let skip = lines.len().saturating_sub(self.max);
        let own = std::mem::take(&mut self.items);
        self.items = lines.into_iter().skip(skip).map(|text| Item { text, other: false, saved: true }).collect();
        self.items.extend(own);
    }

    /// Uses another file from now on.
    pub fn set_path(&mut self, p: PathBuf) {
        if self.path.as_deref() != Some(p.as_path()) {
            self.path = Some(p);
            self.items.retain(|i| !i.saved);
            self.seen = 0;
            self.loaded = false;
        }
    }

    fn open(p: &Path) -> std::io::Result<File> {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        {
            // Other sessions may read but not write while this one appends.
            use std::os::windows::fs::OpenOptionsExt;
            o.share_mode(1);
        }
        let mut n = 0;
        loop {
            match o.open(p) {
                Err(e) if e.raw_os_error() == Some(32) && n < 20 => {
                    n += 1;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                r => return r,
            }
        }
    }

    /// Reads what other sessions appended since the last look.
    fn catch_up(&mut self, f: &mut File) -> std::io::Result<()> {
        let len = f.metadata()?.len();
        if len < self.seen {
            // The file was cleared or replaced.
            self.seen = len;
        }
        if len > self.seen {
            f.seek(SeekFrom::Start(self.seen))?;
            let mut b = Vec::new();
            f.read_to_end(&mut b)?;
            for text in decode(&String::from_utf8_lossy(&b)) {
                self.items.push(Item { text, other: true, saved: true });
            }
            self.seen = len;
        }
        Ok(())
    }

    /// Picks up entries of other sessions.
    pub fn refresh(&mut self) {
        if !self.loaded || self.style != SaveStyle::Incrementally {
            return;
        }
        let Some(p) = self.path.clone() else { return };
        if std::fs::metadata(&p).is_ok_and(|m| m.len() != self.seen) {
            if let Ok(mut f) = File::open(&p) {
                let _ = self.catch_up(&mut f);
            }
        }
    }

    pub fn add(&mut self, text: &str, keep: Keep) {
        if keep == Keep::Skip || text.trim().is_empty() {
            return;
        }
        self.load();
        let write = keep == Keep::MemoryAndFile;
        if self.items.last().is_some_and(|l| l.text == text && !l.other) {
            return;
        }
        self.items.push(Item { text: text.into(), other: false, saved: !write });
        if self.style == SaveStyle::Incrementally {
            self.save();
        }
        if self.items.len() > self.max.max(1) {
            let n = self.items.len() - self.max.max(1);
            self.items.drain(..n);
        }
    }

    /// Appends all entries that are not in the file yet.
    pub fn save(&mut self) {
        if self.style == SaveStyle::Nothing || self.items.iter().all(|i| i.saved) {
            return;
        }
        let Some(p) = self.path.clone() else { return };
        let Ok(mut f) = Self::open(&p) else { return };
        let mut out = String::new();
        let own: Vec<Item> = {
            let n = self.items.iter().rposition(|i| i.saved).map_or(0, |i| i + 1);
            for i in self.items.iter_mut().filter(|i| !i.saved) {
                out.push_str(&encode(&i.text));
                i.saved = true;
            }
            self.items.split_off(n)
        };
        let _ = self.catch_up(&mut f);
        self.items.extend(own);
        if f.seek(SeekFrom::End(0)).and_then(|_| f.write_all(out.as_bytes())).is_ok() {
            self.seen = f.stream_position().unwrap_or(self.seen);
        }
    }

    /// Called when the shell ends.
    pub fn close(&mut self) {
        if self.style == SaveStyle::AtExit {
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(n: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rsh-history-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }
    fn texts(h: &History) -> Vec<&str> {
        h.items.iter().map(|i| i.text.as_str()).collect()
    }

    #[test]
    fn multi_line_entries_survive() {
        let p = file("multi");
        let mut h = History::new(Some(p.clone()));
        h.add("one", Keep::MemoryAndFile);
        h.add("if (1) {\n  2\n}", Keep::MemoryAndFile);
        h.add("a `\nb", Keep::MemoryAndFile);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one\nif (1) {`\n  2`\n}\na ``\nb\n");
        let mut h = History::new(Some(p.clone()));
        h.load();
        assert_eq!(texts(&h), ["one", "if (1) {\n  2\n}", "a `\nb"]);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn sessions_share_the_file() {
        let p = file("share");
        let mut a = History::new(Some(p.clone()));
        let mut b = History::new(Some(p.clone()));
        a.load();
        b.load();
        a.add("from a", Keep::MemoryAndFile);
        b.add("from b", Keep::MemoryAndFile);
        a.add("a again", Keep::MemoryAndFile);
        assert_eq!(texts(&b), ["from a", "from b"]);
        assert!(b.items[0].other && !b.items[1].other);
        assert_eq!(texts(&a), ["from a", "from b", "a again"]);
        b.refresh();
        assert_eq!(texts(&b), ["from a", "from b", "a again"]);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "from a\nfrom b\na again\n");
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn secrets_and_limits() {
        let p = file("limit");
        let mut h = History::new(Some(p.clone()));
        h.max = 3;
        h.add("$x = 'secret'", Keep::Memory);
        for i in 0..4 {
            h.add(&format!("c{i}"), Keep::MemoryAndFile);
        }
        h.add("c3", Keep::MemoryAndFile);
        assert_eq!(texts(&h), ["c1", "c2", "c3"]);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "c0\nc1\nc2\nc3\n");
        for l in ["ConvertTo-SecureString x -AsPlainText", "$password = 'x'", "$token += \"x\"", "$a.password = 5", "foo -Password abc", "Set-Secret a b", "my secret"] {
            assert!(sensitive(l), "{l}");
        }
        for l in ["Get-ChildItem", "$password = Read-Host", "foo -Password $p", "Get-Secret a -AsPlainText", "$token", "$h.token"] {
            assert!(!sensitive(l), "{l}");
        }
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn save_at_exit() {
        let p = file("exit");
        let mut h = History::new(Some(p.clone()));
        h.style = SaveStyle::AtExit;
        h.add("x", Keep::MemoryAndFile);
        assert!(!p.exists());
        h.close();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\n");
        std::fs::remove_file(p).unwrap();
    }
}
