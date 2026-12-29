//! What the editor needs from a terminal. The real one is in `console`;
//! the tests use a virtual screen.

use crate::keys::Key;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Event {
    Key(Key),
    Resize,
    /// The input was closed.
    Eof,
}

pub trait Term {
    /// Takes over the keyboard for one input line.
    fn enter(&mut self) {}
    /// Gives the keyboard back so that programs find it as they expect.
    fn leave(&mut self) {}
    /// Columns and rows of the visible area.
    fn size(&mut self) -> (usize, usize);
    /// Column of the cursor.
    fn column(&mut self) -> usize;
    fn write(&mut self, s: &str);
    /// Waits for an event; `None` when the time is over.
    fn read(&mut self, wait: Option<Duration>) -> Option<Event>;
    /// More keys are waiting, as when text is pasted. Drawing can wait.
    fn pending(&mut self) -> bool {
        false
    }
    fn clipboard(&mut self) -> Option<String>;
    fn set_clipboard(&mut self, s: &str);
    fn beep(&mut self, _tone: u32, _ms: u32) {}
    /// Moves the visible part of the scrollback buffer.
    fn scroll(&mut self, _lines: i32) {}
    /// Text of the screen from the top of the visible area.
    fn screen(&mut self) -> Vec<String> {
        vec![]
    }
}

/// Stands in while the editor is lent to a script.
pub struct NoTerm;
impl Term for NoTerm {
    fn size(&mut self) -> (usize, usize) {
        (80, 25)
    }
    fn column(&mut self) -> usize {
        0
    }
    fn write(&mut self, _: &str) {}
    fn read(&mut self, _: Option<Duration>) -> Option<Event> {
        Some(Event::Eof)
    }
    fn clipboard(&mut self) -> Option<String> {
        None
    }
    fn set_clipboard(&mut self, _: &str) {}
}
