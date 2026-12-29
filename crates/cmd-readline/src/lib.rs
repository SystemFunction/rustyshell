//! The interactive side of the shell: line editor, tab completion and the
//! commands of the PSReadLine module.

#[cfg(windows)]
pub mod console;
pub mod editor;
pub mod funcs;
pub mod history;
pub mod keys;
pub mod lex;
pub mod render;
mod cmds;
pub mod complete;
mod infer;
mod scan;
pub mod shell;
mod tables;
pub mod term;
mod ui;
mod vi;

pub use cmds::{host_line, register};

#[cfg(test)]
mod comptests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vscreen;
