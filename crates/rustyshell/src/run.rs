//! Runs the shell in the mode chosen on the command line.

use crate::cli::{self, Mode, Options};
use crate::interactive;
use rsh_core::binder::Arg;
use rsh_core::format::HostSink;
use rsh_core::interp::{Shell, INTERRUPT};
use rsh_core::value::{Flow, Value, R};
use std::io::IsTerminal;
use std::sync::atomic::Ordering;

pub fn main() -> i32 {
    let opts = match cli::parse(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n\n{}", cli::HELP);
            return 64;
        }
    };
    match opts.mode {
        Mode::Version => {
            println!("RustyShell {} (PowerShell {}.{} language)", rsh_core::VERSION, rsh_core::PS_VERSION.0, rsh_core::PS_VERSION.1);
            return 0;
        }
        Mode::Help => {
            println!("{}", cli::HELP);
            return 0;
        }
        _ => {}
    }
    install_ctrl_c();
    // The policy of the process lives in this variable; children inherit it.
    match opts.execution_policy {
        Some("Undefined") => std::env::remove_var("PSExecutionPolicyPreference"),
        Some(p) => std::env::set_var("PSExecutionPolicyPreference", p),
        None => {}
    }
    let mut sh = session();
    run(&mut sh, opts)
}

/// A session with every command. Jobs call this on their own thread.
fn session() -> Shell {
    let mut sh = Shell::new();
    sh.ext.factory = Some(session);
    rsh_cmd_core::register(&mut sh);
    rsh_cmd_utility::register(&mut sh);
    rsh_cmd_management::register(&mut sh);
    rsh_cmd_net::register(&mut sh);
    rsh_cmd_windows::register(&mut sh);
    rsh_cmd_readline::register(&mut sh);
    sh
}

fn run(sh: &mut Shell, o: Options) -> i32 {
    sh.host.noninteractive = o.non_interactive;
    let session = o.no_exit || matches!(o.mode, Mode::Interactive);
    sh.host.interactive = !o.non_interactive;
    sh.state.is_login = o.login;
    if let Some(d) = &o.working_directory {
        match sh.expand_path(d, true, true) {
            Ok(l) => {
                sh.set_location(&l[0]);
            }
            Err(e) => {
                guard(sh, |_, _| Err(e));
            }
        }
    }
    let title = if session { interactive::title(sh) } else { None };
    let code = start(sh, o, session);
    if let Some(t) = title {
        sh.host.set_title(&t);
    }
    guard(sh, |sh, _| rsh_cmd_core::exiting(sh));
    rsh_core::host::flush();
    code
}

fn start(sh: &mut Shell, o: Options, session: bool) -> i32 {
    // Commands after `-Command` keep the output of a session clean.
    if session && matches!(o.mode, Mode::Interactive | Mode::File(..)) && !o.no_logo {
        interactive::banner(sh);
    }
    if !o.no_profile {
        if let Some(n) = interactive::profiles(sh, session) {
            return n;
        }
    }
    let r = match o.mode {
        Mode::Command(c) => {
            if !session && c.to_ascii_lowercase().contains("$input") && !std::io::stdin().is_terminal() {
                let t = rsh_core::encoding::decode_native(&rsh_core::host::read_all_stdin());
                sh.global.put(sh.syms.input, Value::array(t.lines().map(Value::str).collect()));
            }
            outcome(sh, |sh, out| sh.run_text(&c, None, out))
        }
        Mode::CommandWithArgs(c, args) => outcome(sh, |sh, out| {
            let v = Value::array(args.into_iter().map(Value::string).collect());
            sh.global.put(sh.syms.args, v);
            sh.run_text(&c, None, out)
        }),
        Mode::File(f, args) => match run_script(sh, &f, args) {
            Ok(Outcome::Exit(n)) if !session => return n,
            // `exit` ends the script, not the session around it.
            Ok(Outcome::Exit(_)) => Outcome::Done,
            Ok(r) => r,
            Err(n) => return n,
        },
        Mode::Stdin => {
            let t = rsh_core::encoding::decode_auto(&rsh_core::host::read_all_stdin());
            outcome(sh, |sh, out| sh.run_text(&t, None, out))
        }
        _ => Outcome::Done,
    };
    match r {
        Outcome::Exit(n) => n,
        _ if session => interactive::repl(sh),
        r => r.code(),
    }
}

/// `Err` with an exit code when there is no such script.
fn run_script(sh: &mut Shell, f: &str, args: Vec<String>) -> Result<Outcome, i32> {
    let mut p = sh.resolve_fs_path(f);
    if !std::path::Path::new(&p).is_file() {
        let alt = format!("{p}.ps1");
        if std::path::Path::new(&alt).is_file() {
            p = alt;
        } else {
            sh.host.write_error(&format!("The argument '{f}' is not recognized as the name of a script file. Check the spelling of the name, or if a path was included, verify that the path is correct and try again."));
            return Err(64);
        }
    }
    let args = script_args(args);
    let mut ended = false;
    let r = outcome(sh, |sh, out| {
        // The script shares the global scope, as if it were dot-sourced.
        let r = sh.run_file(&p, args, true, out);
        ended = r.is_ok();
        r
    });
    if let Some(c) = sh.state.script_exit.take() {
        return Ok(Outcome::Exit(c));
    }
    // Only `exit` and errors that end the script set the exit code.
    Ok(match r {
        Outcome::Failed if ended => Outcome::Done,
        r => r,
    })
}

/// `-Name value` pairs keep their meaning; everything else is a string.
fn script_args(args: Vec<String>) -> Vec<Arg> {
    let mut o = Vec::new();
    for a in args {
        let named = a.strip_prefix('-').filter(|n| n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'));
        match named {
            Some(n) => match n.split_once(':') {
                Some((k, v)) => {
                    let v = match v.to_ascii_lowercase().as_str() {
                        "$true" | "true" => Value::Bool(true),
                        "$false" | "false" => Value::Bool(false),
                        _ => Value::str(v),
                    };
                    o.push(Arg::Named { name: k.into(), value: Some(v) });
                }
                None => o.push(Arg::Named { name: n.into(), value: None }),
            },
            None => o.push(Arg::Pos(Value::string(a))),
        }
    }
    o
}

/// How a command ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Done,
    Failed,
    /// Ctrl+C
    Stopped,
    Exit(i32),
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Outcome::Done => 0,
            Outcome::Failed => 1,
            Outcome::Stopped => 130,
            Outcome::Exit(n) => n,
        }
    }
}

/// Runs something with output to the console. Errors are shown. Panics
/// inside the engine end the command, not the shell.
pub fn outcome(sh: &mut Shell, f: impl FnOnce(&mut Shell, &mut HostSink) -> R<()>) -> Outcome {
    INTERRUPT.store(false, Ordering::Relaxed);
    let mut out = HostSink::new(sh);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let r = f(sh, &mut out);
        let r2 = out.finish(sh);
        r.and(r2)
    }));
    match r {
        Ok(Ok(())) | Ok(Err(Flow::Return | Flow::Break(_) | Flow::Continue(_) | Flow::StopPipeline(_))) => {
            if sh.last_ok { Outcome::Done } else { Outcome::Failed }
        }
        Ok(Err(Flow::Exit(n))) => Outcome::Exit(n),
        Ok(Err(Flow::Interrupt)) => {
            sh.reset();
            INTERRUPT.store(false, Ordering::Relaxed);
            Outcome::Stopped
        }
        Ok(Err(Flow::Throw(e))) => {
            sh.report_error(&e);
            sh.reset();
            Outcome::Failed
        }
        Err(_) => {
            sh.reset();
            sh.host.write_error("An internal error ended the command. The session goes on.");
            Outcome::Failed
        }
    }
}

/// Like `outcome`, as an exit code.
fn guard(sh: &mut Shell, f: impl FnOnce(&mut Shell, &mut HostSink) -> R<()>) -> i32 {
    outcome(sh, f).code()
}

#[cfg(windows)]
fn install_ctrl_c() {
    use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT};
    unsafe extern "system" fn handler(e: u32) -> i32 {
        if e == CTRL_C_EVENT || e == CTRL_BREAK_EVENT {
            INTERRUPT.store(true, Ordering::Relaxed);
            return 1;
        }
        0
    }
    unsafe {
        // A parent that ignores Ctrl+C hands that on to its children.
        SetConsoleCtrlHandler(None, 0);
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}
#[cfg(not(windows))]
fn install_ctrl_c() {}
