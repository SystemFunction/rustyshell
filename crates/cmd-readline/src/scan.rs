//! A tolerant look at unfinished input: where is the cursor? The real parser
//! needs complete text; this one only follows quotes, brackets, separators
//! and words up to the cursor.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Code,
    /// Inside a string that starts at this position.
    Single(usize),
    Double(usize),
    Comment(usize),
}

/// A command or expression between separators.
#[derive(Clone, Debug, Default)]
pub struct Segment {
    pub start: usize,
    /// Earlier elements of the same pipeline.
    pub pipe: Vec<(usize, usize)>,
    pub words: Vec<Word>,
    /// Right side of an assignment to this variable, or value of a hash key.
    pub assigns: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Word {
    pub start: usize,
    pub end: usize,
    /// Follows a comma, so it belongs to the same argument.
    pub joined: bool,
}

#[derive(Clone, Debug)]
pub struct Frame {
    /// `(`, `{`, `[`, `H` for `@{`, `"` for a string with a subexpression.
    pub open: char,
    pub pos: usize,
    pub seg: Segment,
    /// Keys of a hash table that have a value already.
    pub keys: Vec<String>,
}

/// Something a variable was set to earlier in the input.
#[derive(Clone, Debug)]
pub struct Assign {
    pub name: String,
    pub ty: Option<String>,
    pub value: Option<(usize, usize)>,
    /// Loop variable: takes the elements of the value.
    pub each: bool,
}

pub struct Scan {
    pub place: Place,
    /// Outermost first; the last one contains the cursor.
    pub frames: Vec<Frame>,
    pub assigns: Vec<Assign>,
    /// Start and end of finished strings and brackets.
    pub pairs: Vec<(usize, usize)>,
}

pub fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `[type]$name` or `$name`: type and name.
fn declared(w: &str) -> Option<(Option<String>, String)> {
    let (ty, rest) = match w.strip_prefix('[') {
        Some(r) => {
            let i = r.rfind(']')?;
            (Some(r[..i].to_string()), r[i + 1..].trim())
        }
        None => (None, w),
    };
    let n = rest.strip_prefix('$')?;
    let n = n.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(n);
    let n = n.rsplit(':').next().unwrap_or(n);
    (!n.is_empty() && n.chars().all(is_name)).then(|| (ty, n.to_string()))
}

impl Scan {
    pub fn frame(&self) -> &Frame {
        self.frames.last().unwrap()
    }
    pub fn seg(&self) -> &Segment {
        &self.frame().seg
    }
}

struct S<'a> {
    t: &'a [char],
    frames: Vec<Frame>,
    assigns: Vec<Assign>,
    pairs: Vec<(usize, usize)>,
    /// A word is being read.
    open: bool,
    joined: bool,
}

impl S<'_> {
    fn text(&self, a: usize, b: usize) -> String {
        self.t[a..b].iter().collect()
    }
    fn seg(&mut self) -> &mut Segment {
        &mut self.frames.last_mut().unwrap().seg
    }
    fn word(&mut self, i: usize) {
        if !self.open {
            let joined = std::mem::take(&mut self.joined);
            self.seg().words.push(Word { start: i, end: i, joined });
            self.open = true;
        }
    }
    fn end_word(&mut self, i: usize) {
        if std::mem::take(&mut self.open) {
            let w = {
                let w = self.seg().words.last_mut().unwrap();
                w.end = i;
                *w
            };
            // `[string]$x` in parameters and assignments.
            if self.t[w.start] == '[' {
                if let Some((ty @ Some(_), name)) = declared(&self.text(w.start, w.end)) {
                    self.assigns.push(Assign { name, ty, value: None, each: false });
                }
            }
        }
    }
    fn end_segment(&mut self, i: usize) {
        self.end_word(i);
        self.joined = false;
        let s = self.seg().clone();
        let begin = s.pipe.first().map_or(s.start, |p| p.0);
        if let Some(n) = &s.assigns {
            if let Some((ty, name)) = declared(n) {
                self.assigns.push(Assign { name, ty, value: Some((begin, i)), each: false });
            }
        }
        // `$x in ...` of a foreach statement.
        if s.words.len() > 2 && self.text(s.words[1].start, s.words[1].end).eq_ignore_ascii_case("in") {
            if let Some((ty, name)) = declared(&self.text(s.words[0].start, s.words[0].end)) {
                self.assigns.push(Assign { name, ty, value: Some((s.words[2].start, i)), each: true });
            }
        }
    }
    fn new_segment(&mut self, i: usize, assigns: Option<String>) {
        *self.seg() = Segment { start: i, assigns, ..Default::default() };
    }
    fn push(&mut self, open: char, pos: usize, inner: usize) {
        self.frames.push(Frame { open, pos, seg: Segment { start: inner, ..Default::default() }, keys: vec![] });
        self.open = false;
        self.joined = false;
    }
}

/// Scans `t`, which ends at the cursor.
pub fn scan(t: &[char]) -> Scan {
    let n = t.len();
    let mut s = S { t, frames: vec![], assigns: vec![], pairs: vec![], open: false, joined: false };
    s.push('\0', 0, 0);
    let mut i = 0;
    let mut place = Place::Code;
    // Position from which a double-quoted string goes on.
    let mut string: Option<usize> = None;
    'outer: while i < n || string.is_some() {
        if let Some(st) = string.take() {
            let here = t.get(st) == Some(&'@');
            loop {
                if i >= n {
                    place = Place::Double(st);
                    break 'outer;
                }
                match t[i] {
                    '`' if !here => i += 2,
                    '"' if here => {
                        if i + 1 < n && t[i + 1] == '@' && t[i - 1] == '\n' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    '"' if i + 1 < n && t[i + 1] == '"' => i += 2,
                    '"' => {
                        i += 1;
                        break;
                    }
                    '$' if i + 1 < n && t[i + 1] == '(' => {
                        s.frames.push(Frame { open: '"', pos: st, seg: Segment::default(), keys: vec![] });
                        s.push('(', i + 1, i + 2);
                        i += 2;
                        continue 'outer;
                    }
                    _ => i += 1,
                }
            }
            let i = i.min(n);
            s.pairs.push((st, i));
            continue;
        }
        let c = t[i];
        match c {
            '#' if !s.open => {
                let st = i;
                while i < n && t[i] != '\n' {
                    i += 1;
                }
                if i >= n {
                    place = Place::Comment(st);
                }
            }
            '<' if i + 1 < n && t[i + 1] == '#' && !s.open => {
                let st = i;
                i += 2;
                while i < n && !(t[i] == '>' && t[i - 1] == '#') {
                    i += 1;
                }
                if i >= n {
                    place = Place::Comment(st);
                }
                i += 1;
            }
            '\'' | '"' | '@' if c != '@' || i + 1 < n && matches!(t[i + 1], '\'' | '"') => {
                s.word(i);
                let st = i;
                let q = if c == '@' { t[i + 1] } else { c };
                i += if c == '@' { 2 } else { 1 };
                if q == '"' {
                    string = Some(st);
                    continue;
                }
                loop {
                    if i >= n {
                        place = Place::Single(st);
                        break 'outer;
                    }
                    if t[i] == '\'' {
                        if c == '@' {
                            if i + 1 < n && t[i + 1] == '@' && t[i - 1] == '\n' {
                                i += 2;
                                break;
                            }
                        } else if i + 1 < n && t[i + 1] == '\'' {
                            i += 1;
                        } else {
                            i += 1;
                            break;
                        }
                    }
                    i += 1;
                }
                s.pairs.push((st, i));
            }
            '`' => {
                // At the end of a line it joins it with the next one.
                let nl = t.get(i + 1) == Some(&'\n') || t.get(i + 1) == Some(&'\r');
                if !nl {
                    s.word(i);
                }
                i += 2;
            }
            // `${any name}`
            '$' if i + 1 < n && t[i + 1] == '{' => {
                s.word(i);
                let st = i;
                while i < n && t[i] != '}' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                    s.pairs.push((st, i));
                }
            }
            '(' | '{' | '@' if c != '@' || i + 1 < n && matches!(t[i + 1], '(' | '{') => {
                // A block after a finished word is a word of its own.
                if c == '{' && s.open {
                    let w = s.seg().words.last().unwrap().start;
                    if t[w] != '$' || t[i - 1] != '$' {
                        s.end_word(i);
                    }
                }
                s.word(i);
                let hash = c == '@' && t[i + 1] == '{';
                let at = if c == '@' { i + 1 } else { i };
                s.push(if hash { 'H' } else { t[at] }, i, at + 1);
                i = at + 1;
            }
            '[' if !s.open || t[s.frames.last().unwrap().seg.words.last().unwrap().start..i].iter().any(|c| matches!(c, '$' | '[' | '(' | '@')) => {
                s.word(i);
                s.push('[', i, i + 1);
                i += 1;
            }
            ')' | '}' | ']' => {
                let open = match c {
                    ')' => "(",
                    ']' => "[",
                    _ => "{H",
                };
                match s.frames.iter().rposition(|f| open.contains(f.open)).filter(|k| *k > 0) {
                    Some(k) => {
                        s.end_segment(i);
                        s.frames.truncate(k + 1);
                        let f = s.frames.pop().unwrap();
                        s.pairs.push((f.pos, i + 1));
                        s.joined = false;
                        i += 1;
                        if s.frames.last().unwrap().open == '"' {
                            // Back in the string.
                            let f = s.frames.pop().unwrap();
                            s.open = true;
                            string = Some(f.pos);
                        } else {
                            s.open = true;
                            // After a block a new statement can follow.
                            if c == '}' && f.open == '{' && t.get(i).is_none_or(|c| c.is_whitespace()) {
                                s.end_word(i);
                                let ws = s.seg().words.clone();
                                let first = ws.first().map(|w| s.text(w.start, w.end).to_ascii_lowercase()).unwrap_or_default();
                                let stmt = matches!(first.as_str(), "function" | "filter" | "if" | "else" | "elseif" | "foreach" | "for" | "while" | "do" | "switch" | "try" | "catch" | "finally" | "class" | "enum" | "begin" | "process" | "end" | "trap");
                                if stmt && !(first == "do") {
                                    s.new_segment(i, None);
                                }
                            }
                        }
                    }
                    None => {
                        s.word(i);
                        i += 1;
                    }
                }
            }
            '\n' | ';' => {
                // A line break after `|`, `,` or an operator continues.
                let going = c == '\n' && !s.open && (s.joined || s.seg().words.is_empty() && !s.seg().pipe.is_empty());
                if !going {
                    s.end_segment(i);
                    s.new_segment(i + 1, None);
                }
                i += 1;
            }
            '|' | '&' => {
                let double = t.get(i + 1) == Some(&c);
                if c == '&' && !double && s.seg().words.is_empty() {
                    // Call operator.
                    s.word(i);
                    s.end_word(i + 1);
                } else if c == '&' && !double && i > 0 && t[i - 1] == '>' {
                    // `2>&1`
                } else if double || c == '&' {
                    s.end_segment(i);
                    s.new_segment(i + 1 + double as usize, None);
                } else {
                    s.end_word(i);
                    s.joined = false;
                    let seg = s.seg();
                    let mut pipe = std::mem::take(&mut seg.pipe);
                    pipe.push((seg.start, i));
                    let assigns = seg.assigns.take();
                    *seg = Segment { start: i + 1, pipe, words: vec![], assigns };
                }
                i += 1 + double as usize;
            }
            '=' => {
                let ws = s.seg().words.clone();
                let hash = s.frames.last().unwrap().open == 'H';
                let target = ws.first().is_some_and(|w| matches!(t[w.start], '$' | '[')) && ws.len() <= 2;
                if (hash || target) && s.seg().assigns.is_none() {
                    s.end_word(i);
                    let w = s.seg().words.first().copied();
                    let name = w.map(|w| s.text(w.start, w.end.max(w.start + 1).min(i)).trim_end_matches(['+', '-', '*', '/', '%', '?']).to_string()).unwrap_or_default();
                    if hash {
                        s.frames.last_mut().unwrap().keys.push(name.trim_matches(['"', '\'']).to_string());
                    }
                    s.new_segment(i + 1, Some(name));
                } else {
                    s.word(i);
                }
                i += 1;
            }
            ',' => {
                s.end_word(i);
                s.joined = true;
                i += 1;
            }
            c if c.is_whitespace() => {
                s.end_word(i);
                i += 1;
            }
            _ => {
                s.word(i);
                i += 1;
            }
        }
    }
    if s.open {
        let w = s.seg().words.last_mut().unwrap();
        w.end = n;
    }
    // An empty word at the cursor keeps the role of a separator visible.
    if !s.open {
        let joined = s.joined;
        s.seg().words.push(Word { start: n, end: n, joined });
    }
    Scan { place, frames: s.frames, assigns: s.assigns, pairs: s.pairs }
}

/// Start of the expression that ends at `end`: a chain of names, members,
/// calls and indexes.
pub fn expr_start(t: &[char], pairs: &[(usize, usize)], end: usize) -> usize {
    let mut i = end;
    loop {
        if i == 0 {
            return 0;
        }
        if let Some((a, _)) = pairs.iter().find(|p| p.1 == i) {
            i = *a;
            // `@(`, `$(`, `@{` start the expression.
            if i > 0 && t[i] == '(' && t[i - 1] == '$' {
                i -= 1;
            }
            // `[type]` before a value or `::`, a call or an index go on.
            let more = i > 0 && match t[i] {
                '(' | '{' | '[' => is_name(t[i - 1]) || matches!(t[i - 1], ')' | ']' | '}'),
                _ => t[i - 1] == '.' && i > 1,
            };
            if !more {
                return i;
            }
            continue;
        }
        let c = t[i - 1];
        if is_name(c) {
            while i > 0 && (is_name(t[i - 1]) || t[i - 1] == ':' && i > 1 && is_name(t[i - 2])) {
                i -= 1;
            }
            if i > 0 && matches!(t[i - 1], '$' | '@') {
                return i - 1;
            }
            if i > 0 && (t[i - 1] == '.' || t[i - 1] == ':') {
                continue;
            }
            return i;
        }
        match c {
            '.' => i -= 1,
            ':' if i > 1 && t[i - 2] == ':' => i -= 2,
            '?' | '$' | '^' if i > 1 && t[i - 2] == '$' => return i - 2,
            _ => return i,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(s: &str) -> String {
        let t: Vec<char> = s.chars().collect();
        let r = scan(&t);
        let f = r.frame();
        let w: Vec<String> = f.seg.words.iter().map(|w| format!("{}{}", if w.joined { "," } else { "" }, t[w.start..w.end].iter().collect::<String>())).collect();
        format!("{:?} {} {}", r.place, r.frames.iter().skip(1).map(|f| f.open).collect::<String>(), w.join("|"))
    }

    #[test]
    fn words_and_frames() {
        assert_eq!(show("Get-Item -Path a, b"), "Code  Get-Item|-Path|a|,b");
        assert_eq!(show("a; b | c 'x y' "), "Code  c|'x y'|");
        assert_eq!(show("if (Get-"), "Code ( Get-");
        assert_eq!(show("$x = Get-I"), "Code  Get-I");
        assert_eq!(show("1..3 | % { $_.a"), "Code { $_.a");
        assert_eq!(show("\"a $(gci -r"), "Code \"( gci|-r");
        assert_eq!(show("\"a $(gci) b"), "Double(0)  \"a $(gci) b");
        assert_eq!(show("f \"a b"), "Double(2)  f|\"a b");
        assert_eq!(show("f 'a b"), "Single(2)  f|'a b");
        assert_eq!(show("f # c"), "Comment(2)  f|");
        assert_eq!(show("@{a=1; b"), "Code H b");
        assert_eq!(show("@{a="), "Code H ");
        assert_eq!(show("[System.IO.Pa"), "Code [ System.IO.Pa");
        assert_eq!(show("(gci).Na"), "Code  (gci).Na");
        assert_eq!(show("& foo x"), "Code  &|foo|x");
        assert_eq!(show("function foo { 1 } foo -A"), "Code  foo|-A");
        assert_eq!(show("gci |\n sort x"), "Code  sort|x");
        assert_eq!(show("f ${a b"), "Code  f|${a b");
        assert_eq!(show("f ${a b}.x y"), "Code  f|${a b}.x|y");
    }

    #[test]
    fn assignments() {
        let t: Vec<char> = "[string]$a = 'x'; $b = gci | sort; foreach ($c in $b) { [int]$d; ".chars().collect();
        let a: Vec<String> = scan(&t).assigns.iter().map(|a| format!("{}:{:?}:{:?}:{}", a.name, a.ty, a.value.map(|v| t[v.0..v.1].iter().collect::<String>()), a.each)).collect();
        assert_eq!(a, ["a:Some(\"string\"):None:false", "a:Some(\"string\"):Some(\" 'x'\"):false", "b:None:Some(\" gci | sort\"):false", "c:None:Some(\"$b\"):true", "d:Some(\"int\"):None:false"]);
    }

    #[test]
    fn expressions() {
        let e = |s: &str| {
            let t: Vec<char> = s.chars().collect();
            let r = scan(&t);
            t[expr_start(&t, &r.pairs, t.len())..].iter().collect::<String>()
        };
        assert_eq!(e("1+$x.a"), "$x.a");
        assert_eq!(e("foo (gci | sort).Name"), "(gci | sort).Name");
        assert_eq!(e("!$a[0].b(1, 2)"), "$a[0].b(1, 2)");
        assert_eq!(e("= [math]"), "[math]");
        assert_eq!(e("x \"abc\""), "\"abc\"");
        assert_eq!(e("$env:PATH"), "$env:PATH");
        assert_eq!(e("[a]::B"), "[a]::B");
    }
}
