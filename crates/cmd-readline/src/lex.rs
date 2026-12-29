//! Colours and structure of the input, taken from the real parser.

use rsh_core::parser::{tokenize, Tok};

/// Colour classes; the order is that of `Options::colors`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Class {
    Default,
    Comment,
    Keyword,
    String,
    Operator,
    Variable,
    Command,
    Parameter,
    Type,
    Number,
    Member,
    Emphasis,
    Error,
    Selection,
    Continuation,
    Inline,
    List,
    ListSelected,
    ListTooltip,
}

pub const CLASSES: usize = 19;

#[derive(Default, Clone)]
pub struct Lex {
    /// One class per character.
    pub class: Vec<u8>,
    /// Tokens in character positions, in order.
    pub tokens: Vec<(usize, usize, Tok)>,
    pub error: Option<(usize, usize, String)>,
    /// More input could complete the text.
    pub incomplete: bool,
}

fn class(t: Tok) -> Class {
    match t {
        Tok::Keyword => Class::Keyword,
        Tok::Command => Class::Command,
        Tok::Param => Class::Parameter,
        Tok::Str => Class::String,
        Tok::Var => Class::Variable,
        Tok::Number => Class::Number,
        Tok::Operator => Class::Operator,
        Tok::Type => Class::Type,
        Tok::Member => Class::Member,
        Tok::Comment => Class::Comment,
        Tok::Arg => Class::Default,
    }
}

pub fn lex(text: &[char]) -> Lex {
    let s: String = text.iter().collect();
    // Character position of every byte offset.
    let ascii = s.len() == text.len();
    let map: Vec<u32> = if ascii {
        vec![]
    } else {
        let mut m = Vec::with_capacity(s.len() + 1);
        for (i, c) in text.iter().enumerate() {
            m.extend(std::iter::repeat_n(i as u32, c.len_utf8()));
        }
        m.push(text.len() as u32);
        m
    };
    let at = |b: usize| if ascii { b.min(text.len()) } else { map[b.min(s.len())] as usize };
    let mut o = Lex { class: vec![0; text.len()], ..Default::default() };
    let mut from = 0;
    let mut spans: Vec<(usize, usize, Tok)> = Vec::new();
    for round in 0..8 {
        let (toks, err) = tokenize(&s[from..]);
        spans.extend(toks.into_iter().map(|((a, b), t)| (from + a as usize, from + b as usize, t)));
        let Some(e) = err else { break };
        let (a, b) = (from + e.span.0 as usize, (from + e.span.1 as usize).min(s.len()));
        if round == 0 {
            o.incomplete = e.incomplete;
            if !e.incomplete {
                o.error = Some((at(a), at(b).max(at(a) + 1).min(text.len()), e.msg));
            }
        }
        if e.incomplete {
            // An open string or comment colours the rest.
            let r = s[a.min(s.len())..].trim_start();
            let t = match r.chars().next() {
                Some('"' | '\'' | '@') if e.id.contains("String") || e.id.contains("Terminator") => Some(Tok::Str),
                Some('<') => Some(Tok::Comment),
                _ => None,
            };
            if let Some(t) = t {
                spans.push((s.len() - r.len(), s.len(), t));
            }
            break;
        }
        // Colour what follows the error on its own.
        let Some(n) = s.get(b.max(a)..).and_then(|r| r.find([' ', ';', '\n', '|']).map(|n| b.max(a) + n + 1)) else { break };
        from = n;
        if from >= s.len() {
            break;
        }
    }
    let mut paint = spans.clone();
    // Tokens inside of others, such as variables in strings, win.
    paint.sort_by_key(|t| std::cmp::Reverse(t.1 - t.0));
    for (a, b, t) in paint {
        let (a, b) = (at(a), at(b));
        if a < b {
            o.class[a..b].fill(class(t) as u8);
        }
    }
    // A backtick at the end continues the line.
    let ticks = text.iter().rev().take_while(|c| **c == '`').count();
    if ticks % 2 == 1 && o.error.is_none() && !o.quoted(text.len() - 1) {
        o.incomplete = true;
    }
    if let Some((a, b, _)) = &o.error {
        if a < b {
            o.class[*a..*b].fill(Class::Error as u8);
        }
    }
    o.tokens = spans.into_iter().map(|(a, b, t)| (at(a), at(b), t)).collect();
    o.tokens.sort_by_key(|t| (t.0, t.1));
    o
}

impl Lex {
    /// Outermost tokens as shell words: (start, end).
    pub fn words(&self) -> Vec<(usize, usize)> {
        let mut o: Vec<(usize, usize)> = Vec::new();
        for (a, b, _) in &self.tokens {
            match o.last_mut() {
                Some(l) if *a < l.1 => l.1 = l.1.max(*b),
                _ => o.push((*a, *b)),
            }
        }
        o
    }
    /// The position is inside a string or comment.
    pub fn quoted(&self, i: usize) -> bool {
        self.class.get(i).is_some_and(|c| *c == Class::String as u8 || *c == Class::Comment as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classes(s: &str) -> String {
        let t: Vec<char> = s.chars().collect();
        lex(&t).class.iter().map(|c| b"dcksovCptnmeEXXXXXX"[*c as usize] as char).collect()
    }

    #[test]
    fn colours() {
        assert_eq!(classes("Get-Item -Path 'a' # x"), "CCCCCCCCdpppppdsssdccc");
        assert_eq!(classes("$a = 1"), "vvdodn");
        assert_eq!(&classes("if (1) { 2 }")[..2], "kk");
        assert_eq!(&classes("\"a $b c\"")[..], "sssvvsss");
        assert_eq!(classes("\"äö\" + 1"), "ssssdodn");
    }

    #[test]
    fn incomplete_and_wrong() {
        let l = |s: &str| {
            let t: Vec<char> = s.chars().collect();
            lex(&t)
        };
        for s in ["if (1) {", "'abc", "@'\nabc", "1 +", "Get-Item |", "(1", "@{a=1", "<# x", "\"a $(", "foo `"] {
            let x = l(s);
            assert!(x.incomplete, "{s:?} must be incomplete: {:?}", x.error);
        }
        for s in ["1", "Get-Item", "", "}", "1 2 3 )", "if (1) {2}"] {
            assert!(!l(s).incomplete, "{s:?} must not be incomplete");
        }
        assert!(l("a } b").error.is_some());
        assert_eq!(classes("'abc"), "ssss");
        assert_eq!(&classes(") ; $x")[4..], "vv");
    }
}
