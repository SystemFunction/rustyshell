//! The parts of the editor that show something below the input: completion,
//! history search, suggestions, help and key lists.

use crate::editor::{starts, Backend, Candidate, Candidates, Ed};
use crate::funcs::{Action, Func, GROUP_TITLES};
use crate::keys::{chord_name, Code, Key};
use crate::lex::Class;
use crate::render::cut;
use rsh_core::host::display_width;
use rsh_core::value::fold;

/// A completion that further presses of Tab continue.
pub struct Tab {
    start: usize,
    items: Vec<Candidate>,
    at: Option<usize>,
    text: Vec<char>,
    cur: usize,
    /// Length of what is inserted now.
    len: usize,
    group: u32,
}

fn find_in(t: &str, pat: &[char], case: bool) -> Option<usize> {
    if pat.is_empty() {
        return None;
    }
    let t: Vec<char> = if case { t.chars().collect() } else { t.chars().map(fold).collect() };
    let p: Vec<char> = if case { pat.to_vec() } else { pat.iter().map(|c| fold(*c)).collect() };
    t.windows(p.len()).position(|w| w == p)
}

/// Text without the quoting that completion adds to names with blanks.
fn unquoted(s: &str) -> String {
    let t = s.strip_prefix("& ").unwrap_or(s);
    match t.chars().next() {
        Some(q @ ('\'' | '"')) => t[1..].strip_suffix(q).unwrap_or(&t[1..]).replace("''", "'"),
        _ => t.to_string(),
    }
}

impl Ed {
    // ---- completion --------------------------------------------------------

    fn candidates(&mut self, be: &mut dyn Backend) -> Option<Candidates> {
        let t = self.line_text();
        let c = be.complete(&t, self.cur).filter(|c| !c.items.is_empty());
        if c.is_none() {
            self.ding();
        }
        c
    }

    pub(crate) fn tab_complete(&mut self, be: &mut dyn Backend, n: i64) {
        let going = self.tab.as_ref().is_some_and(|t| t.cur == self.cur && t.text == self.text);
        if !going {
            self.tab = None;
            let Some(c) = self.candidates(be) else { return };
            self.tab = Some(Tab { start: c.start, len: c.len, items: c.items, at: None, text: vec![], cur: 0, group: self.group });
        }
        let Some(mut t) = self.tab.take() else { return };
        let m = t.items.len() as i64;
        let i = match t.at {
            None if n > 0 => n - 1,
            None => m + n,
            Some(a) => a as i64 + n,
        }
        .rem_euclid(m) as usize;
        let new: Vec<char> = t.items[i].text.chars().collect();
        // Going through the candidates is one step for undo.
        self.group = t.group;
        self.splice(t.start, t.len, &new, t.start + new.len());
        t.len = new.len();
        t.at = Some(i);
        t.text = self.text.clone();
        t.cur = self.cur;
        self.predicted = Some(self.text.clone());
        self.inline = None;
        self.tab = Some(t);
    }

    /// Longest text all candidates start with, if it says more than what is
    /// typed.
    fn common(&self, c: &Candidates) -> Option<String> {
        let typed = unquoted(&self.string(c.start, c.start + c.len));
        let quoted = c.items.iter().any(|i| i.text.contains(['\'', '"']));
        let texts: Vec<Vec<char>> = c.items.iter().map(|i| if quoted { unquoted(&i.text) } else { i.text.clone() }.chars().collect()).collect();
        let first = &texts[0];
        let n = (0..first.len()).take_while(|i| texts.iter().all(|t| t.get(*i).is_some_and(|x| fold(*x) == fold(first[*i])))).count();
        let s: String = first[..n].iter().collect();
        if s.chars().count() <= typed.chars().count() {
            return None;
        }
        Some(if s.contains(' ') && !s.starts_with(['\'', '"']) { format!("'{s}") } else { s })
    }

    pub(crate) fn complete_prefix(&mut self, be: &mut dyn Backend) {
        let again = self.prev == Some(Func::Complete);
        let Some(c) = self.candidates(be) else { return };
        let new = if c.items.len() == 1 { Some(c.items[0].text.clone()) } else { self.common(&c) };
        match new {
            Some(s) => {
                let s: Vec<char> = s.chars().collect();
                self.splice(c.start, c.len, &s, c.start + s.len());
                if c.items.len() > 1 {
                    self.ding();
                }
            }
            None if again => self.show_all(&c.items),
            None => self.ding(),
        }
    }

    pub(crate) fn possible(&mut self, be: &mut dyn Backend) {
        if let Some(c) = self.candidates(be) {
            self.show_all(&c.items);
        }
    }

    fn show_all(&mut self, items: &[Candidate]) {
        if !self.enough(items.len()) {
            return;
        }
        let (w, h) = self.term.size();
        let refs: Vec<&Candidate> = items.iter().collect();
        self.extra = self.grid(&refs, None, w, h.saturating_sub(2).max(1)).0;
    }

    /// Asks before showing a very long list.
    fn enough(&mut self, n: usize) -> bool {
        if n <= self.opts.query_items.max(1) {
            return true;
        }
        self.extra = vec![format!("Show all {n} completions? (y/n) ")];
        self.show();
        let k = self.next_key();
        self.extra.clear();
        k.is_some_and(|k| matches!(k.code, Code::Char('y' | 'Y' | ' ') | Code::Tab))
    }

    /// Lays candidates out in columns. Also returns the number of rows of
    /// the whole grid.
    fn grid(&self, items: &[&Candidate], sel: Option<usize>, width: usize, height: usize) -> (Vec<String>, usize) {
        let cell = items.iter().map(|i| display_width(&i.list)).max().unwrap_or(1).min(width.saturating_sub(2)) + 2;
        let cols = (width / cell).max(1);
        let rows = items.len().div_ceil(cols);
        let at = sel.map_or(0, |s| s % rows);
        let first = if rows > height { (at + 1).saturating_sub(height) } else { 0 };
        let mark = &self.opts.colors[Class::Selection as usize];
        let mut o = Vec::new();
        for r in first..rows.min(first + height) {
            let mut l = String::new();
            for c in 0..cols {
                let i = c * rows + r;
                let Some(it) = items.get(i) else { break };
                let t = cut(&it.list.replace(['\n', '\r'], " "), cell - 2);
                let pad = " ".repeat(cell - display_width(&t));
                if sel == Some(i) {
                    l.push_str(&format!("{mark}{t}\x1b[0m{pad}"));
                } else {
                    l.push_str(&t);
                    l.push_str(&pad);
                }
            }
            o.push(l.trim_end_matches(' ').to_string());
        }
        (o, rows)
    }

    pub(crate) fn menu(&mut self, be: &mut dyn Backend) {
        let Some(c) = self.candidates(be) else { return };
        if c.items.len() == 1 {
            let s: Vec<char> = c.items[0].text.chars().collect();
            self.splice(c.start, c.len, &s, c.start + s.len());
            return;
        }
        if !self.enough(c.items.len()) {
            return;
        }
        let mut len = c.len;
        let mut filter = self.string(c.start, c.start + c.len);
        // What all candidates share does not have to be typed.
        if let Some(s) = self.common(&c).filter(|_| c.items.iter().all(|i| !i.text.contains(['\'', '"']))) {
            let n: Vec<char> = s.chars().collect();
            self.splice(c.start, len, &n, c.start + n.len());
            len = n.len();
            filter = s;
            self.step();
        }
        let (typed, typed_cur) = (self.string(c.start, c.start + len), self.cur);
        let mut filters = vec![filter];
        let mut sel = 0usize;
        let mut accepted = true;
        loop {
            let f: Vec<char> = filters.last().unwrap().chars().collect();
            let items: Vec<&Candidate> = c.items.iter().filter(|i| filters.len() == 1 || starts(&unquoted(&i.text), &f, false) || starts(&i.list, &f, false)).collect();
            sel = sel.min(items.len() - 1);
            let new: Vec<char> = items[sel].text.chars().collect();
            self.splice(c.start, len, &new, c.start + new.len());
            len = new.len();
            let fixed = f.len().min(len);
            self.emphasis = Some((c.start + fixed, c.start + len));
            self.predicted = Some(self.text.clone());
            self.inline = None;
            let (w, h) = self.term.size();
            let tip: Vec<String> = if self.opts.tooltips && !items[sel].tip.is_empty() && items[sel].tip != items[sel].list {
                items[sel].tip.lines().map(|l| l.trim_end().to_string()).skip_while(|l| l.is_empty()).take(6).collect()
            } else {
                vec![]
            };
            let room = h.saturating_sub(2 + if tip.is_empty() { 0 } else { tip.len() + 1 }).max(1);
            let (mut rows, total) = self.grid(&items, Some(sel), w, room);
            if !tip.is_empty() {
                rows.push(String::new());
                rows.extend(tip);
            }
            self.extra = rows;
            self.show();
            let Some(k) = self.next_key() else { return };
            let n = items.len();
            let step = |by: i64| (sel as i64 + by).rem_euclid(n as i64) as usize;
            match k.code {
                Code::Tab if k.shift => sel = step(-1),
                Code::Tab => sel = step(1),
                Code::Char(' ' | '@') if k.ctrl => sel = step(1),
                Code::Down => sel = step(1),
                Code::Up => sel = step(-1),
                Code::Right => {
                    // Next column of the same row, or on to the next row.
                    sel = if sel + total < n { sel + total } else { (sel % total + 1) % total };
                }
                Code::Left => {
                    let r = sel % total;
                    sel = if sel >= total {
                        sel - total
                    } else {
                        let r = if r == 0 { total - 1 } else { r - 1 };
                        r + (n - 1 - r) / total * total
                    };
                }
                Code::Home => sel = 0,
                Code::End => sel = n - 1,
                Code::PageDown => sel = (sel + room).min(n - 1),
                Code::PageUp => sel = sel.saturating_sub(room),
                Code::Enter if !k.ctrl && !k.alt => break,
                Code::Escape => {
                    accepted = false;
                    break;
                }
                Code::Char('g' | 'c') if k.ctrl => {
                    accepted = false;
                    break;
                }
                Code::Backspace if filters.len() > 1 => {
                    filters.pop();
                    sel = 0;
                }
                _ => {
                    if let Some(ch) = k.text().filter(|c| *c != ' ') {
                        let mut f = filters.last().unwrap().clone();
                        f.push(ch);
                        let fc: Vec<char> = f.chars().collect();
                        if c.items.iter().any(|i| starts(&unquoted(&i.text), &fc, false) || starts(&i.list, &fc, false)) {
                            filters.push(f);
                            sel = 0;
                            continue;
                        }
                    }
                    self.queue.push_front(k);
                    break;
                }
            }
        }
        self.extra.clear();
        self.emphasis = None;
        if !accepted {
            let t: Vec<char> = typed.chars().collect();
            self.splice(c.start, len, &t, typed_cur);
        }
    }

    // ---- history search ----------------------------------------------------

    fn history_match(&self, pat: &[char], from: i64, dir: i64) -> Option<(usize, usize)> {
        let mut i = from;
        while i >= 0 && (i as usize) < self.history.items.len() {
            let t = &self.history.items[i as usize].text;
            let old = self.opts.no_duplicates && self.latest.get(t).is_some_and(|l| *l != i as usize);
            if !old {
                if let Some(p) = find_in(t, pat, self.opts.case_sensitive) {
                    return Some((i as usize, p));
                }
            }
            i += dir;
        }
        None
    }

    pub(crate) fn search(&mut self, _be: &mut dyn Backend, dir: i64) {
        self.remember_line();
        let origin = (self.text.clone(), self.cur, self.hist_at);
        let mut dir = dir;
        let mut pat: Vec<char> = Vec::new();
        // Entry and match for every character of the pattern.
        let mut stack: Vec<Option<(usize, usize)>> = Vec::new();
        let mut hit: Option<(usize, usize)> = None;
        let mut failed = false;
        loop {
            if let Some((i, p)) = hit {
                if self.hist_at != i {
                    self.show_entry(i);
                }
                let e = p + pat.len();
                self.cur = if self.opts.cursor_to_end { e } else { p };
                self.emphasis = Some((p, e));
            }
            let s: String = pat.iter().collect();
            self.extra = vec![format!("{}{}-i-search: {s}_", if failed { "failed-" } else { "" }, if dir < 0 { "bck" } else { "fwd" })];
            self.show();
            let Some(k) = self.next_key() else { return };
            let f = match self.keys[0].get(&vec![k]) {
                Some(Action::Do(f)) => Some(*f),
                _ => None,
            };
            let here = hit.map_or(self.hist_at as i64, |h| h.0 as i64);
            match f {
                Some(f @ (Func::ReverseSearchHistory | Func::ForwardSearchHistory)) => {
                    dir = if f == Func::ReverseSearchHistory { -1 } else { 1 };
                    if pat.is_empty() {
                        pat = self.find.0.chars().collect();
                        stack = vec![None; pat.len()];
                        if pat.is_empty() {
                            continue;
                        }
                        hit = self.history_match(&pat, here + dir.min(0), dir);
                        failed = hit.is_none();
                        continue;
                    }
                    match self.history_match(&pat, here + dir, dir) {
                        Some(h) => {
                            hit = Some(h);
                            failed = false;
                        }
                        None => {
                            failed = true;
                            self.ding();
                        }
                    }
                }
                Some(Func::BackwardDeleteChar) => {
                    if pat.pop().is_some() {
                        hit = stack.pop().flatten();
                        failed = false;
                        if hit.is_none() {
                            self.emphasis = None;
                            if self.hist_at != origin.2 {
                                self.show_entry(origin.2);
                            }
                            self.cur = origin.1.min(self.text.len());
                        }
                    } else {
                        self.ding();
                    }
                }
                Some(Func::Abort | Func::CopyOrCancelLine | Func::CancelLine) => {
                    if self.text != origin.0 {
                        self.step();
                        self.replace_all(&origin.0, origin.1);
                    }
                    self.cur = origin.1;
                    self.hist_at = origin.2;
                    break;
                }
                _ if k.code == Code::Escape => break,
                _ => {
                    let Some(c) = k.text() else {
                        self.queue.push_front(k);
                        break;
                    };
                    stack.push(hit);
                    pat.push(c);
                    let from = match hit {
                        Some(h) => h.0 as i64,
                        None => here.min(self.history.items.len() as i64 + dir.min(0)),
                    };
                    match self.history_match(&pat, from, dir) {
                        Some(h) => {
                            hit = Some(h);
                            failed = false;
                        }
                        None => {
                            failed = true;
                            self.ding();
                        }
                    }
                }
            }
        }
        if !pat.is_empty() {
            self.find.0 = pat.iter().collect();
        }
        self.extra.clear();
        self.emphasis = None;
    }

    /// Reads a line of text below the input.
    pub(crate) fn ask_text(&mut self, label: &str) -> Option<String> {
        let mut s = String::new();
        loop {
            self.extra = vec![format!("{label}{s}_")];
            self.show();
            let k = self.next_key()?;
            match k.code {
                Code::Enter | Code::Tab => break,
                Code::Escape => {
                    self.extra.clear();
                    return None;
                }
                Code::Backspace => {
                    if s.pop().is_none() {
                        self.extra.clear();
                        return None;
                    }
                }
                _ => match k.text() {
                    Some(c) => s.push(c),
                    None => self.ding(),
                },
            }
        }
        self.extra.clear();
        Some(s)
    }

    /// Goes to the next entry that contains the text of the last search.
    pub(crate) fn find_again(&mut self, dir: i64) {
        self.remember_line();
        let p: Vec<char> = self.find.0.chars().collect();
        match self.history_match(&p, self.hist_at as i64 + dir, dir) {
            Some((i, at)) => {
                self.show_entry(i);
                self.cur = if self.opts.cursor_to_end { at + p.len() } else { 0 };
            }
            None => self.ding(),
        }
    }

    // ---- suggestions -------------------------------------------------------

    pub(crate) fn predict(&mut self) {
        if self.predicted.as_ref() == Some(&self.text) {
            return;
        }
        self.predicted = Some(self.text.clone());
        self.inline = None;
        self.list.clear();
        self.list_at = None;
        if !self.opts.prediction.starts_with("History") || self.vi_command || self.multi_line() || self.text.iter().all(|c| c.is_whitespace()) {
            return;
        }
        let case = self.opts.case_sensitive;
        let n = self.text.len();
        if !self.opts.list_view {
            self.inline = self.history.items.iter().rev().find(|i| i.text.len() > n && starts(&i.text, &self.text, case) && i.text.chars().count() > n).map(|i| i.text.chars().skip(n).collect());
            return;
        }
        let typed = self.line_text();
        let mut o: Vec<String> = Vec::new();
        for pass in 0..2 {
            for i in self.history.items.iter().rev() {
                if o.len() >= 10 {
                    break;
                }
                let hit = if pass == 0 { starts(&i.text, &self.text, case) } else { find_in(&i.text, &self.text, case).is_some_and(|p| p > 0) };
                if hit && i.text != typed && !o.contains(&i.text) {
                    o.push(i.text.clone());
                }
            }
        }
        self.list = o;
        self.list_input = self.text.clone();
    }

    /// Rows of the suggestion list.
    pub(crate) fn list_rows(&mut self) -> Vec<String> {
        let (w, h) = self.term.size();
        if self.list.is_empty() || w < 40 || h < 6 {
            return vec![];
        }
        let w = w.min(120) - 1;
        let c = |k: Class| self.opts.colors[k as usize].clone();
        let (base, dim, emph, mark) = (c(Class::List), c(Class::ListTooltip), c(Class::Emphasis), c(Class::ListSelected));
        let n = self.list.len();
        let left = format!("<{}/{n}>", self.list_at.map_or("-".into(), |i| (i + 1).to_string()));
        let right = format!("<History({n})>");
        let mut o = vec![format!("{dim}{left}{}{right}\x1b[0m", " ".repeat(w.saturating_sub(left.len() + right.len())))];
        for (i, l) in self.list.iter().enumerate().take(h - 3) {
            let bg = if self.list_at == Some(i) { mark.as_str() } else { "" };
            let source = "[History]";
            let room = w - source.len() - 3;
            let one = l.replace('\n', "⏎").replace('\t', " ");
            let t = cut(&one, room);
            let pad = " ".repeat(room - display_width(&t));
            // Show what matched.
            let t = match find_in(&t, &self.list_input, self.opts.case_sensitive).filter(|_| display_width(&one) <= room) {
                Some(p) => {
                    let k: Vec<char> = t.chars().collect();
                    let e = p + self.list_input.len();
                    let s = |a: usize, b: usize| k[a..b].iter().collect::<String>();
                    format!("{}{emph}{}\x1b[0m{bg}{}", s(0, p), s(p, e), s(e, k.len()))
                }
                None => t.replace("\x1b[0m", &format!("\x1b[0m{bg}")),
            };
            o.push(format!("{bg}{base}>\x1b[0m{bg} {t}{pad} {base}{source}\x1b[0m"));
        }
        o
    }

    /// Moves in the suggestion list. False when there is none.
    pub(crate) fn select_suggestion(&mut self, dir: i64) -> bool {
        if self.list.is_empty() {
            return false;
        }
        // One place more than entries: the text as typed.
        let n = self.list.len() as i64 + 1;
        let at = (self.list_at.map_or(0, |i| i as i64 + 1) + dir).rem_euclid(n);
        let t: Vec<char> = if at == 0 { self.list_input.clone() } else { self.list[at as usize - 1].chars().collect() };
        self.list_at = (at > 0).then(|| at as usize - 1);
        self.replace_all(&t, t.len());
        self.predicted = Some(self.text.clone());
        true
    }

    pub(crate) fn accept_suggestion(&mut self) {
        if let Some(s) = self.inline.take() {
            let c: Vec<char> = s.chars().collect();
            let n = self.text.len();
            self.splice(n, 0, &c, n + c.len());
        }
    }
    pub(crate) fn accept_word(&mut self, count: usize) {
        let Some(s) = self.inline.take() else { return };
        let c: Vec<char> = s.chars().collect();
        let word = |c: &char| !c.is_whitespace() && !self.opts.delimiters.contains(*c);
        let mut i = 0;
        for _ in 0..count {
            while i < c.len() && !word(&c[i]) {
                i += 1;
            }
            while i < c.len() && word(&c[i]) {
                i += 1;
            }
        }
        let n = self.text.len();
        self.splice(n, 0, &c[..i], n + i);
    }

    // ---- other -------------------------------------------------------------

    /// Moves to an occurrence of a character. `till` stops one short of it.
    pub(crate) fn find_char(&mut self, c: char, back: bool, till: bool, count: usize, whole: bool) -> bool {
        match self.char_at(c, back, till, count, whole) {
            Some(p) => {
                self.cur = p;
                true
            }
            None => {
                self.ding();
                false
            }
        }
    }
    pub(crate) fn char_at(&self, c: char, back: bool, till: bool, count: usize, whole: bool) -> Option<usize> {
        let (a, e) = if whole { (0, self.text.len()) } else { (self.line_start(self.cur), self.line_end(self.cur)) };
        let mut p = self.cur;
        for i in 0..count {
            // When repeated, `t` does not get stuck at the same place.
            let skip = (till && i == 0) as usize;
            p = if back {
                let end = p.saturating_sub(skip).max(a);
                a + self.text[a..end].iter().rposition(|x| *x == c)?
            } else {
                let st = (p + 1 + skip).min(e);
                st + self.text[st..e].iter().position(|x| *x == c)?
            };
        }
        Some(if !till {
            p
        } else if back {
            p + 1
        } else {
            p - 1
        })
    }

    pub(crate) fn bindings_text(&self) -> String {
        let mut o = String::new();
        let rows = self.binding_rows();
        for (g, title) in GROUP_TITLES.iter().enumerate() {
            let r: Vec<_> = rows.iter().filter(|r| r.3 as usize == g).collect();
            if r.is_empty() {
                continue;
            }
            let (k, f) = (r.iter().map(|x| display_width(&x.0)).max().unwrap_or(0), r.iter().map(|x| x.1.len()).max().unwrap_or(0));
            o.push_str(&format!("\n{title}\n{}\n", "=".repeat(title.len())));
            for x in r {
                o.push_str(&format!("{}{} {:f$} {}\n", x.0, " ".repeat(k - display_width(&x.0)), x.1, x.2));
            }
        }
        o
    }

    /// All bindings: key, function, description, group.
    pub fn binding_rows(&self) -> Vec<(String, String, String, u8)> {
        let mut o = Vec::new();
        let vi = !self.keys[1].is_empty();
        for (t, table) in self.keys.iter().enumerate() {
            for (c, a) in table {
                let n = chord_name(c);
                let n = if t == 1 && vi { format!("<{n}>") } else { n };
                o.push(match a {
                    Action::Do(f) => (n, f.name().to_string(), f.description().to_string(), f.group()),
                    Action::Script(i) => (n, self.handlers[*i].brief.clone(), self.handlers[*i].long.clone(), 8),
                });
            }
        }
        // By key name, with the minus sign behind letters and digits.
        let key = |r: &(String, String, String, u8)| (r.3, r.1.to_lowercase(), r.0.to_lowercase().replace("+-", "+~"), r.0.clone());
        o.sort_by_key(key);
        o
    }

    pub(crate) fn show_help(&mut self, be: &mut dyn Backend, param: bool) {
        self.refresh_lex();
        // The command and parameter at or before the cursor.
        let mut command = None;
        let mut parameter = None;
        for (a, b) in self.lexed.words() {
            if a > self.cur {
                break;
            }
            let c = self.lexed.class[a];
            if c == Class::Command as u8 {
                command = Some(self.string(a, b));
                parameter = None;
            } else if c == Class::Parameter as u8 {
                parameter = Some(self.string(a, b).trim_start_matches('-').trim_end_matches(':').to_string());
            }
        }
        let Some(cmd) = command.filter(|_| !param || parameter.is_some()) else {
            self.ding();
            return;
        };
        match be.help(&cmd, parameter.as_deref().filter(|_| param)) {
            Some(t) if param => self.extra = t.lines().map(String::from).collect(),
            Some(t) => self.pager(&t),
            None => self.ding(),
        }
    }

    /// Shows a text in the second screen buffer.
    pub(crate) fn pager(&mut self, t: &str) {
        self.term.write("\x1b[?1049h");
        let mut top = 0usize;
        loop {
            let (w, h) = self.term.size();
            let lines: Vec<String> = t.lines().flat_map(|l| wrap(l, w)).collect();
            let page = h.saturating_sub(1).max(1);
            top = top.min(lines.len().saturating_sub(page));
            let mut out = String::from("\x1b[H\x1b[2J");
            for l in lines.iter().skip(top).take(page) {
                out.push_str(l);
                out.push_str("\x1b[0m\r\n");
            }
            out.push_str("\x1b[7m Up/Down, Page Up/Down: scroll   Q or Esc: close \x1b[0m");
            self.term.write(&out);
            let Some(k) = self.next_key() else { break };
            match k.code {
                Code::Down | Code::Enter | Code::Char('j') => top += 1,
                Code::Up | Code::Char('k') => top = top.saturating_sub(1),
                Code::PageDown | Code::Char(' ') => top += page,
                Code::PageUp => top = top.saturating_sub(page),
                Code::Home => top = 0,
                Code::End => top = usize::MAX / 2,
                Code::Escape | Code::Char(_) => break,
                _ => {}
            }
        }
        self.term.write("\x1b[?1049l");
    }

    /// Lets the user pick rows of the screen and copies them.
    pub(crate) fn capture(&mut self) {
        let rows = self.term.screen();
        if rows.is_empty() {
            self.ding();
            return;
        }
        let mut at = rows.iter().rposition(|r| !r.trim().is_empty()).unwrap_or(0);
        let mut from = at;
        self.term.write("\x1b[?1049h");
        loop {
            let (a, b) = (at.min(from), at.max(from));
            let mut out = String::from("\x1b[?25l\x1b[H\x1b[2J");
            for (i, r) in rows.iter().enumerate() {
                out.push_str(if (a..=b).contains(&i) { "\x1b[7m" } else { "" });
                out.push_str(if r.is_empty() { " " } else { r });
                out.push_str("\x1b[0m");
                if i + 1 < rows.len() {
                    out.push_str(&format!("\x1b[{};1H", i + 2));
                }
            }
            self.term.write(&out);
            let Some(k) = self.next_key() else { break };
            match k.code {
                Code::Up | Code::Char('k') => {
                    at = at.saturating_sub(1);
                    if !k.shift {
                        from = at;
                    }
                }
                Code::Down | Code::Char('j') => {
                    at = (at + 1).min(rows.len() - 1);
                    if !k.shift {
                        from = at;
                    }
                }
                Code::Enter => {
                    let s = rows[a..=b].iter().map(|r| r.trim_end()).collect::<Vec<_>>().join("\r\n");
                    self.term.set_clipboard(&s);
                    break;
                }
                Code::Escape | Code::Char(_) => break,
                _ => {}
            }
        }
        self.term.write("\x1b[?1049l\x1b[?25h");
    }
}

fn wrap(l: &str, w: usize) -> Vec<String> {
    if display_width(l) <= w {
        return vec![l.to_string()];
    }
    let mut o = vec![String::new()];
    let mut n = 0;
    for c in rsh_core::host::strip_ansi(l).chars() {
        let k = rsh_core::host::char_width(c);
        if n + k > w {
            o.push(String::new());
            n = 0;
        }
        n += k;
        o.last_mut().unwrap().push(c);
    }
    o
}

/// Keys that scripts can ask for with their usual names.
pub fn key_info(k: &Key) -> (char, u16, bool, bool, bool) {
    let (c, vk) = match k.code {
        Code::Char(c) => {
            let u = c.to_ascii_uppercase();
            let vk = match u {
                'A'..='Z' | '0'..='9' | ' ' => u as u16,
                ',' => 0xBC,
                '-' => 0xBD,
                '.' => 0xBE,
                '+' => 0xBB,
                _ => 0,
            };
            let c = if k.ctrl && u.is_ascii_uppercase() { (u as u8 & 0x1F) as char } else { c };
            (c, vk)
        }
        Code::Enter => ('\r', 0x0D),
        Code::Tab => ('\t', 0x09),
        Code::Escape => ('\x1b', 0x1B),
        Code::Backspace => ('\x08', 0x08),
        Code::Delete => ('\0', 0x2E),
        Code::Insert => ('\0', 0x2D),
        Code::Home => ('\0', 0x24),
        Code::End => ('\0', 0x23),
        Code::PageUp => ('\0', 0x21),
        Code::PageDown => ('\0', 0x22),
        Code::Up => ('\0', 0x26),
        Code::Down => ('\0', 0x28),
        Code::Left => ('\0', 0x25),
        Code::Right => ('\0', 0x27),
        Code::F(n) => ('\0', 0x6F + n as u16),
    };
    let shift = k.shift || matches!(k.code, Code::Char(c) if c.is_uppercase());
    (c, vk, k.alt, shift, k.ctrl)
}
