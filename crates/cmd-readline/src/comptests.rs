//! Tests of the completion with a real session.

use crate::complete::complete;
use rsh_core::interp::Shell;
use rsh_core::pipeline::CmdletEntry;

/// A session in which some commands exist by name only.
fn shell() -> Shell {
    let mut sh = Shell::new();
    crate::register(&mut sh);
    for n in ["get-childitem", "get-item", "get-date", "get-command", "sort-object", "select-object", "where-object", "foreach-object", "set-location", "write-host", "remove-item", "get-help"] {
        sh.cmdlets.insert(n, CmdletEntry::Proc(|_| Ok(())));
    }
    sh
}

/// Runs a completion at the `^`, or at the end. The result is the replaced
/// text and the offered texts.
fn tab(sh: &mut Shell, t: &str) -> String {
    let at = t.chars().position(|c| c == '^');
    let t: String = t.chars().filter(|c| *c != '^').collect();
    let at = at.unwrap_or(t.chars().count());
    match complete(sh, &t, at) {
        None => "-".into(),
        Some(c) => {
            let r: String = t.chars().skip(c.start).take(c.len).collect();
            format!("{r}>{}", c.items.iter().take(4).map(|i| i.text.clone()).collect::<Vec<_>>().join(" "))
        }
    }
}

#[test]
fn members_of_assigned_variables() {
    let mut sh = shell();
    for (t, e) in [
        ("$x=\"abc\"; $x.Le", "Le>Length"),
        ("$h=@{aa=1;\"b c\"=2}; $h.", ">aa 'b c' Count IsFixedSize"),
        ("$h=@{aa=1}; $h[\"", "\">'aa'"),
        ("[int]$n = 5; $n.CompareT", "CompareT>CompareTo("),
        ("\"abc\".Le", "Le>Length"),
        ("foreach ($i in 1..3) { $i.CompareT", "CompareT>CompareTo("),
    ] {
        assert_eq!(tab(&mut sh, t), e, "{t}");
    }
}

#[test]
fn commands_and_parameters() {
    let mut sh = shell();
    for (t, e) in [
        ("Get-Chi", "Get-Chi>Get-ChildItem"),
        ("Get-ChildItem -Rec", "-Rec>-Recurse"),
        ("gci -Rec", "-Rec>-Recurse"),
        ("Write-Host -ForegroundColor R", "R>Red"),
        ("Get-Command Get-Chil", "Get-Chil>Get-ChildItem"),
        ("Get-Help Get-Chil", "Get-Chil>Get-ChildItem"),
        ("if ($a) { Get-Chi", "Get-Chi>Get-ChildItem"),
        ("Get-ChildItem | Sort-Object -Desc", "-Desc>-Descending"),
        ("function foo($Aaa){}; foo -A", "-A>-Aaa"),
        ("function foo([ValidateSet('one','two')]$Aaa){}; foo -Aaa t", "t>two"),
        ("[DayOfWeek]::Mo", "Mo>Monday"),
        ("'a' -spl", "-spl>-split"),
        ("", "-"),
    ] {
        assert_eq!(tab(&mut sh, t), e, "{t}");
    }
}

#[test]
fn registered_completers() {
    let mut sh = shell();
    let mut o = rsh_core::pipeline::Collect::default();
    let src = "Register-ArgumentCompleter -CommandName Get-Item -ParameterName Path -ScriptBlock { param($c,$p,$w,$ast,$b) \"$c/$p/$w/$($b.Count)\" }
Register-ArgumentCompleter -Native -CommandName mytool -ScriptBlock { param($w,$ast,$at) \"[$w|$ast|$at]\" }";
    if sh.run_text(src, None, &mut o).is_err() {
        panic!("the completers were not registered");
    }
    assert_eq!(tab(&mut sh, "Get-Item -Path ab"), "ab>Get-Item/Path/ab/0");
    assert_eq!(tab(&mut sh, "gi ab"), "ab>Get-Item/Path/ab/0");
    assert_eq!(tab(&mut sh, "mytool x ab"), "ab>[ab|mytool x ab|11]");
}

fn run(sh: &mut Shell, t: &str) -> String {
    let mut o = rsh_core::pipeline::Collect::default();
    let t = format!("try {{ {t} }} catch {{ \"error: $($_.Exception.Message)\" }}");
    let _ = sh.run_text(&t, None, &mut o);
    o.0.iter().map(|v| v.to_str().to_string()).collect::<Vec<_>>().join("|")
}

#[test]
fn options_and_key_handlers() {
    std::env::set_var("RUSTYSHELL_HOME", std::env::temp_dir().join("rustyshell-no-such-folder"));
    let mut sh = shell();
    for (t, e) in [
        ("(Get-PSReadLineOption).EditMode", "Windows"),
        ("Set-PSReadLineOption -Colors @{Command='Red'; ParameterColor='#ff8000'}; $o = Get-PSReadLineOption; $o.CommandColor.Length; $o.ParameterColor.Substring(1)", "5|[38;2;255;128;0m"),
        ("Set-PSReadLineOption -Colors @{Foo='Red'}", "error: 'Foo' is not a valid color property"),
        ("Set-PSReadLineKeyHandler -Chord 'Ctrl+x,Ctrl+y' -Function Undo; (Get-PSReadLineKeyHandler -Chord 'Ctrl+x,Ctrl+y').Function", "Undo"),
        ("Set-PSReadLineKeyHandler Ctrl+q -BriefDescription B -ScriptBlock { 1 }; $h = Get-PSReadLineKeyHandler -Chord Ctrl+q; $h.Function; $h.Group", "B|Custom"),
        ("Remove-PSReadLineKeyHandler Ctrl+q; @(Get-PSReadLineKeyHandler -Chord Ctrl+q).Length", "0"),
        ("Set-PSReadLineOption -EditMode Emacs; (Get-PSReadLineKeyHandler -Chord Ctrl+a).Function", "BeginningOfLine"),
    ] {
        assert_eq!(run(&mut sh, t), e, "{t}");
    }
}

#[test]
fn static_methods() {
    std::env::set_var("RUSTYSHELL_HOME", std::env::temp_dir().join("rustyshell-no-such-folder"));
    let mut sh = shell();
    let p = "$p = [Microsoft.PowerShell.PSConsoleReadLine]; $l = $c = $null;";
    for (t, e) in [
        ("$p::Insert('ab d'); $p::SetCursorPosition(3); $p::Insert('c '); $p::GetBufferState([ref]$l, [ref]$c); $l; $c", "ab c d|5"),
        ("$p::Replace(0, 2, 'xyz'); $p::Delete(3, 2); $p::GetBufferState([ref]$l, [ref]$c); $l; $c", "xyz d|3"),
        ("$p::BeginningOfLine(); $p::SelectForwardChar($null, 2); $p::GetSelectionState([ref]$l, [ref]$c); $l; $c", "0|2"),
        ("$p::RevertLine(); $p::GetBufferState([ref]$l, [ref]$c); $l; $c", "|0"),
        ("$p::Insert('\u{1F600}x'); $p::GetBufferState([ref]$l, [ref]$c); $c", "3"),
        ("$p::Delete(0, 99)", "error: Exception calling \"Delete\" with \"2\" argument(s): \"The range is outside of the input.\""),
    ] {
        assert_eq!(run(&mut sh, &format!("{p} {t}")), e, "{t}");
    }
}
