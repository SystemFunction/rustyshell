//! PSResourceGet, PowerShellGet and PackageManagement.

mod clixml;
mod feed;
mod install;
mod legacy;
mod manifest;
mod nupkg;
mod repo;
mod res;
mod script;
mod version;

use rsh_core::format::{col, Get::{F, P}, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry::Proc;
use rsh_core::value::*;
use script::Look;

/// Metadata of a script, for the table of `Get-PSScriptFileInfo`.
fn meta(sh: &mut Shell, v: &Value, part: &str, n: &str) -> R<Value> {
    let m = sh.get_member(v, part)?;
    sh.get_member(&m, n)
}
fn script_version(sh: &mut Shell, v: &Value) -> R<String> {
    let t = meta(sh, v, "ScriptMetadataComment", "Version")?.to_string_lossy();
    Ok(version::Ver::parse(&t).map_or(t, |v| v.num.map(|n| n.to_string()).join(".")))
}
fn script_author(sh: &mut Shell, v: &Value) -> R<String> {
    Ok(meta(sh, v, "ScriptMetadataComment", "Author")?.to_string_lossy())
}
fn script_text(sh: &mut Shell, v: &Value) -> R<String> {
    Ok(meta(sh, v, "ScriptHelpComment", "Description")?.to_string_lossy())
}

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["Microsoft.PowerShell.PSResourceGet.UtilClasses.PSResourceInfo"],
        group: None,
        kind: ViewKind::Table { cols: &[col("Name", 0, P("Name")), col("Version", 0, P("Version")), col("Prerelease", 0, P("Prerelease")), col("Repository", 0, P("Repository")), col("Description", 0, P("Description"))], autosize: true },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.PSResourceGet.UtilClasses.PSRepositoryInfo"],
        group: None,
        kind: ViewKind::Table { cols: &[col("Name", 0, P("Name")), col("Uri", 0, P("Uri")), col("Trusted", 0, P("Trusted")), col("Priority", 0, P("Priority")), col("IsAllowedByPolicy", 0, P("IsAllowedByPolicy"))], autosize: true },
    },
    ViewDef {
        types: &["Microsoft.PowerShell.PSResourceGet.UtilClasses.PSScriptFileInfo"],
        group: None,
        kind: ViewKind::Table { cols: &[col("Name", 0, P("Name")), col("Version", 0, F(script_version)), col("Author", 0, F(script_author)), col("Description", 0, F(script_text))], autosize: true },
    },
];

pub fn register(sh: &mut Shell) {
    crate::add(
        sh,
        &[
            ("find-psresource", Proc(res::find)),
            ("save-psresource", Proc(res::save)),
            ("install-psresource", Proc(res::install)),
            ("update-psresource", Proc(res::update)),
            ("uninstall-psresource", Proc(res::uninstall)),
            ("get-installedpsresource", Proc(res::list)),
            ("compress-psresource", Proc(res::compress)),
            ("publish-psresource", Proc(res::publish)),
            ("get-psresourcerepository", Proc(repo::get)),
            ("register-psresourcerepository", Proc(repo::register)),
            ("set-psresourcerepository", Proc(repo::set)),
            ("unregister-psresourcerepository", Proc(repo::unregister)),
            ("reset-psresourcerepository", Proc(repo::reset)),
            ("import-psgetrepository", Proc(repo::import)),
            ("new-psscriptfileinfo", Proc(script::new)),
            ("test-psscriptfileinfo", Proc(script::test)),
            ("get-psscriptfileinfo", Proc(script::get)),
            ("update-psscriptfileinfo", Proc(script::update)),
            ("update-psmodulemanifest", Proc(|cx| manifest::update(cx, Look::New))),
            ("new-scriptfileinfo", Proc(script::old_new)),
            ("test-scriptfileinfo", Proc(script::old_test)),
            ("update-scriptfileinfo", Proc(script::old_update)),
            ("update-modulemanifest", Proc(|cx| manifest::update(cx, Look::Old))),
        ],
    );
    rsh_core::format::register_views(VIEWS);
    legacy::register(sh);
}
