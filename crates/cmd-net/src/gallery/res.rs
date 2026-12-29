//! `*-PSResource`: find, save, install, update, uninstall, pack, publish.

use super::feed::{Api, Dep, Feed, Kind, Pkg, Query, Repo, Trouble};
use super::install::{self, Bad, Dest, Installed, Style};
use super::nupkg;
use super::repo::{self, me};
use super::version::{Range, Ver, Want};
use crate::web::login_of;
use rsh_core::dotnet::{names, FsItem, UriObj};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::Cx;
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_int, Ty};
use rsh_core::value::*;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const NS: &str = "Microsoft.PowerShell.PSResourceGet.UtilClasses";
const INVALID_OP: &str = "System.Management.Automation.PSInvalidOperationException";
const NOT_FOUND: &str = "Microsoft.PowerShell.PSResourceGet.UtilClasses.ResourceNotFoundException";

// ---- objects --------------------------------------------------------------------------

/// `NuGet.Versioning.VersionRange`
struct RangeObj(Range);
impl NativeObj for RangeObj {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn type_name(&self) -> Rc<str> {
        "NuGet.Versioning.VersionRange".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["MinVersion", "MaxVersion", "IsMinInclusive", "IsMaxInclusive", "HasLowerBound", "HasUpperBound"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let r = &self.0;
        let v = |v: &Option<Ver>| v.as_ref().map_or(Value::Null, |v| Value::string(v.norm()));
        Some(match n.to_ascii_lowercase().as_str() {
            "minversion" => v(&r.min),
            "maxversion" => v(&r.max),
            "ismininclusive" => Value::Bool(r.min_in),
            "ismaxinclusive" => Value::Bool(r.max_in),
            "haslowerbound" => Value::Bool(r.min.is_some()),
            "hasupperbound" => Value::Bool(r.max.is_some()),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        self.0.to_string()
    }
}

/// `PSResourceInfo`
pub struct Res {
    pub pkg: Rc<Pkg>,
    pub inst: Option<Installed>,
}
pub fn uri(t: &str) -> Value {
    if t.is_empty() { Value::Null } else { Value::native(UriObj::new(t)) }
}
impl NativeObj for Res {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn type_name(&self) -> Rc<str> {
        format!("{NS}.PSResourceInfo").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&[
            "AdditionalMetadata", "Author", "CompanyName", "Copyright", "Dependencies", "Description", "IconUri", "Includes", "InstalledDate", "InstalledLocation", "IsPrerelease", "LicenseUri", "Name", "Prerelease", "ProjectUri", "PublishedDate", "ReleaseNotes", "Repository",
            "RepositorySourceLocation", "Tags", "Type", "UpdatedDate", "Version",
        ])
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = &self.pkg;
        let s = |t: &str| Value::str(t);
        let date = |d: Option<rsh_core::datetime::DateTime>| match d {
            Some(d) => Value::Date(d),
            // Metadata without the date shows the smallest one.
            None if self.inst.is_some() => rsh_core::datetime::DateTime::ymd(1, 1, 1).map_or(Value::Null, Value::Date),
            None => Value::Null,
        };
        Some(match n.to_ascii_lowercase().as_str() {
            "additionalmetadata" => {
                let h = PsHash::ordered();
                match &self.inst {
                    Some(i) if !i.more.is_empty() => i.more.iter().for_each(|(k, v)| h.set_str(k, s(v))),
                    _ => {
                        h.set_str("NormalizedVersion", Value::string(p.ver.norm()));
                        if p.exact {
                            h.set_str("IsPrerelease", s(if p.ver.pre.is_empty() { "False" } else { "True" }));
                        }
                    }
                }
                Value::hash(h)
            }
            "author" => s(&p.authors),
            "companyname" => s(&p.company),
            "copyright" => s(&p.copyright),
            "dependencies" => Value::typed_array(Ty::Named(format!("{NS}.Dependency").into()), p.deps.iter().map(|d| obj(&format!("{NS}.Dependency"), [("Name", s(&d.name)), ("VersionRange", Value::native(RangeObj(d.range.clone())))])).collect()),
            "description" => s(&p.description),
            "iconuri" => uri(&p.icon),
            "includes" => {
                let l = install::includes(p).map(|(k, l)| (k, if l.is_empty() && !["Cmdlet", "Command", "DscResource"].contains(&k) { Value::Null } else { Value::strings(l) }));
                obj(&format!("{NS}.ResourceIncludes"), l)
            }
            "installeddate" => date(self.inst.as_ref().and_then(|i| i.at)),
            "installedlocation" => self.inst.as_ref().map_or(Value::Null, |i| s(&i.location)),
            "isprerelease" => Value::Bool(!p.ver.pre.is_empty()),
            "licenseuri" => uri(&p.license),
            "name" => s(&p.id),
            "prerelease" => s(&p.ver.pre),
            "projecturi" => uri(&p.project),
            "publisheddate" => p.published.map_or(Value::Null, Value::Date),
            "releasenotes" => s(&p.notes),
            "repository" => s(&p.repo.name),
            "repositorysourcelocation" => s(&p.repo.uri),
            // Names of commands are not tags in the format of PowerShellGet.
            "tags" => match self.inst.as_ref().and_then(|i| i.raw.as_ref()) {
                Some(Value::Obj(o)) if o.note("PackageManagementProvider").is_some() => o.note("Tags").unwrap_or(Value::Null),
                _ => Value::strings(&p.tags),
            },
            "type" => enum_int(&format!("{NS}.ResourceType"), p.kind as i64),
            "updateddate" => date(self.inst.as_ref().and_then(|i| i.updated)),
            "version" => p.ver.value(),
            _ => return None,
        })
    }
}
pub fn found(p: Pkg) -> Value {
    Value::native(Res { pkg: Rc::new(p), inst: None })
}
fn shown(i: Installed) -> Value {
    Value::native(Res { pkg: i.pkg.clone(), inst: Some(i) })
}

// ---- searching ----------------------------------------------------------------------------

/// Reports a failure of a repository and carries on; interrupts end the command.
pub fn report(cx: &mut Cx, t: Trouble, r: &Repo) -> R<()> {
    match t {
        Trouble::Flow(f) => Err(f),
        Trouble::Missing => cx.err(NOT_FOUND, "Response returned status code package: Not Found.", "ResourceNotFound", "InvalidResult", me("FindPSResource")),
        Trouble::Text(m) => cx.err("System.Net.Http.HttpRequestException", format!("'{m}' Request to repository '{}' failed.", r.name), "HttpRequestFailed", "ConnectionError", Value::str(&r.uri)),
    }
}
fn missing(cx: &mut Cx, id: &str, want: Option<&str>, r: &Repo) -> R<()> {
    let v = want.map(|v| format!(", version '{v}'")).unwrap_or_default();
    let (dot, who) = if matches!(r.api, Api::V2 | Api::NugetServer) { (".", "V2ServerAPICalls") } else { ("", "FindHelper") };
    cx.err(NOT_FOUND, format!("Package with name '{id}'{v} could not be found in repository '{}'{dot}", r.name), "PackageNotFound", "ObjectNotFound", me(who))
}
fn want_of(cx: &mut Cx, who: &str) -> R<Want> {
    let t = cx.str("Version").unwrap_or_default();
    match Want::parse(&t) {
        Some(w) => Ok(w),
        None => throw("System.ArgumentException", "Argument for -Version parameter is not in the proper format", "IncorrectVersionFormat", "InvalidArgument", me(who)),
    }
}
/// One client for each repository of the command.
pub fn feeds(cx: &mut Cx, l: Vec<Rc<Repo>>) -> R<Vec<Feed>> {
    let c = if cx.args.has("Credential") { cx.args.val("Credential").clone() } else { Value::Null };
    let login = login_of(cx.sh, &c);
    let mut o = vec![];
    for r in l {
        if login.is_none() && (r.credential.is_some() || !r.provider.is_empty() && !r.provider.eq_ignore_ascii_case("None")) {
            cx.sh.warn(&format!("Stored credentials of the repository '{}' cannot be read. Pass them with -Credential.", r.name))?;
        }
        o.push(Feed::new(cx.sh, r, login.clone()));
    }
    Ok(o)
}

/// Adds the newest suitable version of every dependency.
pub fn closure(f: &Feed, p: &Pkg, pre: bool, seen: &mut Vec<(String, Ver)>, out: &mut Vec<Pkg>) -> Result<(), (String, Trouble)> {
    for d in &p.deps {
        if seen.iter().any(|(n, v)| n.eq_ignore_ascii_case(&d.name) && d.range.holds(v)) {
            continue;
        }
        let bad = |t| (d.name.clone(), t);
        let l = match (&d.range.min, &d.range.max) {
            (Some(a), Some(b)) if a == b => f.listed(&d.name, &Want::Exact(a.clone()), pre),
            // Without an upper end the newest version is the answer.
            (_, None) => match f.latest(&d.name, pre) {
                Ok(Some(q)) if d.range.holds(&q.ver) => Ok(vec![q]),
                Ok(_) => f.listed(&d.name, &Want::Any(d.range.clone()), true),
                Err(e) => Err(e),
            },
            _ => f.listed(&d.name, &Want::Any(d.range.clone()), pre),
        };
        let q = l.map_err(bad)?.into_iter().next().ok_or_else(|| bad(Trouble::Text(format!("Dependency '{}' with version range '{}' could not be found in repository '{}'.", d.name, d.range, f.repo.name))))?;
        seen.push((q.id.clone(), q.ver.clone()));
        out.push(q.clone());
        closure(f, &q, pre, seen, out)?;
    }
    Ok(())
}

/// Words for a search by tags. Quotes make the server look for the exact form,
/// so they are only used where a tag needs them.
pub fn tag_query(l: &[String]) -> String {
    l.iter().map(|t| if t.contains(char::is_whitespace) { format!("tag:\"{}\"", t.replace('"', "")) } else { format!("tag:{t}") }).collect::<Vec<_>>().join(" ")
}

pub fn find(cx: &mut Cx) -> R<()> {
    let repos = repo::pick(cx, "FindHelper")?;
    let pre = cx.switch("Prerelease");
    let strs = |cx: &Cx, n: &str| cx.args.strs(n).into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
    // Commands and DSC resources are found through their tags.
    for (par, tag) in [("CommandName", "PSCommand_"), ("DscResourceName", "PSDscResource_")] {
        if !cx.args.has(par) {
            continue;
        }
        for f in feeds(cx, repos)? {
            for n in strs(cx, par) {
                let mut any = false;
                let q = Query { text: format!("tag:{tag}{n}"), pre, ..Default::default() };
                let r = f.search(&q, &mut |p| {
                    // The server also finds similar tags.
                    if p.has_tag(&format!("{tag}{n}")) {
                        any = true;
                        let v = obj(&format!("{NS}.PSCommandResourceInfo"), [("Names", Value::strings([&n])), ("ParentResource", found(p))]);
                        cx.write(v)?;
                    }
                    Ok(())
                });
                match r {
                    Err(t) => report(cx, t, &f.repo)?,
                    Ok(()) if !any => cx.err(NOT_FOUND, format!("Package with Command '{n}' could not be found in repository '{}'.", f.repo.name), "PackageWithSpecifiedCmdOrDSCNotFound", "ObjectNotFound", me("V2ServerAPICalls"))?,
                    Ok(()) => {}
                }
            }
        }
        return Ok(());
    }
    let (ids, tags) = (strs(cx, "Name"), strs(cx, "Tag"));
    let kind = Kind::named(&cx.str("Type").unwrap_or_default());
    if ids.is_empty() && tags.is_empty() && kind == Kind::None {
        return throw(INVALID_OP, "Name parameter must be provided, unless Tag or Type parameters are used.", "NameParameterNotProvided", "InvalidOperation", me("FindPSResource"));
    }
    let want = want_of(cx, "FindPSResource")?;
    let vtext = cx.str("Version").unwrap_or_default();
    if want != Want::Latest && ids.iter().any(|n| Wildcard::has_wildcards(n)) {
        let k = if matches!(want, Want::Exact(_)) { "specific version" } else { "version range" };
        return cx.err("System.ArgumentException", format!("Name cannot contain or equal wildcard when using {k}."), "InvalidWildCardUsage", "InvalidOperation", me("FindHelper"));
    }
    let deps = cx.switch("IncludeDependencies");
    let fits = |p: &Pkg| (kind == Kind::None || p.kind == kind) && tags.iter().all(|t| p.has_tag(t));
    let feeds = feeds(cx, repos)?;
    let named = cx.args.has("Repository");
    let mut hit = vec![false; ids.len()];
    let mut trouble = vec![];
    for f in &feeds {
        if ids.is_empty() {
            let text = tag_query(&tags);
            let mut any = false;
            let r = f.search(&Query { text, kind, pre, ..Default::default() }, &mut |p| {
                // The gallery also finds other forms of a word.
                if f.repo.api == Api::V2 || fits(&p) {
                    any = true;
                    cx.write(found(p))?;
                }
                Ok(())
            });
            match r {
                // A registry cannot search by tag; that matters only when it was asked for.
                Err(Trouble::Text(_)) if f.repo.api == Api::ContainerRegistry && !named => {}
                Err(t) => report(cx, t, &f.repo)?,
                Ok(()) if !any && !tags.is_empty() => cx.err(NOT_FOUND, format!("Package with Tags '{}' could not be found in repository '{}'.", tags.join(", "), f.repo.name), "PackageWithSpecifiedTagsNotFound", "ObjectNotFound", me("V2ServerAPICalls"))?,
                Ok(()) => {}
            }
            continue;
        }
        for (i, id) in ids.iter().enumerate() {
            if Wildcard::has_wildcards(id) {
                let r = f.search(&Query { name: if id == "*" { String::new() } else { id.clone() }, kind, pre, ..Default::default() }, &mut |p| {
                    if fits(&p) {
                        cx.write(found(p))?;
                    }
                    Ok(())
                });
                hit[i] = true;
                if let Err(t) = r {
                    report(cx, t, &f.repo)?;
                }
                continue;
            }
            let r = match &want {
                Want::Latest => f.latest(id, pre).map(|p| p.into_iter().collect()),
                w => f.listed(id, w, pre),
            };
            let l: Vec<Pkg> = match r {
                Err(Trouble::Missing) => vec![],
                Err(t) => {
                    report(cx, t, &f.repo)?;
                    continue;
                }
                Ok(l) => l.into_iter().filter(fits).collect(),
            };
            if l.is_empty() {
                trouble.push((i, f.repo.clone()));
            }
            for p in l {
                hit[i] = true;
                let mut more = vec![];
                let mut seen = vec![(p.id.clone(), p.ver.clone())];
                let r = if deps { closure(f, &p, pre, &mut seen, &mut more) } else { Ok(()) };
                cx.write(found(p))?;
                cx.write_all(more.into_iter().map(found))?;
                if let Err((_, t)) = r {
                    report(cx, t, &f.repo)?;
                }
            }
        }
    }
    // A package missing in one of several repositories is no problem when
    // another one has it.
    for (i, r) in trouble {
        if named || !hit[i] {
            missing(cx, &ids[i], Some(&*vtext).filter(|v| !v.is_empty()), &r)?;
        }
    }
    Ok(())
}

// ---- installing ------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Task {
    Save,
    Install,
    Update,
}
impl Task {
    fn who(self) -> &'static str {
        ["SavePSResource", "InstallPSResource", "UpdatePSResource"][self as usize]
    }
}

/// What to fetch, however it was given.
struct Job {
    id: String,
    want: Want,
    text: String,
    pre: bool,
    repos: Vec<Rc<Repo>>,
}

pub struct Ways {
    pub style: Style,
    pub nupkg: bool,
    pub accept: bool,
    pub signed: bool,
    pub clobber: bool,
    pub quiet: bool,
}

/// `Yes to all` and `No to all` last for one command.
#[derive(Default)]
pub struct Answers {
    pub all: Option<bool>,
}
/// Asks before something from an untrusted repository is used.
pub fn trust(cx: &mut Cx, name: &str, a: &mut Answers) -> R<bool> {
    let text = format!("You are installing the modules from an untrusted repository. If you trust this repository, change its Trusted value by running the Set-PSResourceRepository cmdlet. Are you sure you want to install the PSResource from '{name}'?");
    ask(cx, "Untrusted repository", &text, a)
}
pub fn ask(cx: &mut Cx, title: &str, text: &str, a: &mut Answers) -> R<bool> {
    use std::io::IsTerminal;
    if let Some(x) = a.all {
        return Ok(x);
    }
    if cx.sh.host.noninteractive || !std::io::stdin().is_terminal() {
        return throw(INVALID_OP, "PowerShell is in NonInteractive mode. Read and Prompt functionality is not available.", "InvalidOperation", "InvalidOperation", Value::Null);
    }
    let i = cx.sh.host.choice(title, text, &["&Yes", "Yes to &All", "&No", "No to A&ll"], 2);
    if i % 2 == 1 {
        a.all = Some(i == 1);
    }
    Ok(i < 2)
}

/// Version a module manifest names, and nothing else from it.
pub fn manifest(sh: &mut Shell, dir: &Path, id: &str) -> R<Option<Rc<PsHash>>> {
    let f = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).find(|f| f.file_name().unwrap_or_default().to_string_lossy().eq_ignore_ascii_case(&format!("{id}.psd1")));
    match f {
        None => Ok(None),
        Some(f) => match sh.read_data_file(&f.to_string_lossy())? {
            Value::Hash(h) => Ok(Some(h)),
            _ => Ok(None),
        },
    }
}

fn licence(cx: &mut Cx, dir: &Path, p: &Pkg, yes: bool, a: &mut Answers) -> R<()> {
    if !p.ask_license || yes {
        return Ok(());
    }
    let text = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).find(|f| f.file_name().unwrap_or_default().to_string_lossy().eq_ignore_ascii_case("license.txt")).and_then(|f| std::fs::read_to_string(f).ok());
    let q = format!("Do you accept the license terms for module '{}'?", p.id);
    let full = text.map_or(q.clone(), |t| format!("{t}\n{q}"));
    use std::io::IsTerminal;
    let open = !cx.sh.host.noninteractive && std::io::stdin().is_terminal();
    if open && ask(cx, "License Acceptance", &full, a)? {
        return Ok(());
    }
    throw("System.ArgumentException", format!("License acceptance is required for package '{}'. Rerun the command with -AcceptLicense.", p.id), "LicenseAcceptanceRequired", "PermissionDenied", Value::str(&p.id))
}

/// All files of kinds that carry signatures must be signed and trusted.
fn signatures(p: &Pkg, dir: &Path) -> R<()> {
    #[cfg(windows)]
    for (n, f) in nupkg::tree(dir).unwrap_or_default() {
        let e = f.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        if ["ps1", "psm1", "psd1", "ps1xml", "cdxml", "dll", "exe", "cat", "mof"].contains(&e.as_str()) {
            let s = crate::sign::signature(&f.to_string_lossy(), None);
            if !s.valid() {
                return throw("System.ArgumentException", format!("The signature of '{n}' in the package '{}' is not valid: {}", p.id, s.message()), "InvalidSignature", "InvalidData", Value::str(&p.id));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = dir;
    Ok(())
}

/// Commands of the new module that another installed module already has.
fn clashes(cx: &mut Cx, h: &PsHash, id: &str) -> R<()> {
    let mut mine: Vec<String> = vec![];
    for k in ["FunctionsToExport", "CmdletsToExport", "AliasesToExport"] {
        mine.extend(h.get_str(k).unwrap_or(Value::Null).to_vec().iter().map(|v| v.to_string_lossy()).filter(|n| !n.is_empty() && !Wildcard::has_wildcards(n)));
    }
    for (name, file) in rsh_core::module::available_modules() {
        if name.eq_ignore_ascii_case(id) || !file.extension().is_some_and(|e| e.eq_ignore_ascii_case("psd1")) {
            continue;
        }
        let Ok(Value::Hash(o)) = cx.sh.read_data_file(&file.to_string_lossy()) else { continue };
        let theirs: Vec<String> = ["FunctionsToExport", "CmdletsToExport", "AliasesToExport"].iter().flat_map(|k| o.get_str(k).unwrap_or(Value::Null).to_vec()).map(|v| v.to_string_lossy().to_lowercase()).collect();
        let l: Vec<&str> = mine.iter().filter(|n| theirs.contains(&n.to_lowercase())).map(|s| s.as_str()).collect();
        if !l.is_empty() {
            return throw("System.ArgumentException", format!("The following commands are already available on this system: '{}'. The package '{id}' cannot be installed with -NoClobber because the module '{name}' has them.", l.join(", ")), "CommandAlreadyExists", "ResourceExists", Value::str(id));
        }
    }
    Ok(())
}

/// Downloads and places one package.
pub fn fetch(cx: &mut Cx, f: &Feed, p: &Rc<Pkg>, d: &Dest, w: &Ways, a: &mut Answers) -> R<Option<Installed>> {
    let r = go(cx, f, p, d, w, a);
    cx.sh.host.clear_progress();
    match r {
        Ok(i) => Ok(Some(i)),
        Err(Bad::Flow(f)) => cx.soften(Err::<Installed, _>(f)),
        Err(Bad::Io(e)) => {
            cx.err(INVALID_OP, format!("Package '{}' could not be installed: {e}", p.id), "InstallPackageFailed", "InvalidOperation", Value::str(&p.id))?;
            Ok(None)
        }
    }
}
fn go(cx: &mut Cx, f: &Feed, p: &Rc<Pkg>, d: &Dest, w: &Ways, a: &mut Answers) -> Result<Installed, Bad> {
    let what = format!("{} {}", p.id, p.ver);
    if !w.quiet {
        cx.sh.host.progress(&what, "Downloading", 10);
    }
    let b = match f.download(p) {
        Ok(b) => b,
        Err(Trouble::Flow(f)) => return Err(f.into()),
        Err(Trouble::Missing) => return Err(std::io::Error::other(format!("The repository '{}' does not have the file.", p.repo.name)).into()),
        Err(Trouble::Text(t)) => return Err(std::io::Error::other(t).into()),
    };
    if w.nupkg {
        let to = d.modules.join(format!("{}.{}.nupkg", p.id, p.ver));
        std::fs::create_dir_all(&d.modules)?;
        repo::replace(&to, &b)?;
        return Ok(Installed { pkg: p.clone(), at: Some(rsh_core::datetime::DateTime::now()), location: d.modules.display().to_string(), path: to, ..Default::default() });
    }
    if !w.quiet {
        cx.sh.host.progress(&what, "Unpacking", 70);
    }
    install::place(
        p,
        b,
        d,
        w.style,
        &mut |dir, p| {
            licence(cx, dir, p, w.accept, a)?;
            if w.signed {
                signatures(p, dir)?;
            }
            let Some(h) = manifest(cx.sh, dir, &p.id)? else { return Ok(None) };
            if w.clobber {
                clashes(cx, &h, &p.id)?;
            }
            Ok(h.get_str("ModuleVersion").map(|v| v.to_string_lossy()))
        },
        &mut || true,
    )
}

/// Resolves `-RequiredResource`, `-RequiredResourceFile`, objects and names.
fn jobs(cx: &mut Cx, task: Task) -> R<Vec<Job>> {
    let mut l = vec![];
    if cx.args.has("InputObject") {
        let all = repo::read()?;
        for v in cx.args.val("InputObject").to_vec() {
            let Some(r) = v.as_native::<Res>() else {
                let mut g = |n: &str| cx.sh.try_member(&v, n).ok().flatten().map(|x| x.to_string_lossy()).unwrap_or_default();
                let (id, mut t, pre, rn) = (g("Name"), g("Version"), g("Prerelease"), g("Repository"));
                if !pre.is_empty() && !t.contains('-') {
                    t += &format!("-{pre}");
                }
                let Some(ver) = Ver::parse(&t) else { continue };
                let repos = all.iter().filter(|r| r.name.eq_ignore_ascii_case(&rn)).cloned().map(Rc::new).collect();
                l.push(Job { id, want: Want::Exact(ver), text: t, pre: !pre.is_empty(), repos });
                continue;
            };
            let p = &r.pkg;
            let repos = all.iter().filter(|r| r.name.eq_ignore_ascii_case(&p.repo.name)).cloned().map(Rc::new).collect();
            l.push(Job { id: p.id.clone(), want: Want::Exact(p.ver.clone()), text: p.ver.norm(), pre: !p.ver.pre.is_empty(), repos });
        }
        return Ok(l);
    }
    let from = if cx.args.has("RequiredResource") {
        Some(cx.args.val("RequiredResource").clone())
    } else if let Some(f) = cx.str("RequiredResourceFile") {
        let p = cx.sh.resolve_fs_path(&f);
        if p.to_ascii_lowercase().ends_with(".json") {
            Some(Value::string(rsh_core::error::io(std::fs::read_to_string(&p), &p)?))
        } else {
            Some(cx.sh.read_data_file(&p)?)
        }
    } else {
        None
    };
    if let Some(v) = from {
        let v = match &v {
            Value::Str(t) => match crate::json::parse(t) {
                Some(j) => j.to_value(),
                None => return throw("System.ArgumentException", "The argument for -RequiredResource is neither a hashtable nor valid JSON.", "RequiredResourceNotInProperJsonFormat", "InvalidData", me(task.who())),
            },
            _ => v,
        };
        let pairs: Vec<(String, Value)> = match &v {
            Value::Hash(h) => h.entries().into_iter().map(|(k, v)| (k.to_string_lossy(), v)).collect(),
            Value::Obj(o) => o.members.borrow().0.iter().filter_map(|(k, m)| if let Member::Note(v) = m { Some((k.to_string(), v.clone())) } else { None }).collect(),
            _ => vec![],
        };
        let all = repo::read()?;
        for (id, v) in pairs {
            let mut g = |n: &str| match &v {
                Value::Hash(h) => h.get_str(n).map(|x| x.to_string_lossy()).unwrap_or_default(),
                Value::Obj(_) => cx.sh.try_member(&v, n).ok().flatten().map(|x| x.to_string_lossy()).unwrap_or_default(),
                _ => String::new(),
            };
            let text = if matches!(v, Value::Str(_)) { v.to_string_lossy() } else { g("version") };
            let (rn, pre) = (g("repository"), g("prerelease").eq_ignore_ascii_case("true"));
            let Some(want) = Want::parse(&text) else {
                return throw("System.ArgumentException", format!("The version '{text}' of '{id}' is not in the proper format"), "IncorrectVersionFormat", "InvalidArgument", me(task.who()));
            };
            let repos = all.iter().filter(|r| rn.is_empty() || r.name.eq_ignore_ascii_case(&rn)).cloned().map(Rc::new).collect();
            l.push(Job { id, want, text, pre, repos });
        }
        return Ok(l);
    }
    let want = want_of(cx, task.who())?;
    let repos = repo::pick(cx, "InstallHelper")?;
    let text = cx.str("Version").unwrap_or_default().to_string();
    let pre = cx.switch("Prerelease");
    for id in cx.args.strs("Name").into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
        if Wildcard::has_wildcards(&id) {
            let verb = ["Save", "Install", "Update"][task as usize];
            return throw(INVALID_OP, format!("Name with wildcards is not supported for {verb}-PSResource cmdlet"), "NameContainsWildcard", "InvalidArgument", me(task.who()));
        }
        l.push(Job { id, want: want.clone(), text: text.clone(), pre, repos: repos.clone() });
    }
    Ok(l)
}

fn run(cx: &mut Cx, task: Task, jobs: Vec<Job>, d: &Dest, w: &Ways, newer: Option<&[Installed]>) -> R<()> {
    let have = if task == Task::Save { vec![] } else { install::installed(cx.sh, &install::places(None)) };
    let (skip_deps, again) = (cx.switch("SkipDependencyCheck"), cx.switch("Reinstall") || cx.switch("Force"));
    let mut a = Answers::default();
    let mut agreed: Vec<String> = vec![];
    let mut done: Vec<(String, Ver)> = vec![];
    for j in jobs {
        let mut found = None;
        let fs = feeds(cx, j.repos.clone())?;
        for f in &fs {
            if !f.repo.trusted && !cx.switch("TrustRepository") && !agreed.contains(&f.repo.name) {
                if !trust(cx, &f.repo.name, &mut a)? {
                    continue;
                }
                agreed.push(f.repo.name.clone());
            }
            let r = match &j.want {
                Want::Latest => f.latest(&j.id, j.pre).map(|p| p.into_iter().collect()),
                w => f.listed(&j.id, w, j.pre),
            };
            match r {
                Ok(l) => found = l.into_iter().next().map(|p| (f, p)),
                Err(Trouble::Missing) => {}
                Err(t) => report(cx, t, &f.repo)?,
            }
            if found.is_some() {
                break;
            }
        }
        let Some((f, p)) = found else {
            let names = j.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ");
            let v = if j.text.is_empty() { String::new() } else { format!(" with version '{}'", j.text) };
            cx.err(NOT_FOUND, format!("Package(s) '{}'{v} could not be installed from repository '{names}'.", j.id), "InstallPackageFailure", "InvalidData", me(task.who()))?;
            continue;
        };
        if let Some(old) = newer {
            if old.iter().any(|i| i.pkg.id.eq_ignore_ascii_case(&p.id) && i.pkg.ver >= p.ver) && !again {
                cx.sh.verbose(&format!("Installed package '{}' is already at the requested version.", p.id))?;
                continue;
            }
        }
        let is_there = |id: &str, r: &dyn Fn(&Ver) -> bool| have.iter().any(|i| i.pkg.id.eq_ignore_ascii_case(id) && r(&i.pkg.ver));
        if task != Task::Save && !again && (is_there(&p.id, &|v| *v == p.ver) || install::present(d, &p.id, &p.ver)) {
            cx.sh.warn(&format!("Resource '{}' with version '{}' is already installed.  If you would like to reinstall, please run the cmdlet again with the -Reinstall parameter", p.id, p.ver))?;
            continue;
        }
        let mut list = vec![p.clone()];
        if !skip_deps {
            let mut seen = done.clone();
            seen.push((p.id.clone(), p.ver.clone()));
            // What is installed already does not have to be fetched.
            seen.extend(have.iter().map(|i| (i.pkg.id.clone(), i.pkg.ver.clone())));
            if let Err((_, t)) = closure(f, &p, j.pre, &mut seen, &mut list) {
                match t {
                    Trouble::Flow(f) => return Err(f),
                    Trouble::Text(m) => cx.err(NOT_FOUND, m, "DependencyNotFound", "ObjectNotFound", me(task.who()))?,
                    Trouble::Missing => cx.err(NOT_FOUND, format!("A dependency of '{}' could not be found in repository '{}'.", p.id, f.repo.name), "DependencyNotFound", "ObjectNotFound", me(task.who()))?,
                }
                continue;
            }
        }
        let verb = ["Save-PSResource", "Install-PSResource", "Update-PSResource"][task as usize];
        let to = if task == Task::Save { "save" } else { "install" };
        if !cx.should_process(&format!("Package to {to}: '{}', version: '{}'", p.id, p.ver), verb)? {
            continue;
        }
        // Dependencies first: the package is usable as soon as it is there.
        let mut ok = vec![];
        for q in list.into_iter().rev() {
            let q = Rc::new(q);
            let Some(i) = fetch(cx, f, &q, d, w, &mut a)? else { break };
            done.push((q.id.clone(), q.ver.clone()));
            ok.push(i);
        }
        if cx.switch("PassThru") {
            ok.reverse();
            cx.write_all(ok.into_iter().map(shown))?;
        }
    }
    Ok(())
}

pub fn save(cx: &mut Cx) -> R<()> {
    let given = cx.str("Path").unwrap_or_else(|| ".".into());
    let p = cx.sh.resolve_fs_path(&given);
    if !Path::new(&p).is_dir() {
        return cx.err("System.Management.Automation.SetValueInvocationException", format!("Cannot bind parameter 'Path' to the target. Exception setting \"Path\": \"Cannot find path '{p}' because it does not exist.\""), "ParameterBindingFailed", "WriteError", Value::string(p.clone()));
    }
    let w = Ways { style: if cx.switch("IncludeXml") { Style::New } else { Style::Bare }, nupkg: cx.switch("AsNupkg"), accept: cx.switch("AcceptLicense"), signed: cx.switch("AuthenticodeCheck"), clobber: false, quiet: cx.switch("Quiet") };
    let j = jobs(cx, Task::Save)?;
    run(cx, Task::Save, j, &Dest::flat(PathBuf::from(p)), &w, None)
}
fn ways(cx: &Cx) -> Ways {
    Ways { style: Style::New, nupkg: false, accept: cx.switch("AcceptLicense"), signed: cx.switch("AuthenticodeCheck"), clobber: cx.switch("NoClobber"), quiet: cx.switch("Quiet") }
}
/// Target of a scope; the user's own folder by default.
pub fn target(cx: &Cx) -> R<Dest> {
    let s = cx.str("Scope").unwrap_or_else(|| "CurrentUser".into());
    match install::places(Some(&s)).into_iter().next() {
        Some(d) => Ok(d),
        None => throw(INVALID_OP, format!("The folder for the scope '{s}' could not be found."), "PathNotFound", "ObjectNotFound", Value::Null),
    }
}
pub fn install(cx: &mut Cx) -> R<()> {
    let (w, d) = (ways(cx), target(cx)?);
    let j = jobs(cx, Task::Install)?;
    run(cx, Task::Install, j, &d, &w, None)
}

pub fn update(cx: &mut Cx) -> R<()> {
    let want = want_of(cx, "UpdatePSResource")?;
    let scope = cx.str("Scope").unwrap_or_else(|| "CurrentUser".into());
    let have = install::installed(cx.sh, &install::places(Some(&scope)));
    let mut asked: Vec<String> = cx.args.strs("Name").iter().map(|s| s.to_string()).filter(|s| !s.is_empty()).collect();
    if asked.is_empty() {
        asked.push("*".into());
    }
    let mut ids: Vec<String> = vec![];
    for n in &asked {
        let w = Wildcard::new(n, true);
        let l: Vec<&Installed> = have.iter().filter(|i| w.is_match(&i.pkg.id)).collect();
        if l.is_empty() {
            cx.err(INVALID_OP, format!("No installed packages were found with name '{n}' in scope '{}'. First install package using 'Install-PSResource'.", if scope.eq_ignore_ascii_case("AllUsers") { "AllUsers" } else { "CurrentUser" }), "NoInstalledPackagesFoundWithNameProvided", "InvalidOperation", me("UpdatePSResource"))?;
        }
        for i in l {
            if !ids.iter().any(|x| x.eq_ignore_ascii_case(&i.pkg.id)) {
                ids.push(i.pkg.id.clone());
            }
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    let repos = repo::pick(cx, "InstallHelper")?;
    let text = cx.str("Version").unwrap_or_default().to_string();
    let pre = cx.switch("Prerelease");
    let j = ids.into_iter().map(|id| Job { id, want: want.clone(), text: text.clone(), pre, repos: repos.clone() }).collect();
    let (w, d) = (ways(cx), target(cx)?);
    run(cx, Task::Update, j, &d, &w, Some(&have))
}

// ---- installed packages --------------------------------------------------------------------------

pub fn list(cx: &mut Cx) -> R<()> {
    let want = want_of(cx, "GetInstalledPSResourceCommand")?;
    let at = match cx.str("Path") {
        Some(p) => {
            let p = cx.sh.resolve_fs_path(&p);
            if !Path::new(&p).is_dir() {
                return throw("System.Management.Automation.PSArgumentException", format!("Error: '{p}' was not found or is not a folder."), "ErrorPathCannotBeResolved", "ObjectNotFound", me("GetInstalledPSResourceCommand"));
            }
            vec![Dest::flat(PathBuf::from(p))]
        }
        None => install::places(cx.str("Scope").as_deref()),
    };
    let ids: Vec<String> = cx.args.strs("Name").iter().map(|s| s.to_string()).filter(|s| !s.is_empty()).collect();
    let pat: Vec<Wildcard> = ids.iter().map(|n| Wildcard::new(n, true)).collect();
    let l: Vec<Installed> = install::installed(cx.sh, &at).into_iter().filter(|i| (pat.is_empty() || pat.iter().any(|w| w.is_match(&i.pkg.id))) && want.holds(&i.pkg.ver)).collect();
    if l.is_empty() {
        let n = if ids.is_empty() { "*".to_string() } else { ids.join(", ") };
        return cx.err(NOT_FOUND, format!("No match was found for package '{n}'."), "InstalledPackageNotFound", "ObjectNotFound", me("GetInstalledPSResourceCommand"));
    }
    cx.write_all(l.into_iter().map(shown))
}

pub fn uninstall(cx: &mut Cx) -> R<()> {
    let at = install::places(cx.str("Scope").as_deref());
    let have = install::installed(cx.sh, &at);
    let mut work: Vec<Installed> = vec![];
    let text = cx.str("Version").unwrap_or_default().to_string();
    if cx.args.has("InputObject") {
        for v in cx.args.val("InputObject").to_vec() {
            let Some(r) = v.as_native::<Res>() else { continue };
            work.extend(have.iter().filter(|i| i.pkg.id == r.pkg.id && i.pkg.ver == r.pkg.ver).cloned());
        }
    } else {
        let want = match want_of(cx, "UninstallPSResource")? {
            // Without a version all of them go.
            Want::Latest => Want::Any(Range::default()),
            w => w,
        };
        for n in cx.args.strs("Name").iter().filter(|n| !n.trim().is_empty()) {
            let w = Wildcard::new(n.trim(), true);
            let l: Vec<Installed> = have.iter().filter(|i| w.is_match(&i.pkg.id) && want.holds(&i.pkg.ver) && (!cx.switch("Prerelease") || !i.pkg.ver.pre.is_empty())).cloned().collect();
            if l.is_empty() {
                let m = if text.is_empty() { format!("Cannot uninstall resource '{n}' because it does not exist") } else { format!("Cannot uninstall version '{text}' of resource '{n}' because it does not exist") };
                cx.err(NOT_FOUND, m, "ResourceNotInstalled", "ObjectNotFound", me("UninstallPSResource"))?;
            }
            work.extend(l);
        }
    }
    let mut left = have;
    for i in work {
        if !cx.switch("SkipDependencyCheck") {
            // Another installed version can stand in for this one.
            let users: Vec<String> = left
                .iter()
                .filter(|o| o.info != i.info && o.pkg.deps.iter().any(|d| d.name.eq_ignore_ascii_case(&i.pkg.id) && d.range.holds(&i.pkg.ver) && !left.iter().any(|x| x.info != i.info && x.pkg.id.eq_ignore_ascii_case(&d.name) && d.range.holds(&x.pkg.ver))))
                .map(|o| o.pkg.id.clone())
                .collect();
            if !users.is_empty() {
                cx.err(INVALID_OP, format!("Cannot uninstall '{}'. The following package(s) take a dependency on this package: {}. If you would still like to uninstall, rerun the command with -SkipDependencyCheck", i.pkg.id, users.join(", ")), "UninstallPSResourcePackageIsADependency", "InvalidOperation", Value::Null)?;
                continue;
            }
        }
        if !cx.should_process(&format!("Uninstall resource '{}', version '{}', from path '{}'", i.pkg.id, i.pkg.ver, i.path.display()), "Uninstall-PSResource")? {
            continue;
        }
        match install::remove(&i, &at) {
            Ok(()) => left.retain(|o| o.info != i.info),
            Err(e) => cx.err(INVALID_OP, format!("The package '{}' could not be removed: {e}", i.pkg.id), "ErrorDeletingDirectory", "PermissionDenied", Value::string(i.path.display().to_string()))?,
        }
    }
    Ok(())
}

// ---- packing and publishing -------------------------------------------------------------------------

/// Reads what a package needs from a manifest.
pub fn from_manifest(sh: &mut Shell, id: &str, h: &PsHash, checked: bool) -> R<Pkg> {
    let get = |n: &str| h.get_str(n).unwrap_or(Value::Null);
    let data = match get("PrivateData") {
        Value::Hash(p) => p.get_str("PSData"),
        _ => None,
    };
    let more = |n: &str| match &data {
        Some(Value::Hash(d)) => d.get_str(n).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let t = |v: Value| v.to_vec().iter().map(|x| x.to_string_lossy()).collect::<Vec<_>>().join("\r\n");
    let pre = t(more("Prerelease"));
    let v = t(get("ModuleVersion"));
    let Some(mut ver) = Ver::parse(&v) else {
        return throw("System.ArgumentException", format!("The manifest of '{id}' has no valid ModuleVersion."), "InvalidModuleManifest", "InvalidData", Value::str(id));
    };
    if !pre.is_empty() {
        let Some(x) = Ver::parse(&format!("{v}-{}", pre.trim_start_matches('-'))) else {
            return throw("System.ArgumentException", format!("The Prerelease string '{pre}' of '{id}' is not valid."), "InvalidModuleManifest", "InvalidData", Value::str(id));
        };
        ver = x;
    }
    let mut deps = vec![];
    for m in get("RequiredModules").to_vec() {
        deps.extend(module_dep(sh, &m)?);
    }
    // Modules the user has to provide are not dependencies of the package.
    let ext: Vec<String> = more("ExternalModuleDependencies").to_vec().iter().map(|v| v.to_string_lossy().to_lowercase()).collect();
    deps.retain(|d| !ext.contains(&d.name.to_lowercase()));
    let mut tags = vec!["PSModule".to_string()];
    tags.extend(more("Tags").to_vec().iter().map(|v| v.to_string_lossy()).filter(|s| !s.is_empty()));
    let p = Pkg {
        id: id.into(),
        ver,
        authors: t(get("Author")),
        company: t(get("CompanyName")),
        copyright: t(get("Copyright")),
        description: t(get("Description")),
        license: t(more("LicenseUri")),
        project: t(more("ProjectUri")),
        icon: t(more("IconUri")),
        notes: t(more("ReleaseNotes")),
        ask_license: more("RequireLicenseAcceptance").truthy(),
        tags,
        deps,
        kind: Kind::Module,
        ..Default::default()
    };
    if checked && (p.authors.trim().is_empty() || p.description.trim().is_empty()) {
        return throw("System.ArgumentException", format!("No author or description was provided in the manifest of '{id}'. The module manifest must specify a version, author and description."), "InvalidModuleManifest", "InvalidData", Value::str(id));
    }
    Ok(p)
}
/// A module name or `@{ModuleName=…}` as a dependency.
pub fn module_dep(sh: &mut Shell, v: &Value) -> R<Option<Dep>> {
    let mut g = |n: &str| -> R<String> {
        Ok(match v {
            Value::Hash(h) => h.get_str(n).map(|x| x.to_string_lossy()).unwrap_or_default(),
            Value::Str(_) => String::new(),
            v => sh.try_member(v, n)?.map(|x| x.to_string_lossy()).unwrap_or_default(),
        })
    };
    let name = match v {
        Value::Str(s) => s.to_string(),
        _ => [g("ModuleName")?, g("Name")?].into_iter().find(|s| !s.is_empty()).unwrap_or_default(),
    };
    let min = [g("ModuleVersion")?, g("Version")?].into_iter().find_map(|t| Ver::parse(&t));
    let range = match Ver::parse(&g("RequiredVersion")?) {
        Some(v) => Range::exact(v),
        None => Range::from(min, Ver::parse(&g("MaximumVersion")?)),
    };
    Ok(super::feed::safe_id(&name).then_some(Dep { name, range }))
}

/// A module folder, a manifest or a script turned into package data and files.
pub fn describe(cx: &mut Cx, path: &str, checked: bool) -> R<Option<(Pkg, Vec<(String, PathBuf)>)>> {
    let p = PathBuf::from(cx.sh.resolve_fs_path(path));
    if !p.exists() {
        cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{}' because it does not exist.", p.display()), "SourcePathDoesNotExist", "ObjectNotFound", Value::str(path))?;
        return Ok(None);
    }
    let ext = p.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    if ext == "ps1" && p.is_file() {
        let s = super::script::load(&p)?;
        return Ok(Some((s.package(cx.sh, &stem)?, vec![(format!("{stem}.ps1"), p)])));
    }
    let dir = if ext == "psd1" && p.is_file() { p.parent().map(Path::to_path_buf).unwrap_or_default() } else { p.clone() };
    let id = if dir == p { p.file_name().unwrap_or_default().to_string_lossy().into_owned() } else { stem };
    // Inside a version folder the name is one level up.
    let id = if dir == p && Ver::parse(&id).is_some() { dir.parent().and_then(|d| d.file_name()).unwrap_or_default().to_string_lossy().into_owned() } else { id };
    let Some(h) = manifest(cx.sh, &dir, &id)? else {
        cx.err("System.ArgumentException", format!("No file with a .psd1 extension was found in '{}'. Please specify a path to a valid module manifest.", dir.display()), "moduleManifestPathDoesNotExist", "ObjectNotFound", Value::str(path))?;
        return Ok(None);
    };
    if !super::feed::safe_id(&id) {
        return throw("System.ArgumentException", format!("'{id}' is not a valid package name."), "InvalidPackageName", "InvalidArgument", Value::string(id));
    }
    let pkg = from_manifest(cx.sh, &id, &h, checked)?;
    let files = rsh_core::error::io(nupkg::tree(&dir), &dir.to_string_lossy())?;
    // Metadata of an installation does not belong into a package.
    Ok(Some((pkg, files.into_iter().filter(|f| !f.0.eq_ignore_ascii_case(install::MODULE_INFO)).collect())))
}
pub fn build(cx: &mut Cx, path: &str, to: &Path, checked: bool) -> R<Option<(Pkg, PathBuf)>> {
    let Some((p, files)) = describe(cx, path, checked)? else { return Ok(None) };
    let out = to.join(format!("{}.{}.nupkg", p.id, p.ver));
    if let Err(e) = nupkg::pack(&out, &p, &files, p.kind == Kind::Script, &mut || true) {
        return throw(INVALID_OP, e.to_string(), "CompressPSResourceError", "WriteError", Value::string(out.display().to_string()));
    }
    Ok(Some((p, out)))
}

pub fn compress(cx: &mut Cx) -> R<()> {
    let path = cx.str("Path").unwrap_or_default();
    let to = PathBuf::from(cx.str("DestinationPath").map(|d| cx.sh.resolve_fs_path(&d)).unwrap_or_default());
    if !to.is_dir() {
        return cx.err("System.ArgumentException", format!("Destination path does not exist: '{}'", to.display()), "InvalidDestinationPath", "InvalidArgument", Value::string(to.display().to_string()));
    }
    let shown = cx.sh.resolve_fs_path(&path);
    if !cx.should_process(&format!("'{shown}'"), "Compress-PSResource")? {
        return Ok(());
    }
    if let Some((_, f)) = build(cx, &path, &to, !cx.switch("SkipModuleManifestValidate"))? {
        if cx.switch("PassThru") {
            cx.write(FsItem::value(&f.to_string_lossy(), Some(false)))?;
        }
    }
    Ok(())
}

/// Sends a package to a repository. `key` may be empty for folders.
pub fn push(cx: &mut Cx, r: &Rc<Repo>, p: &Pkg, f: &Path, key: &str, insecure: bool) -> R<()> {
    use crate::http::{Body, Client, Content, Req};
    let fail = |m: String| throw::<()>("System.ArgumentException", m, "PublishError", "InvalidOperation", Value::str(&p.id));
    let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if r.api == Api::Local {
        let to = Path::new(&super::feed::folder_of(&r.uri)).join(&name);
        return match std::fs::read(f).and_then(|b| repo::replace(&to, &b)) {
            Ok(()) => Ok(()),
            Err(e) => fail(format!("The package '{name}' could not be written to '{}': {e}", to.display())),
        };
    }
    if r.api == Api::ContainerRegistry || r.api == Api::Unknown {
        return fail(format!("Publishing to the repository '{}' of the type {} is not supported.", r.name, r.api.name()));
    }
    let feed = Feed::new(cx.sh, r.clone(), None);
    let url = match feed.push_address() {
        Ok(u) => u,
        Err(Trouble::Flow(f)) => return Err(f),
        Err(Trouble::Text(t)) => return fail(t),
        Err(Trouble::Missing) => return fail(format!("The repository '{}' does not accept packages.", r.name)),
    };
    // The key must not travel in the open.
    if !url.to_ascii_lowercase().starts_with("https:") && !insecure {
        return fail(format!("The repository '{}' uses a connection without encryption. Use -AllowInsecureConnection to publish anyway.", r.name));
    }
    let b = rsh_core::error::io(std::fs::read(f), &f.to_string_lossy())?;
    let mark = "----package-7f3c1b";
    let mut body = format!("--{mark}\r\nContent-Disposition: form-data; name=\"package\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
    body.extend(b);
    body.extend(format!("\r\n--{mark}--\r\n").bytes());
    let mut q = Req::new("PUT", &url).with("User-Agent", &crate::web::user_agent()).with("X-NuGet-ApiKey", key);
    q.content = Some(Content { headers: vec![("Content-Type".into(), format!("multipart/form-data; boundary={mark}"))], body: Body::Bytes(Rc::new(body)) });
    let mut c = Client::new(cx.sh);
    // A redirect would hand the key to another address.
    c.opts.max_redirects = 0;
    match c.send(q) {
        Ok(a) if (200..300).contains(&a.status) => Ok(()),
        Ok(a) if a.status == 409 => fail(format!("Resource with Id '{}' and Version '{}' already exists in repository '{}'.", p.id, p.ver, r.name)),
        Ok(a) => fail(format!("Repository '{}': Response status code does not indicate success: {} ({}).", r.name, a.status, a.reason)),
        Err(e) => match Trouble::from(e) {
            Trouble::Flow(f) => Err(f),
            Trouble::Text(t) => fail(t),
            Trouble::Missing => Ok(()),
        },
    }
}

/// A folder for work files that disappears afterwards.
pub struct Scratch(pub PathBuf);
impl Scratch {
    pub fn new() -> std::io::Result<Scratch> {
        let mut b = [0; 8];
        rsh_core::dotnet::random_bytes(&mut b);
        let p = std::env::temp_dir().join(format!("pkg-{}", crate::auth::hex(&b)));
        std::fs::create_dir(&p)?;
        Ok(Scratch(p))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn publish(cx: &mut Cx) -> R<()> {
    let want = cx.str("Repository");
    let all = repo::read()?;
    let r = match &want {
        Some(n) => all.into_iter().find(|r| r.name.eq_ignore_ascii_case(n)),
        None => all.into_iter().next(),
    };
    let Some(r) = r.map(Rc::new) else {
        return cx.err("System.ArgumentException", format!("The resource repository '{}' is not a registered. Please run 'Register-PSResourceRepository' in order to publish to this repository.", want.unwrap_or_default()), "RepositoryNotFound", "ObjectNotFound", me("PublishPSResource"));
    };
    if cx.args.has("ModulePrefix") {
        return throw("System.ArgumentException", "ModulePrefix is only used by container registries, which cannot be published to yet.", "NotSupported", "NotImplemented", Value::Null);
    }
    let tmp = rsh_core::error::io(Scratch::new(), "")?;
    let (p, f) = if let Some(n) = cx.str("NupkgPath") {
        let n = PathBuf::from(cx.sh.resolve_fs_path(&n));
        let p = crate::zip::open(&n.to_string_lossy()).and_then(|mut z| nupkg::spec(&mut z)).ok().flatten();
        let Some(p) = p else {
            return throw("System.ArgumentException", format!("'{}' is not a package file.", n.display()), "InvalidNupkg", "InvalidData", Value::string(n.display().to_string()));
        };
        (p, n)
    } else {
        let path = cx.str("Path").unwrap_or_default();
        match build(cx, &path, &tmp.0, !cx.switch("SkipModuleManifestValidate"))? {
            Some(x) => x,
            None => return Ok(()),
        }
    };
    if !cx.should_process(&format!("Publish resource '{}' from the machine", f.file_name().unwrap_or_default().to_string_lossy()), "Publish-PSResource")? {
        return Ok(());
    }
    let feed = feeds(cx, vec![r.clone()])?.remove(0);
    match feed.listed(&p.id, &Want::Exact(p.ver.clone()), true) {
        Ok(l) if !l.is_empty() => return cx.err("System.ArgumentException", format!("Resource with Id '{}' and Version '{}' already exists in repository '{}'.", p.id, p.ver, r.name), "ResourceAlreadyExists", "ResourceExists", Value::str(&p.id)),
        Err(Trouble::Flow(f)) => return Err(f),
        _ => {}
    }
    if !cx.switch("SkipDependenciesCheck") {
        for d in &p.deps {
            let found = feed.listed(&d.name, &Want::Any(d.range.clone()), true);
            if let Err(Trouble::Flow(f)) = found {
                return Err(f);
            }
            if !found.is_ok_and(|l| !l.is_empty()) {
                return cx.err(NOT_FOUND, format!("Dependency '{}' was not found in repository '{}'.  Make sure the dependency is published to the repository before publishing this module.", d.name, r.name), "DependencyNotFound", "ObjectNotFound", me("PublishPSResource"));
            }
        }
    }
    if let Some(d) = cx.str("DestinationPath") {
        let to = PathBuf::from(cx.sh.resolve_fs_path(&d)).join(f.file_name().unwrap_or_default());
        rsh_core::error::io(std::fs::copy(&f, &to), &to.to_string_lossy())?;
    }
    let key = cx.str("ApiKey").unwrap_or_default();
    let open = cx.args.has("AllowInsecureConnection") && cx.args.val("AllowInsecureConnection").truthy();
    push(cx, &r, &p, &f, &key, open)
}
