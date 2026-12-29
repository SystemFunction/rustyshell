//! Connects the editor with a session: prompt, completion, key handlers
//! written in script, help.

use crate::editor::{Backend, Candidate, Candidates, Ed, Line};
use crate::history::{sensitive, History, Keep};
use crate::keys::{Code, Key};
use crate::ui::key_info;
use rsh_core::binder::{syntax, Arg};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Collect, NullSink};
use rsh_core::script::ScriptBlock;
use rsh_core::types::{enum_int, enum_value};
use rsh_core::value::{obj, Flow, Value, R};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

/// The line editor of a session. The editor is taken out of `ed` while it
/// reads a line, and lent to key handlers through the same place.
#[derive(Default)]
pub struct ReadLine {
    pub ed: RefCell<Option<Box<Ed>>>,
    /// Script blocks of key handlers, by `Action::Script` number.
    pub blocks: RefCell<Vec<Rc<ScriptBlock>>>,
    /// `AddToHistoryHandler`; `None` is the built-in one.
    pub history_handler: RefCell<Option<Value>>,
    pub validation: RefCell<Value>,
    pub vi_handler: RefCell<Value>,
    /// `exit` was called by a key handler.
    pub exit: Cell<Option<i32>>,
    pub console: Cell<bool>,
}

pub fn state(sh: &mut Shell) -> Rc<ReadLine> {
    sh.ext.get::<ReadLine>("readline")
}

/// Folder for the history file and, during tests, everything else.
fn history_path() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("RUSTYSHELL_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h).join("history.txt"));
    }
    let base = std::env::var_os("APPDATA").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(base).join("RustyShell").join("PSReadLine").join("ConsoleHost_history.txt"))
}

fn create() -> Box<Ed> {
    Box::new(Ed::new(Box::new(crate::term::NoTerm), History::new(history_path())))
}

/// Works on the editor of the session.
pub fn with<T>(sh: &mut Shell, f: impl FnOnce(&mut Shell, &Rc<ReadLine>, &mut Ed) -> T) -> T {
    let st = state(sh);
    let ed = st.ed.take();
    let mut ed = ed.unwrap_or_else(create);
    let r = f(sh, &st, &mut ed);
    st.ed.replace(Some(ed));
    r
}

/// Connects the editor to the console. False when there is none.
pub fn start(sh: &mut Shell) -> bool {
    #[cfg(windows)]
    if let Some(c) = crate::console::Console::open() {
        state(sh).console.set(true);
        with(sh, |_, _, ed| ed.term = Box::new(c));
        return true;
    }
    state(sh).console.set(false);
    false
}

/// Reads a line at the prompt that was just written.
pub fn read(sh: &mut Shell, prompt: &str) -> Line {
    let st = state(sh);
    let ed = st.ed.take();
    let mut ed = ed.unwrap_or_else(create);
    ed.set_prompt(prompt);
    rsh_core::host::flush();
    let l = ed.read_line(&mut Host { sh, st: st.clone() });
    st.ed.replace(Some(ed));
    sh.host.mid_line = false;
    l
}

/// Writes what is left of the history at the end of a session.
pub fn close(sh: &mut Shell) {
    if state(sh).ed.borrow().is_some() {
        with(sh, |_, _, ed| ed.history.close());
    }
}

/// Runs a block with parameters and returns its output.
pub fn call(sh: &mut Shell, sb: &Rc<ScriptBlock>, args: &[Value]) -> R<Vec<Value>> {
    let mut c = Collect::default();
    sh.invoke_block(sb, args.iter().cloned().map(Arg::Pos).collect(), None, &mut c)?;
    Ok(c.0)
}

/// Runs the `prompt` function, writes its result and returns it.
pub fn write_prompt(sh: &mut Shell) -> R<String> {
    let ok = sh.last_ok;
    let code = rsh_core::sym::intern("LASTEXITCODE");
    let exit = sh.global.get(code);
    let mut c = Collect::default();
    let r = if sh.find_function("prompt").is_some() { sh.invoke_command("prompt", vec![], None, &mut c) } else { Ok(()) };
    let text = c.0.iter().find(|v| !v.is_null()).map(|v| v.to_str().to_string()).unwrap_or_default();
    if let Err(Flow::Exit(n)) = r {
        return Err(Flow::Exit(n));
    }
    if r.is_err() {
        sh.reset();
    }
    let text = if text.is_empty() { "PS>".to_string() } else { text };
    if let Some(v) = exit {
        sh.global.put(code, v);
    }
    sh.last_ok = ok;
    sh.host.write(&text);
    rsh_core::host::flush();
    Ok(text)
}

/// `ConsoleKeyInfo` for scripts.
pub fn key_value(k: &Key) -> Value {
    let (c, vk, alt, shift, ctrl) = key_info(k);
    let m = alt as i64 | (shift as i64) << 1 | (ctrl as i64) << 2;
    let mods = if m == 0 { enum_value("System.ConsoleModifiers", "None") } else { enum_int("System.ConsoleModifiers", m) };
    obj("System.ConsoleKeyInfo", [("KeyChar", Value::Char(c)), ("Key", enum_int("System.ConsoleKey", vk as i64)), ("Modifiers", mods)])
}

/// The way back, for functions that scripts call with the key they got.
pub fn key_from(sh: &mut Shell, v: &Value) -> Option<Key> {
    if v.is_null() {
        return None;
    }
    if let Value::Char(c) = v {
        return Some(Key::char(*c));
    }
    if let Value::Str(s) = v {
        return Key::parse(s);
    }
    let mut num = |n: &str| sh.get_member(v, n).ok().and_then(|v| v.as_i64()).unwrap_or(0);
    let (vk, m) = (num("Key"), num("Modifiers"));
    let c = match sh.get_member(v, "KeyChar") {
        Ok(Value::Char(c)) => c,
        Ok(v) => v.to_str().chars().next().unwrap_or('\0'),
        Err(_) => '\0',
    };
    let code = match vk {
        0x0D => Code::Enter,
        0x09 => Code::Tab,
        0x1B => Code::Escape,
        0x08 => Code::Backspace,
        0x2E => Code::Delete,
        0x2D => Code::Insert,
        0x24 => Code::Home,
        0x23 => Code::End,
        0x21 => Code::PageUp,
        0x22 => Code::PageDown,
        0x26 => Code::Up,
        0x28 => Code::Down,
        0x25 => Code::Left,
        0x27 => Code::Right,
        0x70..=0x87 => Code::F((vk - 0x6F) as u8),
        0x41..=0x5A if c.is_control() => Code::Char(if m & 2 != 0 { vk as u8 as char } else { (vk as u8 as char).to_ascii_lowercase() }),
        _ if c != '\0' => Code::Char(c),
        _ => return None,
    };
    let named = !matches!(code, Code::Char(_));
    Some(Key { code, ctrl: m & 4 != 0, alt: m & 1 != 0, shift: named && m & 2 != 0 })
}

/// Result of an `AddToHistoryHandler`.
fn keep_from(v: &Value) -> Keep {
    match v {
        Value::Bool(b) => {
            if *b { Keep::MemoryAndFile } else { Keep::Skip }
        }
        Value::Null | Value::Empty => Keep::Skip,
        v => match v.to_str().to_ascii_lowercase().as_str() {
            "skipadding" | "0" | "false" => Keep::Skip,
            "memoryonly" | "1" => Keep::Memory,
            _ => Keep::MemoryAndFile,
        },
    }
}

/// The session behind the editor.
pub struct Host<'a> {
    pub sh: &'a mut Shell,
    pub st: Rc<ReadLine>,
}

impl Host<'_> {
    /// Puts the editor where scripts find it while `f` runs.
    fn lend<T>(&mut self, ed: &mut Ed, f: impl FnOnce(&mut Shell) -> R<T>) -> Option<T> {
        ed.term.leave();
        let real = std::mem::replace(ed, Ed::placeholder());
        let old = self.st.ed.replace(Some(Box::new(real)));
        rsh_core::interp::INTERRUPT.store(false, std::sync::atomic::Ordering::Relaxed);
        let ok = self.sh.last_ok;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self.sh)));
        self.sh.last_ok = ok;
        if let Some(e) = self.st.ed.replace(old) {
            *ed = *e;
        }
        if ed.active {
            ed.term.enter();
        }
        match r {
            Ok(Ok(v)) => return Some(v),
            Ok(Err(Flow::Exit(n))) => {
                self.st.exit.set(Some(n));
                ed.done = Some(Line::Eof);
            }
            Ok(Err(Flow::Throw(e))) => {
                self.sh.remember_error(&e);
                self.sh.reset();
                let m = format!("\x1b[91mThe key handler failed: {}\x1b[0m", e.message());
                if ed.active {
                    ed.print(&m, self);
                }
            }
            _ => self.sh.reset(),
        }
        None
    }
}

impl Backend for Host<'_> {
    fn complete(&mut self, text: &str, cursor: usize) -> Option<Candidates> {
        // A function of this name replaces the built-in completion.
        if self.sh.find_function("TabExpansion2").is_some() {
            let col = text.chars().take(cursor).map(char::len_utf16).sum::<usize>();
            let args = vec![Arg::Pos(Value::str(text)), Arg::Pos(Value::Int(col as i32))];
            let mut c = Collect::default();
            if self.sh.invoke_command("TabExpansion2", args, None, &mut c).is_ok() {
                return from_result(self.sh, c.0.last()?, text);
            }
            self.sh.reset();
        }
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::complete::complete(self.sh, text, cursor)));
        r.unwrap_or_else(|_| {
            self.sh.reset();
            None
        })
    }
    fn prompt(&mut self) -> Option<String> {
        write_prompt(self.sh).ok()
    }
    fn script(&mut self, ed: &mut Ed, id: usize, key: Key, arg: Option<i64>) {
        let Some(sb) = self.st.blocks.borrow().get(id).cloned() else { return };
        let args = [key_value(&key), arg.map_or(Value::Null, |a| Value::Int(a as i32))];
        self.lend(ed, |sh| call(sh, &sb, &args));
    }
    fn keep(&mut self, ed: &mut Ed, line: &str) -> Keep {
        let h = self.st.history_handler.borrow().clone();
        match h {
            None if sensitive(line) => Keep::Memory,
            None | Some(Value::Null) => Keep::MemoryAndFile,
            Some(Value::Block(b)) => {
                let l = Value::str(line);
                self.lend(ed, |sh| call(sh, &b, &[l])).map_or(Keep::MemoryAndFile, |v| keep_from(v.last().unwrap_or(&Value::Null)))
            }
            Some(_) => Keep::MemoryAndFile,
        }
    }
    fn help(&mut self, command: &str, parameter: Option<&str>) -> Option<String> {
        let q = |s: &str| s.replace('\'', "''");
        if self.sh.cmdlets.contains_key("get-help") {
            let t = match parameter {
                Some(p) => format!("Get-Help '{}' -Parameter '{}*' -ErrorAction Ignore | Out-String", q(command), q(p)),
                None => format!("Get-Help '{}' -Full -ErrorAction Ignore | Out-String", q(command)),
            };
            let mut c = Collect::default();
            if self.sh.run_text(&t, None, &mut c).is_ok() {
                let t: String = c.0.iter().map(|v| v.to_str().to_string()).collect();
                if !t.trim().is_empty() {
                    return Some(t.trim_end().to_string());
                }
            }
        }
        let m = crate::infer::command_meta(self.sh, command)?;
        match parameter {
            Some(p) => {
                let l: Vec<String> = m.params.iter().filter(|x| !x.hidden && x.name.to_lowercase().starts_with(&p.to_lowercase())).map(|x| format!("-{} <{}>{}", x.name, x.ty.display_name(), if x.aliases.is_empty() { String::new() } else { format!("  aliases: {}", x.aliases.join(", ")) })).collect();
                (!l.is_empty()).then(|| l.join("\n"))
            }
            None => Some(syntax(&m).join("\n\n")),
        }
    }
    fn edit(&mut self, text: &str) -> Option<String> {
        let editor = ["VISUAL", "EDITOR"].iter().find_map(|v| std::env::var(v).ok().filter(|v| !v.trim().is_empty())).unwrap_or_else(|| "notepad.exe".into());
        let p = std::env::temp_dir().join(format!("rustyshell-{}-{}.ps1", std::process::id(), rsh_core::value::next_id()));
        std::fs::write(&p, text.replace('\n', "\r\n")).ok()?;
        // `code --wait`: the program can come with arguments.
        let mut parts = if std::path::Path::new(&editor).exists() { vec![editor.as_str()] } else { editor.split_whitespace().collect() };
        let prog = parts.remove(0).trim_matches('"').to_string();
        let r = std::process::Command::new(prog).args(parts).arg(&p).status();
        let t = std::fs::read(&p).ok().map(|b| rsh_core::encoding::decode_auto(&b));
        let _ = std::fs::remove_file(&p);
        r.ok()?;
        t.map(|t| t.replace("\r\n", "\n").trim_end_matches('\n').to_string())
    }
    fn vi_mode(&mut self, ed: &mut Ed, command: bool) {
        let h = self.st.vi_handler.borrow().clone();
        if let Value::Block(b) = h {
            let m = enum_value("Microsoft.PowerShell.ViMode", if command { "Command" } else { "Insert" });
            self.lend(ed, |sh| call(sh, &b, &[m]));
        }
    }
    fn validate(&mut self, text: &str) -> Option<String> {
        let b = match rsh_core::parser::parse(text, None) {
            Ok(b) => b,
            Err(e) => return Some(e.msg),
        };
        let mut names = vec![];
        let mut own = vec![];
        for s in b.begin.iter().chain(&b.process).chain(&b.end).flatten() {
            names_in(s, &mut names, &mut own);
        }
        for n in names {
            if own.iter().any(|o: &String| o.eq_ignore_ascii_case(&n)) {
                continue;
            }
            if !matches!(self.sh.try_resolve(&n), Ok(Some(_))) {
                return Some(format!("The term '{n}' is not recognized as a name of a cmdlet, function, script file, or executable program."));
            }
        }
        let h = self.st.validation.borrow().clone();
        if let Value::Block(b) = h {
            if let Err(Flow::Throw(e)) = call(self.sh, &b, &[Value::str(text)]) {
                self.sh.reset();
                return Some(e.message().to_string());
            }
        }
        None
    }
}

/// Command names used at the top level and in blocks of statements.
fn names_in(s: &rsh_core::ast::Stmt, names: &mut Vec<String>, own: &mut Vec<String>) {
    use rsh_core::ast::{PipeElem, StmtKind::*};
    let mut pipe = |p: &rsh_core::ast::Pipeline| {
        for e in &p.elems {
            if let PipeElem::Command(c) = e {
                if let rsh_core::ast::ExprKind::Const(v) = &c.target.kind {
                    names.push(v.to_str().to_string());
                }
            }
        }
    };
    match &s.kind {
        Pipe(p) => pipe(p),
        Chain(l) => l.iter().for_each(|p| pipe(&p.1)),
        Background(s) => names_in(s, names, own),
        If { clauses, els } => {
            for (c, b) in clauses {
                names_in(c, names, own);
                b.iter().for_each(|s| names_in(s, names, own));
            }
            els.iter().flatten().for_each(|s| names_in(s, names, own));
        }
        While { cond, body, .. } | DoWhile { cond, body, .. } | ForEach { expr: cond, body, .. } => {
            names_in(cond, names, own);
            body.iter().for_each(|s| names_in(s, names, own));
        }
        Try { body, .. } => body.iter().for_each(|s| names_in(s, names, own)),
        Function(f) => own.push(f.name.to_string()),
        _ => {}
    }
}

/// `CommandCompletion` for completions of a text.
pub fn to_result(text: &str, c: Option<Candidates>) -> Value {
    let (start, len, items) = match c {
        Some(c) => {
            let w = |a: usize, n: usize| text.chars().skip(a).take(n).map(char::len_utf16).sum::<usize>() as i32;
            (w(0, c.start), w(c.start, c.len), c.items)
        }
        None => (-1, -1, vec![]),
    };
    let l = items
        .into_iter()
        .map(|c| {
            let tip = if c.tip.is_empty() { &c.text } else { &c.tip };
            obj("System.Management.Automation.CompletionResult", [
                ("CompletionText", Value::str(&c.text)),
                ("ListItemText", Value::str(&c.list)),
                ("ResultType", enum_value("System.Management.Automation.CompletionResultType", c.kind)),
                ("ToolTip", Value::str(tip)),
            ])
        })
        .collect();
    obj("System.Management.Automation.CommandCompletion", [("CurrentMatchIndex", Value::Int(-1)), ("ReplacementIndex", Value::Int(start)), ("ReplacementLength", Value::Int(len)), ("CompletionMatches", Value::array(l))])
}

/// The way back, for a `TabExpansion2` written in script.
fn from_result(sh: &mut Shell, v: &Value, text: &str) -> Option<Candidates> {
    let num = |sh: &mut Shell, n: &str| sh.get_member(v, n).ok().and_then(|v| v.as_i64());
    let at = |u: i64| {
        let mut n = 0;
        text.chars().take_while(|c| {
            n += c.len_utf16() as i64;
            n <= u
        }).count()
    };
    let (i, l) = (num(sh, "ReplacementIndex")?, num(sh, "ReplacementLength")?);
    if i < 0 {
        return None;
    }
    let (start, end) = (at(i), at(i + l));
    let m = sh.get_member(v, "CompletionMatches").ok()?;
    let mut items = vec![];
    for x in m.to_vec() {
        let g = |sh: &mut Shell, n: &str| sh.get_member(&x, n).map(|v| v.to_str().to_string()).unwrap_or_default();
        let kind = g(sh, "ResultType");
        items.push(Candidate { text: g(sh, "CompletionText"), list: g(sh, "ListItemText"), kind: crate::tables::KINDS.iter().find(|k| **k == kind).copied().unwrap_or("Text"), tip: g(sh, "ToolTip") });
    }
    Some(Candidates { start, len: end - start, items })
}

/// Runs a text and drops its output. Used for small set-up scripts.
pub fn quietly(sh: &mut Shell, t: &str) {
    let _ = sh.run_text(t, None, &mut NullSink);
}
