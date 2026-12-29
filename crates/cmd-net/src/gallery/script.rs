//! Script metadata in `<#PSScriptInfo … #>` comments, in the layout of
//! PSResourceGet (`*-PSScriptFileInfo`) and PowerShellGet (`*-ScriptFileInfo`).

use super::feed::{Kind, Pkg};
use super::repo::me;
use super::res::{module_dep, uri};
use super::version::Ver;
use rsh_core::error::{io, throw};
use rsh_core::interp::Shell;
use rsh_core::pipeline::Cx;
use rsh_core::value::*;
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    New,
    Old,
}

#[derive(Clone, Default)]
pub struct Script {
    pub version: String,
    pub guid: String,
    pub author: String,
    pub company: String,
    pub copyright: String,
    pub tags: Vec<String>,
    pub license: String,
    pub project: String,
    pub icon: String,
    pub ext_modules: Vec<String>,
    pub scripts: Vec<String>,
    pub ext_scripts: Vec<String>,
    pub notes: String,
    pub private: String,
    pub description: String,
    /// Other keywords of the help comment.
    pub help: Vec<(String, String)>,
    /// `#Requires -Module` lines without the first two words.
    pub modules: Vec<String>,
    /// Other `#Requires` lines, whole.
    pub requires: Vec<String>,
    /// Everything after the leading comments.
    pub body: String,
}

/// Why a file is not a script with metadata.
pub enum Flaw {
    NoBlock,
    Fields(Vec<&'static str>),
}

/// `.NAME value` lines and the text below them.
fn keywords(t: &str) -> Vec<(String, String)> {
    let mut o: Vec<(String, String)> = vec![];
    for l in t.lines() {
        let s = l.trim();
        let key = s.strip_prefix('.').map(|r| r.split_whitespace().next().unwrap_or("")).filter(|k| !k.is_empty() && k.bytes().all(|c| c.is_ascii_alphabetic()));
        match key {
            Some(k) => o.push((k.to_ascii_uppercase(), s[1 + k.len()..].trim().to_string())),
            None => {
                if let Some(x) = o.last_mut() {
                    if !x.1.is_empty() {
                        x.1.push_str("\r\n");
                    }
                    x.1.push_str(l.trim_end());
                }
            }
        }
    }
    for x in &mut o {
        x.1 = x.1.trim().to_string();
    }
    o
}
fn list(t: &str) -> Vec<String> {
    t.split([' ', ',', '\t', '\r', '\n']).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Splits a script into its metadata and its body.
pub fn parse(t: &str) -> Result<Script, Flaw> {
    let low = t.to_ascii_lowercase();
    let a = low.find("<#psscriptinfo").ok_or(Flaw::NoBlock)?;
    let b = t[a..].find("#>").map(|i| a + i).ok_or(Flaw::NoBlock)?;
    let mut s = Script::default();
    for (k, v) in keywords(&t[a + "<#psscriptinfo".len()..b]) {
        match k.as_str() {
            "VERSION" => s.version = v,
            "GUID" => s.guid = v,
            "AUTHOR" => s.author = v,
            "COMPANYNAME" => s.company = v,
            "COPYRIGHT" => s.copyright = v,
            "TAGS" => s.tags = list(&v),
            "LICENSEURI" => s.license = v,
            "PROJECTURI" => s.project = v,
            "ICONURI" => s.icon = v,
            "EXTERNALMODULEDEPENDENCIES" => s.ext_modules = list(&v),
            "REQUIREDSCRIPTS" => s.scripts = list(&v),
            "EXTERNALSCRIPTDEPENDENCIES" => s.ext_scripts = list(&v),
            "RELEASENOTES" => s.notes = v,
            "PRIVATEDATA" => s.private = v,
            _ => {}
        }
    }
    // Requirements and the help comment follow; the rest is the body.
    let mut rest = &t[b + 2..];
    let mut helped = false;
    loop {
        let r = rest.trim_start();
        if r.get(..9).is_some_and(|x| x.eq_ignore_ascii_case("#requires")) {
            let (l, after) = r.split_once('\n').unwrap_or((r, ""));
            let l = l.trim();
            let w = l[9..].trim_start();
            let m = ["-modules", "-module"].iter().find_map(|k| w.get(..k.len()).filter(|x| x.eq_ignore_ascii_case(k)).map(|_| w[k.len()..].trim()));
            match m {
                Some(m) => s.modules.push(m.to_string()),
                None => s.requires.push(l.to_string()),
            }
            rest = after;
            continue;
        }
        if !helped && r.starts_with("<#") {
            if let Some(e) = r.find("#>") {
                let k = keywords(&r[2..e]);
                if let Some(d) = k.iter().find(|x| x.0 == "DESCRIPTION") {
                    s.description = d.1.clone();
                    s.help = k.into_iter().filter(|x| x.0 != "DESCRIPTION").collect();
                    helped = true;
                    rest = &r[e + 2..];
                    continue;
                }
            }
        }
        break;
    }
    s.body = rest.trim_start_matches([' ', '\t']).to_string();
    s.body = s.body.strip_prefix("\r\n").or_else(|| s.body.strip_prefix('\n')).unwrap_or(&s.body).to_string();
    let mut lack = vec![];
    for (n, bad) in [("Version", Ver::parse(&s.version).is_none()), ("Guid", rsh_core::num::parse_guid(&s.guid).is_none()), ("Description", s.description.is_empty()), ("Author", s.author.is_empty())] {
        if bad {
            lack.push(n);
        }
    }
    if lack.is_empty() { Ok(s) } else { Err(Flaw::Fields(lack)) }
}

impl Script {
    pub fn text(&self, look: Look) -> String {
        let n = "\r\n";
        let mut o = String::new();
        if look == Look::New {
            o += "<#PSScriptInfo\r\n\r\n";
            for (k, v) in [
                ("VERSION", self.version.clone()),
                ("GUID", self.guid.clone()),
                ("AUTHOR", self.author.clone()),
                ("COMPANYNAME", self.company.clone()),
                ("COPYRIGHT", self.copyright.clone()),
                ("TAGS", self.tags.join(" ")),
                ("LICENSEURI", self.license.clone()),
                ("PROJECTURI", self.project.clone()),
                ("ICONURI", self.icon.clone()),
                ("EXTERNALMODULEDEPENDENCIES", self.ext_modules.join(" ")),
                ("REQUIREDSCRIPTS", self.scripts.join(" ")),
                ("EXTERNALSCRIPTDEPENDENCIES", self.ext_scripts.join(" ")),
            ] {
                o += &format!(".{k} {v}{n}{n}");
            }
            o += &format!(".RELEASENOTES{n}{}{n}{n}.PRIVATEDATA{n}{}{n}{n}#>{n}", self.notes, self.private);
            if !self.modules.is_empty() || !self.requires.is_empty() {
                o += n;
                self.requires.iter().for_each(|r| o += &format!("{r}{n}"));
                self.modules.iter().for_each(|m| o += &format!("#Requires -Module {m}{n}"));
                o += n;
            }
            o += &format!("<#{n}{n}.DESCRIPTION{n}{}{n}{n}", self.description);
            for (k, v) in &self.help {
                o += &format!(".{k}{n}{v}{n}{n}");
            }
            return o + "#>" + n + &self.body;
        }
        o += "\r\n<#PSScriptInfo\r\n\r\n";
        for (k, v, tail) in [
            ("VERSION", self.version.clone(), ""),
            ("GUID", self.guid.clone(), ""),
            ("AUTHOR", self.author.clone(), ""),
            ("COMPANYNAME", self.company.clone(), ""),
            ("COPYRIGHT", self.copyright.clone(), ""),
            ("TAGS", self.tags.join(" "), ""),
            ("LICENSEURI", self.license.clone(), ""),
            ("PROJECTURI", self.project.clone(), ""),
            ("ICONURI", self.icon.clone(), ""),
            ("EXTERNALMODULEDEPENDENCIES", self.ext_modules.join(","), " "),
            ("REQUIREDSCRIPTS", self.scripts.join(","), ""),
            ("EXTERNALSCRIPTDEPENDENCIES", self.ext_scripts.join(","), ""),
        ] {
            let v = if v.is_empty() { v } else { format!(" {v}") };
            o += &format!(".{k}{v}{tail}{n}{n}");
        }
        let p = if self.private.is_empty() { String::new() } else { format!(" {}", self.private) };
        o += &format!(".RELEASENOTES{n}{}{n}{n}.PRIVATEDATA{p}{n}{n}#>", self.notes);
        o
    }
    /// The whole file as `New-ScriptFileInfo` writes it.
    fn old_file(&self) -> String {
        let n = "\r\n";
        let mut o = self.text(Look::Old) + n + n;
        if !self.modules.is_empty() || !self.requires.is_empty() {
            self.requires.iter().for_each(|r| o += &format!("{r}{n}"));
            self.modules.iter().for_each(|m| o += &format!("#Requires -Module {m}{n}"));
            o += n;
        }
        o + &format!("<# {n}{n}.DESCRIPTION {n} {} {n}{n}#> {n}{}", self.description, self.body)
    }
    pub fn package(&self, sh: &mut Shell, id: &str) -> R<Pkg> {
        let Some(ver) = Ver::parse(&self.version).filter(|_| super::feed::safe_id(id)) else {
            return throw("System.ArgumentException", format!("'{id}' is not a valid package name or its version is missing."), "InvalidPackageName", "InvalidArgument", Value::str(id));
        };
        let mut deps = vec![];
        for m in &self.modules {
            let v = module_value(sh, m)?;
            deps.extend(module_dep(sh, &v)?);
        }
        deps.extend(self.scripts.iter().filter(|s| super::feed::safe_id(s)).map(|s| super::feed::Dep { name: s.clone(), range: Default::default() }));
        let mut tags = vec!["PSScript".to_string()];
        tags.extend(self.tags.iter().cloned());
        Ok(Pkg {
            id: id.into(),
            ver,
            authors: self.author.clone(),
            company: self.company.clone(),
            copyright: self.copyright.clone(),
            description: self.description.clone(),
            license: self.license.clone(),
            project: self.project.clone(),
            icon: self.icon.clone(),
            notes: self.notes.clone(),
            tags,
            deps,
            kind: Kind::Script,
            ..Default::default()
        })
    }
}

/// The argument of `#Requires -Module` as a value. Only literals are read.
fn module_value(sh: &mut Shell, m: &str) -> R<Value> {
    if !m.starts_with('@') {
        return Ok(Value::str(m.trim_matches(['\'', '"'])));
    }
    let b = sh.parse(m, None)?;
    if rsh_core::parser::unsafe_data(&b).is_some() {
        return Ok(Value::Null);
    }
    sh.call_block(&rsh_core::script::ScriptBlock::new(b), &[])
}
/// Text of a required module; the two commands order the keys differently.
fn module_text(sh: &mut Shell, v: &Value, look: Look) -> R<Option<String>> {
    let (Value::Hash(_), Some(d)) = (v, module_dep(sh, v)?) else {
        return Ok(Some(v.to_string_lossy()).filter(|s| !s.trim().is_empty()));
    };
    let q = |t: &str| t.replace('\'', "''");
    let Value::Hash(h) = v else { return Ok(None) };
    let t = |k: &str| h.get_str(k).map(|x| x.to_string_lossy()).filter(|s| !s.is_empty());
    let name = ("ModuleName", d.name.clone());
    let more: Vec<(&str, String)> = ["ModuleVersion", "RequiredVersion", "MaximumVersion", "GUID"].into_iter().filter_map(|k| t(k).map(|v| (k, v))).collect();
    let all: Vec<_> = if look == Look::New { std::iter::once(name).chain(more).collect() } else { more.into_iter().chain([name]).collect() };
    let l = all.iter().map(|(k, v)| format!("{k} = '{}'", q(v))).collect::<Vec<_>>().join("; ");
    Ok(Some(if look == Look::New { format!("@{{ {l} }}") } else { format!("@{{{l}}}") }))
}

pub fn load(p: &Path) -> R<Script> {
    let shown = p.display().to_string();
    let t = super::clixml::file_text(&io(std::fs::read(p), &shown)?);
    match parse(&t) {
        Ok(s) => Ok(s),
        Err(_) => throw("System.ArgumentException", format!("The script file '{shown}' has no valid <#PSScriptInfo #> block. It must include Version, Guid, Description and Author."), "InvalidPSScriptFile", "InvalidArgument", Value::string(shown)),
    }
}

// ---- parameters shared by the commands -------------------------------------------------

/// Applies the bound parameters. A value cannot end the comment it is put into.
fn apply(cx: &mut Cx, s: &mut Script, look: Look) -> R<()> {
    let mut texts: Vec<(&str, String)> = vec![];
    for n in ["Version", "Author", "Description", "CompanyName", "Copyright", "ProjectUri", "LicenseUri", "IconUri", "PrivateData"] {
        if cx.args.has(n) {
            texts.push((n, cx.args.val(n).to_string_lossy()));
        }
    }
    let lists: Vec<(&str, Vec<String>)> = ["ExternalModuleDependencies", "RequiredScripts", "ExternalScriptDependencies", "Tags", "ReleaseNotes"].into_iter().filter(|n| cx.args.has(n)).map(|n| (n, cx.args.strs(n).iter().map(|s| s.to_string()).collect())).collect();
    for (n, v) in texts.iter().map(|(n, v)| (n, v)).chain(lists.iter().flat_map(|(n, l)| l.iter().map(move |v| (n, v)))) {
        if v.contains("<#") || v.contains("#>") {
            return throw("System.ArgumentException", format!("The value of -{n} cannot contain '<#' or '#>'."), "InvalidCharactersInPSScriptInfo", "InvalidArgument", Value::str(v));
        }
    }
    for (n, v) in texts {
        let to = match n {
            "Version" => {
                if Ver::parse(&v).is_none() {
                    return throw("System.ArgumentException", format!("Version '{v}' could not be parsed into a valid package version."), "VersionParseIntoNuGetVersion", "ParserError", Value::str(&v));
                }
                &mut s.version
            }
            "Author" => &mut s.author,
            "Description" => &mut s.description,
            "CompanyName" => &mut s.company,
            "Copyright" => &mut s.copyright,
            "ProjectUri" => &mut s.project,
            "LicenseUri" => &mut s.license,
            "IconUri" => &mut s.icon,
            _ => &mut s.private,
        };
        *to = v;
    }
    for (n, l) in lists {
        match n {
            "ExternalModuleDependencies" => s.ext_modules = l,
            "RequiredScripts" => s.scripts = l,
            "ExternalScriptDependencies" => s.ext_scripts = l,
            "Tags" => s.tags = l,
            _ => s.notes = l.join("\r\n"),
        }
    }
    if cx.args.has("Guid") {
        s.guid = cx.args.val("Guid").to_string_lossy();
    }
    if cx.args.has("RequiredModules") {
        s.modules.clear();
        for v in cx.args.val("RequiredModules").to_vec() {
            if let Some(t) = module_text(cx.sh, &v, look)? {
                if t.contains(['\r', '\n']) {
                    return throw("System.ArgumentException", "A required module cannot contain a line break.", "InvalidRequiredModules", "InvalidArgument", v);
                }
                s.modules.push(t);
            }
        }
    }
    Ok(())
}
fn fresh(cx: &mut Cx, look: Look) -> R<Script> {
    let mut s = Script { version: if look == Look::New { "1.0.0.0" } else { "1.0" }.into(), author: std::env::var("USERNAME").unwrap_or_default(), guid: Value::Guid(rsh_core::dotnet::new_guid()).to_string_lossy(), ..Default::default() };
    apply(cx, &mut s, look)?;
    Ok(s)
}
fn save(p: &Path, t: &str) -> R<()> {
    io(super::repo::replace(p, t.as_bytes()), &p.to_string_lossy())
}
fn path_of(cx: &mut Cx) -> R<PathBuf> {
    let p = if cx.args.has("LiteralPath") { cx.str("LiteralPath") } else { cx.str("Path") }.unwrap_or_default();
    Ok(PathBuf::from(cx.sh.resolve_fs_path(&p)))
}
fn is_script(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ps1"))
}

// ---- PSResourceGet ----------------------------------------------------------------------------

const NS: &str = "Microsoft.PowerShell.PSResourceGet.UtilClasses";
const ARG: &str = "System.ArgumentException";
const NOT_PS1: &str = "Path needs to end with a .ps1 file. Example: C:/Users/john/x/MyScript.ps1";

fn no_block(p: &Path) -> String {
    format!("Could not parse '{}' as a PowerShell script due to it missing '<#PSScriptInfo #> block", p.display())
}
fn guard(cx: &mut Cx, who: &str) -> R<Option<PathBuf>> {
    let p = path_of(cx)?;
    if !is_script(&p) {
        cx.err(ARG, NOT_PS1, "InvalidPath", "InvalidArgument", me(who))?;
        return Ok(None);
    }
    if !p.is_file() {
        cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{}' because it does not exist.", p.display()), "PathNotFound", "ObjectNotFound", Value::string(p.display().to_string()))?;
        return Ok(None);
    }
    Ok(Some(p))
}

pub fn new(cx: &mut Cx) -> R<()> {
    let p = path_of(cx)?;
    if !is_script(&p) {
        return cx.err(ARG, NOT_PS1, "InvalidPath", "InvalidArgument", me("NewPSScriptFile"));
    }
    if p.exists() && !cx.switch("Force") {
        return cx.err(ARG, ".ps1 file at specified path already exists. Specify a different location or use -Force parameter to overwrite the .ps1 file.", "ScriptAtPathAlreadyExists", "InvalidArgument", me("NewPSScriptFile"));
    }
    let s = fresh(cx, Look::New)?;
    save(&p, &s.text(Look::New))
}
fn read(p: &Path) -> R<Result<Script, Flaw>> {
    let t = super::clixml::file_text(&io(std::fs::read(p), &p.to_string_lossy())?);
    Ok(parse(&t))
}
pub fn test(cx: &mut Cx) -> R<()> {
    let Some(p) = guard(cx, "TestPSScriptFileInfo")? else { return Ok(()) };
    let r = read(&p)?;
    if let Err(Flaw::Fields(l)) = &r {
        cx.sh.verbose(&format!("The script is missing: {}", l.join(", ")))?;
    }
    cx.write(Value::Bool(r.is_ok()))
}
pub fn get(cx: &mut Cx) -> R<()> {
    let Some(p) = guard(cx, "GetPSScriptFileInfo")? else { return Ok(()) };
    let s = match read(&p)? {
        Ok(s) => s,
        Err(f) => {
            let why = match f {
                Flaw::NoBlock => no_block(&p),
                Flaw::Fields(l) => format!("Missing or not valid: {}", l.join(", ")),
            };
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            return cx.err("System.Management.Automation.PSArgumentException", format!("Error: '{n}' script file is invalid. The script file must include Version, Guid, Description and Author properties. {why}"), "InvalidPSScriptFile", "InvalidArgument", me("GetPSScriptFileInfo"));
        }
    };
    let mut mods = vec![];
    for m in &s.modules {
        mods.push(module_spec(cx.sh, m)?);
    }
    let u = |t: &str| if t.is_empty() { Value::Null } else { uri(t) };
    let body: Vec<&str> = s.body.lines().collect();
    let v = obj(
        &format!("{NS}.PSScriptFileInfo"),
        [
            ("Name", Value::string(p.file_stem().unwrap_or_default().to_string_lossy().into_owned())),
            (
                "ScriptMetadataComment",
                obj(
                    &format!("{NS}.PSScriptMetadata"),
                    [
                        ("Version", Value::str(&s.version)),
                        ("Guid", rsh_core::num::parse_guid(&s.guid).map_or(Value::Null, Value::Guid)),
                        ("Author", Value::str(&s.author)),
                        ("CompanyName", Value::str(&s.company)),
                        ("Copyright", Value::str(&s.copyright)),
                        ("Tags", Value::strings(&s.tags)),
                        ("LicenseUri", u(&s.license)),
                        ("ProjectUri", u(&s.project)),
                        ("IconUri", u(&s.icon)),
                        ("ExternalModuleDependencies", Value::strings(&s.ext_modules)),
                        ("RequiredScripts", Value::strings(&s.scripts)),
                        ("ExternalScriptDependencies", Value::strings(&s.ext_scripts)),
                        ("ReleaseNotes", Value::str(&s.notes)),
                        ("PrivateData", Value::str(&s.private)),
                    ],
                ),
            ),
            ("ScriptHelpComment", obj(&format!("{NS}.PSScriptHelp"), [("Description", Value::str(&s.description)), ("HelpContent", Value::hash({
                let h = PsHash::table();
                s.help.iter().for_each(|(k, v)| h.set_str(k, Value::str(v)));
                h
            }))])),
            (
                "ScriptRequiresComment",
                obj(
                    &format!("{NS}.PSScriptRequires"),
                    [
                        ("RequiredModules", Value::array(mods)),
                        ("IsElevationRequired", Value::Bool(s.requires.iter().any(|r| r.to_ascii_lowercase().contains("-runasadministrator")))),
                        ("RequiredApplicationId", Value::Null),
                        ("RequiredAssemblies", Value::strings(Vec::<String>::new())),
                        ("RequiredPSEditions", Value::strings(requirement(&s, "-psedition"))),
                        ("RequiredPSVersion", requirement(&s, "-version").first().and_then(|v| rsh_core::dotnet::VersionObj::parse(v)).map_or(Value::Null, Value::native)),
                    ],
                ),
            ),
            ("ScriptContent", obj(&format!("{NS}.PSScriptContents"), [("ScriptContents", Value::strings(&body)), ("ContainsSignature", Value::Bool(signed(&s.body)))])),
        ],
    );
    cx.write(v)
}
/// Words after a switch of the other `#Requires` lines.
fn requirement(s: &Script, key: &str) -> Vec<String> {
    s.requires.iter().flat_map(|r| {
        let w: Vec<&str> = r.split_whitespace().collect();
        w.iter().position(|x| x.eq_ignore_ascii_case(key)).and_then(|i| w.get(i + 1)).map(|v| list(v)).unwrap_or_default()
    }).collect()
}
/// `ModuleSpecification`
fn module_spec(sh: &mut Shell, m: &str) -> R<Value> {
    let v = module_value(sh, m)?;
    let t = |k: &str| match &v {
        Value::Hash(h) => h.get_str(k).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let name = if let Value::Hash(_) = v { t("ModuleName") } else { v.clone() };
    let ver = |k: &str| rsh_core::dotnet::VersionObj::parse(&t(k).to_str()).map_or(Value::Null, Value::native);
    let text = match &v {
        Value::Hash(_) => module_text(sh, &v, Look::New)?.unwrap_or_default(),
        _ => name.to_string_lossy(),
    };
    let o = obj("Microsoft.PowerShell.Commands.ModuleSpecification", [("Name", name.clone()), ("Guid", t("GUID")), ("Version", ver("ModuleVersion")), ("MaximumVersion", t("MaximumVersion")), ("RequiredVersion", ver("RequiredVersion")), ("ToString", Value::string(text))]);
    Ok(o)
}
fn signed(t: &str) -> bool {
    t.lines().any(|l| l.trim().eq_ignore_ascii_case("# SIG # Begin signature block"))
}
fn unsigned(t: &str) -> String {
    let at = t.to_ascii_lowercase().find("# sig # begin signature block").unwrap_or(t.len());
    format!("{}\r\n", t[..at].trim_end())
}

pub fn update(cx: &mut Cx) -> R<()> {
    let Some(p) = guard(cx, "UpdatePSScriptFileInfo")? else { return Ok(()) };
    let mut s = match read(&p)? {
        Ok(s) => s,
        Err(Flaw::NoBlock) => return cx.err("System.InvalidOperationException", no_block(&p), "MissingEndBracketToHelpInfoCommentParseError", "ParserError", Value::Null),
        Err(Flaw::Fields(l)) => return cx.err(ARG, format!("The metadata of '{}' is not complete: {}.", p.display(), l.join(", ")), "InvalidPSScriptFile", "InvalidArgument", me("UpdatePSScriptFileInfo")),
    };
    if signed(&s.body) {
        if !cx.switch("RemoveSignature") {
            return cx.err("System.InvalidOperationException", "This script contains a signature and cannot be updated without invalidating the current script signature. To update script file, run cmdlet with -RemoveSignature", "ScriptToBeUpdatedContainsSignature", "InvalidOperation", Value::Null);
        }
        cx.sh.warn("The signature of the script was removed. Sign the script again to restore it.")?;
        s.body = unsigned(&s.body);
    }
    apply(cx, &mut s, Look::New)?;
    save(&p, &s.text(Look::New))
}

// ---- PowerShellGet -----------------------------------------------------------------------------------

/// The object `Test-ScriptFileInfo` returns.
fn info(sh: &mut Shell, p: &Path, s: &Script) -> R<Value> {
    let t = |s: &str| if s.is_empty() { Value::Null } else { Value::str(s) };
    let l = |v: &[String], one: bool| match v.len() {
        0 => Value::Null,
        1 if one => Value::str(&v[0]),
        _ => Value::array(v.iter().map(Value::str).collect()),
    };
    let u = |t: &str| if t.is_empty() { Value::Null } else { uri(t) };
    let mut mods = vec![];
    for m in &s.modules {
        mods.push(module_spec(sh, m)?);
    }
    let low = |f: &dyn Fn(&Value) -> bool| functions(&s.body).into_iter().map(|(w, n)| (w, Value::string(n))).filter(|x| f(&Value::Bool(x.0))).map(|x| x.1).collect::<Vec<_>>();
    let fun = low(&|v| !v.truthy());
    let flows = low(&|v| v.truthy());
    let all: Vec<Value> = fun.iter().chain(&flows).cloned().collect();
    let arr = |v: Vec<Value>| if v.is_empty() { Value::Null } else if v.len() == 1 { v[0].clone() } else { Value::array(v) };
    let notes: Vec<String> = s.notes.lines().map(String::from).collect();
    let o = PsObject::custom();
    for (k, v) in [
        ("Name", Value::string(p.file_stem().unwrap_or_default().to_string_lossy().into_owned())),
        ("Version", Value::str(&s.version)),
        ("Guid", rsh_core::num::parse_guid(&s.guid).map_or(Value::Null, Value::Guid)),
        ("Path", Value::string(p.display().to_string())),
        ("ScriptBase", Value::string(p.parent().map(|d| d.display().to_string()).unwrap_or_default())),
        ("Description", Value::str(&s.description)),
        ("Author", Value::str(&s.author)),
        ("CompanyName", t(&s.company)),
        ("Copyright", t(&s.copyright)),
        ("Tags", l(&s.tags, false)),
        ("ReleaseNotes", l(&notes, false)),
        ("RequiredModules", if mods.is_empty() { Value::Null } else { Value::array(mods) }),
        ("ExternalModuleDependencies", l(&s.ext_modules, true)),
        ("RequiredScripts", l(&s.scripts, true)),
        ("ExternalScriptDependencies", l(&s.ext_scripts, true)),
        ("LicenseUri", u(&s.license)),
        ("ProjectUri", u(&s.project)),
        ("IconUri", u(&s.icon)),
        ("DefinedCommands", arr(all)),
        ("DefinedFunctions", arr(fun)),
        ("DefinedWorkflows", arr(flows)),
        ("PrivateData", t(&s.private)),
    ] {
        o.add(k, v);
    }
    o.add_type("Microsoft.PowerShell.Commands.PSScriptInfo");
    Ok(Value::Obj(Rc::new(o)))
}
/// Functions a script defines at its top level; `true` for workflows.
fn functions(t: &str) -> Vec<(bool, String)> {
    let mut depth = 0i32;
    let mut o = vec![];
    for l in t.lines() {
        let w = l.trim_start();
        if depth == 0 {
            for (k, flow) in [("function ", false), ("filter ", false), ("workflow ", true)] {
                if w.get(..k.len()).is_some_and(|x| x.eq_ignore_ascii_case(k)) {
                    let n: String = w[k.len()..].trim_start().chars().take_while(|c| !c.is_whitespace() && !matches!(c, '{' | '(')).collect();
                    if !n.is_empty() {
                        o.push((flow, n));
                    }
                }
            }
        }
        depth = (depth + l.matches('{').count() as i32 - l.matches('}').count() as i32).max(0);
    }
    o
}

fn old_guard(cx: &mut Cx) -> R<PathBuf> {
    let p = path_of(cx)?;
    let shown = p.display().to_string();
    if !p.is_file() {
        return throw("System.InvalidOperationException", format!("Cannot find the path '{shown}' because it does not exist."), "PathNotFound", "InvalidOperation", Value::Null);
    }
    if !is_script(&p) {
        return throw(ARG, format!("The path '{shown}' is not valid. The value of the Path argument must resolve to a single file that has a '.ps1' extension. Change the value of the Path argument to point to a valid ps1 file, and then try again."), "InvalidScriptFilePath", "InvalidArgument", Value::string(shown));
    }
    Ok(p)
}
pub fn old_test(cx: &mut Cx) -> R<()> {
    let p = match old_guard(cx) {
        Ok(p) => p,
        r => return cx.soften(r).map(|_| ()),
    };
    let shown = p.display().to_string();
    let s = match read(&p)? {
        Ok(s) => s,
        Err(Flaw::NoBlock) => return cx.err(ARG, format!("PSScriptInfo is not specified in the script file '{shown}'. You can use the Update-ScriptFileInfo with -Force or New-ScriptFileInfo cmdlet to add the PSScriptInfo to the script file."), "MissingPSScriptInfo", "InvalidArgument", Value::string(shown)),
        Err(Flaw::Fields(l)) => {
            return cx.err(ARG, format!("Script '{shown}' is missing required metadata properties. Verify that the script file has Version, Guid, Description and Author properties. You can use the Update-ScriptFileInfo or New-ScriptFileInfo cmdlet to add or update the PSScriptInfo to the script file. Missing: {}.", l.join(", ")), "MissingRequiredPSScriptInfoProperties", "InvalidArgument", Value::string(shown))
        }
    };
    let v = info(cx.sh, &p, &s)?;
    cx.write(v)
}
pub fn old_new(cx: &mut Cx) -> R<()> {
    let given = cx.args.has("Path");
    let mut s = fresh(cx, Look::Old)?;
    s.body = "Param()\r\n\r\n".into();
    let t = s.old_file();
    if given {
        let p = path_of(cx)?;
        let shown = p.display().to_string();
        if !is_script(&p) {
            return throw(ARG, format!("The path '{shown}' is not valid. The value of the Path argument must resolve to a single file that has a '.ps1' extension. Change the value of the Path argument to point to a valid ps1 file, and then try again."), "InvalidScriptFilePath", "InvalidArgument", Value::string(shown));
        }
        if p.exists() && !cx.switch("Force") {
            return cx.err(ARG, format!("The specified script file '{shown}' already exists."), "ScriptFileExist", "InvalidArgument", Value::string(shown));
        }
        if !cx.should_process(&shown, "New-ScriptFileInfo")? {
            return Ok(());
        }
        save(&p, &(t.clone() + "\r\n"))?;
        if !cx.switch("PassThru") {
            return Ok(());
        }
    } else if !cx.should_process("", "New-ScriptFileInfo")? {
        return Ok(());
    }
    cx.write(Value::string(t))
}
pub fn old_update(cx: &mut Cx) -> R<()> {
    let p = old_guard(cx)?;
    let shown = p.display().to_string();
    let text = super::clixml::file_text(&io(std::fs::read(&p), &shown)?);
    let force = cx.switch("Force");
    if signed(&text) && !force {
        return cx.err(ARG, format!("The script file '{shown}' is signed. Use -Force to update it; its signature is removed then."), "ScriptFileIsSigned", "InvalidArgument", Value::string(shown));
    }
    let text = if signed(&text) { unsigned(&text) } else { text };
    let out = match parse(&text) {
        Ok(mut s) => {
            let desc = s.description.clone();
            let mods = s.modules.clone();
            apply(cx, &mut s, Look::Old)?;
            // Only the metadata comment is replaced; the rest stays as written.
            let a = text.to_ascii_lowercase().find("<#psscriptinfo").unwrap_or(0);
            let b = text[a..].find("#>").map_or(text.len(), |i| a + i + 2);
            let head = text[..a].trim_end();
            let mut rest = text[b..].trim_start_matches([' ', '\t', '\r', '\n']).to_string();
            if s.modules != mods {
                let kept: Vec<&str> = rest.split_inclusive('\n').filter(|l| !l.trim_start().to_ascii_lowercase().starts_with("#requires -module")).collect();
                rest = kept.concat().trim_start().to_string();
            }
            if s.description != desc {
                rest = rest.replacen(&desc, &s.description, 1);
            }
            let req: String = if s.modules != mods { s.modules.iter().map(|m| format!("#Requires -Module {m}\r\n")).collect() } else { String::new() };
            format!("{head}{} \r\n\r\n{req}\r\n\r\n{rest}", s.text(Look::Old))
        }
        Err(_) if force => {
            if !cx.args.has("Description") {
                return throw(ARG, "The description of the script is missing. Specify it with -Description.", "MissingDescription", "InvalidArgument", Value::Null);
            }
            let mut s = fresh(cx, Look::Old)?;
            s.body = text.clone();
            s.old_file()
        }
        Err(_) => return cx.err(ARG, format!("PSScriptInfo is not specified in the script file '{shown}'. You can use the Update-ScriptFileInfo with -Force or New-ScriptFileInfo cmdlet to add the PSScriptInfo to the script file."), "MissingPSScriptInfo", "InvalidArgument", Value::string(shown)),
    };
    if !cx.should_process(&shown, "Update-ScriptFileInfo")? {
        return Ok(());
    }
    save(&p, &out)?;
    if cx.switch("PassThru") {
        cx.write(Value::string(out))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_survives_a_round_trip() {
        let s = Script {
            version: "1.2.3-b1".into(),
            guid: "11111111-2222-3333-4444-555555555555".into(),
            author: "Me".into(),
            tags: vec!["a".into(), "b".into()],
            notes: "x\r\ny".into(),
            description: "Two\r\nlines".into(),
            modules: vec!["@{ ModuleName = 'A'; ModuleVersion = '1.0' }".into(), "B".into()],
            requires: vec!["#Requires -Version 7".into()],
            help: vec![("EXAMPLE".into(), "do it".into())],
            body: "param($x)\r\n<# .DESCRIPTION no #>\r\n1\r\n".into(),
            ..Default::default()
        };
        for t in [s.text(Look::New), s.old_file()] {
            let Ok(p) = parse(&t) else { panic!("{t}") };
            assert_eq!((p.version.as_str(), p.notes.as_str(), p.description.as_str(), p.tags.len()), ("1.2.3-b1", "x\r\ny", "Two\r\nlines", 2));
            assert_eq!((p.modules, p.requires, p.body), (s.modules.clone(), s.requires.clone(), s.body.clone()));
        }
        assert_eq!(parse(&s.text(Look::New)).ok().unwrap().text(Look::New), s.text(Look::New));
    }

    #[test]
    fn flaws_are_named() {
        assert!(matches!(parse("1"), Err(Flaw::NoBlock)));
        assert!(matches!(parse("<#PSScriptInfo\n.VERSION 1.0"), Err(Flaw::NoBlock)));
        assert!(matches!(parse("<#PSScriptInfo\n.VERSION x\n.AUTHOR a\n#>"), Err(Flaw::Fields(l)) if l == ["Version", "Guid", "Description"]));
        assert_eq!(functions("function a { function b {} }\nfilter c {}\nworkflow d{}").len(), 3);
    }
}
