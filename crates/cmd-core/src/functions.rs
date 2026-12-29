//! Functions every session starts with, such as `mkdir` and `prompt`.

use rsh_core::interp::{Function, Shell};
use rsh_core::script::ScriptBlock;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const FUNCTIONS: &[(&str, &str)] = &[
    ("cd..", "Set-Location .."),
    ("cd\\", "Set-Location \\"),
    ("cd~", "Set-Location ~"),
    ("Clear-Host", r#"if (-not [Console]::IsOutputRedirected) { $e = [char]27; Write-Host "$e[H$e[2J$e[3J" -NoNewline }"#),
    ("oss", r#"[CmdletBinding()] param([ValidateRange(2, 2147483647)][int]$Width, [Parameter(ValueFromPipeline)][psobject]$InputObject)
begin { $all = [System.Collections.ArrayList]::new(); $w = @{}; if ($PSBoundParameters.ContainsKey('Width')) { $w.Width = $Width } }
process { [void]$all.Add($InputObject) }
end { $all | Out-String -Stream @w }"#),
    ("Pause", "[void](Read-Host 'Press Enter to continue...')"),
    ("help", r#"[CmdletBinding(DefaultParameterSetName = 'AllUsersView')] param(
    [Parameter(Position = 0, ValueFromPipelineByPropertyName)][string]$Name,
    [string]$Path,
    [string[]]$Category,
    [Parameter(ParameterSetName = 'DetailedView', Mandatory)][switch]$Detailed,
    [Parameter(ParameterSetName = 'AllUsersView')][switch]$Full,
    [Parameter(ParameterSetName = 'Examples', Mandatory)][switch]$Examples,
    [Parameter(ParameterSetName = 'Parameters', Mandatory)][string[]]$Parameter,
    [string[]]$Component,
    [string[]]$Functionality,
    [string[]]$Role,
    [Parameter(ParameterSetName = 'Online', Mandatory)][switch]$Online)
if ($PSCmdlet.ParameterSetName -eq 'AllUsersView') { $PSBoundParameters['Full'] = $true }
$found = Get-Help @PSBoundParameters
if ($null -eq $found) { return }
$pager = if ($env:PAGER) { $env:PAGER } elseif ($env:OS -eq 'Windows_NT') { 'more.com' } else { 'less' }
if ([Console]::IsOutputRedirected -or @($found).Count -gt 1 -or -not (Get-Command $pager -ErrorAction Ignore)) { $found }
else { $found | Out-String -Stream | & $pager }"#),
    ("mkdir", r#"[CmdletBinding(DefaultParameterSetName = 'pathSet', SupportsShouldProcess)] param(
    [Parameter(ParameterSetName = 'nameSet', Position = 0, ValueFromPipelineByPropertyName)]
    [Parameter(ParameterSetName = 'pathSet', Mandatory, Position = 0, ValueFromPipelineByPropertyName)]
    [string[]]$Path,
    [Parameter(ParameterSetName = 'nameSet', Mandatory, ValueFromPipelineByPropertyName)][AllowNull()][AllowEmptyString()][string]$Name,
    [Parameter(ValueFromPipeline, ValueFromPipelineByPropertyName)][object]$Value,
    [switch]$Force,
    [Parameter(ValueFromPipelineByPropertyName)][pscredential]$Credential)
process { New-Item -ItemType Directory @PSBoundParameters }"#),
];

pub fn register(sh: &mut Shell) {
    for (n, t) in FUNCTIONS.iter().copied().chain([("prompt", rsh_core::session::PROMPT)]) {
        if sh.find_function(n).is_some() {
            continue;
        }
        // The texts are fixed, so they always parse.
        if let Ok(b) = sh.parse(t, None) {
            let block = ScriptBlock::new(b);
            let f = Function { name: n.into(), block, help: None, module: None, readonly: Cell::new(false), description: RefCell::new("".into()) };
            sh.global.funcs.borrow_mut().get_or_insert_with(Default::default).insert(n.to_ascii_lowercase().into(), Rc::new(f));
        }
    }
}
