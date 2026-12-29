//! The Windows console as a `Term`.

use crate::keys::{Code, Key};
use crate::term::{Event, Term};
use rsh_core::host;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Diagnostics::Debug::Beep;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::ToUnicode;

pub struct Console {
    input: HANDLE,
    output: HANDLE,
    /// Mode of the input before the editor changed it.
    saved: Option<u32>,
    events: VecDeque<Event>,
    /// First half of a character outside the basic plane.
    high: Option<u16>,
}

/// Decoded parts of a key event, separate from the system for testing.
#[derive(Clone, Copy, Debug)]
pub struct Press {
    pub down: bool,
    pub vk: u16,
    pub scan: u16,
    pub ch: u16,
    pub state: u32,
}

/// What the key would type without Ctrl and Alt.
fn plain_char(vk: u16, scan: u16, shift: bool) -> Option<char> {
    let mut keys = [0u8; 256];
    if shift {
        keys[0x10] = 0x80;
    }
    let mut b = [0u16; 8];
    // Flag 4 leaves the state of dead keys alone.
    let n = unsafe { ToUnicode(vk as u32, scan as u32, keys.as_ptr(), b.as_mut_ptr(), 8, 4) };
    if n == 0 {
        return None;
    }
    // Dead keys report a negative count with the accent in the buffer.
    char::decode_utf16(b[..n.unsigned_abs().min(8) as usize].iter().copied()).next()?.ok().filter(|c| !c.is_control())
}

/// Translates a key event. `high` keeps the first half of a surrogate pair.
pub fn translate(p: Press, high: &mut Option<u16>, plain: impl Fn(u16, u16, bool) -> Option<char>) -> Option<Key> {
    let right_alt = p.state & RIGHT_ALT_PRESSED != 0;
    let left_ctrl = p.state & LEFT_CTRL_PRESSED != 0;
    let shift = p.state & SHIFT_PRESSED != 0;
    let mut ctrl = p.state & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0;
    let mut alt = p.state & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0;
    if !p.down {
        // Alt with digits on the number pad types a character on release.
        if p.vk != 0x12 || p.ch == 0 {
            return None;
        }
        ctrl = false;
        alt = false;
    } else if matches!(p.vk, 0x10..=0x12 | 0x14 | 0x5B..=0x5D | 0x90 | 0x91) {
        return None;
    }
    let ch = match p.ch {
        0 => None,
        c @ 0xD800..=0xDBFF => {
            *high = Some(c);
            return None;
        }
        c @ 0xDC00..=0xDFFF => {
            let h = high.take()?;
            char::decode_utf16([h, c]).next()?.ok()
        }
        c => char::from_u32(c as u32),
    };
    *high = None;
    // AltGr arrives as Ctrl+Alt together with the character it types.
    if right_alt && left_ctrl && ch.is_some_and(|c| !c.is_control()) {
        ctrl = false;
        alt = false;
    }
    let key = |code| Some(Key { code, ctrl, alt, shift });
    let named = match p.vk {
        0x0D => Some(Code::Enter),
        0x09 => Some(Code::Tab),
        0x1B => Some(Code::Escape),
        0x08 => Some(Code::Backspace),
        0x2E => Some(Code::Delete),
        0x2D => Some(Code::Insert),
        0x24 => Some(Code::Home),
        0x23 => Some(Code::End),
        0x21 => Some(Code::PageUp),
        0x22 => Some(Code::PageDown),
        0x26 => Some(Code::Up),
        0x28 => Some(Code::Down),
        0x25 => Some(Code::Left),
        0x27 => Some(Code::Right),
        v @ 0x70..=0x87 => Some(Code::F((v - 0x6F) as u8)),
        _ => None,
    };
    // Digits on the number pad while Alt is held compose a character.
    if alt && !ctrl && p.state & ENHANCED_KEY == 0 && matches!(p.vk, 0x21..=0x28 | 0x2D | 0x60..=0x69) {
        return None;
    }
    if let Some(c) = named {
        return key(c);
    }
    let typed = |c: char| Some(Key { code: Code::Char(c), ctrl, alt, shift: false });
    match ch {
        // Pasted text can come without key codes.
        Some('\r' | '\n') if p.vk == 0 => key(Code::Enter),
        Some('\t') if p.vk == 0 => key(Code::Tab),
        Some('\x1b') if p.vk == 0 => key(Code::Escape),
        Some('\x08' | '\x7f') if p.vk == 0 => key(Code::Backspace),
        Some(c) if !c.is_control() => typed(c),
        Some(c) if p.vk == 0 && (c as u32) < 27 => Some(Key { code: Code::Char((c as u8 + 0x60) as char), ctrl: true, alt, shift: false }),
        _ if ctrl || alt => match p.vk {
            0x41..=0x5A => {
                let c = p.vk as u8 as char;
                typed(if shift { c } else { c.to_ascii_lowercase() })
            }
            0x20 => typed(' '),
            _ => plain(p.vk, p.scan, shift).and_then(typed),
        },
        _ => None,
    }
}

impl Console {
    /// The console, if standard input and output are connected to it.
    pub fn open() -> Option<Console> {
        unsafe {
            let (input, output) = (GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE));
            let mut m = 0;
            if GetConsoleMode(input, &mut m) == 0 || GetConsoleMode(output, &mut m) == 0 {
                return None;
            }
            Some(Console { input, output, saved: None, events: VecDeque::new(), high: None })
        }
    }
    fn info(&self) -> CONSOLE_SCREEN_BUFFER_INFO {
        unsafe {
            let mut i: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            GetConsoleScreenBufferInfo(self.output, &mut i);
            i
        }
    }
    /// Moves everything that has arrived into the queue.
    fn fill(&mut self) -> bool {
        unsafe {
            let mut v: [INPUT_RECORD; 128] = std::mem::zeroed();
            let mut n = 0;
            if ReadConsoleInputW(self.input, v.as_mut_ptr(), v.len() as u32, &mut n) == 0 {
                return false;
            }
            for r in &v[..n as usize] {
                match r.EventType as u32 {
                    KEY_EVENT => {
                        let k = r.Event.KeyEvent;
                        let p = Press { down: k.bKeyDown != 0, vk: k.wVirtualKeyCode, scan: k.wVirtualScanCode, ch: k.uChar.UnicodeChar, state: k.dwControlKeyState };
                        if let Some(k2) = translate(p, &mut self.high, plain_char) {
                            for _ in 0..k.wRepeatCount.max(1) {
                                self.events.push_back(Event::Key(k2));
                            }
                        }
                    }
                    WINDOW_BUFFER_SIZE_EVENT if self.events.back() != Some(&Event::Resize) => self.events.push_back(Event::Resize),
                    _ => {}
                }
            }
        }
        true
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Term for Console {
    fn enter(&mut self) {
        unsafe {
            let mut m = 0;
            if self.saved.is_none() && GetConsoleMode(self.input, &mut m) != 0 {
                self.saved = Some(m);
                let new = m & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_VIRTUAL_TERMINAL_INPUT) | ENABLE_WINDOW_INPUT;
                SetConsoleMode(self.input, new);
            }
            // Programs may leave the output without escape sequences.
            if GetConsoleMode(self.output, &mut m) != 0 {
                let want = m | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT;
                if want != m {
                    SetConsoleMode(self.output, want);
                }
            }
        }
    }
    fn leave(&mut self) {
        host::flush();
        if let Some(m) = self.saved.take() {
            unsafe { SetConsoleMode(self.input, m) };
        }
    }
    fn size(&mut self) -> (usize, usize) {
        let i = self.info();
        ((i.srWindow.Right - i.srWindow.Left + 1).max(1) as usize, (i.srWindow.Bottom - i.srWindow.Top + 1).max(1) as usize)
    }
    fn column(&mut self) -> usize {
        host::flush();
        self.info().dwCursorPosition.X.max(0) as usize
    }
    fn write(&mut self, s: &str) {
        host::raw(s);
        host::flush();
    }
    fn read(&mut self, wait: Option<Duration>) -> Option<Event> {
        let end = wait.map(|w| Instant::now() + w);
        loop {
            if let Some(e) = self.events.pop_front() {
                return Some(e);
            }
            if let Some(end) = end {
                let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
                if unsafe { WaitForSingleObject(self.input, left) } != WAIT_OBJECT_0 {
                    return None;
                }
            }
            if !self.fill() {
                return Some(Event::Eof);
            }
        }
    }
    fn pending(&mut self) -> bool {
        !self.events.is_empty() || host::key_available()
    }
    fn clipboard(&mut self) -> Option<String> {
        open_clipboard()?;
        unsafe {
            let h = GetClipboardData(CF_UNICODETEXT as u32);
            let mut r = None;
            if !h.is_null() {
                let p = GlobalLock(h) as *const u16;
                if !p.is_null() {
                    let mut n = 0;
                    while *p.add(n) != 0 {
                        n += 1;
                    }
                    r = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                    GlobalUnlock(h);
                }
            }
            CloseClipboard();
            r
        }
    }
    fn set_clipboard(&mut self, s: &str) {
        if open_clipboard().is_none() {
            return;
        }
        let w: Vec<u16> = s.replace("\r\n", "\n").replace('\n', "\r\n").encode_utf16().chain([0]).collect();
        unsafe {
            EmptyClipboard();
            let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
            if !h.is_null() {
                let p = GlobalLock(h) as *mut u16;
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                    GlobalUnlock(h);
                }
                // The system owns the memory once it has accepted it.
                if p.is_null() || SetClipboardData(CF_UNICODETEXT as u32, h).is_null() {
                    GlobalFree(h);
                }
            }
            CloseClipboard();
        }
    }
    fn beep(&mut self, tone: u32, ms: u32) {
        unsafe { Beep(tone, ms) };
    }
    fn scroll(&mut self, lines: i32) {
        let i = self.info();
        let height = i.srWindow.Bottom - i.srWindow.Top;
        let top = match lines {
            i32::MIN => 0,
            i32::MAX => (i.dwCursorPosition.Y - height).max(0) as i32,
            n => (i.srWindow.Top as i32 + n).clamp(0, (i.dwSize.Y - 1 - height).max(0) as i32),
        };
        let r = SMALL_RECT { Left: i.srWindow.Left, Right: i.srWindow.Right, Top: top as i16, Bottom: top as i16 + height };
        unsafe { SetConsoleWindowInfo(self.output, 1, &r) };
    }
    fn screen(&mut self) -> Vec<String> {
        host::flush();
        let i = self.info();
        let w = i.dwSize.X.max(1) as usize;
        let mut o = Vec::new();
        for y in i.srWindow.Top..=i.srWindow.Bottom {
            let mut b = vec![0u16; w];
            let mut n = 0;
            unsafe { ReadConsoleOutputCharacterW(self.output, b.as_mut_ptr(), w as u32, COORD { X: 0, Y: y }, &mut n) };
            o.push(String::from_utf16_lossy(&b[..n as usize]).trim_end().to_string());
        }
        o
    }
}

/// Another program can hold the clipboard for a moment.
fn open_clipboard() -> Option<()> {
    for _ in 0..10 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return Some(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(vk: u16, ch: u16, state: u32) -> String {
        let plain = |vk: u16, _: u16, shift: bool| match (vk, shift) {
            (0xDD, false) => Some(']'),
            (0x32, true) => Some('@'),
            (0x36, true) => Some('^'),
            _ => None,
        };
        translate(Press { down: true, vk, scan: 0, ch, state }, &mut None, plain).map_or("-".into(), |k| k.to_string())
    }

    #[test]
    fn keys_from_events() {
        assert_eq!(t(0x41, 'a' as u16, 0), "a");
        assert_eq!(t(0x41, 'A' as u16, SHIFT_PRESSED), "A");
        assert_eq!(t(0x41, 1, LEFT_CTRL_PRESSED), "Ctrl+a");
        assert_eq!(t(0x43, 3, LEFT_CTRL_PRESSED | SHIFT_PRESSED), "Ctrl+C");
        assert_eq!(t(0x20, ' ' as u16, LEFT_CTRL_PRESSED), "Ctrl+Spacebar");
        assert_eq!(t(0x0D, '\r' as u16, SHIFT_PRESSED), "Shift+Enter");
        assert_eq!(t(0xDD, 0x1D, LEFT_CTRL_PRESSED), "Ctrl+]");
        assert_eq!(t(0x32, 0, LEFT_CTRL_PRESSED | SHIFT_PRESSED), "Ctrl+@");
        assert_eq!(t(0x25, 0, LEFT_CTRL_PRESSED | ENHANCED_KEY), "Ctrl+LeftArrow");
        assert_eq!(t(0x77, 0, 0), "F8");
        assert_eq!(t(0x42, 'b' as u16, LEFT_ALT_PRESSED), "Alt+b");
        // AltGr types characters on many keyboards.
        assert_eq!(t(0x32, '@' as u16, RIGHT_ALT_PRESSED | LEFT_CTRL_PRESSED), "@");
        assert_eq!(t(0x10, 0, SHIFT_PRESSED), "-");
        // Pasted text without key codes.
        assert_eq!(t(0, 'ü' as u16, 0), "ü");
        assert_eq!(t(0, '\r' as u16, 0), "Enter");
        // A digit of the number pad with Alt, and the character that follows.
        assert_eq!(t(0x61, 0, LEFT_ALT_PRESSED), "-");
        let up = Press { down: false, vk: 0x12, scan: 0, ch: 0xE4, state: 0 };
        assert_eq!(translate(up, &mut None, |_, _, _| None).unwrap().to_string(), "ä");
        let mut high = None;
        let half = |c| Press { down: true, vk: 0, scan: 0, ch: c, state: 0 };
        assert!(translate(half(0xD83D), &mut high, |_, _, _| None).is_none());
        assert_eq!(translate(half(0xDE00), &mut high, |_, _, _| None).unwrap().to_string(), "😀");
    }
}
