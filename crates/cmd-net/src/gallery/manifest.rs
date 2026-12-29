//! `Update-PSModuleManifest` and `Update-ModuleManifest`.

use super::script::Look;
use rsh_core::datetime::{format, DateTime};
use rsh_core::error::throw;
use rsh_core::pipeline::Cx;
use rsh_core::value::*;
use std::path::Path;

#[derive(Clone, Copy, PartialEq)]
enum Form {
    Text,
    List,
    Modules,
}
use Form::*;

/// Entries in the order of the file with the comment above each.
const ENTRIES: &[(&str, Form, &str)] = &[
    ("RootModule", Text, "Script module or binary module file associated with this manifest."),
    ("ModuleVersion", Text, "Version number of this module."),
    ("CompatiblePSEditions", List, "Supported PSEditions"),
    ("GUID", Text, "ID used to uniquely identify this module"),
    ("Author", Text, "Author of this module"),
    ("CompanyName", Text, "Company or vendor of this module"),
    ("Copyright", Text, "Copyright statement for this module"),
    ("Description", Text, "Description of the functionality provided by this module"),
    ("PowerShellVersion", Text, "Minimum version of the PowerShell engine required by this module"),
    ("PowerShellHostName", Text, "Name of the PowerShell host required by this module"),
    ("PowerShellHostVersion", Text, "Minimum version of the PowerShell host required by this module"),
    ("DotNetFrameworkVersion", Text, "Minimum version of Microsoft .NET Framework required by this module. This prerequisite is valid for the PowerShell Desktop edition only."),
    ("ClrVersion", Text, "Minimum version of the common language runtime (CLR) required by this module. This prerequisite is valid for the PowerShell Desktop edition only."),
    ("ProcessorArchitecture", Text, "Processor architecture (None, X86, Amd64) required by this module"),
    ("RequiredModules", Modules, "Modules that must be imported into the global environment prior to importing this module"),
    ("RequiredAssemblies", List, "Assemblies that must be loaded prior to importing this module"),
    ("ScriptsToProcess", List, "Script files (.ps1) that are run in the caller's environment prior to importing this module."),
    ("TypesToProcess", List, "Type files (.ps1xml) to be loaded when importing this module"),
    ("FormatsToProcess", List, "Format files (.ps1xml) to be loaded when importing this module"),
    ("NestedModules", Modules, "Modules to import as nested modules of the module specified in RootModule/ModuleToProcess"),
    ("FunctionsToExport", List, "Functions to export from this module, for best performance, do not use wildcards and do not delete the entry, use an empty array if there are no functions to export."),
    ("CmdletsToExport", List, "Cmdlets to export from this module, for best performance, do not use wildcards and do not delete the entry, use an empty array if there are no cmdlets to export."),
    ("VariablesToExport", List, "Variables to export from this module"),
    ("AliasesToExport", List, "Aliases to export from this module, for best performance, do not use wildcards and do not delete the entry, use an empty array if there are no aliases to export."),
    ("DscResourcesToExport", List, "DSC resources to export from this module"),
    ("ModuleList", Modules, "List of all modules packaged with this module"),
    ("FileList", List, "List of all files packaged with this module"),
];
/// Entries of `PrivateData.PSData`.
const DATA: &[(&str, Form, &str)] = &[
    ("Tags", List, "Tags applied to this module. These help with module discovery in online galleries."),
    ("LicenseUri", Text, "A URL to the license for this module."),
    ("ProjectUri", Text, "A URL to the main website for this project."),
    ("IconUri", Text, "A URL to an icon representing this module."),
    ("ReleaseNotes", Text, "ReleaseNotes of this module"),
    ("Prerelease", Text, "Prerelease string of this module"),
    ("RequireLicenseAcceptance", Text, "Flag to indicate whether the module requires explicit user acceptance for install/update/save"),
    ("ExternalModuleDependencies", List, "External dependent modules of this module"),
];

fn quote(t: &str) -> String {
    format!("'{}'", t.replace('\'', "''"))
}
/// A value as data literal; objects of other kinds become text.
fn literal(v: &Value) -> String {
    match v {
        Value::Bool(b) => format!("${b}"),
        Value::Null | Value::Empty => "$null".into(),
        Value::Array(_) => format!("@({})", v.to_vec().iter().map(literal).collect::<Vec<_>>().join(", ")),
        Value::Hash(h) => format!("@{{{}}}", h.entries().iter().map(|(k, v)| format!("{} = {}", quote(&k.to_string_lossy()), literal(v))).collect::<Vec<_>>().join("; ")),
        v => quote(&v.to_string_lossy()),
    }
}
fn module(v: &Value) -> String {
    match v {
        Value::Hash(h) => {
            let keys = ["ModuleName", "GUID", "ModuleVersion", "RequiredVersion", "MaximumVersion"];
            let l: String = keys.iter().filter_map(|k| h.get_str(k).map(|v| format!("{k} = {}; ", quote(&v.to_string_lossy())))).collect();
            format!("@{{{l}}}")
        }
        v => quote(&v.to_string_lossy()),
    }
}
/// Names side by side, continued on a new line after 80 characters.
fn listed(v: &Value, look: Look) -> String {
    let l: Vec<String> = v.to_vec().iter().filter(|x| !x.is_null()).map(|x| quote(&x.to_string_lossy())).collect();
    if l.is_empty() {
        return "@()".into();
    }
    if look == Look::Old {
        return l.join(",");
    }
    let (mut o, mut at) = (String::new(), 15);
    for (i, q) in l.iter().enumerate() {
        if i > 0 {
            o += ", ";
        }
        at += q.chars().count() + 2;
        if at > 80 && i > 0 {
            o += "\r\n               ";
            at = 15 + q.chars().count();
        }
        o += q;
    }
    o
}

struct Fields {
    top: Vec<(&'static str, Value)>,
    data: Vec<(&'static str, Value)>,
    /// Private data besides `PSData`.
    more: Vec<(String, Value)>,
    /// `PSData` entries without a comment of their own.
    extra: Vec<(String, Value)>,
}

fn known(l: &'static [(&'static str, Form, &'static str)], k: &str) -> Option<&'static str> {
    l.iter().find(|e| e.0.eq_ignore_ascii_case(k)).map(|e| e.0)
}

fn render(name: &str, f: &Fields, look: Look) -> String {
    let n = "\r\n";
    let get = |l: &[(&str, Value)], k: &str| l.iter().find(|x| x.0 == k).map(|x| x.1.clone());
    let author = get(&f.top, "Author").unwrap_or_default().to_string_lossy();
    let day = format(&DateTime::now(), "d", &rsh_core::culture::current());
    let mut o = format!("#{n}# Module manifest for module {}{n}#{n}# Generated by: {author}{n}#{n}# Generated on: {day}{n}#{n}{n}@{{{n}{n}", quote(name));
    let show = |v: &Value, form: Form| match form {
        Text => {
            let l = v.to_vec();
            match v {
                Value::Bool(_) => literal(v),
                _ => quote(&l.iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join("\r\n")),
            }
        }
        List => listed(v, look),
        Modules => {
            let l: Vec<String> = v.to_vec().iter().filter(|x| !x.is_null()).map(module).collect();
            if l.is_empty() { "@()".into() } else { l.join(", \r\n               ") }
        }
    };
    let line = |o: &mut String, pad: &str, e: &(&str, Form, &str), v: Option<Value>| {
        *o += &format!("{pad}# {}{n}{pad}", e.2);
        *o += &match v {
            Some(v) => format!("{} = {}{n}{n}", e.0, show(&v, e.1)),
            None => format!("# {} = {}{n}{n}", e.0, if e.0 == "RequireLicenseAcceptance" { "$false" } else if e.1 == Text { "''" } else { "@()" }),
        };
    };
    for e in ENTRIES {
        line(&mut o, "", e, get(&f.top, e.0));
    }
    o += &format!("# Private data to pass to the module specified in RootModule/ModuleToProcess. This may also contain a PSData hashtable with additional module metadata used by PowerShell.{n}PrivateData = @{{{n}{n}");
    let mut own = String::new();
    for (k, v) in &f.more {
        let key = if k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') { k.clone() } else { quote(k) };
        own += &if look == Look::New { format!("    # {}{n}    {key} = {}{n}{n}", k.replace(['\r', '\n'], " "), literal(v)) } else { format!("    #{} of this module{n}    {key} = {}{n}{n}", k.replace(['\r', '\n'], " "), literal(v)) };
    }
    if look == Look::Old {
        o += &own;
    }
    o += &format!("    PSData = @{{{n}{n}");
    for e in DATA {
        line(&mut o, "        ", e, get(&f.data, e.0));
    }
    for (k, v) in &f.extra {
        o += &format!("        {} = {}{n}{n}", quote(k), literal(v));
    }
    o += &format!("    }} # End of PSData hashtable{n}{n}");
    if look == Look::New {
        o += n;
        o += &own;
    }
    o += &format!("}} # End of PrivateData hashtable{n}{n}");
    for e in [("HelpInfoURI", Text, "HelpInfo URI of this module"), ("DefaultCommandPrefix", Text, "Default prefix for commands exported from this module. Override the default prefix using Import-Module -Prefix.")] {
        line(&mut o, "", &e, get(&f.top, e.0));
    }
    o + "}\r\n\r\n"
}

pub fn update(cx: &mut Cx, look: Look) -> R<()> {
    let given = cx.str("Path").unwrap_or_default();
    let p = cx.sh.resolve_fs_path(&given);
    if !Path::new(&p).is_file() {
        let m = format!("Cannot find path '{p}' because it does not exist.");
        return if look == Look::New {
            cx.err("System.Management.Automation.ItemNotFoundException", m, "PathNotFound", "ObjectNotFound", Value::str(&p))
        } else {
            throw("System.Management.Automation.ItemNotFoundException", m, "PathNotFound", "ObjectNotFound", Value::str(&p))
        };
    }
    if !p.to_ascii_lowercase().ends_with(".psd1") {
        return throw("System.ArgumentException", format!("The specified file '{p}' is not a module manifest (.psd1)."), "InvalidModuleManifestFilePath", "InvalidArgument", Value::str(&p));
    }
    let Value::Hash(h) = cx.sh.read_data_file(&p)? else {
        return throw("System.IO.InvalidDataException", format!("The module manifest '{p}' does not contain a hashtable."), "InvalidModuleManifest", "InvalidData", Value::str(&p));
    };
    let mut f = Fields { top: vec![], data: vec![], more: vec![], extra: vec![] };
    let private = |v: &Value, f: &mut Fields| {
        let Value::Hash(p) = v else { return };
        for (k, v) in p.entries() {
            let k = k.to_string_lossy();
            match (&v, k.eq_ignore_ascii_case("PSData")) {
                (Value::Hash(d), true) => {
                    for (k, v) in d.entries().into_iter().filter(|x| !x.1.is_null()) {
                        let k = k.to_string_lossy();
                        match known(DATA, &k) {
                            Some(k) => f.data.push((k, v)),
                            None => f.extra.push((k, v)),
                        }
                    }
                }
                _ => f.more.push((k, v)),
            }
        }
    };
    for (k, v) in h.entries() {
        let k = k.to_string_lossy();
        let k = if k.eq_ignore_ascii_case("ModuleToProcess") { "RootModule".into() } else { k };
        if k.eq_ignore_ascii_case("PrivateData") {
            private(&v, &mut f);
        } else if let Some(k) = known(ENTRIES, &k).or_else(|| ["HelpInfoURI", "DefaultCommandPrefix"].into_iter().find(|x| x.eq_ignore_ascii_case(&k))) {
            f.top.push((k, v));
        }
    }
    // Parameters replace what the file says.
    fn put(l: &mut Vec<(&'static str, Value)>, k: &'static str, v: Value) {
        l.retain(|x| x.0 != k);
        l.push((k, v));
    }
    if cx.args.has("PrivateData") {
        (f.more, f.extra) = (vec![], vec![]);
        let v = cx.args.val("PrivateData").clone();
        private(&v, &mut f);
    }
    for k in ENTRIES.iter().map(|e| e.0).chain(["HelpInfoURI", "DefaultCommandPrefix"]) {
        if cx.args.has(k) {
            let v = cx.args.val(k).clone();
            put(&mut f.top, k, v);
        }
    }
    for k in DATA.iter().map(|e| e.0) {
        if cx.args.has(k) {
            let v = if k == "RequireLicenseAcceptance" { Value::Bool(cx.switch(k)) } else { cx.args.val(k).clone() };
            put(&mut f.data, k, v);
        }
    }
    let has = |f: &Fields, k: &str| f.top.iter().any(|x| x.0 == k);
    let author = f.top.iter().find(|x| x.0 == "Author").map(|x| x.1.to_string_lossy()).unwrap_or_default();
    let star = || Value::str(if look == Look::New { "*" } else { "" });
    let mut fill = vec![("CompanyName", Value::str(if look == Look::New { "Unknown" } else { "" })), ("Copyright", Value::string(format!("(c) {author}. All rights reserved.")))];
    for k in ["FunctionsToExport", "CmdletsToExport", "AliasesToExport"] {
        fill.push((k, if look == Look::New { star() } else { Value::array(vec![]) }));
    }
    if look == Look::New {
        fill.push(("VariablesToExport", star()));
    }
    for (k, v) in fill {
        if !has(&f, k) {
            f.top.push((k, v));
        }
    }
    // An empty prerelease or address is the same as none.
    f.data.retain(|x| !matches!(&x.1, Value::Str(s) if s.is_empty()));
    let name = Path::new(&p).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let text = render(&name, &f, look);
    if look == Look::Old && !cx.should_process(&p, "Update-ModuleManifest")? {
        return Ok(());
    }
    // The result must be readable again before it replaces the old file.
    let tmp = rsh_core::error::io(super::res::Scratch::new(), &p)?;
    let probe = tmp.0.join("m.psd1").to_string_lossy().into_owned();
    rsh_core::error::io(std::fs::write(&probe, &text), &probe)?;
    cx.sh.read_data_file(&probe)?;
    rsh_core::error::io(super::repo::replace(Path::new(&p), text.as_bytes()), &p)?;
    if cx.switch("PassThru") {
        cx.write(Value::string(text))?;
    }
    Ok(())
}
