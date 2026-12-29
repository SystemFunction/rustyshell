//! Web, mail, archive, security and package commands.

#[cfg(windows)]
mod acl;
mod archive;
mod auth;
#[cfg(windows)]
mod cert;
#[cfg(windows)]
mod cms;
mod cookies;
mod der;
mod gallery;
mod html;
mod http;
mod json;
mod mail;
mod message;
mod netobj;
mod ping;
mod secure;
#[cfg(windows)]
mod sign;
mod sock;
mod web;
mod xml;
mod zip;

use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry;
use rsh_core::value::{Value, R};
use std::rc::Rc;

/// Adds a family of commands to the session.
fn add(sh: &mut Shell, list: &[(&'static str, CmdletEntry)]) {
    for (n, e) in list {
        sh.cmdlets.insert(n, *e);
    }
}

fn construct(sh: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    let r = web::construct(ty, a).or_else(|| cookies::construct(ty, a)).map(Ok).or_else(|| message::content_ctor(sh, ty, a));
    #[cfg(windows)]
    let r = r.or_else(|| cert::construct(sh, ty, a)).or_else(|| acl::construct(sh, ty, a)).or_else(|| cms::construct(sh, ty, a));
    r.or_else(|| netobj::construct(sh, ty, a)).or_else(|| ping::construct(sh, ty, a)).or_else(|| archive::construct(sh, ty, a))
}

pub fn register(sh: &mut Shell) {
    web::register(sh);
    secure::register(sh);
    netobj::register(sh);
    ping::register(sh);
    archive::register(sh);
    mail::register(sh);
    gallery::register(sh);
    #[cfg(windows)]
    {
        cert::register(sh);
        sign::register(sh);
        acl::register(sh);
        cms::register(sh);
    }
    sh.ext.constructors.push(Rc::new(construct));
}
