//! Entry point: command line, interpreter thread, Ctrl+C.

mod cli;
mod interactive;
mod run;

fn main() {
    // The interpreter recurses once per nested call, so it gets a large
    // stack. Only touched pages use memory.
    let t = std::thread::Builder::new().name("shell".into()).stack_size(256 << 20).spawn(run::main).expect("cannot start the interpreter thread");
    let code = t.join().unwrap_or(-1);
    rsh_core::host::flush();
    std::process::exit(code);
}
