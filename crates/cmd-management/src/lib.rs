//! RustyShell commands of Microsoft.PowerShell.Management: items, content, processes and services.

mod children;
mod common;
mod content;
mod items;
mod launch;
mod location;
mod paths;
mod proc;
mod process;
mod props;
mod service;
mod system;
mod walk;

use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry::{self, New, Proc};
use std::rc::Rc;

/// Commands that are functions in PowerShell, too.
const FUNCTIONS: &[(&str, &str)] = &[
    (
        "mkdir",
        "[CmdletBinding(DefaultParameterSetName = 'pathSet', SupportsShouldProcess = $true)]
param(
    [Parameter(ParameterSetName = 'nameSet', Position = 0, ValueFromPipelineByPropertyName = $true)]
    [Parameter(ParameterSetName = 'pathSet', Mandatory = $true, Position = 0, ValueFromPipelineByPropertyName = $true)]
    [string[]]$Path,
    [Parameter(ParameterSetName = 'nameSet', Mandatory = $true, ValueFromPipelineByPropertyName = $true)]
    [AllowNull()][AllowEmptyString()][string]$Name,
    [Parameter(ValueFromPipeline = $true, ValueFromPipelineByPropertyName = $true)][object]$Value,
    [switch]$Force,
    [Parameter(ValueFromPipelineByPropertyName = $true)][pscredential]$Credential
)
process { New-Item -ItemType Directory @PSBoundParameters }",
    ),
    ("cd..", "Set-Location .."),
    ("cd\\", "Set-Location \\"),
    ("cd~", "Set-Location ~"),
];

/// Adds a family of commands to the session.
fn add(sh: &mut Shell, list: &[(&'static str, CmdletEntry)]) {
    for (n, e) in list {
        sh.cmdlets.insert(n, *e);
    }
}

pub fn register(sh: &mut Shell) {
    add(
        sh,
        &[
            // Items
            ("get-childitem", Proc(children::get_child_item)),
            ("get-item", Proc(items::get_item)),
            ("new-item", Proc(items::new_item)),
            ("copy-item", Proc(items::copy_item)),
            ("move-item", Proc(items::move_item)),
            ("rename-item", Proc(items::rename_item)),
            ("remove-item", Proc(items::remove_item)),
            ("set-item", Proc(items::set_item)),
            ("clear-item", Proc(items::clear_item)),
            ("invoke-item", Proc(items::invoke_item)),
            // Properties of items
            ("get-itemproperty", Proc(props::get_item_property)),
            ("get-itempropertyvalue", Proc(props::get_item_property_value)),
            ("set-itemproperty", Proc(props::set_item_property)),
            ("new-itemproperty", Proc(props::new_item_property)),
            ("remove-itemproperty", Proc(props::remove_item_property)),
            ("rename-itemproperty", Proc(props::rename_item_property)),
            ("copy-itemproperty", Proc(props::copy_item_property)),
            ("move-itemproperty", Proc(props::move_item_property)),
            ("clear-itemproperty", Proc(props::clear_item_property)),
            // Content
            ("get-content", Proc(content::get_content)),
            ("set-content", New(content::set_content)),
            ("add-content", New(content::add_content)),
            ("clear-content", Proc(content::clear_content)),
            // Paths and locations
            ("join-path", Proc(paths::join_path)),
            ("split-path", Proc(paths::split_path)),
            ("test-path", Proc(paths::test_path)),
            ("resolve-path", Proc(paths::resolve_path)),
            ("convert-path", Proc(paths::convert_path)),
            ("get-location", Proc(location::get_location)),
            ("set-location", Proc(location::set_location)),
            ("push-location", Proc(location::push_location)),
            ("pop-location", Proc(location::pop_location)),
            ("get-psdrive", Proc(location::get_psdrive)),
            ("new-psdrive", Proc(location::new_psdrive)),
            ("remove-psdrive", Proc(location::remove_psdrive)),
            ("get-psprovider", Proc(location::get_psprovider)),
            // Processes
            ("get-process", Proc(process::get_process)),
            ("start-process", Proc(process::start_process)),
            ("stop-process", New(process::stop_process)),
            ("wait-process", New(process::wait_process)),
            ("debug-process", Proc(process::debug_process)),
            // Services
            ("get-service", Proc(service::get_service)),
            ("start-service", Proc(service::start_service)),
            ("stop-service", Proc(service::stop_service)),
            ("restart-service", Proc(service::restart_service)),
            ("suspend-service", Proc(service::suspend_service)),
            ("resume-service", Proc(service::resume_service)),
            ("set-service", Proc(service::set_service)),
            ("new-service", Proc(service::new_service)),
            ("remove-service", Proc(service::remove_service)),
            // System
            ("get-clipboard", Proc(system::get_clipboard)),
            ("set-clipboard", New(system::set_clipboard)),
            ("get-timezone", Proc(system::get_time_zone)),
            ("set-timezone", Proc(system::set_time_zone)),
            ("clear-recyclebin", Proc(system::clear_recycle_bin)),
            ("restart-computer", Proc(system::restart_computer)),
            ("stop-computer", Proc(system::stop_computer)),
            ("rename-computer", Proc(system::rename_computer)),
        ],
    );
    sh.ext.statics.push(Rc::new(proc::statics));
    sh.ext.statics.push(Rc::new(service::statics));
    sh.ext.constructors.push(Rc::new(proc::construct));
    sh.ext.constructors.push(Rc::new(service::construct));
    rsh_core::format::register_views(process::VIEWS);
    for (n, body) in FUNCTIONS {
        // Constant text that parses; a failure would only cost the function.
        let _ = sh.define_builtin(n, body);
    }
}
