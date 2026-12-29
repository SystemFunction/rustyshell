//! A Markdown reader (CommonMark with tables, task lists, footnotes and extra
//! emphasis) with HTML and terminal output.

use rsh_core::dotnet::statics::html_decode;
use rustc_hash::FxHashMap;
use std::rc::Rc;

pub enum Block {
    Para(Vec<Inline>),
    Head(usize, Vec<Inline>),
    Code { lang: String, text: String },
    Quote(Vec<Block>),
    List { start: Option<u64>, loose: bool, items: Vec<Item> },
    Table { align: Vec<char>, rows: Vec<Vec<Vec<Inline>>> },
    Html(String),
    Rule,
}

pub struct Item {
    /// State of the box of a task.
    task: Option<bool>,
    body: Vec<Block>,
}

pub enum Inline {
    Text(String),
    Code(String),
    Tag(&'static str, Vec<Inline>),
    Link { url: String, title: String, body: Vec<Inline> },
    Image { url: String, title: String, body: Vec<Inline> },
    Html(String),
    Note(usize),
    Soft,
    Hard,
}

impl Block {
    /// Name of the matching class of the original library.
    pub fn class(&self) -> &'static str {
        match self {
            Block::Para(_) => "Markdig.Syntax.ParagraphBlock",
            Block::Head(..) => "Markdig.Syntax.HeadingBlock",
            Block::Code { .. } => "Markdig.Syntax.FencedCodeBlock",
            Block::Quote(_) => "Markdig.Syntax.QuoteBlock",
            Block::List { .. } => "Markdig.Syntax.ListBlock",
            Block::Table { .. } => "Markdig.Extensions.Tables.Table",
            Block::Html(_) => "Markdig.Syntax.HtmlBlock",
            Block::Rule => "Markdig.Syntax.ThematicBreakBlock",
        }
    }
}

pub struct Doc {
    pub blocks: Vec<Block>,
    notes: Vec<(String, Vec<Block>)>,
}

// ---- lines -------------------------------------------------------------------------

fn indent(l: &str) -> usize {
    l.len() - l.trim_start_matches(' ').len()
}
fn blank(l: &str) -> bool {
    l.trim().is_empty()
}
/// Removes up to `n` leading spaces.
fn strip(l: &str, n: usize) -> &str {
    &l[indent(l).min(n)..]
}

fn is_rule(l: &str) -> bool {
    let t = l.trim();
    let Some(c) = t.chars().next().filter(|c| matches!(c, '-' | '*' | '_')) else { return false };
    indent(l) < 4 && t.chars().all(|x| x == c || x == ' ') && t.chars().filter(|x| *x == c).count() > 2
}

fn heading(l: &str) -> Option<(usize, &str)> {
    let t = l.trim_start_matches(' ');
    let n = t.len() - t.trim_start_matches('#').len();
    let rest = &t[n..];
    if indent(l) > 3 || !(1..=6).contains(&n) || !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    let r = rest.trim();
    let cut = r.trim_end_matches('#');
    Some((n, if cut.is_empty() || cut.ends_with(' ') { cut.trim_end() } else { r }))
}

/// Fence sign, length and info text.
fn fence(l: &str) -> Option<(char, usize, &str)> {
    let t = l.trim_start_matches(' ');
    let c = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let n = t.len() - t.trim_start_matches(c).len();
    let info = t[n..].trim();
    (indent(l) < 4 && n > 2 && !(c == '`' && info.contains('`'))).then_some((c, n, info))
}

struct Marker {
    sign: char,
    start: Option<u64>,
    /// Column where the text of the item starts.
    text: usize,
    empty: bool,
}

fn marker(l: &str) -> Option<Marker> {
    let ind = indent(l);
    let t = &l[ind..];
    if ind > 3 {
        return None;
    }
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    let sign = t[digits..].chars().next()?;
    let ok = if digits == 0 { matches!(sign, '-' | '+' | '*') } else { digits < 10 && matches!(sign, '.' | ')') };
    let rest = t.get(digits + 1..)?;
    if !ok || !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    let gap = indent(rest);
    let empty = blank(rest);
    let gap = if empty || gap > 4 { 1 } else { gap };
    Some(Marker { sign, start: t[..digits].parse().ok(), text: ind + digits + 1 + gap, empty })
}

const HTML_BLOCKS: &str = " address article aside base basefont blockquote body caption center col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem nav noframes ol optgroup option p param section source summary table tbody td tfoot th thead title tr track ul ";

/// How a block of raw HTML ends: with a text, or (empty) at a blank line.
fn html_end(l: &str, inside: bool) -> Option<&'static str> {
    let t = l.trim_start_matches(' ');
    if indent(l) > 3 || !t.starts_with('<') {
        return None;
    }
    let low = t.to_ascii_lowercase();
    for (a, b) in [("<!--", "-->"), ("<?", "?>"), ("<![cdata[", "]]>"), ("<!", ">"), ("<script", "</script>"), ("<pre", "</pre>"), ("<style", "</style>"), ("<textarea", "</textarea>")] {
        if low.starts_with(a) && (a.starts_with("<!") || a == "<?" || !low[a.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')) {
            return Some(b);
        }
    }
    let name: String = low.trim_start_matches(['<', '/']).chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    if !name.is_empty() && HTML_BLOCKS.contains(&format!(" {name} ")) {
        return Some("");
    }
    (!inside && html_tag(t).is_some_and(|n| blank(&t[n..]))).then_some("")
}

/// Length of a complete tag or comment at the start of a text.
fn html_tag(t: &str) -> Option<usize> {
    if t.starts_with("<!--") {
        return t[4..].find("-->").map(|n| n + 7);
    }
    let b = t.as_bytes();
    let close = b.get(1) == Some(&b'/');
    let mut i = 1 + close as usize;
    if !b.get(i)?.is_ascii_alphabetic() {
        return None;
    }
    while b.get(i).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'-') {
        i += 1;
    }
    if !matches!(b.get(i)?, b' ' | b'\n' | b'>' | b'/') {
        return None;
    }
    let mut quote = 0;
    while let Some(&c) = b.get(i) {
        match c {
            _ if quote != 0 => {
                if c == quote {
                    quote = 0;
                }
            }
            b'"' | b'\'' if !close && b[i - 1] == b'=' => quote = c,
            b'>' => return Some(i + 1),
            b'<' | b'`' => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Cells of a table row.
fn cells(l: &str) -> Vec<String> {
    let t = l.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let mut v = vec![String::new()];
    let mut code = false;
    let mut it = t.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if it.peek() == Some(&'|') => {
                it.next();
                v.last_mut().unwrap().push('|');
            }
            '`' => {
                code = !code;
                v.last_mut().unwrap().push(c);
            }
            '|' if !code => v.push(String::new()),
            c => v.last_mut().unwrap().push(c),
        }
    }
    if v.len() > 1 && blank(v.last().unwrap()) {
        v.pop();
    }
    v.iter().map(|c| c.trim().to_string()).collect()
}

/// Alignments of a delimiter row.
fn delimiters(l: &str) -> Option<Vec<char>> {
    if !l.contains('|') && !l.contains(':') || !l.contains('-') {
        return None;
    }
    cells(l)
        .iter()
        .map(|c| {
            let m = c.trim_matches(':');
            (!m.is_empty() && m.bytes().all(|b| b == b'-')).then(|| match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => 'c',
                (true, false) => 'l',
                (false, true) => 'r',
                _ => ' ',
            })
        })
        .collect()
}

fn label(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Blocks before their text is read: references may come later in the file.
enum Raw {
    Text(String),
    Head(usize, String),
    Quote(Vec<Raw>),
    List(Option<u64>, bool, Vec<Vec<Raw>>),
    Table(Vec<char>, Vec<Vec<String>>),
    Done(Block),
}

#[derive(Default)]
struct Parser {
    links: FxHashMap<String, (String, String)>,
    notes: Vec<(String, Vec<Raw>)>,
    /// Footnotes in the order of their first use.
    used: Vec<String>,
    extras: bool,
}

pub fn parse(text: &str, extras: bool) -> Doc {
    let lines: Vec<String> = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|l| {
            // Tabs only matter before the text.
            let mut o = String::new();
            let mut it = l.char_indices();
            for (i, c) in it.by_ref() {
                match c {
                    ' ' => o.push(' '),
                    '\t' => o.push_str(&"    "[o.len() % 4..]),
                    _ => {
                        o.push_str(&l[i..]);
                        break;
                    }
                }
            }
            o
        })
        .collect();
    let mut p = Parser { extras, ..Default::default() };
    let raw = p.blocks(&lines).0;
    let blocks = p.finish(raw);
    let mut defs: Vec<(String, Vec<Raw>)> = std::mem::take(&mut p.notes);
    let mut notes = vec![];
    let mut i = 0;
    while i < p.used.len() {
        let l = p.used[i].clone();
        if let Some(n) = defs.iter().position(|d| d.0 == l) {
            let body = defs.swap_remove(n).1;
            notes.push((l, p.finish(body)));
        }
        i += 1;
    }
    Doc { blocks, notes }
}

impl Parser {
    /// Whether a line ends a paragraph before it.
    fn interrupts(&self, l: &str) -> bool {
        is_rule(l) || heading(l).is_some() || fence(l).is_some() || indent(l) < 4 && l.trim_start().starts_with('>') || html_end(l, true).is_some() || marker(l).is_some_and(|m| !m.empty && m.start.unwrap_or(1) == 1)
    }

    /// Second value: a blank line lies between two of the blocks.
    fn blocks(&mut self, l: &[String]) -> (Vec<Raw>, bool) {
        let mut v = vec![];
        let (mut i, mut gap, mut loose) = (0, false, false);
        while i < l.len() {
            let line = &l[i];
            if blank(line) {
                gap = !v.is_empty();
                i += 1;
                continue;
            }
            loose |= gap;
            gap = false;
            if indent(line) > 3 {
                let st = i;
                while i < l.len() && (blank(&l[i]) || indent(&l[i]) > 3) {
                    i += 1;
                }
                let mut end = i;
                while blank(&l[end - 1]) {
                    end -= 1;
                }
                gap = end < i;
                let text = l[st..end].iter().map(|x| format!("{}\n", strip(x, 4))).collect();
                v.push(Raw::Done(Block::Code { lang: String::new(), text }));
            } else if let Some((c, n, info)) = fence(line) {
                let ind = indent(line);
                let lang = info.split_whitespace().next().unwrap_or("").to_string();
                i += 1;
                let mut text = String::new();
                while i < l.len() {
                    if fence(&l[i]).is_some_and(|f| f.0 == c && f.1 >= n && f.2.is_empty()) {
                        i += 1;
                        break;
                    }
                    text.push_str(strip(&l[i], ind));
                    text.push('\n');
                    i += 1;
                }
                v.push(Raw::Done(Block::Code { lang, text }));
            } else if let Some((n, t)) = heading(line) {
                v.push(Raw::Head(n, t.to_string()));
                i += 1;
            } else if is_rule(line) {
                v.push(Raw::Done(Block::Rule));
                i += 1;
            } else if line.trim_start().starts_with('>') {
                let mut inner: Vec<String> = vec![];
                while i < l.len() {
                    let t = l[i].trim_start();
                    if let Some(r) = t.strip_prefix('>').filter(|_| indent(&l[i]) < 4) {
                        inner.push(r.strip_prefix(' ').unwrap_or(r).to_string());
                    } else if !blank(t) && inner.last().is_some_and(|p| !blank(p) && fence(p).is_none()) && !self.interrupts(&l[i]) {
                        inner.push(t.to_string());
                    } else {
                        break;
                    }
                    i += 1;
                }
                let b = self.blocks(&inner).0;
                v.push(Raw::Quote(b));
            } else if let Some(m) = marker(line) {
                let mut items = vec![];
                let mut open = false;
                let start = m.start;
                let sign = m.sign;
                let mut next = Some(m);
                while let Some(m) = next.take() {
                    let mut inner = vec![l[i].get(m.text..).unwrap_or("").to_string()];
                    i += 1;
                    while i < l.len() {
                        let x = &l[i];
                        if blank(x) {
                            if m.empty && inner.len() == 1 {
                                break;
                            }
                            inner.push(String::new());
                        } else if indent(x) >= m.text {
                            inner.push(x[m.text..].to_string());
                        } else if !blank(inner.last().unwrap()) && !self.interrupts(x) && marker(x).is_none() {
                            inner.push(x.trim_start().to_string());
                        } else {
                            break;
                        }
                        i += 1;
                    }
                    let mut after = false;
                    while inner.len() > 1 && blank(inner.last().unwrap()) {
                        inner.pop();
                        after = true;
                    }
                    let (b, inside) = self.blocks(&inner);
                    items.push(b);
                    open |= inside;
                    next = l.get(i).filter(|x| !is_rule(x)).and_then(|x| marker(x)).filter(|n| n.sign == sign && n.start.is_some() == start.is_some());
                    if next.is_some() {
                        open |= after;
                    } else {
                        gap = after;
                    }
                }
                v.push(Raw::List(start, open, items));
            } else if let Some(end) = html_end(line, false) {
                let mut t = String::new();
                while i < l.len() {
                    if end.is_empty() && blank(&l[i]) {
                        break;
                    }
                    t.push_str(&l[i]);
                    t.push('\n');
                    i += 1;
                    if !end.is_empty() && l[i - 1].to_ascii_lowercase().contains(end) {
                        break;
                    }
                }
                v.push(Raw::Done(Block::Html(t)));
            } else if let Some(n) = self.definition(l, i) {
                i = n;
            } else if let Some(a) = l.get(i + 1).filter(|_| self.extras && line.contains('|')).and_then(|d| delimiters(d)).filter(|a| a.len() == cells(line).len()) {
                let mut rows = vec![cells(line)];
                i += 2;
                while i < l.len() && !blank(&l[i]) && !self.interrupts(&l[i]) {
                    let mut c = cells(&l[i]);
                    c.resize(a.len(), String::new());
                    rows.push(c);
                    i += 1;
                }
                v.push(Raw::Table(a, rows));
            } else {
                let mut t = vec![line.trim_start().to_string()];
                i += 1;
                let mut head = 0;
                while i < l.len() && !blank(&l[i]) {
                    let x = l[i].trim();
                    if indent(&l[i]) < 4 && (x.bytes().all(|b| b == b'=') || x.bytes().all(|b| b == b'-')) {
                        head = if x.starts_with('=') { 1 } else { 2 };
                        i += 1;
                        break;
                    }
                    if self.interrupts(&l[i]) {
                        break;
                    }
                    t.push(l[i].trim_start().to_string());
                    i += 1;
                }
                let t = t.join("\n");
                let t = t.trim_end().to_string();
                v.push(if head > 0 { Raw::Head(head, t) } else { Raw::Text(t) });
            }
        }
        (v, loose)
    }

    /// Reads a link or footnote definition; returns the line after it.
    fn definition(&mut self, l: &[String], at: usize) -> Option<usize> {
        let t = l[at].trim();
        let (name, rest) = t.strip_prefix('[')?.split_once("]:")?;
        if name.is_empty() || name.contains(['[', ']']) {
            return None;
        }
        if let Some(n) = name.strip_prefix('^') {
            if !self.extras {
                return None;
            }
            let mut inner = vec![rest.trim_start().to_string()];
            let mut i = at + 1;
            while i < l.len() && (blank(&l[i]) && l.get(i + 1).is_some_and(|x| indent(x) > 3) || indent(&l[i]) > 3) {
                inner.push(strip(&l[i], 4).to_string());
                i += 1;
            }
            let b = self.blocks(&inner).0;
            self.notes.push((n.to_string(), b));
            return Some(i);
        }
        let c: Vec<char> = rest.trim().chars().collect();
        let (url, n) = destination(&c, 0)?;
        let (title, end) = title(&c, n);
        if url.is_empty() || end < c.len() {
            return None;
        }
        self.links.entry(label(name)).or_insert((url, title));
        Some(at + 1)
    }

    fn finish(&mut self, raw: Vec<Raw>) -> Vec<Block> {
        raw.into_iter()
            .map(|r| match r {
                Raw::Text(t) => Block::Para(self.inlines(&t)),
                Raw::Head(n, t) => Block::Head(n, self.inlines(&t)),
                Raw::Quote(b) => Block::Quote(self.finish(b)),
                Raw::Table(align, rows) => Block::Table { align, rows: rows.iter().map(|r| r.iter().map(|c| self.inlines(c)).collect()).collect() },
                Raw::List(start, loose, items) => Block::List {
                    start,
                    loose,
                    items: items
                        .into_iter()
                        .map(|mut b| {
                            let mut task = None;
                            if let Some(Raw::Text(t)) = b.first_mut().filter(|_| self.extras) {
                                if let Some(x) = t.strip_prefix('[').and_then(|x| x.strip_prefix([' ', 'x', 'X'])).and_then(|x| x.strip_prefix(']')).filter(|x| x.starts_with(' ')) {
                                    task = Some(!t.starts_with("[ "));
                                    *t = x.to_string();
                                }
                            }
                            Item { task, body: self.finish(b) }
                        })
                        .collect(),
                },
                Raw::Done(b) => b,
            })
            .collect()
    }
}

// ---- text --------------------------------------------------------------------------

enum Node {
    In(Inline),
    /// A run of emphasis signs.
    Run { sign: char, left: usize, size: usize, open: bool, close: bool },
    Bracket { image: bool, text: usize },
}

/// Address of a link: `<...>` or without spaces and with balanced brackets.
fn destination(c: &[char], mut i: usize) -> Option<(String, usize)> {
    let mut o = String::new();
    if c.get(i) == Some(&'<') {
        i += 1;
        while *c.get(i)? != '>' {
            if c[i] == '\n' {
                return None;
            }
            i += (c[i] == '\\' && c.get(i + 1).is_some_and(|x| x.is_ascii_punctuation())) as usize;
            o.push(c[i]);
            i += 1;
        }
        return Some((html_decode(&o), i + 1));
    }
    let mut depth = 0;
    while let Some(&x) = c.get(i) {
        match x {
            _ if x.is_whitespace() => break,
            '(' => depth += 1,
            ')' if depth == 0 => break,
            ')' => depth -= 1,
            '\\' if c.get(i + 1).is_some_and(|x| x.is_ascii_punctuation()) => i += 1,
            _ => {}
        }
        o.push(c[i]);
        i += 1;
    }
    Some((html_decode(&o), i))
}

/// Optional title after an address, with the position after it and spaces.
fn title(c: &[char], i: usize) -> (String, usize) {
    let skip = |mut i: usize| {
        while c.get(i).is_some_and(|x| x.is_whitespace()) {
            i += 1;
        }
        i
    };
    let s = skip(i);
    let end = match c.get(s) {
        Some('"') if s > i => '"',
        Some('\'') if s > i => '\'',
        Some('(') if s > i => ')',
        _ => return (String::new(), s),
    };
    let mut o = String::new();
    let mut k = s + 1;
    while let Some(&x) = c.get(k) {
        if x == end {
            return (html_decode(&o), skip(k + 1));
        }
        k += (x == '\\' && c.get(k + 1).is_some_and(|x| x.is_ascii_punctuation())) as usize;
        o.push(c[k]);
        k += 1;
    }
    (String::new(), s)
}

fn plain(v: &[Inline]) -> String {
    v.iter()
        .map(|i| match i {
            Inline::Text(t) | Inline::Code(t) => t.clone(),
            Inline::Tag(_, b) | Inline::Link { body: b, .. } | Inline::Image { body: b, .. } => plain(b),
            Inline::Soft | Inline::Hard => " ".into(),
            Inline::Html(_) | Inline::Note(_) => String::new(),
        })
        .collect()
}

/// Pairs the runs of emphasis signs.
fn emphasis(mut v: Vec<Node>) -> Vec<Inline> {
    let mut c = 0;
    while c < v.len() {
        let Node::Run { sign, left, size, open, close: true } = v[c] else {
            c += 1;
            continue;
        };
        let pair = (0..c).rev().find_map(|o| match v[o] {
            Node::Run { sign: s, left: l, size: z, open: true, close } if s == sign && l > 0 => {
                if matches!(sign, '*' | '_') && (close || open) && (z + size) % 3 == 0 && !(z % 3 == 0 && size % 3 == 0) {
                    return None;
                }
                let both = l.min(left);
                let (n, tag) = match sign {
                    '*' | '_' if both > 1 => (2, "strong"),
                    '*' | '_' => (1, "em"),
                    '~' if both > 1 => (2, "del"),
                    '~' if l == 1 && left == 1 => (1, "sub"),
                    '^' => (1, "sup"),
                    '=' if both > 1 => (2, "mark"),
                    '+' if both > 1 => (2, "ins"),
                    _ => return None,
                };
                Some((o, n, tag))
            }
            _ => None,
        });
        let Some((o, n, tag)) = pair else {
            c += 1;
            continue;
        };
        let inner: Vec<Node> = v.drain(o + 1..c).collect();
        c = o + 1;
        v.insert(c, Node::In(Inline::Tag(tag, flat(inner))));
        c += 1;
        for at in [c, o] {
            if let Node::Run { left, .. } = &mut v[at] {
                *left -= n;
                if *left == 0 {
                    v.remove(at);
                    c -= (at == o) as usize;
                }
            }
        }
    }
    flat(v)
}

fn flat(v: Vec<Node>) -> Vec<Inline> {
    let mut o: Vec<Inline> = Vec::with_capacity(v.len());
    for n in v {
        let i = match n {
            Node::In(i) => i,
            Node::Run { sign, left, .. } => Inline::Text(sign.to_string().repeat(left)),
            Node::Bracket { image, .. } => Inline::Text(if image { "![" } else { "[" }.into()),
        };
        match (o.last_mut(), i) {
            (Some(Inline::Text(a)), Inline::Text(b)) => a.push_str(&b),
            (_, i) => o.push(i),
        }
    }
    o
}

impl Parser {
    fn inlines(&mut self, text: &str) -> Vec<Inline> {
        let c: Vec<char> = text.chars().collect();
        let mut v: Vec<Node> = vec![];
        let mut t = String::new();
        let mut i = 0;
        macro_rules! put {
            ($n:expr) => {{
                if !t.is_empty() {
                    v.push(Node::In(Inline::Text(std::mem::take(&mut t))));
                }
                v.push($n);
            }};
        }
        while i < c.len() {
            let ch = c[i];
            let word_start = i == 0 || c[i - 1].is_whitespace() || matches!(c[i - 1], '(' | '*' | '_' | '~' | '|');
            match ch {
                '\\' => match c.get(i + 1) {
                    Some('\n') => {
                        put!(Node::In(Inline::Hard));
                        i += 2;
                    }
                    Some(x) if x.is_ascii_punctuation() => {
                        t.push(*x);
                        i += 2;
                    }
                    _ => {
                        t.push('\\');
                        i += 1;
                    }
                },
                '`' => {
                    let n = c[i..].iter().take_while(|x| **x == '`').count();
                    let mut k = i + n;
                    let mut end = None;
                    while k < c.len() {
                        if c[k] == '`' {
                            let m = c[k..].iter().take_while(|x| **x == '`').count();
                            if m == n {
                                end = Some(k);
                                break;
                            }
                            k += m;
                        } else {
                            k += 1;
                        }
                    }
                    let Some(e) = end else {
                        t.extend(std::iter::repeat_n('`', n));
                        i += n;
                        continue;
                    };
                    let s: String = c[i + n..e].iter().map(|x| if *x == '\n' { ' ' } else { *x }).collect();
                    let s = match s.strip_prefix(' ').and_then(|x| x.strip_suffix(' ')) {
                        Some(x) if !blank(&s) => x.to_string(),
                        _ => s,
                    };
                    put!(Node::In(Inline::Code(s)));
                    i = e + n;
                }
                '\n' => {
                    let hard = t.ends_with("  ");
                    let n = t.trim_end_matches(' ').len();
                    t.truncate(n);
                    put!(Node::In(if hard { Inline::Hard } else { Inline::Soft }));
                    i += 1;
                    while c.get(i) == Some(&' ') {
                        i += 1;
                    }
                }
                '&' => {
                    let n = c[i..].iter().take(40).position(|x| *x == ';');
                    let e: String = n.map(|n| c[i..=i + n].iter().collect()).unwrap_or_default();
                    let d = html_decode(&e);
                    if !e.is_empty() && d != e {
                        t.push_str(&d);
                        i += n.unwrap() + 1;
                    } else {
                        t.push('&');
                        i += 1;
                    }
                }
                '<' => {
                    let rest: String = c[i..].iter().collect();
                    let auto = rest.find('>').map(|n| &rest[1..n]).filter(|a| !a.is_empty() && !a.contains([' ', '\n', '<']));
                    let scheme = |a: &str| a.split_once(':').is_some_and(|(s, _)| s.len() > 1 && s.starts_with(|c: char| c.is_ascii_alphabetic()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)));
                    let mail = |a: &str| a.split_once('@').is_some_and(|(u, d)| !u.is_empty() && d.contains('.') && !a.contains(['/', '"', '=']));
                    if let Some(a) = auto.filter(|a| scheme(a) || mail(a)) {
                        let url = if scheme(a) { a.to_string() } else { format!("mailto:{a}") };
                        let n = a.chars().count() + 2;
                        put!(Node::In(Inline::Link { url, title: String::new(), body: vec![Inline::Text(a.to_string())] }));
                        i += n;
                    } else if let Some(n) = html_tag(&rest) {
                        put!(Node::In(Inline::Html(rest[..n].to_string())));
                        i += rest[..n].chars().count();
                    } else {
                        t.push('<');
                        i += 1;
                    }
                }
                '!' if c.get(i + 1) == Some(&'[') => {
                    put!(Node::Bracket { image: true, text: i + 2 });
                    i += 2;
                }
                '[' => {
                    if self.extras && c.get(i + 1) == Some(&'^') {
                        let name: String = c[i + 2..].iter().take_while(|x| **x != ']').collect();
                        if self.notes.iter().any(|n| n.0 == name) || self.used.contains(&name) {
                            let n = self.used.iter().position(|u| *u == name).unwrap_or_else(|| {
                                self.used.push(name.clone());
                                self.used.len() - 1
                            });
                            put!(Node::In(Inline::Note(n + 1)));
                            i += name.chars().count() + 3;
                            continue;
                        }
                    }
                    put!(Node::Bracket { image: false, text: i + 1 });
                    i += 1;
                }
                ']' => {
                    let open = v.iter().rposition(|n| matches!(n, Node::Bracket { .. }));
                    let Some(o) = open else {
                        t.push(']');
                        i += 1;
                        continue;
                    };
                    let Node::Bracket { image, text } = v[o] else { unreachable!() };
                    let own: String = c[text..i].iter().collect();
                    let target = self.target(&c, i + 1, &own);
                    let Some((url, title, end)) = target else {
                        v[o] = Node::In(Inline::Text(if image { "![" } else { "[" }.into()));
                        t.push(']');
                        i += 1;
                        continue;
                    };
                    if !t.is_empty() {
                        v.push(Node::In(Inline::Text(std::mem::take(&mut t))));
                    }
                    let body = emphasis(v.split_off(o + 1));
                    v.pop();
                    if image {
                        v.push(Node::In(Inline::Image { url, title, body }));
                    } else {
                        // Links do not nest.
                        for n in &mut v {
                            if matches!(n, Node::Bracket { image: false, .. }) {
                                *n = Node::In(Inline::Text("[".into()));
                            }
                        }
                        v.push(Node::In(Inline::Link { url, title, body }));
                    }
                    i = end;
                }
                '*' | '_' | '~' | '^' | '=' | '+' if self.extras || matches!(ch, '*' | '_') => {
                    let n = c[i..].iter().take_while(|x| **x == ch).count();
                    let side = |x: Option<&char>| x.map_or((true, false), |x| (x.is_whitespace(), x.is_ascii_punctuation() || !x.is_alphanumeric() && !x.is_whitespace()));
                    let (bs, bp) = side(if i == 0 { None } else { c.get(i - 1) });
                    let (as_, ap) = side(c.get(i + n));
                    let left = !as_ && (!ap || bs || bp);
                    let right = !bs && (!bp || as_ || ap);
                    let (open, close) = if ch == '_' { (left && (!right || bp), right && (!left || ap)) } else { (left, right) };
                    put!(Node::Run { sign: ch, left: n, size: n, open, close });
                    i += n;
                }
                'h' | 'f' | 'w' | 'm' if self.extras && word_start => {
                    let rest: String = c[i..].iter().take_while(|x| !x.is_whitespace() && **x != '<').collect();
                    let kind = ["http://", "https://", "ftp://", "mailto:", "www."].into_iter().find(|p| rest.starts_with(p) && rest.len() > p.len());
                    let Some(kind) = kind else {
                        t.push(ch);
                        i += 1;
                        continue;
                    };
                    let mut u = rest.as_str();
                    loop {
                        let cut = u.trim_end_matches(['?', '!', '.', ',', ':', '*', '_', '~', '\'', '"', ';']);
                        let cut = if cut.ends_with(')') && cut.matches(')').count() > cut.matches('(').count() { &cut[..cut.len() - 1] } else { cut };
                        if cut.len() == u.len() {
                            break;
                        }
                        u = cut;
                    }
                    let url = if kind == "www." { format!("http://{u}") } else { u.to_string() };
                    let shown = u.strip_prefix("mailto:").unwrap_or(u).to_string();
                    let n = u.chars().count();
                    put!(Node::In(Inline::Link { url, title: String::new(), body: vec![Inline::Text(shown)] }));
                    i += n;
                }
                _ => {
                    t.push(ch);
                    i += 1;
                }
            }
        }
        if !t.is_empty() {
            v.push(Node::In(Inline::Text(t)));
        }
        emphasis(v)
    }

    /// What follows the text of a link: address, title and the end position.
    fn target(&self, c: &[char], i: usize, own: &str) -> Option<(String, String, usize)> {
        if c.get(i) == Some(&'(') {
            let mut k = i + 1;
            while c.get(k).is_some_and(|x| x.is_whitespace()) {
                k += 1;
            }
            if let Some((url, n)) = destination(c, k) {
                let (t, end) = title(c, n);
                if c.get(end) == Some(&')') {
                    return Some((url, t, end + 1));
                }
            }
        }
        let mut end = i;
        let mut name = own.to_string();
        if c.get(i) == Some(&'[') {
            let n = c[i..].iter().position(|x| *x == ']')?;
            let l: String = c[i + 1..i + n].iter().collect();
            if !blank(&l) {
                name = l;
            }
            end = i + n + 1;
        }
        self.links.get(&label(&name)).map(|(u, t)| (u.clone(), t.clone(), end))
    }
}

// ---- HTML --------------------------------------------------------------------------

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            c => o.push(c),
        }
    }
    o
}

fn url_esc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'&' => o.push_str("&amp;"),
            b'!' | b'#'..=b';' | b'=' | b'?'..=b'Z' | b'_' | b'a'..=b'z' | b'~' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// Anchor of a heading: lower case ASCII letters from the first letter on.
fn anchor(t: &str) -> String {
    let mut o = String::new();
    for c in t.chars() {
        let c = match c {
            'à'..='å' | 'À'..='Å' => 'a',
            'è'..='ë' | 'È'..='Ë' => 'e',
            'ì'..='ï' | 'Ì'..='Ï' => 'i',
            'ò'..='ö' | 'Ò'..='Ö' => 'o',
            'ù'..='ü' | 'Ù'..='Ü' => 'u',
            'ç' | 'Ç' => 'c',
            'ñ' | 'Ñ' => 'n',
            'ý' | 'ÿ' | 'Ý' => 'y',
            c => c.to_ascii_lowercase(),
        };
        if c.is_ascii_lowercase() || c.is_ascii_digit() && !o.is_empty() {
            o.push(c);
        } else if !o.is_empty() {
            let c = if c.is_whitespace() { '-' } else { c };
            if matches!(c, '-' | '_' | '.') && !o.ends_with(['-', '_', '.']) {
                o.push(c);
            }
        }
    }
    let n = o.trim_end_matches(['-', '_', '.']).len();
    o.truncate(n);
    if o.is_empty() { "section".into() } else { o }
}

#[derive(Default)]
struct Html {
    o: String,
    ids: FxHashMap<String, usize>,
}

impl Html {
    fn line(&mut self) {
        if !self.o.is_empty() && !self.o.ends_with('\n') {
            self.o.push('\n');
        }
    }
    fn text(&mut self, v: &[Inline]) {
        for i in v {
            match i {
                Inline::Text(t) => self.o.push_str(&esc(t)),
                Inline::Code(t) => {
                    let t = format!("<code>{}</code>", esc(t));
                    self.o.push_str(&t);
                }
                Inline::Tag(n, b) => {
                    self.o.push_str(&format!("<{n}>"));
                    self.text(b);
                    self.o.push_str(&format!("</{n}>"));
                }
                Inline::Link { url, title, body } => {
                    self.o.push_str(&format!("<a href=\"{}\"{}>", url_esc(url), attr("title", title)));
                    self.text(body);
                    self.o.push_str("</a>");
                }
                Inline::Image { url, title, body } => {
                    let alt = plain(body);
                    self.o.push_str(&format!("<img src=\"{}\" alt=\"{}\"{} />", url_esc(url), esc(&alt), attr("title", title)));
                }
                Inline::Html(t) => self.o.push_str(t),
                Inline::Note(n) => self.o.push_str(&format!("<a id=\"fnref:{n}\" href=\"#fn:{n}\" class=\"footnote-ref\"><sup>{n}</sup></a>")),
                Inline::Soft => self.o.push('\n'),
                Inline::Hard => self.o.push_str("<br />\n"),
            }
        }
    }
    fn blocks(&mut self, v: &[Block], tight: bool) {
        for (i, b) in v.iter().enumerate() {
            match b {
                Block::Para(t) if tight => {
                    if i > 0 {
                        self.line();
                    }
                    self.text(t);
                }
                Block::Para(t) => {
                    if i > 0 {
                        self.line();
                    }
                    self.o.push_str("<p>");
                    self.text(t);
                    self.o.push_str("</p>\n");
                }
                Block::Head(n, t) => {
                    if i > 0 {
                        self.line();
                    }
                    let a = anchor(&plain(t));
                    let k = self.ids.entry(a.clone()).or_insert(0);
                    let id = if *k == 0 { a } else { format!("{a}-{k}") };
                    *k += 1;
                    self.o.push_str(&format!("<h{n} id=\"{id}\">"));
                    self.text(t);
                    self.o.push_str(&format!("</h{n}>\n"));
                }
                Block::Code { lang, text } => {
                    self.line();
                    let class = if lang.is_empty() { String::new() } else { format!(" class=\"language-{}\"", esc(lang)) };
                    self.o.push_str(&format!("<pre><code{class}>{}</code></pre>\n", esc(text)));
                }
                Block::Quote(b) => {
                    self.line();
                    self.o.push_str("<blockquote>\n");
                    self.blocks(b, false);
                    self.line();
                    self.o.push_str("</blockquote>\n");
                }
                Block::List { start, loose, items } => {
                    self.line();
                    let tasks = if items.iter().any(|i| i.task.is_some()) { " class=\"contains-task-list\"" } else { "" };
                    let tag = if start.is_some() { "ol" } else { "ul" };
                    let from = start.filter(|s| *s != 1).map_or(String::new(), |s| format!(" start=\"{s}\""));
                    self.o.push_str(&format!("<{tag}{from}{tasks}>\n"));
                    for x in items {
                        let class = if x.task.is_some() { " class=\"task-list-item\"" } else { "" };
                        self.o.push_str(&format!("<li{class}>"));
                        if let Some(done) = x.task {
                            self.o.push_str(&format!("<input disabled=\"disabled\" type=\"checkbox\"{} />", if done { " checked=\"checked\"" } else { "" }));
                        }
                        self.blocks(&x.body, !loose);
                        self.o.push_str("</li>\n");
                    }
                    self.o.push_str(&format!("</{tag}>\n"));
                }
                Block::Table { align, rows } => {
                    self.line();
                    self.o.push_str("<table>\n");
                    for (r, row) in rows.iter().enumerate() {
                        self.o.push_str(["<thead>\n", "<tbody>\n", ""][r.min(2)]);
                        self.o.push_str("<tr>\n");
                        let tag = if r == 0 { "th" } else { "td" };
                        for (c, a) in row.iter().zip(align) {
                            let style = match a {
                                'c' => " style=\"text-align: center;\"",
                                'r' => " style=\"text-align: right;\"",
                                'l' => " style=\"text-align: left;\"",
                                _ => "",
                            };
                            self.o.push_str(&format!("<{tag}{style}>"));
                            self.text(c);
                            self.o.push_str(&format!("</{tag}>\n"));
                        }
                        self.o.push_str("</tr>\n");
                        if r == 0 {
                            self.o.push_str("</thead>\n");
                        }
                    }
                    if rows.len() > 1 {
                        self.o.push_str("</tbody>\n");
                    }
                    self.o.push_str("</table>\n");
                }
                Block::Html(t) => {
                    self.line();
                    self.o.push_str(t);
                }
                Block::Rule => {
                    self.line();
                    self.o.push_str("<hr />\n");
                }
            }
        }
    }
}

fn attr(n: &str, v: &str) -> String {
    if v.is_empty() { String::new() } else { format!(" {n}=\"{}\"", esc(v)) }
}

pub fn html(d: &Doc) -> String {
    let mut h = Html::default();
    h.blocks(&d.blocks, false);
    if !d.notes.is_empty() {
        h.o.push_str("<div class=\"footnotes\">\n<hr />\n<ol>\n");
        for (i, (_, b)) in d.notes.iter().enumerate() {
            let n = i + 1;
            h.o.push_str(&format!("<li id=\"fn:{n}\">\n"));
            h.blocks(b, false);
            let back = format!("<a href=\"#fnref:{n}\" class=\"footnote-back-ref\">&#8617;</a>");
            match h.o.strip_suffix("</p>\n").map(str::len) {
                Some(at) => h.o.insert_str(at, &back),
                None => h.o.push_str(&back),
            }
            h.o.push_str("</li>\n");
        }
        h.o.push_str("</ol>\n</div>\n");
    }
    h.o
}

// ---- terminal ------------------------------------------------------------------------

/// Colours as they are shown to the user, without the escape character.
#[derive(Clone)]
pub struct Style(pub Vec<(&'static str, Rc<str>)>);

impl Style {
    pub fn dark() -> Self {
        Style(
            [
                ("Header1", "[7m"),
                ("Header2", "[4;93m"),
                ("Header3", "[4;94m"),
                ("Header4", "[4;95m"),
                ("Header5", "[4;96m"),
                ("Header6", "[4;97m"),
                ("Code", "[48;2;155;155;155;38;2;30;30;30m"),
                ("Link", "[4;38;5;117m"),
                ("Image", "[33m"),
                ("EmphasisBold", "[1m"),
                ("EmphasisItalics", "[36m"),
            ]
            .map(|(n, v)| (n, v.into()))
            .to_vec(),
        )
    }
    pub fn light() -> Self {
        let mut s = Self::dark();
        for (i, c) in ["[4;33m", "[4;34m", "[4;35m", "[4;36m", "[4;30m"].into_iter().enumerate() {
            s.0[i + 1].1 = c.into();
        }
        s
    }
    fn wrap(&self, n: usize, t: &str) -> String {
        format!("\x1b{}{t}\x1b[0m", self.0[n].1)
    }
}

fn vt_text(s: &Style, v: &[Inline]) -> String {
    v.iter()
        .map(|i| match i {
            Inline::Text(t) => t.clone(),
            Inline::Code(t) => s.wrap(6, t),
            Inline::Tag("strong", b) => s.wrap(9, &plain(b)),
            Inline::Tag(_, b) => s.wrap(10, &plain(b)),
            // Addresses written as such are shown without decoration.
            Inline::Link { url, body, .. } if matches!(&body[..], [Inline::Text(t)] if t == url || url.ends_with(&format!(":{t}"))) => url.trim_start_matches("mailto:").to_string(),
            Inline::Link { url, body, .. } => {
                let t = plain(body);
                s.wrap(7, &format!("\"{}\"", if t.is_empty() { url } else { &t }))
            }
            Inline::Image { body, .. } => {
                let t = plain(body);
                s.wrap(8, &format!("[{}]", if t.is_empty() { "Image" } else { &t }))
            }
            Inline::Html(_) | Inline::Note(_) => String::new(),
            Inline::Soft => " ".into(),
            Inline::Hard => "\n".into(),
        })
        .collect()
}

fn vt_blocks(s: &Style, v: &[Block], o: &mut String) {
    for b in v {
        match b {
            Block::Para(t) => {
                o.push_str(&vt_text(s, t));
                o.push_str("\n\n");
            }
            Block::Head(n, t) => {
                o.push_str(&s.wrap(n - 1, &plain(t)));
                o.push_str("\n\n");
            }
            Block::Code { text, .. } => {
                vt_code(s, text, "", o);
                o.push('\n');
            }
            Block::Quote(b) => {
                let mut t = String::new();
                vt_blocks(s, b, &mut t);
                for l in t.trim_end_matches('\n').split('\n') {
                    o.push_str("> ");
                    o.push_str(l);
                    o.push('\n');
                }
                o.push_str("\n\n");
            }
            Block::List { .. } => {
                vt_list(s, b, 0, o);
                o.push('\n');
            }
            Block::Rule => o.push_str("---\n\n"),
            Block::Html(_) | Block::Table { .. } => {}
        }
    }
}

fn vt_code(s: &Style, text: &str, pad: &str, o: &mut String) {
    for l in text.lines().filter(|l| !blank(l)) {
        // The second code fills the rest of the line with the colour.
        o.push_str(pad);
        o.push_str(&s.wrap(6, &format!("{l}\x1b[500@")));
        o.push('\n');
    }
}

fn vt_list(s: &Style, b: &Block, depth: usize, o: &mut String) {
    let Block::List { start, items, .. } = b else { return };
    let pad = "  ".repeat(depth);
    for (i, item) in items.iter().enumerate() {
        let sign = start.map_or("-".to_string(), |n| format!("{}.", n + i as u64));
        for c in &item.body {
            match c {
                Block::List { .. } => vt_list(s, c, depth + 1, o),
                Block::Para(t) => o.push_str(&format!("{pad}{sign} {}\n", vt_text(s, t))),
                Block::Code { text, .. } => vt_code(s, text, &format!("{pad}  "), o),
                _ => {
                    let mut t = String::new();
                    vt_blocks(s, std::slice::from_ref(c), &mut t);
                    for l in t.trim_end().lines() {
                        o.push_str(&format!("{pad}  {l}\n"));
                    }
                }
            }
        }
    }
}

pub fn vt(d: &Doc, s: &Style) -> String {
    let mut o = String::new();
    vt_blocks(s, &d.blocks, &mut o);
    o
}
