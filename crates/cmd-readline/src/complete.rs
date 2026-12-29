//! Tab completion: finds out what the cursor is on and lists what fits.

use crate::editor::{Candidate, Candidates};
use crate::infer::{command_meta, Inf, Infer};
use crate::scan::{expr_start, is_name, scan, Place, Scan, Word};
use crate::tables::*;
use rsh_core::binder::{all_cmdlet_names, find_param, syntax, CmdMeta, Found, ParamMeta, Validate, COMMON_PARAMS};
use rsh_core::interp::{Shell, Target};
use rsh_core::pipeline::CommandRef;
use rsh_core::provider::CmdInfo;
use rsh_core::script::ScriptBlock;
use rsh_core::sym;
use rsh_core::text::{compare, Wildcard};
use rsh_core::types::{accelerators, enum_def, known_type_names, EnumDef, Ty};
use rsh_core::value::{obj, PsHash, Value, R};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::rc::Rc;

/// Script blocks from `Register-ArgumentCompleter`.
#[derive(Default)]
pub struct Completers {
    /// `command:parameter` or `parameter`, lowercase.
    pub params: RefCell<FxHashMap<String, Rc<ScriptBlock>>>,
    pub native: RefCell<FxHashMap<String, Rc<ScriptBlock>>>,
}

struct C<'a> {
    sh: &'a mut Shell,
    text: Vec<char>,
    cur: usize,
    scan: Scan,
    items: Vec<Candidate>,
}

/// Where the last argument of a command goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Param(usize),
    Common(usize),
    /// Number of the positional argument.
    Pos(usize),
}

struct Bound {
    used: Vec<usize>,
    common: Vec<usize>,
    /// Parameter sets that are still possible, wide enough for any mask of
    /// the binder.
    valid: u64,
    slot: Slot,
    named: Vec<(String, String)>,
}

/// Completions for the cursor position (in characters).
pub fn complete(sh: &mut Shell, text: &str, cursor: usize) -> Option<Candidates> {
    let text: Vec<char> = text.chars().collect();
    let cur = cursor.min(text.len());
    if text[..cur].iter().all(|c| c.is_whitespace()) {
        return None;
    }
    let scan = scan(&text[..cur]);
    // Whatever runs on the way must not show errors or change `$?`.
    let errors = sh.errors.items.borrow().len();
    let ok = sh.last_ok;
    let streams = sh.streams.clone();
    let mut quiet = (*streams).clone();
    for t in quiet.iter_mut().skip(2) {
        *t = Target::Null;
    }
    sh.streams = Rc::new(quiet);
    let mut c = C { sh, text, cur, scan, items: vec![] };
    let (start, end) = c.run();
    let items = std::mem::take(&mut c.items);
    let sh = c.sh;
    sh.streams = streams;
    sh.last_ok = ok;
    let mut e = sh.errors.items.borrow_mut();
    let extra = e.len().saturating_sub(errors);
    e.drain(..extra);
    drop(e);
    let mut seen = FxHashSet::default();
    let items = items.into_iter().filter(|c| seen.insert(c.text.clone())).collect();
    Some(Candidates { start, len: end - start, items })
}

fn starts(s: &str, prefix: &str) -> bool {
    let mut a = s.chars().flat_map(char::to_lowercase);
    prefix.chars().flat_map(char::to_lowercase).all(|c| a.next() == Some(c))
}

/// Removes quotes and backticks.
fn unquote(s: &str) -> String {
    let mut o = String::new();
    let mut it = s.chars().peekable();
    let mut q = None;
    while let Some(c) = it.next() {
        match (q, c) {
            (None, '\'' | '"') => q = Some(c),
            (Some(x), c) if x == c => {
                if it.peek() == Some(&c) {
                    it.next();
                    o.push(c);
                } else {
                    q = None;
                }
            }
            (None | Some('"'), '`') => o.extend(it.next()),
            _ => o.push(c),
        }
    }
    o
}

/// A word that needs quotes to stay one argument.
fn special(s: &str) -> bool {
    s.is_empty() || s.starts_with(['@', '#', '<', '>', '-', '~']) || s.chars().any(|c| c.is_whitespace() || "$'\"`,;(){}|&\u{2018}\u{2019}\u{201c}\u{201d}".contains(c))
}

/// Writes text as an argument. `q` is the quote that was typed already.
fn quote(s: &str, q: Option<char>) -> String {
    match q {
        Some('"') => format!("\"{}\"", s.replace('`', "``").replace('$', "`$").replace('"', "`\"")),
        Some(_) => format!("'{}'", s.replace('\'', "''")),
        None if special(s) => format!("'{}'", s.replace('\'', "''")),
        None => s.to_string(),
    }
}

/// Type as shown in tooltips.
fn type_text(t: &Ty) -> String {
    match t {
        Ty::Object => "Object".into(),
        Ty::Array(t) => format!("{}[]", type_text(t)),
        t => {
            let d = t.display_name();
            let full = t.full_name();
            match accelerators().iter().find(|a| a.1 == full) {
                Some(a) => a.0.to_string(),
                None => d.rsplit('.').next().unwrap_or(&d).to_string(),
            }
        }
    }
}

fn enum_of(t: &Ty) -> Option<Rc<EnumDef>> {
    match t {
        Ty::Enum(d) => Some(d.clone()),
        Ty::Array(t) | Ty::Nullable(t) | Ty::List(t) => enum_of(t),
        Ty::Named(n) => enum_def(n),
        _ => None,
    }
}

impl C<'_> {
    fn slice(&self, a: usize, b: usize) -> String {
        self.text[a..b].iter().collect()
    }
    fn word(&self) -> Word {
        self.scan.seg().words.last().copied().unwrap_or(Word { start: self.cur, end: self.cur, joined: false })
    }
    fn add(&mut self, text: impl Into<String>, list: impl Into<String>, kind: &'static str, tip: impl Into<String>) {
        self.items.push(Candidate { text: text.into(), list: list.into(), kind, tip: tip.into() });
    }
    /// End of the name the cursor is in.
    fn name_end(&self) -> usize {
        (self.cur..self.text.len()).find(|i| !is_name(self.text[*i])).unwrap_or(self.text.len())
    }
    /// End of the word the cursor is in.
    fn word_end(&self) -> usize {
        (self.cur..self.text.len()).find(|i| self.text[*i].is_whitespace() || ";|&(){}[],\"'<>".contains(self.text[*i])).unwrap_or(self.text.len())
    }
    fn string_end(&self, q: char) -> usize {
        (self.cur..self.text.len()).find(|i| self.text[*i] == q).map_or(self.text.len(), |i| i + 1)
    }

    fn run(&mut self) -> (usize, usize) {
        match self.scan.place {
            Place::Comment(st) => self.comment(st),
            Place::Single(st) => self.string(st, '\''),
            Place::Double(st) => self.string(st, '"'),
            Place::Code => self.code(),
        }
    }

    // ---- places ------------------------------------------------------------

    fn comment(&mut self, st: usize) -> (usize, usize) {
        let t = self.slice(st, self.cur);
        let end = self.word_end();
        if t.starts_with("<#") {
            let i = t.rfind(|c: char| c.is_whitespace()).map_or(0, |i| i + 1);
            if let Some(p) = t[i..].strip_prefix('.') {
                for k in HELP_KEYWORDS {
                    if starts(k, p) {
                        self.add(format!(".{k}"), k, "Keyword", k);
                    }
                }
                return (self.cur - p.chars().count() - 1, end);
            }
            return (st, end);
        }
        let low = t.to_ascii_lowercase();
        if low.starts_with("#requires") {
            let w = t.rsplit(char::is_whitespace).next().unwrap_or("").to_string();
            let from = self.cur - w.chars().count();
            if let Some(p) = w.strip_prefix('-') {
                for (n, d) in REQUIRES {
                    if starts(n, p) {
                        self.add(*n, *n, "ParameterName", *d);
                    }
                }
                return (from + 1, end);
            }
            let before = low[..low.len() - w.len()].trim_end().rsplit(' ').next().unwrap_or("").to_string();
            match before.as_str() {
                "-psedition" => ["Core", "Desktop"].iter().filter(|e| starts(e, &w)).for_each(|e| self.items.push(Candidate { text: e.to_string(), list: e.to_string(), kind: "ParameterValue", tip: e.to_string() })),
                "-modules" => self.modules(&w, None, true),
                _ => {}
            }
            return (from, end);
        }
        // `#12` and `#text` bring back lines of the history.
        let p = t[1..].to_string();
        if !p.is_empty() && !p.starts_with(char::is_whitespace) {
            let id = p.parse::<i64>().ok();
            let l: Vec<Rc<str>> = self.sh.state.history.iter().rev().filter(|h| id.map_or_else(|| rsh_core::text::Wildcard::new(&format!("*{p}*"), true).is_match(&h.text), |i| h.id == i)).map(|h| h.text.clone()).collect();
            for h in l {
                self.add(&*h, &*h, "History", &*h);
            }
        }
        (st, self.text.len())
    }

    fn string(&mut self, st: usize, q: char) -> (usize, usize) {
        let t = self.slice(st, self.cur);
        if q == '"' {
            // A variable inside the string.
            if let Some(i) = (st..self.cur).rev().find(|i| self.text[*i] == '$') {
                let v = self.slice(i, self.cur);
                if (i == st || self.text[i - 1] != '`') && v.chars().skip(1).all(|c| is_name(c) || c == ':' || c == '{') {
                    return self.variable(i);
                }
                // Members work in strings only inside `$( )`, but tools
                // complete them anyway because users add it later.
            }
        }
        if t.starts_with('@') {
            return (st, self.cur);
        }
        let end = self.string_end(q);
        let inner: String = unquote(&t);
        let word = self.word();
        if self.scan.frame().open == '[' && self.indexed() {
            return self.hash_index(st, &inner, end);
        }
        if word.start != st {
            // `C:\"Program Fi` and similar: the whole word is one path.
            let w = unquote(&self.slice(word.start, self.cur));
            self.paths(&w, Some(q), PathOpts::default());
            return (word.start, end);
        }
        let seg = self.scan.seg().clone();
        if seg.words.len() == 1 {
            if self.scan.frame().open == '(' && self.scan.frame().pos > 0 && is_name(self.text[self.scan.frame().pos - 1]) {
                self.paths(&inner, Some(q), PathOpts::default());
            } else if let Some(d) = self.assigned_enum() {
                self.enum_text(&d, &inner, Some(q));
            } else if seg.assigns.is_some() {
                self.paths(&inner, Some(q), PathOpts::default());
            } else {
                self.paths(&inner, Some(q), PathOpts { command: true, ..Default::default() });
            }
            return (st, end);
        }
        if self.is_expression() {
            if let Some(d) = self.compared_enum() {
                self.enum_text(&d, &inner, Some(q));
            } else {
                self.paths(&inner, Some(q), PathOpts::default());
            }
            return (st, end);
        }
        self.argument(&inner, Some(q));
        (st, end)
    }

    /// The bracket around the cursor is an index, not a type.
    fn indexed(&self) -> bool {
        let f = self.scan.frame();
        let n = self.scan.frames.len();
        if f.pos == 0 || !(is_name(self.text[f.pos - 1]) || ")]}\"'".contains(self.text[f.pos - 1])) {
            return false;
        }
        // `[List[int` is a type argument.
        !(n > 1 && self.scan.frames[n - 2].open == '[' && is_name(self.text[f.pos - 1]))
    }

    fn hash_index(&mut self, st: usize, p: &str, end: usize) -> (usize, usize) {
        let pos = self.scan.frame().pos;
        let e = expr_start(&self.text, &self.scan.pairs, pos);
        if let Some(Inf::Val(Value::Hash(h))) = self.infer(e, pos) {
            for k in h.keys() {
                let k = k.to_str();
                if starts(&k, p) {
                    self.add(quote(&k, Some('\'')), &*k, "Property", &*k);
                }
            }
        }
        (st, end)
    }

    fn infer(&mut self, a: usize, b: usize) -> Option<Inf> {
        let t = self.slice(a, b);
        Infer { sh: self.sh, text: &self.text, scan: &self.scan, depth: 0 }.expr_text(&t)
    }

    /// The segment is an expression, not a command.
    fn is_expression(&self) -> bool {
        self.scan.seg().words.first().is_some_and(|w| {
            let c = self.text.get(w.start).copied().unwrap_or(' ');
            "$([{@\"'".contains(c) || c.is_ascii_digit() || c == '-' && w.end > w.start + 1
        })
    }

    fn code(&mut self) -> (usize, usize) {
        let word = self.word();
        let w = self.slice(word.start, self.cur);
        // `$name`, also at the end of a longer word.
        if let Some(i) = (word.start..self.cur).rev().find(|i| self.text[*i] == '$') {
            let v = self.slice(i + 1, self.cur);
            let braces = v.starts_with('{') && !v.contains('}');
            if braces || v.chars().all(|c| is_name(c) || matches!(c, ':' | '?' | '^')) && !v.contains("::") {
                return self.variable(i);
            }
        }
        if self.scan.frame().open == '[' && !self.indexed() {
            let start = self.scan.frame().seg.start.max(word.start);
            let p = self.slice(start, self.cur);
            self.types(&p, true, None);
            return (start, self.type_end());
        }
        if let Some(r) = self.attribute(&w, word.start) {
            return r;
        }
        if let Some(r) = self.member(word.start) {
            return r;
        }
        if self.scan.frame().open == 'H' && self.scan.seg().assigns.is_none() && self.scan.seg().words.len() == 1 {
            self.keys(&w);
            return (word.start, self.word_end());
        }
        let seg = self.scan.seg().clone();
        let texts: Vec<String> = seg.words.iter().map(|w| self.slice(w.start, w.end)).collect();
        // Statements that a command can follow.
        let mut skip = 0;
        if texts.len() > 1 {
            match texts[0].to_ascii_lowercase().as_str() {
                "return" | "throw" | "exit" => skip = 1,
                "&" | "." => skip = 1,
                "using" => return self.using(&texts, word.start),
                "switch" if w.starts_with('-') => {
                    for n in ["CaseSensitive", "Exact", "File", "Parallel", "Regex", "Wildcard"] {
                        if starts(n, &w[1..]) {
                            self.add(format!("-{n}"), n, "ParameterName", n);
                        }
                    }
                    return (word.start, self.word_end());
                }
                "function" | "filter" | "class" | "enum" | "param" => return (word.start, self.word_end()),
                _ => {}
            }
            if texts.len() > 2 && texts[1].eq_ignore_ascii_case("in") && texts[0].starts_with('$') {
                skip = 2;
            }
        }
        if self.is_expression() && skip == 0 {
            if seg.words.len() > 1 {
                let dash = w.strip_prefix('-');
                if let Some(p) = dash.filter(|p| p.chars().all(|c| c.is_ascii_alphabetic())) {
                    for (n, d) in OPERATORS {
                        if starts(n, p) {
                            self.add(format!("-{n}"), *n, "ParameterName", *d);
                        }
                    }
                } else if let Some(d) = self.compared_enum() {
                    self.enum_text(&d, &w, None);
                }
            }
            return (word.start, self.word_end());
        }
        if seg.words.len() == skip + 1 {
            if w.is_empty() || seg.assigns.is_some() {
                if let Some(d) = self.assigned_enum() {
                    self.enum_text(&d, &w, None);
                    return (word.start, self.word_end());
                }
                if w.is_empty() && !matches!(texts[0].as_str(), "&" | ".") {
                    return (word.start, self.cur);
                }
            }
            self.commands(&unquote(&w), None, true, None);
            return (word.start, self.word_end());
        }
        // `-Name:value`
        if w.starts_with('-') && !word.joined {
            if let Some((n, v)) = w.split_once(':') {
                let v = v.to_string();
                let start = word.start + n.chars().count() + 1;
                self.argument(&unquote(&v), None);
                return (start, self.word_end());
            }
            if w.len() == 1 || w[1..].starts_with(|c: char| c.is_alphabetic() || c == '-') {
                self.parameters(&w);
                return (word.start, self.word_end());
            }
        }
        self.argument(&unquote(&w), None);
        (word.start, self.word_end())
    }

    fn type_end(&self) -> usize {
        (self.cur..self.text.len()).find(|i| !(is_name(self.text[*i]) || matches!(self.text[*i], '.' | '+'))).unwrap_or(self.text.len())
    }

    fn using(&mut self, texts: &[String], start: usize) -> (usize, usize) {
        let w = texts.last().unwrap().clone();
        if texts.len() == 2 {
            for k in ["assembly", "module", "namespace", "type"] {
                if starts(k, &w) {
                    self.add(k, k, "Keyword", k);
                }
            }
        } else if texts[1].eq_ignore_ascii_case("namespace") {
            self.types(&w, false, None);
            self.items.retain(|c| c.kind == "Namespace");
        } else if texts[1].eq_ignore_ascii_case("module") {
            self.modules(&w, None, true);
            self.paths(&w, None, PathOpts::default());
        }
        (start, self.word_end())
    }

    /// `[Parameter(Man`
    fn attribute(&mut self, w: &str, start: usize) -> Option<(usize, usize)> {
        let n = self.scan.frames.len();
        let f = self.scan.frame();
        if n < 2 || f.open != '(' || self.scan.frames[n - 2].open != '[' || f.seg.assigns.is_some() {
            return None;
        }
        let s = self.scan.frames[n - 2].pos + 1;
        let name = self.slice(s, f.pos).trim().to_ascii_lowercase();
        let name = name.rsplit('.').next().unwrap_or("").trim_end_matches("attribute").to_string();
        let args = ATTRIBUTES.iter().find(|a| a.0 == name)?;
        for a in args.1 {
            let (n, t) = a.split_once(' ').unwrap_or((a, "System.String"));
            if starts(n, w) {
                self.add(n, n, "Property", format!("{t} {n}"));
            }
        }
        Some((start, self.name_end()))
    }

    // ---- variables ---------------------------------------------------------

    fn variable(&mut self, at: usize) -> (usize, usize) {
        let t = self.slice(at + 1, self.cur);
        let braces = t.starts_with('{');
        let p = t.trim_start_matches('{').to_string();
        let end = if braces {
            (self.cur..self.text.len()).find(|i| self.text[*i] == '}' || self.text[*i] == '\n').map_or(self.cur, |i| i + (self.text[i] == '}') as usize)
        } else {
            self.name_end()
        };
        let put = |c: &mut Self, name: &str, list: &str, tip: String| {
            let plain = !name.is_empty() && name.chars().all(|c| is_name(c) || c == ':') || matches!(name, "?" | "^");
            let text = if braces || !plain { format!("${{{}}}", name.replace('}', "`}")) } else { format!("${name}") };
            c.add(text, list, "Variable", tip);
        };
        if let Some((scope, rest)) = p.split_once(':') {
            let low = scope.to_ascii_lowercase();
            if matches!(low.as_str(), "global" | "script" | "local" | "private" | "using") {
                for (n, tip) in self.vars() {
                    if starts(&n, rest) {
                        put(self, &format!("{scope}:{n}"), &n, tip);
                    }
                }
            } else if let Ok(l) = self.sh.locate_path(&format!("{scope}:")) {
                let mut v = l.prov.clone().names(self.sh, &l.path).unwrap_or_default();
                v.sort_by(|a, b| compare(&a.0, &b.0, true));
                for (n, _) in v {
                    if starts(&n, rest) {
                        put(self, &format!("{scope}:{n}"), &n, n.clone());
                    }
                }
            }
            return (at, end);
        }
        for (n, tip) in self.vars() {
            if starts(&n, &p) {
                put(self, &n, &n, tip);
            }
        }
        if !p.is_empty() && starts("env:", &p) {
            let mut v: Vec<String> = std::env::vars().map(|x| x.0).filter(|n| !n.is_empty()).collect();
            v.sort_by(|a, b| compare(a, b, true));
            for n in v {
                let n = format!("env:{n}");
                put(self, &n, &n, format!("[string]{n}"));
            }
        }
        for n in SPECIAL_VARS {
            if starts(n, &p) && !self.items.iter().any(|c| c.list.eq_ignore_ascii_case(n)) {
                put(self, n, n, n.to_string());
            }
        }
        if !p.is_empty() {
            for n in ["Global:", "Local:", "Private:", "Script:", "Using:"] {
                if starts(n, &p) {
                    put(self, n, n, n.to_string());
                }
            }
            let d: Vec<String> = self.sh.state.drives.iter().map(|d| d.name.to_string()).filter(|d| d.len() > 1 && !d.eq_ignore_ascii_case("env")).collect();
            for d in d {
                if starts(&d, &p) {
                    put(self, &format!("{d}:"), &d, d.clone());
                }
            }
        }
        (at, end)
    }

    /// Names of all variables with a tooltip.
    fn vars(&mut self) -> Vec<(String, String)> {
        let mut o: Vec<(String, String)> = Vec::new();
        for (scope, s) in self.sh.visible_vars(None) {
            let n = sym::name(s).to_string();
            let v = scope.get(s).unwrap_or(Value::Null);
            let ty = if v.is_null() { String::new() } else { format!("[{}]", type_text(&v.ty())) };
            let desc = match VARIABLES.iter().find(|x| x.0.eq_ignore_ascii_case(&n)) {
                Some(d) => format!(" - {}", d.1),
                None => String::new(),
            };
            o.push((n.clone(), format!("{ty}${n}{desc}")));
        }
        for (n, ty) in AUTOMATIC {
            if !o.iter().any(|x| x.0.eq_ignore_ascii_case(n)) {
                let desc = VARIABLES.iter().find(|x| x.0 == *n).map_or(String::new(), |d| format!(" - {}", d.1));
                o.push((n.to_string(), format!("{ty}${n}{desc}")));
            }
        }
        for a in &self.scan.assigns {
            let tip = match &a.ty {
                Some(t) => format!("[{t}]${}", a.name),
                None => format!("${}", a.name),
            };
            match o.iter_mut().find(|x| x.0.eq_ignore_ascii_case(&a.name)) {
                Some(x) if a.ty.is_some() => x.1 = tip,
                Some(_) => {}
                None => o.push((a.name.clone(), tip)),
            }
        }
        o.sort_by(|a, b| compare(&a.0, &b.0, true));
        o
    }

    // ---- members -----------------------------------------------------------

    fn member(&mut self, from: usize) -> Option<(usize, usize)> {
        let j = (from..self.cur).rev().find(|i| !is_name(self.text[*i]) && !matches!(self.text[*i], '*' | '?')).map(|i| i + 1)?;
        let stat = j >= 2 && self.text[j - 1] == ':' && self.text[j - 2] == ':';
        let dot = if stat { j - 2 } else { j - 1 };
        if !stat && (self.text[dot] != '.' || dot > 0 && self.text[dot - 1] == '.') {
            return None;
        }
        // `?.` checks for null first.
        let dot = if !stat && dot > 1 && self.text[dot - 1] == '?' { dot - 1 } else { dot };
        let e = expr_start(&self.text, &self.scan.pairs, dot);
        if e >= dot || !"$([@\"'{".contains(self.text[e]) {
            return None;
        }
        // `./"a b".txt` is a path, not a member.
        if e > from && !"!-+*/%=,([{ ".contains(self.text[e - 1]) {
            return None;
        }
        let p = self.slice(j, self.cur);
        let r = (j, self.name_end());
        match (self.infer(e, dot), stat) {
            (Some(Inf::Static(t)), true) => self.static_members(&t, &p),
            (Some(Inf::Static(t)), false) => self.members_of(&Value::Type(Rc::new(t)), &p, true),
            (Some(Inf::Val(Value::Type(t))), true) => self.static_members(&t, &p),
            (Some(Inf::Val(v)), true) => self.static_members(&v.ty(), &p),
            (Some(Inf::Val(v)), false) => self.members_of(&v, &p, true),
            (Some(Inf::Instance(c)), _) => {
                for c in c.chain() {
                    for d in c.props.iter().filter(|d| !d.hidden && d.is_static == stat && starts(&d.name, &p)) {
                        self.add(&*d.name, &*d.name, "Property", format!("{} {}", type_text(&d.ty), d.name));
                    }
                    for m in c.methods.iter().filter(|m| !m.hidden && m.is_static == stat && starts(&m.name, &p) && !m.name.eq_ignore_ascii_case(&c.name)) {
                        let a: Vec<String> = m.params.iter().map(|p| format!("{} {}", type_text(&p.2), p.0)).collect();
                        self.add(format!("{}(", m.name), &*m.name, "Method", format!("{} {}({})", type_text(&m.ret), m.name, a.join(", ")));
                    }
                }
            }
            (None, _) => {}
        }
        Some(r)
    }

    fn static_members(&mut self, t: &Ty, p: &str) {
        let w = Wildcard::new(&format!("{p}*"), true);
        let mut l = rsh_core::members::static_names(self.sh, t);
        l.sort_by(|a, b| (a.1 != "Property").cmp(&(b.1 != "Property")).then_with(|| compare(&a.0, &b.0, true)));
        let ty = t.full_name();
        for (n, k) in l {
            if !w.is_match(&n) {
                continue;
            }
            if k == "Property" {
                self.add(&n, &n, "Property", format!("static {ty} {n}"));
            } else {
                self.add(format!("{n}("), &n, "Method", format!("static {n}()"));
            }
        }
        if let Ty::Enum(_) = t {
            for n in ["Format", "GetName", "GetNames", "GetUnderlyingType", "GetValues", "IsDefined", "Parse", "ToObject", "TryParse"] {
                if w.is_match(n) {
                    self.add(format!("{n}("), n, "Method", format!("static {n}()"));
                }
            }
        } else if w.is_match("new") {
            self.add("new(", "new", "Method", format!("{ty} new()"));
        }
    }

    /// Properties, and methods if wanted, of a value.
    fn members_of(&mut self, v: &Value, p: &str, methods: bool) {
        let w = Wildcard::new(&format!("{p}*"), true);
        let many = match v {
            Value::Array(_) => v.enumerate().unwrap_or_default(),
            _ => vec![],
        };
        if !many.is_empty() {
            // Members of the elements, once per type.
            let mut seen: Vec<Rc<str>> = vec![];
            for e in many.iter().take(50) {
                let t = e.type_name();
                if !seen.contains(&t) || e.type_names().iter().any(|t| t.ends_with("PSCustomObject")) {
                    seen.push(t);
                    self.members_of(e, p, methods);
                }
            }
        }
        let hash = match v {
            Value::Hash(h) => h.keys(),
            _ => vec![],
        };
        for k in &hash {
            let n = k.to_str();
            if w.is_match(&n) {
                let t = if n.chars().all(is_name) { n.to_string() } else { quote(&n, Some('\'')) };
                self.add(t, &*n, "Property", &*n);
            }
        }
        let mut names = self.sh.prop_names(v).unwrap_or_default();
        names.sort_by(|a, b| compare(a, b, true));
        for n in names {
            if !w.is_match(&n) || hash.iter().any(|k| *k.to_str() == *n) {
                continue;
            }
            let ty = self.sh.get_member(v, &n).ok().filter(|v| !v.is_null()).map_or("System.Object".to_string(), |v| type_text(&v.ty()));
            let t = if n.chars().all(is_name) || !methods { n.to_string() } else { quote(&n, Some('\'')) };
            self.add(if methods { t } else { quote(&t, None) }, &*n, "Property", format!("{ty} {n}"));
        }
        if !methods {
            return;
        }
        let mut l = self.sh.method_names(v);
        l.sort_by(|a, b| compare(&a.0, &b.0, true));
        for (n, _, sig) in l {
            if w.is_match(&n) {
                self.add(format!("{n}("), &n, "Method", sig);
            }
        }
        if matches!(v, Value::Array(_)) {
            for (n, tip) in [("Where", "Where({ expression } [, mode [, numberToReturn]])"), ("ForEach", "ForEach(expression [, arguments...])")] {
                if w.is_match(n) {
                    self.add(format!("{n}("), n, "Method", tip);
                }
            }
        }
    }

    /// Values that reach the command at the cursor through the pipeline.
    fn piped(&mut self) -> Vec<Value> {
        let p = &self.scan.seg().pipe;
        match (p.first(), p.last()) {
            (Some(a), Some(b)) => {
                let (a, b) = (a.0, b.1);
                Infer { sh: self.sh, text: &self.text, scan: &self.scan, depth: 0 }.range(a, b)
            }
            _ => vec![],
        }
    }

    // ---- types -------------------------------------------------------------

    fn types(&mut self, p: &str, short: bool, q: Option<char>) {
        let mut known = known_type_names();
        for (n, args) in GENERICS {
            if self.sh.resolve_type(&format!("{n}[{args}]")).is_some() {
                known.push(format!("{n}`{}", args.split(',').count()));
            }
        }
        let acc = accelerators();
        if let Some(i) = p.rfind('.') {
            // Next part of a name: namespaces, then types.
            let mut spaces: Vec<String> = vec![];
            let mut types: Vec<&String> = vec![];
            for n in &known {
                for (n, implied) in [(n.as_str(), false), (n.strip_prefix("System.").unwrap_or(""), true)] {
                    if !starts(n, p) || n.len() <= i {
                        continue;
                    }
                    match n[i + 1..].find('.') {
                        Some(j) => {
                            let s = n[..i + 1 + j].to_string();
                            if !implied && !spaces.contains(&s) {
                                spaces.push(s);
                            }
                        }
                        None if !implied || !starts(p, "system.") => {
                            if !types.iter().any(|t| t.ends_with(n)) {
                                types.push(known.iter().find(|k| k.ends_with(n) && (k.len() == n.len() || !implied || k.starts_with("System."))).unwrap());
                            }
                        }
                        None => {}
                    }
                }
            }
            spaces.sort_by(|a, b| compare(a, b, true));
            for s in spaces {
                let l = s.rsplit('.').next().unwrap().to_string();
                self.add(&s, l, "Namespace", format!("Namespace {s}"));
            }
            types.sort_by(|a, b| compare(a, b, true));
            for t in types {
                let t = t.split('`').next().unwrap();
                self.add(quote(t, q), t.rsplit('.').next().unwrap(), "Type", t);
            }
            return;
        }
        let mut l: Vec<(String, String, String)> = vec![];
        for (a, full) in &acc {
            if starts(a, p) {
                l.push((full.rsplit(['.', '+']).next().unwrap().to_string(), a.to_string(), full.to_string()));
            }
        }
        for n in &known {
            if !n.contains('.') || !short {
                continue;
            }
            let s = n.rsplit(['.', '+']).next().unwrap().split('`').next().unwrap();
            let bare = s.strip_suffix("Attribute").filter(|b| !b.is_empty());
            if starts(s, p) && !l.iter().any(|x| x.2 == *n) {
                let text = match bare {
                    // Attributes are written without the ending.
                    Some(b) if n.starts_with("System.Management.Automation.") => b.to_string(),
                    _ => n.split('`').next().unwrap().to_string(),
                };
                l.push((s.to_string(), text, n.clone()));
            }
        }
        for n in ATTRIBUTES.iter().map(|a| a.2) {
            if starts(n, p) && !l.iter().any(|x| x.1.eq_ignore_ascii_case(n)) {
                l.push((format!("{n}Attribute"), n.to_string(), format!("System.Management.Automation.{n}Attribute")));
            }
        }
        if !p.is_empty() {
            let mut spaces: Vec<&str> = known.iter().filter_map(|n| n.split_once('.').map(|x| x.0)).collect();
            spaces.dedup();
            for s in spaces {
                if starts(s, p) && !l.iter().any(|x| x.1 == s) {
                    l.push((s.into(), s.into(), String::new()));
                }
            }
        }
        // Classes and enums of the input and of the session.
        let t: String = self.text.iter().collect();
        let mut it = t.split(|c: char| !is_name(c));
        while let Some(w) = it.next() {
            if w.eq_ignore_ascii_case("class") || w.eq_ignore_ascii_case("enum") {
                if let Some(n) = it.next().filter(|n| !n.is_empty() && starts(n, p)) {
                    l.push((n.into(), n.into(), n.into()));
                }
            }
        }
        let mut s = Some(self.sh.scope.clone());
        while let Some(x) = s {
            for t in x.types.borrow().iter().flat_map(|t| t.values()) {
                let n = t.full_name();
                if starts(&n, p) && !l.iter().any(|x| x.1 == n) {
                    l.push((n.clone(), n.clone(), n));
                }
            }
            s = x.parent.clone();
        }
        l.sort_by(|a, b| compare(&a.0, &b.0, true).then(a.1.len().cmp(&b.1.len())));
        for (list, text, full) in l {
            if full.is_empty() {
                self.add(&text, list, "Namespace", format!("Namespace {text}"));
            } else {
                self.add(quote(&text, q), list, "Type", full);
            }
        }
    }

    // ---- hash keys and enums -----------------------------------------------

    fn keys(&mut self, p: &str) {
        let n = self.scan.frames.len();
        if n < 2 {
            return;
        }
        let up = self.scan.frames[n - 2].seg.clone();
        let used = self.scan.frame().keys.clone();
        let texts: Vec<String> = up.words.iter().map(|w| self.slice(w.start, w.end)).collect();
        // `[pscustomobject]@{` has free keys, `[class]@{` those of the type.
        let last = up.words.last().map(|w| self.slice(w.start, w.end)).unwrap_or_default();
        if let Some(t) = last.strip_prefix('[').and_then(|t| t.split_once(']')).map(|t| t.0.to_string()) {
            if !matches!(t.to_ascii_lowercase().as_str(), "pscustomobject" | "ordered" | "hashtable" | "psobject") {
                self.type_keys(&t, p, &used);
            }
            return;
        }
        let Some(first) = texts.iter().find(|t| !matches!(t.as_str(), "&" | ".")).filter(|_| texts.len() > 1) else { return };
        let name = match self.sh.try_resolve(&unquote(first)) {
            Ok(Some(CommandRef::Cmdlet(m, _))) => m.name.to_ascii_lowercase(),
            _ => return,
        };
        let param = texts[..texts.len() - 1].iter().rev().find(|t| t.starts_with('-')).map(|t| t[1..].to_ascii_lowercase()).unwrap_or_default();
        if name == "new-object" || name == "new-ciminstance" {
            let mut t = texts.iter().skip(1).filter(|t| !t.starts_with('-'));
            if let Some(t) = t.next().cloned() {
                self.type_keys(&unquote(&t), p, &used);
            }
            return;
        }
        let Some((_, _, keys)) = HASH_KEYS.iter().find(|k| k.0.split(' ').any(|c| c == name) && (k.1.is_empty() || !param.is_empty() && k.1.starts_with(&param))) else { return };
        for (n, tip) in *keys {
            if starts(n, p) && !used.iter().any(|u| u.eq_ignore_ascii_case(n)) {
                self.add(*n, *n, "Property", *tip);
            }
        }
    }

    fn type_keys(&mut self, t: &str, p: &str, used: &[String]) {
        let i = Infer { sh: self.sh, text: &self.text, scan: &self.scan, depth: 0 }.instance(t);
        match i {
            Some(Inf::Val(v)) => self.members_of(&v, p, false),
            Some(Inf::Instance(c)) => {
                for d in c.chain().iter().flat_map(|c| c.props.iter().filter(|d| !d.hidden && !d.is_static).map(|d| (d.name.clone(), type_text(&d.ty))).collect::<Vec<_>>()).collect::<Vec<_>>() {
                    if starts(&d.0, p) {
                        self.add(&*d.0, &*d.0, "Property", format!("{} {}", d.1, d.0));
                    }
                }
            }
            _ => {}
        }
        self.items.retain(|c| !used.iter().any(|u| u.eq_ignore_ascii_case(&c.list)));
    }

    /// The enum type of the variable that gets the value at the cursor.
    fn assigned_enum(&mut self) -> Option<Rc<EnumDef>> {
        if self.scan.frame().open == 'H' {
            return None;
        }
        let a = self.scan.seg().assigns.clone()?;
        let (ty, name) = match a.strip_prefix('[') {
            Some(r) => {
                let (t, n) = r.split_once(']')?;
                (Some(t.to_string()), n.trim().to_string())
            }
            None => (None, a.clone()),
        };
        if let Some(t) = ty {
            return enum_of(&self.sh.resolve_type(&t)?);
        }
        let n = name.strip_prefix('$')?;
        if n.contains('.') {
            let e = match rsh_core::parser::parse(&name, None).ok().and_then(|_| Infer { sh: self.sh, text: &self.text, scan: &self.scan, depth: 0 }.expr_text(&name)) {
                Some(Inf::Val(Value::Enum(d, _))) => Some(d),
                _ => None,
            };
            return e;
        }
        let n = n.rsplit(':').next()?;
        if let Some(t) = self.scan.assigns.iter().rev().find(|a| a.name.eq_ignore_ascii_case(n)).and_then(|a| a.ty.clone()) {
            return enum_of(&self.sh.resolve_type(&t)?);
        }
        if n.to_ascii_lowercase().ends_with("preference") && self.sh.get_var(n).is_some() {
            return enum_def(if n.eq_ignore_ascii_case("ConfirmPreference") { "System.Management.Automation.ConfirmImpact" } else { "System.Management.Automation.ActionPreference" });
        }
        match self.sh.get_var(n) {
            Some(Value::Enum(d, _)) => Some(d),
            _ => None,
        }
    }

    /// `$x.DayOfWeek -eq `
    fn compared_enum(&mut self) -> Option<Rc<EnumDef>> {
        let w = self.scan.seg().words.clone();
        if w.len() < 3 {
            return None;
        }
        let op = self.slice(w[w.len() - 2].start, w[w.len() - 2].end).to_ascii_lowercase();
        let op = op.trim_start_matches('-').trim_start_matches(['c', 'i']);
        if !matches!(op, "eq" | "ne" | "gt" | "ge" | "lt" | "le" | "n" | "in" | "notin" | "contains" | "ontains" | "like" | "match") {
            return None;
        }
        let l = w[w.len() - 3];
        match self.infer(l.start, l.end) {
            Some(Inf::Val(Value::Enum(d, _))) => Some(d),
            _ => None,
        }
    }

    fn enum_text(&mut self, d: &EnumDef, p: &str, q: Option<char>) {
        let mut l: Vec<&Rc<str>> = d.members.iter().map(|m| &m.0).collect();
        l.sort_by(|a, b| compare(a, b, true));
        for n in l {
            if starts(n, p) {
                let t = quote(n, q.or(Some('\'')));
                self.items.push(Candidate { text: t.clone(), list: t.clone(), kind: "Text", tip: t });
            }
        }
    }

    // ---- commands ----------------------------------------------------------

    fn commands(&mut self, p: &str, q: Option<char>, paths: bool, module: Option<&str>) {
        let drive = p.as_bytes().get(1) == Some(&b':');
        if p.contains(['\\', '/']) || drive || p == "~" || p.starts_with('.') {
            // `Module\Name` names a command exactly.
            if let Some((m, c)) = p.split_once('\\').filter(|(m, c)| !drive && !m.is_empty() && !m.starts_with(['.', '~']) && !c.contains('\\')) {
                let known = Shell::is_builtin_module(m) || self.sh.modules.iter().any(|x| x.name.eq_ignore_ascii_case(m));
                if known {
                    let m = m.to_string();
                    self.commands(c, q, false, Some(&m));
                    for i in &mut self.items {
                        i.text = format!("{m}\\{}", i.text);
                    }
                    return;
                }
            }
            if paths {
                self.paths(p, q, PathOpts { command: true, ..Default::default() });
            }
            return;
        }
        let w = Wildcard::new(&format!("{p}*"), true);
        // Name, tooltip source.
        let mut l: Vec<(String, Option<String>)> = vec![];
        let mut seen: FxHashSet<String> = FxHashSet::default();
        for a in self.sh.all_aliases() {
            if w.is_match(&a.name) && module.is_none() && seen.insert(a.name.to_lowercase()) {
                l.push((a.name.to_string(), Some(a.target.to_string())));
            }
        }
        for f in self.sh.all_functions() {
            if w.is_match(&f.name) && module.is_none_or(|m| f.module.as_ref().is_some_and(|x| x.name.eq_ignore_ascii_case(m))) && seen.insert(f.name.to_lowercase()) {
                l.push((f.name.to_string(), None));
            }
        }
        for (n, m, _) in all_cmdlet_names() {
            if w.is_match(n) && module.is_none_or(|x| x.eq_ignore_ascii_case(m)) && self.sh.cmdlets.contains_key(n.to_ascii_lowercase().as_str()) && seen.insert(n.to_lowercase()) {
                l.push((n.to_string(), None));
            }
        }
        // Functions defined further up in the input.
        let t: String = self.text.iter().collect();
        let mut it = t.split(|c: char| c.is_whitespace() || matches!(c, '{' | '(' | ';'));
        while let Some(x) = it.next() {
            if x.eq_ignore_ascii_case("function") || x.eq_ignore_ascii_case("filter") {
                if let Some(n) = it.next().filter(|n| !n.is_empty() && w.is_match(n)) {
                    if module.is_none() && seen.insert(n.to_lowercase()) {
                        l.push((n.to_string(), Some(n.to_string())));
                    }
                }
            }
        }
        if module.is_none() && !p.is_empty() {
            for (n, full) in programs(&w) {
                let text = if seen.insert(n.to_lowercase()) { n.clone() } else { full.clone() };
                l.push((text, Some(full)));
            }
        }
        l.sort_by(|a, b| {
            let k = |x: &(String, Option<String>)| x.0.rsplit('\\').next().unwrap().to_string();
            compare(&k(a), &k(b), true).then(a.0.len().cmp(&b.0.len()))
        });
        for (n, tip) in l {
            let list = n.rsplit('\\').next().unwrap().to_string();
            let tip = match tip {
                Some(t) => t,
                None => command_meta(self.sh, &n).map_or(n.clone(), |m| {
                    let s = syntax(&m).join("\n");
                    if m.is_cmdlet { format!("\n{s}\n") } else { s }
                }),
            };
            let mut text = quote(&n, q);
            if text.starts_with(['\'', '"']) && q.is_none() && paths {
                text = format!("& {text}");
            }
            self.add(text, list, "Command", tip);
        }
        if paths && !p.contains(['*', '?']) && self.items.is_empty() && module.is_none() {
            self.paths(p, q, PathOpts { command: true, ..Default::default() });
        }
    }

    /// Name and metadata of the command at the cursor.
    fn command(&mut self) -> Option<(String, Option<Rc<CmdMeta>>, usize)> {
        let seg = self.scan.seg().clone();
        let i = matches!(self.slice(seg.words[0].start, seg.words[0].end).as_str(), "&" | "." | "return" | "throw") as usize;
        let w = seg.words.get(i)?;
        let name = unquote(&self.slice(w.start, w.end));
        if let Some(m) = command_meta(self.sh, &name) {
            return Some((name, Some(m), i));
        }
        // A function from the text that has not run yet.
        let m = self.local_function(&name);
        Some((name, m, i))
    }

    fn local_function(&mut self, name: &str) -> Option<Rc<CmdMeta>> {
        let t: String = self.text.iter().collect();
        let low = t.to_ascii_lowercase();
        let mut from = 0;
        while let Some(i) = low[from..].find("function ") {
            let at = from + i;
            from = at + 9;
            let rest = &t[from..];
            let n = rest.trim_start();
            if !(starts(n, name) && !n[name.len().min(n.len())..].starts_with(|c: char| is_name(c) || c == '-')) {
                continue;
            }
            // The end of the body is where the text parses.
            for (j, _) in t[at..].match_indices('}') {
                if let Ok(b) = rsh_core::parser::parse(&t[at..at + j + 1], None) {
                    if let Some(rsh_core::ast::StmtKind::Function(f)) = b.end.as_ref().and_then(|e| e.first()).map(|s| &s.kind) {
                        return self.sh.block_meta(name, &f.body).ok();
                    }
                }
            }
        }
        None
    }

    /// Assigns the words before the cursor to parameters.
    fn bind(&mut self, m: &CmdMeta, first: usize) -> Bound {
        let seg = self.scan.seg().clone();
        let mut b = Bound { used: vec![], common: vec![], valid: u64::MAX, slot: Slot::Pos(0), named: vec![] };
        let mut open: Option<Slot> = None;
        let mut pos = 0;
        let n = seg.words.len();
        for (i, w) in seg.words.iter().enumerate().skip(first + 1) {
            let last = i == n - 1;
            if w.joined {
                continue;
            }
            let t = self.slice(w.start, w.end);
            let name = t.strip_prefix('-').filter(|r| r.starts_with(|c: char| c.is_alphabetic()));
            if let Some(name) = name {
                let (name, value) = match name.split_once(':') {
                    Some((n, v)) => (n, Some(v)),
                    None => (name, None),
                };
                if last && value.is_none() {
                    break;
                }
                open = None;
                match find_param(m, name) {
                    Ok(Found::Param(k)) => {
                        b.used.push(k);
                        if m.params[k].mask != 0 {
                            b.valid &= m.params[k].mask as u64;
                        }
                        b.slot = Slot::Param(k);
                        b.named.push((m.params[k].name.to_string(), unquote(value.unwrap_or("true"))));
                        if !m.params[k].is_switch && value.is_none() {
                            open = Some(b.slot);
                        }
                    }
                    Ok(Found::Common(k)) => {
                        b.common.push(k);
                        b.slot = Slot::Common(k);
                        if !matches!(k, 0 | 1 | 12 | 13) && value.is_none() {
                            open = Some(b.slot);
                        }
                    }
                    Err(_) => {}
                }
                continue;
            }
            match open.take() {
                Some(s) => {
                    b.slot = s;
                    if let (Slot::Param(_), Some(x)) = (s, b.named.last_mut()) {
                        x.1 = unquote(&t);
                    }
                }
                None => {
                    b.slot = Slot::Pos(pos);
                    pos += 1;
                    if !last {
                        if let Some(k) = positional(m, &b, 0) {
                            b.named.push((m.params[k].name.to_string(), unquote(&t)));
                        }
                    }
                }
            }
        }
        // Positional parameters are looked up once the named ones are known.
        if let Slot::Pos(p) = b.slot {
            if let Some(k) = positional(m, &b, p) {
                b.slot = Slot::Param(k);
            }
            for q in 0..p {
                if let Some(k) = positional(m, &b, q) {
                    b.valid &= if m.params[k].mask != 0 { m.params[k].mask as u64 } else { u64::MAX };
                }
            }
        }
        b
    }

    fn parameters(&mut self, w: &str) {
        let Some((name, m, first)) = self.command() else { return };
        let p = &w[1..];
        if m.is_none() {
            self.native(&name, w);
            return;
        }
        let m = m.unwrap();
        let b = self.bind(&m, first);
        let positional: Vec<usize> = (0..8).map_while(|i| positional_used(&m, &b, i, self)).collect();
        let pat = Wildcard::new(&format!("{p}*"), true);
        let free = |i: usize, x: &ParamMeta| !x.hidden && !b.used.contains(&i) && !positional.contains(&i) && (x.mask as u64 & b.valid != 0 || x.mask == 0);
        for (i, x) in m.params.iter().enumerate() {
            if free(i, x) && pat.is_match(&x.name) {
                let ty = if x.is_switch { "switch".into() } else { type_text(&x.ty) };
                self.add(format!("-{}", x.name), &*x.name, "ParameterName", format!("[{ty}] {}", x.name));
            }
        }
        let own = self.items.len();
        if m.is_cmdlet || m.advanced {
            for (i, (n, _)) in COMMON_PARAMS.iter().enumerate() {
                if i == 14 || matches!(i, 12 | 13) && !m.should_process || b.common.contains(&i) || !pat.is_match(n) {
                    continue;
                }
                let ty = match i {
                    0 | 1 | 12 | 13 => "switch",
                    2..=5 => "ActionPreference",
                    10 => "int",
                    _ => "string",
                };
                self.add(format!("-{n}"), *n, "ParameterName", format!("[{ty}] {n}"));
            }
        }
        if own == 0 && self.items.is_empty() {
            for (i, x) in m.params.iter().enumerate() {
                for a in x.aliases.iter().filter(|a| free(i, x) && pat.is_match(a)) {
                    self.add(format!("-{a}"), &**a, "ParameterName", format!("[{}] {}", type_text(&x.ty), x.name));
                }
            }
        }
    }

    // ---- arguments ---------------------------------------------------------

    fn argument(&mut self, p: &str, q: Option<char>) {
        let Some((name, m, first)) = self.command() else { return };
        let Some(m) = m else {
            self.native(&name, p);
            if self.items.is_empty() {
                self.paths(p, q, PathOpts::default());
            }
            return;
        };
        let b = self.bind(&m, first);
        let lname = m.name.to_ascii_lowercase();
        let i = match b.slot {
            Slot::Param(i) => i,
            Slot::Common(2..=5) => {
                if let Some(d) = enum_def("System.Management.Automation.ActionPreference") {
                    self.enum_values(&d, p, q);
                }
                return;
            }
            Slot::Common(6..=11) => {
                let v = p.trim_start_matches('+').to_string();
                self.variable_names(&v, q);
                return;
            }
            _ => {
                self.paths(p, q, PathOpts::default());
                return;
            }
        };
        let pm = &m.params[i];
        let lparam = pm.name.to_ascii_lowercase();
        let reg = self.sh.ext.get::<Completers>("argument-completers");
        let sb = {
            let r = reg.params.borrow();
            let typed = name.to_ascii_lowercase();
            r.get(&format!("{lname}:{lparam}")).or_else(|| r.get(&format!("{typed}:{lparam}"))).or_else(|| r.get(&lparam)).cloned()
        };
        if let Some(sb) = sb.or_else(|| pm.completer.clone()) {
            let bound = PsHash::table();
            for (k, v) in &b.named {
                if !k.eq_ignore_ascii_case(&pm.name) {
                    bound.set_str(k, Value::str(v));
                }
            }
            let ast = self.command_ast();
            let r = crate::shell::call(self.sh, &sb, &[Value::str(&*m.name), Value::str(&*pm.name), Value::str(p), ast, Value::hash(bound)]);
            self.script_results(r);
            if !self.items.is_empty() {
                return;
            }
        }
        for v in &pm.validate {
            if let Validate::Set { values, .. } = v {
                for v in values {
                    if starts(v, p) {
                        self.value(v, q);
                    }
                }
                return;
            }
        }
        if !pm.completions.is_empty() {
            for v in &pm.completions {
                if starts(v, p) {
                    self.value(v, q);
                }
            }
            return;
        }
        if let Some(d) = enum_of(&pm.ty) {
            self.enum_values(&d, p, q);
            return;
        }
        if matches!(pm.ty, Ty::Bool) || pm.is_switch {
            for v in ["$true", "$false"] {
                if starts(v, p) {
                    self.add(v, &v[1..], "Variable", v);
                }
            }
            return;
        }
        if self.known(&lname, &lparam, p, q, &b) {
            return;
        }
        let t = pm.ty.full_name();
        if matches!(t.as_str(), "System.Int32" | "System.Int64" | "System.UInt32" | "System.UInt64" | "System.Double" | "System.DateTime" | "System.TimeSpan" | "System.Management.Automation.ScriptBlock" | "System.Management.Automation.PSCredential") {
            return;
        }
        let opts = PathOpts { literal: lparam == "literalpath", containers: matches!(lname.as_str(), "set-location" | "push-location"), ..Default::default() };
        self.paths(p, q, opts);
    }

    fn value(&mut self, v: &str, q: Option<char>) {
        self.add(quote(v, q), v, "ParameterValue", v);
    }
    fn values<S: AsRef<str>>(&mut self, l: impl IntoIterator<Item = S>, p: &str, q: Option<char>) {
        let w = Wildcard::new(&format!("{p}*"), true);
        for v in l {
            if w.is_match(v.as_ref()) {
                self.value(v.as_ref(), q);
            }
        }
    }
    fn enum_values(&mut self, d: &EnumDef, p: &str, q: Option<char>) {
        let mut l: Vec<Rc<str>> = d.members.iter().map(|m| m.0.clone()).collect();
        l.sort_by(|a, b| compare(a, b, true));
        for n in l {
            if starts(&n, p) {
                self.value(&n, q);
            }
        }
    }
    fn variable_names(&mut self, p: &str, q: Option<char>) {
        let l: Vec<String> = self.vars().into_iter().map(|v| v.0).collect();
        self.values(l, p, q);
    }

    fn modules(&mut self, p: &str, q: Option<char>, available: bool) {
        let w = Wildcard::new(&format!("{p}*"), true);
        let mut l: Vec<(String, String)> = self.sh.modules.iter().map(|m| (m.name.to_string(), format!("ModuleType: {}\nPath: {}", m.kind, m.path))).collect();
        if available {
            l.extend(rsh_core::module::available_modules().into_iter().map(|(n, p)| (n, format!("Path: {}", p.display()))));
            l.extend(all_cmdlet_names().into_iter().filter(|c| !c.1.is_empty()).map(|c| (c.1.to_string(), "ModuleType: Manifest".into())));
        }
        l.sort_by(|a, b| compare(&a.0, &b.0, true));
        l.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
        for (n, tip) in l {
            if w.is_match(&n) {
                self.add(quote(&n, q), &n, "ParameterValue", tip);
            }
        }
    }

    /// Column of what a command returns.
    fn listed(&mut self, cmd: &str, args: &[(&str, Value)], prop: &str) -> Vec<String> {
        let r = self.sh.call_command(cmd, args, None).unwrap_or_default();
        let mut l: Vec<String> = r.iter().filter_map(|v| self.sh.get_member(v, prop).ok()).map(|v| v.to_str().to_string()).filter(|s| !s.is_empty()).collect();
        l.sort_by(|a, b| compare(a, b, true));
        l.dedup();
        l
    }

    /// Arguments with a meaning the parameter type does not tell.
    fn known(&mut self, cmd: &str, param: &str, p: &str, q: Option<char>, b: &Bound) -> bool {
        let (verb, noun) = cmd.split_once('-').unwrap_or((cmd, ""));
        match (cmd, param) {
            (_, "encoding") => self.values(ENCODINGS, p, q),
            ("get-command" | "get-help" | "help" | "trace-command" | "show-command", "name") | ("get-alias" | "export-alias", "definition") | ("set-alias" | "new-alias", "value") => {
                self.commands(p, q, false, None);
            }
            ("start-process", "filepath") => {
                self.commands(p, q, true, None);
                if q.is_none() {
                    for c in &mut self.items {
                        c.text = c.text.trim_start_matches("& ").to_string();
                    }
                }
                self.items.retain(|c| c.kind != "Command" || c.list.contains('.'));
            }
            ("get-command", "noun") => {
                let mut l: Vec<String> = all_cmdlet_names().iter().filter_map(|c| c.0.split_once('-').map(|x| x.1.to_string())).collect();
                l.sort_by(|a, b| compare(a, b, true));
                l.dedup();
                self.values(l, p, q);
            }
            ("get-command" | "get-verb", "verb") => {
                let l = self.listed("Get-Verb", &[], "Verb");
                self.values(l, p, q);
            }
            (_, "name") if noun == "alias" => {
                let l: Vec<Rc<str>> = self.sh.all_aliases().iter().map(|a| a.name.clone()).collect();
                self.values(l, p, q);
            }
            (_, "name") if noun == "variable" => self.variable_names(p, q),
            (_, "variable") if cmd == "tee-object" => self.variable_names(p, q),
            ("get-module" | "remove-module" | "import-module" | "test-modulemanifest" | "get-command" | "update-module" | "uninstall-module" | "get-installedmodule" | "save-help" | "update-help", "name" | "module") if !(cmd == "get-command" && param == "name") => {
                if cmd == "import-module" && p.contains(['\\', '/', ':']) {
                    return false;
                }
                let available = !matches!(cmd, "remove-module" | "get-module") || b.named.iter().any(|n| n.0.eq_ignore_ascii_case("ListAvailable"));
                self.modules(p, q, available);
            }
            (_, "name") if noun == "process" => {
                let l = self.listed("Get-Process", &[], "ProcessName");
                self.values(l, p, q);
            }
            (_, "id") if noun == "process" || cmd == "wait-process" => self.ids("Get-Process", "ProcessName", p, q),
            (_, "id") if noun == "job" => self.ids("Get-Job", "Name", p, q),
            (_, "name") if noun == "job" && verb != "start" => {
                let l = self.listed("Get-Job", &[], "Name");
                self.values(l, p, q);
            }
            (_, "id") if noun == "history" => {
                let l: Vec<(i64, Rc<str>)> = self.sh.state.history.iter().rev().map(|h| (h.id, h.text.clone())).collect();
                for (i, t) in l {
                    if i.to_string().starts_with(p) {
                        self.add(i.to_string(), format!("{i} - {t}"), "ParameterValue", &*t);
                    }
                }
            }
            (_, "name" | "displayname" | "dependentservices") if noun == "service" && verb != "new" => {
                let prop = if param == "displayname" { "DisplayName" } else { "Name" };
                let l = self.listed("Get-Service", &[], prop);
                self.values(l, p, q);
            }
            ("get-psdrive" | "remove-psdrive", "name") | (_, "psdrive") => {
                let mut l: Vec<Rc<str>> = self.sh.state.drives.iter().map(|d| d.name.clone()).collect();
                l.sort_by(|a, b| compare(a, b, true));
                self.values(l, p, q);
            }
            (_, "psprovider") => {
                let l = self.listed("Get-PSProvider", &[], "Name");
                self.values(l, p, q);
            }
            ("new-object", "typename") | ("update-typedata" | "get-typedata" | "remove-typedata", "typename") => self.types(p, true, q),
            ("select-object" | "sort-object" | "where-object" | "group-object" | "measure-object" | "compare-object" | "format-table" | "format-list" | "format-wide" | "format-custom" | "convertto-html" | "select-xml", "property" | "expandproperty" | "excludeproperty" | "groupby") | ("foreach-object", "membername") => {
                for v in self.piped().into_iter().take(20) {
                    self.members_of(&v, p, false);
                }
                if cmd == "foreach-object" {
                    return true;
                }
            }
            ("get-member", "name") => {
                for v in self.piped().into_iter().take(1) {
                    self.members_of(&v, p, true);
                }
                for c in &mut self.items {
                    c.text = c.text.trim_end_matches('(').to_string();
                }
            }
            ("get-itemproperty" | "get-itempropertyvalue" | "set-itemproperty" | "remove-itemproperty" | "clear-itemproperty" | "rename-itemproperty" | "copy-itemproperty" | "move-itemproperty", "name") => {
                let path = b.named.iter().find(|n| matches!(n.0.to_ascii_lowercase().as_str(), "path" | "literalpath")).map_or(".".into(), |n| n.1.clone());
                if let Ok(l) = self.sh.locate_path(&path) {
                    let mut v: Vec<String> = match l.prov.clone().props(self.sh, &l) {
                        Ok(v) => v.into_iter().map(|x| x.0).collect(),
                        Err(_) => match l.prov.clone().item(self.sh, &l) {
                            Ok(i) => self.sh.prop_names(&i).unwrap_or_default().iter().map(|n| n.to_string()).collect(),
                            Err(_) => vec![],
                        },
                    };
                    v.sort_by(|a, b| compare(a, b, true));
                    self.values(v, p, q);
                }
            }
            ("new-item", "itemtype") => {
                let path = b.named.iter().find(|n| n.0.eq_ignore_ascii_case("path")).map_or(".".into(), |n| n.1.clone());
                if self.sh.locate_path(&path).map_or(true, |l| l.is_fs()) {
                    self.values(["Directory", "File", "HardLink", "Junction", "SymbolicLink"], p, q);
                }
            }
            (_, "scope") => self.values(["Global", "Local", "Script"], p, q),
            ("get-culture" | "get-uiculture", "name") => {
                let l = self.listed("Get-Culture", &[("ListAvailable", Value::Bool(true))], "Name");
                self.values(l, p, q);
            }
            ("get-timezone" | "set-timezone", "id" | "name") => {
                let l = self.listed("Get-TimeZone", &[("ListAvailable", Value::Bool(true))], if param == "id" { "Id" } else { "StandardName" });
                self.values(l, p, q);
            }
            ("set-psreadlinekeyhandler", "function") => {
                let mut l: Vec<&str> = crate::funcs::ALL.iter().map(|f| f.0.name()).collect();
                l.sort_by(|a, b| compare(a, b, true));
                self.values(l, p, q);
            }
            ("get-verb", "group") => self.values(["Common", "Communications", "Data", "Diagnostic", "Lifecycle", "Other", "Security"], p, q),
            _ => return false,
        }
        true
    }

    /// Numbers with the name they belong to.
    fn ids(&mut self, cmd: &str, prop: &str, p: &str, q: Option<char>) {
        let r = self.sh.call_command(cmd, &[], None).unwrap_or_default();
        let mut l: Vec<(String, String)> = vec![];
        for v in &r {
            if let (Ok(i), Ok(n)) = (self.sh.get_member(v, "Id"), self.sh.get_member(v, prop)) {
                l.push((i.to_str().to_string(), n.to_str().to_string()));
            }
        }
        l.sort_by(|a, b| compare(&a.1, &b.1, true));
        for (i, n) in l {
            if i.starts_with(p) || !p.is_empty() && starts(&n, p) {
                self.add(quote(&i, q), format!("{i} - {n}"), "ParameterValue", format!("{i} - {n}"));
            }
        }
    }

    // ---- script completers -------------------------------------------------

    /// What completers get to know about the command.
    fn command_ast(&mut self) -> Value {
        let seg = self.scan.seg().clone();
        let extent = |c: &Self, a: usize, b: usize| {
            let t = c.slice(a, b);
            obj("System.Management.Automation.Language.InternalScriptExtent", [("Text", Value::str(&t)), ("StartOffset", Value::Int(a as i32)), ("EndOffset", Value::Int(b as i32)), ("ToString", Value::str(&t))])
        };
        let words: Vec<Word> = seg.words.iter().copied().filter(|w| w.end > w.start).collect();
        let mut parts = vec![];
        for w in &words {
            let t = self.slice(w.start, w.end);
            let x = extent(self, w.start, w.end);
            parts.push(match t.strip_prefix('-').filter(|n| n.starts_with(|c: char| c.is_alphabetic())) {
                Some(n) => obj("System.Management.Automation.Language.CommandParameterAst", [("ParameterName", Value::str(n)), ("Argument", Value::Null), ("Extent", x), ("ToString", Value::str(&t))]),
                None => obj("System.Management.Automation.Language.StringConstantExpressionAst", [("Value", Value::str(unquote(&t))), ("Extent", x), ("ToString", Value::str(&t))]),
            });
        }
        let (a, b) = (words.first().map_or(self.cur, |w| w.start), words.last().map_or(self.cur, |w| w.end));
        let t = self.slice(a, b);
        let x = extent(self, a, b);
        obj("System.Management.Automation.Language.CommandAst", [("CommandElements", Value::array(parts)), ("Extent", x), ("ToString", Value::str(&t))])
    }

    fn native(&mut self, name: &str, w: &str) {
        let low = name.rsplit(['\\', '/']).next().unwrap_or(name).to_ascii_lowercase();
        let bare = low.strip_suffix(".exe").unwrap_or(&low).to_string();
        let reg = self.sh.ext.get::<Completers>("argument-completers");
        let sb = {
            let r = reg.native.borrow();
            r.get(&low).or_else(|| r.get(&bare)).or_else(|| r.get(&format!("{bare}.exe"))).cloned()
        };
        if let Some(sb) = sb {
            let ast = self.command_ast();
            let r = crate::shell::call(self.sh, &sb, &[Value::str(w), ast, Value::Int(self.cur as i32)]);
            self.script_results(r);
        }
    }

    fn script_results(&mut self, r: R<Vec<Value>>) {
        for v in r.unwrap_or_default() {
            if v.type_name().ends_with("CompletionResult") {
                let g = |sh: &mut Shell, n: &str| sh.get_member(&v, n).map(|v| v.to_str().to_string()).unwrap_or_default();
                let (text, list, kind, tip) = (g(self.sh, "CompletionText"), g(self.sh, "ListItemText"), g(self.sh, "ResultType"), g(self.sh, "ToolTip"));
                let kind = KINDS.iter().find(|k| **k == kind).copied().unwrap_or("Text");
                self.add(text, list, kind, tip);
            } else if !v.is_null() {
                let t = v.to_str();
                self.add(&*t, &*t, "Text", &*t);
            }
        }
    }

    // ---- paths -------------------------------------------------------------

    fn paths(&mut self, p: &str, q: Option<char>, o: PathOpts) {
        let p = p.replace('/', "\\");
        // Folder as typed and start of the name.
        let (dir, leaf) = match p.rfind('\\') {
            Some(i) => (p[..=i].to_string(), p[i + 1..].to_string()),
            None => match p.split_once(':') {
                Some((d, l)) if self.sh.find_drive(d).is_some() => (format!("{d}:\\"), l.to_string()),
                _ => (String::new(), p.clone()),
            },
        };
        let mut show = if dir.is_empty() { ".\\".to_string() } else { dir.clone() };
        if let Some((d, rest)) = dir.split_once(':') {
            // Drives keep their own spelling.
            if let Some(x) = self.sh.find_drive(d) {
                show = format!("{}:{rest}", if d.len() == 1 { d } else { &x.name });
            }
        }
        if show.starts_with("~\\") {
            show = format!("{}{}", rsh_core::state::home().trim_end_matches('\\'), &show[1..]);
        }
        let mut bases = vec![];
        if Wildcard::has_wildcards(&dir) && !o.literal {
            for l in self.sh.expand_path(dir.trim_end_matches('\\'), false, true).unwrap_or_default() {
                bases.push((format!("{}\\", l.display().trim_end_matches('\\')), l));
            }
        } else if let Ok(l) = self.sh.locate_path(if show == ".\\" { "." } else { &show }) {
            bases.push((show, l));
        }
        let pat = (Wildcard::has_wildcards(&leaf) && !leaf.contains('[')).then(|| Wildcard::new(&format!("{leaf}*"), true));
        for (show, l) in bases {
            let mut v = l.prov.clone().names(self.sh, &l.path).unwrap_or_default();
            v.retain(|(n, dir)| (*dir || !o.containers) && pat.as_ref().map_or_else(|| starts(n, &leaf), |w| w.is_match(n)));
            v.sort_by(|a, b| compare(&a.0, &b.0, true));
            for (n, dir) in v {
                let full = l.child(&n);
                let mut t = format!("{show}{n}");
                if !o.literal && !o.command && t.contains(['[', ']', '`']) && l.is_fs() {
                    t = t.replace('`', "``").replace('[', "`[").replace(']', "`]");
                }
                let mut text = quote(&t, q);
                if t.starts_with('~') || t.starts_with('-') {
                    text = quote(&t, q.or(Some('\'')));
                }
                if o.command && text.starts_with(['\'', '"']) {
                    text = format!("& {text}");
                }
                let tip = if l.is_fs() { full.path.clone() } else if l.prov.name() == "Registry" { full.path.clone() } else { full.display() };
                self.add(text, n, if dir { "ProviderContainer" } else { "ProviderItem" }, tip);
            }
        }
    }
}

#[derive(Default, Clone, Copy)]
struct PathOpts {
    /// Only folders make sense.
    containers: bool,
    /// The path is run, so quotes need `&`.
    command: bool,
    /// No escaping of wildcard characters.
    literal: bool,
}

/// The parameter that takes the positional argument number `n`.
fn positional(m: &CmdMeta, b: &Bound, n: usize) -> Option<usize> {
    let first = m.default_set as u64 & b.valid;
    let sets = if first != 0 { [first, b.valid] } else { [b.valid, b.valid] };
    let mut rest = None;
    for set in sets {
        let mut l: Vec<(i32, usize, bool)> = m
            .params
            .iter()
            .enumerate()
            .filter(|(i, _)| !b.used.contains(i))
            .filter_map(|(i, p)| p.in_set(set as _).find_map(|s| s.pos.map(|x| (x, i, s.remaining))))
            .collect();
        l.sort();
        l.dedup_by_key(|x| x.0);
        // Parameters that take all remaining arguments come last.
        if let Some(x) = l.get(n).filter(|x| !x.2) {
            return Some(x.1);
        }
        rest = rest.or_else(|| l.last().filter(|x| x.2).map(|x| x.1)).or_else(|| m.params.iter().position(|p| p.in_set(set as _).any(|s| s.remaining)));
    }
    rest
}

/// Parameters that the finished positional arguments went to.
fn positional_used(m: &CmdMeta, b: &Bound, n: usize, c: &C) -> Option<usize> {
    let seg = c.scan.seg();
    let mut open = false;
    let mut count = 0;
    for w in seg.words.iter().skip(1).take(seg.words.len().saturating_sub(2)) {
        let t = c.slice(w.start, w.end);
        if w.joined {
            continue;
        }
        if let Some(name) = t.strip_prefix('-').filter(|r| r.starts_with(|c: char| c.is_alphabetic())) {
            open = !name.contains(':')
                && match find_param(m, name) {
                    Ok(Found::Param(k)) => !m.params[k].is_switch,
                    Ok(Found::Common(k)) => !matches!(k, 0 | 1 | 12 | 13),
                    Err(_) => false,
                };
        } else if !std::mem::take(&mut open) {
            count += 1;
        }
    }
    if n < count { positional(m, b, n) } else { None }
}

thread_local! {
    /// Programs on `PATH`, read at most every few seconds.
    #[allow(clippy::type_complexity)]
    static PROGRAMS: RefCell<Option<(std::ffi::OsString, std::time::Instant, Rc<Vec<(String, String)>>)>> = const { RefCell::new(None) };
}

fn programs(w: &Wildcard) -> Vec<(String, String)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cached = PROGRAMS.with(|p| p.borrow().as_ref().filter(|x| x.0 == path && x.1.elapsed().as_secs() < 30).map(|x| x.2.clone()));
    let all = cached.unwrap_or_else(|| {
        let exts: Vec<String> = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').map(|e| e.to_ascii_lowercase()).chain([".ps1".into()]).filter(|e| !e.is_empty()).collect();
        let mut v = vec![];
        let mut dirs: Vec<String> = vec![];
        for d in std::env::split_paths(&path) {
            let low = d.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
            if low.is_empty() || dirs.contains(&low) {
                continue;
            }
            dirs.push(low);
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.rfind('.').is_some_and(|i| exts.contains(&n[i..].to_ascii_lowercase())) {
                    v.push((n, e.path().to_string_lossy().into_owned()));
                }
            }
        }
        let v = Rc::new(v);
        PROGRAMS.with(|p| *p.borrow_mut() = Some((path, std::time::Instant::now(), v.clone())));
        v
    });
    all.iter().filter(|x| w.is_match(&x.0)).cloned().collect()
}

/// Is this a command name the shell can run?
pub fn similar(sh: &mut Shell, name: &str) -> Vec<String> {
    let low = name.to_lowercase();
    let near = |n: &str| {
        let d = distance(&low, &n.to_lowercase());
        (d <= (low.chars().count() / 4).clamp(1, 3)).then_some(d)
    };
    let mut l: Vec<(usize, String)> = vec![];
    for a in sh.all_aliases() {
        if let Some(d) = near(&a.name) {
            // Aliases of commands that do not exist are no help.
            if d > 0 && matches!(sh.try_resolve(&a.target), Ok(Some(_))) {
                l.push((d, a.name.to_string()));
            }
        }
    }
    l.extend(sh.all_functions().iter().filter_map(|a| near(&a.name).map(|d| (d, a.name.to_string()))));
    l.extend(all_cmdlet_names().iter().filter(|c| sh.cmdlets.contains_key(c.0.to_ascii_lowercase().as_str())).filter_map(|c| near(c.0).map(|d| (d, c.0.to_string()))));
    if low.chars().count() > 2 {
        for (n, _) in programs(&Wildcard::new("*", true)) {
            let stem = n.rsplit_once('.').map_or(n.as_str(), |x| x.0);
            if let Some(d) = near(stem) {
                l.push((d, stem.to_string()));
            }
        }
    }
    l.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(&a.1, &b.1, true)));
    let mut o: Vec<String> = vec![];
    for (_, n) in l {
        if !o.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
            o.push(n);
        }
    }
    o.truncate(5);
    o
}

/// Number of edits between two words; swapped neighbours count once.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > 3 {
        return usize::MAX;
    }
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, r) in d.iter_mut().enumerate() {
        r[0] = i;
    }
    for (j, x) in d[0].iter_mut().enumerate() {
        *x = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = (a[i - 1] != b[j - 1]) as usize;
            let mut v = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[a.len()][b.len()]
}

/// Command and tooltip for the info shown for an alias.
#[allow(dead_code)]
pub fn describe(sh: &mut Shell, name: &str) -> Option<String> {
    let c = sh.try_resolve(name).ok()??;
    Some(CmdInfo { cmd: c, alias: None }.name().to_string())
}
