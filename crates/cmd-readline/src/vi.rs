//! Vi mode: motions, operators with motions, insert and replace mode, the
//! register and repeating the last change.

use crate::editor::{Backend, Ed, ViIndicator};
use crate::funcs::Func;
use crate::keys::{Code, Key};

/// The last change, for `.`.
#[derive(Clone)]
pub struct Change {
    pub func: Func,
    pub arg: Option<i64>,
    /// Character that a search or replacement asked for.
    pub target: Option<char>,
    /// Text typed until insert mode ended.
    pub typed: Vec<char>,
    pub chord: Vec<Key>,
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Delete,
    Replace,
    Yank,
}

#[derive(Clone, Copy, PartialEq)]
enum To {
    Left,
    Right,
    Word,
    Glob,
    EndWord,
    EndGlob,
    BackWord,
    BackGlob,
    Start,
    FirstVisible,
    End,
    Brace,
    /// Backwards, stopping before the character.
    Char(bool, bool),
    Line,
    LinesDown,
    LinesUp,
    LastLine,
}

/// Functions that modify the text and can be repeated.
pub fn changes(f: Func) -> bool {
    use Func::*;
    operation(f).is_some_and(|o| o.0 != Op::Yank)
        || matches!(
            f,
            DeleteChar | BackwardDeleteChar | PasteAfter | PasteBefore | ReplaceCharInPlace | InvertCase | ViJoinLines | ViAppendLine | ViInsertLine | ViInsertWithAppend | ViInsertWithDelete | ViInsertAtBegining | ViInsertAtEnd | ViInsertMode | ViReplaceUntilEsc | ReplaceChar | BackwardReplaceChar | ChordViTextObject | ViDGChord
        )
}

fn operation(f: Func) -> Option<(Op, To)> {
    use Func::*;
    Some(match f {
        BackwardDeleteLine => (Op::Delete, To::Start),
        BackwardDeleteWord => (Op::Delete, To::BackWord),
        DeleteWord => (Op::Delete, To::Word),
        DeleteEndOfWord => (Op::Delete, To::EndWord),
        DeleteToEnd => (Op::Delete, To::End),
        DeleteLine => (Op::Delete, To::Line),
        DeleteLineToFirstChar => (Op::Delete, To::FirstVisible),
        DeleteEndOfBuffer => (Op::Delete, To::LastLine),
        DeleteNextLines => (Op::Delete, To::LinesDown),
        DeletePreviousLines => (Op::Delete, To::LinesUp),
        ViDeleteGlob => (Op::Delete, To::Glob),
        ViDeleteEndOfGlob => (Op::Delete, To::EndGlob),
        ViBackwardDeleteGlob => (Op::Delete, To::BackGlob),
        ViDeleteBrace => (Op::Delete, To::Brace),
        ViDeleteToChar => (Op::Delete, To::Char(false, false)),
        ViDeleteToCharBackward => (Op::Delete, To::Char(true, false)),
        ViDeleteToBeforeChar => (Op::Delete, To::Char(false, true)),
        ViDeleteToBeforeCharBackward => (Op::Delete, To::Char(true, true)),
        BackwardReplaceChar => (Op::Replace, To::Left),
        ReplaceChar => (Op::Replace, To::Right),
        ViReplaceWord => (Op::Replace, To::Word),
        ViReplaceGlob => (Op::Replace, To::Glob),
        ViReplaceEndOfWord => (Op::Replace, To::EndWord),
        ViReplaceEndOfGlob => (Op::Replace, To::EndGlob),
        ViBackwardReplaceWord => (Op::Replace, To::BackWord),
        ViBackwardReplaceGlob => (Op::Replace, To::BackGlob),
        ViReplaceLine => (Op::Replace, To::Line),
        ViBackwardReplaceLine => (Op::Replace, To::Start),
        ViBackwardReplaceLineToFirstChar => (Op::Replace, To::FirstVisible),
        ViReplaceToEnd => (Op::Replace, To::End),
        ViReplaceBrace => (Op::Replace, To::Brace),
        ViReplaceToChar => (Op::Replace, To::Char(false, false)),
        ViReplaceToCharBackward => (Op::Replace, To::Char(true, false)),
        ViReplaceToBeforeChar => (Op::Replace, To::Char(false, true)),
        ViReplaceToBeforeCharBackward => (Op::Replace, To::Char(true, true)),
        ViYankLeft => (Op::Yank, To::Left),
        ViYankRight => (Op::Yank, To::Right),
        ViYankNextWord => (Op::Yank, To::Word),
        ViYankNextGlob => (Op::Yank, To::Glob),
        ViYankEndOfWord => (Op::Yank, To::EndWord),
        ViYankEndOfGlob => (Op::Yank, To::EndGlob),
        ViYankPreviousWord => (Op::Yank, To::BackWord),
        ViYankPreviousGlob => (Op::Yank, To::BackGlob),
        ViYankLine => (Op::Yank, To::Line),
        ViYankBeginningOfLine => (Op::Yank, To::Start),
        ViYankToFirstChar => (Op::Yank, To::FirstVisible),
        ViYankToEndOfLine => (Op::Yank, To::End),
        ViYankPercent => (Op::Yank, To::Brace),
        _ => return None,
    })
}

impl Ed {
    /// 0 blank, 1 punctuation, 2 word. Blank-separated words know no
    /// punctuation.
    fn kind(&self, i: usize, glob: bool) -> u8 {
        let c = self.text[i];
        if c.is_whitespace() {
            0
        } else if glob || c.is_alphanumeric() || c == '_' {
            2
        } else {
            1
        }
    }
    fn vi_next(&self, mut i: usize, glob: bool) -> usize {
        let n = self.text.len();
        if i < n {
            let k = self.kind(i, glob);
            while i < n && k != 0 && self.kind(i, glob) == k {
                i += 1;
            }
        }
        while i < n && self.kind(i, glob) == 0 {
            i += 1;
        }
        i
    }
    /// Last character of the current or next word.
    fn vi_end(&self, i: usize, glob: bool) -> usize {
        let n = self.text.len();
        let mut i = i + 1;
        while i < n && self.kind(i, glob) == 0 {
            i += 1;
        }
        if i >= n {
            return n.saturating_sub(1);
        }
        let k = self.kind(i, glob);
        while i + 1 < n && self.kind(i + 1, glob) == k {
            i += 1;
        }
        i
    }
    fn vi_back(&self, mut i: usize, glob: bool) -> usize {
        while i > 0 && self.kind(i - 1, glob) == 0 {
            i -= 1;
        }
        if i > 0 {
            let k = self.kind(i - 1, glob);
            while i > 0 && self.kind(i - 1, glob) == k {
                i -= 1;
            }
        }
        i
    }

    /// In command mode the cursor is always on a character.
    pub(crate) fn clamp_vi(&mut self) {
        self.cur = self.cur.min(self.text.len());
        if self.cur > self.line_start(self.cur) && self.cur == self.line_end(self.cur) {
            self.cur = self.prev_char(self.cur);
        }
    }

    pub(crate) fn cursor_shape(&mut self, be: &mut dyn Backend) {
        match self.opts.vi_indicator {
            ViIndicator::Cursor => self.term.write(if self.vi_command { "\x1b[2 q" } else { "\x1b[5 q" }),
            ViIndicator::Script => be.vi_mode(self, self.vi_command),
            _ => {}
        }
    }

    fn insert_mode(&mut self, be: &mut dyn Backend, overwrite: bool) {
        self.vi_command = false;
        self.overwrite = overwrite;
        self.hold = true;
        self.cursor_shape(be);
    }
    fn command_mode(&mut self, be: &mut dyn Backend) {
        self.vi_command = true;
        self.overwrite = false;
        self.hold = false;
        if self.cur > self.line_start(self.cur) {
            self.cur = self.prev_char(self.cur);
        }
        self.cursor_shape(be);
    }

    /// Remembers what is typed as part of the last change.
    pub(crate) fn typed(&mut self, c: char) {
        if self.hold && !self.replaying {
            if let Some(ch) = &mut self.change {
                ch.typed.push(c);
            }
        }
    }
    pub(crate) fn untyped(&mut self) {
        if self.hold && !self.replaying {
            if let Some(ch) = &mut self.change {
                ch.typed.pop();
            }
        }
    }

    fn target(&mut self) -> Option<char> {
        let c = self.ask_char()?;
        if let Some(ch) = self.change.as_mut().filter(|_| !self.replaying) {
            ch.target = Some(c);
        }
        Some(c)
    }

    /// The text an operator with this motion covers, and whether it is made
    /// of whole lines.
    fn range(&mut self, op: Op, to: To, n: usize) -> Option<(usize, usize, bool)> {
        let cur = self.cur;
        let (ls, le) = (self.line_start(cur), self.line_end(cur));
        let len = self.text.len();
        let fwd = |b: usize| Some((cur, b, false));
        let back = |a: usize| Some((a, cur, false));
        match to {
            To::Left => {
                let mut a = cur;
                (0..n).for_each(|_| a = self.prev_char(a).max(ls));
                back(a)
            }
            To::Right => {
                let mut b = cur;
                (0..n).for_each(|_| b = self.next_char(b).min(le));
                fwd(b)
            }
            To::Word | To::Glob => {
                let glob = to == To::Glob;
                // Changing a word leaves the blanks after it.
                if op == Op::Replace && cur < len && self.kind(cur, glob) != 0 {
                    let mut e = cur;
                    let k = self.kind(e, glob);
                    while e < len && self.kind(e, glob) == k {
                        e += 1;
                    }
                    for _ in 1..n {
                        e = self.vi_end(e.saturating_sub(1).max(cur), glob) + 1;
                    }
                    return fwd(e);
                }
                let mut b = cur;
                (0..n).for_each(|_| b = self.vi_next(b, glob));
                // The last word of a line does not take the line break along.
                fwd(if cur < le && b > le { le } else { b })
            }
            To::EndWord | To::EndGlob => {
                let mut b = cur;
                (0..n).for_each(|_| b = self.vi_end(b, to == To::EndGlob));
                fwd((b + 1).min(len))
            }
            To::BackWord | To::BackGlob => {
                let mut a = cur;
                (0..n).for_each(|_| a = self.vi_back(a, to == To::BackGlob));
                back(a)
            }
            To::Start => back(ls),
            To::FirstVisible => {
                let f = self.first_visible(cur);
                Some((f.min(cur), f.max(cur), false))
            }
            To::End => fwd(le),
            To::Brace => {
                let at = (cur..le).find(|i| "()[]{}".contains(self.text[*i]))?;
                let m = self.matching(at)?;
                Some(if m > cur { (cur, m + 1, false) } else { (m, at + 1, false) })
            }
            To::Char(b, till) => {
                let c = self.target()?;
                self.char_search = Some((c, b, till));
                let p = self.char_at(c, b, till, n, false)?;
                if b { back(p) } else { fwd(p + 1) }
            }
            To::Line | To::LinesDown | To::LinesUp | To::LastLine => {
                let (mut a, mut b) = (ls, le);
                let more = match to {
                    To::Line => n - 1,
                    To::LastLine => {
                        b = len;
                        0
                    }
                    _ => n,
                };
                for _ in 0..more {
                    if to == To::LinesUp {
                        a = if a > 0 { self.line_start(a - 1) } else { 0 };
                    } else if b < len {
                        b = self.line_end(b + 1);
                    }
                }
                Some((a, b, true))
            }
        }
    }

    fn operate(&mut self, be: &mut dyn Backend, op: Op, r: Option<(usize, usize, bool)>) {
        let Some((a, b, lines)) = r else {
            self.ding();
            return;
        };
        if a < b || lines {
            self.register = (self.string(a, b), lines);
        }
        match op {
            Op::Yank => self.cur = if lines { self.cur } else { a },
            Op::Delete if lines => {
                // Take one line break along.
                let (a, b) = if b < self.text.len() { (a, b + 1) } else { (a.saturating_sub(1), b) };
                self.delete(a, b);
                self.cur = self.first_visible(self.cur.min(self.text.len()));
            }
            Op::Delete => self.delete(a, b),
            Op::Replace => {
                self.hold = true;
                self.delete(a, b);
                self.cur = a;
                self.insert_mode(be, false);
            }
        }
    }

    fn paste(&mut self, after: bool, n: usize) {
        let (s, lines) = self.register.clone();
        if s.is_empty() && !lines {
            self.ding();
            return;
        }
        let t: Vec<char> = if lines { vec![s; n].join("\n") } else { s.repeat(n) }.chars().collect();
        if lines {
            if after {
                let e = self.line_end(self.cur);
                let mut v = vec!['\n'];
                v.extend(&t);
                self.splice(e, 0, &v, e + 1);
            } else {
                let a = self.line_start(self.cur);
                let mut v = t;
                v.push('\n');
                self.splice(a, 0, &v, a);
            }
        } else {
            let at = if after { self.next_char(self.cur).min(self.line_end(self.cur)) } else { self.cur };
            self.splice(at, 0, &t, at + t.len() - 1);
        }
    }

    /// Inside of quotes, brackets or a word at the cursor.
    fn text_object(&mut self, c: char) -> Option<(usize, usize)> {
        let (cur, len) = (self.cur, self.text.len());
        match c {
            'w' | 'W' => {
                if cur >= len {
                    return None;
                }
                let g = c == 'W';
                let k = self.kind(cur, g);
                let (mut a, mut b) = (cur, cur);
                while a > 0 && self.kind(a - 1, g) == k {
                    a -= 1;
                }
                while b < len && self.kind(b, g) == k {
                    b += 1;
                }
                Some((a, b))
            }
            '"' | '\'' => {
                let (s, e) = (self.line_start(cur), self.line_end(cur));
                let q: Vec<usize> = (s..e).filter(|i| self.text[*i] == c).collect();
                q.chunks_exact(2).find(|p| cur <= p[1]).map(|p| (p[0] + 1, p[1]))
            }
            '(' | ')' | 'b' | '[' | ']' | '{' | '}' | 'B' => {
                let open = match c {
                    '(' | ')' | 'b' => '(',
                    '[' | ']' => '[',
                    _ => '{',
                };
                for i in (0..(cur + 1).min(len)).rev() {
                    if self.text[i] == open {
                        if let Some(m) = self.matching(i).filter(|m| *m >= cur) {
                            return Some((i + 1, m));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Functions of Vi mode and those that other modes rarely use.
    pub(crate) fn run_vi(&mut self, be: &mut dyn Backend, f: Func, k: Option<Key>, arg: Option<i64>, n: usize) {
        use Func::*;
        if let Some((op, to)) = operation(f) {
            let r = self.range(op, to, n);
            if !self.vi_command && op == Op::Replace && self.opts.mode != crate::funcs::EditMode::Vi {
                // Outside of Vi mode there is no insert mode to switch to.
                return self.operate(be, Op::Delete, r);
            }
            return self.operate(be, op, r);
        }
        let len = self.text.len();
        match f {
            ViBackwardChar => {
                let a = self.line_start(self.cur);
                (0..n).for_each(|_| self.cur = self.prev_char(self.cur).max(a));
            }
            ViForwardChar => {
                if self.cur == len && self.inline.is_some() {
                    self.accept_suggestion();
                    return;
                }
                let e = self.line_end(self.cur);
                (0..n).for_each(|_| self.cur = self.next_char(self.cur).min(e));
            }
            ViNextWord | ViNextGlob => (0..n).for_each(|_| self.cur = self.vi_next(self.cur, f == ViNextGlob)),
            NextWordEnd | ViEndOfGlob => (0..n).for_each(|_| self.cur = self.vi_end(self.cur, f == ViEndOfGlob)),
            ViBackwardWord | ViBackwardGlob => (0..n).for_each(|_| self.cur = self.vi_back(self.cur, f == ViBackwardGlob)),
            ViEndOfPreviousGlob => {
                let mut i = self.cur;
                while i > 0 && self.kind(i.min(len.saturating_sub(1)), true) != 0 {
                    i -= 1;
                }
                while i > 0 && self.kind(i, true) == 0 {
                    i -= 1;
                }
                self.cur = i;
            }
            MoveToEndOfLine => self.cur = self.line_end(self.cur),
            GotoFirstNonBlankOfLine => self.cur = self.first_visible(self.cur),
            GotoColumn => {
                let (a, e) = (self.line_start(self.cur), self.line_end(self.cur));
                self.cur = (a + n.max(1) - 1).min(e);
            }
            MoveToFirstLine => self.cur = self.first_visible(0),
            MoveToLastLine => self.cur = self.first_visible(len),

            // ---- modes
            ViCommandMode => {
                if self.vi_command {
                    self.ding();
                } else {
                    self.command_mode(be);
                }
            }
            ViInsertMode => self.insert_mode(be, false),
            ViInsertAtBegining => {
                self.cur = self.first_visible(self.cur);
                self.insert_mode(be, false);
            }
            ViInsertAtEnd => {
                self.cur = self.line_end(self.cur);
                self.insert_mode(be, false);
            }
            ViInsertWithAppend => {
                self.cur = self.next_char(self.cur).min(self.line_end(self.cur));
                self.insert_mode(be, false);
            }
            ViInsertWithDelete => {
                let r = self.range(Op::Replace, To::Right, n);
                self.operate(be, Op::Replace, r);
            }
            ViAppendLine => {
                let e = self.line_end(self.cur);
                self.insert_mode(be, false);
                self.splice(e, 0, &['\n'], e + 1);
            }
            ViInsertLine => {
                let a = self.line_start(self.cur);
                self.insert_mode(be, false);
                self.splice(a, 0, &['\n'], a);
            }
            ViReplaceUntilEsc => self.insert_mode(be, true),

            // ---- small changes
            ReplaceCharInPlace => {
                let Some(c) = self.target() else { return };
                let e = self.line_end(self.cur);
                let mut b = self.cur;
                (0..n).for_each(|_| b = self.next_char(b).min(e));
                if b == self.cur {
                    self.ding();
                    return;
                }
                self.splice(self.cur, b - self.cur, &vec![c; n], self.cur + n - 1);
            }
            InvertCase => {
                let e = (self.cur + n).min(self.line_end(self.cur));
                let v: Vec<char> = self.text[self.cur..e].iter().flat_map(|c| if c.is_uppercase() { c.to_lowercase().collect::<Vec<_>>() } else { c.to_uppercase().collect() }).collect();
                self.splice(self.cur, e - self.cur, &v, self.cur + v.len());
            }
            ViJoinLines => {
                let e = self.line_end(self.cur);
                if e == len {
                    self.ding();
                    return;
                }
                let mut b = e + 1;
                while b < len && matches!(self.text[b], ' ' | '\t') {
                    b += 1;
                }
                self.splice(e, b - e, &[' '], e);
            }
            PasteAfter => self.paste(true, n),
            PasteBefore => self.paste(false, n),

            // ---- chords that go on
            ViDGChord => {
                if self.preset.take().or_else(|| self.next_key().and_then(|k| k.text())) == Some('g') {
                    let e = self.line_end(self.cur);
                    if let Some(c) = self.change.as_mut().filter(|_| !self.replaying) {
                        c.target = Some('g');
                    }
                    self.operate(be, Op::Delete, Some((0, e, true)));
                } else {
                    self.ding();
                }
            }
            ChordViTextObject => {
                let op = match self.chord.first().map(|k| k.code) {
                    Some(Code::Char('c')) => Op::Replace,
                    Some(Code::Char('y')) => Op::Yank,
                    _ => Op::Delete,
                };
                let r = self.target().and_then(|c| self.text_object(c)).map(|(a, b)| (a, b, false));
                self.operate(be, op, r);
            }
            ViDigitArgumentInChord => {}

            // ---- searching
            SearchChar | SearchCharBackward | SearchCharWithBackoff | SearchCharBackwardWithBackoff => {
                let Some(c) = self.ask_char() else { return };
                let (back, till) = (matches!(f, SearchCharBackward | SearchCharBackwardWithBackoff), matches!(f, SearchCharWithBackoff | SearchCharBackwardWithBackoff));
                self.char_search = Some((c, back, till));
                self.find_char(c, back, till, n, false);
            }
            RepeatLastCharSearch | RepeatLastCharSearchBackwards => match self.char_search {
                Some((c, back, till)) => {
                    self.find_char(c, back ^ (f == RepeatLastCharSearchBackwards), till, n, self.opts.mode != crate::funcs::EditMode::Vi);
                }
                None => self.ding(),
            },
            ViSearchHistoryBackward | SearchForward => {
                let back = f == ViSearchHistoryBackward;
                let Some(s) = self.ask_text(if back { "/" } else { "?" }).filter(|s| !s.is_empty()) else { return };
                self.find = (s, if back { -1 } else { 1 });
                self.find_again(self.find.1 as i64);
            }
            RepeatSearch => self.find_again(self.find.1 as i64),
            RepeatSearchBackward => self.find_again(-self.find.1 as i64),

            RepeatLastCommand => {
                let Some(c) = self.change.clone() else {
                    self.ding();
                    return;
                };
                self.replaying = true;
                self.preset = c.target;
                let chord = std::mem::replace(&mut self.chord, c.chord.clone());
                // A new count replaces the one of the change, also later.
                self.arg = arg.or(c.arg);
                if let Some(x) = &mut self.change {
                    x.arg = self.arg;
                }
                self.exec(be, c.func, k);
                if !self.vi_command {
                    for ch in &c.typed {
                        self.exec(be, SelfInsert, Some(if *ch == '\n' { Key::new(Code::Enter) } else { Key::char(*ch) }));
                    }
                    self.command_mode(be);
                }
                self.chord = chord;
                self.preset = None;
                self.replaying = false;
            }
            _ => self.ding(),
        }
    }
}
