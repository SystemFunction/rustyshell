//! Drawing. The input is laid out into screen rows, compared with what is on
//! screen, and only the rows from the first to the last difference are
//! written. Everything is relative to the row of the prompt, so the editor
//! never has to know where on the screen it is.

use crate::editor::{Bell, Ed};
use crate::lex::Class;
use rsh_core::host::{char_width, display_width, strip_ansi};
use std::fmt::Write;

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Row {
    pub s: String,
    /// Columns used, including the prompt in the first row.
    pub w: usize,
}

/// State of the screen after the last drawing.
#[derive(Default)]
pub struct Drawn {
    pub rows: Vec<Row>,
    /// Row of the cursor, counted from the first row drawn.
    pub at: usize,
    pub col: usize,
    /// First row that is visible when the input is taller than the screen.
    pub top: usize,
    /// The prompt is shown in the error colour.
    pub alert: bool,
    /// Prompt and all rows have to be written again.
    pub dirty: bool,
    pub width: usize,
}

/// Collects styled characters into rows.
struct Paint<'a> {
    width: usize,
    rows: Vec<Row>,
    x: usize,
    cur: String,
    style: &'a str,
}

impl<'a> Paint<'a> {
    fn new(width: usize, x: usize) -> Self {
        Paint { width, rows: vec![], x, cur: String::new(), style: "" }
    }
    fn set(&mut self, style: &'a str) {
        if self.style != style {
            if !self.style.is_empty() {
                self.cur.push_str("\x1b[0m");
            }
            self.cur.push_str(style);
            self.style = style;
        }
    }
    fn end_row(&mut self) {
        if !self.style.is_empty() {
            self.cur.push_str("\x1b[0m");
        }
        self.style = "";
        self.rows.push(Row { s: std::mem::take(&mut self.cur), w: self.x });
        self.x = 0;
    }
    /// Makes room for a character of this width.
    fn room(&mut self, w: usize) {
        if self.x + w > self.width {
            while self.x < self.width {
                self.cur.push(' ');
                self.x += 1;
            }
            self.end_row();
        }
    }
    fn put(&mut self, c: char, style: &'a str) {
        let w = char_width(c);
        if c.is_control() {
            let shown = char::from_u32((c as u32) ^ 0x40).filter(|c| !c.is_control()).unwrap_or('?');
            for c in ['^', shown] {
                self.room(1);
                self.set(style);
                self.cur.push(c);
                self.x += 1;
            }
            return;
        }
        if w > 0 {
            self.room(w);
        }
        self.set(style);
        self.cur.push(c);
        self.x += w;
    }
    fn text(&mut self, s: &str, style: &'a str) {
        s.chars().for_each(|c| self.put(c, style));
    }
}

/// Cuts a string with colours to a number of columns.
pub fn cut(s: &str, width: usize) -> String {
    if display_width(s) <= width {
        return s.to_string();
    }
    let mut o = String::new();
    let mut w = 0;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            o.push(c);
            for x in it.by_ref() {
                o.push(x);
                if x.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        let n = char_width(c);
        if w + n + 1 > width {
            o.push('…');
            break;
        }
        w += n;
        o.push(c);
    }
    o.push_str("\x1b[0m");
    o
}

impl Ed {
    /// Lays out input, suggestion and the lines below the input.
    fn layout(&mut self, width: usize) -> (Vec<Row>, usize, usize) {
        self.refresh_lex();
        let c = &self.opts.colors;
        let mut p = Paint::new(width, self.start_col);
        let mut at = (0, self.start_col);
        let sel = self.selection();
        for (i, ch) in self.text.iter().enumerate() {
            if i == self.cur {
                // A character that does not fit moves to the next row.
                let w = if *ch == '\n' { 1 } else { char_width(*ch).max(1) };
                at = if p.x + w > width { (p.rows.len() + 1, 0) } else { (p.rows.len(), p.x) };
            }
            if *ch == '\n' {
                p.end_row();
                p.text(&self.opts.continuation, &c[Class::Continuation as usize]);
                continue;
            }
            let style = if sel.is_some_and(|(a, b)| a <= i && i < b) {
                Class::Selection as usize
            } else if self.emphasis.is_some_and(|(a, b)| a <= i && i < b) {
                Class::Emphasis as usize
            } else {
                self.lexed.class.get(i).copied().unwrap_or(0) as usize
            };
            p.put(*ch, &c[style]);
        }
        let end = self.cur >= self.text.len();
        if end {
            if p.x >= width {
                p.end_row();
            }
            at = (p.rows.len(), p.x);
        }
        if let Some(s) = self.inline.as_ref().filter(|_| self.below.is_empty()) {
            for ch in s.chars() {
                if ch == '\n' {
                    p.end_row();
                    p.text(&self.opts.continuation, &c[Class::Continuation as usize]);
                } else {
                    p.put(ch, &c[Class::Inline as usize]);
                }
            }
        }
        p.end_row();
        let mut rows = p.rows;
        for l in &self.below {
            let s = cut(l, width);
            rows.push(Row { w: display_width(&s), s });
        }
        (rows, at.0, at.1)
    }

    fn move_to(&mut self, out: &mut String, row: usize, col: usize) {
        let d = &mut self.drawn;
        match row.cmp(&d.at) {
            std::cmp::Ordering::Less => write!(out, "\x1b[{}A", d.at - row).unwrap(),
            std::cmp::Ordering::Greater => write!(out, "\x1b[{}B", row - d.at).unwrap(),
            _ => {}
        }
        out.push('\r');
        if col > 0 {
            write!(out, "\x1b[{col}C").unwrap();
        }
        d.at = row;
        d.col = col;
    }

    /// Brings the screen up to date.
    pub fn draw(&mut self) {
        let (width, height) = self.term.size();
        let (width, height) = (width.max(4), height.max(1));
        if self.drawn.width != width {
            self.drawn.width = width;
        }
        if self.start_col >= width {
            self.start_col = 0;
        }
        let (mut rows, mut at, col) = self.layout(width);
        // A full last row leaves the cursor in an unclear place, so another
        // row follows it.
        if rows.last().is_some_and(|r| r.w >= width) {
            rows.push(Row::default());
        }
        let input = rows.len() - self.below.len().min(rows.len());
        let mut top = 0;
        if rows.len() > height {
            if input <= height {
                rows.truncate(height);
            } else {
                rows.truncate(input);
                top = self.drawn.top.min(rows.len() - height);
                top = top.clamp((at + 1).saturating_sub(height), at);
                rows = rows[top..top + height].to_vec();
                at -= top;
            }
        }
        let mut out = String::from("\x1b[?25l");
        let base = out.len();
        let alert = self.lexed.error.is_some() && !self.quiet;
        let prompt = top == 0 && (self.drawn.top != 0 || self.drawn.dirty) && display_width(&self.prompt_line) < width;
        if prompt || self.drawn.dirty {
            self.move_to(&mut out, 0, 0);
            if prompt {
                out.push_str(&self.prompt_line);
                out.push_str("\x1b[0m");
            }
            self.drawn.alert = false;
        }
        let all = self.drawn.dirty || self.drawn.top != top;
        self.drawn.dirty = false;
        self.drawn.top = top;
        if alert != self.drawn.alert && top == 0 && self.recolor(&mut out, alert) {
            self.drawn.alert = alert;
        }
        let old = std::mem::take(&mut self.drawn.rows);
        let first = if all { Some(0) } else { (0..rows.len().max(old.len())).find(|i| rows.get(*i) != old.get(*i)) };
        if let Some(first) = first {
            let same_len = !all && rows.len() == old.len();
            let last = if same_len { (0..rows.len()).rfind(|i| rows[*i] != old[*i]).unwrap_or(first) } else { rows.len() - 1 };
            let from = first.min(rows.len() - 1);
            if from < old.len().max(1) {
                let col = if from == 0 && top == 0 { self.start_col } else { 0 };
                self.move_to(&mut out, from, col);
            } else {
                // A new row at the end; the screen may have to scroll.
                self.move_to(&mut out, old.len() - 1, 0);
                out.push_str("\r\n");
            }
            let mut i = from;
            loop {
                let r = &rows[i];
                out.push_str(&r.s);
                let full = r.w >= width;
                if !full {
                    out.push_str("\x1b[K");
                }
                if i + 1 >= rows.len() || i >= last && !full {
                    break;
                }
                if !full {
                    out.push_str("\r\n");
                } else if rows[i + 1].w == 0 {
                    out.push_str(" \r");
                }
                i += 1;
            }
            self.drawn.at = i;
            if !same_len || all {
                out.push_str("\x1b[J");
            }
        }
        if first.is_some() || self.drawn.at != at || self.drawn.col != col || out.len() > base {
            self.move_to(&mut out, at, col);
            out.push_str("\x1b[?25h");
            self.term.write(&out);
        }
        self.drawn.rows = rows;
    }

    /// Colours the end of the prompt to signal a syntax error.
    fn recolor(&mut self, out: &mut String, alert: bool) -> bool {
        let plain = strip_ansi(&self.prompt_line);
        let tail: String = match (&self.opts.prompt_text[..], alert) {
            ([], _) => {
                // The last visible characters, e.g. `> `.
                let t = plain.trim_end();
                let n = t.chars().last().map_or(0, |c| c.len_utf8());
                plain[t.len() - n..].to_string()
            }
            ([a], _) | ([a, _, ..], false) => a.clone(),
            ([_, b, ..], true) => b.clone(),
        };
        let w = display_width(&tail);
        if w == 0 || w > self.start_col || !self.prompt_known {
            return false;
        }
        if alert {
            self.move_to(out, 0, self.start_col - w);
            // Explicit texts bring their own colours.
            if self.opts.prompt_text.len() > 1 {
                out.push_str(&tail);
            } else {
                out.push_str(&self.opts.colors[Class::Error as usize]);
                out.push_str(&strip_ansi(&tail));
            }
            out.push_str("\x1b[0m");
        } else {
            self.move_to(out, 0, 0);
            out.push_str(&self.prompt_line);
            out.push_str("\x1b[0m");
        }
        self.drawn.col = usize::MAX;
        true
    }

    /// Leaves the input on screen and moves below it.
    pub fn end_draw(&mut self) {
        self.below.clear();
        self.inline = None;
        self.emphasis = None;
        self.sel = None;
        self.cur = self.text.len();
        self.draw();
        self.term.write("\r\n");
        self.drawn = Default::default();
    }

    /// Starts over at a prompt that was just written.
    pub fn start_draw(&mut self) {
        self.drawn = Default::default();
        self.drawn.width = self.term.size().0;
        self.start_col = self.term.column();
        self.prompt_known = display_width(&self.prompt_line) == self.start_col;
    }

    /// The window has another size: terminals wrap the old rows again, so
    /// the place of the prompt has to be found first.
    pub fn resized(&mut self) {
        let (width, height) = self.term.size();
        let width = width.max(4);
        if width == self.drawn.width {
            return;
        }
        let old = self.drawn.width.max(1);
        // Rows above the cursor after the terminal wrapped them again. Rows
        // that were full belong together with the next one.
        let mut above = 0;
        let mut run = 0;
        for (i, r) in self.drawn.rows.iter().enumerate() {
            if i == self.drawn.at {
                run += self.drawn.col.min(old);
                above += run / width;
                break;
            }
            run += r.w;
            if r.w < old {
                above += run.saturating_sub(1) / width + 1;
                run = 0;
            }
        }
        self.drawn.at = above.min(height.saturating_sub(1));
        self.drawn.rows.clear();
        self.drawn.dirty = true;
        self.drawn.width = width;
        self.start_col = display_width(&self.prompt_line) % width;
        self.draw();
    }

    /// Writes text above the input and shows the prompt again below it.
    pub fn print(&mut self, s: &str, be: &mut dyn crate::editor::Backend) {
        let cur = self.cur;
        let sel = self.sel.take();
        self.below.clear();
        self.draw();
        let rows = self.drawn.rows.len();
        let mut out = String::new();
        self.move_to(&mut out, rows.saturating_sub(1), 0);
        out.push_str("\r\n");
        for l in s.lines() {
            out.push_str(l);
            out.push_str("\r\n");
        }
        self.term.write(&out);
        self.new_prompt(be);
        self.cur = cur;
        self.sel = sel;
    }

    /// Runs the prompt function and starts drawing after it.
    pub fn new_prompt(&mut self, be: &mut dyn crate::editor::Backend) {
        if let Some(p) = be.prompt() {
            self.set_prompt(&p);
        }
        self.start_draw();
    }

    pub fn set_prompt(&mut self, p: &str) {
        self.prompt_line = p.rsplit('\n').next().unwrap_or("").trim_end_matches('\r').to_string();
    }

    pub fn ding(&mut self) {
        match self.opts.bell {
            Bell::Audible => self.term.beep(self.opts.ding_tone, self.opts.ding_ms),
            Bell::Visual => self.term.write("\x1b[?5h\x1b[?5l"),
            Bell::None => {}
        }
    }
}
