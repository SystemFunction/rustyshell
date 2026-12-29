# RustyShell

A PowerShell 7 compatible shell written from scratch in Rust. One 16 MB
executable, no PowerShell and no .NET runtime needed.

```powershell
PS C:\> class Greeter { [string]$Name; Greeter([string]$n) { $this.Name = $n } [string] Hi() { return "Hi $($this.Name)" } }
PS C:\> [Greeter]::new('Ada').Hi()
Hi Ada
PS C:\> Get-Process | Sort-Object WS -Descending | Select-Object -First 3 Name, Id | ConvertTo-Json
PS C:\> 1..3 | ForEach-Object -Parallel { "worker $_" }
```

- **Own engine.** Tokenizer, parser, interpreter, type system, formatter and
  commands are Rust code in this repository. Nothing calls `pwsh`,
  `powershell.exe` or the CLR.
- **All 363 commands of PowerShell 7.7 on Windows are known** with their
  parameters, aliases and parameter sets. 346 of them do their work, 182 of
  these with documented gaps; 17 only report a clear error. See
  [Commands](#commands).
- **Fast.** Starts in a fraction of the time of `pwsh` and runs typical scripts
  several times faster. See [Performance](#performance).

RustyShell is an independent project. It is not made or supported by Microsoft.

## Status

Version 0.1. It runs most everyday scripts, but it is not a drop-in replacement
for every script. Please read [What does not work](#what-does-not-work) first.
Windows 11 x64 is the only platform it is built and tested on.

## Build and run

You need Rust 1.85 or newer with the MSVC toolchain (Visual Studio Build Tools
with the C++ workload).

```console
cargo build --release
target\release\rustyshell.exe
```

The executable is self-contained; copy it wherever you like.

```console
rustyshell                                  interactive prompt
rustyshell script.ps1 -Name value           run a script
rustyshell -NoProfile -Command "Get-Date"   run a command
echo 1+1 | rustyshell -Command -            read commands from stdin
```

The options are those of `pwsh`; `rustyshell -Help` lists them. A few, such as
`-WindowStyle` and `-SettingsFile`, are accepted but have no effect.

| | Location |
| --- | --- |
| Profile | `Documents\RustyShell\Microsoft.PowerShell_profile.ps1` |
| Settings | `Documents\RustyShell\rustyshell.config.json` |
| Modules | `Documents\RustyShell\Modules`, `Documents\PowerShell\Modules`, then `PSModulePath` |

## What works

- **Language:** pipelines, functions and advanced functions, parameter binding
  with sets, validation and dynamic parameters, script blocks and closures,
  classes with inheritance, enums, `try`/`catch`/`finally`, `trap`, `switch`,
  splatting, redirection, `&&`/`||`, `??`, `?.`, ternaries, `using`,
  here-strings, `clean` blocks, `$PSStyle`, and syntax trees through
  `[Parser]::ParseInput`.
- **.NET types:** the ones scripts use most are rebuilt in Rust, among them
  `String`, `DateTime`, `Math`, `Regex`, `File`, `Path`, `List`, `Dictionary`,
  `StringBuilder`, `Guid`, `Convert`, `Encoding`, streams, hashes, XML and
  `HttpClient` basics.
- **Modules:** script and manifest modules. The package commands search the
  PowerShell Gallery and install from it; installing was only tested against a
  local feed. Pester 3.4 runs, with mocks.
- **Jobs:** `Start-Job`, `Start-ThreadJob`, `ForEach-Object -Parallel`,
  runspaces and events.
- **Windows:** registry, services, processes, event logs, performance counters,
  CIM/WMI, COM objects, certificates, signatures, ACLs.
- **Prompt:** line editing, history, completion, prediction and syntax colours
  in the manner of PSReadLine.

## What does not work

There is no .NET runtime inside, so these cannot work:

- binary modules (`.dll`), for example Az or the Active Directory module
- `Add-Type` with C# code. Only `enum` declarations are read; anything else
  gives an error
- .NET classes that are not rebuilt here. `[Some.Type]` then fails with
  PowerShell's usual "Unable to find type" error

Other differences worth knowing:

- Jobs are threads of the same process. They have their own variables, but they
  share environment variables and the process directory.
- No PowerShell remoting over WinRM. `Invoke-Command` and sessions work locally
  and are written for SSH, which was only tested against a local stand-in.
- Session configurations, `Enter-PSHostProcess` and `Debug-Runspace` only
  report an error.
- The culture of a session cannot be changed.
- Commands that change the machine were written but **never run** during
  development: starting, stopping and creating services, `Restart-Computer`,
  `Stop-Computer`, `Rename-Computer`, `Set-TimeZone`, `Clear-RecycleBin`, the
  clipboard commands and the trace commands. Try them with `-WhatIf` or in a
  virtual machine first.

## Commands

| Module | Commands | full | partial | none |
| --- | ---: | ---: | ---: | ---: |
| CimCmdlets | 12 | 2 | 9 | 1 |
| Microsoft.PowerShell.Archive | 2 | 1 | 1 | 0 |
| Microsoft.PowerShell.Core | 61 | 16 | 31 | 14 |
| Microsoft.PowerShell.Diagnostics | 3 | 0 | 3 | 0 |
| Microsoft.PowerShell.Host | 2 | 1 | 1 | 0 |
| Microsoft.PowerShell.Management | 61 | 38 | 23 | 0 |
| Microsoft.PowerShell.PSResourceGet | 19 | 8 | 11 | 0 |
| Microsoft.PowerShell.Security | 15 | 10 | 5 | 0 |
| Microsoft.PowerShell.ThreadJob | 1 | 1 | 0 | 0 |
| Microsoft.PowerShell.Utility | 119 | 72 | 46 | 1 |
| Microsoft.WSMan.Management | 13 | 2 | 11 | 0 |
| PSDiagnostics | 10 | 1 | 9 | 0 |
| PSReadLine | 6 | 3 | 3 | 0 |
| PackageManagement | 13 | 1 | 12 | 0 |
| PowerShellGet | 26 | 8 | 17 | 1 |
| **Total** | **363** | **164** | **182** | **17** |

- **full**: no known gap apart from the limits above
- **partial**: works, but a parameter or detail is missing, different or untested
- **none**: exists and reports a clear error

[docs/commands.md](docs/commands.md) lists every command with its gaps.

## Compatibility

Behaviour is checked against PowerShell 7.7.1:

- **PowerShell's own test suite:** of the 4073 selected tests that pass in
  `pwsh`, RustyShell passes 3208 (79 %). The selection covers the language, parameter
  binding, formatting, type and engine tests; files that need the CLR,
  other platforms or a changed machine are left out. About a quarter of the
  failures need compiled C#.
- **Parser:** 883 real script files from Windows, installed modules and the
  PowerShell repository are all accepted (`pwsh` rejects three of them). 200,000
  rounds of mutated input cause no crash.
- **Recorded output:** 374 cases in `tests/golden` must match the output of
  PowerShell exactly.

## Performance

Whole run including start-up, best of 7, on a Ryzen 7 7800X3D with Windows 11,
against PowerShell 7.7.1 (`-NoProfile` for both):

| Script | PowerShell | RustyShell | Factor |
| --- | ---: | ---: | ---: |
| Start and print one line | 286 ms | 71 ms | 4.0x |
| 3 million loop rounds with arithmetic | 1592 ms | 116 ms | 13.7x |
| Sieve of primes up to 300,000 | 1058 ms | 90 ms | 11.8x |
| Recursive function, `fib 24` | 1701 ms | 183 ms | 9.3x |
| Pipeline over 500,000 numbers | 2128 ms | 153 ms | 13.9x |
| 100,000 objects: create, group, sort, filter | 2887 ms | 175 ms | 16.5x |
| 200,000 strings: build, change, sort | 1547 ms | 173 ms | 8.9x |
| 400,000 hashtable updates | 622 ms | 173 ms | 3.6x |
| 200,000 regex matches | 744 ms | 180 ms | 4.1x |
| 200,000 class method calls | 870 ms | 118 ms | 7.4x |

An idle start peaks at 10 MB of memory, PowerShell at 75 MB.

The gap is widest for function calls, commands and pipelines. It is smaller in a
tight loop that runs long enough for the .NET compiler to optimise it: in a warm
session 300,000 rounds with an `if` take 11.3 ms there and 4.6 ms here, and as
many array assignments 8.0 ms and 5.7 ms. RustyShell translates loops into a flat
list of steps after a few rounds (`crates/core/src/flat.rs`).

Virus scanners may slow down unsigned programs: with Bitdefender every deletion
or overwriting of a file takes about 4 ms, so scripts that mostly do that can be
slower than in PowerShell. They also affect start-up time. Repeat the
measurement with `python tools\bench\run.py target\release\rustyshell.exe`.

## Tests

```console
cargo test --workspace             unit tests, parser fuzzing, recorded output
python tools/golden.py             show differences to the recorded output
python tools/golden.py --record    record again, needs pwsh
python tools/status.py             rebuild docs/commands.md
```

## Source layout

| Crate | Content |
| --- | --- |
| `crates/core` | parser, interpreter, types, binder, formatter, providers |
| `crates/cmd-core` | pipeline commands, modules, jobs, help, events |
| `crates/cmd-utility` | formatting, CSV, JSON, XML, dates and other utilities |
| `crates/cmd-management` | files, processes, services, registry |
| `crates/cmd-net` | web, archives, security, package commands |
| `crates/cmd-windows` | CIM, COM, event logs, counters, WSMan |
| `crates/cmd-readline` | interactive prompt |
| `crates/rustyshell` | the executable |

The parser never gives up on bad input: it returns a tree and a list of errors.
Scripts run on a tree-walking interpreter that caches variable slots and command
lookups. Objects move through the pipeline one at a time, and each session stays
on one thread. Parallel blocks get a session of their own and receive copies.

## Licence

[MIT](LICENSE). Command metadata, type names and recorded test output come from
PowerShell, which is also under the MIT licence; see
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
