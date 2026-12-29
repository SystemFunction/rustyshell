//! RustyShell commands of Microsoft.PowerShell.Utility: data formats, text and dates.

use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry;
use rsh_core::value::{Value, R};
use std::rc::Rc;

mod clixml;
mod csv;
mod datafile;
mod date;
mod dpapi;
mod files;
mod geterror;
mod hash;
mod html;
mod json;
mod markdown;
mod mdcmds;
mod random;
mod schema;
mod sddl;
mod search;
mod small;
mod xml;
mod xmlcmds;
mod xmlobj;
mod xmlwrite;
mod xpath;

/// Adds a family of commands to the session.
fn add(sh: &mut Shell, list: &[(&'static str, CmdletEntry)]) {
    for (n, e) in list {
        sh.cmdlets.insert(n, *e);
    }
}

/// Message of an operating system error without its number.
fn os_text(e: &std::io::Error) -> String {
    let t = e.to_string();
    t.rsplit_once(" (os error").map_or(t.clone(), |x| x.0.trim_end().to_string())
}

/// What `.ToString()` returns under the current culture; nothing for null.
fn net_text(sh: &mut Shell, v: &Value) -> R<Option<Rc<str>>> {
    Ok(Some(match v {
        Value::Null | Value::Empty => return Ok(None),
        Value::Str(s) => s.clone(),
        Value::Double(_) | Value::Single(_) | Value::Decimal(_) | Value::Date(_) => match rsh_core::fmtstr::format_value(v, "", &rsh_core::culture::current()) {
            Some(Ok(t)) => t.into(),
            _ => v.to_str(),
        },
        Value::Array(_) | Value::Hash(_) => v.type_name(),
        Value::Native(n) => n.0.obj.cell_text().map_or_else(|| v.to_str(), Rc::from),
        _ => sh.to_str(v)?,
    }))
}

pub fn register(sh: &mut Shell) {
    xmlobj::register(sh);
    xmlcmds::register(sh);
    clixml::register(sh);
    json::register(sh);
    csv::register(sh);
    html::register(sh);
    datafile::register(sh);
    date::register(sh);
    random::register(sh);
    search::register(sh);
    hash::register(sh);
    hash::dump::register(sh);
    small::register(sh);
    sddl::register(sh);
    mdcmds::register(sh);
    geterror::register(sh);
}
