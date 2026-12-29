//! The commands of the PSReadLine module, the static methods of
//! `[Microsoft.PowerShell.PSConsoleReadLine]`, and completion commands.

use crate::complete::Completers;
use crate::editor::{Bell, Ed, Handler, Options, ViIndicator};
use crate::funcs::{Action, EditMode, Func, ALL};
use crate::history::{Keep, SaveStyle};
use crate::keys::parse_chord;
use crate::lex::Class;
use crate::shell::{key_from, state, to_result, with, Host};
use rsh_core::error::throw;
use rsh_core::format::{col, Get, ViewDef, ViewKind};
use rsh_core::host::color_code;
use rsh_core::interp::Shell;
use rsh_core::members::set_ref;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::types::{enum_def, enum_value, Ty};
use rsh_core::value::{obj, PsHash, PsObject, Value, R};
use std::rc::Rc;

/// Colour properties in display order.
const COLORS: [(&str, Class); 19] = [
    ("Command", Class::Command),
    ("Comment", Class::Comment),
    ("ContinuationPrompt", Class::Continuation),
    ("DefaultToken", Class::Default),
    ("Emphasis", Class::Emphasis),
    ("Error", Class::Error),
    ("InlinePrediction", Class::Inline),
    ("Keyword", Class::Keyword),
    ("ListPrediction", Class::List),
    ("ListPredictionSelected", Class::ListSelected),
    ("ListPredictionTooltip", Class::ListTooltip),
    ("Member", Class::Member),
    ("Number", Class::Number),
    ("Operator", Class::Operator),
    ("Parameter", Class::Parameter),
    ("Selection", Class::Selection),
    ("String", Class::String),
    ("Type", Class::Type),
    ("Variable", Class::Variable),
];

pub fn register(sh: &mut Shell) {
    let mut add = |n: &'static str, f: fn(&mut Cx) -> R<()>| {
        sh.cmdlets.insert(n, CmdletEntry::Proc(f));
    };
    add("get-psreadlineoption", |cx| {
        let v = with(cx.sh, |_, st, ed| options(st, ed));
        cx.write(v)
    });
    add("set-psreadlineoption", set_option);
    add("get-psreadlinekeyhandler", get_handler);
    add("set-psreadlinekeyhandler", set_handler);
    add("remove-psreadlinekeyhandler", |cx| {
        let command = cx.str("ViMode").is_some_and(|m| m.eq_ignore_ascii_case("Command"));
        for c in cx.args.strs("Chord") {
            unbind(cx.sh, &c, command)?;
        }
        Ok(())
    });
    add("psconsolehostreadline", |cx| {
        let l = host_line(cx.sh);
        cx.write(l)
    });
    add("register-argumentcompleter", register_completer);
    add("tabexpansion2", |cx| {
        let text = match cx.str("inputScript") {
            Some(t) => t.to_string(),
            None => {
                let a = cx.args.val("ast");
                a.to_str().to_string()
            }
        };
        let units = text.encode_utf16().count() as i64;
        let at = match cx.int("cursorColumn") {
            Some(c) => c,
            None if cx.args.has("positionOfCursor") => {
                let p = cx.args.val("positionOfCursor");
                cx.sh.get_member(&p, "Offset")?.as_i64().unwrap_or(units)
            }
            None => units,
        };
        let r = complete_input(cx.sh, &text, at)?;
        cx.write(r)
    });
    sh.ext.statics.push(Rc::new(statics));
    rsh_core::format::register_views(VIEWS);
}

fn complete_input(sh: &mut Shell, text: &str, at: i64) -> R<Value> {
    if at < 0 || at > text.encode_utf16().count() as i64 {
        return throw("System.Management.Automation.PSArgumentException", "The cursor position is outside of the input.", "Argument", "InvalidArgument", Value::Null);
    }
    let c = crate::complete::complete(sh, text, from_units(&text.chars().collect::<Vec<_>>(), at));
    Ok(to_result(text, c))
}

// Scripts count in UTF-16 units, the editor in characters.
fn from_units(t: &[char], u: i64) -> usize {
    let mut n = 0;
    t.iter()
        .take_while(|c| {
            n += c.len_utf16() as i64;
            n <= u
        })
        .count()
}
fn to_units(t: &[char], i: usize) -> i32 {
    t[..i.min(t.len())].iter().map(|c| c.len_utf16() as i32).sum()
}

fn bad_arg<T>(msg: String) -> R<T> {
    throw("System.ArgumentException", msg, "System.ArgumentException", "NotSpecified", Value::Null)
}

// ---- options ---------------------------------------------------------------

fn options(st: &crate::shell::ReadLine, ed: &Ed) -> Value {
    let o = &ed.opts;
    let e = |t: &str, n: &str| enum_value(&format!("Microsoft.PowerShell.{t}"), n);
    let x = PsObject::typed("Microsoft.PowerShell.PSConsoleReadLineOptions");
    let handler = match &*st.history_handler.borrow() {
        None => Value::str("System.Func`2[System.String,System.Object]"),
        Some(v) => v.clone(),
    };
    let int = |n: i64| Value::Int(n as i32);
    x.add("EditMode", e("EditMode", &format!("{:?}", o.mode)));
    x.add("AddToHistoryHandler", handler);
    x.add("HistoryNoDuplicates", Value::Bool(o.no_duplicates));
    x.add("HistorySavePath", Value::opt_str(ed.history.path.as_ref().map(|p| p.to_string_lossy().into_owned())));
    x.add("HistorySaveStyle", e("HistorySaveStyle", match ed.history.style {
        SaveStyle::Incrementally => "SaveIncrementally",
        SaveStyle::AtExit => "SaveAtExit",
        SaveStyle::Nothing => "SaveNothing",
    }));
    x.add("HistorySearchCaseSensitive", Value::Bool(o.case_sensitive));
    x.add("HistorySearchCursorMovesToEnd", Value::Bool(o.cursor_to_end));
    x.add("MaximumHistoryCount", int(ed.history.max as i64));
    x.add("ContinuationPrompt", Value::str(&o.continuation));
    x.add("ExtraPromptLineCount", int(o.extra_prompt_lines));
    x.add("PromptText", if o.prompt_text.is_empty() { Value::typed_array(Ty::String, vec![Value::str("> ")]) } else { Value::strings(&o.prompt_text) });
    x.add("BellStyle", e("BellStyle", &format!("{:?}", o.bell)));
    x.add("DingDuration", int(o.ding_ms as i64));
    x.add("DingTone", int(o.ding_tone as i64));
    x.add("CommandsToValidateScriptBlockArguments", Value::strings(["ForEach-Object", "%", "Invoke-Command", "icm", "Measure-Command", "New-Module", "nmo", "Register-EngineEvent", "Register-ObjectEvent", "Register-WMIEvent", "Set-PSBreakpoint", "sbp", "Start-Job", "sajb", "Trace-Command", "trcm", "Use-Transaction", "Where-Object", "?", "where"]));
    x.add("CommandValidationHandler", st.validation.borrow().clone());
    x.add("CompletionQueryItems", int(o.query_items as i64));
    x.add("MaximumKillRingCount", int(o.kill_ring as i64));
    x.add("ShowToolTips", Value::Bool(o.tooltips));
    x.add("ScreenReaderModeEnabled", Value::Bool(o.screen_reader));
    x.add("ViModeIndicator", e("ViModeStyle", &format!("{:?}", o.vi_indicator)));
    x.add("ViModeChangeHandler", st.vi_handler.borrow().clone());
    x.add("WordDelimiters", Value::str(&o.delimiters));
    x.add("AnsiEscapeTimeout", int(o.escape_timeout));
    x.add("PredictionSource", e("PredictionSource", o.prediction));
    x.add("PredictionViewStyle", e("PredictionViewStyle", if o.list_view { "ListView" } else { "InlineView" }));
    x.add("TerminateOrphanedConsoleApps", Value::Bool(o.orphans));
    for (n, c) in COLORS {
        x.add(&format!("{n}Color"), Value::str(&o.colors[c as usize]));
    }
    Value::Obj(Rc::new(x))
}

/// `Red`, `#ff8000` or an escape sequence.
fn color(v: &Value) -> Option<String> {
    let named = |n: &str| enum_def("System.ConsoleColor").and_then(|d| d.parse(n)).map(|c| color_code(c as u8, false));
    match v {
        Value::Enum(_, c) => Some(color_code(*c as u8, false)),
        Value::Int(c) if (0..16).contains(c) => Some(color_code(*c as u8, false)),
        v => {
            let s = v.to_str();
            if s.starts_with('\x1b') {
                return Some(s.to_string());
            }
            let h = s.strip_prefix('#').unwrap_or(&s);
            if let Some(n) = u32::from_str_radix(h, 16).ok().filter(|_| h.len() == 6) {
                return Some(format!("\x1b[38;2;{};{};{}m", n >> 16, n >> 8 & 255, n & 255));
            }
            if s.is_empty() || s.starts_with(|c: char| c.is_ascii_digit()) { None } else { named(&s) }
        }
    }
}

fn set_colors(o: &mut Options, h: &PsHash) -> R<()> {
    for (k, v) in h.entries() {
        let k = k.to_str();
        let Some((_, c)) = COLORS.iter().find(|c| c.0.eq_ignore_ascii_case(&k) || k.eq_ignore_ascii_case("Default") && c.0 == "DefaultToken" || k.to_ascii_lowercase().strip_suffix("color").is_some_and(|k| c.0.eq_ignore_ascii_case(k))) else {
            return bad_arg(format!("'{k}' is not a valid color property"));
        };
        let Some(v) = color(&v) else {
            return bad_arg(format!("'{}' is not a valid color. Use a ConsoleColor name, #RRGGBB or an escape sequence.", v.to_str()));
        };
        o.colors[*c as usize] = v;
    }
    Ok(())
}

fn set_option(cx: &mut Cx) -> R<()> {
    let a = &*cx.args;
    with(cx.sh, |sh, st, ed| -> R<()> {
        if let Some(m) = a.str("EditMode") {
            ed.set_mode(match m.to_ascii_lowercase().as_str() {
                "emacs" => EditMode::Emacs,
                "vi" => EditMode::Vi,
                _ => EditMode::Windows,
            });
            st.blocks.borrow_mut().clear();
            ed.handlers.clear();
        }
        let block = |sh: &mut Shell, n: &str| -> R<Option<Value>> {
            match a.get(n) {
                Some(Value::Null) => Ok(Some(Value::Null)),
                Some(v) => sh.convert(v, &Ty::ScriptBlock).map(Some),
                None => Ok(None),
            }
        };
        if let Some(b) = block(sh, "AddToHistoryHandler")? {
            *st.history_handler.borrow_mut() = Some(b);
        }
        if let Some(b) = block(sh, "CommandValidationHandler")? {
            *st.validation.borrow_mut() = b;
        }
        if let Some(b) = block(sh, "ViModeChangeHandler")? {
            *st.vi_handler.borrow_mut() = b;
        }
        let o = &mut ed.opts;
        let num = |n: &str, min: i64, max: i64| -> R<Option<i64>> {
            match a.int(n) {
                Some(v) if v < min || v > max => throw("System.Management.Automation.ParameterBindingException", format!("Cannot validate argument on parameter '{n}'. The value {v} is not between {min} and {max}."), "ParameterArgumentValidationError", "InvalidData", Value::Null),
                v => Ok(v),
            }
        };
        if let Some(v) = a.str("ContinuationPrompt") {
            o.continuation = v.to_string();
        }
        for (n, f) in [
            ("HistoryNoDuplicates", &mut o.no_duplicates),
            ("HistorySearchCursorMovesToEnd", &mut o.cursor_to_end),
            ("HistorySearchCaseSensitive", &mut o.case_sensitive),
            ("ShowToolTips", &mut o.tooltips),
            ("TerminateOrphanedConsoleApps", &mut o.orphans),
            ("EnableScreenReaderMode", &mut o.screen_reader),
        ] {
            if a.has(n) {
                *f = a.switch(n);
            }
        }
        if let Some(v) = num("MaximumHistoryCount", 1, i32::MAX as i64)? {
            ed.history.max = v as usize;
        }
        if let Some(v) = num("MaximumKillRingCount", 1, i32::MAX as i64)? {
            o.kill_ring = v as usize;
        }
        if let Some(v) = num("ExtraPromptLineCount", 0, i32::MAX as i64)? {
            o.extra_prompt_lines = v;
        }
        if let Some(v) = num("DingTone", 37, 32767)? {
            o.ding_tone = v as u32;
        }
        if let Some(v) = num("DingDuration", 0, i32::MAX as i64)? {
            o.ding_ms = v as u32;
        }
        if let Some(v) = num("CompletionQueryItems", 0, i32::MAX as i64)? {
            o.query_items = v as usize;
        }
        if let Some(v) = num("AnsiEscapeTimeout", 0, 1000)? {
            o.escape_timeout = v;
        }
        if let Some(v) = a.str("BellStyle") {
            o.bell = match v.to_ascii_lowercase().as_str() {
                "none" => Bell::None,
                "visual" => Bell::Visual,
                _ => Bell::Audible,
            };
        }
        if let Some(v) = a.str("WordDelimiters") {
            o.delimiters = v.to_string();
        }
        if a.has("PromptText") {
            o.prompt_text = a.strs("PromptText").iter().map(|s| s.to_string()).collect();
        }
        if let Some(v) = a.str("ViModeIndicator") {
            o.vi_indicator = match v.to_ascii_lowercase().as_str() {
                "prompt" => ViIndicator::Prompt,
                "cursor" => ViIndicator::Cursor,
                "script" => ViIndicator::Script,
                _ => ViIndicator::None,
            };
        }
        if let Some(v) = a.str("PredictionSource") {
            o.prediction = ["None", "History", "Plugin", "HistoryAndPlugin"].into_iter().find(|x| v.eq_ignore_ascii_case(x)).unwrap_or("History");
        }
        if let Some(v) = a.str("PredictionViewStyle") {
            o.list_view = v.eq_ignore_ascii_case("ListView");
        }
        if let Some(Value::Hash(h)) = a.get("Colors") {
            set_colors(o, h)?;
        }
        if let Some(v) = a.str("HistorySaveStyle") {
            ed.history.style = match v.to_ascii_lowercase().as_str() {
                "saveatexit" => SaveStyle::AtExit,
                "savenothing" => SaveStyle::Nothing,
                _ => SaveStyle::Incrementally,
            };
        }
        if let Some(v) = a.str("HistorySavePath") {
            ed.history.set_path(sh.resolve_fs_path(&v).into());
        }
        Ok(())
    })
}

// ---- key handlers ----------------------------------------------------------

const GROUP_NAMES: [&str; 9] = ["Basic", "CursorMovement", "History", "Completion", "Prediction", "Miscellaneous", "Selection", "Search", "Custom"];

fn handler_value(key: &str, function: &str, description: &str, group: u8) -> Value {
    obj("Microsoft.PowerShell.KeyHandler", [("Key", Value::str(key)), ("Function", Value::str(function)), ("Description", Value::str(description)), ("Group", Value::str(GROUP_NAMES[group as usize % 9]))])
}

fn handlers(ed: &Ed, bound: bool, unbound: bool) -> Vec<Value> {
    let rows = ed.binding_rows();
    let mut o = vec![];
    for g in 0..9 {
        if bound {
            o.extend(rows.iter().filter(|r| r.3 == g).map(|r| handler_value(&r.0, &r.1, &r.2, r.3)));
        }
        if unbound {
            for f in ALL.iter().filter(|f| f.2 == g && !rows.iter().any(|r| r.1 == f.1)) {
                o.push(handler_value("Unbound", f.1, f.3, g));
            }
        }
    }
    o
}

fn chord(s: &str) -> R<Vec<crate::keys::Key>> {
    match parse_chord(s) {
        Some(c) => Ok(c),
        None => {
            // Name the part that is wrong, without the modifiers.
            let mut bad = s.split(',').find(|p| crate::keys::Key::parse(p).is_none()).unwrap_or(s);
            while let Some((m, r)) = bad.split_once('+').filter(|(m, r)| !r.is_empty() && ["ctrl", "control", "shift", "alt"].contains(&m.to_ascii_lowercase().as_str())) {
                let _ = m;
                bad = r;
            }
            bad_arg(format!("Unrecognized key '{bad}'. Please use a character literal or a well-known key name from the System.ConsoleKey enumeration."))
        }
    }
}

fn get_handler(cx: &mut Cx) -> R<()> {
    let (b, u) = (cx.switch("Bound"), cx.switch("Unbound"));
    if cx.args.has("Chord") {
        let l: Vec<String> = cx.args.strs("Chord").iter().map(|s| s.to_string()).collect();
        let v = handlers_for(cx.sh, &l)?;
        return cx.write_all(v);
    }
    let v = with(cx.sh, |_, _, ed| handlers(ed, b || !u, u));
    cx.write_all(v)
}

/// What some chords do, in the order of the whole list.
fn handlers_for(sh: &mut Shell, l: &[String]) -> R<Vec<Value>> {
    let mut names = vec![];
    for c in l {
        names.push(crate::keys::chord_name(&chord(c)?));
    }
    Ok(with(sh, |_, _, ed| ed.binding_rows().iter().filter(|r| names.iter().any(|n| r.0 == *n || r.0 == format!("<{n}>"))).map(|r| handler_value(&r.0, &r.1, &r.2, r.3)).collect()))
}

fn bind(sh: &mut Shell, c: &str, command: bool, a: Action) -> R<()> {
    let k = chord(c)?;
    with(sh, |_, _, ed| {
        let t = (command && ed.opts.mode == EditMode::Vi) as usize;
        ed.keys[t].insert(k, a);
    });
    Ok(())
}

fn unbind(sh: &mut Shell, c: &str, command: bool) -> R<()> {
    let k = chord(c)?;
    with(sh, |_, _, ed| {
        let t = (command && ed.opts.mode == EditMode::Vi) as usize;
        ed.keys[t].remove(&k);
    });
    Ok(())
}

fn add_script(sh: &mut Shell, b: Rc<ScriptBlock>, brief: Option<&str>, long: Option<&str>) -> Action {
    with(sh, |_, st, ed| {
        let brief = brief.filter(|b| !b.is_empty());
        ed.handlers.push(Handler { brief: brief.unwrap_or("CustomAction").to_string(), long: long.filter(|l| !l.is_empty()).or(brief).unwrap_or("User defined action").to_string() });
        let mut l = st.blocks.borrow_mut();
        l.push(b);
        Action::Script(l.len() - 1)
    })
}

fn set_handler(cx: &mut Cx) -> R<()> {
    let command = cx.str("ViMode").is_some_and(|m| m.eq_ignore_ascii_case("Command"));
    let action = match cx.args.get("ScriptBlock") {
        Some(Value::Block(b)) => {
            let b = b.clone();
            let (brief, long) = (cx.str("BriefDescription"), cx.str("Description"));
            add_script(cx.sh, b, brief.as_deref(), long.as_deref())
        }
        _ => {
            let n = cx.str("Function").unwrap_or_default();
            match Func::parse(&n) {
                Some(f) => Action::Do(f),
                None => return bad_arg(format!("'{n}' is not the name of a key handler function.")),
            }
        }
    };
    for c in cx.args.strs("Chord") {
        bind(cx.sh, &c, command, action.clone())?;
    }
    Ok(())
}

// ---- reading lines ---------------------------------------------------------

/// What `PSConsoleHostReadLine` returns: a line, or nothing at the end.
pub fn host_line(sh: &mut Shell) -> Value {
    let st = state(sh);
    if st.console.get() {
        return match crate::shell::read(sh, "") {
            crate::editor::Line::Text(t) => Value::string(t),
            crate::editor::Line::Eof => Value::str("exit"),
        };
    }
    Value::opt_str(sh.host.read_line(""))
}

fn register_completer(cx: &mut Cx) -> R<()> {
    let Some(Value::Block(b)) = cx.args.get("ScriptBlock").cloned() else { return Ok(()) };
    let reg = cx.sh.ext.get::<Completers>("argument-completers");
    let commands = cx.args.strs("CommandName");
    if cx.switch("Native") {
        for c in commands {
            reg.native.borrow_mut().insert(c.to_ascii_lowercase(), b.clone());
        }
        return Ok(());
    }
    let Some(p) = cx.str("ParameterName").map(|p| p.to_ascii_lowercase()) else { return Ok(()) };
    if commands.is_empty() {
        reg.params.borrow_mut().insert(p, b);
        return Ok(());
    }
    for c in commands {
        // An alias stands for its command.
        let c = cx.sh.find_alias(&c).map_or(c, |a| a.target);
        reg.params.borrow_mut().insert(format!("{}:{p}", c.to_ascii_lowercase()), b.clone());
    }
    Ok(())
}

// ---- static methods --------------------------------------------------------

fn statics(sh: &mut Shell, ty: &str, member: &str, args: Option<&[Value]>) -> Option<R<Value>> {
    match ty {
        "Microsoft.PowerShell.PSConsoleReadLine" => method(sh, member, args?),
        "System.Management.Automation.CommandCompletion" => {
            let a = args?;
            if !member.eq_ignore_ascii_case("CompleteInput") {
                return None;
            }
            Some(match a {
                [t @ Value::Str(_), at, ..] => complete_input(sh, &t.to_str(), at.as_i64().unwrap_or(0)),
                [ast, _, pos, ..] => {
                    let t = ast.to_str();
                    let at = sh.get_member(pos, "Offset").ok().and_then(|v| v.as_i64()).unwrap_or(t.encode_utf16().count() as i64);
                    complete_input(sh, &t, at)
                }
                _ => return None,
            })
        }
        _ => None,
    }
}

fn token_kind(c: u8) -> &'static str {
    match COLORS.iter().find(|x| x.1 as u8 == c).map(|x| x.0) {
        Some("DefaultToken") | None => "Generic",
        Some("Command") => "Generic",
        Some("String") => "StringLiteral",
        Some(n) => n,
    }
}

fn method(sh: &mut Shell, name: &str, a: &[Value]) -> Option<R<Value>> {
    let done = |_: ()| Some(Ok(Value::Empty));
    let int = |i: usize| a.get(i).and_then(|v| v.as_i64()).unwrap_or(0);
    let low = name.to_ascii_lowercase();
    Some(match low.as_str() {
        "insert" => {
            let t = a.first()?.to_str();
            with(sh, |_, _, ed| ed.insert(&t));
            return done(());
        }
        "delete" | "replace" => {
            let ins: Vec<char> = if low == "replace" { a.get(2)?.to_str().replace("\r\n", "\n").chars().collect() } else { vec![] };
            let (at, n) = (int(0), int(1));
            let ok = with(sh, |_, _, ed| {
                let total = to_units(&ed.text, ed.text.len()) as i64;
                if at < 0 || n < 0 || at + n > total {
                    return false;
                }
                let (s, e) = (from_units(&ed.text, at), from_units(&ed.text, at + n));
                ed.splice(s, e - s, &ins, s + ins.len());
                ed.sel = None;
                true
            });
            if !ok {
                return Some(throw("System.ArgumentException", "The range is outside of the input.", "ArgumentException", "InvalidArgument", Value::Null));
            }
            return done(());
        }
        "setcursorposition" => {
            let at = int(0);
            with(sh, |_, _, ed| ed.cur = from_units(&ed.text, at).min(ed.text.len()));
            return done(());
        }
        "getbufferstate" => {
            let (t, cur, tokens, error) = with(sh, |_, _, ed| {
                let l = crate::lex::lex(&ed.text);
                (ed.text.clone(), ed.cur, l.tokens.iter().map(|t| (t.0, t.1, l.class[t.0])).collect::<Vec<_>>(), l.error)
            });
            let text: String = t.iter().collect();
            // Unfinished input counts as an error here.
            let error = error.or_else(|| rsh_core::parser::parse(&text, None).err().map(|e| (t.len(), t.len(), e.msg)));
            if a.len() < 4 {
                set_ref(a.first(), Value::str(&text));
                set_ref(a.get(1), Value::Int(to_units(&t, cur)));
                return done(());
            }
            let extent = |s: usize, e: usize| {
                let x: String = t[s..e].iter().collect();
                obj("System.Management.Automation.Language.InternalScriptExtent", [("Text", Value::str(&x)), ("StartOffset", Value::Int(to_units(&t, s))), ("EndOffset", Value::Int(to_units(&t, e))), ("ToString", Value::str(&x))])
            };
            let ast = obj("System.Management.Automation.Language.ScriptBlockAst", [("Extent", extent(0, t.len())), ("ToString", Value::str(&text))]);
            let mut toks: Vec<Value> = tokens
                .iter()
                .map(|(s, e, c)| {
                    let x: String = t[*s..*e].iter().collect();
                    let (ty, kind) = match (token_kind(*c), x.as_bytes().first()) {
                        ("StringLiteral", Some(b'"')) => ("StringExpandableToken", "StringExpandable"),
                        ("StringLiteral", _) => ("StringLiteralToken", "StringLiteral"),
                        ("Variable", _) => ("VariableToken", "Variable"),
                        ("Number", _) => ("NumberToken", "Number"),
                        ("Parameter", _) => ("ParameterToken", "Parameter"),
                        (k, _) => ("Token", k),
                    };
                    let val = x.trim_matches(['"', '\'']).to_string();
                    obj(&format!("System.Management.Automation.Language.{ty}"), [("Text", Value::str(&x)), ("Value", Value::str(&val)), ("Kind", Value::str(kind)), ("Extent", extent(*s, *e)), ("ToString", Value::str(&x))])
                })
                .collect();
            toks.push(obj("System.Management.Automation.Language.Token", [("Text", Value::str("")), ("Value", Value::str("")), ("Kind", Value::str("EndOfInput")), ("Extent", extent(t.len(), t.len())), ("ToString", Value::str(""))]));
            let errs = error.iter().map(|e| obj("System.Management.Automation.Language.ParseError", [("Message", Value::str(&e.2)), ("Extent", extent(e.0.min(t.len()), e.1.clamp(e.0.min(t.len()), t.len()))), ("ToString", Value::str(&e.2))])).collect();
            set_ref(a.first(), ast);
            set_ref(a.get(1), Value::array(toks));
            set_ref(a.get(2), Value::array(errs));
            set_ref(a.get(3), Value::Int(to_units(&t, cur)));
            return done(());
        }
        "getselectionstate" => {
            let (s, n) = with(sh, |_, _, ed| ed.selection().map_or((-1, -1), |(s, e)| (to_units(&ed.text, s), to_units(&ed.text, e) - to_units(&ed.text, s))));
            set_ref(a.first(), Value::Int(s));
            set_ref(a.get(1), Value::Int(n));
            return done(());
        }
        "trygetargasint" => {
            // (arg, [ref]number, default)
            let v = match a.first() {
                None | Some(Value::Null | Value::Empty) => a.get(2).cloned().unwrap_or(Value::Int(1)),
                Some(v) => match sh.convert(v, &Ty::Int) {
                    Ok(v) => v,
                    Err(_) => return Some(Ok(Value::Bool(false))),
                },
            };
            set_ref(a.get(1), v);
            Ok(Value::Bool(true))
        }
        "getdefaultaddtohistoryoption" => {
            let l = a.first()?.to_str();
            Ok(enum_value("Microsoft.PowerShell.AddToHistoryOption", if crate::history::sensitive(&l) { "MemoryOnly" } else { "MemoryAndFile" }))
        }
        "addtohistory" => {
            let l = a.first()?.to_str();
            with(sh, |_, _, ed| {
                ed.history.load();
                ed.history.add(&l, if crate::history::sensitive(&l) { Keep::Memory } else { Keep::MemoryAndFile });
            });
            return done(());
        }
        "gethistoryitems" => {
            let l = with(sh, |_, _, ed| {
                ed.history.load();
                ed.history.items.iter().map(|i| (i.text.clone(), i.other, i.saved)).collect::<Vec<_>>()
            });
            let v = l.iter().map(|(t, other, saved)| obj("Microsoft.PowerShell.PSConsoleReadLine+HistoryItem", [("CommandLine", Value::str(t)), ("FromHistoryFile", Value::Bool(*saved)), ("FromOtherSession", Value::Bool(*other)), ("ToString", Value::str(t))])).collect();
            Ok(Value::array(v))
        }
        "getdisplaygrouping" => {
            let g = Func::parse(&a.first()?.to_str()).map_or(8, |f| f.group());
            Ok(Value::str(GROUP_NAMES[g as usize]))
        }
        "clearkillring" => {
            with(sh, |_, _, ed| {
                ed.kills.clear();
                ed.kill_at = 0;
            });
            return done(());
        }
        "getoptions" => Ok(with(sh, |_, st, ed| options(st, ed))),
        "getkeyhandlers" => match a {
            [] => Ok(Value::array(with(sh, |_, _, ed| handlers(ed, true, false)))),
            [Value::Bool(b)] => Ok(Value::array(with(sh, |_, _, ed| handlers(ed, *b, false)))),
            [Value::Bool(b), Value::Bool(u)] => Ok(Value::array(with(sh, |_, _, ed| handlers(ed, *b, *u)))),
            [l, ..] => {
                let l: Vec<String> = l.to_vec().iter().map(|c| c.to_str().to_string()).collect();
                handlers_for(sh, &l).map(Value::array)
            }
        },
        "setkeyhandler" => {
            // (keys, action, short text, long text)
            let action = match a.get(1)? {
                Value::Block(b) => {
                    let t = |i: usize| a.get(i).filter(|v| !v.is_null()).map(|v| v.to_str());
                    add_script(sh, b.clone(), t(2).as_deref(), t(3).as_deref())
                }
                v => Action::Do(Func::parse(&v.to_str())?),
            };
            for c in a[0].to_vec() {
                if let Err(e) = bind(sh, &c.to_str(), false, action.clone()) {
                    return Some(Err(e));
                }
            }
            return done(());
        }
        "removekeyhandler" => {
            for c in a.first()?.to_vec() {
                if let Err(e) = unbind(sh, &c.to_str(), false) {
                    return Some(Err(e));
                }
            }
            return done(());
        }
        "setoptions" => {
            let o = a.first()?.clone();
            let mut args = vec![];
            for n in sh.prop_names(&o).unwrap_or_default() {
                if let Ok(v) = sh.get_member(&o, &n) {
                    if !v.is_null() {
                        args.push((n, v));
                    }
                }
            }
            let l: Vec<(&str, Value)> = args.iter().map(|(n, v)| (&**n, v.clone())).collect();
            sh.call_command("Set-PSReadLineOption", &l, None).map(|_| Value::Null)
        }
        "readline" => Ok(host_line(sh)),
        "ding" => {
            with(sh, |_, _, ed| ed.ding());
            return done(());
        }
        "invicommandmode" => Ok(Value::Bool(with(sh, |_, _, ed| ed.opts.mode == EditMode::Vi && ed.vi_command))),
        "inviinsertmode" => Ok(Value::Bool(with(sh, |_, _, ed| ed.opts.mode == EditMode::Vi && !ed.vi_command))),
        _ => {
            let f = Func::parse(name)?;
            if f == Func::SelfInsert && a.is_empty() {
                return done(());
            }
            let key = a.first().and_then(|k| key_from(sh, k));
            let arg = a.get(1).filter(|v| !v.is_null()).and_then(|v| v.as_i64().or_else(|| v.to_str().trim().parse().ok()));
            with(sh, |sh, st, ed| {
                if !ed.active {
                    // Outside of a prompt nothing may be drawn.
                    let term = std::mem::replace(&mut ed.term, Box::new(crate::term::NoTerm));
                    ed.arg = arg;
                    ed.exec(&mut Host { sh, st: st.clone() }, f, key);
                    ed.done = None;
                    ed.term = term;
                    return;
                }
                ed.arg = arg;
                ed.exec(&mut Host { sh, st: st.clone() }, f, key);
            });
            return done(());
        }
    })
}

// ---- display ---------------------------------------------------------------

/// Escape sequences in a form that can be read, with a sample.
fn color_text(sh: &mut Shell, v: &Value, n: &str) -> R<String> {
    let c = sh.get_member(v, n)?.to_str();
    Ok(format!("{c}\"{}\"\x1b[0m", c.replace('\x1b', "`e")))
}

macro_rules! color_col {
    ($n:literal) => {
        col($n, 0, Get::F(|sh, v| color_text(sh, v, $n)))
    };
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.PowerShell.KeyHandler"],
        group: Some(("", Get::F(|sh, v| {
            let g = sh.get_member(v, "Group")?.to_str();
            let t = GROUP_NAMES.iter().position(|n| **n == *g).map_or("", |i| crate::funcs::GROUP_TITLES[i]);
            Ok(format!("{t}\n{}", "=".repeat(t.len())))
        }))),
        kind: ViewKind::Table { autosize: true, cols: &[col("Key", 0, Get::P("Key")), col("Function", 0, Get::P("Function")), col("Description", 0, Get::P("Description"))] },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.PSConsoleReadLineOptions"],
        group: None,
        kind: ViewKind::List(&[
            col("EditMode", 0, Get::P("EditMode")),
            col("AddToHistoryHandler", 0, Get::P("AddToHistoryHandler")),
            col("HistoryNoDuplicates", 0, Get::P("HistoryNoDuplicates")),
            col("HistorySavePath", 0, Get::P("HistorySavePath")),
            col("HistorySaveStyle", 0, Get::P("HistorySaveStyle")),
            col("HistorySearchCaseSensitive", 0, Get::P("HistorySearchCaseSensitive")),
            col("HistorySearchCursorMovesToEnd", 0, Get::P("HistorySearchCursorMovesToEnd")),
            col("MaximumHistoryCount", 0, Get::P("MaximumHistoryCount")),
            col("ContinuationPrompt", 0, Get::P("ContinuationPrompt")),
            col("ExtraPromptLineCount", 0, Get::P("ExtraPromptLineCount")),
            col("PromptText", 0, Get::P("PromptText")),
            col("BellStyle", 0, Get::P("BellStyle")),
            col("DingDuration", 0, Get::P("DingDuration")),
            col("DingTone", 0, Get::P("DingTone")),
            col("CommandsToValidateScriptBlockArguments", 0, Get::P("CommandsToValidateScriptBlockArguments")),
            col("CommandValidationHandler", 0, Get::P("CommandValidationHandler")),
            col("CompletionQueryItems", 0, Get::P("CompletionQueryItems")),
            col("MaximumKillRingCount", 0, Get::P("MaximumKillRingCount")),
            col("ShowToolTips", 0, Get::P("ShowToolTips")),
            col("ScreenReaderModeEnabled", 0, Get::P("ScreenReaderModeEnabled")),
            col("ViModeIndicator", 0, Get::P("ViModeIndicator")),
            col("WordDelimiters", 0, Get::P("WordDelimiters")),
            col("AnsiEscapeTimeout", 0, Get::P("AnsiEscapeTimeout")),
            col("PredictionSource", 0, Get::P("PredictionSource")),
            col("PredictionViewStyle", 0, Get::P("PredictionViewStyle")),
            col("TerminateOrphanedConsoleApps", 0, Get::P("TerminateOrphanedConsoleApps")),
            color_col!("CommandColor"),
            color_col!("CommentColor"),
            color_col!("ContinuationPromptColor"),
            color_col!("DefaultTokenColor"),
            color_col!("EmphasisColor"),
            color_col!("ErrorColor"),
            color_col!("InlinePredictionColor"),
            color_col!("KeywordColor"),
            color_col!("ListPredictionColor"),
            color_col!("ListPredictionSelectedColor"),
            color_col!("ListPredictionTooltipColor"),
            color_col!("MemberColor"),
            color_col!("NumberColor"),
            color_col!("OperatorColor"),
            color_col!("ParameterColor"),
            color_col!("SelectionColor"),
            color_col!("StringColor"),
            color_col!("TypeColor"),
            color_col!("VariableColor"),
        ]),
    },
];
