//! Command line switches, compatible with `pwsh`.

pub enum Mode {
    Interactive,
    Command(String),
    /// `-CommandWithArgs`: text plus `$args`.
    CommandWithArgs(String, Vec<String>),
    File(String, Vec<String>),
    /// Read the script from standard input.
    Stdin,
    Version,
    Help,
}

pub struct Options {
    pub mode: Mode,
    pub no_logo: bool,
    pub no_profile: bool,
    pub no_exit: bool,
    pub non_interactive: bool,
    pub login: bool,
    pub working_directory: Option<String>,
    pub execution_policy: Option<&'static str>,
    pub xml_output: bool,
}

pub const HELP: &str = "\
Usage: rustyshell [-File] <file> [args]
       rustyshell -Command <text>
       rustyshell [-EncodedCommand <base64>] [-NoExit] [-NoLogo] [-NoProfile]
                  [-NonInteractive] [-WorkingDirectory <dir>] [-Login]
       rustyshell -Version | -Help

  -File, -f               Run a script file. Default for a plain argument.
  -Command, -c            Run commands, or read them from stdin with '-'.
  -CommandWithArgs, -cwa  Like -Command; further arguments become $args.
  -EncodedCommand, -e     Run a Base64 (UTF-16LE) encoded command.
  -NoExit, -noe           Stay open after running the startup command.
  -NoLogo, -nol           Do not show the banner.
  -NoProfile, -nop        Do not run profile scripts.
  -NonInteractive, -noni  Fail instead of prompting.
  -WorkingDirectory, -wd  Start in this directory.
  -Interactive, -i        Allow prompts. This is the default.
  -Login, -l              Mark the session as a login shell.
  -ExecutionPolicy, -ep   Which scripts may run in this session.
  -Version, -v            Print the version.

  -OutputFormat, -InputFormat, -WindowStyle, -MTA, -STA,
  -SettingsFile, -ConfigurationName and -CustomPipeName are accepted and
  have no effect.";

/// Unambiguous prefixes are accepted, as in PowerShell.
fn is(a: &str, full: &str, min: usize) -> bool {
    a.len() >= min && full.starts_with(a)
}

pub fn parse(args: Vec<String>) -> Result<Options, String> {
    let mut o = Options { mode: Mode::Interactive, no_logo: false, no_profile: false, no_exit: false, non_interactive: false, login: false, working_directory: None, execution_policy: None, xml_output: false };
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        let sw = a.strip_prefix("--").or_else(|| a.strip_prefix('-')).or_else(|| a.strip_prefix('/').filter(|r| !r.contains('/') && *r != ""));
        let Some(n) = sw.filter(|_| a != "-") else {
            if a == "-" {
                return Ok(o);
            }
            o.mode = Mode::File(a, it.collect());
            return Ok(o);
        };
        let l = n.to_ascii_lowercase();
        let l = l.as_str();
        let mut value = |what: &str| it.next().ok_or_else(|| format!("Cannot process the command because of a missing parameter. A value must follow -{what}."));
        if is(l, "command", 1) {
            let rest: Vec<String> = it.collect();
            if rest.is_empty() {
                return Err("Cannot process the command because of a missing parameter. A command must follow -Command.".into());
            }
            o.mode = if rest.len() == 1 && rest[0] == "-" { Mode::Stdin } else { Mode::Command(rest.join(" ")) };
            return Ok(o);
        } else if l == "cwa" || is(l, "commandwithargs", 8) {
            let c = value("CommandWithArgs")?;
            o.mode = Mode::CommandWithArgs(c, it.collect());
            return Ok(o);
        } else if is(l, "file", 1) {
            let f = value("File")?;
            // `-File -` is a session that reads its commands from stdin.
            o.no_logo |= f == "-";
            o.mode = if f == "-" { Mode::Interactive } else { Mode::File(f, it.collect()) };
            return Ok(o);
        } else if l == "ec" || is(l, "encodedcommand", 1) {
            let v = value("EncodedCommand")?;
            let bytes = rsh_core::dotnet::statics::unbase64(&v).filter(|b| b.len() % 2 == 0).ok_or("Cannot process the command because the value specified with -EncodedCommand is not properly encoded. The value must be Base64 encoded.")?;
            let u: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            o.mode = Mode::Command(String::from_utf16_lossy(&u));
        } else if is(l, "noexit", 3) {
            o.no_exit = true;
        } else if is(l, "nologo", 3) {
            o.no_logo = true;
        } else if is(l, "noninteractive", 4) {
            o.non_interactive = true;
        } else if is(l, "noprofile", 3) || l == "noprofileloadtime" {
            o.no_profile |= l != "noprofileloadtime";
        } else if is(l, "login", 1) {
            o.login = true;
        } else if l == "wd" || is(l, "workingdirectory", 2) {
            o.working_directory = Some(value("WorkingDirectory")?);
        } else if is(l, "version", 1) {
            o.mode = Mode::Version;
            return Ok(o);
        } else if is(l, "help", 1) || l == "?" {
            o.mode = Mode::Help;
            return Ok(o);
        } else if is(l, "interactive", 1) && !is(l, "inputformat", 2) {
            o.non_interactive = false;
        } else if l == "o" || is(l, "outputformat", 1) || l == "of" {
            o.xml_output = value("OutputFormat")?.eq_ignore_ascii_case("xml");
        } else if l == "ep" || is(l, "executionpolicy", 2) {
            const NAMES: [&str; 7] = ["Unrestricted", "RemoteSigned", "AllSigned", "Restricted", "Default", "Bypass", "Undefined"];
            let v = value("ExecutionPolicy")?;
            let p = NAMES.into_iter().find(|x| x.eq_ignore_ascii_case(&v)).ok_or_else(|| format!("Invalid ExecutionPolicy value '{v}'."))?;
            o.execution_policy = Some(if p == "Default" { "Restricted" } else { p });
        } else if l == "if" || is(l, "inputformat", 3) || is(l, "windowstyle", 1) || is(l, "settingsfile", 2) || is(l, "configurationname", 5) || is(l, "configurationfile", 14) || is(l, "custompipename", 2) {
            value(n)?;
        } else if l == "mta" || l == "sta" || is(l, "sshservermode", 3) {
        } else if a.starts_with('/') {
            // A Unix-style path, not a switch.
            o.mode = Mode::File(a, it.collect());
            return Ok(o);
        } else {
            return Err(format!("The argument '{a}' is not recognized as the name of a script file. Check the spelling of the name, or if a path was included, verify that the path is correct and try again."));
        }
    }
    Ok(o)
}
