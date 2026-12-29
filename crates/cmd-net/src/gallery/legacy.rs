//! PowerShellGet 2 and PackageManagement on top of the same engine.

use super::clixml::{self, Body, X};
use super::feed::{folder_of, Api, Feed, Kind, Pkg, Query, Repo, Trouble};
use super::install::{self, Dest, Installed, Style};
use super::nupkg;
use super::repo::{self, GALLERY};
use super::res::{self, uri, Answers, Scratch, Ways};
use super::version::{Range, Ver, Want};
use crate::web::login_of;
use rsh_core::dotnet::UriObj;
use rsh_core::error::{io, throw};
use rsh_core::format::{col, Get::{F, P}, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::Proc, Cx};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::io::{Error, ErrorKind, Result as Io};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const EX: &str = "System.Exception";
const ARG: &str = "System.ArgumentException";
const ITEM: &str = "Microsoft.PowerShell.Commands.PSRepositoryItemInfo";
const PSREPO: &str = "Microsoft.PowerShell.Commands.PSRepository";
const NUGET: &str = "https://api.nuget.org/v3/index.json";

// ---- the settings file ----------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Source {
    pub name: String,
    pub source: String,
    pub publish: String,
    pub scripts: String,
    pub script_publish: String,
    pub trusted: bool,
}
pub fn store() -> PathBuf {
    repo::local_data().join("Microsoft").join("Windows").join("PowerShell").join("PowerShellGet").join("PSRepositories.xml")
}
fn gallery() -> Source {
    let p = format!("{GALLERY}/package/");
    Source { name: "PSGallery".into(), source: GALLERY.into(), publish: p.clone(), scripts: format!("{GALLERY}/items/psscript"), script_publish: p, trusted: false }
}
pub fn load(p: &Path) -> Io<Vec<Source>> {
    let b = match std::fs::read(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![gallery()]),
        r => r?,
    };
    let bad = || Error::new(ErrorKind::InvalidData, format!("The repository settings in '{}' could not be read.", p.display()));
    let Some(Value::Hash(h)) = clixml::read(&clixml::file_text(&b)) else { return Err(bad()) };
    let mut l = vec![];
    for (_, v) in h.entries() {
        let Value::Obj(o) = v else { continue };
        let t = |n: &str| o.note(n).map(|v| v.to_string_lossy()).unwrap_or_default();
        l.push(Source { name: t("Name"), source: t("SourceLocation"), publish: t("PublishLocation"), scripts: t("ScriptSourceLocation"), script_publish: t("ScriptPublishLocation"), trusted: t("InstallationPolicy").eq_ignore_ascii_case("Trusted") });
    }
    l.retain(|s| !s.name.is_empty() && !s.source.is_empty());
    Ok(l)
}
fn save(p: &Path, l: &[Source]) -> Io<()> {
    const T: &[&str] = &[PSREPO, "System.Management.Automation.PSCustomObject", "System.Object"];
    const SW: &[&str] = &["System.Management.Automation.SwitchParameter", "System.ValueType", "System.Object"];
    let one = |s: &Source| {
        let t = |v: &str| X::opt(v);
        let sw = X::O(SW, Some(if s.trusted { "True" } else { "False" }.into()), Body::Props(vec![("IsPresent".into(), X::B(s.trusted))]));
        X::O(
            T,
            None,
            Body::Notes(
                [
                    ("Name", t(&s.name)),
                    ("SourceLocation", t(&s.source)),
                    ("PublishLocation", t(&s.publish)),
                    ("ScriptSourceLocation", t(&s.scripts)),
                    ("ScriptPublishLocation", t(&s.script_publish)),
                    ("Trusted", sw),
                    ("Registered", X::B(true)),
                    ("InstallationPolicy", X::S(policy(s).into())),
                    ("PackageManagementProvider", X::S("NuGet".into())),
                    ("ProviderOptions", X::O(clixml::TABLE, None, Body::Dict(vec![]))),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            ),
        )
    };
    let t = clixml::write(&X::O(clixml::ORDERED, None, Body::Dict(l.iter().map(|s| (s.name.clone(), one(s))).collect())));
    // UTF-16 with a mark, so that Windows PowerShell reads it as well.
    let b: Vec<u8> = std::iter::once(0xfeff).chain(t.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    repo::replace(p, &b)
}
fn policy(s: &Source) -> &'static str {
    if s.trusted { "Trusted" } else { "Untrusted" }
}
fn read() -> R<Vec<Source>> {
    load(&store()).or_else(|e| throw("System.InvalidOperationException", e.to_string(), "RepositoryStoreError", "ReadError", Value::Null))
}
fn write(l: &[Source]) -> R<()> {
    save(&store(), l).or_else(|e| throw("System.InvalidOperationException", format!("The repository settings could not be saved: {e}"), "RepositoryStoreError", "WriteError", Value::Null))
}

// ---- repositories --------------------------------------------------------------------------

/// A `PSCustomObject` with an additional type name.
fn record<const N: usize>(ty: &str, l: [(&str, Value); N]) -> Value {
    let o = PsObject::custom();
    for (k, v) in l {
        o.add(k, v);
    }
    if !ty.is_empty() {
        o.add_type(ty);
    }
    Value::Obj(Rc::new(o))
}
fn text(t: &str) -> Value {
    if t.is_empty() { Value::Null } else { Value::str(t) }
}
fn show(s: &Source) -> Value {
    record(
        PSREPO,
        [
            ("Name", Value::str(&s.name)),
            ("SourceLocation", Value::str(&s.source)),
            ("Trusted", Value::Bool(s.trusted)),
            ("Registered", Value::Bool(true)),
            ("InstallationPolicy", Value::str(policy(s))),
            ("PackageManagementProvider", Value::str("NuGet")),
            ("PublishLocation", text(&s.publish)),
            ("ScriptSourceLocation", text(&s.scripts)),
            ("ScriptPublishLocation", text(&s.script_publish)),
            ("ProviderOptions", Value::hash(PsHash::table())),
        ],
    )
}
fn cmdlet(n: &str) -> Value {
    obj(&format!("Microsoft.PowerShell.PackageManagement.Cmdlets.{n}"), [])
}
/// Sources by name; unknown names are reported.
fn pick(cx: &mut Cx, names: &[Rc<str>]) -> R<Vec<Source>> {
    let all = read()?;
    if names.is_empty() {
        return Ok(all);
    }
    let mut o: Vec<Source> = vec![];
    for n in names {
        let w = Wildcard::new(n, true);
        let l: Vec<&Source> = all.iter().filter(|s| w.is_match(&s.name)).collect();
        if l.is_empty() && !Wildcard::has_wildcards(n) {
            cx.err(EX, format!("Unable to find repository '{n}'. Use Get-PSRepository to see all available repositories."), "SourceNotFound", "ObjectNotFound", cmdlet("GetPackageSource"))?;
        }
        for s in l {
            if !o.contains(s) {
                o.push(s.clone());
            }
        }
    }
    Ok(o)
}
fn get_repo(cx: &mut Cx) -> R<()> {
    let n = cx.args.strs("Name");
    let l = pick(cx, &n)?;
    cx.write_all(l.iter().map(show))
}
fn location(cx: &mut Cx, t: &str, what: &str) -> R<String> {
    let u = UriObj::new(t);
    let p = match u.scheme.as_str() {
        "http" | "https" if !u.host.is_empty() => return Ok(t.trim_end_matches('/').to_string()),
        "file" => folder_of(t),
        "" => cx.sh.resolve_fs_path(t),
        _ => String::new(),
    };
    if Path::new(&p).is_dir() {
        return Ok(p);
    }
    throw(ARG, format!("The specified Uri '{t}' for parameter '{what}' is an invalid Web Uri. Please ensure that it meets the Web Uri requirements."), "InvalidWebUri", "InvalidArgument", Value::str(t))
}
/// Applies the location parameters to a source.
fn change(cx: &mut Cx, s: &mut Source) -> R<()> {
    for (n, i) in [("SourceLocation", 0), ("Location", 0), ("NewLocation", 0), ("PublishLocation", 1), ("ScriptSourceLocation", 2), ("ScriptPublishLocation", 3)] {
        if let Some(t) = cx.str(n).filter(|t| !t.is_empty() && !(n == "Location" && cx.args.has("NewLocation"))) {
            let v = location(cx, &t, n)?;
            match i {
                0 => s.source = v,
                1 => s.publish = v,
                2 => s.scripts = v,
                _ => s.script_publish = v,
            }
        }
    }
    if let Some(p) = cx.str("InstallationPolicy") {
        s.trusted = p.eq_ignore_ascii_case("Trusted");
    }
    if cx.args.has("Trusted") {
        s.trusted = cx.switch("Trusted");
    }
    Ok(())
}
fn register_repo(cx: &mut Cx) -> R<()> {
    let mut all = read()?;
    let mut s = if cx.switch("Default") { gallery() } else { Source { name: cx.str("Name").unwrap_or_default().to_string(), ..Default::default() } };
    if s.name.is_empty() || Wildcard::has_wildcards(&s.name) {
        return throw(ARG, format!("The repository name '{}' cannot be empty and cannot contain wildcards.", s.name), "RepositoryNameContainsWildCards", "InvalidArgument", Value::str(&s.name));
    }
    if !cx.switch("Default") && s.name.eq_ignore_ascii_case("PSGallery") {
        return throw(ARG, "Use 'Register-PSRepository -Default' to register the PSGallery repository.", "UseDefaultParameterSetOnRegisterPSRepository", "InvalidArgument", Value::str(&s.name));
    }
    change(cx, &mut s)?;
    if let Some(o) = all.iter().find(|o| o.name.eq_ignore_ascii_case(&s.name) || o.source.eq_ignore_ascii_case(&s.source)) {
        let m = if o.name.eq_ignore_ascii_case(&s.name) { format!("The repository '{}' already exists. To change it, run Set-PSRepository.", o.name) } else { format!("The repository could not be registered because there exists a registered repository with Name '{}' and SourceLocation '{}'.", o.name, o.source) };
        return throw(ARG, m, "RepositoryAlreadyRegistered", "ResourceExists", Value::str(&s.name));
    }
    all.push(s);
    write(&all)
}
fn set_repo(cx: &mut Cx) -> R<()> {
    let n = cx.str("Name").unwrap_or_default();
    let mut all = read()?;
    let Some(i) = all.iter().position(|s| s.name.eq_ignore_ascii_case(&n)) else {
        return throw(ARG, format!("No repository with the name '{n}' was found."), "RepositoryNotFound", "ObjectNotFound", Value::str(&*n));
    };
    if all[i].name.eq_ignore_ascii_case("PSGallery") && ["SourceLocation", "PublishLocation", "ScriptSourceLocation", "ScriptPublishLocation"].iter().any(|p| cx.args.has(p)) {
        return throw(ARG, "The PSGallery repository has pre-defined locations. Only its InstallationPolicy can be changed.", "ParameterIsNotAllowedWithPSGallery", "InvalidArgument", Value::str("PSGallery"));
    }
    let mut s = all[i].clone();
    change(cx, &mut s)?;
    all[i] = s;
    write(&all)
}
fn unregister_repo(cx: &mut Cx) -> R<()> {
    for n in cx.args.strs("Name") {
        let mut all = read()?;
        let k = all.len();
        all.retain(|s| !s.name.eq_ignore_ascii_case(&n));
        if all.len() == k {
            cx.err(EX, format!("Unable to find repository '{n}'. Use Get-PSRepository to see all available repositories."), "SourceNotFound", "ObjectNotFound", cmdlet("GetPackageSource"))?;
            continue;
        }
        write(&all)?;
    }
    Ok(())
}

/// The source as the engine sees it.
fn engine(s: &Source, kind: Kind) -> Rc<Repo> {
    // The script address of the gallery is a view on the same feed.
    let u = if kind == Kind::Script && !s.scripts.is_empty() && !s.scripts.to_ascii_lowercase().ends_with("/items/psscript") { &s.scripts } else { &s.source };
    let api = match Api::guess(&UriObj::new(u)) {
        Api::Unknown => Api::V2,
        a => a,
    };
    Rc::new(Repo { name: s.name.clone(), uri: u.clone(), trusted: s.trusted, api, ..Default::default() })
}
fn feed(cx: &mut Cx, r: Rc<Repo>) -> Feed {
    let get = |cx: &Cx, n: &str| if cx.args.has(n) { cx.args.val(n).clone() } else { Value::Null };
    let (c, pc) = (get(cx, "Credential"), get(cx, "ProxyCredential"));
    let (l, pl) = (login_of(cx.sh, &c), login_of(cx.sh, &pc));
    let proxy = cx.str("Proxy").filter(|p| !p.is_empty());
    Feed::new(cx.sh, r, l).with_proxy(proxy.as_deref(), pl)
}
fn trouble(cx: &mut Cx, t: Trouble, r: &Repo) -> R<()> {
    match t {
        Trouble::Flow(f) => Err(f),
        Trouble::Missing => Ok(()),
        Trouble::Text(m) => cx.err(EX, format!("Unable to resolve package source '{}'. {m}", r.uri), "SourceLocationNotValid", "InvalidOperation", Value::str(&r.name)),
    }
}

// ---- objects ----------------------------------------------------------------------------------

fn list(l: Vec<String>) -> Value {
    Value::array(l.into_iter().map(Value::string).collect())
}
/// `PSRepositoryItemInfo`
fn item(p: &Pkg, full: bool) -> Value {
    let owners = super::feed::words(&p.owners);
    let inc = PsHash::table();
    for (k, l) in install::includes(p) {
        inc.set_str(k, list(l));
    }
    let deps = p.deps.iter().map(|d| {
        let h = PsHash::ordered();
        for (k, v) in install::dep_pairs(d, &p.repo.uri) {
            h.set_str(k, Value::string(v));
        }
        Value::hash(h)
    });
    let more = PsObject::custom();
    if full {
        for (k, v) in install::old_metadata(p) {
            more.set(&k, Value::string(if k == "tags" { install::plain_tags(p).join(" ") } else { v }));
        }
        if !p.description.is_empty() {
            more.set("summary", Value::str(p.description.trim()));
        }
        for (k, t) in [("Cmdlets", "PSCmdlet_"), ("Functions", "PSFunction_"), ("DscResources", "PSDscResource_"), ("RoleCapabilities", "PSRoleCapability_"), ("Workflows", "PSWorkflow_")] {
            let l = p.tagged(t);
            if !l.is_empty() {
                more.set(k, Value::string(l.join(" ")));
            }
        }
        more.set("SourceName", Value::str(&p.repo.name));
        more.set("PackageManagementProvider", Value::str("NuGet"));
    }
    record(
        ITEM,
        [
            ("Name", Value::str(&p.id)),
            ("Version", Value::string(p.ver.full())),
            ("Type", Value::str(if p.kind == Kind::Script { "Script" } else { "Module" })),
            ("Description", text(p.description.trim())),
            ("Author", text(&p.authors)),
            ("CompanyName", if owners.len() == 1 { Value::str(&owners[0]) } else { list(owners) }),
            ("Copyright", text(&p.copyright)),
            ("PublishedDate", p.published.map_or(Value::Null, Value::Date)),
            ("InstalledDate", Value::Null),
            ("UpdatedDate", Value::Null),
            ("LicenseUri", uri(&p.license)),
            ("ProjectUri", uri(&p.project)),
            ("IconUri", uri(&p.icon)),
            ("Tags", list(install::plain_tags(p))),
            ("Includes", Value::hash(inc)),
            ("PowerShellGetFormatVersion", Value::Null),
            ("ReleaseNotes", text(&p.notes)),
            ("Dependencies", Value::array(deps.collect())),
            ("RepositorySourceLocation", Value::str(&p.repo.uri)),
            ("Repository", Value::str(&p.repo.name)),
            ("PackageManagementProvider", Value::str("NuGet")),
            ("AdditionalMetadata", if full { Value::Obj(Rc::new(more)) } else { Value::Null }),
        ],
    )
}
/// `SoftwareIdentity`
fn identity(p: &Pkg, provider: &str, status: &str, path: &str) -> Value {
    let kind = if p.kind == Kind::Script { "Script" } else { "Module" };
    let v = if provider == "NuGet" { p.ver.norm() } else { p.ver.full() };
    let fast = if provider == "NuGet" { format!("{}|{}|{v}", p.repo.uri, p.id) } else { format!("NuGet|{}|{v}|{}|{kind}", p.id, p.repo.uri) };
    let swid = format!("<?xml version=\"1.0\" encoding=\"utf-16\" standalone=\"yes\"?>\r\n<SoftwareIdentity\r\n  name=\"{}\"\r\n  version=\"{v}\"\r\n  versionScheme=\"MultiPartNumeric\"\r\n  xmlns=\"http://standards.iso.org/iso/19770/-2/2015/schema.xsd\" />", nupkg::xml_text(&p.id));
    obj(
        "Microsoft.PackageManagement.Packaging.SoftwareIdentity",
        [
            ("FastPackageReference", Value::string(fast)),
            ("ProviderName", Value::str(provider)),
            ("Source", Value::str(&p.repo.name)),
            ("Status", Value::str(status)),
            ("SearchKey", Value::str(&p.id)),
            ("FullPath", text(path)),
            ("PackageFilename", Value::str(&p.id)),
            ("FromTrustedSource", Value::Bool(p.repo.trusted)),
            ("Summary", text(p.description.trim())),
            ("CanonicalId", Value::string(format!("{}:{}/{v}#{}", provider.to_lowercase(), p.id, p.repo.name))),
            ("SwidTagText", Value::string(swid)),
            ("Dependencies", Value::array(p.deps.iter().map(|d| Value::string(format!("{}:{}/{}", provider.to_lowercase(), d.name, d.range))).collect())),
            ("Name", Value::str(&p.id)),
            ("Version", Value::string(v)),
            ("VersionScheme", Value::str("MultiPartNumeric")),
            ("Type", Value::str(kind)),
        ],
    )
}

// ---- searching ----------------------------------------------------------------------------------

/// Which versions the three parameters ask for.
fn want(cx: &mut Cx, names: usize, wild: bool) -> R<Option<Want>> {
    let get = |cx: &Cx, n: &str| cx.str(n).filter(|t| !t.is_empty());
    let (r, a, b, all) = (get(cx, "RequiredVersion"), get(cx, "MinimumVersion"), get(cx, "MaximumVersion"), cx.switch("AllVersions"));
    if all && (r.is_some() || a.is_some() || b.is_some()) {
        return throw(ARG, "You cannot use the parameter AllVersions with RequiredVersion, MinimumVersion or MaximumVersion in the same command.", "AllVersionsCannotBeUsedWithOtherVersionParameters", "InvalidArgument", Value::Null);
    }
    if r.is_some() && (a.is_some() || b.is_some()) {
        return throw(ARG, "You cannot use the parameters RequiredVersion and either MinimumVersion or MaximumVersion in the same command. Specify only one of these parameters in your command.", "VersionRangeAndRequiredVersionCannotBeSpecifiedTogether", "InvalidArgument", Value::Null);
    }
    if (r.is_some() || a.is_some() || b.is_some() || all) && (names != 1 || wild) {
        return throw(ARG, "The RequiredVersion, MinimumVersion, MaximumVersion, AllVersions or AllowPrerelease parameters are allowed only when you specify a single name as the value of the Name parameter, without any wildcard characters.", "VersionParametersAreAllowedOnlyWithSingleName", "InvalidArgument", Value::Null);
    }
    let v = |t: Option<Rc<str>>| match t {
        None => Ok(None),
        Some(t) => match Ver::parse(&t) {
            Some(v) => Ok(Some(v)),
            None => throw(ARG, format!("The version '{t}' is not valid."), "InvalidVersion", "InvalidArgument", Value::Str(t)),
        },
    };
    let (r, a, b) = (v(r)?, v(a)?, v(b)?);
    if a.is_some() && b.is_some() && a > b {
        return throw(ARG, "The specified MinimumVersion is greater than the specified MaximumVersion.", "MinimumVersionIsGreaterThanMaximumVersion", "InvalidArgument", Value::Null);
    }
    Ok(match r {
        Some(v) => Some(Want::Exact(v)),
        None if a.is_some() || b.is_some() || all => Some(Want::Any(Range::from(a, b))),
        None => None,
    })
}
/// Packages of one kind in the chosen repositories; `true` when something was found.
fn search(cx: &mut Cx, kind: Kind, ids: &[String], from: &[Source], give: &mut dyn FnMut(&mut Cx, Pkg) -> R<()>) -> R<Vec<bool>> {
    let wild = ids.iter().any(|n| Wildcard::has_wildcards(n));
    let w = want(cx, ids.len(), wild)?;
    let pre = cx.switch("AllowPrerelease") || cx.switch("AllowPrereleaseVersions");
    let words = |cx: &Cx, n: &str| cx.args.strs(n).iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut tags = words(cx, "Tag");
    let inc = words(cx, "Includes");
    // Any of the named commands will do; tags all have to match.
    let mut any: Vec<String> = words(cx, "Command").iter().map(|c| format!("PSCommand_{c}")).collect();
    any.extend(words(cx, "DscResource").iter().map(|c| format!("PSDscResource_{c}")));
    any.extend(words(cx, "RoleCapability").iter().map(|c| format!("PSRoleCapability_{c}")));
    tags.retain(|t| !t.is_empty());
    let filter = cx.str("Filter").unwrap_or_default().to_string();
    let fits = |p: &Pkg| (kind == Kind::None || p.kind == kind) && tags.iter().all(|t| p.has_tag(t)) && (any.is_empty() || any.iter().any(|t| p.has_tag(t))) && (inc.is_empty() || inc.iter().any(|t| p.has_tag(&format!("PSIncludes_{t}"))));
    let mut hit = vec![false; ids.len().max(1)];
    for s in from {
        let f = feed(cx, engine(s, kind));
        if ids.is_empty() || wild || !filter.is_empty() {
            let names = if ids.is_empty() { vec![String::new()] } else { ids.to_vec() };
            let mut seen: Vec<String> = vec![];
            for (i, n) in names.iter().enumerate() {
                let texts: Vec<String> = if !filter.is_empty() { vec![filter.clone()] } else if n.is_empty() && !any.is_empty() { any.iter().map(|t| format!("tag:{t}")).collect() } else if n.is_empty() && !tags.is_empty() { vec![res::tag_query(&tags)] } else { vec![String::new()] };
                for t in texts {
                    let r = f.search(&Query { name: n.clone(), text: t, kind, pre }, &mut |p| {
                        if fits(&p) && !seen.contains(&p.id) {
                            seen.push(p.id.clone());
                            hit[i] = true;
                            give(cx, p)?;
                        }
                        Ok(())
                    });
                    if let Err(t) = r {
                        trouble(cx, t, &f.repo)?;
                    }
                }
            }
            continue;
        }
        for (i, n) in ids.iter().enumerate() {
            let r = match &w {
                None => f.latest(n, pre).map(|p| p.into_iter().collect::<Vec<_>>()),
                Some(w) => f.listed(n, w, pre),
            };
            let mut l = match r {
                Ok(l) => l,
                Err(t) => {
                    trouble(cx, t, &f.repo)?;
                    continue;
                }
            };
            l.retain(&fits);
            // A range means its newest member unless all versions are wanted.
            if !cx.switch("AllVersions") {
                l.truncate(1);
            }
            for p in l {
                hit[i] = true;
                let mut more = vec![];
                if cx.switch("IncludeDependencies") {
                    let mut seen = vec![(p.id.clone(), p.ver.clone())];
                    if let Err((_, t)) = res::closure(&f, &p, pre, &mut seen, &mut more) {
                        trouble(cx, t, &f.repo)?;
                    }
                }
                give(cx, p)?;
                for q in more {
                    give(cx, q)?;
                }
            }
        }
    }
    Ok(hit)
}
/// A name in the place of an object, as in `Uninstall-Package Name`.
fn is_name(cx: &Cx) -> bool {
    !cx.args.has("Name") && cx.args.val("InputObject").to_vec().iter().any(|v| matches!(v, Value::Str(_)))
}
fn names(cx: &Cx, n: &str) -> Vec<String> {
    let n = if n == "Name" && is_name(cx) { "InputObject" } else { n };
    cx.args.strs(n).iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}
fn noun(kind: Kind) -> &'static str {
    if kind == Kind::Script { "script" } else { "module" }
}
fn no_match(cx: &mut Cx, n: &str, kind: Kind, who: &str) -> R<()> {
    let k = noun(kind);
    cx.err(EX, format!("No match was found for the specified search criteria and {k} name '{n}'. Try Get-PSRepository to see all available registered {k} repositories."), "NoMatchFoundForCriteria", "ObjectNotFound", cmdlet(who))
}
fn find(cx: &mut Cx, kind: Kind) -> R<()> {
    let ids = names(cx, "Name");
    let rn = cx.args.strs("Repository");
    let from = pick(cx, &rn)?;
    let hit = search(cx, kind, &ids, &from, &mut |cx, p| cx.write(item(&p, true)))?;
    for (i, n) in ids.iter().enumerate().filter(|(_, n)| !Wildcard::has_wildcards(n)) {
        if !hit[i] {
            no_match(cx, n, kind, "FindPackage")?;
        }
    }
    Ok(())
}
/// `Find-Command`, `Find-DscResource` and `Find-RoleCapability`.
fn find_part(cx: &mut Cx, part: &'static str, ty: &'static str) -> R<()> {
    let want = names(cx, "Name");
    let pats: Vec<Wildcard> = want.iter().map(|n| Wildcard::new(n, true)).collect();
    let module = names(cx, "ModuleName");
    let rn = cx.args.strs("Repository");
    let from = pick(cx, &rn)?;
    let tag = format!("PS{part}_");
    let mut any = false;
    let mut give = |cx: &mut Cx, p: Pkg| -> R<()> {
        for n in p.tagged(&tag).into_iter().filter(|n| pats.is_empty() || pats.iter().any(|w| w.is_match(n))) {
            any = true;
            cx.write(record(ty, [("Name", Value::string(n)), ("Version", Value::string(p.ver.full())), ("ModuleName", Value::str(&p.id)), ("Repository", Value::str(&p.repo.name)), ("PSGetModuleInfo", item(&p, false))]))?;
        }
        Ok(())
    };
    if !module.is_empty() {
        search(cx, Kind::Module, &module, &from, &mut give)?;
        if !any {
            no_match(cx, &module[0], Kind::Module, "FindPackage")?;
        }
        return Ok(());
    }
    let pre = cx.switch("AllowPrerelease");
    for s in &from {
        let f = feed(cx, engine(s, Kind::Module));
        // Names with wildcards cannot be asked for; all modules of the kind are read.
        let texts: Vec<String> = if want.is_empty() || want.iter().any(|n| Wildcard::has_wildcards(n)) { vec![format!("tag:PSIncludes_{}", if part == "Command" { "Function" } else { part })] } else { want.iter().map(|n| format!("tag:{tag}{n}")).collect() };
        for t in texts {
            let r = f.search(&Query { text: t, kind: Kind::Module, pre, ..Default::default() }, &mut |p| Ok(give(cx, p)?));
            if let Err(t) = r {
                trouble(cx, t, &f.repo)?;
            }
        }
    }
    if !any && !want.is_empty() {
        cx.err(EX, format!("No match was found for the specified name '{}'.", want.join(", ")), "NoMatchFoundForCriteria", "ObjectNotFound", cmdlet("FindPackage"))?;
    }
    Ok(())
}

// ---- installing ------------------------------------------------------------------------------------

/// Objects from the pipeline as names with exact versions.
fn given(cx: &mut Cx) -> R<Vec<(String, Ver, String, Kind)>> {
    let mut o = vec![];
    for v in cx.args.val("InputObject").to_vec() {
        let mut g = |n: &str| cx.sh.try_member(&v, n).ok().flatten().map(|x| x.to_string_lossy()).unwrap_or_default();
        let (id, t, r, k) = (g("Name"), g("Version"), [g("Repository"), g("Source")].concat(), g("Type"));
        match Ver::parse(&t) {
            Some(v) if super::feed::safe_id(&id) => o.push((id, v, r, if k == "Script" { Kind::Script } else { Kind::Module })),
            _ => return throw(ARG, "The input object is not a package found with a Find or Get command.", "InvalidInputObjectValue", "InvalidArgument", v),
        }
    }
    Ok(o)
}
fn ways(cx: &Cx, style: Style) -> Ways {
    Ways { style, nupkg: false, accept: cx.switch("AcceptLicense"), signed: false, clobber: false, quiet: false }
}
/// Finds what the arguments name: package and its repository.
fn resolve(cx: &mut Cx, kind: Kind, from: &[Source]) -> R<Vec<Pkg>> {
    let mut l: Vec<Pkg> = vec![];
    if cx.args.has("InputObject") {
        for (id, v, r, k) in given(cx)? {
            for s in from.iter().filter(|s| r.is_empty() || s.name.eq_ignore_ascii_case(&r)) {
                let f = feed(cx, engine(s, k));
                match f.listed(&id, &Want::Exact(v.clone()), true) {
                    Ok(x) if !x.is_empty() => {
                        l.extend(x);
                        break;
                    }
                    Ok(_) => {}
                    Err(t) => trouble(cx, t, &f.repo)?,
                }
            }
        }
        return Ok(l);
    }
    let ids = names(cx, "Name");
    let hit = search(cx, kind, &ids, from, &mut |_, p| {
        // The first repository that has a package provides it.
        if !l.iter().any(|q| q.id.eq_ignore_ascii_case(&p.id)) {
            l.push(p);
        }
        Ok(())
    })?;
    for (i, n) in ids.iter().enumerate() {
        if !hit[i] {
            no_match(cx, n, kind, "InstallPackage")?;
        }
    }
    Ok(l)
}
/// The package with everything it needs, dependencies first.
fn bundle(cx: &mut Cx, f: &Feed, p: Pkg, have: &[Installed]) -> R<Option<Vec<Rc<Pkg>>>> {
    let mut l = vec![p.clone()];
    let mut seen = vec![(p.id.clone(), p.ver.clone())];
    seen.extend(have.iter().map(|i| (i.pkg.id.clone(), i.pkg.ver.clone())));
    let pre = !p.ver.pre.is_empty();
    match res::closure(f, &p, pre, &mut seen, &mut l) {
        Ok(()) => Ok(Some(l.into_iter().rev().map(Rc::new).collect())),
        Err((_, Trouble::Flow(x))) => Err(x),
        Err((n, _)) => {
            cx.err(EX, format!("Unable to find dependent {}(s) ({n})", noun(p.kind)), "UnableToFindDependencyPackage", "ObjectNotFound", cmdlet("InstallPackage"))?;
            Ok(None)
        }
    }
}
fn source_of(from: &[Source], p: &Pkg) -> Source {
    from.iter().find(|s| s.name == p.repo.name).cloned().unwrap_or_default()
}
fn save_items(cx: &mut Cx, kind: Kind) -> R<()> {
    let p = if cx.args.has("LiteralPath") { cx.str("LiteralPath") } else { cx.str("Path") }.unwrap_or_default();
    let dir = cx.sh.resolve_fs_path(&p);
    if !Path::new(&dir).is_dir() {
        return cx.err("System.InvalidOperationException", format!("Cannot find the path '{p}' because it does not exist."), "PathNotFound", "InvalidOperation", Value::Null);
    }
    let rn = cx.args.strs("Repository");
    let from = pick(cx, &rn)?;
    let (w, d) = (ways(cx, if kind == Kind::Script { Style::Bare } else { Style::Old }), Dest::flat(PathBuf::from(&dir)));
    let mut a = Answers::default();
    for p in resolve(cx, kind, &from)? {
        if !cx.should_process(&format!("'{}' to location '{dir}'", p.id), "Save Package")? {
            continue;
        }
        let f = feed(cx, engine(&source_of(&from, &p), kind));
        for q in bundle(cx, &f, p, &[])?.unwrap_or_default() {
            if res::fetch(cx, &f, &q, &d, &w, &mut a)?.is_none() {
                break;
            }
        }
    }
    Ok(())
}
fn trusted(cx: &mut Cx, s: &Source, kind: Kind, a: &mut Answers) -> R<bool> {
    if s.trusted || cx.switch("Force") {
        return Ok(true);
    }
    let k = noun(kind);
    let t = format!("You are installing the {k}s from an untrusted repository. If you trust this repository, change its InstallationPolicy value by running the Set-PSRepository cmdlet. Are you sure you want to install the {k}s from '{}'?", s.name);
    res::ask(cx, "Untrusted repository", &t, a)
}
/// Installs packages; `verb` names the command.
fn put(cx: &mut Cx, l: Vec<Pkg>, from: &[Source], kind: Kind, verb: &str, out: &mut dyn FnMut(&mut Cx, &Installed) -> R<()>) -> R<()> {
    let d = res::target(cx)?;
    let have = install::installed(cx.sh, &install::places(None));
    let w = ways(cx, Style::Old);
    let mut a = Answers::default();
    let force = cx.switch("Force");
    for p in l {
        let k = noun(kind);
        let s = source_of(from, &p);
        let old: Vec<&Installed> = have.iter().filter(|i| i.pkg.id.eq_ignore_ascii_case(&p.id)).collect();
        if !force {
            if old.iter().any(|i| i.pkg.ver == p.ver) {
                cx.sh.verbose(&format!("Version '{}' of {k} '{}' is already installed.", p.ver.full(), p.id))?;
                continue;
            }
            if let (Some(o), true) = (old.first(), verb.starts_with("Install")) {
                cx.sh.warn(&format!("Version '{0}' of {k} '{1}' is already installed at '{2}'. To install version '{3}', run {verb} and add the -Force parameter, this command will install version '{3}' side-by-side with version '{0}'.", o.pkg.ver.full(), p.id, o.path.display(), p.ver.full()))?;
                continue;
            }
        }
        if !trusted(cx, &s, kind, &mut a)? {
            continue;
        }
        if !cx.should_process(&format!("Version '{}' of {k} '{}'", p.ver.full(), p.id), verb)? {
            continue;
        }
        let f = feed(cx, engine(&s, kind));
        for q in bundle(cx, &f, p, &have)?.unwrap_or_default() {
            match res::fetch(cx, &f, &q, &d, &w, &mut a)? {
                Some(i) => out(cx, &i)?,
                None => break,
            }
        }
    }
    Ok(())
}
fn install_items(cx: &mut Cx, kind: Kind) -> R<()> {
    let rn = cx.args.strs("Repository");
    let from = pick(cx, &rn)?;
    let l = resolve(cx, kind, &from)?;
    let pass = cx.switch("PassThru");
    put(cx, l, &from, kind, if kind == Kind::Script { "Install-Script" } else { "Install-Module" }, &mut |cx, i| if pass { cx.write(item(&i.pkg, true)) } else { Ok(()) })
}
fn update_items(cx: &mut Cx, kind: Kind) -> R<()> {
    let have: Vec<Installed> = install::installed(cx.sh, &install::places(None)).into_iter().filter(|i| (i.pkg.kind == Kind::Script) == (kind == Kind::Script)).collect();
    let (k, cap) = if kind == Kind::Script { ("script", "Script") } else { ("module", "Module") };
    let mut ids: Vec<String> = vec![];
    let asked = names(cx, "Name");
    for n in if asked.is_empty() { vec!["*".to_string()] } else { asked } {
        let w = Wildcard::new(&n, true);
        let l: Vec<String> = have.iter().filter(|i| w.is_match(&i.pkg.id)).map(|i| i.pkg.id.clone()).collect();
        if l.is_empty() && !Wildcard::has_wildcards(&n) {
            let m = if kind == Kind::Script {
                let p: Vec<String> = install::places(None).iter().map(|d| format!("'{}'", d.scripts.display())).collect();
                format!("Script '{n}' was not updated because no valid script was found in the script directories {}.", p.join(" and "))
            } else {
                format!("Module '{n}' was not updated because no valid module was found in the module directory. Verify that the module is located in the folder specified by $env:PSModulePath.")
            };
            cx.err("Microsoft.PowerShell.Commands.WriteErrorException", m, &format!("{cap}NotInstalledOnThisMachine"), "InvalidOperation", Value::string(n))?;
        }
        ids.extend(l.into_iter().filter(|x| !ids.contains(x)).collect::<Vec<_>>());
    }
    ids.dedup();
    let from = read()?;
    let ver = |cx: &Cx, n: &str| cx.str(n).and_then(|t| Ver::parse(&t));
    let (req, max, pre) = (ver(cx, "RequiredVersion"), ver(cx, "MaximumVersion"), cx.switch("AllowPrerelease"));
    for id in ids {
        let Some(old) = have.iter().find(|i| i.pkg.id == id) else { continue };
        // Updates come from where the package came from.
        let Some(s) = from.iter().find(|s| s.name.eq_ignore_ascii_case(&old.pkg.repo.name)) else {
            cx.err("Microsoft.PowerShell.Commands.WriteErrorException", format!("The {k} '{id}' was not updated because its repository '{}' is not registered.", old.pkg.repo.name), &format!("{cap}SourceNotFound"), "InvalidOperation", Value::str(&id))?;
            continue;
        };
        let f = feed(cx, engine(s, kind));
        let r = match (&req, &max) {
            (Some(v), _) => f.listed(&id, &Want::Exact(v.clone()), true),
            (_, Some(m)) => f.listed(&id, &Want::Any(Range::from(None, Some(m.clone()))), pre),
            _ => f.latest(&id, pre).map(|p| p.into_iter().collect()),
        };
        let p = match r {
            Ok(l) => l.into_iter().next(),
            Err(t) => {
                trouble(cx, t, &f.repo)?;
                continue;
            }
        };
        let Some(p) = p else {
            no_match(cx, &id, kind, "InstallPackage")?;
            continue;
        };
        if p.ver <= old.pkg.ver && !cx.switch("Force") {
            cx.sh.verbose(&format!("The installed {k} '{id}' is up to date."))?;
            continue;
        }
        let pass = cx.switch("PassThru");
        put(cx, vec![p], &from, kind, if kind == Kind::Script { "Update-Script" } else { "Update-Module" }, &mut |cx, i| if pass { cx.write(item(&i.pkg, true)) } else { Ok(()) })?;
    }
    Ok(())
}

// ---- installed packages ----------------------------------------------------------------------------------

/// Installed packages that match names and versions; the newest of each
/// unless all versions are wanted.
fn matching(cx: &mut Cx, kind: Kind, every: bool) -> R<Vec<Installed>> {
    let ids = names(cx, "Name");
    let wild = ids.iter().any(|n| Wildcard::has_wildcards(n));
    let w = want(cx, ids.len().max(1), wild)?;
    let mut l: Vec<Installed> = install::installed(cx.sh, &install::places(cx.str("Scope").as_deref())).into_iter().filter(|i| kind == Kind::None || (i.pkg.kind == Kind::Script) == (kind == Kind::Script)).collect();
    let pats: Vec<Wildcard> = ids.iter().map(|n| Wildcard::new(n, true)).collect();
    l.retain(|i| (pats.is_empty() || pats.iter().any(|p| p.is_match(&i.pkg.id))) && w.as_ref().is_none_or(|w| w.holds(&i.pkg.ver)));
    if !every {
        l.dedup_by(|a, b| a.pkg.id.eq_ignore_ascii_case(&b.pkg.id));
    }
    for (n, p) in ids.iter().zip(&pats) {
        if !l.iter().any(|i| p.is_match(&i.pkg.id)) && !Wildcard::has_wildcards(n) {
            let m = match kind {
                Kind::None => format!("No package found for '{n}'."),
                k => format!("No match was found for the specified search criteria and {} names '{n}'.", noun(k)),
            };
            cx.err(EX, m, "NoMatchFound", "ObjectNotFound", cmdlet("GetPackage"))?;
        }
    }
    Ok(l)
}
fn installed_items(cx: &mut Cx, kind: Kind) -> R<()> {
    let every = cx.switch("AllVersions");
    for i in matching(cx, kind, every)? {
        // The metadata file is the object, apart from the actual place.
        let v = match i.raw {
            Some(Value::Obj(o)) => {
                if !i.pkg.ver.pre.is_empty() || !o.types.borrow().iter().any(|t| &**t == ITEM) {
                    o.set("Version", Value::string(i.pkg.ver.full()));
                }
                o.set("InstalledLocation", Value::string(if i.pkg.kind == Kind::Script { i.path.parent().map(|p| p.display().to_string()).unwrap_or_default() } else { i.path.display().to_string() }));
                o.add_type(ITEM);
                Value::Obj(o)
            }
            _ => item(&i.pkg, true),
        };
        cx.write(v)?;
    }
    Ok(())
}
fn uninstall_items(cx: &mut Cx, kind: Kind, verb: &str) -> R<()> {
    let at = install::places(cx.str("Scope").as_deref());
    let have = install::installed(cx.sh, &at);
    let l = if cx.args.has("InputObject") {
        let g = given(cx)?;
        have.iter().filter(|i| g.iter().any(|(id, v, _, _)| id.eq_ignore_ascii_case(&i.pkg.id) && *v == i.pkg.ver)).cloned().collect()
    } else {
        let every = cx.switch("AllVersions");
        matching(cx, kind, every)?
    };
    let mut left = have;
    for i in l {
        let k = noun(i.pkg.kind);
        let users: Vec<String> = left.iter().filter(|o| o.info != i.info && o.pkg.deps.iter().any(|d| d.name.eq_ignore_ascii_case(&i.pkg.id) && d.range.holds(&i.pkg.ver) && !left.iter().any(|x| x.info != i.info && x.pkg.id.eq_ignore_ascii_case(&d.name) && d.range.holds(&x.pkg.ver)))).map(|o| o.pkg.id.clone()).collect();
        if !users.is_empty() && !cx.switch("Force") {
            cx.err(EX, format!("The {k} '{}' of version '{}' in module base folder '{}' cannot be uninstalled, because one or more other modules '{}' are dependent on this module. Uninstall the modules that depend on this module before uninstalling module '{0}'.", i.pkg.id, i.pkg.ver.full(), i.path.display(), users.join(",")), "UnableToUninstallAsOtherModulesNeedThisModule", "InvalidOperation", Value::str(&i.pkg.id))?;
            continue;
        }
        if !cx.should_process(&format!("Version '{}' of {k} '{}'", i.pkg.ver.full(), i.pkg.id), verb)? {
            continue;
        }
        match install::remove(&i, &at) {
            Ok(()) => {
                left.retain(|o| o.info != i.info);
                if verb == "Uninstall-Package" {
                    cx.write(identity(&i.pkg, "PowerShellGet", "Uninstalled", &i.location))?;
                }
            }
            Err(e) => cx.err(EX, format!("The {k} '{}' could not be removed: {e}", i.pkg.id), "UnableToUninstall", "PermissionDenied", Value::str(&i.pkg.id))?,
        }
    }
    Ok(())
}

// ---- publishing ----------------------------------------------------------------------------------------------

fn publish_items(cx: &mut Cx, kind: Kind) -> R<()> {
    let n = cx.str("Repository").unwrap_or_else(|| "PSGallery".into());
    let Some(s) = pick(cx, &[n])?.into_iter().next() else { return Ok(()) };
    let path = if let Some(n) = cx.str("Name") {
        let found = rsh_core::module::available_modules().into_iter().find(|(m, _)| m.eq_ignore_ascii_case(&n));
        match found.and_then(|(_, f)| f.parent().map(|d| d.display().to_string())) {
            Some(d) => d,
            None => return throw("System.InvalidOperationException", format!("The specified module with name '{n}' cannot be published because it was not found in any module directory."), "ModuleNotAvailableLocallyToPublish", "InvalidOperation", Value::Str(n)),
        }
    } else {
        if cx.args.has("LiteralPath") { cx.str("LiteralPath") } else { cx.str("Path") }.unwrap_or_default().to_string()
    };
    let tmp = io(Scratch::new(), "")?;
    let Some((mut p, files)) = res::describe(cx, &path, true)? else { return Ok(()) };
    for (n, to) in [("LicenseUri", &mut p.license), ("IconUri", &mut p.icon), ("ProjectUri", &mut p.project)] {
        if let Some(v) = cx.str(n) {
            *to = v.to_string();
        }
    }
    if cx.args.has("ReleaseNotes") {
        p.notes = cx.args.strs("ReleaseNotes").join("\r\n");
    }
    p.tags.extend(names(cx, "Tags"));
    let skip = names(cx, "Exclude");
    let files: Vec<_> = files.into_iter().filter(|f| !skip.iter().any(|x| Wildcard::new(&x.replace('\\', "/"), true).is_match(&f.0))).collect();
    let out = tmp.0.join(format!("{}.{}.nupkg", p.id, p.ver));
    io(nupkg::pack(&out, &p, &files, kind == Kind::Script, &mut || true), &out.to_string_lossy())?;
    let r = engine(&s, kind);
    let f = feed(cx, r.clone());
    match f.latest(&p.id, true) {
        Ok(Some(q)) if q.ver >= p.ver && !(cx.switch("Force") && q.ver != p.ver) => {
            return throw("System.InvalidOperationException", format!("The {} '{}' with version '{}' cannot be published as the current version '{}' is already available in the repository '{}'.", noun(kind), p.id, p.ver.full(), q.ver.full(), s.source), "ModuleVersionIsAlreadyAvailableInTheGallery", "InvalidOperation", Value::str(&p.id));
        }
        Err(Trouble::Flow(f)) => return Err(f),
        _ => {}
    }
    let verb = if kind == Kind::Script { "Publish-Script" } else { "Publish-Module" };
    if cx.should_process(&format!("Version '{}' of {} '{}'", p.ver.full(), noun(kind), p.id), verb)? {
        let key = cx.str("NuGetApiKey").unwrap_or_default();
        res::push(cx, &r, &p, &out, &key, false)?;
    }
    Ok(())
}

// ---- PackageManagement ----------------------------------------------------------------------------------------

/// Sources of the NuGet client; only names and addresses are read.
fn nuget_sources() -> Vec<Source> {
    let one = |n: &str, u: &str| Source { name: n.into(), source: u.into(), ..Default::default() };
    let f = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default().join("NuGet").join("NuGet.Config");
    let doc = std::fs::read(&f).ok().and_then(|b| crate::xml::parse(&clixml::file_text(&b)));
    let l: Vec<Source> = doc
        .as_ref()
        .and_then(|d| d.elems().next().cloned())
        .and_then(|c| c.child("packageSources").cloned())
        .map(|s| s.elems().filter(|e| e.local() == "add").filter_map(|e| Some(one(e.attr("key")?, e.attr("value")?))).collect())
        .unwrap_or_default();
    if l.is_empty() { vec![one("nuget.org", NUGET)] } else { l }
}
fn source_value(s: &Source, provider: &str) -> Value {
    let d = PsHash::ordered();
    if provider == "PowerShellGet" {
        for (k, v) in [("PublishLocation", s.publish.as_str()), ("InstallationPolicy", policy(s)), ("ScriptSourceLocation", &s.scripts), ("PackageManagementProvider", "NuGet"), ("ScriptPublishLocation", &s.script_publish)] {
            d.set_str(k, Value::str(v));
        }
    }
    obj(
        "Microsoft.PackageManagement.Packaging.PackageSource",
        [
            ("Name", Value::str(&s.name)),
            ("Location", Value::str(&s.source)),
            ("Source", Value::str(&s.name)),
            ("ProviderName", Value::str(provider)),
            ("Provider", obj("Microsoft.PackageManagement.Implementation.PackageProvider", [("Name", Value::str(provider))])),
            ("IsTrusted", Value::Bool(s.trusted)),
            ("IsRegistered", Value::Bool(true)),
            ("IsValidated", Value::Bool(false)),
            ("Details", Value::hash(d)),
        ],
    )
}
/// The providers a command works with.
fn providers(cx: &Cx) -> (bool, bool) {
    let l = names(cx, "ProviderName");
    let has = |n: &str| l.is_empty() || l.iter().any(|x| x.eq_ignore_ascii_case(n));
    (has("NuGet"), has("PowerShellGet"))
}
fn sources(cx: &mut Cx) -> R<Vec<(Source, &'static str)>> {
    let (n, p) = providers(cx);
    let mut l: Vec<(Source, &'static str)> = vec![];
    if n {
        l.extend(nuget_sources().into_iter().map(|s| (s, "NuGet")));
    }
    if p {
        l.extend(read()?.into_iter().map(|s| (s, "PowerShellGet")));
    }
    Ok(l)
}
fn get_source(cx: &mut Cx) -> R<()> {
    let l = sources(cx)?;
    let (n, at) = (cx.str("Name").unwrap_or_default(), cx.str("Location").unwrap_or_default());
    let w = Wildcard::new(if n.is_empty() { "*" } else { &n }, true);
    let l: Vec<_> = l.into_iter().filter(|(s, _)| w.is_match(&s.name) && (at.is_empty() || s.source.trim_end_matches('/').eq_ignore_ascii_case(at.trim_end_matches('/')))).collect();
    if l.is_empty() && !(n.is_empty() && at.is_empty()) {
        let t = if n.is_empty() { &at } else { &n };
        return cx.err(EX, format!("Unable to find package source '{t}'. Use Get-PackageSource to see all available package sources."), "SourceNotFound", "ObjectNotFound", cmdlet("GetPackageSource"));
    }
    cx.write_all(l.iter().map(|(s, p)| source_value(s, p)))
}
/// Changes to sources are made for PowerShellGet only.
fn only_psget(cx: &Cx, verb: &str) -> R<()> {
    let l = names(cx, "ProviderName");
    if l.is_empty() || l.iter().any(|p| !p.eq_ignore_ascii_case("PowerShellGet")) {
        return throw("System.NotSupportedException", format!("{verb} supports the provider PowerShellGet. Sources of NuGet are kept in the NuGet configuration file and are not changed. Specify -ProviderName PowerShellGet."), "ProviderNotSupported", "NotImplemented", Value::Null);
    }
    Ok(())
}
fn register_source(cx: &mut Cx) -> R<()> {
    only_psget(cx, "Register-PackageSource")?;
    let mut s = Source { name: cx.str("Name").unwrap_or_default().to_string(), ..Default::default() };
    change(cx, &mut s)?;
    let mut all = read()?;
    if s.name.is_empty() || s.source.is_empty() || all.iter().any(|o| o.name.eq_ignore_ascii_case(&s.name)) {
        return cx.err(EX, format!("Package Source '{}' exists already or is not complete.", s.name), "PackageSourceExists", "ResourceExists", cmdlet("RegisterPackageSource"));
    }
    if cx.should_process(&format!("Package Source '{}' ({}) in provider 'PowerShellGet'.", s.name, s.source), "Register Package Source.")? {
        all.push(s.clone());
        write(&all)?;
        cx.write(source_value(&s, "PowerShellGet"))?;
    }
    Ok(())
}
fn source_name(cx: &mut Cx, par: &str) -> R<String> {
    if cx.args.has("InputObject") {
        let v = cx.args.val("InputObject").to_vec().into_iter().next().unwrap_or(Value::Null);
        return Ok(cx.sh.get_member(&v, "Name")?.to_string_lossy());
    }
    Ok(cx.str(par).unwrap_or_default().to_string())
}
fn set_source(cx: &mut Cx) -> R<()> {
    if !cx.args.has("InputObject") {
        only_psget(cx, "Set-PackageSource")?;
    }
    let n = source_name(cx, "Name")?;
    let mut all = read()?;
    let Some(i) = all.iter().position(|s| s.name.eq_ignore_ascii_case(&n)) else {
        return cx.err(EX, format!("Unable to find package source '{n}'. Use Get-PackageSource to see all available package sources."), "SourceNotFound", "ObjectNotFound", cmdlet("SetPackageSource"));
    };
    let mut s = all[i].clone();
    change(cx, &mut s)?;
    if let Some(n) = cx.str("NewName").filter(|n| !n.is_empty()) {
        s.name = n.to_string();
    }
    if cx.should_process(&format!("Package Source '{n}' in provider 'PowerShellGet'."), "Replace Package Source.")? {
        all[i] = s.clone();
        write(&all)?;
        cx.write(source_value(&s, "PowerShellGet"))?;
    }
    Ok(())
}
fn unregister_source(cx: &mut Cx) -> R<()> {
    if !cx.args.has("InputObject") {
        only_psget(cx, "Unregister-PackageSource")?;
    }
    let n = source_name(cx, "Source")?;
    let mut all = read()?;
    let Some(i) = all.iter().position(|s| s.name.eq_ignore_ascii_case(&n)) else {
        return cx.err(EX, format!("Unable to find package source '{n}'. Use Get-PackageSource to see all available package sources."), "SourceNotFound", "ObjectNotFound", cmdlet("UnregisterPackageSource"));
    };
    if cx.should_process(&format!("Source '{}' ({}) in provider 'PowerShellGet'.", all[i].name, all[i].source), "Unregister Package Source.")? {
        all.remove(i);
        write(&all)?;
    }
    Ok(())
}

const OPTIONS: [(&str, &str, &[&str]); 2] = [
    ("NuGet", "3.0.0.1", &["Destination", "ExcludeVersion", "Scope", "SkipDependencies", "Headers", "FilterOnTag", "Contains", "AllowPrereleaseVersions", "ConfigFile", "SkipValidate"]),
    ("PowerShellGet", "2.2.6.0", &["PackageManagementProvider", "Type", "Scope", "AllowClobber", "SkipPublisherCheck", "InstallUpdate", "NoPathUpdate", "AllowPrereleaseVersions", "Filter", "Tag", "Includes", "DscResource", "RoleCapability", "Command", "PublishLocation", "ScriptSourceLocation", "ScriptPublishLocation"]),
];
fn provider_value(i: usize) -> Value {
    let (n, v, o) = OPTIONS[i];
    let opts = o.iter().map(|x| obj("Microsoft.PackageManagement.Packaging.DynamicOption", [("Name", Value::str(x)), ("ToString", Value::str(x))])).collect();
    obj(
        "Microsoft.PackageManagement.Implementation.PackageProvider",
        [
            ("Name", Value::str(n)),
            ("ProviderName", Value::str(n)),
            ("Version", Value::str(v)),
            ("SupportedFileExtensions", Value::strings(if i == 0 { vec!["nupkg"] } else { vec![] })),
            ("SupportedUriSchemes", Value::strings(if i == 0 { vec!["http", "https", "file"] } else { vec![] })),
            ("DynamicOptions", Value::array(opts)),
        ],
    )
}
fn get_provider(cx: &mut Cx) -> R<()> {
    let ids = names(cx, "Name");
    if ids.is_empty() {
        return cx.write_all([provider_value(0), provider_value(1)]);
    }
    for n in ids {
        let w = Wildcard::new(&n, true);
        let l: Vec<usize> = (0..2).filter(|i| w.is_match(OPTIONS[*i].0)).collect();
        if l.is_empty() {
            cx.err(EX, format!("Unable to find package provider '{n}'. It may not be imported yet. Try 'Get-PackageProvider -ListAvailable'."), "UnknownProviderFromActivatedList", "ObjectNotFound", cmdlet("GetPackageProvider"))?;
        }
        cx.write_all(l.into_iter().map(provider_value))?;
    }
    Ok(())
}
/// Both providers are built in; others cannot be loaded.
fn use_provider(cx: &mut Cx) -> R<()> {
    let ids = if cx.args.has("InputObject") { given(cx)?.into_iter().map(|x| x.0).collect() } else { names(cx, "Name") };
    for n in ids {
        match (0..2).find(|i| OPTIONS[*i].0.eq_ignore_ascii_case(&n)) {
            Some(i) => cx.write(provider_value(i))?,
            None => cx.err(EX, format!("The package provider '{n}' cannot be loaded. The providers NuGet and PowerShellGet are built in."), "FailedToImportProvider", "InvalidOperation", cmdlet("ImportPackageProvider"))?,
        }
    }
    Ok(())
}
fn find_provider(cx: &mut Cx) -> R<()> {
    let ids = names(cx, "Name");
    let from = pick(cx, &[])?;
    let mut hit = vec![false; ids.len()];
    for s in &from {
        let f = feed(cx, engine(s, Kind::Module));
        let r = f.search(&Query { text: "tag:PackageManagement tag:Provider".into(), kind: Kind::Module, ..Default::default() }, &mut |p| {
            if p.has_tag("PackageManagement") && p.has_tag("Provider") {
                let m: Vec<usize> = (0..ids.len()).filter(|i| Wildcard::new(&ids[*i], true).is_match(&p.id)).collect();
                m.iter().for_each(|i| hit[*i] = true);
                if ids.is_empty() || !m.is_empty() {
                    cx.write(identity(&p, "PowerShellGet", "Available", ""))?;
                }
            }
            Ok(())
        });
        if let Err(t) = r {
            trouble(cx, t, &f.repo)?;
        }
    }
    for (i, n) in ids.iter().enumerate().filter(|(_, n)| !Wildcard::has_wildcards(n)) {
        if !hit[i] {
            cx.err(EX, format!("No match was found for the specified search criteria and package name '{n}'. Try Get-PackageSource to see all available registered package sources."), "NoMatchFoundForCriteria", "ObjectNotFound", cmdlet("FindPackageProvider"))?;
        }
    }
    Ok(())
}

/// Sources of a package command, narrowed by `-Source`.
fn chosen(cx: &mut Cx) -> R<Vec<(Source, &'static str)>> {
    let mut l = sources(cx)?;
    let s = names(cx, "Source");
    if !s.is_empty() {
        for n in &s {
            if !l.iter().any(|(x, _)| x.name.eq_ignore_ascii_case(n) || x.source.eq_ignore_ascii_case(n)) {
                cx.err(EX, format!("Unable to find package source '{n}'. Use Get-PackageSource to see all available package sources."), "SourceNotFound", "ObjectNotFound", cmdlet("FindPackage"))?;
            }
        }
        l.retain(|(x, _)| s.iter().any(|n| x.name.eq_ignore_ascii_case(n) || x.source.eq_ignore_ascii_case(n)));
    }
    Ok(l)
}
fn package_kind(cx: &Cx) -> Kind {
    match cx.str("Type").as_deref() {
        Some(t) if t.eq_ignore_ascii_case("Script") => Kind::Script,
        Some(t) if t.eq_ignore_ascii_case("All") => Kind::None,
        _ => Kind::Module,
    }
}
fn find_packages(cx: &mut Cx, who: &str, give: &mut dyn FnMut(&mut Cx, Pkg, &'static str) -> R<()>) -> R<()> {
    let ids = names(cx, "Name");
    let mut hit = vec![false; ids.len().max(1)];
    for (s, p) in chosen(cx)? {
        let kind = if p == "NuGet" { Kind::None } else { package_kind(cx) };
        if ids.is_empty() && p == "NuGet" && !cx.args.has("Contains") {
            continue;
        }
        let h = search(cx, kind, &ids, &[s], &mut |cx, x| give(cx, x, p))?;
        h.iter().enumerate().for_each(|(i, x)| hit[i] |= x);
    }
    for (i, n) in ids.iter().enumerate().filter(|(_, n)| !Wildcard::has_wildcards(n)) {
        if !hit[i] {
            cx.err(EX, format!("No match was found for the specified search criteria and package name '{n}'. Try Get-PackageSource to see all available registered package sources."), "NoMatchFoundForCriteria", "ObjectNotFound", cmdlet(who))?;
        }
    }
    Ok(())
}
fn find_package(cx: &mut Cx) -> R<()> {
    find_packages(cx, "FindPackage", &mut |cx, p, v| cx.write(identity(&p, v, "Available", "")))
}
/// Packages named by the arguments, the first source wins.
fn chosen_packages(cx: &mut Cx, who: &str) -> R<Vec<(Pkg, &'static str)>> {
    let mut l: Vec<(Pkg, &'static str)> = vec![];
    if cx.args.has("InputObject") {
        for v in cx.args.val("InputObject").to_vec() {
            let g = |cx: &mut Cx, n: &str| cx.sh.try_member(&v, n).ok().flatten().map(|x| x.to_string_lossy()).unwrap_or_default();
            let (id, t, src, prov) = (g(cx, "Name"), g(cx, "Version"), g(cx, "Source"), g(cx, "ProviderName"));
            let Some(ver) = Ver::parse(&t) else { continue };
            for (s, p) in sources(cx)?.into_iter().filter(|(s, p)| s.name.eq_ignore_ascii_case(&src) && p.eq_ignore_ascii_case(&prov)) {
                let f = feed(cx, engine(&s, Kind::None));
                match f.listed(&id, &Want::Exact(ver.clone()), true) {
                    Ok(x) => l.extend(x.into_iter().map(|x| (x, p))),
                    Err(t) => trouble(cx, t, &f.repo)?,
                }
            }
        }
        return Ok(l);
    }
    find_packages(cx, who, &mut |_, p, v| {
        if !l.iter().any(|(q, _)| q.id.eq_ignore_ascii_case(&p.id)) {
            l.push((p, v));
        }
        Ok(())
    })?;
    Ok(l)
}
fn save_package(cx: &mut Cx) -> R<()> {
    let p = if cx.args.has("LiteralPath") { cx.str("LiteralPath") } else { cx.str("Path") }.unwrap_or_else(|| ".".into());
    let dir = cx.sh.resolve_fs_path(&p);
    if !Path::new(&dir).is_dir() {
        return cx.err(EX, format!("Cannot find the path '{p}' because it does not exist."), "PathNotFound", "ObjectNotFound", Value::string(dir));
    }
    let mut a = Answers::default();
    for (p, v) in chosen_packages(cx, "SavePackage")? {
        if !cx.should_process(&format!("'{}' to location '{dir}'", p.id), "Save Package")? {
            continue;
        }
        let f = feed(cx, p.repo.clone());
        let w = Ways { nupkg: v == "NuGet", ..ways(cx, if p.kind == Kind::Script { Style::Bare } else { Style::Old }) };
        for q in bundle(cx, &f, p, &[])?.unwrap_or_default() {
            match res::fetch(cx, &f, &q, &Dest::flat(PathBuf::from(&dir)), &w, &mut a)? {
                Some(i) => cx.write(identity(&i.pkg, v, "Downloaded", &i.path.display().to_string()))?,
                None => break,
            }
        }
    }
    Ok(())
}
/// Folder of packages installed with the NuGet provider.
fn nuget_home() -> PathBuf {
    repo::local_data().join("PackageManagement").join("NuGet").join("Packages")
}
fn install_package(cx: &mut Cx) -> R<()> {
    let l = chosen_packages(cx, "InstallPackage")?;
    let all = read()?;
    for (p, v) in l {
        if v == "PowerShellGet" {
            let kind = p.kind;
            put(cx, vec![p], &all, kind, "Install-Package", &mut |cx, i| cx.write(identity(&i.pkg, "PowerShellGet", "Installed", &i.location)))?;
            continue;
        }
        let home = cx.str("Destination").map(|d| PathBuf::from(cx.sh.resolve_fs_path(&d))).unwrap_or_else(nuget_home);
        if !cx.switch("Force") {
            let mut a = Answers::default();
            let t = format!("The package(s) come(s) from a package source that is not marked as trusted. Are you sure you want to install software from '{}'?", p.repo.name);
            if !res::ask(cx, "The package(s) come(s) from a package source that is not marked as trusted.", &t, &mut a)? {
                continue;
            }
        }
        if !cx.should_process(&format!("Package '{}' version '{}' from '{}'.", p.id, p.ver, p.repo.name), "Install Package")? {
            continue;
        }
        let f = feed(cx, p.repo.clone());
        let list = if cx.switch("SkipDependencies") { vec![Rc::new(p)] } else { bundle(cx, &f, p, &[])?.unwrap_or_default() };
        for q in list {
            let to = home.join(if cx.switch("ExcludeVersion") { q.id.clone() } else { format!("{}.{}", q.id, q.ver) });
            let file = to.join(format!("{}.{}.nupkg", q.id, q.ver));
            if file.is_file() && !cx.switch("Force") {
                continue;
            }
            let b = match f.download(&q) {
                Ok(b) => b,
                Err(t) => {
                    trouble(cx, t, &f.repo)?;
                    break;
                }
            };
            let tmp = io(Scratch::new(), "")?;
            // Unpacked aside first; a damaged package changes nothing.
            io(nupkg::unpack(b.clone(), &tmp.0, &mut || true), &q.id)?;
            for (n, from) in io(nupkg::tree(&tmp.0), &q.id)? {
                let t = to.join(n);
                if let Some(d) = t.parent() {
                    io(std::fs::create_dir_all(d), &d.to_string_lossy())?;
                }
                io(std::fs::copy(&from, &t), &t.to_string_lossy())?;
            }
            io(repo::replace(&file, &b), &file.to_string_lossy())?;
            cx.write(identity(&q, "NuGet", "Installed", &file.display().to_string()))?;
        }
    }
    Ok(())
}
/// Packages below the folder of the NuGet provider.
fn nuget_installed(home: &Path) -> Vec<(Pkg, PathBuf)> {
    let mut o = vec![];
    for d in std::fs::read_dir(home).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        for f in std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()).filter(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("nupkg"))) {
            if let Some(p) = crate::zip::open(&f.to_string_lossy()).and_then(|mut z| nupkg::spec(&mut z)).ok().flatten() {
                o.push((Pkg { repo: Rc::new(Repo { name: f.display().to_string(), ..Default::default() }), ..p }, f));
            }
        }
    }
    o
}
fn get_package(cx: &mut Cx, remove: bool) -> R<()> {
    let (n, p) = providers(cx);
    let ids = names(cx, "Name");
    let pats: Vec<Wildcard> = ids.iter().map(|n| Wildcard::new(n, true)).collect();
    let is = |id: &str| pats.is_empty() || pats.iter().any(|w| w.is_match(id));
    let mut hit = vec![false; ids.len()];
    let mark = |id: &str, hit: &mut Vec<bool>| pats.iter().enumerate().for_each(|(i, w)| hit[i] |= w.is_match(id));
    let w = want(cx, ids.len().max(1), false)?;
    if p {
        let at = install::places(cx.str("Scope").as_deref());
        let k = package_kind(cx);
        let mut l: Vec<Installed> = install::installed(cx.sh, &at).into_iter().filter(|i| is(&i.pkg.id) && w.as_ref().is_none_or(|w| w.holds(&i.pkg.ver)) && (!cx.args.has("Type") || k == Kind::None || k == i.pkg.kind)).collect();
        if !cx.switch("AllVersions") {
            l.dedup_by(|a, b| a.pkg.id.eq_ignore_ascii_case(&b.pkg.id));
        }
        for i in l {
            mark(&i.pkg.id, &mut hit);
            if !remove {
                cx.write(identity(&i.pkg, "PowerShellGet", "Installed", &i.path.display().to_string()))?;
            } else if cx.should_process(&format!("Version '{}' of {} '{}'", i.pkg.ver.full(), noun(i.pkg.kind), i.pkg.id), "Uninstall-Package")? {
                match install::remove(&i, &at) {
                    Ok(()) => cx.write(identity(&i.pkg, "PowerShellGet", "Uninstalled", &i.location))?,
                    Err(e) => cx.err(EX, format!("The package '{}' could not be removed: {e}", i.pkg.id), "UnableToUninstall", "PermissionDenied", Value::str(&i.pkg.id))?,
                }
            }
        }
    }
    if n {
        let home = cx.str("Destination").map(|d| PathBuf::from(cx.sh.resolve_fs_path(&d))).unwrap_or_else(nuget_home);
        for (q, f) in nuget_installed(&home).into_iter().filter(|(q, _)| is(&q.id) && w.as_ref().is_none_or(|w| w.holds(&q.ver))) {
            mark(&q.id, &mut hit);
            if !remove {
                cx.write(identity(&q, "NuGet", "Installed", &f.display().to_string()))?;
            } else if cx.should_process(&format!("Package '{}' version '{}'", q.id, q.ver), "Uninstall-Package")? {
                let Some(d) = f.parent().filter(|d| d.parent() == Some(home.as_path())) else { continue };
                match std::fs::remove_dir_all(d) {
                    Ok(()) => cx.write(identity(&q, "NuGet", "Uninstalled", &f.display().to_string()))?,
                    Err(e) => cx.err(EX, format!("The package '{}' could not be removed: {e}", q.id), "UnableToUninstall", "PermissionDenied", Value::str(&q.id))?,
                }
            }
        }
    }
    for (i, n) in ids.iter().enumerate().filter(|(_, n)| !Wildcard::has_wildcards(n)) {
        if !hit[i] {
            cx.err(EX, format!("No package found for '{n}'."), "NoMatchFound", "ObjectNotFound", cmdlet(if remove { "UninstallPackage" } else { "GetPackage" }))?;
        }
    }
    Ok(())
}
fn uninstall_package(cx: &mut Cx) -> R<()> {
    if cx.args.has("InputObject") && !is_name(cx) {
        return uninstall_items(cx, Kind::None, "Uninstall-Package");
    }
    get_package(cx, true)
}

/// Credential providers are programs of NuGet; none is started here.
fn creds(cx: &mut Cx) -> R<()> {
    cx.sh.warn("Credential providers are not supported. Pass credentials with -Credential.")
}

fn options(sh: &mut Shell, v: &Value) -> R<String> {
    Ok(sh.get_member(v, "DynamicOptions")?.to_vec().iter().map(|o| sh.get_member(o, "Name").map(|n| n.to_string_lossy())).collect::<R<Vec<_>>>()?.join(", "))
}
const PART: [&str; 3] = ["Microsoft.PowerShell.Commands.PSGetCommandInfo", "Microsoft.PowerShell.Commands.PSGetDscResourceInfo", "Microsoft.PowerShell.Commands.PSGetRoleCapabilityInfo"];
static VIEWS: &[ViewDef] = &[
    ViewDef { types: &[PSREPO], group: None, kind: ViewKind::Table { cols: &[col("Name", 25, P("Name")), col("InstallationPolicy", 20, P("InstallationPolicy")), col("SourceLocation", 0, P("SourceLocation"))], autosize: false } },
    ViewDef { types: &[ITEM], group: None, kind: ViewKind::Table { cols: &[col("Version", 20, P("Version")), col("Name", 35, P("Name")), col("Repository", 20, P("Repository")), col("Description", 0, P("Description"))], autosize: false } },
    ViewDef { types: &PART, group: None, kind: ViewKind::Table { cols: &[col("Name", 35, P("Name")), col("Version", 10, P("Version")), col("ModuleName", 35, P("ModuleName")), col("Repository", 0, P("Repository"))], autosize: false } },
    ViewDef { types: &["Microsoft.PowerShell.Commands.PSScriptInfo"], group: None, kind: ViewKind::Table { cols: &[col("Version", 20, P("Version")), col("Name", 25, P("Name")), col("Author", 20, P("Author")), col("Description", 0, P("Description"))], autosize: false } },
    ViewDef { types: &["Microsoft.PackageManagement.Packaging.SoftwareIdentity"], group: None, kind: ViewKind::Table { cols: &[col("Name", 30, P("Name")), col("Version", 16, P("Version")), col("Source", 16, P("Source")), col("Summary", 0, P("Summary"))], autosize: false } },
    ViewDef { types: &["Microsoft.PackageManagement.Packaging.PackageSource"], group: None, kind: ViewKind::Table { cols: &[col("Name", 32, P("Name")), col("ProviderName", 16, P("ProviderName")), col("IsTrusted", 10, P("IsTrusted")), col("Location", 0, P("Location"))], autosize: false } },
    ViewDef { types: &["Microsoft.PackageManagement.Implementation.PackageProvider"], group: None, kind: ViewKind::Table { cols: &[col("Name", 24, P("Name")), col("Version", 16, P("Version")), col("DynamicOptions", 0, F(options))], autosize: false } },
];

pub fn register(sh: &mut Shell) {
    crate::add(
        sh,
        &[
            ("get-psrepository", Proc(get_repo)),
            ("register-psrepository", Proc(register_repo)),
            ("set-psrepository", Proc(set_repo)),
            ("unregister-psrepository", Proc(unregister_repo)),
            ("find-module", Proc(|cx| find(cx, Kind::Module))),
            ("find-script", Proc(|cx| find(cx, Kind::Script))),
            ("find-command", Proc(|cx| find_part(cx, "Command", PART[0]))),
            ("find-dscresource", Proc(|cx| find_part(cx, "DscResource", PART[1]))),
            ("find-rolecapability", Proc(|cx| find_part(cx, "RoleCapability", PART[2]))),
            ("save-module", Proc(|cx| save_items(cx, Kind::Module))),
            ("save-script", Proc(|cx| save_items(cx, Kind::Script))),
            ("install-module", Proc(|cx| install_items(cx, Kind::Module))),
            ("install-script", Proc(|cx| install_items(cx, Kind::Script))),
            ("update-module", Proc(|cx| update_items(cx, Kind::Module))),
            ("update-script", Proc(|cx| update_items(cx, Kind::Script))),
            ("uninstall-module", Proc(|cx| uninstall_items(cx, Kind::Module, "Uninstall-Module"))),
            ("uninstall-script", Proc(|cx| uninstall_items(cx, Kind::Script, "Uninstall-Script"))),
            ("get-installedmodule", Proc(|cx| installed_items(cx, Kind::Module))),
            ("get-installedscript", Proc(|cx| installed_items(cx, Kind::Script))),
            ("publish-module", Proc(|cx| publish_items(cx, Kind::Module))),
            ("publish-script", Proc(|cx| publish_items(cx, Kind::Script))),
            ("get-credsfromcredentialprovider", Proc(creds)),
            ("get-packagesource", Proc(get_source)),
            ("register-packagesource", Proc(register_source)),
            ("set-packagesource", Proc(set_source)),
            ("unregister-packagesource", Proc(unregister_source)),
            ("get-packageprovider", Proc(get_provider)),
            ("import-packageprovider", Proc(use_provider)),
            ("install-packageprovider", Proc(use_provider)),
            ("find-packageprovider", Proc(find_provider)),
            ("find-package", Proc(find_package)),
            ("save-package", Proc(save_package)),
            ("install-package", Proc(install_package)),
            ("get-package", Proc(|cx| get_package(cx, false))),
            ("uninstall-package", Proc(uninstall_package)),
        ],
    );
    rsh_core::format::register_views(VIEWS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let d = std::env::temp_dir().join(format!("rsh-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("r.xml");
        assert_eq!(load(&p).unwrap(), [gallery()]);
        let l = vec![gallery(), Source { name: "Ü & x".into(), source: "C:\\r".into(), trusted: true, ..Default::default() }];
        save(&p, &l).unwrap();
        assert_eq!(load(&p).unwrap(), l);
        std::fs::write(&p, "x").unwrap();
        assert!(load(&p).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
