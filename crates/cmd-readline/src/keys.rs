//! Keys and key sequences, with the names PSReadLine users know.

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Code {
    /// A printable character. Shift is already part of the character.
    Char(char),
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    pub code: Code,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

const NAMES: &[(Code, &str)] = &[
    (Code::Enter, "Enter"),
    (Code::Tab, "Tab"),
    (Code::Escape, "Escape"),
    (Code::Backspace, "Backspace"),
    (Code::Delete, "Delete"),
    (Code::Insert, "Insert"),
    (Code::Home, "Home"),
    (Code::End, "End"),
    (Code::PageUp, "PageUp"),
    (Code::PageDown, "PageDown"),
    (Code::Up, "UpArrow"),
    (Code::Down, "DownArrow"),
    (Code::Left, "LeftArrow"),
    (Code::Right, "RightArrow"),
    (Code::Char(' '), "Spacebar"),
    // Other spellings that are accepted.
    (Code::Escape, "Esc"),
    (Code::Char(' '), "Space"),
    (Code::Up, "Up"),
    (Code::Down, "Down"),
    (Code::Left, "Left"),
    (Code::Right, "Right"),
    (Code::Enter, "Return"),
    (Code::Delete, "Del"),
    (Code::Insert, "Ins"),
    (Code::PageUp, "PgUp"),
    (Code::PageDown, "PgDn"),
];

impl Key {
    pub fn new(code: Code) -> Self {
        Key { code, ctrl: false, alt: false, shift: false }
    }
    pub fn char(c: char) -> Self {
        Key::new(Code::Char(c))
    }
    /// The character this key types, if it types one.
    pub fn text(&self) -> Option<char> {
        match self.code {
            Code::Char(c) if !self.ctrl && !self.alt => Some(c),
            _ => None,
        }
    }

    /// Parses `Ctrl+Shift+LeftArrow`.
    pub fn parse(s: &str) -> Option<Key> {
        let mut k = Key::new(Code::Enter);
        let mut rest = s;
        loop {
            let Some((m, r)) = rest.split_once('+').filter(|(m, r)| !m.is_empty() && !r.is_empty()) else { break };
            match m.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => k.ctrl = true,
                "alt" => k.alt = true,
                "shift" => k.shift = true,
                _ => return None,
            }
            rest = r;
        }
        let mut it = rest.chars();
        let (a, b) = (it.next()?, it.next());
        if b.is_none() {
            let mut c = a;
            if k.shift && c.is_alphabetic() {
                c = c.to_uppercase().next().unwrap_or(c);
            }
            k.shift = false;
            k.code = Code::Char(c);
            return Some(k);
        }
        let n = rest.trim();
        if let Some((c, _)) = NAMES.iter().find(|x| x.1.eq_ignore_ascii_case(n)) {
            k.code = *c;
            if let Code::Char(_) = c {
                k.shift = false;
            }
            return Some(k);
        }
        if let Some(f) = n.strip_prefix(['F', 'f']).and_then(|x| x.parse::<u8>().ok()).filter(|f| (1..=24).contains(f)) {
            k.code = Code::F(f);
            return Some(k);
        }
        // `D1` and `Oem...` names of ConsoleKey.
        let l = n.to_ascii_lowercase();
        if let Some(d) = l.strip_prefix('d').filter(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_digit()) {
            k.code = Code::Char(d.chars().next()?);
            return Some(k);
        }
        let c = match l.as_str() {
            "oemplus" | "add" => '+',
            "oemminus" | "subtract" => '-',
            "oemcomma" => ',',
            "oemperiod" | "decimal" => '.',
            "multiply" => '*',
            "divide" => '/',
            _ => return None,
        };
        k.code = Code::Char(c);
        Some(k)
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        for (on, n) in [(self.shift, "Shift+"), (self.ctrl, "Ctrl+"), (self.alt, "Alt+")] {
            if on {
                f.write_str(n)?;
            }
        }
        if let Some((_, n)) = NAMES.iter().find(|x| x.0 == self.code) {
            return f.write_str(n);
        }
        match self.code {
            Code::F(n) => write!(f, "F{n}"),
            Code::Char(c) => write!(f, "{c}"),
            _ => Ok(()),
        }
    }
}

/// A sequence such as `Ctrl+x,Ctrl+e`.
pub type Chord = Vec<Key>;

pub fn parse_chord(s: &str) -> Option<Chord> {
    let s = s.strip_prefix('<').and_then(|x| x.strip_suffix('>')).filter(|x| !x.is_empty()).unwrap_or(s);
    let mut o = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        // A comma directly at the start or after `+` is the key itself.
        let mut from = 0;
        let end = loop {
            match rest[from..].find(',') {
                None => break rest.len(),
                Some(i) => {
                    let at = from + i;
                    if at == 0 || rest[..at].ends_with('+') && at + 1 >= rest.len() {
                        from = at + 1;
                        if from >= rest.len() {
                            break rest.len();
                        }
                        continue;
                    }
                    break at;
                }
            }
        };
        o.push(Key::parse(&rest[..end])?);
        rest = rest.get(end + 1..).unwrap_or("");
    }
    (!o.is_empty()).then_some(o)
}

pub fn chord_name(c: &[Key]) -> String {
    c.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for n in ["Enter", "Ctrl+x", "Shift+Ctrl+Enter", "Ctrl+Alt+?", "Alt+B", "F8", "Ctrl+Spacebar", "Ctrl+]", "Alt+-", "Ctrl+@", "Shift+LeftArrow", ",", "+", "Ctrl++"] {
            assert_eq!(Key::parse(n).unwrap().to_string(), n);
        }
        assert_eq!(Key::parse("Ctrl+Shift+c").unwrap().to_string(), "Ctrl+C");
        assert_eq!(Key::parse("control+leftarrow").unwrap().to_string(), "Ctrl+LeftArrow");
        assert!(Key::parse("Foo+q").is_none());
        assert!(Key::parse("Blah").is_none());
    }

    #[test]
    fn chords() {
        let n = |s: &str| chord_name(&parse_chord(s).unwrap());
        assert_eq!(n("Ctrl+x,Ctrl+e"), "Ctrl+x,Ctrl+e");
        assert_eq!(n("Escape,b"), "Escape,b");
        assert_eq!(parse_chord(",").unwrap(), vec![Key::char(',')]);
        assert_eq!(parse_chord("d,w").unwrap().len(), 2);
        assert_eq!(parse_chord("Escape,.").unwrap().len(), 2);
    }
}
