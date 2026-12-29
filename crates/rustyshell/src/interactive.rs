//! The interactive session: banner, profiles, prompt loop.

use crate::run::{outcome, Outcome};
use rsh_cmd_readline::editor::Line;
use rsh_cmd_readline::shell;
use rsh_core::host;
use rsh_core::interp::Shell;
use rsh_core::parser::{self, Tok};
use rsh_core::state::HistoryItem;
use rsh_core::value::{Flow, Value};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

pub fn banner(sh: &mut Shell) {
    sh.host.write_line(&format!("RustyShell {}", rsh_core::VERSION));
}

/// Sets the window title and returns the old one.
pub fn title(sh: &mut Shell) -> Option<String> {
    if !sh.host.stdout_tty {
        return None;
    }
    let old = sh.host.title();
    let admin = if rsh_core::state::is_admin() { "Administrator: " } else { "" };
    sh.host.set_title(&format!("{admin}RustyShell {}", rsh_core::VERSION));
    Some(old)
}

/// Runs the profile scripts that exist. `Some` when one of them called `exit`.
pub fn profiles(sh: &mut Shell, tell: bool) -> Option<i32> {
    let p = sh.get_var("PROFILE")?;
    let start = std::time::Instant::now();
    let mut ran = false;
    for n in ["AllUsersAllHosts", "AllUsersCurrentHost", "CurrentUserAllHosts", "CurrentUserCurrentHost"] {
        let f = sh.get_member(&p, n).ok()?.to_str();
        if f.is_empty() || !Path::new(&*f).is_file() {
            continue;
        }
        ran = true;
        if let Outcome::Exit(n) = outcome(sh, |sh, out| sh.run_file(&f, vec![], true, out)) {
            return Some(n);
        }
    }
    sh.last_ok = true;
    let ms = start.elapsed().as_millis();
    if ran && tell && ms > 500 {
        sh.host.write_line(&format!("Loading the profiles took {ms}ms."));
    }
    None
}

struct Repl {
    /// Keys come from the console and the line editor is in charge.
    editor: bool,
    /// Lines come from a file or a pipe, so they are not on the screen yet.
    echo: bool,
    next_id: i64,
    first: bool,
}

/// Reads and runs commands until the end of the input or `exit`.
pub fn repl(sh: &mut Shell) -> i32 {
    if sh.find_function("prompt").is_none() {
        if let Ok(b) = sh.parse(rsh_core::session::PROMPT, None) {
            let _ = sh.define_function("prompt", &Value::Block(rsh_core::script::ScriptBlock::new(b)));
        }
    }
    let editor = shell::start(sh);
    let mut r = Repl { editor, echo: !std::io::stdin().is_terminal(), next_id: 1, first: true };
    let code = r.run(sh);
    shell::close(sh);
    code
}

impl Repl {
    fn run(&mut self, sh: &mut Shell) -> i32 {
        let mut panics = 0;
        loop {
            // A bug in the editor or in the engine must not end the session.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.step(sh))) {
                Ok(None) => {}
                Ok(Some(n)) => return n,
                Err(_) => {
                    // Start the editor again, and do without it when that
                    // happens more often.
                    panics += 1;
                    if panics > 20 {
                        return 1;
                    }
                    sh.reset();
                    self.editor = self.editor && panics < 3 && shell::start(sh);
                    sh.host.write_line("");
                }
            }
        }
    }

    /// One prompt and what follows. `Some` ends the session.
    fn step(&mut self, sh: &mut Shell) -> Option<i32> {
        let prompt = match shell::write_prompt(sh) {
            Ok(p) => p,
            Err(Flow::Exit(n)) => return Some(n),
            Err(_) => "PS>".into(),
        };
        let line = self.read(sh, &prompt);
        if let Some(n) = shell::state(sh).exit.take() {
            return Some(n);
        }
        let Some(line) = line else { return Some(if sh.last_ok { 0 } else { 1 }) };
        self.first = false;
        if let Some(t) = &mut sh.host.transcript {
            let _ = write!(t, "{}\r\n", line.replace('\n', "\r\n"));
        }
        if line.trim().is_empty() {
            return None;
        }
        match self.execute(sh, &line) {
            Outcome::Exit(n) => Some(n),
            _ => None,
        }
    }

    fn read(&mut self, sh: &mut Shell, prompt: &str) -> Option<String> {
        // A profile can replace the way lines are read.
        if sh.find_function("PSConsoleHostReadLine").is_some() {
            let mut c = rsh_core::pipeline::Collect::default();
            match sh.invoke_command("PSConsoleHostReadLine", vec![], None, &mut c) {
                Ok(()) => return Some(c.0.last().map(|v| v.to_str().to_string()).unwrap_or_default()),
                Err(Flow::Exit(n)) => {
                    shell::state(sh).exit.set(Some(n));
                    return None;
                }
                Err(Flow::Throw(e)) => sh.report_error(&e),
                Err(_) => {}
            }
            sh.reset();
        }
        if self.editor {
            return match shell::read(sh, prompt) {
                Line::Text(t) => Some(t),
                Line::Eof => None,
            };
        }
        self.plain(sh)
    }

    /// Reads a command without the editor. A line that is not finished goes
    /// on until an empty line.
    fn plain(&mut self, sh: &mut Shell) -> Option<String> {
        let mut text = self.line(sh)?;
        if !incomplete(&text) {
            return Some(text);
        }
        loop {
            sh.host.write(">> ");
            match self.line(sh) {
                Some(l) if !l.is_empty() => {
                    text.push('\n');
                    text.push_str(&l);
                }
                Some(_) => return Some(text),
                // The input ended in the middle of a command.
                None => return None,
            }
        }
    }

    fn line(&mut self, sh: &mut Shell) -> Option<String> {
        host::flush();
        let mut b = Vec::new();
        let n = std::io::stdin().lock().read_until(b'\n', &mut b).unwrap_or(0);
        if n == 0 {
            if !self.echo {
                sh.host.write_line("");
            }
            return None;
        }
        while matches!(b.last(), Some(b'\n' | b'\r')) {
            b.pop();
        }
        if self.first && b.starts_with(&[0xEF, 0xBB, 0xBF]) {
            b.drain(..3);
        }
        let l = rsh_core::encoding::decode_native(&b);
        if self.echo {
            // Without the transcript, which gets the whole command later.
            let t = sh.host.transcript.take();
            sh.host.write_line(&l);
            sh.host.transcript = t;
        } else {
            sh.host.mid_line = false;
        }
        Some(l)
    }

    fn execute(&mut self, sh: &mut Shell, text: &str) -> Outcome {
        let start = rsh_core::datetime::DateTime::now();
        let errors = sh.errors.items.borrow().len();
        let newest = newest_error(sh);
        let r = outcome(sh, |sh, out| sh.run_text(text, None, out));
        if let Outcome::Exit(_) = r {
            return r;
        }
        if self.editor && matches!(r, Outcome::Stopped) && host::cursor().0 != 0 {
            sh.host.write_line("");
        }
        let status = match r {
            Outcome::Stopped => "Stopped",
            Outcome::Failed => "Failed",
            _ => "Completed",
        };
        self.remember(sh, text, status, start);
        if self.editor && (sh.errors.items.borrow().len() != errors || newest_error(sh) != newest) {
            suggest(sh);
        }
        r
    }

    fn remember(&mut self, sh: &mut Shell, text: &str, status: &str, start: rsh_core::datetime::DateTime) {
        let max = sh.get_var("MaximumHistoryCount").and_then(|v| v.as_i64()).unwrap_or(4096).clamp(1, 32767) as usize;
        let h = &mut sh.state.history;
        self.next_id = self.next_id.max(h.last().map_or(0, |i| i.id) + 1);
        h.push(HistoryItem { id: self.next_id, text: text.into(), status: status.into(), start, end: rsh_core::datetime::DateTime::now() });
        self.next_id += 1;
        if h.len() > max {
            let n = h.len() - max;
            h.drain(..n);
        }
        let (first, last) = ends(text);
        sh.global.put(rsh_core::sym::intern("^"), Value::string(first));
        sh.global.put(rsh_core::sym::intern("$"), Value::string(last));
    }
}

fn incomplete(t: &str) -> bool {
    matches!(parser::parse(t, None), Err(e) if e.incomplete)
}

/// First and last token of a line, for `$^` and `$$`.
fn ends(text: &str) -> (String, String) {
    let all = parser::tokenize(text).0;
    let show = |a: usize, b: usize| text[a..b].trim_matches(['"', '\'']).to_string();
    let l: Vec<(usize, usize)> = all.iter().filter(|x| x.1 != Tok::Comment).map(|x| (x.0 .0 as usize, x.0 .1 as usize)).collect();
    let (Some(first), Some(last)) = (l.first(), l.last()) else { return Default::default() };
    // Brackets are not among the tokens.
    let comment = |i: usize| all.iter().any(|x| x.1 == Tok::Comment && (x.0 .0 as usize..x.0 .1 as usize).contains(&i));
    let rest: String = text[last.1..].char_indices().filter(|(i, _)| !comment(last.1 + i)).map(|x| x.1).collect();
    let end = match rest.trim_end().chars().last().filter(|c| ")]}".contains(*c)) {
        Some(c) => c.to_string(),
        None => show(last.0, last.1),
    };
    let start = match text.trim_start().chars().next().filter(|c| "([{".contains(*c)) {
        Some(c) => c.to_string(),
        None => show(first.0, first.1),
    };
    (start, end)
}

fn newest_error(sh: &Shell) -> Option<u64> {
    sh.errors.items.borrow().first().and_then(|e| e.as_native::<rsh_core::error::ErrorRecord>().map(|e| e.serial))
}

/// Helps after an unknown command.
fn suggest(sh: &mut Shell) {
    let name = {
        let e = sh.errors.items.borrow();
        match e.first().and_then(|e| e.as_native::<rsh_core::error::ErrorRecord>()) {
            Some(e) if &*e.id == "CommandNotFoundException" => e.target.to_str(),
            _ => return,
        }
    };
    if name.is_empty() || name.contains(['\\', '/', ':', '\n']) {
        return;
    }
    let here = sh.fs_location();
    let local = ["", ".ps1", ".exe", ".cmd", ".bat", ".com"].iter().any(|e| Path::new(&here).join(format!("{name}{e}")).is_file());
    if local {
        sh.host.write_line(&format!("\x1b[33m'{name}' exists in the current folder. Commands from there need a path: \x1b[0m.\\{name}"));
        return;
    }
    let l = rsh_cmd_readline::complete::similar(sh, &name);
    if !l.is_empty() {
        sh.host.write_line(&format!("\x1b[33mSimilar commands: \x1b[0m{}", l.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use super::ends;

    #[test]
    fn first_and_last_token() {
        for (t, a, b) in [("1..3 | % { $_ }", "1", "}"), ("$x=\"a b\"", "$x", "a b"), ("echo hi # (note)", "echo", "hi"), ("(1 + 2) <# x #>", "(", ")"), ("", "", "")] {
            assert_eq!(ends(t), (a.to_string(), b.to_string()), "{t}");
        }
    }
}
