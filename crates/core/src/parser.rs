//! Recursive-descent parser. PowerShell tokenizes differently in expression
//! and command position, so the parser reads characters directly instead of
//! going through a token stream.

use crate::ast::*;
use crate::num::parse_literal;
use crate::sym::intern;
use crate::value::Value;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

#[derive(Debug, Clone)]
pub struct ParseError {
    pub msg: String,
    pub id: &'static str,
    pub span: Span,
    /// More input could complete the script (REPL continuation).
    pub incomplete: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tok {
    Keyword,
    Command,
    Param,
    Str,
    Var,
    Number,
    Operator,
    Type,
    Member,
    Comment,
    Arg,
}

type P<T> = Result<T, ParseError>;

pub struct Parser {
    src: Rc<Source>,
    text: Rc<str>,
    pos: usize,
    /// Token classes for syntax highlighting.
    pub tokens: Vec<(Span, Tok)>,
    last_comment: Option<(usize, usize)>,
    requires: Vec<Rc<str>>,
    trap_seen: bool,
    /// A class or enum was parsed, so its members need checking.
    types_seen: bool,
    /// At the start of a script, where `using` may stand.
    using_ok: bool,
    /// Inside the parameter list of a class method.
    method_params: bool,
    depth: u32,
    /// Inside `( )` or `[ ]`, newlines do not end an expression operand list.
    no_comma: bool,
    /// Everything wrong with the text, in the order it was found.
    pub errs: Vec<ParseError>,
    /// Where the last token ended, and where the blanks behind it do.
    solid: usize,
    skipped: usize,
    /// The block ended early because something stood beside its named blocks.
    cut: bool,
    /// Error of a subexpression that belongs behind the one of its string.
    held: Option<ParseError>,
    /// Loops around the cursor, and how many were around the `finally` block.
    loops: u32,
    fence: Option<u32>,
}

/// State to return to after looking ahead.
#[derive(Clone, Copy)]
struct Mark {
    pos: usize,
    tokens: usize,
    errs: usize,
    depth: u32,
    no_comma: bool,
    solid: usize,
    skipped: usize,
    comment: Option<(usize, usize)>,
    requires: usize,
}

pub fn parse(text: &str, file: Option<Rc<str>>) -> P<Rc<BlockAst>> {
    let mut p = Parser::new(Source::new(text, file));
    let b = p.parse_script();
    if !p.errs.is_empty() {
        let incomplete = p.errs.iter().any(|e| e.incomplete);
        return Err(ParseError { incomplete, ..p.errs.swap_remove(0) });
    }
    if p.types_seen {
        if let Some(e) = crate::semantic::check(&b, None).into_iter().next() {
            return Err(e);
        }
    }
    Ok(b)
}

/// Parses a script and reports everything wrong with it. The tree contains
/// what could be read.
pub fn parse_all(text: &str, file: Option<Rc<str>>, find: crate::semantic::Lookup) -> (Rc<BlockAst>, Vec<ParseError>) {
    let mut p = Parser::new(Source::new(text, file));
    let b = p.parse_script();
    let mut errs = std::mem::take(&mut p.errs);
    errs.extend(crate::semantic::check(&b, Some(find)));
    (b, errs)
}

/// Classifies tokens for highlighting, with the first syntax error.
pub fn tokenize(text: &str) -> (Vec<(Span, Tok)>, Option<ParseError>) {
    let mut p = Parser::new(Source::new(text, None));
    p.parse_script();
    let mut t = std::mem::take(&mut p.tokens);
    t.sort_by_key(|x| x.0);
    (t, p.errs.into_iter().next())
}

/// Whether a value can be assigned to an expression.
fn assignable(e: &Expr, list: bool) -> bool {
    match &e.kind {
        ExprKind::Var(_) | ExprKind::Const(Value::Null | Value::Bool(_)) => true,
        ExprKind::Member { null_cond, .. } | ExprKind::Index { null_cond, .. } => !null_cond,
        // Properties with parameters: `$table.Item('key') = 1`
        ExprKind::Call { null_cond, .. } => !null_cond,
        ExprKind::Cast(_, e) | ExprKind::Attributed(_, e) => assignable(e, list),
        ExprKind::Comma(v) => list && v.iter().all(|e| assignable(e, true)),
        ExprKind::Paren(s) => list && matches!(&s.kind, StmtKind::Pipe(p) if matches!(p.elems.as_slice(), [PipeElem::Expr(e, _)] if assignable(e, true))),
        _ => false,
    }
}
/// What may stand behind an attribute: a variable, perhaps with a type.
fn attribute_target(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Cast(_, e) | ExprKind::Attributed(_, e) => attribute_target(e),
        ExprKind::Var(_) | ExprKind::Member { .. } | ExprKind::Index { .. } | ExprKind::Const(Value::Null | Value::Bool(_)) => true,
        _ => false,
    }
}
fn pipeline_span(p: &Pipeline) -> Span {
    let of = |e: &PipeElem| match e {
        PipeElem::Command(c) => c.span,
        PipeElem::Expr(e, _) => e.span,
    };
    (of(&p.elems[0]).0, of(p.elems.last().unwrap()).1)
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
fn is_ws(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\u{a0}' || c == '\u{b}' || c == '\u{c}' || c == '\u{feff}'
}
fn is_dash(c: char) -> bool {
    matches!(c, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}')
}
fn is_squote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}')
}
fn is_dquote(c: char) -> bool {
    matches!(c, '"' | '\u{201c}' | '\u{201d}' | '\u{201e}')
}

const KEYWORDS: [&str; 30] = [
    "if", "else", "elseif", "while", "do", "until", "for", "foreach", "switch", "try", "catch", "finally", "trap", "function", "filter", "class", "enum", "return",
    "break", "continue", "throw", "exit", "data", "using", "param", "begin", "process", "end", "clean", "dynamicparam",
];

impl Parser {
    pub fn new(src: Rc<Source>) -> Self {
        let text = src.text.clone();
        Parser {
            src,
            text,
            pos: 0,
            tokens: Vec::new(),
            last_comment: None,
            requires: vec![],
            trap_seen: false,
            types_seen: false,
            using_ok: false,
            method_params: false,
            depth: 0,
            no_comma: false,
            errs: vec![],
            solid: 0,
            skipped: usize::MAX,
            cut: false,
            held: None,
            loops: 0,
            fence: None,
        }
    }

    // ---- character helpers -------------------------------------------------

    #[inline]
    fn peek(&self) -> Option<char> {
        let b = *self.text.as_bytes().get(self.pos)?;
        if b < 128 {
            Some(b as char)
        } else {
            self.text[self.pos..].chars().next()
        }
    }
    fn at(&self, off: usize) -> Option<char> {
        self.text[self.pos..].chars().nth(off)
    }
    fn peek_at(&self, at: usize) -> Option<char> {
        self.text[at..].chars().next()
    }
    fn rest(&self) -> &str {
        &self.text[self.pos..]
    }
    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += c.len_utf8();
            true
        } else {
            false
        }
    }
    fn eof(&self) -> bool {
        self.pos >= self.text.len()
    }
    fn span(&self, st: usize) -> Span {
        (st as u32, self.pos as u32)
    }
    fn tok(&mut self, st: usize, t: Tok) {
        if self.pos > st {
            self.tokens.push(((st as u32, self.pos as u32), t));
        }
    }

    fn err<T>(&self, id: &'static str, msg: impl Into<String>) -> P<T> {
        let en = (self.pos + self.peek().map_or(0, |c| c.len_utf8())).min(self.text.len());
        Err(ParseError { msg: msg.into(), id, span: (self.pos as u32, en as u32), incomplete: self.eof() })
    }

    // ---- error recovery ----------------------------------------------------

    /// End of the last token: blanks and comments behind it do not count.
    fn end(&self) -> usize {
        if self.pos == self.skipped {
            self.solid
        } else {
            self.pos
        }
    }
    /// Records an error; parsing goes on.
    fn note(&mut self, e: ParseError) {
        if !self.errs.iter().rev().take(4).any(|l| l.id == e.id && l.span == e.span) {
            self.errs.push(e);
        }
    }
    /// Whether only blanks and comments are left from `at` on.
    fn blank_from(&mut self, at: usize) -> bool {
        let m = self.mark();
        self.pos = at;
        self.nl();
        let r = self.eof();
        self.reset(m);
        r
    }
    /// Something is missing right behind `at`.
    fn miss(&mut self, at: usize, id: &'static str, msg: impl Into<String>) {
        let incomplete = self.blank_from(at);
        self.note(ParseError { msg: msg.into(), id, span: (at as u32, at as u32), incomplete });
    }
    /// The bracket opened at `span` is never closed.
    fn unclosed(&mut self, span: (usize, usize), id: &'static str, msg: &str) {
        let incomplete = self.blank_from(self.pos);
        self.note(ParseError { msg: msg.into(), id, span: (span.0 as u32, span.1 as u32), incomplete });
    }
    fn wrong(&mut self, span: Span, id: &'static str, msg: impl Into<String>) {
        self.note(ParseError { msg: msg.into(), id, span, incomplete: false });
    }
    /// Place of the next token; the end of the text lies one behind it.
    fn next_token(&self) -> Span {
        if self.eof() {
            let n = self.text.len() as u32 + 1;
            return (n, n);
        }
        self.unexpected::<()>().unwrap_err().span
    }
    fn mark(&self) -> Mark {
        Mark { pos: self.pos, tokens: self.tokens.len(), errs: self.errs.len(), depth: self.depth, no_comma: self.no_comma, solid: self.solid, skipped: self.skipped, comment: self.last_comment, requires: self.requires.len() }
    }
    fn reset(&mut self, m: Mark) {
        self.pos = m.pos;
        self.tokens.truncate(m.tokens);
        self.errs.truncate(m.errs);
        self.depth = m.depth;
        self.no_comma = m.no_comma;
        self.solid = m.solid;
        self.skipped = m.skipped;
        self.last_comment = m.comment;
        self.requires.truncate(m.requires);
    }
    /// Stands for an expression that is missing.
    fn hole(&self, from: usize, to: usize, parts: Vec<Part>) -> Expr {
        Expr { kind: ExprKind::Error(parts), span: (from as u32, to as u32), luck: Default::default() }
    }
    fn broken(&self, st: usize, end: usize, e: ErrorAst) -> Stmt {
        Stmt { kind: StmtKind::Error(Box::new(e)), span: (st as u32, end.max(st) as u32), plan: Default::default() }
    }
    /// Whether an operand can start here.
    fn operand_ahead(&self) -> bool {
        match self.peek() {
            Some('$' | '(' | '{' | '[' | '!' | ',' | '@' | '+') => true,
            Some('.') => self.at(1).is_some_and(|c| c.is_ascii_digit()),
            Some(c) => is_dquote(c) || is_squote(c) || is_dash(c) || c.is_ascii_digit(),
            None => false,
        }
    }
    /// Whether a statement or pipeline can start here.
    fn statement_ahead(&self) -> bool {
        !matches!(self.peek(), None | Some('\n' | '\r' | ';' | ')' | '}' | '|')) && !self.rest().starts_with("&&")
    }
    /// The right side of an operator, which ended at `at`.
    fn operand(&mut self, at: usize, f: fn(&mut Self) -> P<Expr>) -> P<Expr> {
        if self.operand_ahead() {
            return f(self);
        }
        let from = self.text[..at].rfind(|c: char| c.is_whitespace()).map_or(0, |i| i + 1);
        let op = self.text[from..at].to_string();
        self.miss(at, "ExpectedValueExpression", format!("You must provide a value expression following the '{op}' operator."));
        Ok(self.hole(at, at, vec![]))
    }
    fn err_at<T>(&self, st: usize, id: &'static str, msg: impl Into<String>, incomplete: bool) -> P<T> {
        Err(ParseError { msg: msg.into(), id, span: (st as u32, self.pos.max(st) as u32), incomplete })
    }
    fn unexpected<T>(&self) -> P<T> {
        if self.rest().starts_with("<#") {
            let end = self.text.len() as u32;
            return Err(ParseError { msg: "The terminator '#>' is missing from the multiline comment.".into(), id: "MissingTerminatorMultiLineComment", span: (self.pos as u32, end), incomplete: true });
        }
        if self.eof() {
            return self.err("UnexpectedEndOfInput", "Unexpected end of input.");
        }
        let r = self.rest();
        let first = r.chars().next().unwrap();
        let end = if r.starts_with("&&") || r.starts_with("||") {
            2
        } else if first == '$' && r[1..].starts_with(is_ident) {
            1 + r[1..].find(|c| !is_ident(c)).unwrap_or(r.len() - 1)
        } else if is_dquote(first) || is_squote(first) {
            let n = first.len_utf8();
            n + r[n..].char_indices().find(|(_, c)| if is_dquote(first) { is_dquote(*c) } else { is_squote(*c) }).map_or(r.len() - n, |(i, c)| i + c.len_utf8())
        } else if first == ']' || first.is_ascii_digit() {
            r.find(|c: char| c.is_whitespace() || "(){};,|&\"'".contains(c)).unwrap_or(r.len())
        } else {
            let from = r.chars().next().filter(|c| is_dash(*c)).map_or(0, |c| c.len_utf8());
            let n = from + r[from..].find(|c: char| c.is_whitespace() || "(){}[];,|&\"'$@".contains(c)).unwrap_or(r.len() - from);
            n.max(r.chars().next().map_or(1, |c| c.len_utf8()))
        };
        let t = &r[..end];
        Err(ParseError {
            msg: format!("Unexpected token '{t}' in expression or statement."),
            id: "UnexpectedToken",
            span: (self.pos as u32, (self.pos + end) as u32),
            incomplete: false,
        })
    }

    /// Skips blanks, line continuations and comments, but not newlines.
    fn ws(&mut self) {
        let from = self.pos;
        self.skip_blanks();
        if self.pos != from {
            if from != self.skipped {
                self.solid = from;
            }
            self.skipped = self.pos;
        }
    }
    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(c) if is_ws(c) => {
                    self.bump();
                }
                Some('`') => {
                    let r = &self.rest()[1..];
                    if r.starts_with("\r\n") {
                        self.pos += 3;
                    } else if r.starts_with('\n') {
                        self.pos += 2;
                    } else {
                        return;
                    }
                }
                Some('#') => self.line_comment(),
                Some('<') if self.rest().starts_with("<#") => {
                    if !self.block_comment() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }
    fn line_comment(&mut self) {
        let st = self.pos;
        let n = self.rest().find('\n').unwrap_or(self.rest().len());
        self.pos += n;
        if self.text[..self.pos].ends_with('\r') {
            self.pos -= 1;
        }
        let t = &self.text[st..self.pos];
        if t.len() > 9 && t.is_char_boundary(9) && t[..9].eq_ignore_ascii_case("#requires") {
            self.requires.push(t[9..].trim().into());
        }
        // Consecutive line comments form one help block.
        match self.last_comment {
            // The parser may read a comment twice, so `b` can lie behind it.
            Some((a, b)) if b <= st && self.text[b..st].trim().is_empty() && self.text[b..st].matches('\n').count() == 1 && self.text[a..].starts_with('#') => {
                self.last_comment = Some((a, self.pos))
            }
            _ => self.last_comment = Some((st, self.pos)),
        }
        self.tok(st, Tok::Comment);
    }
    fn block_comment(&mut self) -> bool {
        let st = self.pos;
        match self.rest().find("#>") {
            Some(n) => {
                self.pos += n + 2;
                self.last_comment = Some((st, self.pos));
                self.tok(st, Tok::Comment);
                true
            }
            None => {
                // Everything that follows belongs to the comment.
                let e = self.unexpected::<()>().unwrap_err();
                self.note(e);
                self.pos = self.text.len();
                true
            }
        }
    }
    /// Skips blanks and newlines.
    fn nl(&mut self) {
        loop {
            self.ws();
            match self.peek() {
                Some('\n' | '\r') => {
                    if self.pos != self.skipped {
                        self.solid = self.pos;
                    }
                    self.pos += 1;
                    self.skipped = self.pos;
                }
                _ => return,
            }
        }
    }
    /// Skips statement separators.
    fn seps(&mut self) {
        loop {
            self.nl();
            if !self.eat(';') {
                return;
            }
        }
    }

    /// The identifier at the cursor, lowercased, without consuming it.
    fn peek_word(&self) -> String {
        self.rest().chars().take_while(|c| is_ident(*c)).collect::<String>().to_ascii_lowercase()
    }
    fn word_is_keyword(&self, w: &str) -> bool {
        if !KEYWORDS.contains(&w) {
            return false;
        }
        // `for-each`, `data.txt` or `end=1` are not keywords.
        !matches!(self.rest()[w.len()..].chars().next(), Some('-' | '.' | '\\' | '/' | ':' | '=' | '*' | '+'))
    }
    /// Consumes a keyword if it is next (after optional newlines).
    fn eat_keyword(&mut self, k: &str) -> bool {
        let save = self.pos;
        self.nl();
        if self.peek_word() == k && self.word_is_keyword(k) {
            let st = self.pos;
            self.pos += k.len();
            self.tok(st, Tok::Keyword);
            true
        } else {
            self.pos = save;
            false
        }
    }
    fn expect(&mut self, c: char, id: &'static str, msg: &str) -> P<()> {
        self.nl();
        if self.eat(c) {
            Ok(())
        } else if self.eof() {
            self.err(id, msg)
        } else {
            Err(ParseError { incomplete: false, ..self.err::<()>(id, msg).unwrap_err() })
        }
    }

    // ---- blocks and statements ---------------------------------------------

    /// Parses the whole text. What is wrong with it is in `errs`.
    pub fn parse_script(&mut self) -> Rc<BlockAst> {
        if self.rest().starts_with("#!") {
            self.line_comment();
        }
        let mut b = match self.block_body(0, None) {
            Ok(b) => b,
            Err(e) => {
                self.note(e);
                self.empty_block(0)
            }
        };
        if self.cut {
            self.pos = self.text.len();
            b.span.1 = self.pos as u32;
        }
        while !self.eof() {
            let e = self.unexpected::<()>().unwrap_err();
            self.note(e);
            self.skip_token();
            match self.statements() {
                Ok(more) => b.end.get_or_insert_with(Vec::new).extend(more),
                Err(e) => self.note(e),
            }
            b.span.1 = self.pos as u32;
        }
        Rc::new(b)
    }
    fn skip_token(&mut self) {
        let n = self.next_token();
        self.pos = (n.1 as usize).clamp(self.pos, self.text.len()).max((self.pos + self.peek().map_or(0, |c| c.len_utf8())).min(self.text.len()));
    }

    fn empty_block(&self, st: usize) -> BlockAst {
        BlockAst {
            owner: Default::default(),
            src: self.src.clone(),
            span: (st as u32, st as u32),
            params: None,
            begin: None,
            process: None,
            end: None,
            clean: None,
            dynamic: None,
            help: None,
            requires: vec![],
            late: OnceCell::new(),
            types: false,
            has_trap: false,
            meta: OnceCell::new(),
            spans: [(0, 0); 5],
        }
    }

    /// Parses a script block body up to `}` or the end of input.
    fn block_body(&mut self, st: usize, params: Option<ParamBlock>) -> P<BlockAst> {
        let outer = (self.trap_seen, self.fence.take(), std::mem::take(&mut self.loops));
        self.trap_seen = false;
        let is_script = st == 0 && params.is_none() && !self.text.starts_with('{');
        let mut b = self.empty_block(st);
        b.params = params;
        let mut usings = Vec::new();
        self.last_comment = None;
        self.seps();
        if let Some((a, e)) = self.last_comment {
            b.help = help_text(&self.text[a..e]);
        }
        while self.peek_word() == "using" && self.word_is_keyword("using") {
            self.using_ok = is_script;
            let s = self.statement();
            self.using_ok = false;
            usings.push(s?);
            self.seps();
        }
        if b.params.is_none() {
            b.params = self.try_param_block()?;
            self.seps();
        }
        let mut named = false;
        loop {
            self.seps();
            let w = self.peek_word();
            if !matches!(w.as_str(), "begin" | "process" | "end" | "clean" | "dynamicparam") || !self.word_is_keyword(&w) {
                break;
            }
            let save = self.pos;
            self.eat_keyword(&w);
            named = true;
            let at = self.pos;
            let body = match self.braced()? {
                Some(b) => b,
                None => {
                    self.miss(at, "MissingNamedStatementBlock", format!("Missing statement block after '{w}'."));
                    vec![]
                }
            };
            let span = (save as u32, self.end() as u32);
            let i = ["begin", "process", "end", "clean"].iter().position(|n| *n == w).unwrap_or(4);
            if b.spans[i] == (0, 0) {
                b.spans[i] = span;
            }
            let slot = match w.as_str() {
                "begin" => &mut b.begin,
                "process" => &mut b.process,
                "end" => &mut b.end,
                "clean" => &mut b.clean,
                _ => &mut b.dynamic,
            };
            if slot.is_some() {
                self.wrong(span, "DuplicateScriptCommandClause", format!("Script command clause '{w}' has already been defined."));
                continue;
            }
            *slot = Some(body);
        }
        if named {
            self.seps();
            if !self.eof() && self.peek() != Some('}') {
                // Nothing else may stand beside named blocks.
                let span = self.next_token();
                let t = self.src.slice(span).to_string();
                self.wrong(span, "MissingNamedBlocks", format!("unexpected token '{t}', expected 'begin', 'process', 'end', 'clean', or 'dynamicparam'."));
                self.cut = true;
            }
            if !usings.is_empty() {
                usings.append(b.begin.get_or_insert_with(Vec::new));
                b.begin = Some(usings);
            }
        } else {
            let mut body = self.statements()?;
            if !usings.is_empty() {
                usings.append(&mut body);
                body = usings;
            }
            b.end = Some(body);
        }
        if b.help.is_none() {
            // Help may also stand at the end of a script or function.
            if let Some((a, e)) = self.last_comment.filter(|(a, e)| is_script || *a >= st && self.text.get(*e..self.pos).is_some_and(|t| t.trim().is_empty())) {
                b.help = help_text(&self.text[a..e]);
            }
        }
        b.has_trap = self.trap_seen;
        (self.trap_seen, self.fence, self.loops) = outer;
        b.types = self.types_seen && [&b.begin, &b.process, &b.end].into_iter().flatten().flatten().any(|s| matches!(s.kind, StmtKind::Class(_) | StmtKind::Enum(_)));
        b.span.1 = self.pos as u32;
        if st == 0 && is_script {
            b.requires = std::mem::take(&mut self.requires);
        }
        Ok(b)
    }

    fn try_param_block(&mut self) -> P<Option<ParamBlock>> {
        let m = self.mark();
        let mut attrs = Vec::new();
        while self.peek() == Some('[') {
            match self.attribute() {
                Ok(Some(a)) => attrs.push(a),
                _ => {
                    self.reset(m);
                    return Ok(None);
                }
            }
            self.nl();
        }
        if self.peek_word() != "param" {
            self.reset(m);
            return Ok(None);
        }
        let kw = self.pos;
        self.pos += 5;
        let end = self.pos;
        self.nl();
        if self.peek() != Some('(') {
            self.reset(m);
            return Ok(None);
        }
        self.tokens.push(((kw as u32, end as u32), Tok::Keyword));
        let (params, _) = self.param_list()?;
        let from = attrs.first().map_or(kw as u32, |a| a.span.0);
        Ok(Some(ParamBlock { attrs, params, span: (from, self.end() as u32) }))
    }

    /// `( $a, $b = 1 )` at the cursor, and whether it was closed.
    fn param_list(&mut self) -> P<(Vec<ParamAst>, bool)> {
        const MISSING: (&str, &str) = ("MissingEndParenthesisInFunctionParameterList", "Missing ')' in function parameter list.");
        self.pos += 1;
        let mut v: Vec<ParamAst> = Vec::new();
        let mut comma = None;
        loop {
            let at = self.end();
            self.nl();
            if comma.is_none() && self.eat(')') {
                return Ok((v, true));
            }
            let noted = self.errs.len();
            let Some(q) = self.param()? else {
                if let Some(c) = comma {
                    self.miss(c, "MissingExpressionAfterToken", "Missing expression after ','.");
                }
                if self.eat(')') {
                    return Ok((v, true));
                }
                let at = v.last().map_or(at, |p| p.span.1 as usize);
                self.miss(at, MISSING.0, MISSING.1);
                return Ok((v, false));
            };
            if q.name.is_empty() && self.errs.len() > noted {
                let at = q.span.1 as usize;
                self.miss(at, MISSING.0, MISSING.1);
                v.push(q);
                let closed = self.eat(')');
                return Ok((v, closed));
            }
            if v.iter().any(|x| x.name.eq_ignore_ascii_case(&q.name)) {
                let st = q.default.as_ref().map_or(q.span.1, |d| d.span.0);
                let at = self.text[..st as usize].rfind('$').unwrap_or(q.span.0 as usize) as u32;
                self.wrong((at, at + 1 + q.name.len() as u32), "DuplicateFormalParameter", format!("Duplicate parameter ${} in parameter list.", q.name));
            }
            v.push(q);
            let at = self.end();
            self.nl();
            if self.eat(',') {
                comma = Some(self.pos);
            } else if self.eat(')') {
                return Ok((v, true));
            } else {
                self.miss(at, MISSING.0, MISSING.1);
                return Ok((v, false));
            }
        }
    }

    /// One parameter; `None` if there is nothing like one here.
    fn param(&mut self) -> P<Option<ParamAst>> {
        let st = self.pos;
        let mut attrs = Vec::new();
        let mut ty = None;
        while self.peek() == Some('[') {
            let m = self.mark();
            match self.attribute()? {
                Some(a) => {
                    for e in a.args.iter().chain(a.named.iter().filter_map(|n| n.1.as_ref())) {
                        if !matches!(e.kind, ExprKind::Block(_)) && crate::semantic::is_dynamic(e) {
                            self.wrong(e.span, "ParameterAttributeArgumentNeedsToBeConstantOrScriptBlock", "Attribute argument must be a constant or a script block.");
                        }
                    }
                    attrs.push(a)
                }
                None => {
                    self.reset(m);
                    let from = self.pos;
                    let t = self.type_literal()?;
                    if self.method_params && ty.is_some() {
                        let span = self.span(from);
                        self.wrong(span, "MultipleTypeConstraintsOnMethodParam", "Multiple type constraints are not allowed on a method parameter.");
                    }
                    ty = Some(t);
                }
            }
            self.nl();
        }
        let v = match self.peek() {
            Some('$') => self.variable()?,
            Some('@') if self.at(1).is_some_and(is_ident) => {
                let at = self.pos;
                let v = self.splat()?;
                self.no_splat(at, &v);
                v
            }
            _ if attrs.is_empty() && ty.is_none() => return Ok(None),
            _ => {
                let at = self.end();
                self.miss(at, "InvalidFunctionParameter", "Parameter declarations are a comma-separated list of variable names with optional initializer expressions.");
                let v = make_var("");
                return Ok(Some(ParamAst { sym: v.sym, name: v.name, ty, attrs, default: None, span: (st as u32, at as u32) }));
            }
        };
        let save = self.pos;
        self.nl();
        let default = if self.eat('=') {
            let at = self.pos;
            self.nl();
            if self.operand_ahead() {
                Some(self.expr_no_comma()?)
            } else {
                self.miss(at, "MissingExpressionAfterToken", "Missing expression after '='.");
                None
            }
        } else {
            self.pos = save;
            None
        };
        Ok(Some(ParamAst { sym: v.sym, name: v.name, ty, attrs, default, span: self.span(st) }))
    }
    fn no_splat(&mut self, at: usize, v: &VarRef) {
        let span = self.span(at);
        let n = &v.name;
        self.wrong(span, "SplattingNotPermitted", format!("The splatting operator '@' cannot be used to reference variables in an expression. '@{n}' can be used only as an argument to a command. To reference variables in an expression use '${n}'."));
    }

    /// Parses `[Name(args)]`; `None` when the bracket is a plain type.
    fn attribute(&mut self) -> P<Option<Attr>> {
        let st = self.pos;
        self.pos += 1;
        self.nl();
        let name: String = self.rest().chars().take_while(|c| is_ident(*c) || *c == '.').collect();
        let nst = self.pos;
        self.pos += name.len();
        self.tok(nst, Tok::Type);
        self.nl();
        if name.is_empty() || self.peek() != Some('(') {
            return Ok(None);
        }
        self.pos += 1;
        let (mut args, mut named) = (Vec::new(), Vec::new());
        loop {
            let at = self.end();
            self.nl();
            if self.eat(')') {
                break;
            }
            let more = !args.is_empty() || !named.is_empty();
            if more && self.eat(',') {
                self.nl();
            } else if more || !self.operand_ahead() && !self.peek().is_some_and(is_ident) {
                self.miss(at, "MissingEndParenthesisInExpression", "Missing closing ')' in expression.");
                return Ok(Some(Attr { name: name.into(), args, named, span: (st as u32, at as u32) }));
            }
            let w: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
            if !w.is_empty() && !w.as_bytes()[0].is_ascii_digit() {
                let save = self.pos;
                self.pos += w.len();
                self.nl();
                if self.eat('=') {
                    let at = self.pos;
                    self.nl();
                    let v = if self.operand_ahead() {
                        self.expr_no_comma()?
                    } else {
                        self.miss(at, "MissingExpressionInNamedArgument", "Missing statement after '=' in named argument.");
                        self.hole(at, at, vec![])
                    };
                    named.push((Rc::from(w), Some(v)));
                    continue;
                }
                if matches!(self.peek(), Some(',' | ')')) {
                    named.push((Rc::from(w), None));
                    continue;
                }
                self.pos = save;
            }
            args.push(self.expr_no_comma()?);
        }
        let at = self.end();
        self.nl();
        if !self.eat(']') {
            self.wrong((at as u32, at as u32), "EndSquareBracketExpectedAtEndOfAttribute", "Missing ] at end of attribute or type literal.");
        }
        Ok(Some(Attr { name: name.into(), args, named, span: self.span(st) }))
    }

    fn expr_no_comma(&mut self) -> P<Expr> {
        let nc = std::mem::replace(&mut self.no_comma, true);
        let r = self.expr();
        self.no_comma = nc;
        r
    }

    fn statements(&mut self) -> P<Body> {
        let mut v = Vec::new();
        loop {
            self.seps();
            if self.eof() || matches!(self.peek(), Some('}' | ')')) {
                return Ok(v);
            }
            let (from, noted) = (self.pos, self.errs.len());
            if self.rest().starts_with("&&") || self.rest().starts_with("||") {
                let e = self.unexpected::<()>().unwrap_err();
                self.note(e);
                self.skip_token();
                continue;
            }
            let s = self.statement()?;
            if self.pos == from {
                // Nothing here starts a statement.
                if self.errs.len() == noted {
                    let e = self.unexpected::<()>().unwrap_err();
                    self.note(e);
                }
                self.skip_token();
                continue;
            }
            // Nothing could be read of it.
            if matches!(&s.kind, StmtKind::Error(e) if e.kind.is_empty() && e.nested.is_empty() && e.conditions.is_empty()) {
                continue;
            }
            v.push(s);
        }
    }

    /// `{ statements }`, or `None` if there is no block here.
    fn braced(&mut self) -> P<Option<Body>> {
        self.nl();
        let st = self.pos;
        if !self.eat('{') {
            return Ok(None);
        }
        let nc = std::mem::replace(&mut self.no_comma, false);
        let b = self.statements()?;
        self.no_comma = nc;
        if !self.eat('}') {
            self.unclosed((st, st + 1), "MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
        }
        Ok(Some(b))
    }
    /// The body of a loop: `break` and `continue` stay inside.
    fn loop_body(&mut self) -> P<Option<Body>> {
        self.loops += 1;
        let r = self.braced();
        self.loops -= 1;
        r
    }

    /// `( pipeline )` after a keyword. When its end or the whole is missing,
    /// the pipeline goes to `parts` and the statement is broken.
    fn paren_stmt(&mut self, kw: &str, parts: &mut Vec<Part>) -> P<Option<Stmt>> {
        let is_if = kw.ends_with("if");
        let at = self.end();
        self.nl();
        if !self.eat('(') {
            if is_if {
                self.miss(at, "MissingOpenParenthesisInIfStatement", format!("Missing '(' after '{kw}' in if statement."));
            } else {
                self.miss(at, "MissingOpenParenthesisAfterKeyword", format!("Missing opening '(' after keyword '{kw}'."));
            }
            return Ok(None);
        }
        let open = self.pos;
        self.nl();
        let nc = std::mem::replace(&mut self.no_comma, false);
        let s = if self.statement_ahead() { Some(self.pipeline_stmt()?) } else { None };
        self.no_comma = nc;
        let none = s.is_none();
        if none && is_if {
            self.miss(open, "IfStatementMissingCondition", format!("Missing condition in if statement after '{kw} ('."));
        } else if none {
            self.miss(open, "MissingExpressionAfterKeyword", format!("Missing expression after '{kw}' in loop."));
        }
        let at = self.end();
        self.nl();
        if self.eat(')') {
            return Ok(Some(s.unwrap_or_else(|| self.broken(open, open, ErrorAst::default()))));
        }
        if !none {
            let msg = format!("Missing closing ')' after expression in '{kw}' statement.");
            if is_if {
                let (span, incomplete) = (self.next_token(), self.eof());
                self.note(ParseError { msg, id: "MissingEndParenthesisAfterStatement", span, incomplete });
            } else {
                self.miss(at, "MissingEndParenthesisAfterStatement", msg);
            }
        }
        parts.extend(s.map(Part::Stmt));
        Ok(None)
    }

    fn statement(&mut self) -> P<Stmt> {
        let (st, depth, nc, fence, loops) = (self.pos, self.depth, self.no_comma, self.fence, self.loops);
        self.depth += 1;
        let r = if depth > 400 { self.too_deep() } else { self.statement_inner() };
        self.depth = depth;
        r.or_else(|e| {
            (self.no_comma, self.fence, self.loops) = (nc, fence, loops);
            if !e.id.is_empty() {
                self.note(e);
            }
            let end = self.end();
            Ok(self.broken(st, end, ErrorAst::default()))
        })
    }
    fn too_deep<T>(&mut self) -> P<T> {
        let e = self.err("ScriptTooComplicated", "The script is nested too deeply.");
        // Reading on would only repeat this.
        self.pos = self.text.len();
        e
    }
    /// Ends a statement whose errors are noted already.
    fn gave_up<T>(&self) -> P<T> {
        Err(ParseError { msg: String::new(), id: "", span: (0, 0), incomplete: false })
    }

    fn statement_inner(&mut self) -> P<Stmt> {
        let st = self.pos;
        let mut label = None;
        if self.peek() == Some(':') && self.at(1).is_some_and(is_ident) {
            self.pos += 1;
            let w: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
            self.pos += w.len();
            label = Some(Rc::from(w));
            self.nl();
        }
        // Attributes in front of a class or enum.
        if self.peek() == Some('[') {
            let m = self.mark();
            let mut attrs = Vec::new();
            while self.peek() == Some('[') {
                match self.attribute() {
                    Ok(Some(a)) => attrs.push(a),
                    _ => break,
                }
                self.nl();
            }
            let w = self.peek_word();
            if !attrs.is_empty() && (w == "class" || w == "enum") {
                return if w == "class" { self.class(st, attrs) } else { self.enum_def(st, attrs.iter().any(|a| a.name.eq_ignore_ascii_case("flags"))) };
            }
            self.reset(m);
        }
        let w = self.peek_word();
        if w.is_empty() || !self.word_is_keyword(&w) {
            return self.pipeline_stmt();
        }
        let kst = self.pos;
        let ntok = self.tokens.len();
        self.pos += w.len();
        let kend = self.pos;
        self.tok(kst, Tok::Keyword);
        let kind = match w.as_str() {
            "if" => {
                let mut clauses: Vec<(Stmt, Body)> = Vec::new();
                let mut els = None;
                let parts = |c: Vec<(Stmt, Body)>| -> Vec<Part> { c.into_iter().flat_map(|(c, b)| { let at = c.span.1; [Part::Stmt(c), Part::Body(b, at)] }).collect() };
                let mut word = "if";
                loop {
                    let mut open = Vec::new();
                    let Some(c) = self.paren_stmt(word, &mut open)? else {
                        let mut v = parts(clauses);
                        v.extend(open);
                        let end = self.end();
                        return Ok(self.broken(st, end, ErrorAst { nested: v, ..Default::default() }));
                    };
                    let at = self.pos;
                    match self.braced()? {
                        Some(b) => clauses.push((c, b)),
                        None => {
                            // The place is the parenthesis in front.
                            let incomplete = self.blank_from(at);
                            self.note(ParseError { msg: format!("Missing statement block after {word} ( condition )."), id: "MissingStatementBlock", span: (at as u32 - 1, at as u32), incomplete });
                            let mut v = parts(clauses);
                            v.push(Part::Stmt(c));
                            return Ok(self.broken(st, at, ErrorAst { nested: v, ..Default::default() }));
                        }
                    }
                    if self.eat_keyword("elseif") {
                        word = "elseif";
                    } else if self.eat_keyword("else") {
                        let at = self.pos;
                        els = self.braced()?;
                        if els.is_none() {
                            self.miss(at, "MissingStatementBlockAfterElse", "Missing statement block after 'else' keyword.");
                            return Ok(self.broken(st, at, ErrorAst { nested: parts(clauses), ..Default::default() }));
                        }
                        break;
                    } else {
                        break;
                    }
                }
                StmtKind::If { clauses, els }
            }
            "while" => {
                let mut open = Vec::new();
                let Some(cond) = self.paren_stmt("while", &mut open)? else {
                    let end = self.end();
                    return Ok(self.broken(st, end, ErrorAst { kind: "While", conditions: open, ..Default::default() }));
                };
                let at = self.pos;
                match self.loop_body()? {
                    Some(body) => StmtKind::While { label, cond: Box::new(cond), body },
                    None => {
                        self.miss(at, "MissingLoopStatement", "Missing statement body in while loop.");
                        return Ok(self.broken(st, at, ErrorAst { kind: "While", conditions: vec![Part::Stmt(cond)], ..Default::default() }));
                    }
                }
            }
            "do" => {
                let Some(body) = self.loop_body()? else {
                    self.miss(kend, "MissingLoopStatement", "Missing statement body in do loop.");
                    return Ok(self.broken(st, kend, ErrorAst { kind: "Do", ..Default::default() }));
                };
                let at = self.end();
                let until = if self.eat_keyword("while") {
                    false
                } else if self.eat_keyword("until") {
                    true
                } else {
                    self.miss(at, "MissingWhileOrUntilInDoWhile", "Missing while or until keyword in do loop.");
                    return Ok(self.broken(st, at, ErrorAst { kind: "Do", nested: vec![Part::Body(body, kend as u32)], ..Default::default() }));
                };
                let mut open = Vec::new();
                match self.paren_stmt(if until { "until" } else { "while" }, &mut open)? {
                    Some(cond) => StmtKind::DoWhile { label, cond: Box::new(cond), body, until },
                    None => {
                        let end = self.end();
                        let mut nested = vec![Part::Body(body, kend as u32)];
                        nested.extend(open);
                        return Ok(self.broken(st, end, ErrorAst { kind: if until { "Until" } else { "While" }, nested, ..Default::default() }));
                    }
                }
            }
            "for" => {
                self.nl();
                if !self.eat('(') {
                    self.miss(kend, "MissingOpenParenthesisAfterKeyword", "Missing opening '(' after keyword 'for'.");
                    return Ok(self.broken(st, kend, ErrorAst { kind: "For", ..Default::default() }));
                }
                let nc = std::mem::replace(&mut self.no_comma, false);
                let part = |p: &mut Self, last: bool| -> P<Option<Box<Stmt>>> {
                    p.nl();
                    let r = if p.statement_ahead() { Some(Box::new(p.pipeline_stmt()?)) } else { None };
                    p.ws();
                    if !last {
                        p.eat(';');
                    }
                    Ok(r)
                };
                let init = part(self, false)?;
                let cond = part(self, false)?;
                let step = part(self, true)?;
                self.no_comma = nc;
                let mut at = self.end();
                self.nl();
                let closed = self.eat(')');
                if closed {
                    at = self.pos;
                    if let Some(body) = self.loop_body()? {
                        return Ok(Stmt { kind: StmtKind::For { label, init, cond, step, body }, span: self.span(st), plan: Default::default() });
                    }
                    self.miss(at, "MissingLoopStatement", "Missing statement body in for loop.");
                } else {
                    self.miss(at, "MissingEndParenthesisAfterStatement", "Missing closing ')' after expression in 'for' statement.");
                }
                let conditions = [init, cond, step].into_iter().flatten().map(|s| Part::Stmt(*s)).collect();
                return Ok(self.broken(st, at, ErrorAst { kind: "For", conditions, ..Default::default() }));
            }
            "foreach" => return self.foreach(st, label),
            "switch" => return self.switch(st, label),
            "try" => {
                let Some(body) = self.braced()? else {
                    self.miss(kend, "MissingTryStatementBlock", "The Try statement is missing its statement block.");
                    return Ok(self.broken(st, kend, ErrorAst { kind: "Try", ..Default::default() }));
                };
                let mut catches = Vec::new();
                let mut finally = None;
                let mut at = self.end();
                let mut bad = None;
                while bad.is_none() && self.eat_keyword("catch") {
                    let mut types = Vec::new();
                    let cst = self.pos - 5;
                    at = self.pos;
                    let mut comma = None;
                    loop {
                        self.nl();
                        if self.peek() == Some('[') {
                            types.push(self.type_literal()?);
                            at = self.pos;
                            self.nl();
                            comma = None;
                            if self.eat(',') {
                                at = self.pos;
                                comma = Some(at);
                                continue;
                            }
                        }
                        break;
                    }
                    if let Some(c) = comma {
                        self.miss(c, "MissingTypeLiteralToken", "Missing type literal.");
                        bad = Some(types);
                        break;
                    }
                    match self.braced()? {
                        Some(body) => catches.push((cst, Catch { types, body })),
                        None => {
                            self.miss(at, "MissingCatchHandlerBlock", "The Catch block is missing its statement block.");
                            bad = Some(types);
                        }
                    }
                }
                if bad.is_none() && self.eat_keyword("finally") {
                    at = self.pos;
                    let fence = self.fence.replace(self.loops);
                    finally = self.braced()?;
                    self.fence = fence;
                    if finally.is_none() {
                        self.miss(at, "MissingFinallyStatementBlock", "The Finally block is missing its statement block.");
                        bad = Some(vec![]);
                    }
                }
                if bad.is_none() && catches.is_empty() && finally.is_none() {
                    self.miss(at, "MissingCatchOrFinally", "The Try statement is missing its Catch or Finally block.");
                    bad = Some(vec![]);
                }
                if let Some(types) = bad {
                    let mut v = vec![Part::Body(body, kend as u32)];
                    v.extend(catches.into_iter().map(|(at, c)| Part::Catch(c, at as u32)));
                    v.extend(types.into_iter().map(Part::Type));
                    return Ok(self.broken(st, at, ErrorAst { kind: "Try", bodies: v, ..Default::default() }));
                }
                StmtKind::Try { body, catches: catches.into_iter().map(|c| c.1).collect(), finally }
            }
            "trap" => {
                self.nl();
                let ty = if self.peek() == Some('[') { Some(self.type_literal()?) } else { None };
                let at = self.end();
                let Some(body) = self.braced()? else {
                    self.miss(at, "MissingTrapStatement", "The 'trap' statement was incomplete. A trap statement requires a body.");
                    return Ok(self.broken(st, at, ErrorAst { kind: "Trap", nested: ty.into_iter().map(Part::Type).collect(), ..Default::default() }));
                };
                self.trap_seen = true;
                StmtKind::Trap { ty, body }
            }
            "function" | "filter" => {
                let help = self.last_comment.filter(|(_, e)| *e <= kst && self.text[*e..kst].trim().is_empty() && self.text[*e..kst].matches('\n').count() <= 2);
                let help = help.and_then(|(a, e)| help_text(&self.text[a..e]));
                return self.function(st, w == "filter", help);
            }
            "class" | "enum" => {
                self.pos = kst;
                self.tokens.truncate(ntok);
                return if w == "class" { self.class(st, vec![]) } else { self.enum_def(st, false) };
            }
            "return" | "throw" | "exit" => {
                self.ws();
                let v = if self.stmt_end() { None } else { Some(Box::new(self.pipeline_stmt()?)) };
                match w.as_str() {
                    "return" => StmtKind::Return(v),
                    "throw" => StmtKind::Throw(v),
                    _ => StmtKind::Exit(v),
                }
            }
            "break" | "continue" => {
                self.ws();
                let l = if self.stmt_end() {
                    None
                } else if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    Some(self.primary()?)
                } else if self.peek().is_some_and(is_ident) {
                    let lst = self.pos;
                    let l: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
                    self.pos += l.len();
                    Some(Expr { kind: ExprKind::Const(Value::str(l)), span: self.span(lst), luck: Default::default() })
                } else {
                    Some(self.expr()?)
                };
                if w == "break" {
                    StmtKind::Break(l)
                } else {
                    StmtKind::Continue(l)
                }
            }
            "data" => return self.data(st),
            "using" => return self.using(st, kst),
            "param" => return self.err_at(kst, "ParamNotAtStart", "The param statement must be the first statement of a script or script block.", false),
            // `else`, `catch`, `begin` and friends in the wrong place are command names.
            _ => {
                self.pos = kst;
                self.tokens.truncate(ntok);
                return self.pipeline_stmt();
            }
        };
        let leaves = match &kind {
            StmtKind::Return(_) => self.fence.is_some(),
            StmtKind::Break(None) | StmtKind::Continue(None) => self.fence.is_some_and(|f| self.loops <= f),
            _ => false,
        };
        let span = if matches!(kind, StmtKind::Throw(_) | StmtKind::Return(_) | StmtKind::Exit(_)) { self.trimmed_span(st) } else { (st as u32, self.end() as u32) };
        if leaves {
            self.wrong(span, "ControlLeavingFinally", "Flow of control cannot leave a Finally block.");
        }
        Ok(Stmt { kind, span, plan: Default::default() })
    }

    fn foreach(&mut self, st: usize, label: Option<Rc<str>>) -> P<Stmt> {
        const FORM: &str = "\nThe correct form is: foreach ($a in $b) {...}";
        let kend = self.pos;
        let mut flags = Vec::new();
        self.nl();
        while self.peek().is_some_and(is_dash) {
            let at = self.pos;
            self.bump();
            let w = self.peek_word();
            self.pos += w.len();
            self.tok(at, Tok::Param);
            let mut value = None;
            if !w.is_empty() && "throttlelimit".starts_with(&w) {
                self.ws();
                if !self.stmt_end() && self.peek() != Some('(') {
                    value = Some(self.single_arg()?.0);
                }
            }
            flags.push((Rc::from(w), (at as u32, self.pos as u32), value));
            self.nl();
        }
        let at = if flags.is_empty() { kend } else { self.end() };
        if !self.eat('(') {
            self.miss(at, "MissingOpenParenthesisAfterKeyword", "Missing opening '(' after keyword 'foreach'.");
            return Ok(self.broken(st, at, ErrorAst { kind: "Foreach", flags, ..Default::default() }));
        }
        let mut at = self.pos;
        self.nl();
        let vst = self.pos;
        let var = match self.peek() {
            Some('$') if self.at(1) != Some('(') => self.variable()?,
            Some('@') if self.at(1).is_some_and(is_ident) => {
                let v = self.splat()?;
                self.no_splat(vst, &v);
                v
            }
            _ => {
                self.miss(at, "MissingVariableNameAfterForeach", format!("Missing variable name after foreach.{FORM}"));
                return Ok(self.broken(st, at, ErrorAst { kind: "Foreach", flags, ..Default::default() }));
            }
        };
        let vspan = self.span(vst);
        at = self.pos;
        self.nl();
        let mut expr = None;
        if self.peek_word() != "in" {
            self.miss(at, "MissingInInForeach", format!("Missing 'in' after variable in foreach loop.{FORM}"));
        } else {
            let i = self.pos;
            self.pos += 2;
            self.tok(i, Tok::Keyword);
            at = self.pos;
            self.nl();
            if !self.statement_ahead() {
                self.miss(at, "MissingForeachExpression", format!("Missing expression in foreach loop.{FORM}"));
            } else {
                let nc = std::mem::replace(&mut self.no_comma, false);
                let e = self.pipeline_stmt()?;
                self.no_comma = nc;
                at = self.end();
                self.nl();
                if !self.eat(')') {
                    self.miss(at, "MissingEndParenthesisAfterForeach", format!("Missing closing ')' after expression part of foreach loop.{FORM}"));
                } else {
                    at = self.pos;
                    if let Some(body) = self.loop_body()? {
                        return Ok(Stmt { kind: StmtKind::ForEach { label, var, expr: Box::new(e), body }, span: self.span(st), plan: Default::default() });
                    }
                    self.miss(at, "MissingForeachStatement", format!("Missing statement body in foreach loop.{FORM}"));
                }
                expr = Some(e);
            }
        }
        let mut conditions = vec![Part::Expr(Expr { kind: ExprKind::Var(var), span: vspan, luck: Default::default() })];
        conditions.extend(expr.map(Part::Stmt));
        Ok(self.broken(st, at, ErrorAst { kind: "Foreach", flags, conditions, ..Default::default() }))
    }

    fn data(&mut self, st: usize) -> P<Stmt> {
        const VALUE: (&str, &str) = ("MissingValueForSupportedCommandInDataSectionStatement", "The SupportedCommand parameter of the Data section is missing a value. Supply a cmdlet or function name to the parameter.");
        let mut at = self.pos;
        self.ws();
        let mut name = None;
        if self.peek().is_some_and(is_ident) {
            let n: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
            self.pos += n.len();
            at = self.pos;
            name = Some(Rc::from(n));
        }
        self.nl();
        let mut allowed = Vec::new();
        if self.peek().is_some_and(is_dash) {
            let p = self.pos;
            self.bump();
            let w = self.peek_word();
            self.pos += w.len();
            self.tok(p, Tok::Param);
            at = self.pos;
            if w.is_empty() || !"supportedcommand".starts_with(&w) {
                let span = self.span(p);
                self.wrong(span, "InvalidParameterForDataSectionStatement", format!("The \"{w}\" parameter of the Data section is not valid. The valid Data section parameter is SupportedCommand."));
                self.ws();
                let nested = if self.peek().is_some_and(is_ident) { vec![Part::Expr(self.single_arg()?.0)] } else { vec![] };
                let end = self.end();
                return Ok(self.broken(st, end, ErrorAst { kind: "Data", nested, ..Default::default() }));
            } else {
                loop {
                    self.nl();
                    if matches!(self.peek(), None | Some('{' | '}' | '(' | ')' | ';' | '&' | '|' | ',')) {
                        self.miss(at, VALUE.0, VALUE.1);
                        let nested = allowed.into_iter().map(Part::Expr).collect();
                        return Ok(self.broken(st, at, ErrorAst { kind: "Data", nested, ..Default::default() }));
                    }
                    allowed.push(self.single_arg()?.0);
                    at = self.pos;
                    self.ws();
                    if !self.eat(',') {
                        break;
                    }
                    at = self.pos;
                }
            }
        }
        match self.braced()? {
            Some(body) => Ok(Stmt { kind: StmtKind::Data { name, allowed, body }, span: self.span(st), plan: Default::default() }),
            None => {
                self.miss(at, "MissingStatementBlockForDataSection", "The Data section is missing its statement block.");
                let nested = allowed.into_iter().map(Part::Expr).collect();
                Ok(self.broken(st, at, ErrorAst { kind: "Data", nested, ..Default::default() }))
            }
        }
    }

    fn using(&mut self, st: usize, kst: usize) -> P<Stmt> {
        self.ws();
        let k = self.peek_word();
        if !matches!(k.as_str(), "namespace" | "module" | "assembly" | "type" | "command") {
            self.pos = kst + 5;
            return self.err_at(kst + 5, "MissingUsingStatementDirective", "Missing using directive", self.eof());
        }
        self.pos += k.len();
        let word = self.pos;
        self.ws();
        if self.stmt_end() || self.eof() || self.peek() == Some(',') {
            return self.err_at(word, "MissingUsingItemName", "Missing using name", self.eof());
        }
        if !self.using_ok {
            self.bareword_expr()?;
            return self.err_at(kst, "UsingMustBeAtStartOfScript", "A 'using' statement must appear before any other statements in a script.", false);
        }
        let vst = self.pos;
        let bad = "InvalidValueForUsingItemName";
        if matches!(self.peek(), Some(')' | '}' | '|' | '&')) {
            self.pos += 1;
            return self.err_at(vst, bad, format!("'{}' is not a valid value for using name.", &self.text[vst..self.pos]), false);
        }
        let value = if self.peek() == Some('@') { self.primary()? } else { self.bareword_expr()? };
        let name = match &value.kind {
            ExprKind::Const(Value::Str(s)) => Some(s.clone()),
            ExprKind::Hash(_) => None,
            _ => return self.err_at(vst, bad, format!("'{}' is not a valid value for using name.", &self.text[vst..self.pos]), false),
        };
        if name.as_ref().is_some_and(|n| parse_literal(n).is_some()) && !self.text[vst..].starts_with(['"', '\'']) {
            return self.err_at(vst, bad, format!("'{}' is not a valid value for using name.", &self.text[vst..self.pos]), false);
        }
        self.ws();
        match (k.as_str(), &name) {
            ("module", Some(n)) if n.contains(['*', '?', '[']) => {
                return self.err_at(kst, "WildCardModuleNameError", format!("The module name '{n}' in the 'using' statement cannot contain wildcard characters."), false);
            }
            ("module", None) => {
                let ExprKind::Hash(kv) = &value.kind else { unreachable!() };
                let keys: Vec<String> = kv.iter().filter_map(|(k, _)| if let ExprKind::Const(v) = &k.kind { Some(v.to_str().to_ascii_lowercase()) } else { None }).collect();
                let known = keys.iter().all(|k| matches!(k.as_str(), "modulename" | "moduleversion" | "requiredversion" | "maximumversion" | "guid"));
                if !known || !keys.iter().any(|k| k == "modulename") || !keys.iter().any(|k| k.ends_with("version")) {
                    return self.err_at(kst, "RequiresModuleInvalid", "The module specification of the 'using' statement is not valid.", false);
                }
            }
            ("namespace", Some(n)) if self.peek() != Some('=') && (n.is_empty() || n.split('.').any(|p| p.is_empty() || !p.chars().all(is_ident))) => {
                return self.err_at(vst, "InvalidNamespaceValue", "The specified namespace in the 'using' statement contains invalid characters.", false);
            }
            _ => {}
        }
        if self.peek() == Some('=') && k == "namespace" || matches!(k.as_str(), "type" | "command") {
            self.pos = self.rest().find(['\n', ';']).map_or(self.text.len(), |i| self.pos + i);
            return self.err_at(kst, "UsingStatementNotSupported", "This syntax of the 'using' statement is not supported.", false);
        }
        if self.peek() == Some(',') {
            self.pos = self.rest().find(['\n', ';']).map_or(self.text.len(), |i| self.pos + i);
            return self.err_at(vst, bad, format!("'{}' is not a valid value for using name.", &self.text[vst..self.pos]), false);
        }
        if self.eat('=') {
            self.ws();
            let v = self.bareword_expr()?;
            let pair = vec![value, v];
            Ok(Stmt { kind: StmtKind::Using { kind: format!("{k}-alias").into(), value: Expr { kind: ExprKind::Comma(pair), span: self.span(st), luck: Default::default() } }, span: self.span(st), plan: Default::default() })
        } else {
            Ok(Stmt { kind: StmtKind::Using { kind: k.into(), value }, span: self.span(st), plan: Default::default() })
        }
    }

    fn stmt_end(&self) -> bool {
        matches!(self.peek(), None | Some('\n' | '\r' | ';' | '}' | ')'))
    }

    fn switch(&mut self, st: usize, label: Option<Rc<str>>) -> P<Stmt> {
        let mut s = SwitchAst { label, regex: false, wildcard: false, case: false, file: None, input: None, clauses: vec![], default: None };
        let mut at = self.pos;
        let mut bad = false;
        let mut file = false;
        let mut flags: Vec<(Rc<str>, Span, Option<Expr>)> = Vec::new();
        loop {
            self.nl();
            if !self.peek().is_some_and(is_dash) || !self.at(self.peek().unwrap().len_utf8()).is_some_and(|c| c.is_alphabetic()) {
                break;
            }
            let fst = self.pos;
            self.bump();
            let w = self.peek_word();
            self.pos += w.len();
            self.tok(fst, Tok::Param);
            at = self.pos;
            let span = self.span(fst);
            let mut value = None;
            match w.as_str() {
                x if "regex".starts_with(x) => s.regex = true,
                x if "wildcard".starts_with(x) => s.wildcard = true,
                x if "exact".starts_with(x) => {}
                x if "casesensitive".starts_with(x) => s.case = true,
                x if "parallel".starts_with(x) => {}
                x if "file".starts_with(x) => {
                    file = true;
                    self.ws();
                    if self.stmt_end() || self.peek() == Some('|') {
                        self.miss(at, "MissingFilenameOption", "Cannot process the 'switch' statement because of a missing file name argument to the -file option.");
                        bad = true;
                    } else {
                        value = Some(self.single_arg()?.0);
                        at = self.pos;
                    }
                }
                _ => {
                    self.wrong(span, "InvalidSwitchFlag", format!("The parameter {w} is not valid for the switch statement."));
                    bad = true;
                }
            }
            flags.push((w.into(), span, value));
        }
        const VALUE: (&str, &str) = ("PipelineValueRequired", "A switch statement must have one of the following:  '-file file_name' or '( expression )'.");
        let open = self.pos;
        if self.eat('(') {
            at = self.pos;
            if file {
                self.wrong((open as u32, at as u32), VALUE.0, VALUE.1);
                bad = true;
            }
            self.nl();
            let nc = std::mem::replace(&mut self.no_comma, false);
            if self.statement_ahead() {
                s.input = Some(self.pipeline_stmt()?);
            } else {
                self.miss(at, VALUE.0, VALUE.1);
                bad = true;
            }
            self.no_comma = nc;
            at = self.end();
            self.nl();
            if self.eat(')') {
                at = self.pos;
            } else {
                if s.input.is_some() {
                    self.miss(at, "MissingEndParenthesisInSwitchStatement", "Missing ')' in switch statement.");
                }
                bad = true;
            }
        } else if !file {
            self.miss(at, VALUE.0, VALUE.1);
            bad = true;
        }
        let input = s.input.is_some();
        self.nl();
        let open = self.pos;
        if self.eat('{') {
            at = self.pos;
            self.loops += 1;
            let nc = std::mem::replace(&mut self.no_comma, false);
            let mut any = false;
            loop {
                self.seps();
                if self.eat('}') {
                    if !any {
                        self.miss(at, "MissingSwitchConditionExpression", "Missing condition in switch statement clause.");
                        bad = true;
                        at = self.pos;
                    } else if !bad {
                        at = self.pos;
                    }
                    break;
                }
                let cst = self.pos;
                if self.eof() || matches!(self.peek(), Some(')' | ',' | '|' | '&')) {
                    if any {
                        self.unclosed((open, open + 1), "MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
                    } else {
                        self.miss(at, "MissingSwitchConditionExpression", "Missing condition in switch statement clause.");
                    }
                    bad = true;
                    break;
                }
                any = true;
                let e = self.single_arg()?.0;
                if self.pos == cst {
                    return self.unexpected();
                }
                at = self.pos;
                let is_default = matches!(&e.kind, ExprKind::Const(Value::Str(x)) if x.eq_ignore_ascii_case("default")) && self.peek_at(cst).is_some_and(is_ident);
                if is_default {
                    self.tokens.push(((cst as u32, at as u32), Tok::Keyword));
                }
                let Some(body) = self.braced()? else {
                    self.miss(at, "MissingSwitchStatementClause", "Missing statement block in switch statement clause.");
                    bad = true;
                    s.clauses.push((e, vec![]));
                    if self.peek() == Some(',') {
                        self.miss(at, "MissingSwitchConditionExpression", "Missing condition in switch statement clause.");
                        break;
                    }
                    if self.eof() {
                        break;
                    }
                    continue;
                };
                at = self.pos;
                if is_default {
                    if s.default.is_some() {
                        self.wrong(e.span, "MultipleSwitchDefaultClauses", "A switch statement can have only one default clause.");
                        bad = true;
                        s.clauses.push((e, body));
                    } else {
                        s.default = Some(body);
                    }
                } else {
                    s.clauses.push((e, body));
                }
            }
            self.no_comma = nc;
            self.loops -= 1;
        } else {
            if !bad || !self.eof() || at > 0 && self.text[..at].ends_with(')') {
                self.miss(at, "MissingCurlyBraceInSwitchStatement", "Missing '{' in switch statement.");
            }
            bad = true;
        }
        if !bad {
            s.file = flags.into_iter().find_map(|f| f.2);
            return Ok(Stmt { kind: StmtKind::Switch(Box::new(s)), span: (st as u32, at as u32), plan: Default::default() });
        }
        let mut bodies = Vec::new();
        for (e, b) in s.clauses {
            let at = e.span.1;
            bodies.push(Part::Expr(e));
            if !b.is_empty() {
                bodies.push(Part::Body(b, at));
            }
        }
        if let Some(b) = s.default {
            bodies.push(Part::Body(b, open as u32));
        }
        let conditions = if input { s.input.into_iter().map(Part::Stmt).collect() } else { vec![] };
        Ok(self.broken(st, at, ErrorAst { kind: "Switch", flags, conditions, bodies, nested: vec![] }))
    }

    fn function(&mut self, start: usize, filter: bool, help: Option<Rc<str>>) -> P<Stmt> {
        let kend = self.pos;
        self.ws();
        let st = self.pos;
        let mut name = String::new();
        while let Some(c) = self.peek() {
            if c == '`' && self.at(1).is_some_and(|c| !c.is_whitespace()) {
                self.bump();
                let c = self.bump().unwrap_or('`');
                name.push(self.escape(c)?);
            } else if c.is_whitespace() || "(){};,|&\"'`$".contains(c) {
                break;
            } else {
                name.push(c);
                self.bump();
            }
        }
        if name.is_empty() {
            self.miss(kend, "MissingNameAfterKeyword", format!("Missing name after {} keyword.", if filter { "filter" } else { "function" }));
            return Ok(self.broken(start, kend, ErrorAst { kind: "Function", ..Default::default() }));
        }
        self.tok(st, Tok::Command);
        let mut scope = Scoped::None;
        if let Some((s, n)) = name.split_once(':') {
            if let Some(sc) = scope_name(s) {
                if !n.is_empty() {
                    scope = sc;
                    name = n.to_string();
                }
            }
        }
        let mut at = self.pos;
        self.nl();
        let (params, closed) = if self.peek() == Some('(') { self.param_list()? } else { (vec![], true) };
        if self.pos > at && self.end() > at {
            at = self.end();
        }
        self.nl();
        if !closed || self.peek() != Some('{') {
            if closed {
                self.miss(at, "MissingFunctionBody", "Missing function body in function declaration.");
            }
            return Ok(self.broken(start, at, ErrorAst { kind: "Function", nested: params.into_iter().map(Part::Param).collect(), ..Default::default() }));
        }
        // `function f() { param(...) }` declares its parameters inside.
        let params = if params.is_empty() { None } else { Some(ParamBlock { attrs: vec![], params, span: (0, 0) }) };
        let body = self.script_block(params)?;
        let help = body.help.clone().or(help);
        let name: Rc<str> = name.into();
        let span = self.span(start);
        let _ = body.owner.set(Box::new(Owner { name: name.clone(), scope: scope.clone(), filter, span }));
        Ok(Stmt { kind: StmtKind::Function(Rc::new(FunctionAst { name, scope, filter, body, help })), span, plan: Default::default() })
    }

    /// `{ ... }` as a script block.
    fn script_block(&mut self, params: Option<ParamBlock>) -> P<Rc<BlockAst>> {
        let st = self.pos;
        if !self.eat('{') {
            return self.err("MissingFunctionBody", "Missing function body in function declaration.");
        }
        let nc = std::mem::replace(&mut self.no_comma, false);
        let mut b = self.block_body(st, params)?;
        self.no_comma = nc;
        if !std::mem::take(&mut self.cut) && !self.eat('}') {
            self.unclosed((st, st + 1), "MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
        }
        b.span = (st as u32, self.end() as u32);
        Ok(Rc::new(b))
    }

    fn ident(&mut self, what: &str) -> P<Rc<str>> {
        self.nl();
        let w: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
        if w.is_empty() {
            return self.err("MissingTypeName", format!("Missing {what}."));
        }
        self.pos += w.len();
        Ok(w.into())
    }

    fn class(&mut self, start: usize, attrs: Vec<Attr>) -> P<Stmt> {
        let kst = self.pos;
        self.pos += 5;
        self.tok(kst, Tok::Keyword);
        let kend = self.pos;
        self.nl();
        let nst = self.pos;
        self.types_seen = true;
        if !self.peek().is_some_and(is_ident) {
            self.miss(kend, "MissingNameAfterKeyword", "Missing name after class keyword.");
            return Ok(self.broken(start, kend, ErrorAst { kind: "Class", ..Default::default() }));
        }
        let name = self.ident("class name")?;
        self.tok(nst, Tok::Type);
        let name_end = self.pos;
        let mut c = ClassAst { name: name.clone(), attrs, bases: vec![], base_args: vec![], props: vec![], methods: vec![], src: self.src.clone() };
        self.nl();
        if self.eat(':') {
            loop {
                let before = self.pos;
                self.nl();
                let st = self.pos;
                if !self.peek().is_some_and(is_ident) {
                    self.miss(before, "TypeNameExpected", "Type name expected.");
                    break;
                }
                let t = self.type_name_text()?;
                c.bases.push(TypeName { name: t.into(), span: self.span(st), cache: RefCell::new(None) });
                self.tok(st, Tok::Type);
                self.nl();
                if !self.eat(',') {
                    break;
                }
            }
            self.nl();
        }
        let at = c.bases.last().map_or(name_end, |b| b.span.1 as usize);
        if !self.eat('{') {
            self.miss(at, "MissingTypeBody", "Missing 'class' body in 'class' declaration.");
            return Ok(self.broken(start, at, ErrorAst { kind: "Class", nested: c.bases.into_iter().map(Part::Type).collect(), ..Default::default() }));
        }
        let open = self.pos;
        loop {
            self.seps();
            if self.eat('}') {
                break;
            }
            if self.eof() || !self.member(&mut c)? {
                self.unclosed((open, open), "MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
                break;
            }
        }
        Ok(Stmt { kind: StmtKind::Class(Rc::new(c)), span: (start as u32, self.end() as u32), plan: Default::default() })
    }

    /// One member of a class; `false` if there is nothing like one here.
    fn member(&mut self, c: &mut ClassAst) -> P<bool> {
        let fst = self.pos;
        let (mut is_static, mut hidden, mut attrs, mut ty) = (false, false, vec![], None);
        let mut at = fst;
        loop {
            self.nl();
            let w = self.peek_word();
            if (w == "static" || w == "hidden") && !self.rest()[w.len()..].trim_start().starts_with('(') {
                let s = self.pos;
                self.pos += w.len();
                if (w == "static" && is_static) || (w == "hidden" && hidden) {
                    let span = self.span(s);
                    self.wrong(span, "DuplicateQualifier", format!("Duplicate '{w}' qualifier"));
                }
                self.tok(s, Tok::Keyword);
                if w == "static" {
                    is_static = true
                } else {
                    hidden = true
                }
            } else if self.peek() == Some('[') {
                let m = self.mark();
                match self.attribute()? {
                    Some(a) => attrs.push(a),
                    None => {
                        self.reset(m);
                        let s = self.pos;
                        let t = self.type_literal()?;
                        if ty.is_some() {
                            let span = self.span(s);
                            self.wrong(span, "TooManyTypes", "Only one type may be specified on class members.");
                        } else {
                            ty = Some(t);
                        }
                    }
                }
            } else {
                break;
            }
            at = self.pos;
        }
        if self.peek() == Some('$') {
            let vst = self.pos;
            let v = self.variable()?;
            if !matches!(v.scope, Scoped::None) || (self.peek() == Some(':') && self.at(1) != Some(':')) {
                self.eat(':');
                let span = self.span(vst);
                self.wrong(span, "InvalidVariableReference", "Variable reference is not valid. '$' was not followed by a valid variable name character. Consider using ${} to delimit the name.");
                return Ok(true);
            }
            let save = self.pos;
            self.nl();
            let mut at = self.end();
            let default = if self.eat('=') {
                self.nl();
                if self.operand_ahead() {
                    let e = self.expr()?;
                    at = self.end();
                    Some(e)
                } else {
                    None
                }
            } else {
                self.pos = save;
                None
            };
            self.ws();
            if !matches!(self.peek(), Some('\n' | '\r' | ';' | '}')) {
                self.miss(at, "MissingPropertyTerminator", "Missing ';' or end-of-line in property definition.");
            }
            c.props.push(PropAst { name: v.name, ty, attrs, default, is_static, hidden, span: (fst as u32, at as u32) });
            return Ok(true);
        }
        let mst = self.pos;
        if !self.peek().is_some_and(is_ident) || self.peek().is_some_and(|c| c.is_ascii_digit()) {
            if mst == fst {
                return Ok(false);
            }
            let at = self.end().min(at);
            self.miss(at, "IncompleteMemberDefinition", "Missing a property name or method definition.");
            return Ok(true);
        }
        let mname = self.ident("member name in class definition")?;
        self.tok(mst, Tok::Member);
        let mut at = self.pos;
        self.nl();
        let mut params = vec![];
        let mut closed = true;
        if self.peek() == Some('(') {
            self.method_params = true;
            let r = self.param_list();
            self.method_params = false;
            (params, closed) = r?;
            at = self.end();
        } else {
            self.miss(at, "MissingMethodParameterList", "Missing '(' in class method parameter list.");
        }
        if !closed {
            return Ok(true);
        }
        self.nl();
        let mut base_args = None;
        let ctor = mname.eq_ignore_ascii_case(&c.name) && !is_static;
        let mut body_ok = ctor || self.peek() != Some(':');
        if self.peek() == Some(':') {
            self.pos += 1;
            let colon = self.pos;
            self.nl();
            if self.peek_word() != "base" {
                self.miss(colon, "MissingBaseCtorCall", "Missing 'base' after ':' in a base class constructor call.");
                // The rest of the line belongs to the call.
                while !matches!(self.peek(), None | Some('\n' | '{' | '}')) {
                    self.bump();
                }
                if self.peek() == Some('{') {
                    self.braced()?;
                }
                return Ok(true);
            }
            self.pos += 4;
            let b = self.pos;
            self.nl();
            if !self.eat('(') {
                self.miss(b, "MissingMethodParameterList", "Missing '(' in class method parameter list.");
                self.braced()?;
                return Ok(true);
            } else {
                let noted = self.errs.len();
                base_args = Some(self.call_args()?);
                body_ok &= self.errs.len() == noted;
            }
            self.nl();
        }
        if !body_ok || self.peek() != Some('{') {
            self.miss(at, "MissingFunctionBody", "Missing function body in function declaration.");
            // A broken call of the base class leaves its block behind.
            if !body_ok && self.peek() == Some('{') {
                self.braced()?;
            }
            return Ok(true);
        }
        let save = self.mark();
        self.pos += 1;
        self.seps();
        let w = self.peek_word();
        let after = self.rest()[w.len()..].trim_start();
        let from = self.pos;
        if w == "param" && after.starts_with('(') {
            self.pos += 5;
            self.nl();
            self.param_list()?;
            let span = self.span(from);
            self.reset(save);
            self.wrong(span, "ParamBlockNotAllowedInMethod", "A param block is not allowed in a class method.");
            let noted = self.errs.len();
            self.braced()?;
            self.errs.truncate(noted);
            return Ok(true);
        } else if matches!(w.as_str(), "begin" | "process" | "end" | "dynamicparam" | "clean") && after.starts_with('{') {
            self.pos += w.len();
            self.braced()?;
            let span = self.span(from);
            self.reset(save);
            self.wrong(span, "NamedBlockNotAllowedInMethod", "A named block is not allowed in a class method.");
        } else {
            self.reset(save);
        }
        let body = self.script_block(Some(ParamBlock { attrs: vec![], params, span: (0, 0) }))?;
        c.methods.push(MethodAst { name: mname, ret: ty, body, is_static, hidden, base_args, attrs, span: self.span(fst), name_at: mst as u32 });
        Ok(true)
    }

    fn enum_def(&mut self, start: usize, flags: bool) -> P<Stmt> {
        let kst = self.pos;
        self.pos += 4;
        self.tok(kst, Tok::Keyword);
        let kend = self.pos;
        self.nl();
        let nst = self.pos;
        self.types_seen = true;
        if !self.peek().is_some_and(is_ident) {
            self.miss(kend, "MissingNameAfterKeyword", "Missing name after enum keyword.");
            return Ok(self.broken(start, kend, ErrorAst { kind: "Enum", ..Default::default() }));
        }
        let name = self.ident("enum name")?;
        self.tok(nst, Tok::Type);
        let mut at = self.pos;
        self.nl();
        let mut underlying = None;
        if self.eat(':') {
            let colon = self.pos;
            self.nl();
            let st = self.pos;
            if self.peek().is_some_and(is_ident) {
                let t = self.type_name_text()?;
                underlying = Some(TypeName { name: t.into(), span: self.span(st), cache: RefCell::new(None) });
                at = self.pos;
            } else {
                self.miss(colon, "TypeNameExpected", "Type name expected.");
            }
            self.nl();
        }
        if !self.eat('{') {
            self.miss(at, "MissingTypeBody", "Missing 'enum' body in 'enum' declaration.");
            return Ok(self.broken(start, at, ErrorAst { kind: "Enum", ..Default::default() }));
        }
        let open = self.pos;
        let (mut members, mut spans) = (Vec::new(), Vec::new());
        loop {
            self.seps();
            if self.eat('}') {
                break;
            }
            let nst = self.pos;
            if !self.peek().is_some_and(|c| is_ident(c) && !c.is_ascii_digit()) {
                self.unclosed((open, open), "MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
                break;
            }
            let n = self.ident("enum member name")?;
            let save = self.pos;
            self.nl();
            let v = if self.eat('=') {
                let eq = self.pos;
                self.nl();
                if self.operand_ahead() {
                    Some(self.expr()?)
                } else {
                    self.wrong((eq as u32, eq as u32), "ExpectedValueExpression", "You must provide a value expression following the '=' operator.");
                    if self.peek().is_some_and(is_ident) {
                        self.skip_token();
                    }
                    None
                }
            } else {
                self.pos = save;
                None
            };
            let at = self.end();
            self.ws();
            if !matches!(self.peek(), Some('\n' | '\r' | ';' | '}')) && !(self.eof() && self.errs.last().is_some_and(|e| e.id == "ExpectedValueExpression")) {
                self.miss(at, "MissingPropertyTerminator", "Missing ';' or end-of-line in property definition.");
            }
            members.push((n, v));
            spans.push((nst as u32, at as u32));
        }
        Ok(Stmt { kind: StmtKind::Enum(Rc::new(EnumAst { name, flags, underlying, members, spans })), span: (start as u32, self.end() as u32), plan: Default::default() })
    }

    // ---- pipelines and commands --------------------------------------------

    fn pipeline_stmt(&mut self) -> P<Stmt> {
        let st = self.pos;
        let first = self.pipeline()?;
        let mut chain: Vec<(ChainOp, Pipeline)> = Vec::new();
        let mut first = Some(first);
        loop {
            self.ws();
            let op = if self.rest().starts_with("&&") {
                ChainOp::And
            } else if self.rest().starts_with("||") {
                ChainOp::Or
            } else {
                break;
            };
            let o = self.pos;
            self.pos += 2;
            self.tok(o, Tok::Operator);
            let at = self.pos;
            self.nl();
            if !self.statement_ahead() {
                const EMPTY: (&str, &str) = ("EmptyPipelineChainElement", "A pipeline chain operator must be followed by a pipeline.");
                if self.eof() {
                    self.miss(at, EMPTY.0, EMPTY.1);
                    self.solid = self.text[..o].trim_end().len();
                    self.skipped = self.pos;
                    break;
                } else if self.peek() == Some('|') && !self.rest().starts_with("||") {
                    chain.extend(first.take().map(|f| (ChainOp::And, f)));
                    chain.push((op, self.pipeline()?));
                    continue;
                } else {
                    let next = self.next_token();
                    self.wrong((o as u32, next.1), EMPTY.0, EMPTY.1);
                }
                chain.extend(first.take().map(|f| (ChainOp::And, f)));
                let nested = chain.into_iter().map(|(_, p)| { let span = pipeline_span(&p); Part::Stmt(Stmt { kind: StmtKind::Pipe(p), span, plan: Default::default() }) }).collect();
                return Ok(self.broken(st, at, ErrorAst { nested, ..Default::default() }));
            }
            if let Some(f) = first.take() {
                chain.push((ChainOp::And, f));
            }
            chain.push((op, self.pipeline()?));
        }
        let kind = match first {
            Some(f) => StmtKind::Pipe(f),
            None => StmtKind::Chain(chain),
        };
        let mut s = Stmt { kind, span: self.trimmed_span(st), plan: Default::default() };
        self.ws();
        if self.peek() == Some('&') && self.at(1) != Some('&') {
            let o = self.pos;
            self.pos += 1;
            self.tok(o, Tok::Operator);
            s = Stmt { span: s.span, kind: StmtKind::Background(Box::new(s)), plan: Default::default() };
        }
        Ok(s)
    }

    fn trimmed_span(&self, st: usize) -> Span {
        (st as u32, self.end().max(st) as u32)
    }

    fn pipeline(&mut self) -> P<Pipeline> {
        const EMPTY: (&str, &str) = ("EmptyPipeElement", "An empty pipe element is not allowed.");
        let mut elems = Vec::new();
        let mut pipe = None;
        loop {
            self.ws();
            if self.peek() == Some('|') && self.at(1) != Some('|') {
                // Nothing in front of this one.
                let o = self.pos;
                self.pos += 1;
                self.tok(o, Tok::Operator);
                match pipe {
                    Some(p) => self.miss(p, EMPTY.0, EMPTY.1),
                    None => {
                        let incomplete = self.blank_from(o + 1);
                        self.note(ParseError { msg: EMPTY.1.into(), id: EMPTY.0, span: (o as u32, o as u32 + 1), incomplete });
                    }
                }
                pipe = Some(self.pos);
                self.nl();
                if !self.eof() {
                    continue;
                }
            }
            if let (Some(p), false) = (pipe, self.statement_ahead()) {
                self.miss(p, EMPTY.0, EMPTY.1);
                self.solid = self.text[..p - 1].trim_end().len();
                self.skipped = self.pos;
                break;
            }
            match self.pipe_elem(elems.is_empty())? {
                Some(e) => elems.push(e),
                None => break,
            }
            self.ws();
            // A pipe may also start the following line.
            let m = self.mark();
            if matches!(self.peek(), Some('\n' | '\r')) {
                self.nl();
                if self.peek() != Some('|') || self.at(1) == Some('|') {
                    self.reset(m);
                    break;
                }
            }
            if self.peek() == Some('|') && self.at(1) != Some('|') {
                let o = self.pos;
                self.pos += 1;
                self.tok(o, Tok::Operator);
                pipe = Some(self.pos);
                self.nl();
            } else {
                break;
            }
        }
        if elems.is_empty() {
            return self.gave_up();
        }
        self.ws();
        if !matches!(self.peek(), None | Some('\n' | '\r' | ';' | ')' | '}' | '&')) && !self.rest().starts_with("||") {
            let e = self.unexpected::<()>().unwrap_err();
            self.note(e);
        }
        Ok(Pipeline { elems })
    }

    /// Whether the text at the cursor starts an expression rather than a command.
    fn starts_expr(&self) -> bool {
        let Some(c) = self.peek() else { return false };
        match c {
            '$' => self.at(1).is_some_and(|c| is_ident(c) || matches!(c, '(' | '{' | '?' | '$' | '^' | ':')),
            '(' | '{' | '[' | '!' | ',' => true,
            '@' => matches!(self.at(1), Some('(' | '{' | '"' | '\'') ) || self.at(1).is_some_and(is_ident),
            c if is_squote(c) || is_dquote(c) => true,
            '+' => self.at(1) != Some('='),
            c if is_dash(c) => match self.at(1) {
                Some(d) if d.is_ascii_digit() || matches!(d, '$' | '(' | '-' | '.' | '[' | ' ' | '"' | '\'') => true,
                _ => {
                    let w: String = self.rest().chars().skip(1).take_while(|c| c.is_ascii_alphabetic()).collect();
                    matches!(w.to_ascii_lowercase().as_str(), "not" | "bnot" | "join" | "split" | "csplit" | "isplit")
                }
            },
            '.' => self.at(1).is_some_and(|d| d.is_ascii_digit()),
            c if c.is_ascii_digit() => match self.scan_number() {
                None => false,
                Some(n) => match self.rest()[n..].chars().next() {
                    None => true,
                    Some(d) => !(is_ident(d) || d == '\\' || d == ':'),
                },
            },
            _ => false,
        }
    }

    fn pipe_elem(&mut self, first: bool) -> P<Option<PipeElem>> {
        self.ws();
        let mut command = !self.starts_expr();
        if self.peek() == Some('[') {
            // Not a type: a command with a strange name.
            let m = self.mark();
            self.pos += 1;
            let at = self.pos;
            self.nl();
            let ok = self.peek().is_some_and(|c| is_ident(c) && !c.is_ascii_digit());
            self.reset(m);
            if !ok {
                self.miss(at, "MissingTypename", "Missing type name after '['.");
                command = true;
            }
        }
        if command {
            return Ok(self.command()?.map(PipeElem::Command));
        }
        let st = self.pos;
        let e = self.expr()?;
        self.ws();
        if first {
            if let Some(op) = self.assign_op() {
                let kind = self.finish_assign(e, op)?;
                return Ok(Some(PipeElem::Expr(kind, vec![])));
            }
        } else {
            let span = (st as u32, e.span.1);
            self.wrong(span, "ExpressionsMustBeFirstInPipeline", "Expressions are only allowed as the first element of a pipeline.");
        }
        let mut redirs = Vec::new();
        while let Some(r) = self.redirection()? {
            redirs.push(r);
            self.ws();
        }
        Ok(Some(PipeElem::Expr(e, redirs)))
    }

    fn assign_op(&mut self) -> Option<AssignOp> {
        let r = self.rest();
        let (n, op) = if r.starts_with("??=") {
            (3, AssignOp::Coalesce)
        } else if r.starts_with("+=") {
            (2, AssignOp::Op(BinOp::Add))
        } else if r.starts_with("-=") {
            (2, AssignOp::Op(BinOp::Sub))
        } else if r.starts_with("*=") {
            (2, AssignOp::Op(BinOp::Mul))
        } else if r.starts_with("/=") {
            (2, AssignOp::Op(BinOp::Div))
        } else if r.starts_with("%=") {
            (2, AssignOp::Op(BinOp::Rem))
        } else if r.starts_with('=') {
            (1, AssignOp::Set)
        } else {
            return None;
        };
        let st = self.pos;
        self.pos += n;
        self.tok(st, Tok::Operator);
        Some(op)
    }

    fn finish_assign(&mut self, target: Expr, op: AssignOp) -> P<Expr> {
        let at = self.pos;
        self.nl();
        let nc = std::mem::replace(&mut self.no_comma, false);
        let value = if self.statement_ahead() {
            self.statement()?
        } else {
            let from = self.text[..at].rfind(|c: char| c.is_whitespace() || is_ident(c)).map_or(0, |i| i + 1);
            let op = self.text[from..at].to_string();
            self.miss(at, "ExpectedValueExpression", format!("You must provide a value expression following the '{}' operator.", if op.ends_with('=') { "=" } else { &op }));
            self.broken(at, at, ErrorAst::default())
        };
        self.no_comma = nc;
        if let Some(e) = self.errs.last_mut().filter(|e| e.id == "ReferenceNeedsToBeLastTypeInTypeConversion" && e.span.1 <= target.span.1 && e.span.0 >= target.span.0) {
            e.id = "ReferenceNeedsToBeByItselfInTypeConstraint";
            e.msg = "Cannot use [ref] with other types in a type constraint.".into();
        }
        if !assignable(&target, op == AssignOp::Set) {
            // The first part that cannot be assigned to.
            let bad = match &target.kind {
                ExprKind::Comma(v) if op == AssignOp::Set => v.iter().find(|e| !assignable(e, true)).map_or(target.span, |e| e.span),
                _ => target.span,
            };
            self.wrong(bad, "InvalidLeftHandSide", "The assignment expression is not valid. The input to an assignment operator must be an object that is able to accept assignments, such as a variable or a property.");
        }
        let span = (target.span.0, value.span.1.max(at as u32));
        Ok(Expr { kind: ExprKind::Assign { target: Box::new(target), op, value: Box::new(value) }, span, luck: Default::default() })
    }

    fn redirection(&mut self) -> P<Option<Redir>> {
        let r = self.rest();
        let b = r.as_bytes();
        let (from, n) = match b {
            [b'>', ..] => (1, 0),
            [b'*', b'>', ..] => (0, 1),
            [d @ b'1'..=b'6', b'>', ..] => (d - b'0', 1),
            [b'<', ..] => {
                let st = self.pos;
                self.pos += 1;
                let span = self.span(st);
                self.wrong(span, "RedirectionNotSupported", "The '<' operator is reserved for future use.");
                self.ws();
                if !self.stmt_end() {
                    self.single_arg()?;
                }
                return Ok(Some(Redir { from: 1, to: RedirTo::Stream(1) }));
            }
            _ => return Ok(None),
        };
        let st = self.pos;
        self.pos += n + 1;
        if self.rest().starts_with("&1") || self.rest().starts_with("&2") {
            let t = self.rest().as_bytes()[1] - b'0';
            self.pos += 2;
            self.tok(st, Tok::Operator);
            if t == 2 || from == 1 {
                let span = self.span(st);
                let op = self.src.slice(span).to_string();
                self.wrong(span, "RedirectionNotSupported", format!("The '{op}' operator is reserved for future use."));
            }
            return Ok(Some(Redir { from, to: RedirTo::Stream(t) }));
        }
        let append = self.eat('>');
        self.tok(st, Tok::Operator);
        let at = self.pos;
        self.ws();
        let target = if self.stmt_end() || matches!(self.peek(), Some('|' | '&')) {
            self.wrong((at as u32, at as u32), "MissingFileSpecification", "Missing file specification after redirection operator.");
            if self.peek() == Some('&') && self.pos == at {
                self.pos += 1;
            }
            self.hole(st, at, vec![])
        } else {
            self.single_arg()?.0
        };
        Ok(Some(Redir { from, to: RedirTo::File { target, append } }))
    }

    /// A command; `None` when only its operator is there, which is noted.
    fn command(&mut self) -> P<Option<Command>> {
        let st = self.pos;
        let mut invoke = Invoke::Name;
        match self.peek() {
            Some('&') => {
                invoke = Invoke::Call;
                self.pos += 1;
                self.tok(st, Tok::Operator);
                self.ws();
            }
            Some('.') if matches!(self.at(1), Some(c) if is_ws(c) || matches!(c, '$' | '(' | '{' | '"' | '\'')) => {
                invoke = Invoke::Dot;
                self.pos += 1;
                self.tok(st, Tok::Operator);
                self.ws();
            }
            None => return self.unexpected(),
            _ => {}
        }
        let tst = self.pos;
        let target = if invoke != Invoke::Name && matches!(self.peek(), Some('$' | '(' | '{' | '"' | '\'' | '@')) {
            self.command_arg()?.0
        } else {
            if matches!(self.peek(), None | Some('\n' | '\r' | '|' | ';' | ')' | '}' | '&')) && invoke != Invoke::Name {
                let op = &self.text[st..st + 1];
                self.wrong((st as u32, st as u32 + 1), "MissingExpression", format!("Missing expression after '{op}' in pipeline element."));
                if matches!(self.peek(), Some(';' | '&')) {
                    let e = self.unexpected::<()>().unwrap_err();
                    self.note(e);
                }
                return Ok(None);
            }
            match self.peek() {
                None | Some('\n' | '\r' | '|' | ';' | ')' | '}' | '<' | '>') => return self.unexpected(),
                _ => {}
            }
            let ntok = self.tokens.len();
            let e = self.bareword_expr()?;
            if self.pos == tst {
                return self.unexpected();
            }
            self.tokens.truncate(ntok);
            self.tok(tst, Tok::Command);
            e
        };
        let lname = match &target.kind {
            ExprKind::Const(Value::Str(s)) => Some(Rc::from(s.to_ascii_lowercase())),
            _ => None,
        };
        let mut c = Command { invoke, target, args: vec![], redirs: vec![], span: (st as u32, st as u32), lname };
        loop {
            self.ws();
            match self.peek() {
                None | Some('\n' | '\r' | '|' | ';' | ')' | '}' | '&') => break,
                Some(',') => {
                    let at = self.pos as u32;
                    self.pos += 1;
                    self.wrong((at, at + 1), "MissingArgument", "Missing argument in parameter list.");
                    continue;
                }
                _ => {}
            }
            if let Some(r) = self.redirection()? {
                c.redirs.push(r);
                continue;
            }
            let ast = self.pos;
            if self.rest().starts_with("--%") && !matches!(self.at(3), Some(c) if is_ident(c)) {
                self.pos += 3;
                let n = self.rest().find(['\n', '\r', '|']).unwrap_or(self.rest().len());
                let t = self.rest()[..n].trim().to_string();
                self.pos += n;
                c.args.push(CmdArg::Verbatim(t.into()));
                continue;
            }
            if self.peek().is_some_and(is_dash) && self.at(1).is_some_and(|c| c.is_alphabetic() || c == '_' || c == '?') {
                self.bump();
                let name: String = self.rest().chars().take_while(|c| !c.is_whitespace() && !"(){};,|&:.[=\"'`$".contains(*c)).collect();
                self.pos += name.len();
                let next = self.peek();
                // `-foo.bar`, `-DX=1` and similar are plain arguments for programs.
                let plain = matches!(next, Some(c) if !c.is_whitespace() && !matches!(c, ':' | '|' | ';' | ')' | '}' | '&' | ',' | '(' | '{'));
                if plain && next != Some('$') || matches!(next, Some('.' | '=' | '"' | '\'' | '`')) {
                    self.pos = ast;
                    let e = self.bareword_expr()?;
                    c.args.push(CmdArg::Value { expr: e, raw: None });
                    continue;
                }
                let mut value = None;
                if self.eat(':') {
                    self.tok(ast, Tok::Param);
                    let at = self.pos;
                    self.ws();
                    if !self.stmt_end() && !matches!(self.peek(), Some('|' | '&' | ',')) {
                        value = Some(self.command_arg()?.0);
                    } else {
                        self.wrong((at as u32, at as u32), "ParameterRequiresArgument", format!("Parameter -{name}: requires an argument."));
                        self.solid = at;
                        self.skipped = self.pos;
                    }
                } else {
                    self.tok(ast, Tok::Param);
                }
                c.args.push(CmdArg::Param { name: name.into(), value, span: self.span(ast) });
                continue;
            }
            if self.peek() == Some('@') {
                if self.at(1).is_some_and(is_ident) {
                    let v = self.splat()?;
                    c.args.push(CmdArg::Splat(v));
                    continue;
                }
                if !matches!(self.at(1), Some('(' | '{')) && !self.at(1).is_some_and(|c| is_dquote(c) || is_squote(c)) {
                    self.pos += 1;
                    let span = self.span(ast);
                    self.wrong(span, "UnrecognizedToken", "Unrecognized token in source text.");
                    continue;
                }
            }
            let (expr, raw) = self.command_arg()?;
            if self.pos == ast {
                return self.unexpected();
            }
            c.args.push(CmdArg::Value { expr, raw });
        }
        c.span = self.trimmed_span(st);
        Ok(Some(c))
    }

    fn splat(&mut self) -> P<VarRef> {
        let st = self.pos;
        self.pos += 1;
        let w: String = self.rest().chars().take_while(|c| is_ident(*c) || *c == ':').collect();
        self.pos += w.len();
        self.tok(st, Tok::Var);
        Ok(make_var(&w))
    }

    /// One command argument, including comma separated lists.
    fn command_arg(&mut self) -> P<(Expr, Option<Rc<str>>)> {
        let st = self.pos;
        let (first, raw) = self.single_arg()?;
        let mut list = vec![first];
        loop {
            let save = self.pos;
            self.ws();
            if self.peek() != Some(',') {
                self.pos = save;
                break;
            }
            self.pos += 1;
            let at = self.pos;
            self.nl();
            if matches!(self.peek(), None | Some('|' | ';' | ')' | '}' | ',' | '&')) {
                self.miss(at, "MissingExpression", "Missing expression after ',' in pipeline element.");
                let parts = list.into_iter().map(Part::Expr).collect();
                return Ok((self.hole(st, at, parts), None));
            }
            list.push(self.single_arg()?.0);
        }
        if list.len() == 1 {
            return Ok((list.pop().unwrap(), raw));
        }
        Ok((Expr { kind: ExprKind::Comma(list), span: self.span(st), luck: Default::default() }, None))
    }

    fn single_arg(&mut self) -> P<(Expr, Option<Rc<str>>)> {
        let st = self.pos;
        let ntok = self.tokens.len();
        let c = match self.peek() {
            Some(c) => c,
            None => return self.err("MissingArgument", "Missing argument in parameter list."),
        };
        let primary = match c {
            '$' => !matches!(self.at(1), Some(c) if c.is_whitespace()) && self.at(1).is_some(),
            '(' | '{' => true,
            '@' => matches!(self.at(1), Some('(' | '{' | '"' | '\'')),
            c => is_squote(c) || is_dquote(c),
        };
        if primary {
            let e = self.primary()?;
            let e = self.postfix(e, true)?;
            // `$dir\file` continues as one expandable word.
            if c == '$' && !self.word_end() {
                self.pos = st;
                self.tokens.truncate(ntok);
                return Ok((self.bareword_expr()?, None));
            }
            return Ok((e, None));
        }
        if c.is_ascii_digit() || is_dash(c) || c == '.' || c == '+' {
            let word: String = self.rest().chars().take_while(|c| !c.is_whitespace() && !"(){};,|&\"'`$".contains(*c)).collect();
            if let Some(v) = parse_literal(&word) {
                self.pos += word.len();
                if self.word_end() {
                    self.tok(st, Tok::Number);
                    return Ok((Expr { kind: ExprKind::Const(v), span: self.span(st), luck: Default::default() }, Some(word.into())));
                }
                self.pos = st;
            }
        }
        Ok((self.bareword_expr()?, None))
    }

    fn word_end(&self) -> bool {
        match self.peek() {
            None => true,
            Some(c) => c.is_whitespace() || "(){};,|&<>".contains(c),
        }
    }

    /// A bare word in command position; may embed quotes and variables.
    fn bareword_expr(&mut self) -> P<Expr> {
        let st = self.pos;
        let mut parts = Vec::new();
        let mut lit = String::new();
        loop {
            let Some(c) = self.peek() else { break };
            if c.is_whitespace() || "(){};,|&".contains(c) {
                break;
            }
            if (c == '>' || c == '<') && self.pos > st {
                break;
            }
            match c {
                '`' => {
                    self.pos += 1;
                    match self.bump() {
                        Some('\r') => {
                            self.eat('\n');
                        }
                        Some('\n') | None => {}
                        Some(e) => lit.push(self.escape(e)?),
                    }
                }
                c if is_dquote(c) => {
                    let e = self.dquoted()?;
                    match e.kind {
                        ExprKind::Const(v) => lit.push_str(&v.to_str()),
                        ExprKind::Expand(p) => {
                            for x in p {
                                match x {
                                    StrPart::Lit(l) => lit.push_str(&l),
                                    x => {
                                        flush(&mut parts, &mut lit);
                                        parts.push(x);
                                    }
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                c if is_squote(c) => {
                    let e = self.squoted()?;
                    if let ExprKind::Const(v) = e.kind {
                        lit.push_str(&v.to_str());
                    }
                }
                '$' => match self.embedded()? {
                    Some(e) => {
                        flush(&mut parts, &mut lit);
                        parts.push(StrPart::Expr(e));
                    }
                    None => {
                        self.pos += 1;
                        lit.push('$');
                    }
                },
                c => {
                    self.bump();
                    lit.push(c);
                }
            }
        }
        self.tok(st, Tok::Arg);
        let kind = if parts.is_empty() {
            ExprKind::Const(Value::string(lit))
        } else {
            flush(&mut parts, &mut lit);
            ExprKind::Expand(parts)
        };
        Ok(Expr { kind, span: self.span(st), luck: Default::default() })
    }

    // ---- strings -----------------------------------------------------------

    fn escape(&mut self, c: char) -> P<char> {
        Ok(match c {
            '0' => '\0',
            'a' => '\x07',
            'b' => '\x08',
            'e' => '\x1b',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            'u' => self.unicode(),
            c => c,
        })
    }

    /// The rest of `` `u{1F600} ``.
    fn unicode(&mut self) -> char {
        const BAD: (&str, &str) = ("InvalidUnicodeEscapeSequence", "The Unicode escape sequence is not valid. A valid sequence is `u{ followed by one to six hex digits and a closing '}'.");
        const NONE: char = '\u{fffd}';
        let tick = self.pos as u32 - 2;
        if !self.eat('{') {
            self.wrong((tick, self.pos as u32), BAD.0, BAD.1);
            return NONE;
        }
        let from = self.pos;
        let mut code = 0u32;
        loop {
            let (at, n) = (self.pos as u32, self.pos - from);
            match self.peek() {
                Some('}') if n == 0 => {
                    self.pos += 1;
                    self.wrong((tick, at + 1), BAD.0, BAD.1);
                    return NONE;
                }
                Some('}') => break,
                Some(c) if c.is_ascii_hexdigit() && n < 6 => {
                    self.pos += 1;
                    code = code * 16 + c.to_digit(16).unwrap();
                }
                Some(c) if c.is_ascii_hexdigit() => {
                    self.wrong((at, at + 1), "TooManyDigitsInUnicodeEscapeSequence", "The Unicode escape sequence contains more than the maximum of six hex digits between braces.");
                    while self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                        self.pos += 1;
                    }
                    self.eat('}');
                    return NONE;
                }
                _ if n == 6 => {
                    self.wrong((at, at + 1), "MissingUnicodeEscapeSequenceTerminator", "The Unicode escape sequence is missing the closing '}'.");
                    return NONE;
                }
                _ => {
                    self.wrong((at, at + 1), BAD.0, BAD.1);
                    return NONE;
                }
            }
        }
        let digits = (from as u32, self.pos as u32);
        self.pos += 1;
        if let hi @ 0xD800..=0xDFFF = code {
            // Two escaped surrogates make one character; a lone one has no
            // UTF-8 form and becomes the replacement character.
            let low = self.rest().strip_prefix("`u{").and_then(|r| r.split_once('}')).and_then(|(h, _)| Some((h.len(), u32::from_str_radix(h, 16).ok()?)));
            return match low {
                Some((len, lo @ 0xDC00..=0xDFFF)) if hi < 0xDC00 => {
                    self.pos += len + 4;
                    char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)).unwrap_or(NONE)
                }
                _ => NONE,
            };
        }
        char::from_u32(code).unwrap_or_else(|| {
            self.wrong(digits, "InvalidUnicodeEscapeSequenceValue", "The Unicode escape sequence value is out of range. The maximum value is 0x10FFFF.");
            NONE
        })
    }

    fn squoted(&mut self) -> P<Expr> {
        let st = self.pos;
        self.bump();
        let mut s = String::new();
        loop {
            match self.bump() {
                None => {
                    self.unclosed((st, self.pos), "TerminatorExpectedAtEndOfString", "The string is missing the terminator: '.");
                    break;
                }
                Some(c) if is_squote(c) => {
                    if self.peek().is_some_and(is_squote) {
                        s.push(self.bump().unwrap());
                    } else {
                        break;
                    }
                }
                Some(c) => s.push(c),
            }
        }
        self.tok(st, Tok::Str);
        Ok(Expr { kind: ExprKind::Const(Value::string(s)), span: self.span(st), luck: Default::default() })
    }

    fn dquoted(&mut self) -> P<Expr> {
        let st = self.pos;
        self.bump();
        let mut parts = Vec::new();
        let mut lit = String::new();
        let mut seg = st;
        loop {
            let Some(c) = self.peek() else {
                self.unclosed((st, self.pos), "TerminatorExpectedAtEndOfString", "The string is missing the terminator: \".");
                if let Some(e) = self.held.take() {
                    self.note(e);
                }
                break;
            };
            if is_dquote(c) {
                self.bump();
                if self.peek().is_some_and(is_dquote) {
                    lit.push(self.bump().unwrap());
                    continue;
                }
                break;
            }
            self.string_char(c, &mut parts, &mut lit, &mut seg)?;
        }
        self.tok(seg, Tok::Str);
        let kind = if parts.is_empty() {
            ExprKind::Const(Value::string(lit))
        } else {
            flush(&mut parts, &mut lit);
            ExprKind::Expand(parts)
        };
        Ok(Expr { kind, span: self.span(st), luck: Default::default() })
    }

    fn string_char(&mut self, c: char, parts: &mut Vec<StrPart>, lit: &mut String, seg: &mut usize) -> P<()> {
        match c {
            '`' => {
                self.bump();
                match self.bump() {
                    Some('\r') => {
                        self.eat('\n');
                    }
                    Some('\n') | None => {}
                    Some(e) => {
                        let e = self.escape(e)?;
                        lit.push(e)
                    }
                }
            }
            '$' => {
                let before = self.pos;
                match self.embedded()? {
                    Some(e) => {
                        let after = self.pos;
                        if before > *seg {
                            self.tokens.push(((*seg as u32, before as u32), Tok::Str));
                        }
                        *seg = after;
                        flush(parts, lit);
                        parts.push(StrPart::Expr(e));
                    }
                    None => {
                        self.bump();
                        lit.push('$');
                    }
                }
            }
            c => {
                self.bump();
                lit.push(c);
            }
        }
        Ok(())
    }

    /// `$name`, `${name}`, `$scope:name` or `$(...)` inside a string.
    fn embedded(&mut self) -> P<Option<Expr>> {
        let st = self.pos;
        match self.at(1) {
            Some('(') => {
                self.pos += 1;
                let b = self.paren_body()?;
                if self.eof() && self.errs.last().is_some_and(|e| e.id == "MissingEndParenthesisInSubexpression") {
                    // Reported after the string itself.
                    self.held = self.errs.pop();
                    let span = self.span(st);
                    self.note(ParseError { msg: "$(subexpression) is missing the closing ')'.".into(), id: "IncompleteDollarSubexpressionReference", span, incomplete: true });
                }
                Ok(Some(Expr { kind: ExprKind::SubExpr(b), span: self.span(st), luck: Default::default() }))
            }
            Some('{') => Ok(Some(self.var_expr()?)),
            Some(c) if is_ident(c) || c == '?' || c == '$' || c == '^' => Ok(Some(self.var_expr()?)),
            Some(':') if self.at(2).is_some_and(is_ident) => Ok(Some(self.var_expr()?)),
            _ => Ok(None),
        }
    }

    fn here_string(&mut self) -> P<Expr> {
        let st = self.pos;
        self.bump();
        let q = self.bump().unwrap();
        while self.peek().is_some_and(is_ws) {
            self.bump();
        }
        self.eat('\r');
        if !self.eat('\n') {
            return self.err("UnexpectedCharactersAfterHereStringHeader", "No characters are allowed after a here-string header but before the end of the line.");
        }
        let body = self.pos;
        // Find the terminator: a line that starts with the closing quote and '@'.
        let text = self.text.clone();
        let mut scan = body;
        let is_end = |p: usize| {
            let mut c = text[p..].chars();
            let a = c.next();
            a.is_some_and(|x| if is_squote(q) { is_squote(x) } else { is_dquote(x) }) && c.next() == Some('@')
        };
        if is_dquote(q) {
            return self.here_expand(st, body, is_end);
        }
        let end = loop {
            if is_end(scan) {
                break scan;
            }
            match text[scan..].find('\n') {
                Some(n) => scan += n + 1,
                None => {
                    self.pos = text.len();
                    return self.no_footer(st, q);
                }
            }
        };
        let content_end = if end == body {
            end
        } else {
            let e = end - 1;
            if text[..e].ends_with('\r') && e > body {
                e - 1
            } else {
                e
            }
        };
        let v = Value::str(&text[body..content_end]);
        self.pos = end + text[end..].chars().next().unwrap().len_utf8() + 1;
        self.tok(st, Tok::Str);
        Ok(Expr { kind: ExprKind::Const(v), span: self.span(st), luck: Default::default() })
    }

    /// A here-string without its last line. Blanks in front of the footer are
    /// a common reason.
    fn no_footer(&mut self, st: usize, q: char) -> P<Expr> {
        let text = self.text.clone();
        let mut at = st;
        for l in text[st..].split_inclusive('\n') {
            let t = l.trim_start_matches(is_ws);
            if at > st && t.len() < l.len() && t.starts_with(q) && t[1..].starts_with('@') {
                let n = l.len() - t.len();
                self.pos = at + n + 2;
                self.wrong((at as u32, (at + n + 1) as u32), "WhitespaceBeforeHereStringFooter", "White space is not allowed before the string terminator.");
                return Ok(Expr { kind: ExprKind::Const(Value::str("")), span: self.span(st), luck: Default::default() });
            }
            at += l.len();
        }
        self.unclosed((st, self.pos), "TerminatorExpectedAtEndOfString", &format!("The string is missing the terminator: {q}@."));
        Ok(Expr { kind: ExprKind::Const(Value::str("")), span: self.span(st), luck: Default::default() })
    }

    /// The text of `@"`: subexpressions may hold here-strings of their own, so
    /// the end is only looked for between them.
    fn here_expand(&mut self, st: usize, body: usize, is_end: impl Fn(usize) -> bool) -> P<Expr> {
        let mut parts = Vec::new();
        let mut lit = String::new();
        let mut seg = st;
        loop {
            let p = self.pos;
            let nl = if self.rest().starts_with("\r\n") { 2 } else { usize::from(self.peek() == Some('\n')) };
            if p == body && is_end(p) || nl > 0 && is_end(p + nl) {
                self.pos = p + if p == body && is_end(p) { 0 } else { nl };
                self.bump();
                self.pos += 1;
                break;
            }
            let Some(c) = self.peek() else {
                return self.no_footer(st, '"');
            };
            self.string_char(c, &mut parts, &mut lit, &mut seg)?;
        }
        self.tok(seg, Tok::Str);
        let kind = if parts.is_empty() {
            ExprKind::Const(Value::string(lit))
        } else {
            flush(&mut parts, &mut lit);
            ExprKind::Expand(parts)
        };
        Ok(Expr { kind, span: self.span(st), luck: Default::default() })
    }

    // ---- expressions -------------------------------------------------------

    /// Length of a number token at the cursor, if any.
    fn scan_number(&self) -> Option<usize> {
        let b = self.rest().as_bytes();
        let mut i = 0;
        let hex = b.len() > 2 && b[0] == b'0' && matches!(b[1], b'x' | b'X' | b'b' | b'B') && b[2].is_ascii_hexdigit();
        if hex {
            i = 2;
            let is_x = matches!(b[1], b'x' | b'X');
            while i < b.len() && (if is_x { b[i].is_ascii_hexdigit() } else { matches!(b[i], b'0' | b'1') }) {
                i += 1;
            }
        } else {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // `1..5` is a range, `1.ToString()` a member access.
            if i < b.len() && b[i] == b'.' && b.get(i + 1) != Some(&b'.') && !b.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic()) {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && matches!(b[i], b'e' | b'E') {
                let mut j = i + 1;
                if matches!(b.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if b.get(j).is_some_and(|c| c.is_ascii_digit()) {
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
        }
        if i == 0 {
            return None;
        }
        // Type suffix and multiplier.
        let mut j = i;
        while j < b.len() && b[j].is_ascii_alphabetic() {
            j += 1;
        }
        let t = &self.rest()[..j];
        if j > i && parse_literal(t).is_some() {
            return Some(j);
        }
        parse_literal(&self.rest()[..i]).map(|_| i)
    }

    pub fn expr(&mut self) -> P<Expr> {
        self.depth += 1;
        if self.depth > 400 {
            return self.too_deep();
        }
        let r = self.ternary();
        self.depth -= 1;
        r
    }

    fn bin(&self, op: BinOp, l: Expr, r: Expr) -> Expr {
        let span = (l.span.0, r.span.1);
        Expr { kind: ExprKind::Binary(op, Box::new(l), Box::new(r)), span, luck: Default::default() }
    }

    fn ternary(&mut self) -> P<Expr> {
        let c = self.coalesce()?;
        let save = self.pos;
        self.ws();
        if self.peek() == Some('?') && !matches!(self.at(1), Some('?')) {
            self.pos += 1;
            let at = self.pos;
            self.nl();
            let a = self.operand(at, Self::ternary)?;
            if matches!(a.kind, ExprKind::Error(_)) && (self.peek() != Some(':') || self.at(1) == Some(':')) {
                let span = (c.span.0 as usize, at);
                return Ok(self.hole(span.0, span.1, vec![Part::Expr(c)]));
            }
            self.nl();
            if !self.eat(':') {
                let next = self.next_token();
                let incomplete = self.blank_from(self.pos) || a.span.1 as usize == self.text.trim_end().len();
                self.note(ParseError { msg: "Missing ':' in the ternary expression.".into(), id: "MissingColonInTernaryExpression", span: next, incomplete });
                let span = (c.span.0 as usize, a.span.1 as usize);
                return Ok(self.hole(span.0, span.1, vec![Part::Expr(c), Part::Expr(a)]));
            }
            let at = self.pos;
            self.nl();
            let b = self.operand(at, Self::ternary)?;
            let span = (c.span.0, b.span.1);
            return Ok(Expr { kind: ExprKind::Ternary(Box::new((c, a, b))), span, luck: Default::default() });
        }
        self.pos = save;
        Ok(c)
    }

    fn coalesce(&mut self) -> P<Expr> {
        let mut l = self.logical()?;
        loop {
            let save = self.pos;
            self.ws();
            if self.rest().starts_with("??") && !self.rest().starts_with("??=") {
                let o = self.pos;
                self.pos += 2;
                self.tok(o, Tok::Operator);
                let at = self.pos;
                self.nl();
                let r = self.operand(at, Self::logical)?;
                let span = (l.span.0, r.span.1);
                l = Expr { kind: ExprKind::Coalesce(Box::new(l), Box::new(r)), span, luck: Default::default() };
            } else {
                self.pos = save;
                return Ok(l);
            }
        }
    }

    /// Reads a dash operator if it is one of the accepted kinds.
    fn dash_op(&mut self, pick: fn(&str) -> Option<BinOp>) -> Option<BinOp> {
        let save = self.pos;
        self.ws();
        if self.peek().is_some_and(is_dash) {
            let st = self.pos;
            self.bump();
            let w: String = self.rest().chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
            if !w.is_empty() && !self.rest()[w.len()..].starts_with(|c: char| c.is_ascii_digit() || c == '_') {
                if let Some(op) = pick(&w) {
                    self.pos += w.len();
                    self.tok(st, Tok::Operator);
                    self.nl();
                    return Some(op);
                }
            }
        }
        self.pos = save;
        None
    }

    fn logical(&mut self) -> P<Expr> {
        let mut l = self.bitwise()?;
        // `-and` and `-or` share one precedence level and `-xor` joins them.
        loop {
            // Reuse BinOp markers: Is = and, IsNot = or.
            let op = self.dash_op(|w| match w {
                "and" => Some(BinOp::Is),
                "or" => Some(BinOp::IsNot),
                "xor" => Some(BinOp::Xor),
                _ => None,
            });
            let Some(op) = op else { return Ok(l) };
            let r = self.operand(self.end(), Self::bitwise)?;
            let span = (l.span.0, r.span.1);
            l = match op {
                BinOp::Is => Expr { kind: ExprKind::And(Box::new(l), Box::new(r)), span, luck: Default::default() },
                BinOp::IsNot => Expr { kind: ExprKind::Or(Box::new(l), Box::new(r)), span, luck: Default::default() },
                op => self.bin(op, l, r),
            };
        }
    }

    fn bitwise(&mut self) -> P<Expr> {
        let mut l = self.comparison()?;
        while let Some(op) = self.dash_op(|w| match w {
            "band" => Some(BinOp::BAnd),
            "bor" => Some(BinOp::BOr),
            "bxor" => Some(BinOp::BXor),
            _ => None,
        }) {
            let r = self.operand(self.end(), Self::comparison)?;
            l = self.bin(op, l, r);
        }
        Ok(l)
    }

    fn comparison(&mut self) -> P<Expr> {
        let mut l = self.additive()?;
        while let Some(op) = self.dash_op(comparison_op) {
            let r = self.operand(self.end(), Self::additive)?;
            l = self.bin(op, l, r);
        }
        Ok(l)
    }

    fn additive(&mut self) -> P<Expr> {
        let mut l = self.multiplicative()?;
        loop {
            let save = self.pos;
            self.ws();
            let op = match self.peek() {
                Some('+') if !matches!(self.at(1), Some('=' | '+')) => BinOp::Add,
                Some(c) if is_dash(c) && !matches!(self.at(1), Some('=' | '-')) && !self.at(1).is_some_and(|c| c.is_ascii_alphabetic()) => BinOp::Sub,
                _ => {
                    self.pos = save;
                    return Ok(l);
                }
            };
            let o = self.pos;
            self.bump();
            self.tok(o, Tok::Operator);
            let at = self.pos;
            self.nl();
            let r = self.operand(at, Self::multiplicative)?;
            l = self.bin(op, l, r);
        }
    }

    fn multiplicative(&mut self) -> P<Expr> {
        let mut l = self.format_op()?;
        loop {
            let save = self.pos;
            self.ws();
            let op = match self.peek() {
                Some('*') if !matches!(self.at(1), Some('=' | '>')) => BinOp::Mul,
                Some('/') if self.at(1) != Some('=') => BinOp::Div,
                Some('%') if self.at(1) != Some('=') => BinOp::Rem,
                _ => {
                    self.pos = save;
                    return Ok(l);
                }
            };
            let o = self.pos;
            self.bump();
            self.tok(o, Tok::Operator);
            let at = self.pos;
            self.nl();
            let r = self.operand(at, Self::format_op)?;
            l = self.bin(op, l, r);
        }
    }

    fn format_op(&mut self) -> P<Expr> {
        let mut l = self.range()?;
        while let Some(op) = self.dash_op(|w| if w == "f" { Some(BinOp::Format) } else { None }) {
            let r = self.operand(self.end(), Self::range)?;
            l = self.bin(op, l, r);
        }
        Ok(l)
    }

    fn range(&mut self) -> P<Expr> {
        let mut l = self.comma()?;
        loop {
            let save = self.pos;
            self.ws();
            if self.rest().starts_with("..") {
                self.pos += 2;
                let at = self.pos;
                self.nl();
                let r = self.operand(at, Self::comma)?;
                l = self.bin(BinOp::Range, l, r);
            } else {
                self.pos = save;
                return Ok(l);
            }
        }
    }

    fn comma(&mut self) -> P<Expr> {
        let first = self.unary()?;
        if self.no_comma {
            return Ok(first);
        }
        let mut v = vec![first];
        loop {
            let save = self.pos;
            self.ws();
            if self.peek() != Some(',') {
                self.pos = save;
                break;
            }
            self.pos += 1;
            let at = self.pos;
            self.nl();
            if !self.operand_ahead() {
                self.miss(at, "MissingExpressionAfterToken", "Missing expression after ','.");
                v.push(self.hole(at - 1, at, vec![]));
                break;
            }
            v.push(self.unary()?);
        }
        if v.len() == 1 {
            return Ok(v.pop().unwrap());
        }
        let span = (v[0].span.0, v.last().unwrap().span.1);
        Ok(Expr { kind: ExprKind::Comma(v), span, luck: Default::default() })
    }

    /// The operand of the unary operator between `st` and the cursor.
    fn after_unary(&mut self, st: usize) -> P<Result<Expr, Expr>> {
        let at = self.pos;
        self.tok(st, Tok::Operator);
        self.nl();
        if self.operand_ahead() {
            return Ok(Ok(self.unary()?));
        }
        let op = self.text[st..at].to_string();
        self.miss(at, "MissingExpressionAfterOperator", format!("Missing expression after unary operator '{op}'."));
        Ok(Err(self.hole(st, at, vec![])))
    }
    fn step(&mut self, st: usize, target: Expr, delta: i32, prefix: bool) -> Expr {
        if !matches!(&target.kind, ExprKind::Error(_)) && !assignable(&target, false) {
            let op = if delta > 0 { "++" } else { "--" };
            self.wrong(target.span, "OperatorRequiresVariableOrProperty", format!("The '{op}' operator works only on variables or on properties."));
        }
        Expr { kind: ExprKind::IncDec { target: Box::new(target), delta, prefix }, span: self.span(st), luck: Default::default() }
    }
    fn unary(&mut self) -> P<Expr> {
        self.ws();
        let st = self.pos;
        let Some(c) = self.peek() else {
            return self.err("ExpectedExpression", "An expression was expected.");
        };
        macro_rules! operand {
            () => {
                match self.after_unary(st)? {
                    Ok(e) => e,
                    Err(hole) => return Ok(hole),
                }
            };
        }
        match c {
            '!' => {
                self.pos += 1;
                let e = operand!();
                Ok(Expr { kind: ExprKind::Not(Box::new(e)), span: self.span(st), luck: Default::default() })
            }
            ',' => {
                self.pos += 1;
                let e = operand!();
                Ok(Expr { kind: ExprKind::Unary(UnOp::Comma, Box::new(e)), span: self.span(st), luck: Default::default() })
            }
            '+' if self.at(1) == Some('+') => {
                self.pos += 2;
                let e = operand!();
                Ok(self.step(st, e, 1, true))
            }
            '+' => {
                self.pos += 1;
                let e = operand!();
                Ok(Expr { kind: ExprKind::Unary(UnOp::Plus, Box::new(e)), span: self.span(st), luck: Default::default() })
            }
            c if is_dash(c) => {
                if self.at(1) == Some('-') {
                    self.bump();
                    self.bump();
                    let e = operand!();
                    return Ok(self.step(st, e, -1, true));
                }
                self.bump();
                // Negative literals fold so that `-2147483648` keeps its type.
                if self.peek().is_some_and(|c| c.is_ascii_digit() || c == '.') {
                    if let Some(n) = self.scan_number() {
                        if let Some(v) = parse_literal(&format!("-{}", &self.rest()[..n])) {
                            self.pos += n;
                            self.tok(st, Tok::Number);
                            let e = Expr { kind: ExprKind::Const(v), span: self.span(st), luck: Default::default() };
                            return self.postfix(e, false);
                        }
                    }
                }
                let w: String = self.rest().chars().take_while(|c| c.is_ascii_alphabetic()).collect();
                let op = match w.to_ascii_lowercase().as_str() {
                    "" => UnOp::Neg,
                    "not" => {
                        self.pos += w.len();
                        let e = operand!();
                        return Ok(Expr { kind: ExprKind::Not(Box::new(e)), span: self.span(st), luck: Default::default() });
                    }
                    "bnot" => UnOp::BNot,
                    "join" => UnOp::Join,
                    "split" | "isplit" => UnOp::Split(false),
                    "csplit" => UnOp::Split(true),
                    _ => {
                        self.pos = st;
                        return self.unexpected();
                    }
                };
                self.pos += w.len();
                let e = operand!();
                Ok(Expr { kind: ExprKind::Unary(op, Box::new(e)), span: self.span(st), luck: Default::default() })
            }
            '[' => {
                let m = self.mark();
                if let Ok(Some(a)) = self.attribute() {
                    let at = self.end();
                    self.nl();
                    if self.operand_ahead() && self.errs.len() == m.errs {
                        let e = self.unary()?;
                        if attribute_target(&e) {
                            return Ok(Expr { kind: ExprKind::Attributed(Box::new(a), Box::new(e)), span: self.span(st), luck: Default::default() });
                        }
                    } else {
                        self.pos = at;
                    }
                    let n = a.name.clone();
                    let incomplete = self.eof();
                    self.note(ParseError { msg: format!("Unexpected attribute '{n}'."), id: "UnexpectedAttribute", span: a.span, incomplete });
                    return Ok(self.hole(st, at, vec![Part::Attr(a)]));
                }
                self.reset(m);
                let t = self.type_literal()?;
                let after = self.pos;
                self.ws();
                let r = self.rest();
                let castable = match self.peek() {
                    Some('$') => self.at(1).is_some_and(|c| is_ident(c) || matches!(c, '(' | '{' | '?' | '$' | '^' | ':')),
                    Some('(' | '@' | '[' | '{' | '!') => true,
                    Some(c) if is_squote(c) || is_dquote(c) || c.is_ascii_digit() => true,
                    Some('.') => self.at(1).is_some_and(|c| c.is_ascii_digit()),
                    Some('+') => self.at(1).is_some_and(|c| c.is_ascii_digit() || matches!(c, '$' | '(')),
                    Some(c) if is_dash(c) => {
                        self.at(1).is_some_and(|c| c.is_ascii_digit() || matches!(c, '$' | '('))
                            || r[c.len_utf8()..].get(..4).is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "join" | "bnot" | "not " | "spli"))
                    }
                    _ => false,
                };
                if castable && !(self.peek() == Some('[') && after == self.pos && self.at(1).is_some_and(|c| c.is_ascii_digit())) {
                    let e = self.unary()?;
                    if let ExprKind::Cast(inner, _) = &e.kind {
                        if inner.name.eq_ignore_ascii_case("ref") {
                            let (id, msg) = if t.name.eq_ignore_ascii_case("ref") {
                                ("ReferenceNeedsToBeByItselfInTypeSequence", "Cannot have two occurrences of [ref] in a type sequence.")
                            } else {
                                ("ReferenceNeedsToBeLastTypeInTypeConversion", "[ref] can only be the final type in type conversion sequence.")
                            };
                            let span = inner.span;
                            self.wrong(span, id, msg);
                        }
                    }
                    return Ok(Expr { kind: ExprKind::Cast(t, Box::new(e)), span: self.span(st), luck: Default::default() });
                }
                self.pos = after;
                let e = Expr { span: t.span, kind: ExprKind::Type(t), luck: Default::default() };
                self.postfix(e, false)
            }
            _ => {
                let e = self.primary()?;
                self.postfix(e, false)
            }
        }
    }

    /// Member access, indexing, calls and `++`/`--`.
    fn postfix(&mut self, mut e: Expr, in_command: bool) -> P<Expr> {
        loop {
            let st = e.span.0 as usize;
            let r = self.rest();
            let mut null_cond = false;
            let mut skip = 0;
            if r.starts_with("?.") && !r[2..].starts_with(|c: char| c.is_ascii_digit()) {
                null_cond = true;
                skip = 1;
            } else if r.starts_with("?[") {
                null_cond = true;
                skip = 1;
            }
            let c = r[skip..].chars().next();
            match c {
                Some('.') | Some(':') => {
                    let is_static = c == Some(':');
                    if is_static && !r.starts_with("::") {
                        return Ok(e);
                    }
                    let n = if is_static { 2 } else { 1 };
                    let after = r[skip + n..].chars().next();
                    let ok = match after {
                        Some('.') => false,
                        Some(c) => !in_command || is_ident(c) || matches!(c, '$' | '(' | '"' | '\'' | '{'),
                        None => !in_command,
                    };
                    if !ok {
                        return Ok(e);
                    }
                    self.pos += skip + n;
                    let op_end = self.pos;
                    if !in_command {
                        self.nl();
                    }
                    let mst = self.pos;
                    let name = match self.peek() {
                        Some('$') if self.at(1) == Some('(') => MemberName::Dynamic(self.primary()?),
                        Some('$') => {
                            let v = self.var_expr()?;
                            // `$obj.$name[0]` indexes the member, not the name.
                            MemberName::Dynamic(v)
                        }
                        Some('(') => MemberName::Dynamic(self.primary()?),
                        Some('{') => {
                            let b = self.script_block(None)?;
                            MemberName::Dynamic(Expr { kind: ExprKind::Block(b), span: self.span(mst), luck: Default::default() })
                        }
                        Some(c) if is_dquote(c) || is_squote(c) => {
                            let s = self.primary()?;
                            match s.kind {
                                ExprKind::Const(v) => MemberName::Const(v.to_str()),
                                _ => MemberName::Dynamic(s),
                            }
                        }
                        Some(c) if is_ident(c) => {
                            let w: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
                            self.pos += w.len();
                            self.tok(mst, Tok::Member);
                            MemberName::Const(w.into())
                        }
                        _ => {
                            self.miss(op_end, "MissingPropertyName", "Missing property name after reference operator.");
                            let name = MemberName::Dynamic(self.hole(st, op_end, vec![]));
                            return Ok(Expr { kind: ExprKind::Member { obj: Box::new(e), name: Box::new(name), is_static, null_cond }, span: (st as u32, op_end as u32), luck: Default::default() });
                        }
                    };
                    // Generic method arguments: `.Method[int](...)`.
                    if self.peek() == Some('[') {
                        let m = self.mark();
                        if self.type_args().is_err() || self.peek() != Some('(') || self.errs.len() > m.errs {
                            self.reset(m);
                        }
                    }
                    let kind = if self.peek() == Some('(') {
                        self.pos += 1;
                        let args = self.call_args()?;
                        ExprKind::Call { obj: Box::new(e), name: Box::new(name), args, is_static, null_cond }
                    } else if self.peek() == Some('{') && !in_command && matches!(&name, MemberName::Const(n) if matches!(n.to_ascii_lowercase().as_str(), "foreach" | "where" | "psforeach" | "pswhere")) {
                        let bst = self.pos;
                        let b = self.script_block(None)?;
                        let a = Expr { kind: ExprKind::Block(b), span: self.span(bst), luck: Default::default() };
                        ExprKind::Call { obj: Box::new(e), name: Box::new(name), args: vec![a], is_static, null_cond }
                    } else {
                        ExprKind::Member { obj: Box::new(e), name: Box::new(name), is_static, null_cond }
                    };
                    e = Expr { kind, span: (st as u32, self.end() as u32), luck: Default::default() };
                }
                Some('[') => {
                    self.pos += skip + 1;
                    let open = self.pos;
                    self.nl();
                    let nc = std::mem::replace(&mut self.no_comma, false);
                    let i = if self.operand_ahead() {
                        self.expr()?
                    } else {
                        self.miss(open, "MissingArrayIndexExpression", "Array index expression is missing or not valid.");
                        self.hole(open - 1, open, vec![])
                    };
                    self.no_comma = nc;
                    let mut at = self.end();
                    self.nl();
                    if self.eat(']') {
                        at = self.pos;
                    } else if !matches!(i.kind, ExprKind::Error(_)) {
                        self.miss(at, "MissingEndSquareBracket", "Missing ']' after array index expression.");
                    }
                    e = Expr { kind: ExprKind::Index { obj: Box::new(e), idx: Box::new(i), null_cond }, span: (st as u32, at as u32), luck: Default::default() };
                }
                Some(' ' | '\t') if !in_command && matches!(e.kind, ExprKind::Var(_) | ExprKind::Member { .. } | ExprKind::Index { .. }) && {
                    let t = r.trim_start_matches([' ', '\t']);
                    (t.starts_with("++") || t.starts_with("--")) && t[2..].trim_start_matches([' ', '\t']).starts_with(['\n', '\r', ';', ')', '}', '#']) || matches!(t.trim_end(), "++" | "--")
                } =>
                {
                    self.ws();
                }
                Some('+') if !in_command && r.starts_with("++") => {
                    self.pos += 2;
                    e = self.step(st, e, 1, false);
                }
                Some('-') if !in_command && r.starts_with("--") => {
                    self.pos += 2;
                    e = self.step(st, e, -1, false);
                }
                // Fluent style: a line that starts with `.Name(`.
                Some('\n' | '\r') if !in_command => {
                    let save = self.pos;
                    let ntok = self.tokens.len();
                    self.nl();
                    let cont = self.peek() == Some('.') && self.at(1).is_some_and(|c| c.is_alphabetic()) && matches!(e.kind, ExprKind::Call { .. } | ExprKind::Member { .. } | ExprKind::Var(_) | ExprKind::Paren(_)) && {
                        let w: String = self.rest()[1..].chars().take_while(|c| is_ident(*c)).collect();
                        self.rest()[1 + w.len()..].starts_with('(')
                    };
                    if !cont {
                        self.pos = save;
                        self.tokens.truncate(ntok);
                        return Ok(e);
                    }
                }
                _ => return Ok(e),
            }
        }
    }

    fn call_args(&mut self) -> P<Vec<Expr>> {
        const MISSING: (&str, &str) = ("MissingEndParenthesisInMethodCall", "Missing ')' in method call.");
        let mut v = Vec::new();
        let at = self.end();
        self.nl();
        if self.eat(')') {
            return Ok(v);
        }
        if !self.operand_ahead() || self.peek() == Some(',') {
            self.miss(at, MISSING.0, MISSING.1);
            return Ok(v);
        }
        loop {
            v.push(self.expr_no_comma()?);
            let at = self.end();
            self.nl();
            if self.eat(')') {
                return Ok(v);
            }
            if !self.eat(',') {
                self.miss(at, MISSING.0, MISSING.1);
                return Ok(v);
            }
            let comma = self.pos;
            self.nl();
            if !self.operand_ahead() || self.peek() == Some(',') {
                self.miss(comma, "MissingExpressionAfterToken", "Missing expression after ','.");
                if !self.eat(')') {
                    self.miss(at, MISSING.0, MISSING.1);
                }
                return Ok(v);
            }
        }
    }

    /// Statements inside `( ... )` after `$` or `@`.
    fn paren_body(&mut self) -> P<Body> {
        self.pos += 1;
        let nc = std::mem::replace(&mut self.no_comma, false);
        let b = self.statements()?;
        self.no_comma = nc;
        if !self.eat(')') {
            let span = self.next_token();
            self.note(ParseError { msg: "Missing closing ')' in subexpression.".into(), id: "MissingEndParenthesisInSubexpression", span, incomplete: true });
        }
        Ok(b)
    }

    fn primary(&mut self) -> P<Expr> {
        self.ws();
        let st = self.pos;
        let Some(c) = self.peek() else {
            return self.err("ExpectedExpression", "An expression was expected.");
        };
        match c {
            '$' if self.at(1) == Some('(') => {
                self.pos += 1;
                let b = self.paren_body()?;
                Ok(Expr { kind: ExprKind::SubExpr(b), span: (st as u32, self.end() as u32), luck: Default::default() })
            }
            '$' => self.var_expr(),
            '(' => {
                self.pos += 1;
                let mut at = self.pos;
                self.nl();
                let nc = std::mem::replace(&mut self.no_comma, false);
                let s = if self.statement_ahead() || self.peek() == Some('|') {
                    let s = self.pipeline_stmt()?;
                    at = self.end();
                    s
                } else {
                    self.miss(at, "ExpectedExpression", "An expression was expected after '('.");
                    self.broken(at, at, ErrorAst::default())
                };
                self.no_comma = nc;
                self.nl();
                if self.eat(')') {
                    at = self.pos;
                } else {
                    self.miss(at, "MissingEndParenthesisInExpression", "Missing closing ')' in expression.");
                }
                Ok(Expr { kind: ExprKind::Paren(Box::new(s)), span: (st as u32, at as u32), luck: Default::default() })
            }
            '@' => match self.at(1) {
                Some('(') => {
                    self.pos += 1;
                    let b = self.paren_body()?;
                    Ok(Expr { kind: ExprKind::ArrayExpr(b), span: (st as u32, self.end() as u32), luck: Default::default() })
                }
                Some('{') => self.hashtable(),
                Some(q) if is_dquote(q) || is_squote(q) => self.here_string(),
                Some(c) if is_ident(c) => {
                    let v = self.splat()?;
                    self.no_splat(st, &v);
                    Ok(Expr { kind: ExprKind::Splat(v), span: self.span(st), luck: Default::default() })
                }
                _ => {
                    self.pos += 1;
                    let span = self.span(st);
                    self.wrong(span, "UnrecognizedToken", "Unrecognized token in source text.");
                    Ok(self.hole(st, st + 1, vec![]))
                }
            },
            '{' => {
                let b = self.script_block(None)?;
                Ok(Expr { span: b.span, kind: ExprKind::Block(b), luck: Default::default() })
            }
            '[' => {
                let t = self.type_literal()?;
                Ok(Expr { span: t.span, kind: ExprKind::Type(t), luck: Default::default() })
            }
            c if is_dquote(c) => self.dquoted(),
            c if is_squote(c) => self.squoted(),
            c if c.is_ascii_digit() || c == '.' => match self.scan_number() {
                Some(n) => {
                    let v = parse_literal(&self.rest()[..n]).unwrap();
                    self.pos += n;
                    if self.peek().is_some_and(is_ident) {
                        self.pos = st;
                        return self.number_too_big();
                    }
                    self.tok(st, Tok::Number);
                    Ok(Expr { kind: ExprKind::Const(v), span: self.span(st), luck: Default::default() })
                }
                None => self.number_too_big(),
            },
            _ => self.unexpected(),
        }
    }
    fn number_too_big(&mut self) -> P<Expr> {
        let st = self.pos;
        let w: String = self.rest().chars().take_while(|c| is_ident(*c)).collect();
        if w.starts_with("0x") || w.starts_with("0X") || w.chars().all(|c| c.is_ascii_digit()) && !w.is_empty() {
            self.pos += w.len();
            let span = self.span(st);
            self.wrong(span, "BadNumericConstant", format!("The numeric constant {w} is not valid."));
            return Ok(self.hole(st, self.pos, vec![]));
        }
        self.unexpected()
    }

    fn hashtable(&mut self) -> P<Expr> {
        const OPEN: (&str, &str) = ("MissingEndCurlyBrace", "Missing closing '}' in statement block or type definition.");
        let st = self.pos;
        self.pos += 2;
        let open = self.pos;
        let nc = std::mem::replace(&mut self.no_comma, false);
        let mut v = Vec::new();
        loop {
            self.seps();
            if self.eat('}') {
                break;
            }
            let kst = self.pos;
            let key = match self.peek() {
                Some(c) if is_ident(c) || c == '-' => {
                    let num = if c.is_ascii_digit() || c == '-' {
                        let w: String = self.rest().chars().take_while(|c| !c.is_whitespace() && *c != '=').collect();
                        parse_literal(&w).map(|v| (v, w.len()))
                    } else {
                        None
                    };
                    match num {
                        Some((v, n)) => {
                            self.pos += n;
                            self.tok(kst, Tok::Number);
                            Expr { kind: ExprKind::Const(v), span: self.span(kst), luck: Default::default() }
                        }
                        None => {
                            let w: String = self.rest().chars().take_while(|c| !c.is_whitespace() && !"=(){};,|&\"'".contains(*c)).collect();
                            self.pos += w.len();
                            self.tok(kst, Tok::Member);
                            Expr { kind: ExprKind::Const(Value::str(&w)), span: self.span(kst), luck: Default::default() }
                        }
                    }
                }
                _ if self.operand_ahead() => self.unary()?,
                _ => {
                    self.unclosed((open, open), OPEN.0, OPEN.1);
                    break;
                }
            };
            if let ExprKind::Const(k) = &key.kind {
                let same = |(o, _): &(Expr, Stmt)| matches!(&o.kind, ExprKind::Const(o) if crate::ops::equals(o, k, false) && o.ty() == k.ty());
                if v.iter().any(same) {
                    let m = format!("Duplicate keys '{}' are not allowed in hash literals.", k.to_str());
                    self.wrong(key.span, "DuplicateKeyInHashLiteral", m);
                }
            }
            let at = self.end().max(key.span.1 as usize);
            self.nl();
            let val = if !self.eat('=') {
                self.wrong((at as u32, at as u32), "MissingEqualsInHashLiteral", "Missing '=' operator after key in hash literal.");
                // Go on with the next entry.
                while !matches!(self.peek(), None | Some('\n' | '\r' | ';' | '}')) {
                    self.bump();
                }
                self.broken(at, at, ErrorAst::default())
            } else {
                let at = self.pos;
                self.nl();
                if self.statement_ahead() {
                    self.statement()?
                } else {
                    self.miss(at, "MissingStatementInHashLiteral", "Missing statement after '=' in hash literal.");
                    self.broken(at, at, ErrorAst::default())
                }
            };
            v.push((key, val));
            self.ws();
            if !matches!(self.peek(), None | Some('\n' | '\r' | ';' | '}')) {
                self.unclosed((open, open), OPEN.0, OPEN.1);
                break;
            }
        }
        self.no_comma = nc;
        Ok(Expr { kind: ExprKind::Hash(v), span: (st as u32, self.end() as u32), luck: Default::default() })
    }

    fn var_expr(&mut self) -> P<Expr> {
        let st = self.pos;
        let v = self.variable()?;
        let kind = match (&v.scope, &*v.name.to_ascii_lowercase()) {
            (Scoped::None, "null") => ExprKind::Const(Value::Null),
            (Scoped::None, "true") => ExprKind::Const(Value::Bool(true)),
            (Scoped::None, "false") => ExprKind::Const(Value::Bool(false)),
            _ => ExprKind::Var(v),
        };
        Ok(Expr { kind, span: self.span(st), luck: Default::default() })
    }

    fn variable(&mut self) -> P<VarRef> {
        let st = self.pos;
        self.pos += 1;
        let v = match self.peek() {
            Some('{') => {
                let mut name = String::new();
                self.pos += 1;
                loop {
                    match self.bump() {
                        None => {
                            self.unclosed((st + 1, self.pos), "IncompleteDollarVariableReference", "${{variable}} reference starting is missing the closing '}}'.");
                            name.push('?');
                            break;
                        }
                        Some('}') => break,
                        Some('`') => {
                            if let Some(c) = self.bump() {
                                name.push(self.escape(c)?);
                            }
                        }
                        Some(c) => name.push(c),
                    }
                }
                if name.is_empty() {
                    let at = self.pos as u32;
                    self.wrong((at - 1, at), "EmptyVariableReference", "An empty ${} variable reference was found. A name is required inside the braces.");
                }
                make_var(&name)
            }
            Some(c @ ('?' | '$' | '^')) => {
                self.pos += 1;
                make_var(&c.to_string())
            }
            Some(c) if is_ident(c) || c == ':' => {
                let mut n = 0;
                let r = self.rest();
                for (i, c) in r.char_indices() {
                    if is_ident(c) {
                        n = i + c.len_utf8();
                    } else if c == ':' && r[i + 1..].starts_with(is_ident) {
                        // Scope and drive qualifiers; `::` is static access.
                    } else if c == '?' {
                        // Part of the name; `${a}?.b` needs the braces.
                        n = i + 1;
                    } else {
                        break;
                    }
                }
                let name = r[..n].to_string();
                self.pos += n;
                make_var(&name)
            }
            _ => return self.err_at(st, "UnexpectedToken", "Unexpected token '$' in expression or statement.", false),
        };
        self.tok(st, Tok::Var);
        Ok(v)
    }

    // ---- types -------------------------------------------------------------

    fn type_literal(&mut self) -> P<TypeName> {
        let st = self.pos;
        if !self.eat('[') {
            return self.err("MissingTypename", "Missing type name after '['.");
        }
        let at = self.pos;
        self.nl();
        let nst = self.pos;
        if !self.peek().is_some_and(|c| is_ident(c) && !c.is_ascii_digit()) {
            self.miss(at, "MissingTypename", "Missing type name after '['.");
            return self.gave_up();
        }
        let name = self.type_name_text()?;
        self.tok(nst, Tok::Type);
        let mut at = self.end();
        self.nl();
        if self.peek() == Some(',') {
            // `[Type, Assembly, Version=...]`: the assembly does not matter.
            let n = self.rest().find([']', '\n', '(', '$']).unwrap_or(self.rest().len());
            if self.rest()[n..].starts_with(']') {
                self.pos += n;
                at = self.pos;
            }
        }
        if !self.eat(']') {
            self.wrong((at as u32, at as u32), "EndSquareBracketExpectedAtEndOfAttribute", "Missing ] at end of attribute or type literal.");
            return Ok(TypeName { name: name.into(), span: (st as u32, at as u32), cache: RefCell::new(None) });
        }
        Ok(TypeName { name: name.into(), span: self.span(st), cache: RefCell::new(None) })
    }

    /// `[int, string]` between a method name and its arguments.
    fn type_args(&mut self) -> P<()> {
        self.pos += 1;
        loop {
            self.nl();
            let st = self.pos;
            if self.eat('[') {
                self.type_name_text()?;
                self.nl();
                self.expect(']', "EndSquareBracketExpectedAtEndOfType", "Missing ] at end of type token.")?;
            } else {
                self.type_name_text()?;
            }
            self.tok(st, Tok::Type);
            self.nl();
            if !self.eat(',') {
                return self.expect(']', "EndSquareBracketExpectedAtEndOfType", "Missing ] at end of type token.").map(|_| ());
            }
        }
    }

    /// `Name`, `Name[]`, `Name[,]`, `Generic[A,B]`, normalized without blanks.
    fn type_name_text(&mut self) -> P<String> {
        let mut s: String = self.rest().chars().take_while(|c| is_ident(*c) || matches!(c, '.' | '+' | '`')).collect();
        if s.is_empty() || s.as_bytes()[0].is_ascii_digit() {
            return self.err("MissingTypename", "Missing type name after '['.");
        }
        self.pos += s.len();
        loop {
            let save = self.pos;
            self.ws();
            if self.peek() != Some('[') {
                self.pos = save;
                break;
            }
            self.pos += 1;
            let at = self.pos;
            self.ws();
            if self.eat(']') {
                s.push_str("[]");
                continue;
            }
            if self.peek() == Some(',') {
                s.push('[');
                let from = self.pos;
                let mut n = 1;
                while self.eat(',') {
                    n += 1;
                    s.push(',');
                    self.ws();
                }
                if n > 32 {
                    self.wrong((from as u32 , self.end() as u32), "ArrayHasTooManyDimensions", format!("The array has too many dimensions: {n}. The number of dimensions for an array must be less than or equal to 32."));
                }
                if !self.eat(']') {
                    let at = self.end();
                    self.wrong((at as u32, at as u32), "EndSquareBracketExpectedAtEndOfAttribute", "Missing ] at end of attribute or type literal.");
                }
                s.push(']');
                continue;
            }
            if !self.peek().is_some_and(|c| c == '[' || is_ident(c) && !c.is_ascii_digit()) {
                self.miss(at, "MissingTypename", "Missing type name after '['.");
                break;
            }
            s.push('[');
            loop {
                self.nl();
                let br = self.eat('[');
                s.push_str(&self.type_name_text()?);
                if br {
                    while matches!(self.peek(), Some(c) if c != ']') {
                        self.bump();
                    }
                    self.eat(']');
                }
                self.nl();
                if self.eat(',') {
                    s.push(',');
                } else {
                    break;
                }
            }
            if !self.eat(']') {
                let at = self.end();
                self.wrong((at as u32, at as u32), "EndSquareBracketExpectedAtEndOfAttribute", "Missing ] at end of attribute or type literal.");
            }
            s.push(']');
        }
        Ok(s)
    }
}

fn flush(parts: &mut Vec<StrPart>, lit: &mut String) {
    if !lit.is_empty() {
        parts.push(StrPart::Lit(Rc::from(std::mem::take(lit))));
    }
}

fn scope_name(s: &str) -> Option<Scoped> {
    Some(match s.to_ascii_lowercase().as_str() {
        "global" => Scoped::Global,
        "script" => Scoped::Script,
        "local" => Scoped::Local,
        "private" => Scoped::Private,
        "using" => Scoped::Using,
        _ => return None,
    })
}

pub fn make_var(full: &str) -> VarRef {
    let (scope, name) = match full.split_once(':') {
        Some((s, n)) if !n.is_empty() => match scope_name(s) {
            Some(sc) => (sc, n),
            None if s.is_empty() => (Scoped::None, n),
            None => (Scoped::Drive(s.to_ascii_lowercase().into()), n),
        },
        _ => (Scoped::None, full),
    };
    VarRef { sym: intern(name), name: name.into(), scope, hint: Cell::new(0) }
}

fn comparison_op(w: &str) -> Option<BinOp> {
    use CmpKind::*;
    Some(match w {
        "is" => BinOp::Is,
        "isnot" => BinOp::IsNot,
        "as" => BinOp::As,
        "join" => BinOp::Join,
        "shl" => BinOp::Shl,
        "shr" => BinOp::Shr,
        _ => {
            let kind = |w: &str| {
                Some(match w {
                    "eq" => Eq,
                    "ne" => Ne,
                    "gt" => Gt,
                    "ge" => Ge,
                    "lt" => Lt,
                    "le" => Le,
                    "like" => Like,
                    "notlike" => NotLike,
                    "match" => Match,
                    "notmatch" => NotMatch,
                    "contains" => Contains,
                    "notcontains" => NotContains,
                    "in" => In,
                    "notin" => NotIn,
                    "replace" => Replace,
                    "split" => Split,
                    _ => return None,
                })
            };
            if let Some(k) = kind(w) {
                BinOp::Cmp(k, false)
            } else if let Some(k) = w.strip_prefix('c').and_then(kind) {
                BinOp::Cmp(k, true)
            } else {
                BinOp::Cmp(w.strip_prefix('i').and_then(kind)?, false)
            }
        }
    })
}

/// Accepts a comment as help only when it contains a help keyword.
fn help_text(c: &str) -> Option<Rc<str>> {
    let has = c.lines().any(|l| {
        let l = l.trim_start_matches(['#', '<', ' ', '\t']);
        l.starts_with('.') && l.len() > 4 && l[1..].starts_with(|c: char| c.is_ascii_alphabetic())
    });
    has.then(|| c.into())
}

/// Finds the first construct that is not plain data (commands, method
/// calls, assignments) in a `.psd1` file. Returns its source text.
pub fn unsafe_data(b: &BlockAst) -> Option<String> {
    fn stmt(s: &Stmt, src: &Source) -> Option<String> {
        match &s.kind {
            StmtKind::Pipe(p) => match p.elems.as_slice() {
                [PipeElem::Expr(e, r)] if r.is_empty() => expr(e, src),
                _ => Some(src.slice(s.span).to_string()),
            },
            _ => Some(src.slice(s.span).to_string()),
        }
    }
    fn body(b: &Body, src: &Source) -> Option<String> {
        b.iter().find_map(|s| stmt(s, src))
    }
    fn expr(e: &Expr, src: &Source) -> Option<String> {
        let bad = || Some(src.slice(e.span).to_string());
        match &e.kind {
            ExprKind::Const(_) => None,
            ExprKind::Var(v) => {
                let ok = ["psscriptroot", "pscommandpath", "psculture", "psuiculture", "true", "false", "null", "env:"].contains(&v.name.to_ascii_lowercase().as_str()) || matches!(&v.scope, Scoped::Drive(d) if &**d == "env") || ["psedition", "iswindows", "islinux", "ismacos", "psversiontable"].contains(&v.name.to_ascii_lowercase().as_str());
                if ok { None } else { bad() }
            }
            ExprKind::Expand(parts) => parts.iter().find_map(|p| match p {
                StrPart::Expr(e) => expr(e, src),
                _ => None,
            }),
            ExprKind::Comma(v) => v.iter().find_map(|x| expr(x, src)),
            ExprKind::ArrayExpr(b) | ExprKind::SubExpr(b) => body(b, src),
            ExprKind::Hash(pairs) => pairs.iter().find_map(|(k, v)| expr(k, src).or_else(|| stmt(v, src))),
            ExprKind::Paren(s) => stmt(s, src),
            ExprKind::Block(_) => None,
            ExprKind::Unary(_, x) => expr(x, src),
            ExprKind::Binary(_, a, b) => expr(a, src).or_else(|| expr(b, src)),
            ExprKind::Cast(_, x) => expr(x, src),
            _ => bad(),
        }
    }
    b.end.as_ref().and_then(|x| body(x, &b.src))
}
