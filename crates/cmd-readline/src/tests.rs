//! The editor on a virtual screen.

use crate::editor::*;
use crate::funcs::{EditMode, Func};
use crate::history::{History, Item, Keep};
use crate::keys::Key;
use crate::vscreen::{keys, Grid, VTerm};
use std::cell::RefCell;
use std::rc::Rc;

struct Back {
    prompt: String,
    grid: Rc<RefCell<Grid>>,
    words: Vec<&'static str>,
}

impl Backend for Back {
    fn complete(&mut self, text: &str, cursor: usize) -> Option<Candidates> {
        let t: Vec<char> = text.chars().collect();
        let start = t[..cursor].iter().rposition(|c| c.is_whitespace()).map_or(0, |i| i + 1);
        let w: String = t[start..cursor].iter().collect::<String>().to_lowercase();
        let items = self.words.iter().filter(|x| x.trim_start_matches(['&', ' ', '\'']).to_lowercase().starts_with(&w)).map(|x| Candidate { text: x.to_string(), list: x.trim_matches(['&', ' ', '\'']).to_string(), kind: "Text", tip: format!("tip {x}") });
        Some(Candidates { start, len: cursor - start, items: items.collect() })
    }
    fn prompt(&mut self) -> Option<String> {
        self.grid.borrow_mut().feed(&self.prompt);
        Some(self.prompt.clone())
    }
    fn script(&mut self, ed: &mut Ed, id: usize, _: Key, arg: Option<i64>) {
        ed.insert(&format!("<{id}:{arg:?}>"));
    }
    fn validate(&mut self, text: &str) -> Option<String> {
        text.contains("bad").then(|| "unknown command".into())
    }
}

struct T {
    ed: Ed,
    be: Back,
    grid: Rc<RefCell<Grid>>,
}

impl T {
    fn new(w: usize, h: usize) -> T {
        let grid = Rc::new(RefCell::new(Grid::new(w, h)));
        let mut ed = Ed::new(Box::new(VTerm(grid.clone())), History::default());
        ed.history.max = 100;
        ed.opts.prediction = "None";
        T { ed, be: Back { prompt: "> ".into(), grid: grid.clone(), words: vec![] }, grid }
    }
    fn mode(mut self, m: EditMode) -> T {
        self.ed.set_mode(m);
        self
    }
    fn past(mut self, l: &[&str]) -> T {
        self.ed.history.items = l.iter().map(|t| Item { text: t.to_string(), other: false, saved: true }).collect();
        self
    }
    /// Feeds keys at a new prompt until the line ends or the keys run out.
    fn run(&mut self, k: &str) -> Line {
        let p = self.be.prompt().unwrap();
        self.ed.set_prompt(&p);
        self.grid.borrow_mut().keys = keys(k).into();
        self.ed.read_line(&mut self.be)
    }
    /// Types keys and accepts; the result as text.
    fn line(&mut self, k: &str) -> String {
        match self.run(&format!("{k}{{Enter}}")) {
            Line::Text(t) => t,
            Line::Eof => panic!("the line did not end: {}", self.ed.line_text()),
        }
    }
    /// The screen in the middle of editing. The final drawing only removes
    /// menus, so the state is captured by the last key press before it.
    fn during(&mut self, k: &str) -> String {
        let p = self.be.prompt().unwrap();
        self.ed.set_prompt(&p);
        self.grid.borrow_mut().keys = keys(k).into();
        self.ed.begin(&mut self.be);
        while !self.grid.borrow().keys.is_empty() || !self.ed.queue.is_empty() {
            let Some(k) = self.ed.next_key() else { break };
            self.ed.extra.clear();
            self.ed.press(&mut self.be, k);
            assert!(self.ed.done.is_none(), "the line ended early");
            self.ed.show();
        }
        let g = self.grid.borrow();
        g.text()
    }
    fn cursor(&self) -> (usize, usize) {
        let g = self.grid.borrow();
        (g.y, g.x)
    }
}

fn win(k: &str) -> String {
    T::new(80, 25).line(k)
}
fn emacs(k: &str) -> String {
    T::new(80, 25).mode(EditMode::Emacs).line(k)
}
/// Vi: typed text, then keys in command mode, then `i` to accept with Enter.
fn vi(k: &str) -> String {
    T::new(80, 25).mode(EditMode::Vi).line(k)
}

#[test]
fn typing_and_moving() {
    assert_eq!(win("abc"), "abc");
    assert_eq!(win("abc{LeftArrow}{LeftArrow}X"), "aXbc");
    assert_eq!(win("abc{Home}X{End}Y"), "XabcY");
    assert_eq!(win("abc{Backspace}d"), "abd");
    assert_eq!(win("abc{Home}{Delete}"), "bc");
    assert_eq!(win("one two-three{Ctrl+LeftArrow}X"), "one two-Xthree");
    assert_eq!(win("one two{Home}{Ctrl+RightArrow}X"), "one Xtwo");
    assert_eq!(win("one two{Ctrl+w}"), "one ");
    assert_eq!(win("one two{Ctrl+Home}x"), "x");
    assert_eq!(win("one two{Home}{Ctrl+Delete}"), " two");
    assert_eq!(win("ab{Alt+3}x"), "abxxx");
    assert_eq!(win("abcdef{Alt+3}{LeftArrow}X"), "abcXdef");
    assert_eq!(win("abcdef{Home}{Alt+-}{Alt+2}{LeftArrow}X"), "abXcdef");
}

#[test]
fn undo_and_redo() {
    assert_eq!(win("abc{Ctrl+z}"), "ab");
    assert_eq!(win("abc{Ctrl+z}{Ctrl+z}{Ctrl+y}"), "ab");
    assert_eq!(win("one two{Ctrl+w}{Ctrl+z}"), "one two");
    assert_eq!(win("abc{Escape}x"), "x");
    assert_eq!(win("abc{Ctrl+a}x{Ctrl+z}"), "abc");
}

#[test]
fn selection_and_clipboard() {
    assert_eq!(win("abc def{Shift+Ctrl+LeftArrow}x"), "abc x");
    assert_eq!(win("abc{Ctrl+a}{Ctrl+x}{Ctrl+v}{Ctrl+v}"), "abcabc");
    assert_eq!(win("abc{Shift+LeftArrow}{Shift+LeftArrow}{Ctrl+c}{End}{Ctrl+v}"), "abcbc");
    assert_eq!(win("abc{Shift+Home}{Backspace}z"), "z");
    // Moving ends the selection.
    assert_eq!(win("abc{Shift+LeftArrow}{LeftArrow}x"), "axbc");
    assert_eq!(win("cp 'a b' c{Alt+a}X"), "cp 'X' c");
    assert_eq!(win("cp 'a b' c{Alt+a}{Alt+a}X"), "cp 'a b' X");
    let mut t = T::new(80, 25);
    t.grid.borrow_mut().clip = "one\r\ntwo\r\n".into();
    assert_eq!(t.line("{Ctrl+v}"), "one\ntwo");
}

#[test]
fn emacs_keys() {
    assert_eq!(emacs("abc def{Ctrl+a}X{Ctrl+e}Y"), "Xabc defY");
    assert_eq!(emacs("abc def{Ctrl+a}{Alt+d}{Ctrl+e}{Ctrl+y}"), " defabc");
    // Cuts in a row are one entry.
    assert_eq!(emacs("a b c{Ctrl+w}{Ctrl+w}{Ctrl+y}{Ctrl+y}"), "a b cb c");
    assert_eq!(emacs("one{Ctrl+u}two{Ctrl+u}{Ctrl+y}{Alt+y}"), "one");
    assert_eq!(emacs("abc{Ctrl+a}{Ctrl+f}{Ctrl+k}"), "a");
    assert_eq!(emacs("hello world{Ctrl+a}{Alt+u}{Alt+c}"), "HELLO World");
    assert_eq!(emacs("ab{Ctrl+t}"), "ba");
    assert_eq!(emacs("abc def{Escape,b}X"), "abc Xdef");
    assert_eq!(emacs("abc{Ctrl+_}"), "ab");
    assert_eq!(emacs("ab{Ctrl+@}cd{Ctrl+x,Ctrl+x}X"), "abXcd");
}

#[test]
fn yank_arguments() {
    let mut t = T::new(80, 25).past(&["cmd one 'two three'", "x a b c"]);
    assert_eq!(t.line("y {Alt+.}"), "y c");
    let mut t = T::new(80, 25).past(&["cmd one 'two three'", "x a b c"]);
    assert_eq!(t.line("y {Alt+.}{Alt+.}"), "y 'two three'");
    let mut t = T::new(80, 25).past(&["x a b c"]).mode(EditMode::Emacs);
    assert_eq!(t.line("y {Ctrl+Alt+y}"), "y a");
}

#[test]
fn exit_and_cancel() {
    let mut t = T::new(80, 25);
    assert_eq!(t.run("abc{Ctrl+c}"), Line::Text("".into()));
    assert_eq!(t.grid.borrow().row(0), "> abc^C");
    assert_eq!(t.cursor(), (1, 0));
    assert_eq!(T::new(80, 25).mode(EditMode::Emacs).run("{Ctrl+d}"), Line::Text("exit".into()));
    assert_eq!(T::new(80, 25).mode(EditMode::Vi).run("{Ctrl+d}"), Line::Text("exit".into()));
    assert_eq!(T::new(80, 25).run("abc"), Line::Eof);
}

#[test]
fn incomplete_input_goes_on() {
    let mut t = T::new(80, 25);
    assert_eq!(t.line("if (1) {{{Enter}2{Enter}}"), "if (1) {\n2\n}");
    assert_eq!(t.grid.borrow().text(), "> if (1) {\n>> 2\n>> }");
    assert_eq!(t.cursor(), (3, 0));
    assert_eq!(win("a{Shift+Enter}b"), "a\nb");
    assert_eq!(win("b{Ctrl+Enter}a"), "a\nb");
    assert_eq!(win("a{Home}{Shift+Ctrl+Enter}b"), "a\nb");
    // Up and down move in the text first.
    assert_eq!(win("abc{Shift+Enter}d{UpArrow}X"), "aXbc\nd");
}

#[test]
fn colours_on_screen() {
    let mut t = T::new(80, 25);
    t.during("foo -b 'c'");
    let g = t.grid.borrow();
    assert_eq!(g.cells[0][2].sgr, "93");
    assert_eq!(g.cells[0][6].sgr, "90");
    assert_eq!(g.cells[0][9].sgr, "36");
}

#[test]
fn syntax_error_at_the_prompt() {
    let mut t = T::new(80, 25);
    t.be.prompt = "PS C:\\> ".into();
    t.during("a )");
    assert_eq!(t.grid.borrow().cells[0][6].sgr, "91");
    assert_eq!(t.grid.borrow().text(), "PS C:\\> a )");
    let mut t = T::new(80, 25);
    t.be.prompt = "PS C:\\> ".into();
    t.during("a ){Backspace}");
    assert_eq!(t.grid.borrow().cells[0][6].sgr, "");
    assert_eq!(t.cursor(), (0, 10));
}

fn wrapping(eager: bool) {
    let mut t = T::new(10, 6);
    t.grid.borrow_mut().eager = eager;
    // The prompt takes two columns: eight characters fill the row.
    assert_eq!(t.during("12345678"), "> 12345678");
    assert_eq!(t.cursor(), (1, 0));
    let mut t = T::new(10, 6);
    t.grid.borrow_mut().eager = eager;
    assert_eq!(t.during("1234567890{LeftArrow}{LeftArrow}{LeftArrow}x"), "> 1234567x\n890");
    assert_eq!(t.cursor(), (1, 0));
    let mut t = T::new(10, 6);
    t.grid.borrow_mut().eager = eager;
    assert_eq!(t.during("1234567890123{Backspace*6}"), "> 1234567");
    assert_eq!(t.cursor(), (0, 9));
    // A full row followed by a line break.
    let mut t = T::new(10, 6);
    t.grid.borrow_mut().eager = eager;
    assert_eq!(t.during("12345678{Shift+Enter}ab"), "> 12345678\n>> ab");
    assert_eq!(t.cursor(), (1, 5));
    // At the bottom of the screen the text scrolls.
    let mut t = T::new(10, 3);
    t.grid.borrow_mut().eager = eager;
    t.grid.borrow_mut().feed("a\r\nb\r\n");
    assert_eq!(t.during("1234567890"), "b\n> 12345678\n90");
    assert_eq!(t.grid.borrow().scrolled, ["a"]);
    assert_eq!(t.cursor(), (2, 2));
    // Editing in the first row redraws the rows below.
    t.grid.borrow_mut().keys = keys("{Home}ab{End}").into();
    for _ in 0..4 {
        let k = t.ed.next_key().unwrap();
        t.ed.press(&mut t.be, k);
        t.ed.show();
    }
    assert_eq!(t.grid.borrow().text(), "b\n> ab123456\n7890");
    assert_eq!(t.cursor(), (2, 4));
}

#[test]
fn wrapping_modern() {
    wrapping(false);
}
#[test]
fn wrapping_old_console() {
    wrapping(true);
}

#[test]
fn wide_characters() {
    let mut t = T::new(10, 5);
    // Four wide characters fill the row; the fifth wraps.
    assert_eq!(t.during("漢字漢字漢"), "> 漢字漢字\n漢");
    assert_eq!(t.cursor(), (1, 2));
    // An odd column is left open.
    let mut t = T::new(10, 5);
    assert_eq!(t.during("a漢字漢字"), "> a漢字漢\n字");
    assert_eq!(t.cursor(), (1, 2));
    // Joined characters are one step.
    assert_eq!(win("ae\u{301}b{LeftArrow}{Backspace}"), "ab");
    assert_eq!(win("a👨\u{200D}👩\u{200D}👧b{LeftArrow}{Backspace}"), "ab");
    assert_eq!(win("a🇨🇭b{LeftArrow}{LeftArrow}x"), "ax🇨🇭b");
    let mut t = T::new(20, 5);
    t.during("e\u{301}x");
    assert_eq!(t.cursor(), (0, 4));
}

#[test]
fn taller_than_the_screen() {
    let mut t = T::new(10, 4);
    let s = t.during("a{Shift+Enter}b{Shift+Enter}c{Shift+Enter}d{Shift+Enter}e{Shift+Enter}f");
    assert_eq!(s, ">> c\n>> d\n>> e\n>> f");
    assert_eq!(t.cursor(), (3, 4));
    t.grid.borrow_mut().keys = keys("{Ctrl+Home}x").into();
    for _ in 0..2 {
        let k = t.ed.next_key().unwrap();
        t.ed.press(&mut t.be, k);
        t.ed.show();
    }
    assert_eq!(t.grid.borrow().text(), "> x");
    let mut t = T::new(10, 4);
    let s = t.during("a{Shift+Enter}b{Shift+Enter}c{Shift+Enter}d{Shift+Enter}e{Home}{Home}");
    assert_eq!(s, "> a\n>> b\n>> c\n>> d");
    assert_eq!(t.cursor(), (0, 2));
}

#[test]
fn resizing() {
    let mut t = T::new(20, 6);
    t.during("abcdefghij");
    t.grid.borrow_mut().resize(30, 6);
    t.grid.borrow_mut().keys = keys("{Resize}k").into();
    let k = t.ed.next_key().unwrap();
    t.ed.press(&mut t.be, k);
    t.ed.show();
    assert_eq!(t.grid.borrow().text(), "> abcdefghijk");
    assert_eq!(t.cursor(), (0, 13));
}

#[test]
fn history_keys() {
    let h = ["one", "two", "one", "git status", "git log"];
    let run = |k: &str| T::new(80, 25).past(&h).line(k);
    assert_eq!(run("{UpArrow}"), "git log");
    assert_eq!(run("{UpArrow}{UpArrow}{UpArrow}"), "one");
    // The older `one` is a duplicate.
    assert_eq!(run("{UpArrow}{UpArrow}{UpArrow}{UpArrow}{UpArrow}"), "two");
    assert_eq!(run("abc{UpArrow}{DownArrow}d"), "abcd");
    assert_eq!(run("git{F8}"), "git log");
    assert_eq!(run("git{F8}{F8}"), "git status");
    assert_eq!(run("git{F8}{F8}{Shift+F8}"), "git log");
    // The cursor stays after the text that was searched.
    assert_eq!(run("git{F8}X"), "gitX log");
    assert_eq!(run("{UpArrow}{Escape}x"), "x");
}

#[test]
fn accepted_lines_are_remembered() {
    let mut t = T::new(80, 25);
    t.line("first");
    t.line("$p = 'my password'");
    t.line("  ");
    t.line("third");
    assert_eq!(t.line("{UpArrow}{UpArrow}"), "$p = 'my password'");
    let l: Vec<&str> = t.ed.history.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(l, ["first", "$p = 'my password'", "third", "$p = 'my password'"]);
    let mut t = T::new(80, 25).past(&["a", "b", "c"]).mode(EditMode::Emacs);
    assert_eq!(t.run("{UpArrow}{UpArrow}{UpArrow}{Ctrl+o}"), Line::Text("a".into()));
    assert_eq!(t.line(""), "b");
}

#[test]
fn interactive_search() {
    let h = ["Get-Item a", "echo hello", "Get-Item b", "echo item"];
    let run = |k: &str| T::new(80, 25).past(&h).line(k);
    assert_eq!(run("{Ctrl+r}item"), "echo item");
    assert_eq!(run("{Ctrl+r}item{Ctrl+r}"), "Get-Item b");
    assert_eq!(run("{Ctrl+r}item{Ctrl+r}{Ctrl+r}{Ctrl+s}"), "Get-Item b");
    assert_eq!(run("{Ctrl+r}itemx{Backspace}"), "echo item");
    assert_eq!(run("abc{Ctrl+r}item{Ctrl+c}d"), "abcd");
    // Another key ends the search and does its work.
    assert_eq!(run("{Ctrl+r}hel{End}!"), "echo hello!");
    let mut t = T::new(40, 10).past(&h);
    t.grid.borrow_mut().keys = keys("{Ctrl+r}hel").into();
    t.be.prompt().unwrap();
    t.ed.set_prompt("> ");
    t.ed.read_line(&mut t.be);
    assert!(t.grid.borrow().text().starts_with("> echo hello"));
}

#[test]
fn search_shows_a_status_line() {
    // Escape ends the search without running the line.
    let mut t = T::new(40, 10).past(&["echo hello"]);
    t.ed.begin(&mut t.be);
    t.ed.start_col = 0;
    t.grid.borrow_mut().keys = keys("{Ctrl+r}hel{Escape}").into();
    let k = t.ed.next_key().unwrap();
    t.ed.press(&mut t.be, k);
    assert_eq!(t.grid.borrow().text(), "echo hello\nbck-i-search: hel_");
    assert_eq!(t.grid.borrow().cells[0][5].sgr, "96");
    t.ed.show();
    assert_eq!(t.grid.borrow().text(), "echo hello");
}

#[test]
fn inline_suggestions() {
    let h = ["git status --short", "git log"];
    let mk = || {
        let mut t = T::new(80, 25).past(&h);
        t.ed.opts.prediction = "History";
        t
    };
    let mut t = mk();
    assert_eq!(t.during("git"), "> git log");
    assert_eq!(t.cursor(), (0, 5));
    assert_eq!(t.grid.borrow().cells[0][6].sgr, "97;2;3");
    // The suggestion is gone when the line is accepted without it.
    assert_eq!(t.grid.borrow().cells[0][2].sgr, "93");
    let mut t = mk();
    assert_eq!(t.line("git"), "git");
    assert_eq!(t.grid.borrow().text(), "> git");
    assert_eq!(mk().line("git{RightArrow}"), "git log");
    assert_eq!(mk().line("git s{End}"), "git status --short");
    assert_eq!(mk().line("git s{Ctrl+RightArrow}"), "git status");
    assert_eq!(mk().line("GIT s{RightArrow}"), "GIT status --short");
}

#[test]
fn suggestion_list() {
    let mk = || {
        let mut t = T::new(60, 25).past(&["git status", "my git", "git log"]);
        t.ed.opts.prediction = "History";
        t.ed.opts.list_view = true;
        t
    };
    let mut t = mk();
    let s = t.during("git");
    let l: Vec<&str> = s.lines().collect();
    assert_eq!(l.len(), 5);
    assert!(l[1].starts_with("<-/3>") && l[1].ends_with("<History(3)>"), "{}", l[1]);
    assert!(l[2].starts_with("> git log ") && l[2].ends_with("[History]"));
    assert!(l[3].starts_with("> git status "));
    assert!(l[4].starts_with("> my git "));
    assert_eq!(t.cursor(), (0, 5));
    assert_eq!(mk().line("git{DownArrow}{DownArrow}"), "git status");
    assert_eq!(mk().line("git{UpArrow}"), "my git");
    assert_eq!(mk().line("git{DownArrow}{UpArrow}x"), "gitx");
    assert_eq!(mk().line("git{DownArrow}{Escape}x"), "gitx");
    // F2 switches the view.
    let mut t = mk();
    assert_eq!(t.during("git{F2}"), "> git log");
}

#[test]
fn tab_completion() {
    let mk = || {
        let mut t = T::new(80, 25);
        t.be.words = vec!["Get-Item", "Get-ItemProperty", "Get-Help"];
        t
    };
    assert_eq!(mk().line("get-i{Tab}"), "Get-Item");
    assert_eq!(mk().line("get-i{Tab}{Tab}"), "Get-ItemProperty");
    assert_eq!(mk().line("get-i{Tab}{Tab}{Tab}"), "Get-Item");
    assert_eq!(mk().line("get-i{Shift+Tab}"), "Get-ItemProperty");
    assert_eq!(mk().line("get-i{Tab}{Tab}{Ctrl+z}x"), "get-ix");
    assert_eq!(mk().line("get-i{Tab} get-h{Tab}"), "Get-Item Get-Help");
    assert_eq!(mk().line("zzz{Tab}"), "zzz");
    let mut t = mk().mode(EditMode::Emacs);
    assert_eq!(t.line("g{Tab}i{Tab}"), "Get-Item");
    let mut t = mk().mode(EditMode::Emacs);
    assert_eq!(t.during("get-i{Tab}{Tab}{Tab}"), "> Get-Item\nGet-Item          Get-ItemProperty");
}

#[test]
fn completion_menu() {
    let mk = || {
        let mut t = T::new(40, 12);
        t.be.words = vec!["alpha", "alpine", "beta", "& 'al two'"];
        t
    };
    let mut t = mk();
    t.ed.begin(&mut t.be);
    t.ed.start_col = 0;
    t.grid.borrow_mut().keys = keys("al{Ctrl+Spacebar}{RightArrow}").into();
    for _ in 0..3 {
        let k = t.ed.next_key().unwrap();
        t.ed.press(&mut t.be, k);
    }
    let s = t.grid.borrow().text();
    assert_eq!(s, "alpine\nalpha   alpine  al two\n\ntip alpine");
    assert_eq!(mk().line("al{Ctrl+Spacebar}{RightArrow}{Enter}"), "alpine");
    assert_eq!(mk().line("al{Ctrl+Spacebar}{Tab}{Tab}{Enter}"), "& 'al two'");
    assert_eq!(mk().line("al{Ctrl+Spacebar}{LeftArrow}{Enter}"), "& 'al two'");
    assert_eq!(mk().line("al{Ctrl+Spacebar}{Escape}x"), "alx");
    // Typing narrows the menu down.
    assert_eq!(mk().line("al{Ctrl+Spacebar}pi{Enter}"), "alpine");
    assert_eq!(mk().line("al{Ctrl+Spacebar}pi{Backspace}{Enter}"), "alpha");
    // Another key accepts and works as usual.
    assert_eq!(mk().line("al{Ctrl+Spacebar} x"), "alpha x");
    assert_eq!(mk().line("be{Ctrl+Spacebar}"), "beta");
}

#[test]
fn brackets() {
    assert_eq!(win("f (a[1]){Home}{RightArrow*2}{Ctrl+]}X"), "f (a[1]X)");
    assert_eq!(win("(a ')' b){Home}{Ctrl+]}X"), "(a ')' bX)");
    assert_eq!(win("{{a}{LeftArrow}{Ctrl+]}X"), "X{a}");
}

#[test]
fn character_search() {
    assert_eq!(win("abcabc{Home}{F3}cX"), "abXcabc");
    assert_eq!(win("abcabc{Shift+F3}aX"), "abcXabc");
}

#[test]
fn screen_functions() {
    let mut t = T::new(80, 5);
    t.grid.borrow_mut().feed("old\r\n");
    assert_eq!(t.during("abc{Ctrl+l}d"), "> abcd");
    let mut t = T::new(80, 25);
    let s = t.during("ab{Alt+?}{Ctrl+x}c");
    assert_eq!(s, "> ab\nCtrl+x: Cut - Move the selection to the clipboard\n> abc");
    assert_eq!(t.cursor(), (2, 5));
}

#[test]
fn script_handlers_and_unbound_keys() {
    let mut t = T::new(80, 25);
    t.ed.handlers.push(Handler { brief: "b".into(), long: "l".into() });
    t.ed.keys[0].insert(crate::keys::parse_chord("Ctrl+j").unwrap(), crate::funcs::Action::Script(0));
    assert_eq!(t.line("a{Ctrl+j}{Alt+4}{Ctrl+j}{Ctrl+q}"), "a<0:None><0:Some(4)>");
    t.ed.keys[0].remove(&crate::keys::parse_chord("Ctrl+a").unwrap());
    assert_eq!(t.line("a{Ctrl+a}b"), "ab");
}

#[test]
fn validating() {
    let mut t = T::new(80, 25).mode(EditMode::Emacs);
    assert_eq!(t.during("bad{Ctrl+m}"), "> bad\n\nunknown command");
    assert_eq!(T::new(80, 25).mode(EditMode::Emacs).run("good{Ctrl+m}"), Line::Text("good".into()));
}

#[test]
fn vi_motions() {
    assert_eq!(vi("one two.three{Escape}0iX"), "Xone two.three");
    assert_eq!(vi("one two.three{Escape}0wiX"), "one Xtwo.three");
    assert_eq!(vi("one two.three{Escape}0wwiX"), "one twoX.three");
    assert_eq!(vi("one two.three{Escape}bbbiX"), "one Xtwo.three");
    assert_eq!(vi("one two.three{Escape}BiX"), "one Xtwo.three");
    assert_eq!(vi("one two{Escape}0eaX"), "oneX two");
    assert_eq!(vi("one two{Escape}0$aX"), "one twoX");
    assert_eq!(vi("  one{Escape}^iX"), "  Xone");
    assert_eq!(vi("abcabc{Escape}0fciX"), "abXcabc");
    assert_eq!(vi("abcabc{Escape}0fc;iX"), "abcabXc");
    assert_eq!(vi("abcabc{Escape}0tciX"), "aXbcabc");
    assert_eq!(vi("abcabc{Escape}03|iX"), "abXcabc");
    assert_eq!(vi("f (a b){Escape}0%iX"), "f (a bX)");
    assert_eq!(vi("abc{Escape}IX{Escape}AY"), "XabcY");
}

#[test]
fn vi_changes() {
    assert_eq!(vi("one two three{Escape}0dw"), "two three");
    assert_eq!(vi("one two three{Escape}02dw"), "three");
    assert_eq!(vi("one two three{Escape}0d2w"), "three");
    assert_eq!(vi("one two three{Escape}0wcwX"), "one X three");
    assert_eq!(vi("one two{Escape}bD"), "one ");
    assert_eq!(vi("abc{Escape}x"), "ab");
    assert_eq!(vi("abc{Escape}0x."), "c");
    assert_eq!(vi("abc{Escape}0rX"), "Xbc");
    assert_eq!(vi("abc{Escape}0~~"), "ABc");
    assert_eq!(vi("one two{Escape}0ywP0P"), "one one one two");
    assert_eq!(vi("ab{Escape}0xp"), "ba");
    assert_eq!(vi("one one one{Escape}0cwtwo{Escape}w."), "two two one");
    assert_eq!(vi("abc{Escape}u"), "");
    assert_eq!(vi("abc{Escape}ax{Escape}u"), "abc");
    assert_eq!(vi("abcd{Escape}0RXY{Escape}"), "XYcd");
    assert_eq!(vi("f(a, b){Escape}di("), "f()");
    assert_eq!(vi("x \"a b\" y{Escape}0ci\"Z"), "x \"Z\" y");
    assert_eq!(vi("one two{Escape}0dtt"), "two");
    assert_eq!(vi("one two{Escape}ccX"), "X");
}

#[test]
fn vi_lines() {
    assert_eq!(vi("a{Shift+Enter}b{Shift+Enter}c{Escape}kdd"), "a\nc");
    assert_eq!(vi("a{Shift+Enter}b{Escape}yyP"), "a\nb\nb");
    assert_eq!(vi("a{Shift+Enter}b{Escape}ggdG"), "");
    assert_eq!(vi("a{Shift+Enter}b{Escape}kJ"), "a b");
    assert_eq!(vi("a{Escape}ob"), "a\nb");
    assert_eq!(vi("a{Escape}Ob"), "b\na");
    let mut t = T::new(80, 25).mode(EditMode::Vi).past(&["git status", "dir", "git log"]);
    assert_eq!(t.line("{Escape}/git{Enter}n"), "git status");
    let mut t = T::new(80, 25).mode(EditMode::Vi).past(&["one", "two"]);
    assert_eq!(t.line("{Escape}kkiX"), "Xone");
}

#[test]
fn every_function_is_safe_everywhere() {
    // No function may panic, whatever the state of the line is.
    for (f, name, ..) in crate::funcs::ALL {
        for text in ["", "a", "ab (c) \"d e\"", "one\ntwo\n\nthree", "漢字 e\u{301}"] {
            for mode in [EditMode::Windows, EditMode::Vi] {
                for pos in [0usize, 1, 2, 100] {
                    for arg in [None, Some(3), Some(-2)] {
                        let mut t = T::new(20, 8).past(&["x y", "z"]).mode(mode);
                        t.be.words = vec!["ab", "ac"];
                        t.ed.opts.prediction = "History";
                        t.ed.begin(&mut t.be);
                        t.ed.insert(text);
                        t.ed.cur = pos.min(t.ed.text.len());
                        t.ed.vi_command = mode == EditMode::Vi;
                        t.ed.arg = arg;
                        t.grid.borrow_mut().keys = keys("a{Escape}").into();
                        if *f == Func::DigitArgument || matches!(*f, Func::ShowCommandHelp | Func::CaptureScreen) {
                            continue;
                        }
                        t.ed.exec(&mut t.be, *f, Some(Key::char('b')));
                        assert!(t.ed.cur <= t.ed.text.len(), "{name}: cursor outside of the text");
                        t.ed.show();
                        t.ed.exec(&mut t.be, Func::Undo, None);
                        t.ed.show();
                    }
                }
            }
        }
    }
    let _ = Keep::Skip;
}
