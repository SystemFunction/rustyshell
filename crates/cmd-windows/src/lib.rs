//! RustyShell commands for Windows: CIM, event logs, counters and certificates.

use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry;

#[cfg(windows)]
pub mod certs;
#[cfg(windows)]
pub mod cim;
#[cfg(windows)]
pub mod com;
#[cfg(windows)]
pub mod compinfo;
#[cfg(windows)]
pub mod counter;
#[cfg(windows)]
pub mod events;
#[cfg(windows)]
pub mod evt;
#[cfg(windows)]
pub mod psdiag;
#[cfg(windows)]
pub mod sid;
#[cfg(windows)]
pub mod wmi;
#[cfg(windows)]
pub mod wmiaccel;
#[cfg(windows)]
pub mod wsdrive;
#[cfg(windows)]
pub mod wsman;
#[cfg(windows)]
pub mod x509;

/// Adds a family of commands to the session.
#[allow(dead_code)]
fn add(sh: &mut Shell, list: &[(&'static str, CmdletEntry)]) {
    for (n, e) in list {
        sh.cmdlets.insert(n, *e);
    }
}

pub fn register(sh: &mut Shell) {
    #[cfg(windows)]
    {
        com::register(sh);
        sh.ext.statics.push(std::rc::Rc::new(wmi::statics));
        sh.ext.constructors.push(std::rc::Rc::new(wmi::construct));
        sh.ext.statics.push(std::rc::Rc::new(wmiaccel::statics));
        sh.ext.constructors.push(std::rc::Rc::new(wmiaccel::construct));
        sh.ext.statics.push(std::rc::Rc::new(sid::statics));
        sh.ext.constructors.push(std::rc::Rc::new(sid::construct));
        add(sh, cim::COMMANDS);
        add(sh, compinfo::COMMANDS);
        sh.ext.constructors.push(std::rc::Rc::new(events::construct));
        add(sh, events::COMMANDS);
        add(sh, counter::COMMANDS);
        certs::register(sh);
        wsman::register(sh);
        wsdrive::register(sh);
        add(sh, psdiag::COMMANDS);
        sh.ext.statics.push(std::rc::Rc::new(x509::statics));
        sh.ext.constructors.push(std::rc::Rc::new(x509::construct));
        x509::views();
    }
    #[cfg(not(windows))]
    let _ = sh;
}
