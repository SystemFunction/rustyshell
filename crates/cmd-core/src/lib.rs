//! Commands of `Microsoft.PowerShell.Core` and the object pipeline.

mod addtype;
mod clixml;
mod commands;
mod debug;
mod events;
mod formatdata;
mod functions;
mod help;
mod jobs;
mod modules;
mod objects;
mod output;
mod remoting;
mod runspace;
mod settings;
mod sync;
mod transcript;
mod typedata;
mod variables;

pub use events::idle;
pub use settings::{Completer, Completers};
pub use transcript::invocation_header;

use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry;

/// Adds a family of commands to the session.
pub fn add(sh: &mut Shell, list: &[(&'static str, CmdletEntry)]) {
    for (n, e) in list {
        sh.cmdlets.insert(n, *e);
    }
}

pub fn register(sh: &mut Shell) {
    objects::register(sh);
    output::register(sh);
    jobs::register(sh);
    variables::register(sh);
    functions::register(sh);
    help::register(sh);
    commands::register(sh);
    modules::register(sh);
    sync::register(sh);
    runspace::register(sh);
    settings::register(sh);
    clixml::register(sh);
    remoting::register(sh);
    debug::register(sh);
    events::register(sh);
    addtype::register(sh);
    transcript::register(sh);
    typedata::register(sh);
    formatdata::register(sh);
}

/// The session ends: runs the actions of `PowerShell.Exiting` and closes the
/// transcripts.
pub fn exiting(sh: &mut Shell) -> rsh_core::value::R<()> {
    let r = events::exiting(sh);
    transcript::stop_all(sh);
    r
}
