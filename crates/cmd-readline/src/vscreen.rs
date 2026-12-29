//! A small terminal emulator for tests: a grid of cells that understands the
//! control sequences the editor writes.

use crate::keys::{parse_chord, Key};
use crate::term::{Event, Term};
use rsh_core::host::char_width;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, PartialEq, Debug)]
pub struct Cell {
    pub c: String,
    pub sgr: String,
}

pub struct Grid {
    pub w: usize,
    pub h: usize,
    pub cells: Vec<Vec<Cell>>,
    pub x: usize,
    pub y: usize,
    /// The last column was written and the next character wraps.
    pub wrap: bool,
    /// Old consoles wrap at once instead of waiting for the next character.
    pub eager: bool,
    pub sgr: String,
    pub scrolled: Vec<String>,
    pub keys: VecDeque<Event>,
    pub clip: String,
    pub beeps: usize,
    pub draws: usize,
}

fn blank() -> Cell {
    Cell { c: " ".into(), sgr: String::new() }
}

impl Grid {
    pub fn new(w: usize, h: usize) -> Self {
        Grid { w, h, cells: vec![vec![blank(); w]; h], x: 0, y: 0, wrap: false, eager: false, sgr: String::new(), scrolled: vec![], keys: VecDeque::new(), clip: String::new(), beeps: 0, draws: 0 }
    }
    pub fn row(&self, y: usize) -> String {
        self.cells[y].iter().map(|c| c.c.as_str()).collect::<String>().trim_end().to_string()
    }
    /// All rows down to the last one with text.
    pub fn text(&self) -> String {
        let mut v: Vec<String> = (0..self.h).map(|y| self.row(y)).collect();
        while v.last().is_some_and(|l| l.is_empty()) {
            v.pop();
        }
        v.join("\n")
    }
    fn line_feed(&mut self) {
        if self.y + 1 == self.h {
            self.scrolled.push(self.row(0));
            self.cells.remove(0);
            self.cells.push(vec![blank(); self.w]);
        } else {
            self.y += 1;
        }
    }
    fn put(&mut self, c: char) {
        let n = char_width(c);
        if n == 0 {
            let x = if self.wrap { self.w - 1 } else { self.x.saturating_sub(1) };
            // The second half of a wide character is an empty cell.
            let x = if self.cells[self.y][x].c.is_empty() { x - 1 } else { x };
            self.cells[self.y][x].c.push(c);
            return;
        }
        if self.wrap || self.x + n > self.w {
            self.wrap = false;
            self.x = 0;
            self.line_feed();
        }
        let sgr = self.sgr.clone();
        self.cells[self.y][self.x] = Cell { c: c.into(), sgr: sgr.clone() };
        if n == 2 {
            self.cells[self.y][self.x + 1] = Cell { c: String::new(), sgr };
        }
        self.x += n;
        if self.x == self.w {
            if self.eager {
                self.x = 0;
                self.line_feed();
            } else {
                self.x = self.w - 1;
                self.wrap = true;
            }
        }
    }
    pub fn feed(&mut self, s: &str) {
        self.draws += 1;
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\r' => {
                    self.x = 0;
                    self.wrap = false;
                }
                '\n' => {
                    self.wrap = false;
                    self.line_feed();
                }
                '\x07' => self.beeps += 1,
                '\x1b' => {
                    assert_eq!(it.next(), Some('['), "unknown escape sequence in {s:?}");
                    let mut p = String::new();
                    let f = loop {
                        let c = it.next().expect("unfinished escape sequence");
                        if ('@'..='~').contains(&c) {
                            break c;
                        }
                        p.push(c);
                    };
                    let n = p.parse::<usize>().unwrap_or(1).max(1);
                    match f {
                        'A' => self.y = self.y.saturating_sub(n),
                        'B' => self.y = (self.y + n).min(self.h - 1),
                        'C' => self.x = (self.x + n).min(self.w - 1),
                        'D' => self.x = self.x.saturating_sub(n),
                        'H' => {
                            let (y, x) = p.split_once(';').unwrap_or((if p.is_empty() { "1" } else { &p }, "1"));
                            self.y = y.parse::<usize>().unwrap() - 1;
                            self.x = x.parse::<usize>().unwrap() - 1;
                        }
                        'K' => {
                            let x = self.x;
                            self.cells[self.y][x..].fill(blank());
                        }
                        'J' if p == "2" => self.cells.iter_mut().for_each(|r| r.fill(blank())),
                        'J' => {
                            let (x, y) = (self.x, self.y);
                            self.cells[y][x..].fill(blank());
                            self.cells[y + 1..].iter_mut().for_each(|r| r.fill(blank()));
                        }
                        'm' => {
                            if p.is_empty() || p == "0" {
                                self.sgr.clear();
                            } else {
                                self.sgr = p.clone();
                            }
                        }
                        'h' | 'l' | 'q' => {}
                        _ => panic!("unknown control sequence {p}{f}"),
                    }
                    if !matches!(f, 'm' | 'h' | 'l' | 'q') {
                        self.wrap = false;
                    }
                }
                c => self.put(c),
            }
        }
    }
    /// Changes the size the way terminals do that re-wrap long lines is not
    /// modelled: rows are cut or extended.
    pub fn resize(&mut self, w: usize, h: usize) {
        for r in &mut self.cells {
            r.resize(w, blank());
        }
        while self.cells.len() > h {
            if self.y > 0 {
                self.cells.remove(0);
                self.y -= 1;
            } else {
                self.cells.pop();
            }
        }
        self.cells.resize(h, vec![blank(); w]);
        self.w = w;
        self.h = h;
        self.x = self.x.min(w - 1);
        self.wrap = false;
    }
}

/// Keys in the notation `abc{Enter}{Ctrl+x,Ctrl+e}`; `{{` is a brace.
pub fn keys(s: &str) -> Vec<Event> {
    let mut o = Vec::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix("{{") {
            o.push(Event::Key(Key::char('{')));
            rest = r;
        } else if c == '{' {
            let e = rest.find('}').expect("closing brace");
            let e = if rest.starts_with("{}}") { 2 } else { e };
            let (n, times) = match rest[1..e].split_once('*') {
                Some((n, t)) if !n.is_empty() => (n, t.parse().unwrap()),
                _ => (&rest[1..e], 1),
            };
            for _ in 0..times {
                match n {
                    "Resize" => o.push(Event::Resize),
                    _ => o.extend(parse_chord(n).unwrap_or_else(|| panic!("key {n}")).into_iter().map(Event::Key)),
                }
            }
            rest = &rest[e + 1..];
        } else {
            o.push(Event::Key(Key::char(c)));
            rest = &rest[c.len_utf8()..];
        }
    }
    o
}

#[derive(Clone)]
pub struct VTerm(pub Rc<RefCell<Grid>>);

impl Term for VTerm {
    fn size(&mut self) -> (usize, usize) {
        let g = self.0.borrow();
        (g.w, g.h)
    }
    fn column(&mut self) -> usize {
        self.0.borrow().x
    }
    fn write(&mut self, s: &str) {
        self.0.borrow_mut().feed(s);
    }
    fn read(&mut self, _: Option<Duration>) -> Option<Event> {
        Some(self.0.borrow_mut().keys.pop_front().unwrap_or(Event::Eof))
    }
    fn clipboard(&mut self) -> Option<String> {
        Some(self.0.borrow().clip.clone())
    }
    fn set_clipboard(&mut self, s: &str) {
        self.0.borrow_mut().clip = s.into();
    }
    fn screen(&mut self) -> Vec<String> {
        let g = self.0.borrow();
        (0..g.h).map(|y| g.row(y)).collect()
    }
}
