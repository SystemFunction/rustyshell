//! The line editor: text, cursor, undo, kill ring, key dispatch. It knows
//! nothing about the console or the shell. Those are behind `Term` and
//! `Backend`, which is what makes it testable.

use crate::funcs::{defaults, Action, Bindings, EditMode, Func};
use crate::history::{History, Keep};
use crate::keys::{chord_name, Code, Key};
use crate::lex::{lex, Class, Lex};
use crate::render::Drawn;
use crate::term::{Event, NoTerm, Term};
use rsh_core::host::char_width;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    Text(String),
    /// End of input.
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub text: String,
    pub list: String,
    /// Name in `CompletionResultType`.
    pub kind: &'static str,
    pub tip: String,
}

/// Completions for the characters `start..start + len`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidates {
    pub start: usize,
    pub len: usize,
    pub items: Vec<Candidate>,
}

/// What the editor needs from the shell around it.
#[allow(unused_variables)]
pub trait Backend {
    fn complete(&mut self, text: &str, cursor: usize) -> Option<Candidates> {
        None
    }
    /// Writes a new prompt and returns its text.
    fn prompt(&mut self) -> Option<String> {
        None
    }
    /// Runs a key handler written in script.
    fn script(&mut self, ed: &mut Ed, id: usize, key: Key, arg: Option<i64>) {}
    /// Decides whether a line goes to the history.
    fn keep(&mut self, ed: &mut Ed, line: &str) -> Keep {
        if crate::history::sensitive(line) { Keep::Memory } else { Keep::MemoryAndFile }
    }
    fn help(&mut self, command: &str, parameter: Option<&str>) -> Option<String> {
        None
    }
    /// Lets the user change the text in an external editor.
    fn edit(&mut self, text: &str) -> Option<String> {
        None
    }
    fn vi_mode(&mut self, ed: &mut Ed, command: bool) {}
    /// Message about a command that cannot run, e.g. an unknown name.
    fn validate(&mut self, text: &str) -> Option<String> {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bell {
    None,
    Visual,
    Audible,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViIndicator {
    None,
    Prompt,
    Cursor,
    Script,
}

pub struct Options {
    pub mode: EditMode,
    pub no_duplicates: bool,
    pub case_sensitive: bool,
    pub cursor_to_end: bool,
    pub continuation: String,
    pub extra_prompt_lines: i64,
    pub prompt_text: Vec<String>,
    pub bell: Bell,
    pub ding_ms: u32,
    pub ding_tone: u32,
    pub query_items: usize,
    pub kill_ring: usize,
    pub tooltips: bool,
    pub delimiters: String,
    pub vi_indicator: ViIndicator,
    /// `None`, `History`, `Plugin` or `HistoryAndPlugin`.
    pub prediction: &'static str,
    pub list_view: bool,
    pub escape_timeout: i64,
    pub screen_reader: bool,
    pub orphans: bool,
    pub colors: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        // In the order of `lex::Class`.
        let c = [
            "\x1b[37m", "\x1b[32m", "\x1b[92m", "\x1b[36m", "\x1b[90m", "\x1b[92m", "\x1b[93m", "\x1b[90m", "\x1b[37m", "\x1b[97m", "\x1b[37m", "\x1b[96m", "\x1b[91m", "\x1b[30;47m", "\x1b[37m", "\x1b[97;2;3m", "\x1b[33m",
            "\x1b[48;5;238m", "\x1b[97;2;3m",
        ];
        Options {
            mode: EditMode::Windows,
            no_duplicates: true,
            case_sensitive: false,
            cursor_to_end: false,
            continuation: ">> ".into(),
            extra_prompt_lines: 0,
            prompt_text: vec![],
            bell: Bell::Audible,
            ding_ms: 50,
            ding_tone: 1221,
            query_items: 100,
            kill_ring: 10,
            tooltips: true,
            delimiters: ";:,.[]{}()/\\|!?^&*-=+'\"\u{2013}\u{2014}\u{2015}".into(),
            vi_indicator: ViIndicator::None,
            prediction: "History",
            list_view: false,
            escape_timeout: 100,
            screen_reader: false,
            orphans: false,
            colors: c.map(String::from).to_vec(),
        }
    }
}

struct Edit {
    at: usize,
    removed: Vec<char>,
    inserted: Vec<char>,
    before: usize,
    after: usize,
    group: u32,
}

/// Names of a script key handler.
#[derive(Clone)]
pub struct Handler {
    pub brief: String,
    pub long: String,
}

pub struct Ed {
    pub text: Vec<char>,
    pub cur: usize,
    pub opts: Options,
    pub history: History,
    /// Key tables: insert mode and Vi command mode.
    pub keys: [Bindings; 2],
    pub handlers: Vec<Handler>,
    pub term: Box<dyn Term>,

    undo: Vec<Edit>,
    redo: Vec<Edit>,
    pub(crate) group: u32,
    /// Edits belong to one step until Vi insert mode ends.
    pub(crate) hold: bool,

    pub(crate) kills: Vec<String>,
    pub(crate) kill_at: usize,
    /// Text put in by the last yank: start and length.
    yanked: (usize, usize),
    arg_from: usize,
    pub mark: usize,
    /// Fixed end of the selection.
    pub sel: Option<usize>,

    /// Entry shown; `items.len()` is the line being typed.
    pub(crate) hist_at: usize,
    pub(crate) saved: (Vec<char>, usize),
    pub(crate) prefix: Vec<char>,
    pub(crate) latest: rustc_hash::FxHashMap<String, usize>,
    next_from: Option<usize>,
    pub(crate) find: (String, i32),

    pub(crate) tab: Option<crate::ui::Tab>,
    pub(crate) list: Vec<String>,
    pub(crate) list_at: Option<usize>,
    pub(crate) list_input: Vec<char>,
    pub(crate) predicted: Option<Vec<char>>,

    pub vi_command: bool,
    pub(crate) overwrite: bool,
    pub(crate) register: (String, bool),
    pub(crate) char_search: Option<(char, bool, bool)>,
    pub(crate) change: Option<crate::vi::Change>,
    pub(crate) replaying: bool,
    pub(crate) preset: Option<char>,
    pub(crate) chord: Vec<Key>,

    pub prev: Option<Func>,
    pub arg: Option<i64>,
    pub(crate) queue: VecDeque<Key>,
    pub(crate) eof: bool,
    pub(crate) done: Option<Line>,

    // Drawing.
    pub prompt_line: String,
    pub(crate) prompt_known: bool,
    pub(crate) start_col: usize,
    pub(crate) drawn: Drawn,
    pub(crate) lexed: Lex,
    pub(crate) lexed_text: Option<Vec<char>>,
    pub(crate) emphasis: Option<(usize, usize)>,
    pub(crate) inline: Option<String>,
    /// Messages and menus below the input.
    pub extra: Vec<String>,
    pub(crate) below: Vec<String>,
    /// Do not mark syntax errors at the prompt.
    pub(crate) quiet: bool,
    pub active: bool,
}

impl Ed {
    pub fn new(term: Box<dyn Term>, history: History) -> Self {
        let (a, b) = defaults(EditMode::Windows);
        Ed {
            text: vec![],
            cur: 0,
            opts: Options::default(),
            history,
            keys: [a, b],
            handlers: vec![],
            term,
            undo: vec![],
            redo: vec![],
            group: 0,
            hold: false,
            kills: vec![],
            kill_at: 0,
            yanked: (0, 0),
            arg_from: 0,
            mark: 0,
            sel: None,
            hist_at: 0,
            saved: Default::default(),
            prefix: vec![],
            latest: Default::default(),
            next_from: None,
            find: (String::new(), -1),
            tab: None,
            list: vec![],
            list_at: None,
            list_input: vec![],
            predicted: None,
            vi_command: false,
            overwrite: false,
            register: Default::default(),
            char_search: None,
            change: None,
            replaying: false,
            preset: None,
            chord: vec![],
            prev: None,
            arg: None,
            queue: VecDeque::new(),
            eof: false,
            done: None,
            prompt_line: String::new(),
            prompt_known: false,
            start_col: 0,
            drawn: Drawn::default(),
            lexed: Lex::default(),
            lexed_text: None,
            emphasis: None,
            inline: None,
            extra: vec![],
            below: vec![],
            quiet: false,
            active: false,
        }
    }
    /// Stands in for the real editor while a script uses that one.
    pub fn placeholder() -> Self {
        let mut e = Ed::new(Box::new(NoTerm), History::default());
        e.keys = Default::default();
        e
    }

    pub fn set_mode(&mut self, m: EditMode) {
        self.opts.mode = m;
        let (a, b) = defaults(m);
        self.keys = [a, b];
        self.vi_command = false;
    }

    // ---- reading a line ----------------------------------------------------

    /// Reads one line at the prompt that was just written.
    pub fn read_line(&mut self, be: &mut dyn Backend) -> Line {
        self.term.enter();
        self.begin(be);
        let l = loop {
            self.show();
            let Some(k) = self.next_key() else {
                self.end_draw();
                break Line::Eof;
            };
            self.extra.clear();
            self.press(be, k);
            if let Some(l) = self.done.take() {
                break l;
            }
        };
        self.active = false;
        self.term.leave();
        l
    }

    /// Prepares for a new line at the cursor.
    pub(crate) fn begin(&mut self, be: &mut dyn Backend) {
        self.active = true;
        self.reset_line();
        self.start_draw();
        if let Some(i) = self.next_from.take() {
            if i < self.history.items.len() {
                self.remember_line();
                self.show_entry(i);
            }
        }
        if self.opts.mode == EditMode::Vi {
            self.hold = true;
            self.cursor_shape(be);
        }
    }

    fn reset_line(&mut self) {
        self.text.clear();
        self.cur = 0;
        self.undo.clear();
        self.redo.clear();
        self.hold = false;
        self.sel = None;
        self.mark = 0;
        self.tab = None;
        self.list.clear();
        self.list_at = None;
        self.predicted = None;
        self.inline = None;
        self.emphasis = None;
        self.vi_command = false;
        self.overwrite = false;
        self.arg = None;
        self.prev = None;
        self.done = None;
        self.eof = false;
        self.extra.clear();
        self.below.clear();
        self.history.load();
        self.history.refresh();
        self.hist_at = self.history.items.len();
        self.latest.clear();
    }

    /// Draws unless more keys are already waiting.
    pub fn show(&mut self) {
        if self.queue.is_empty() && !self.term.pending() {
            self.predict();
            self.below = if self.extra.is_empty() { self.list_rows() } else { self.extra.clone() };
            self.draw();
        }
    }

    pub fn next_key(&mut self) -> Option<Key> {
        if let Some(k) = self.queue.pop_front() {
            return Some(k);
        }
        loop {
            match self.term.read(None) {
                Some(Event::Key(k)) => return Some(k),
                Some(Event::Resize) => self.resized(),
                Some(Event::Eof) => {
                    self.eof = true;
                    return None;
                }
                None => {}
            }
        }
    }

    /// Handles a key with everything bound to it.
    pub fn press(&mut self, be: &mut dyn Backend, k: Key) {
        let t = self.vi_command as usize;
        let mut chord = vec![k];
        let mut count: Option<i64> = None;
        while self.keys[t].keys().any(|c| c.len() > chord.len() && c.starts_with(&chord)) {
            // `Escape` alone is a common key, so it does not wait for long
            // chords that a profile may define on top of a binding.
            self.show();
            let Some(n) = self.next_key() else { return };
            if let (1, Some(d)) = (t, n.text().and_then(|c| c.to_digit(10))) {
                if d > 0 || count.is_some() {
                    count = Some((count.unwrap_or(0) * 10 + d as i64).min(9999));
                    continue;
                }
            }
            chord.push(n);
        }
        if let Some(c) = count {
            self.arg = Some(self.arg.unwrap_or(1) * c);
        }
        let action = self.keys[t].get(&chord).cloned();
        self.chord = chord;
        match action {
            Some(Action::Do(f)) => self.exec(be, f, Some(k)),
            Some(Action::Script(id)) => {
                let arg = self.arg.take();
                self.group += 1;
                let sel = self.sel;
                be.script(self, id, k, arg);
                if self.sel == sel {
                    self.sel = None;
                }
                self.prev = None;
            }
            None if self.chord.len() == 1 && t == 0 && k.text().is_some() => self.exec(be, Func::SelfInsert, Some(k)),
            None => {
                self.arg = None;
                if self.chord.len() > 1 || t == 1 {
                    self.ding();
                }
            }
        }
    }

    /// Runs a function as if its key had been pressed.
    pub fn exec(&mut self, be: &mut dyn Backend, f: Func, k: Option<Key>) {
        use Func::*;
        if !self.hold {
            self.group += 1;
        }
        if f == DigitArgument && !(self.vi_command && self.arg.is_none() && k.is_some_and(|k| k.code == Code::Char('0'))) {
            self.digit(k);
            return;
        }
        let arg = self.arg.take();
        if self.vi_command && !self.replaying && crate::vi::changes(f) {
            self.change = Some(crate::vi::Change { func: f, arg, target: None, typed: vec![], chord: self.chord.clone() });
        }
        let sel = self.sel;
        self.emphasis = None;
        self.run(be, f, k, arg);
        let selects = f.group() == 6 && f != SetMark && f != ExchangePointAndMark;
        if !selects && self.sel == sel && !matches!(f, WhatIsKey | ScrollDisplayDown | ScrollDisplayUp | ScrollDisplayDownLine | ScrollDisplayUpLine | ScrollDisplayTop | ScrollDisplayToCursor) {
            self.sel = None;
        }
        if self.vi_command {
            self.clamp_vi();
        }
        self.prev = Some(f);
    }

    fn digit(&mut self, k: Option<Key>) {
        let c = match k.map(|k| k.code) {
            Some(Code::Char(c)) => c,
            _ => return,
        };
        match c.to_digit(10) {
            Some(d) => {
                let a = self.arg.unwrap_or(0);
                self.arg = Some(if a == i64::MIN { -(d as i64) } else { (a.abs() * 10 + d as i64).min(99999) * if a < 0 { -1 } else { 1 } });
            }
            // A lone minus sign; the digits follow.
            None => self.arg = Some(match self.arg { None => i64::MIN, Some(a) => a.checked_neg().unwrap_or(0) }),
        }
        let a = self.arg.unwrap_or(0);
        self.extra = vec![if a == i64::MIN { "digit-argument: -".into() } else { format!("digit-argument: {a}") }];
    }

    // ---- editing -----------------------------------------------------------

    /// The one place where the text changes.
    pub fn splice(&mut self, at: usize, del: usize, ins: &[char], cur: usize) {
        if del == 0 && ins.is_empty() {
            self.cur = cur;
            return;
        }
        let removed: Vec<char> = self.text.splice(at..at + del, ins.iter().copied()).collect();
        self.undo.push(Edit { at, removed, inserted: ins.to_vec(), before: self.cur, after: cur, group: self.group });
        self.redo.clear();
        self.cur = cur;
        // The mark stays at its character.
        if self.mark > at {
            self.mark = if self.mark >= at + del { self.mark - del + ins.len() } else { at };
        }
    }
    pub fn insert(&mut self, s: &str) {
        let c: Vec<char> = s.replace("\r\n", "\n").replace('\r', "\n").chars().collect();
        match self.selection() {
            Some((a, b)) => self.splice(a, b - a, &c, a + c.len()),
            None => self.splice(self.cur, 0, &c, self.cur + c.len()),
        }
        self.sel = None;
    }
    pub fn delete(&mut self, a: usize, b: usize) {
        if a < b {
            self.splice(a, b - a, &[], a);
        }
    }
    /// Replaces the whole line in one step.
    pub fn replace_all(&mut self, s: &[char], cur: usize) {
        let n = self.text.len();
        self.splice(0, n, s, cur.min(s.len()));
    }

    pub fn undo_step(&mut self) -> bool {
        let Some(g) = self.undo.last().map(|e| e.group) else { return false };
        while self.undo.last().is_some_and(|e| e.group == g) {
            let e = self.undo.pop().unwrap();
            self.text.splice(e.at..e.at + e.inserted.len(), e.removed.iter().copied());
            self.cur = e.before.min(self.text.len());
            self.redo.push(e);
        }
        true
    }
    pub fn redo_step(&mut self) -> bool {
        let Some(g) = self.redo.last().map(|e| e.group) else { return false };
        while self.redo.last().is_some_and(|e| e.group == g) {
            let e = self.redo.pop().unwrap();
            self.text.splice(e.at..e.at + e.removed.len(), e.inserted.iter().copied());
            self.cur = e.after.min(self.text.len());
            self.undo.push(e);
        }
        true
    }
    /// Starts a new undo step.
    pub fn step(&mut self) {
        self.group += 1;
    }
    pub fn forget_edits(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    pub fn selection(&self) -> Option<(usize, usize)> {
        let a = self.sel?;
        let (a, b) = (a.min(self.cur), a.max(self.cur).min(self.text.len()));
        (a < b).then_some((a, b))
    }
    pub fn string(&self, a: usize, b: usize) -> String {
        self.text[a..b].iter().collect()
    }
    pub fn line_text(&self) -> String {
        self.text.iter().collect()
    }

    pub fn refresh_lex(&mut self) {
        if self.lexed_text.as_ref() != Some(&self.text) {
            self.lexed = lex(&self.text);
            self.lexed_text = Some(self.text.clone());
        }
    }

    // ---- positions ---------------------------------------------------------

    pub fn line_start(&self, i: usize) -> usize {
        self.text[..i].iter().rposition(|c| *c == '\n').map_or(0, |p| p + 1)
    }
    pub fn line_end(&self, i: usize) -> usize {
        self.text[i..].iter().position(|c| *c == '\n').map_or(self.text.len(), |p| i + p)
    }
    pub fn first_visible(&self, i: usize) -> usize {
        let (a, b) = (self.line_start(i), self.line_end(i));
        a + self.text[a..b].iter().position(|c| !c.is_whitespace()).unwrap_or(0)
    }
    pub fn multi_line(&self) -> bool {
        self.text.contains(&'\n')
    }
    /// Position after the visible character at `i`, including its marks,
    /// joined emoji and flags.
    pub fn next_char(&self, i: usize) -> usize {
        let t = &self.text;
        if i >= t.len() {
            return t.len();
        }
        let flag = |c: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c);
        let mut j = i + 1;
        if flag(t[i]) && j < t.len() && flag(t[j]) {
            return j + 1;
        }
        while j < t.len() && t[j] != '\n' {
            if t[j] == '\u{200D}' && j + 1 < t.len() {
                j += 2;
            } else if !t[j].is_control() && (char_width(t[j]) == 0 || ('\u{1F3FB}'..='\u{1F3FF}').contains(&t[j])) {
                j += 1;
            } else {
                break;
            }
        }
        j
    }
    pub fn prev_char(&self, i: usize) -> usize {
        if i == 0 {
            return 0;
        }
        // Clusters are short, so walk forward from a safe place.
        let mut p = i.saturating_sub(24).max(self.line_start(i - 1).min(i - 1));
        loop {
            let n = self.next_char(p);
            if n >= i {
                return p;
            }
            p = n;
        }
    }
    fn is_word(&self, i: usize) -> bool {
        let c = self.text[i];
        !c.is_whitespace() && !self.opts.delimiters.contains(c)
    }
    /// End of the current or next word.
    pub fn word_end(&self, mut i: usize) -> usize {
        let n = self.text.len();
        while i < n && !self.is_word(i) {
            i += 1;
        }
        while i < n && self.is_word(i) {
            i += 1;
        }
        i
    }
    /// Start of the next word.
    pub fn next_word(&self, mut i: usize) -> usize {
        let n = self.text.len();
        while i < n && self.is_word(i) {
            i += 1;
        }
        while i < n && !self.is_word(i) {
            i += 1;
        }
        i
    }
    pub fn word_start(&self, mut i: usize) -> usize {
        while i > 0 && !self.is_word(i - 1) {
            i -= 1;
        }
        while i > 0 && self.is_word(i - 1) {
            i -= 1;
        }
        i
    }
    fn blank_word_start(&self, mut i: usize) -> usize {
        while i > 0 && self.text[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.text[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }
    fn token_start(&mut self, i: usize) -> usize {
        self.refresh_lex();
        self.lexed.words().iter().rev().find(|w| w.0 < i).map_or(0, |w| w.0)
    }
    fn token_end(&mut self, i: usize) -> usize {
        self.refresh_lex();
        self.lexed.words().iter().find(|w| w.1 > i).map_or(self.text.len(), |w| w.1)
    }
    fn token_next(&mut self, i: usize) -> usize {
        self.refresh_lex();
        self.lexed.words().iter().find(|w| w.0 > i).map_or(self.text.len(), |w| w.0)
    }

    /// The bracket that belongs to the one at `i`.
    pub fn matching(&mut self, i: usize) -> Option<usize> {
        self.refresh_lex();
        let c = *self.text.get(i)?;
        const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];
        let (open, close, fwd) = PAIRS.iter().find_map(|p| if p.0 == c { Some((p.0, p.1, true)) } else if p.1 == c { Some((p.0, p.1, false)) } else { None })?;
        let q = self.lexed.quoted(i);
        let mut depth = 0i32;
        let mut j = i;
        loop {
            if self.lexed.quoted(j) == q {
                if self.text[j] == open {
                    depth += 1;
                } else if self.text[j] == close {
                    depth -= 1;
                }
                if depth == 0 {
                    return Some(j);
                }
            }
            if fwd {
                j += 1;
                if j >= self.text.len() {
                    return None;
                }
            } else {
                j = j.checked_sub(1)?;
            }
        }
    }

    /// Moves up or down within a multi-line input. False at the edge.
    pub fn move_line(&mut self, dir: i64) -> bool {
        let mut moved = false;
        for _ in 0..dir.unsigned_abs() {
            let a = self.line_start(self.cur);
            let col: usize = self.text[a..self.cur].iter().map(|c| char_width(*c)).sum();
            let (s, e) = if dir < 0 {
                if a == 0 {
                    break;
                }
                (self.line_start(a - 1), a - 1)
            } else {
                let e = self.line_end(self.cur);
                if e == self.text.len() {
                    break;
                }
                (e + 1, self.line_end(e + 1))
            };
            let mut p = s;
            let mut w = 0;
            while p < e && w + char_width(self.text[p]) <= col {
                w += char_width(self.text[p]);
                p += 1;
            }
            self.cur = p;
            moved = true;
        }
        moved
    }

    // ---- kill ring ---------------------------------------------------------

    fn kill(&mut self, a: usize, b: usize, back: bool) {
        use Func::*;
        if a >= b {
            return;
        }
        let s = self.string(a, b);
        let again = matches!(self.prev, Some(KillLine | KillWord | KillRegion | BackwardKillInput | BackwardKillLine | BackwardKillWord | UnixWordRubout | ShellKillWord | ShellBackwardKillWord));
        match self.kills.last_mut().filter(|_| again) {
            Some(l) if back => l.insert_str(0, &s),
            Some(l) => l.push_str(&s),
            None => {
                self.kills.push(s);
                let max = self.opts.kill_ring.max(1);
                if self.kills.len() > max {
                    self.kills.drain(..self.kills.len() - max);
                }
            }
        }
        self.kill_at = self.kills.len() - 1;
        self.delete(a, b);
    }
    fn put_yank(&mut self, s: &str, replace: bool) {
        let c: Vec<char> = s.chars().collect();
        let (at, n) = if replace { self.yanked } else { (self.cur, 0) };
        self.splice(at, n, &c, at + c.len());
        self.yanked = (at, c.len());
    }

    /// Inserts an argument of an earlier command.
    fn yank_arg(&mut self, nth: Option<i64>, again: bool) {
        let n = self.history.items.len();
        let from = if again { self.arg_from } else { n };
        for i in (0..from).rev() {
            let t: Vec<char> = self.history.items[i].text.chars().collect();
            let l = lex(&t);
            let w = l.words();
            let word = match nth {
                None => w.last(),
                Some(k) if k >= 0 => w.get(k as usize),
                Some(k) => w.len().checked_sub(k.unsigned_abs() as usize).and_then(|k| w.get(k)),
            };
            if let Some((a, b)) = word {
                let s: String = t[*a..*b].iter().collect();
                self.arg_from = i;
                self.put_yank(&s, again);
                return;
            }
        }
        self.ding();
    }

    fn change_case(&mut self, f: impl Fn(usize, char) -> String) {
        let e = self.word_end(self.cur);
        let mut s = self.cur;
        while s < e && !self.is_word(s) {
            s += 1;
        }
        let new: Vec<char> = self.text[s..e].iter().enumerate().flat_map(|(i, c)| f(i, *c).chars().collect::<Vec<_>>()).collect();
        self.splice(s, e - s, &new, s + new.len());
    }

    // ---- history -----------------------------------------------------------

    /// Keeps the line being typed before another entry is shown.
    pub(crate) fn remember_line(&mut self) {
        if self.hist_at >= self.history.items.len() {
            self.saved = (self.text.clone(), self.cur);
        }
        if self.latest.is_empty() {
            for (i, it) in self.history.items.iter().enumerate() {
                self.latest.insert(it.text.clone(), i);
            }
        }
    }
    /// Shows a history entry, or the typed line for the index after the last.
    pub(crate) fn show_entry(&mut self, i: usize) {
        self.hist_at = i;
        let (t, cur) = match self.history.items.get(i) {
            Some(it) => {
                let t: Vec<char> = it.text.chars().collect();
                let n = t.len();
                (t, n)
            }
            None => (self.saved.0.clone(), self.saved.1),
        };
        self.step();
        self.replace_all(&t, cur);
        self.cur = cur;
        // An unchanged entry gets no suggestion.
        self.predicted = Some(self.text.clone());
        self.inline = None;
        self.list.clear();
    }
    fn duplicate(&self, i: usize) -> bool {
        self.opts.no_duplicates && self.latest.get(&self.history.items[i].text).is_some_and(|l| *l != i)
    }
    pub(crate) fn recall(&mut self, dir: i64, prefix: &[char]) -> bool {
        self.remember_line();
        let n = self.history.items.len();
        let mut i = self.hist_at as i64;
        let mut left = dir.abs();
        let mut hit = None;
        while left > 0 {
            i += dir.signum();
            if i < 0 || i > n as i64 {
                break;
            }
            if i < n as i64 {
                let it = &self.history.items[i as usize];
                if it.other || self.duplicate(i as usize) || !starts(&it.text, prefix, self.opts.case_sensitive) {
                    continue;
                }
            }
            hit = Some(i as usize);
            left -= 1;
        }
        match hit {
            Some(i) => {
                self.show_entry(i);
                true
            }
            None => false,
        }
    }

    // ---- accepting ---------------------------------------------------------

    pub(crate) fn finish(&mut self, be: &mut dyn Backend) {
        let t = self.line_text();
        self.quiet = true;
        self.end_draw();
        self.quiet = false;
        if !t.trim().is_empty() {
            let k = be.keep(self, &t);
            self.history.add(&t, k);
        }
        if self.opts.mode == EditMode::Vi {
            self.vi_command = false;
        }
        self.done = Some(Line::Text(t));
    }
    pub fn accept(&mut self, be: &mut dyn Backend) {
        self.refresh_lex();
        if self.lexed.incomplete {
            self.insert("\n");
        } else {
            self.finish(be);
        }
    }
    pub(crate) fn cancel(&mut self) {
        self.end_draw_with("^C");
        self.done = Some(Line::Text(String::new()));
    }
    fn end_draw_with(&mut self, mark: &str) {
        self.quiet = true;
        self.below.clear();
        self.inline = Some(mark.into());
        self.cur = self.text.len();
        self.sel = None;
        self.emphasis = None;
        let c = std::mem::replace(&mut self.opts.colors[Class::Inline as usize], "\x1b[31m".into());
        self.draw();
        self.opts.colors[Class::Inline as usize] = c;
        self.quiet = false;
        // The mark is part of the last row; go below it.
        let n = self.drawn.rows.len().saturating_sub(1 + self.drawn.at);
        self.term.write(&"\r\n".repeat(n + 1));
        self.drawn = Default::default();
        self.inline = None;
    }

    // ---- functions ---------------------------------------------------------

    fn select(&mut self, to: usize) {
        self.sel.get_or_insert(self.cur);
        self.cur = to;
    }

    fn run(&mut self, be: &mut dyn Backend, f: Func, k: Option<Key>, arg: Option<i64>) {
        use Func::*;
        let n = arg.filter(|a| *a != i64::MIN).unwrap_or(if arg.is_some() { -1 } else { 1 });
        let count = n.unsigned_abs() as usize;
        // A negative argument turns the direction around.
        let f = if n < 0 { reverse(f).unwrap_or(f) } else { f };
        let len = self.text.len();
        match f {
            SelfInsert => {
                let Some(c) = k.and_then(|k| match k.code {
                    Code::Char(c) if !c.is_control() => Some(c),
                    Code::Enter => Some('\n'),
                    Code::Tab => Some('\t'),
                    _ => None,
                }) else {
                    return;
                };
                if self.overwrite && self.sel.is_none() && self.cur < self.line_end(self.cur) {
                    let e = self.next_char(self.cur);
                    self.splice(self.cur, e - self.cur, &[c], self.cur + 1);
                } else {
                    match self.selection() {
                        Some((a, b)) => self.splice(a, b - a, &vec![c; count], a + count),
                        None => self.splice(self.cur, 0, &vec![c; count], self.cur + count),
                    }
                }
                self.sel = None;
                self.typed(c);
            }
            Abort => {
                self.extra.clear();
                self.ding();
            }

            // ---- accept
            AcceptLine | ViAcceptLine => self.accept(be),
            ValidateAndAcceptLine => {
                self.refresh_lex();
                if self.lexed.incomplete {
                    self.insert("\n");
                    return;
                }
                let e = self.lexed.error.clone();
                let msg = match &e {
                    Some((a, _, m)) => {
                        self.cur = *a;
                        Some(m.clone())
                    }
                    None => be.validate(&self.line_text()),
                };
                match msg {
                    Some(m) => {
                        let c = &self.opts.colors[Class::Error as usize];
                        self.extra = vec![String::new()];
                        self.extra.extend(m.lines().map(|l| format!("{c}{l}\x1b[0m")));
                    }
                    None => self.finish(be),
                }
            }
            AcceptAndGetNext => {
                let at = self.hist_at;
                let old = self.history.items.len();
                self.accept(be);
                if self.done.is_some() && at + 1 < old {
                    // Dropped old entries move the index.
                    self.next_from = Some(at + 1);
                }
            }
            AddLine => self.insert("\n"),
            InsertLineAbove => {
                let a = self.line_start(self.cur);
                self.splice(a, 0, &['\n'], a);
            }
            InsertLineBelow => {
                let e = self.line_end(self.cur);
                self.splice(e, 0, &['\n'], e + 1);
            }
            CancelLine => self.cancel(),
            CopyOrCancelLine => match self.selection() {
                Some((a, b)) => {
                    let s = self.string(a, b);
                    self.term.set_clipboard(&s);
                }
                None => self.cancel(),
            },
            DeleteCharOrExit | ViAcceptLineOrExit | ViExit => {
                if len == 0 || f == ViExit {
                    self.replace_all(&['e', 'x', 'i', 't'], 4);
                    self.end_draw();
                    self.done = Some(Line::Text("exit".into()));
                } else if f == DeleteCharOrExit {
                    self.run(be, DeleteChar, k, arg);
                } else {
                    self.accept(be);
                }
            }
            PrependAndAccept => {
                if let Some(c) = k.and_then(|k| k.text()) {
                    self.splice(0, 0, &[c], self.cur + 1);
                }
                self.finish(be);
            }

            // ---- clipboard
            Copy => {
                let (a, b) = self.selection().unwrap_or((0, len));
                let s = self.string(a, b);
                self.term.set_clipboard(&s);
            }
            Cut => {
                if let Some((a, b)) = self.selection() {
                    let s = self.string(a, b);
                    self.term.set_clipboard(&s);
                    self.delete(a, b);
                }
            }
            Paste => match self.term.clipboard().filter(|s| !s.is_empty()) {
                Some(s) => {
                    // The final line break of copied lines would only be in
                    // the way.
                    let s = s.replace("\r\n", "\n");
                    let s = if s.ends_with('\n') { s.trim_end_matches('\n').to_string() } else { s };
                    self.insert(&s);
                }
                None => self.ding(),
            },

            // ---- deleting
            BackwardDeleteChar => {
                if let Some((a, b)) = self.selection() {
                    self.delete(a, b);
                    return;
                }
                let mut a = self.cur;
                for _ in 0..count {
                    a = self.prev_char(a);
                }
                if a == self.cur {
                    self.ding();
                }
                self.delete(a, self.cur);
                self.untyped();
            }
            DeleteChar => {
                if let Some((a, b)) = self.selection() {
                    self.delete(a, b);
                    return;
                }
                let end = if self.vi_command { self.line_end(self.cur) } else { len };
                let mut b = self.cur;
                for _ in 0..count {
                    b = self.next_char(b).min(end);
                }
                if b == self.cur {
                    self.ding();
                }
                if self.vi_command {
                    self.register = (self.string(self.cur, b), false);
                }
                self.delete(self.cur, b);
            }
            BackwardDeleteInput => self.delete(0, self.cur),
            ForwardDeleteInput => self.delete(self.cur, len),
            BackwardDeleteLine if !self.vi_command => self.delete(self.line_start(self.cur), self.cur),
            ForwardDeleteLine => {
                let e = self.line_end(self.cur);
                self.delete(self.cur, e);
            }
            BackwardDeleteWord if !self.vi_command => {
                let a = self.word_start(self.cur);
                self.delete(a, self.cur);
            }
            DeleteWord if !self.vi_command => {
                let b = self.next_word(self.cur);
                self.delete(self.cur, b);
            }
            BackwardKillInput => self.kill(0, self.cur, true),
            BackwardKillLine => self.kill(self.line_start(self.cur), self.cur, true),
            KillLine => self.kill(self.cur, len, false),
            KillWord => {
                let mut b = self.cur;
                (0..count).for_each(|_| b = self.word_end(b));
                self.kill(self.cur, b, false);
            }
            BackwardKillWord => {
                let mut a = self.cur;
                (0..count).for_each(|_| a = self.word_start(a));
                self.kill(a, self.cur, true);
            }
            UnixWordRubout => {
                let mut a = self.cur;
                (0..count).for_each(|_| a = self.blank_word_start(a));
                self.kill(a, self.cur, true);
            }
            ShellKillWord => {
                let b = self.token_end(self.cur);
                self.kill(self.cur, b, false);
            }
            ShellBackwardKillWord => {
                let a = self.token_start(self.cur);
                self.kill(a, self.cur, true);
            }
            KillRegion => {
                let m = self.mark.min(len);
                self.kill(m.min(self.cur), m.max(self.cur), self.cur > m);
            }
            Yank => match self.kills.get(self.kill_at).cloned() {
                Some(s) => self.put_yank(&s, false),
                None => self.ding(),
            },
            YankPop => {
                if !matches!(self.prev, Some(Yank | YankPop)) || self.kills.is_empty() {
                    self.ding();
                    return;
                }
                self.kill_at = self.kill_at.checked_sub(1).unwrap_or(self.kills.len() - 1);
                let s = self.kills[self.kill_at].clone();
                self.put_yank(&s, true);
            }
            YankLastArg => self.yank_arg(arg, self.prev == Some(YankLastArg)),
            YankNthArg => self.yank_arg(Some(arg.unwrap_or(1)), self.prev == Some(YankNthArg)),

            // ---- changing
            Undo => {
                for _ in 0..count {
                    if !self.undo_step() {
                        self.ding();
                        break;
                    }
                }
            }
            Redo => {
                for _ in 0..count {
                    if !self.redo_step() {
                        self.ding();
                        break;
                    }
                }
            }
            UndoAll | RevertLine => {
                if self.list_at.take().is_some() {
                    let t = self.list_input.clone();
                    self.replace_all(&t, t.len());
                    return;
                }
                while self.undo_step() {}
                self.hist_at = self.history.items.len();
            }
            UpcaseWord => self.change_case(|_, c| c.to_uppercase().collect()),
            DowncaseWord => self.change_case(|_, c| c.to_lowercase().collect()),
            CapitalizeWord => self.change_case(|i, c| if i == 0 { c.to_uppercase().collect() } else { c.to_lowercase().collect() }),
            SwapCharacters => {
                let i = if self.cur == self.line_end(self.cur) { self.cur.saturating_sub(1) } else { self.cur };
                if i == 0 || i >= len || i <= self.line_start(self.cur) {
                    self.ding();
                    return;
                }
                let (a, b) = (self.text[i - 1], self.text[i]);
                self.splice(i - 1, 2, &[b, a], i + 1);
            }

            // ---- moving
            BackwardChar => (0..count).for_each(|_| self.cur = self.prev_char(self.cur)),
            ForwardChar => {
                if self.cur == len && self.inline.is_some() {
                    self.accept_suggestion();
                    return;
                }
                (0..count).for_each(|_| self.cur = self.next_char(self.cur));
            }
            BackwardWord => (0..count).for_each(|_| self.cur = self.word_start(self.cur)),
            ForwardWord | NextWord => {
                if self.cur == len && self.inline.is_some() {
                    self.accept_word(count);
                    return;
                }
                for _ in 0..count {
                    self.cur = if f == NextWord { self.next_word(self.cur) } else { self.word_end(self.cur) };
                }
            }
            ShellBackwardWord => (0..count).for_each(|_| self.cur = self.token_start(self.cur)),
            ShellForwardWord => (0..count).for_each(|_| self.cur = self.token_end(self.cur)),
            ShellNextWord => (0..count).for_each(|_| self.cur = self.token_next(self.cur)),
            BeginningOfLine => {
                let a = self.line_start(self.cur);
                self.cur = if a == self.cur && !self.vi_command { 0 } else { a };
            }
            EndOfLine => {
                if self.cur == len && self.inline.is_some() {
                    self.accept_suggestion();
                    return;
                }
                let e = self.line_end(self.cur);
                self.cur = if e == self.cur { len } else { e };
            }
            PreviousLine => {
                self.move_line(-n);
            }
            NextLine => {
                self.move_line(n);
            }
            GotoBrace | ViGotoBrace => {
                // Without a bracket at the cursor, take the next one in the
                // line, then the one just before the cursor.
                let e = self.line_end(self.cur);
                let is = |c: &char| "()[]{}".contains(*c);
                let at = (self.cur..e).find(|i| is(&self.text[*i])).filter(|i| f == ViGotoBrace || *i == self.cur).or_else(|| self.cur.checked_sub(1).filter(|i| is(&self.text[*i])));
                match at.and_then(|i| self.matching(i)) {
                    Some(m) => self.cur = m,
                    None => self.ding(),
                }
            }

            // ---- selecting
            SelectAll => {
                self.sel = Some(0);
                self.cur = len;
            }
            SelectBackwardChar | SelectForwardChar | SelectBackwardWord | SelectForwardWord | SelectNextWord => {
                // A negative count goes the other way.
                let back = matches!(f, SelectBackwardChar | SelectBackwardWord) != (n < 0);
                let mut p = self.cur;
                for _ in 0..n.unsigned_abs().min(len as u64 + 1) {
                    p = match f {
                        SelectBackwardChar | SelectForwardChar if back => self.prev_char(p),
                        SelectBackwardChar | SelectForwardChar => self.next_char(p),
                        _ if back => self.word_start(p),
                        SelectNextWord => self.next_word(p),
                        _ => self.word_end(p),
                    };
                }
                self.select(p);
            }
            SelectBackwardsLine => self.select(self.line_start(self.cur)),
            SelectLine => self.select(self.line_end(self.cur)),
            SelectShellBackwardWord => {
                let p = self.token_start(self.cur);
                self.select(p);
            }
            SelectShellForwardWord => {
                let p = self.token_end(self.cur);
                self.select(p);
            }
            SelectShellNextWord => {
                let p = self.token_next(self.cur);
                self.select(p);
            }
            SelectCommandArgument => self.select_argument(),
            SetMark => self.mark = self.cur,
            ExchangePointAndMark => {
                let m = self.mark.min(len);
                self.mark = std::mem::replace(&mut self.cur, m);
            }

            // ---- history
            PreviousHistory | NextHistory => {
                let dir = if f == PreviousHistory { -n } else { n };
                if self.select_suggestion(dir) {
                    return;
                }
                let browsing = matches!(self.prev, Some(PreviousHistory | NextHistory | HistorySearchBackward | HistorySearchForward | BeginningOfHistory));
                if !browsing && self.multi_line() {
                    self.move_line(dir);
                    return;
                }
                if self.recall(dir, &[]) && self.vi_command {
                    self.cur = 0;
                }
            }
            HistorySearchBackward | HistorySearchForward => {
                if !matches!(self.prev, Some(HistorySearchBackward | HistorySearchForward)) {
                    self.prefix = self.text[..self.cur].to_vec();
                }
                let p = self.prefix.clone();
                self.recall(if f == HistorySearchBackward { -n } else { n }, &p);
                if !p.is_empty() && self.text.len() >= p.len() {
                    self.emphasis = Some((0, p.len()));
                    if !self.opts.cursor_to_end {
                        self.cur = p.len();
                    }
                }
            }
            BeginningOfHistory => {
                self.remember_line();
                if let Some(i) = self.history.items.iter().position(|i| !i.other) {
                    self.show_entry(i);
                }
            }
            EndOfHistory => {
                if self.hist_at < self.history.items.len() {
                    self.show_entry(self.history.items.len());
                }
            }
            ClearHistory => {
                self.history.items.clear();
                self.latest.clear();
                self.hist_at = 0;
            }
            ReverseSearchHistory => self.search(be, -1),
            ForwardSearchHistory => self.search(be, 1),

            // ---- completion and suggestions
            TabCompleteNext | ViTabCompleteNext => self.tab_complete(be, n),
            TabCompletePrevious | ViTabCompletePrevious => self.tab_complete(be, -n),
            Complete => self.complete_prefix(be),
            PossibleCompletions => self.possible(be),
            MenuComplete => self.menu(be),
            AcceptSuggestion => self.accept_suggestion(),
            AcceptNextSuggestionWord => self.accept_word(count),
            NextSuggestion => {
                self.select_suggestion(n);
            }
            PreviousSuggestion => {
                self.select_suggestion(-n);
            }
            SwitchPredictionView => {
                self.opts.list_view = !self.opts.list_view;
                self.predicted = None;
                self.inline = None;
                self.list.clear();
                self.list_at = None;
            }
            ShowFullPredictionTooltip => match self.list_at.and_then(|i| self.list.get(i).cloned()) {
                Some(s) => self.pager(&s),
                None => self.ding(),
            },

            // ---- searching a character
            CharacterSearch | CharacterSearchBackward => {
                let Some(c) = self.ask_char() else { return };
                self.char_search = Some((c, f == CharacterSearchBackward, false));
                self.find_char(c, f == CharacterSearchBackward, false, count, true);
            }

            // ---- screen
            ClearScreen => {
                self.term.write("\x1b[H\x1b[2J");
                self.new_prompt(be);
            }
            InvokePrompt => {
                let mut out = String::new();
                self.back_to_prompt(&mut out);
                self.term.write(&out);
                self.new_prompt(be);
            }
            ScrollDisplayUp | ScrollDisplayDown => {
                let h = self.term.size().1 as i32;
                self.term.scroll(h * if f == ScrollDisplayUp { -(n as i32) } else { n as i32 });
            }
            ScrollDisplayUpLine => self.term.scroll(-(n as i32)),
            ScrollDisplayDownLine => self.term.scroll(n as i32),
            ScrollDisplayTop => self.term.scroll(i32::MIN),
            ScrollDisplayToCursor => self.term.scroll(i32::MAX),
            CaptureScreen => self.capture(),
            WhatIsKey => self.what_is_key(be),
            ShowKeyBindings => {
                let t = self.bindings_text();
                self.print(&t, be);
            }
            ShowCommandHelp | ShowParameterHelp => self.show_help(be, f == ShowParameterHelp),
            ViEditVisually => {
                self.term.leave();
                let r = be.edit(&self.line_text());
                self.term.enter();
                self.new_prompt(be);
                if let Some(t) = r {
                    let c: Vec<char> = t.replace("\r\n", "\n").trim_end().chars().collect();
                    self.replace_all(&c, c.len());
                    self.finish(be);
                }
            }
            DigitArgument => self.cur = self.line_start(self.cur),
            f => self.run_vi(be, f, k, arg, count),
        }
    }

    /// Selects the next argument of the commands in the input.
    fn select_argument(&mut self) {
        self.refresh_lex();
        let mut args: Vec<(usize, usize)> = Vec::new();
        let mut command = false;
        for (a, b) in self.lexed.words() {
            let c = self.lexed.class[a];
            if c == Class::Command as u8 {
                command = true;
            } else if c == Class::Operator as u8 && b - a <= 2 && matches!(self.text[a], '|' | ';' | '&') {
                command = false;
            } else if command && c != Class::Parameter as u8 && c != Class::Operator as u8 && c != Class::Comment as u8 {
                // Quotes stay outside of the selection.
                let q = self.text[a];
                let strip = matches!(q, '\'' | '"') && b - a >= 2 && self.text[b - 1] == q;
                args.push(if strip { (a + 1, b - 1) } else { (a, b) });
            }
        }
        // Behind the last argument it starts over with the first one.
        match args.iter().find(|x| x.1 > self.cur).or(args.first()) {
            Some((a, b)) => {
                self.sel = Some(*a);
                self.cur = *b;
            }
            None => self.ding(),
        }
    }

    /// Clears the input from the screen, up to the start of the prompt.
    fn back_to_prompt(&mut self, out: &mut String) {
        if self.drawn.at > 0 {
            out.push_str(&format!("\x1b[{}A", self.drawn.at));
        }
        let lines = self.opts.extra_prompt_lines.max(0);
        if lines > 0 {
            out.push_str(&format!("\x1b[{lines}A"));
        }
        out.push_str("\r\x1b[J");
    }

    fn what_is_key(&mut self, be: &mut dyn Backend) {
        self.extra = vec!["what-is-key: ".into()];
        self.show();
        let mut chord = Vec::new();
        loop {
            let Some(k) = self.next_key() else { return };
            chord.push(k);
            let t = self.vi_command as usize;
            if !self.keys[t].keys().any(|c| c.len() > chord.len() && c.starts_with(&chord)) {
                break;
            }
        }
        self.extra.clear();
        let n = chord_name(&chord);
        let s = match self.keys[self.vi_command as usize].get(&chord) {
            Some(Action::Do(f)) => format!("{n}: {} - {}", f.name(), f.description()),
            Some(Action::Script(i)) => format!("{n}: {} - {}", self.handlers[*i].brief, self.handlers[*i].long),
            None if chord.len() == 1 && chord[0].text().is_some() => format!("{n}: {} - {}", Func::SelfInsert.name(), Func::SelfInsert.description()),
            None => format!("{n}: not bound"),
        };
        self.print(&s, be);
    }

    pub(crate) fn ask_char(&mut self) -> Option<char> {
        if let Some(c) = self.preset.take() {
            return Some(c);
        }
        self.show();
        let k = self.next_key()?;
        k.text()
    }
}

fn reverse(f: Func) -> Option<Func> {
    use Func::*;
    const PAIRS: &[(Func, Func)] = &[
        (BackwardChar, ForwardChar),
        (BackwardWord, ForwardWord),
        (BackwardDeleteChar, DeleteChar),
        (BackwardKillWord, KillWord),
        (ShellBackwardWord, ShellForwardWord),
        (CharacterSearch, CharacterSearchBackward),
        (ViBackwardChar, ViForwardChar),
    ];
    PAIRS.iter().find_map(|p| if p.0 == f { Some(p.1) } else if p.1 == f { Some(p.0) } else { None })
}

pub(crate) fn starts(t: &str, prefix: &[char], case: bool) -> bool {
    let mut it = t.chars();
    prefix.iter().all(|p| it.next().is_some_and(|c| c == *p || !case && rsh_core::value::fold(c) == rsh_core::value::fold(*p)))
}
