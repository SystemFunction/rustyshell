//! Breakpoints, the command-line debugger, `Set-PSDebug` and trace sources.

use crate::add;
use crate::runspace::select as runspaces;
use crate::variables::{call_stack, unsupported};
use rsh_core::error::throw;
use rsh_core::format::{col, rcol, register_views, Get, HostSink, ViewDef, ViewKind};
use rsh_core::interp::{DebugEvent, Shell};
use rsh_core::pipeline::{CmdletEntry::*, Cx, NullSink};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::enum_value;
use rsh_core::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[
        ("set-psbreakpoint", Proc(set_breakpoint)),
        ("get-psbreakpoint", All(get_breakpoint)),
        ("remove-psbreakpoint", All(remove_breakpoint)),
        ("enable-psbreakpoint", All(|cx, i| switch(cx, i, true))),
        ("disable-psbreakpoint", All(|cx, i| switch(cx, i, false))),
        ("set-psdebug", Proc(set_debug)),
        ("wait-debugger", Proc(wait_debugger)),
        ("debug-runspace", All(debug_runspace)),
        ("debug-job", All(debug_job)),
        ("get-tracesource", All(get_source)),
        ("set-tracesource", All(set_source)),
        ("trace-command", All(trace_command)),
    ]);
    register_views(VIEWS);
    sh.ext.debugger = Some(Rc::new(event));
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["System.Management.Automation.Breakpoint"],
        group: None,
        kind: ViewKind::Table {
            autosize: false,
            cols: &[
                rcol("ID", 4, Get::P("Id")),
                col("Script", 0, Get::F(|sh, v| Ok(sh.get_member(v, "Script")?.to_string_lossy().rsplit(['\\', '/']).next().unwrap_or("").to_string()))),
                rcol("Line", 4, Get::P("Line")),
                col("Command", 0, Get::P("Command")),
                col("Variable", 0, Get::P("Variable")),
                col("Action", 0, Get::P("Action")),
            ],
        },
    },
    ViewDef {
        types: &["System.Management.Automation.PSTraceSource"],
        group: None,
        kind: ViewKind::Table {
            autosize: false,
            cols: &[col("Options", 8, Get::P("Options")), col("Name", 20, Get::P("Name")), col("Listeners", 20, Get::F(|_, _| Ok("{Default}".into()))), col("Description", 0, Get::P("Description"))],
        },
    },
];

// ---- breakpoints -------------------------------------------------------------------------

enum Spot {
    /// Line, column (0 for any).
    Line(u32, u32),
    Command(Rc<str>),
    /// Name and access: read, write.
    Variable(Rc<str>, bool, bool),
}

struct Bp {
    id: i32,
    script: Option<Rc<str>>,
    spot: Spot,
    action: Option<Rc<ScriptBlock>>,
    enabled: Cell<bool>,
    hits: Cell<i32>,
    /// Offset of the statement a line breakpoint settled on.
    bound: Cell<Option<u32>>,
}

struct BpObj(Rc<Bp>);

impl NativeObj for BpObj {
    fn type_name(&self) -> Rc<str> {
        match self.0.spot {
            Spot::Line(..) => "System.Management.Automation.LineBreakpoint",
            Spot::Command(_) => "System.Management.Automation.CommandBreakpoint",
            Spot::Variable(..) => "System.Management.Automation.VariableBreakpoint",
        }
        .into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Management.Automation.Breakpoint".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        let own: &[&str] = match self.0.spot {
            Spot::Line(..) => &["Column", "Line"],
            Spot::Command(_) => &["Command"],
            Spot::Variable(..) => &["AccessMode", "Variable"],
        };
        own.iter().chain(&["Action", "Enabled", "HitCount", "Id", "Script"]).map(|x| Rc::from(*x)).collect()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let b = &self.0;
        Some(match (n.to_ascii_lowercase().as_str(), &b.spot) {
            ("id", _) => Value::Int(b.id),
            ("enabled", _) => Value::Bool(b.enabled.get()),
            ("hitcount", _) => Value::Int(b.hits.get()),
            ("script", _) => Value::opt_str(b.script.as_deref()),
            ("action", _) => b.action.clone().map_or(Value::Null, Value::Block),
            ("line", Spot::Line(l, _)) => Value::Int(*l as i32),
            ("column", Spot::Line(_, c)) => Value::Int(*c as i32),
            ("command", Spot::Command(c)) => Value::Str(c.clone()),
            ("variable", Spot::Variable(v, ..)) => Value::Str(v.clone()),
            ("accessmode", Spot::Variable(_, r, w)) => enum_value("System.Management.Automation.VariableAccessMode", if *r && *w { "ReadWrite" } else if *r { "Read" } else { "Write" }),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        let b = &self.0;
        let s = b.script.as_deref();
        match &b.spot {
            Spot::Line(l, 0) => format!("Line breakpoint on '{}:{l}'", s.unwrap_or("")),
            Spot::Line(l, c) => format!("Line breakpoint on '{}:{l}, {c}'", s.unwrap_or("")),
            Spot::Command(c) => s.map_or(format!("Command breakpoint on '{c}'"), |s| format!("Command breakpoint on '{s}:{c}'")),
            Spot::Variable(v, r, w) => {
                let m = if *r && *w { "ReadWrite" } else if *r { "Read" } else { "Write" };
                s.map_or(format!("Variable breakpoint on '${v}' ({m} access)"), |s| format!("Variable breakpoint on '{s}:${v}' ({m} access)"))
            }
        }
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        o.as_any().downcast_ref::<BpObj>().is_some_and(|x| x.0.id == self.0.id)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Step {
    #[default]
    Run,
    Into,
    /// Stop when at most this many frames are left.
    Over(usize),
}

#[derive(Default)]
struct Debugger {
    points: RefCell<Vec<Rc<Bp>>>,
    next: Cell<i32>,
    step: Cell<Step>,
    /// `Set-PSDebug -Step` asks before every line.
    ask: Cell<bool>,
    greeted: Cell<bool>,
    /// The debugger was left with `detach`.
    off: Cell<bool>,
    last: RefCell<String>,
    listed: Cell<usize>,
}

fn table(sh: &mut Shell) -> Rc<Debugger> {
    sh.ext.get::<Debugger>("debugger")
}

/// Turns the reports of the engine on or off.
pub fn update(sh: &mut Shell) {
    let d = table(sh);
    let on = sh.state.debug_trace > 0 || d.step.get() != Step::Run || d.points.borrow().iter().any(|p| p.enabled.get());
    sh.state.debug_on = on;
    sh.tracing = on || sh.state.events_on;
}

fn set_breakpoint(cx: &mut Cx) -> R<()> {
    let action = match cx.args.get("Action") {
        Some(Value::Block(b)) => Some(b.clone()),
        _ => None,
    };
    let mut scripts: Vec<Option<Rc<str>>> = Vec::new();
    for s in cx.args.strs("Script") {
        let l = match cx.sh.expand_path(&s, false, true) {
            Ok(l) => l,
            Err(Flow::Throw(_)) => vec![],
            Err(e) => return Err(e),
        };
        let l: Vec<Rc<str>> = l.iter().map(|p| cx.sh.resolve_fs_path(&p.path).into()).filter(|p: &Rc<str>| std::path::Path::new(&**p).is_file()).collect();
        if l.is_empty() {
            let p = cx.sh.resolve_fs_path(&s);
            if cx.args.has("Line") || !Wildcard::has_wildcards(&s) {
                cx.err("System.ArgumentException", format!("Cannot find path '{p}' because it does not exist."), "NewPSBreakpoint:FileDoesNotExist", "InvalidArgument", Value::Null)?;
            }
            continue;
        }
        for p in l {
            if !p.to_ascii_lowercase().ends_with(".ps1") && !p.to_ascii_lowercase().ends_with(".psm1") {
                cx.err("System.ArgumentException", format!("Cannot set a breakpoint on file '{p}'; only *.ps1 and *.psm1 files are valid."), "NewPSBreakpoint:WrongFileType", "InvalidArgument", Value::Null)?;
                continue;
            }
            scripts.push(Some(p));
        }
    }
    if scripts.is_empty() {
        if cx.args.has("Script") {
            return Ok(());
        }
        scripts.push(None);
    }
    let mode = cx.args.get("Mode").map(|m| m.to_string_lossy()).unwrap_or_else(|| "Write".into());
    let column = cx.int("Column").unwrap_or(0) as u32;
    let mut spots: Vec<Box<dyn Fn() -> Spot>> = Vec::new();
    for l in cx.args.vec("Line") {
        let l = l.as_i64().unwrap_or(0);
        if l < 1 {
            cx.err("System.ArgumentException", "The line number must be at least 1.", "NewPSBreakpoint:LineLessThanOne", "InvalidArgument", Value::Null)?;
            continue;
        }
        spots.push(Box::new(move || Spot::Line(l as u32, column)));
    }
    for c in cx.args.strs("Command") {
        spots.push(Box::new(move || Spot::Command(c.clone())));
    }
    for v in cx.args.strs("Variable") {
        let v: Rc<str> = v.trim_start_matches('$').into();
        let (r, w) = (mode != "Write", mode != "Read");
        spots.push(Box::new(move || Spot::Variable(v.clone(), r, w)));
    }
    let d = table(cx.sh);
    for s in &scripts {
        for spot in &spots {
            let id = d.next.get() + 1;
            d.next.set(id);
            let b = Rc::new(Bp { id, script: s.clone(), spot: spot(), action: action.clone(), enabled: Cell::new(true), hits: Cell::new(0), bound: Cell::new(None) });
            d.points.borrow_mut().push(b.clone());
            cx.write(Value::native(BpObj(b)))?;
        }
    }
    update(cx.sh);
    Ok(())
}

fn get_breakpoint(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let mut l = table(cx.sh).points.borrow().clone();
    // Numbers from the pipeline are ids, everything else names scripts.
    let (ids, names): (Vec<Value>, Vec<Value>) = items.into_iter().partition(|v| v.is_number());
    let ids: Vec<i64> = ids.into_iter().chain(cx.args.vec("Id")).filter_map(|v| v.as_i64()).collect();
    if !ids.is_empty() {
        l.retain(|b| ids.contains(&(b.id as i64)));
    }
    let scripts: Vec<Rc<str>> = cx.args.strs("Script").into_iter().chain(names.iter().map(|v| v.to_str())).collect();
    if !scripts.is_empty() {
        let full: Vec<String> = scripts.iter().map(|s| cx.sh.resolve_fs_path(s)).collect();
        l.retain(|b| b.script.as_deref().is_some_and(|s| full.iter().any(|f| Wildcard::new(f, true).is_match(s))));
    }
    let cmds = cx.args.strs("Command");
    if !cmds.is_empty() {
        l.retain(|b| matches!(&b.spot, Spot::Command(c) if cmds.iter().any(|x| Wildcard::new(x, true).is_match(c))));
    }
    let vars = cx.args.strs("Variable");
    if !vars.is_empty() {
        l.retain(|b| matches!(&b.spot, Spot::Variable(c, ..) if vars.iter().any(|x| Wildcard::new(x, true).is_match(c))));
    }
    let types: Vec<String> = cx.args.vec("Type").iter().map(|t| t.to_string_lossy()).collect();
    if !types.is_empty() {
        l.retain(|b| types.iter().any(|t| matches!((&b.spot, t.as_str()), (Spot::Line(..), "Line") | (Spot::Command(_), "Command") | (Spot::Variable(..), "Variable"))));
    }
    l.into_iter().try_for_each(|b| cx.write(Value::native(BpObj(b))))
}

/// Breakpoints given by id or as objects.
fn chosen(cx: &mut Cx, items: Vec<Value>) -> R<Vec<Rc<Bp>>> {
    let d = table(cx.sh);
    let mut o = Vec::new();
    for v in items.into_iter().chain(cx.args.vec("Breakpoint")).chain(cx.args.vec("Id")) {
        if let Some(b) = v.as_native::<BpObj>() {
            o.push(b.0.clone());
            continue;
        }
        let hit = d.points.borrow().iter().find(|b| Some(b.id as i64) == v.as_i64()).cloned();
        match hit {
            Some(b) => o.push(b),
            None => cx.err("System.ArgumentException", format!("There is no breakpoint with ID '{}'.", v.to_string_lossy()), "PSBreakpoint:BreakpointIdNotFound", "InvalidArgument", Value::Null)?,
        }
    }
    Ok(o)
}

fn remove_breakpoint(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    for b in chosen(cx, items)? {
        if cx.should_process(&BpObj(b.clone()).to_str(), "Remove-PSBreakpoint")? {
            table(cx.sh).points.borrow_mut().retain(|x| x.id != b.id);
        }
    }
    update(cx.sh);
    Ok(())
}

fn switch(cx: &mut Cx, items: Vec<Value>, on: bool) -> R<()> {
    let verb = if on { "Enable-PSBreakpoint" } else { "Disable-PSBreakpoint" };
    for b in chosen(cx, items)? {
        if cx.should_process(&BpObj(b.clone()).to_str(), verb)? {
            b.enabled.set(on);
            if cx.switch("PassThru") {
                cx.write(Value::native(BpObj(b)))?;
            }
        }
    }
    update(cx.sh);
    Ok(())
}

// ---- events of the engine --------------------------------------------------------------------

fn trace(sh: &mut Shell, msg: &str) {
    sh.host.write_message(5, msg);
}

/// `   3+ before >>>> after`
fn trace_line(sh: &mut Shell, off: u32) {
    let (l, c) = sh.src.line_col(off);
    let t = sh.src.line_text(l).trim_end().to_string();
    let i = t.char_indices().nth(c - 1).map_or(t.len(), |x| x.0);
    trace(sh, &format!("{l:4}+ {} >>>> {}\n", &t[..i], &t[i..]));
}

fn event(sh: &mut Shell, e: DebugEvent) -> R<()> {
    let level = sh.state.debug_trace;
    let d = table(sh);
    match e {
        DebugEvent::Statement(span) => {
            if level > 0 {
                trace_line(sh, span.0);
                if d.ask.get() && !confirm(sh, &d, span.0)? {
                    return Err(Flow::Interrupt);
                }
            }
            let hits = statement_hits(sh, &d, span);
            let stop = match d.step.get() {
                Step::Run => false,
                Step::Into => true,
                Step::Over(n) => sh.frames.len() <= n,
            };
            reached(sh, &d, hits, stop, span)
        }
        DebugEvent::Enter | DebugEvent::Leave if level > 0 => {
            let Some(f) = sh.frames.last().cloned() else { return Ok(()) };
            let (a, b) = f.block.ast.span;
            // Only blocks with braces of their own have such lines.
            let braces = sh.src.text.get(a as usize..).is_some_and(|t| t.starts_with('{')) && b > a;
            let enter = matches!(e, DebugEvent::Enter);
            if braces && !f.is_script {
                trace_line(sh, if enter { a } else { b - 1 });
            }
            if enter && level > 1 && !f.name.starts_with('<') && !f.name.is_empty() {
                let file = sh.src.file.clone();
                let what = if f.is_script { "script" } else { "function" };
                trace(sh, &match file {
                    Some(p) if !f.is_script => format!("    ! CALL {what} '{}'  (defined in file '{p}')", f.name),
                    _ => format!("    ! CALL {what} '{}'", f.name),
                });
            }
            Ok(())
        }
        DebugEvent::Enter | DebugEvent::Leave => Ok(()),
        DebugEvent::Command(written, name) => {
            let hits = hits(sh, &d, |b| matches!(&b.spot, Spot::Command(c) if { let w = Wildcard::new(c, true); w.is_match(written) || w.is_match(name) }));
            let span = sh.span;
            reached(sh, &d, hits, false, span)
        }
        DebugEvent::Set(name, v) => {
            if level > 1 {
                let mut t = sh.to_str(v).map(|s| s.to_string()).unwrap_or_default();
                let max = 60usize.saturating_sub(name.chars().count());
                if t.chars().count() > max {
                    t = t.chars().take(max).collect::<String>() + "…";
                }
                trace(sh, &format!("    ! SET ${name} = '{t}'."));
            }
            let hits = hits(sh, &d, |b| matches!(&b.spot, Spot::Variable(n, _, true) if n.eq_ignore_ascii_case(name)));
            let span = sh.span;
            reached(sh, &d, hits, false, span)
        }
    }
}

/// Enabled breakpoints of this file that match.
fn hits(sh: &Shell, d: &Debugger, f: impl Fn(&Bp) -> bool) -> Vec<Rc<Bp>> {
    let file = sh.src.file.clone();
    d.points.borrow().iter().filter(|b| b.enabled.get() && b.script.as_deref().is_none_or(|s| file.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(s))) && f(b)).cloned().collect()
}

fn statement_hits(sh: &Shell, d: &Debugger, span: (u32, u32)) -> Vec<Rc<Bp>> {
    let at = sh.src.line_col(span.0);
    hits(sh, d, |b| match &b.spot {
        Spot::Line(l, c) => {
            if *l as usize != at.0 || *c > 0 && *c as usize != at.1 {
                return false;
            }
            // Without a column the first statement of the line counts.
            if *c == 0 && b.bound.get().is_none_or(|x| x > span.0) {
                b.bound.set(Some(span.0));
            }
            *c > 0 || b.bound.get() == Some(span.0)
        }
        Spot::Variable(n, true, _) => reads(sh.src.slice(span), n),
        _ => false,
    })
}

/// Whether a statement reads `$name` somewhere.
fn reads(text: &str, name: &str) -> bool {
    let low = text.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = low[from..].find(&name) {
        let a = from + i;
        let b = a + name.len();
        from = b;
        let before = &low[..a];
        if !(before.ends_with('$') || before.ends_with("${") || before.ends_with(':')) || low[b..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let rest = low[b..].trim_start_matches('}').trim_start();
        // A plain assignment only writes.
        if rest.starts_with('=') {
            continue;
        }
        return true;
    }
    false
}

/// Runs the actions of the breakpoints and opens the prompt if one asks for it.
fn reached(sh: &mut Shell, d: &Rc<Debugger>, hits: Vec<Rc<Bp>>, mut stop: bool, span: (u32, u32)) -> R<()> {
    let mut shown = Vec::new();
    for b in hits {
        b.hits.set(b.hits.get() + 1);
        match &b.action {
            Some(a) => {
                let old = sh.scope.get(sh.syms.under);
                sh.scope.put(sh.syms.under, Value::native(BpObj(b.clone())));
                let r = sh.invoke_block(a, vec![], None, &mut NullSink);
                sh.scope.put(sh.syms.under, old.unwrap_or(Value::Null));
                match r {
                    // `break` in an action opens the prompt.
                    Err(Flow::Break(_)) => {
                        shown.push(b.clone());
                        stop = true;
                    }
                    Err(Flow::Throw(e)) => sh.report_error(&e),
                    Err(Flow::Continue(_) | Flow::Return) | Ok(()) => {}
                    Err(e) => return Err(e),
                }
            }
            None => {
                shown.push(b.clone());
                stop = true;
            }
        }
    }
    if stop && !d.off.get() { prompt(sh, d, &shown, span) } else { Ok(()) }
}

/// Asks before a line runs (`Set-PSDebug -Step`).
fn confirm(sh: &mut Shell, d: &Debugger, off: u32) -> R<bool> {
    let (l, _) = sh.src.line_col(off);
    let t = format!("{l:4}+ {}", sh.src.line_text(l).trim());
    Ok(match sh.host.choice("Continue with this operation?", &t, &["&Yes", "Yes to &All", "&No", "No to A&ll"], 0) {
        1 => {
            d.ask.set(false);
            true
        }
        2 | 3 => false,
        _ => true,
    })
}

// ---- the prompt -----------------------------------------------------------------------------------

const HELP: &str = "
 s, stepInto         Run one step, entering functions and scripts
 v, stepOver         Run one step, passing over functions and scripts
 o, stepOut          Run until the current function or script ends

 c, continue         Go on until the next breakpoint
 q, quit             Stop the script
 d, detach           Go on and leave the debugger

 k, Get-PSCallStack  Show the call stack

 l, list             List the source around the current line
                     \"list <m>\" starts at line <m>,
                     \"list <m> <n>\" shows <n> lines from line <m>

 <enter>             Repeat the last stepInto, stepOver or list command

 ?, h                Show this help

Anything else runs as a command in the current scope.
";

fn prompt(sh: &mut Shell, d: &Rc<Debugger>, hit: &[Rc<Bp>], span: (u32, u32)) -> R<()> {
    d.step.set(Step::Run);
    if sh.host.noninteractive {
        return Ok(());
    }
    if !d.greeted.replace(true) {
        sh.host.write_line("Entering debug mode. Use h or ? for help. ");
        sh.host.write_line("");
    }
    for b in hit {
        sh.host.write_line(&format!("Hit {}", BpObj(b.clone()).to_str()));
        sh.host.write_line("");
    }
    let (line, column) = sh.src.line_col(span.0);
    let src = sh.src.clone();
    let text = src.line_text(line).trim_end().to_string();
    match src.file.as_deref() {
        Some(f) => sh.host.write_line(&format!("At {f}:{line} char:{column}")),
        None => sh.host.write_line(&format!("At line:{line} char:{column}")),
    }
    let len = src.slice(span).lines().next().unwrap_or("").trim_end().chars().count().max(1);
    sh.host.write_line(&format!("+ {text}"));
    sh.host.write_line(&format!("+ {}{}", " ".repeat(column - 1), "~".repeat(len)));
    d.listed.set(0);
    let depth = sh.frames.len();
    loop {
        let p = sh.block_text("prompt").unwrap_or_else(|| "PS> ".into());
        let p = p.strip_suffix("> ").map_or(p.clone(), |x| format!("{x}>> "));
        let Some(l) = sh.host.read_line(&format!("[DBG]: {p}")) else {
            sh.host.write_line("");
            return Ok(());
        };
        let mut l = l.trim().to_string();
        if l.is_empty() {
            l = d.last.borrow().clone();
            if l.is_empty() {
                continue;
            }
        }
        let low = l.to_ascii_lowercase();
        let repeat = |t: &str| *d.last.borrow_mut() = t.into();
        let mut words = low.split_whitespace();
        match words.next().unwrap_or("") {
            "s" | "stepinto" => {
                repeat("s");
                d.step.set(Step::Into);
            }
            "v" | "stepover" => {
                repeat("v");
                d.step.set(Step::Over(depth));
            }
            "o" | "stepout" => d.step.set(Step::Over(depth.saturating_sub(1))),
            "c" | "continue" => {}
            "d" | "detach" => d.off.set(true),
            "q" | "quit" => return Err(Flow::Interrupt),
            "h" | "?" => {
                sh.host.write_line(HELP);
                continue;
            }
            "l" | "list" if words.clone().all(|w| w.parse::<usize>().is_ok()) => {
                let n: Vec<usize> = words.filter_map(|w| w.parse().ok()).collect();
                let total = src.text.lines().count().max(1);
                let from = n.first().copied().unwrap_or(if d.listed.get() > 0 { d.listed.get() } else { line.saturating_sub(5).max(1) }).max(1);
                let to = (from + n.get(1).copied().unwrap_or(16)).min(total + 1);
                sh.host.write_line("");
                for i in from..to {
                    let mark = if i == line { '*' } else { ' ' };
                    sh.host.write_line(&format!("{i:5}:{mark} {}", src.line_text(i).trim_end()));
                }
                sh.host.write_line("");
                d.listed.set(if to > total { 1 } else { to });
                repeat("l");
                continue;
            }
            "k" | "get-pscallstack" if low == "k" || low == "get-pscallstack" => {
                let l = call_stack(sh, span);
                let mut out = HostSink::new(sh);
                for v in l {
                    rsh_core::pipeline::Sink::write(&mut out, sh, v)?;
                }
                out.finish(sh)?;
                continue;
            }
            _ => {
                let mut out = HostSink::new(sh);
                let r = sh.run_text(&l, None, &mut out);
                let _ = out.finish(sh);
                match r {
                    Err(Flow::Throw(e)) => sh.report_error(&e),
                    Err(Flow::Exit(n)) => return Err(Flow::Exit(n)),
                    _ => {}
                }
                // The command may have changed breakpoints.
                continue;
            }
        }
        update(sh);
        return Ok(());
    }
}

trait BlockText {
    fn block_text(&mut self, name: &str) -> Option<String>;
}
impl BlockText for Shell {
    /// Text a command returns.
    fn block_text(&mut self, name: &str) -> Option<String> {
        self.call_command(name, &[], None).ok().and_then(|v| v.first().map(|v| v.to_string_lossy())).filter(|s| !s.is_empty())
    }
}

fn wait_debugger(cx: &mut Cx) -> R<()> {
    let d = table(cx.sh);
    let span = cx.sh.cmd.span;
    let (step, on) = (d.step.get(), cx.sh.tracing);
    cx.sh.tracing = false;
    let r = prompt(cx.sh, &d, &[], span);
    cx.sh.tracing = on;
    if d.step.get() == Step::Run {
        d.step.set(if step == Step::Run { Step::Run } else { step });
    }
    update(cx.sh);
    r
}

fn set_debug(cx: &mut Cx) -> R<()> {
    let d = table(cx.sh);
    if cx.switch("Off") {
        cx.sh.state.debug_trace = 0;
        d.ask.set(false);
        cx.sh.global.strict.set(None);
        update(cx.sh);
        return Ok(());
    }
    if let Some(t) = cx.int("Trace") {
        if !(0..=2).contains(&t) {
            return throw("System.Management.Automation.ParameterBindingValidationException", format!("Cannot validate argument on parameter 'Trace'. The {t} argument is not in the range 0 to 2."), "ParameterArgumentValidationError", "InvalidData", Value::Null);
        }
        cx.sh.state.debug_trace = t as u8;
    }
    if cx.args.has("Step") {
        d.ask.set(cx.switch("Step"));
        if cx.switch("Step") && cx.sh.state.debug_trace == 0 {
            cx.sh.state.debug_trace = 1;
        }
    }
    if cx.args.has("Strict") {
        cx.sh.global.strict.set(cx.switch("Strict").then_some(1));
    }
    update(cx.sh);
    Ok(())
}

fn debug_runspace(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let _ = items;
    if runspaces(cx).is_empty() {
        return throw("System.Management.Automation.PSArgumentNullException", "No runspace was found.", "DebugRunspaceNoRunspaceFound", "InvalidOperation", Value::Null);
    }
    unsupported(cx, "the debugger works in the runspace of the prompt only. Set breakpoints inside the script of the other runspace.")
}

fn debug_job(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    if items.is_empty() && !cx.args.has("Job") {
        let (what, v) = match (cx.args.get("Id").cloned(), cx.args.get("Name").cloned(), cx.args.get("InstanceId").cloned()) {
            (Some(v), _, _) => ("id", v),
            (_, Some(v), _) => ("name", v),
            (_, _, Some(v)) => ("instance id", v),
            _ => return Ok(()),
        };
        let p = [("Id", "Id"), ("Name", "Name"), ("InstanceId", "InstanceId")].iter().find(|p| cx.args.has(p.0)).map(|p| p.1).unwrap_or("Id");
        let hit = cx.sh.call_command("Get-Job", &[(p, v.clone()), ("ErrorAction", Value::str("Ignore"))], None)?;
        if hit.is_empty() {
            return throw("System.Management.Automation.PSArgumentException", format!("Cannot find job with {what} {}.", v.to_string_lossy()), "DebugJobNotFound", "InvalidOperation", Value::Null);
        }
    }
    unsupported(cx, "the debugger works in the runspace of the prompt only. Set breakpoints inside the script of the job.")
}

// ---- trace sources ----------------------------------------------------------------------------------

const SOURCES: &[(&str, &str)] = &[
    ("CommandDiscovery", "How a name is resolved to a command."),
    ("CommandProcessor", "Commands on their way through the pipeline."),
    ("ConsoleHost", "The console program."),
    ("DisplayDataQuery", "The search for a view of an object."),
    ("ETS", "Members added to objects by type data."),
    ("FileSystemProvider", "Access to files and folders."),
    ("FormatFileLoading", "Loading of format files."),
    ("FormatViewBinding", "The choice of a view for an object."),
    ("LocationGlobber", "The expansion of wildcards in paths."),
    ("MemberResolution", "The choice of a member and its overload."),
    ("Modules", "The search for modules and their import."),
    ("MshSnapinLoadUnload", "Snap-ins, which this shell does not use."),
    ("ParameterBinderBase", "The conversion of arguments for a parameter."),
    ("ParameterBinderController", "The steps of the parameter binder."),
    ("ParameterBinding", "The binding of arguments to parameters."),
    ("PathResolution", "The resolution of paths."),
    ("PSDriveInfo", "Drives and their providers."),
    ("PSObject", "The members of wrapped objects."),
    ("RegistryProvider", "Access to the registry."),
    ("RunspaceInit", "The start of a runspace."),
    ("SessionState", "Variables, drives, functions and aliases."),
    ("TypeConversion", "The conversion of values to other types."),
    ("TypeMatch", "The comparison of type names."),
];

/// Options set with `Set-TraceSource`, by name.
#[derive(Default)]
struct Options(RefCell<Vec<(&'static str, Value)>>);

fn source(sh: &mut Shell, s: &(&'static str, &'static str)) -> Value {
    let t = sh.ext.get::<Options>("trace-sources");
    let o = t.0.borrow().iter().find(|x| x.0 == s.0).map(|x| x.1.clone()).unwrap_or_else(|| enum_value("System.Management.Automation.PSTraceSourceOptions", "None"));
    obj("System.Management.Automation.PSTraceSource", [
        ("Description", Value::str(s.1)),
        ("Name", Value::str(s.0)),
        ("Options", o),
        ("Listeners", Value::array(vec![Value::str("System.Diagnostics.DefaultTraceListener")])),
        ("Attributes", Value::hash(PsHash::table())),
        ("Switch", Value::str("System.Diagnostics.SourceSwitch")),
    ])
}

/// Sources whose name matches; unknown plain names are errors.
fn sources(cx: &mut Cx, items: Vec<Value>) -> R<Vec<(&'static str, &'static str)>> {
    let names: Vec<Rc<str>> = if items.is_empty() { cx.args.strs("Name") } else { items.iter().map(|v| v.to_str()).collect() };
    if names.is_empty() {
        return Ok(SOURCES.to_vec());
    }
    let mut o = Vec::new();
    for n in names {
        let w = Wildcard::new(&n, true);
        let k = o.len();
        o.extend(SOURCES.iter().filter(|s| w.is_match(s.0)));
        if o.len() == k && !Wildcard::has_wildcards(&n) {
            cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find a trace source with the name '{n}'."), "TraceSourceNotFound", "ObjectNotFound", Value::Str(n))?;
        }
    }
    Ok(o)
}

fn get_source(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    for s in sources(cx, items)? {
        let v = source(cx.sh, &s);
        cx.write(v)?;
    }
    Ok(())
}

fn set_source(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let opt = cx.args.get("Option").cloned();
    for s in sources(cx, items)? {
        if let Some(o) = &opt {
            let t = cx.sh.ext.get::<Options>("trace-sources");
            let mut l = t.0.borrow_mut();
            l.retain(|x| x.0 != s.0);
            l.push((s.0, o.clone()));
        }
        if cx.switch("PassThru") {
            let v = source(cx.sh, &s);
            cx.write(v)?;
        }
    }
    Ok(())
}

/// Runs the command. The engine has no trace points, so no trace is written.
fn trace_command(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    if let Some(f) = cx.str("FilePath") {
        let p = cx.sh.resolve_fs_path(&f);
        crate::variables::write_file(&p, b"", false, cx.switch("Force"))?;
    }
    cx.sh.verbose("This engine writes no trace output; the command runs as usual.")?;
    let input = cx.piped.then_some(items);
    if let Some(Value::Block(b)) = cx.args.get("Expression").cloned() {
        return cx.sh.invoke_block(&b, vec![], input, cx.out);
    }
    let name = cx.str("Command").unwrap_or_default();
    // `-Name value` pairs in the argument list are parameters.
    let mut args = Vec::new();
    let mut l = cx.args.vec("ArgumentList").into_iter().chain(std::mem::take(&mut cx.args.rest)).peekable();
    while let Some(a) = l.next() {
        match &a {
            Value::Str(s) if s.starts_with('-') && s.len() > 1 && s[1..].starts_with(|c: char| c.is_alphabetic()) => {
                let v = l.next_if(|n| !matches!(n, Value::Str(s) if s.starts_with('-')));
                args.push(rsh_core::binder::Arg::Named { name: s[1..].into(), value: v });
            }
            _ => args.push(rsh_core::binder::Arg::Pos(a)),
        }
    }
    cx.sh.invoke_command(&name, args, input, cx.out)
}
