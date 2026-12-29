//! Puts packages into module and script folders and finds them again.

use super::clixml::{self, Body, X};
use super::feed::{safe_id, Dep, Kind, Pkg, Repo};
use super::nupkg;
use super::version::{Range, Ver};
use rsh_core::datetime::DateTime;
use rsh_core::interp::Shell;
use rsh_core::value::*;
use std::io::{Error, ErrorKind, Result as Io};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const MODULE_INFO: &str = "PSGetModuleInfo.xml";
pub const SCRIPT_INFO: &str = "_InstalledScriptInfo.xml";

// ---- places -----------------------------------------------------------------------

/// Where packages go: modules, scripts and the metadata of scripts.
#[derive(Clone, Debug, PartialEq)]
pub struct Dest {
    pub modules: PathBuf,
    pub scripts: PathBuf,
    pub infos: PathBuf,
}
impl Dest {
    /// `Modules` and `Scripts` below one folder.
    pub fn root(p: PathBuf) -> Dest {
        let s = p.join("Scripts");
        Dest { modules: p.join("Modules"), infos: s.join("InstalledScriptInfos"), scripts: s }
    }
    /// Everything directly in one folder, as the save commands do it.
    pub fn flat(p: PathBuf) -> Dest {
        Dest { modules: p.clone(), scripts: p.clone(), infos: p }
    }
}

/// A folder that replaces the user's own package folder, for portable
/// installations and for tests.
fn portable() -> Option<PathBuf> {
    std::env::var_os("RUSTYSHELL_PACKAGES").filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute())
}
pub fn user() -> Option<Dest> {
    portable().or_else(|| rsh_core::provider::special_folder("MyDocuments").map(|d| Path::new(&d).join("PowerShell"))).map(Dest::root)
}
pub fn machine() -> Option<Dest> {
    rsh_core::provider::special_folder("ProgramFiles").map(|d| Dest::root(Path::new(&d).join("PowerShell")))
}
/// Places to look at; a portable folder stands alone unless a scope is named.
pub fn places(scope: Option<&str>) -> Vec<Dest> {
    match scope.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("allusers") => machine().into_iter().collect(),
        Some(_) => user().into_iter().collect(),
        None if portable().is_some() => user().into_iter().collect(),
        None => user().into_iter().chain(machine()).collect(),
    }
}

// ---- metadata -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// No metadata file.
    Bare,
    /// As written by PSResourceGet.
    New,
    /// As written by PowerShellGet 2.
    Old,
}

#[derive(Clone, Default)]
pub struct Installed {
    pub pkg: Rc<Pkg>,
    pub at: Option<DateTime>,
    pub updated: Option<DateTime>,
    /// Location as recorded in the metadata.
    pub location: String,
    /// Folder of a module or file of a script.
    pub path: PathBuf,
    pub info: PathBuf,
    /// Additional metadata as recorded.
    pub more: Vec<(String, String)>,
    /// The metadata object itself.
    pub raw: Option<Value>,
}

/// Fields PowerShellGet 2 keeps as additional metadata.
pub fn old_metadata(p: &Pkg) -> Vec<(String, String)> {
    let mut o: Vec<(String, String)> = vec![];
    let from = [
        ("copyright", "Copyright"),
        ("description", "Description"),
        ("requireLicenseAcceptance", "RequireLicenseAcceptance"),
        ("isLatestVersion", "IsLatestVersion"),
        ("isAbsoluteLatestVersion", "IsAbsoluteLatestVersion"),
        ("versionDownloadCount", "VersionDownloadCount"),
        ("downloadCount", "DownloadCount"),
        ("packageSize", "PackageSize"),
        ("published", "Published"),
        ("created", "Created"),
        ("lastEdited", "LastEdited"),
        ("lastUpdated", "LastUpdated"),
        ("releaseNotes", "ReleaseNotes"),
        ("tags", "Tags"),
    ];
    for (k, n) in from {
        let v = p.prop(n);
        if v.is_empty() {
            continue;
        }
        let v = match v {
            "true" => "True".to_string(),
            "false" => "False".to_string(),
            v if n == "Description" || n == "Copyright" => v.trim().to_string(),
            v => match crate::json::date(v) {
                // Dates are shown as local time with its offset.
                Some(d) => {
                    let mut d = d;
                    d.kind = rsh_core::datetime::Kind::Local;
                    rsh_core::datetime::format(&d, "dd.MM.yyyy HH:mm:ss zzz", &rsh_core::culture::invariant())
                }
                None => v.to_string(),
            },
        };
        o.push((k.into(), v));
    }
    o.push(("developmentDependency".into(), "False".into()));
    if let Some(t) = p.prop("LastUpdated").get(..19) {
        o.push(("updated".into(), format!("{t}Z")));
    }
    for n in ["NormalizedVersion", "Authors", "IsPrerelease", "ItemType", "FileList", "GUID", "PowerShellVersion", "CompanyName"] {
        let v = p.prop(n);
        if !v.is_empty() {
            o.push((n.into(), v.into()));
        }
    }
    o
}

pub fn includes(p: &Pkg) -> [(&'static str, Vec<String>); 6] {
    [("Cmdlet", p.tagged("PSCmdlet_")), ("Command", p.tagged("PSCommand_")), ("DscResource", p.tagged("PSDscResource_")), ("Function", p.tagged("PSFunction_")), ("RoleCapability", p.tagged("PSRoleCapability_")), ("Workflow", p.tagged("PSWorkflow_"))]
}
/// Tags without those that only describe the content.
pub fn plain_tags(p: &Pkg) -> Vec<String> {
    p.tags.iter().filter(|t| !["PSCmdlet_", "PSCommand_", "PSDscResource_", "PSFunction_", "PSRoleCapability_", "PSWorkflow_", "PSIncludes_"].iter().any(|x| t.len() > x.len() && t.is_char_boundary(x.len()) && t[..x.len()].eq_ignore_ascii_case(x))).cloned().collect()
}

const ENUM: &[&str] = &["Microsoft.PowerShell.PSResourceGet.UtilClasses.ResourceType", "System.Enum", "System.ValueType", "System.Object"];
const DEPS: &[&str] = &["Microsoft.PowerShell.PSResourceGet.UtilClasses.Dependency[]", "System.Array", "System.Object"];
const DEP: &[&str] = &["Microsoft.PowerShell.PSResourceGet.UtilClasses.Dependency", "System.Object"];
const RANGE: &[&str] = &["NuGet.Versioning.VersionRange", "NuGet.Versioning.VersionRangeBase", "System.Object"];
const NVER: &[&str] = &["NuGet.Versioning.NuGetVersion", "NuGet.Versioning.SemanticVersion", "System.Object"];
const ITEM: &[&str] = &["Microsoft.PowerShell.Commands.PSRepositoryItemInfo", "System.Management.Automation.PSCustomObject", "System.Object"];

fn notes(l: Vec<(&str, X)>) -> Vec<(String, X)> {
    l.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}
fn ver_xml(v: &Option<Ver>) -> X {
    let Some(v) = v else { return X::Nil };
    let [a, b, c, d] = v.num;
    X::O(
        NVER,
        Some(v.norm()),
        Body::Props(notes(vec![
            ("Version", X::Ver(format!("{a}.{b}.{c}.{d}"))),
            ("IsLegacyVersion", X::B(v.parts == 4)),
            ("Revision", X::I(d.into())),
            ("IsSemVer2", X::B(v.pre.contains('.'))),
            ("OriginalVersion", X::S(v.full())),
            ("Major", X::I(a.into())),
            ("Minor", X::I(b.into())),
            ("Patch", X::I(c.into())),
            ("ReleaseLabels", X::strings(clixml::STRINGS, &v.pre.split('.').filter(|s| !s.is_empty()).map(String::from).collect::<Vec<_>>())),
            ("Release", X::S(v.pre.clone())),
            ("IsPrerelease", X::B(!v.pre.is_empty())),
            ("HasMetadata", X::B(false)),
            ("Metadata", X::S(String::new())),
        ])),
    )
}
fn dep_xml(d: &Dep) -> X {
    let r = &d.range;
    let range = X::O(
        RANGE,
        Some(r.to_string()),
        Body::Props(notes(vec![
            ("IsFloating", X::B(false)),
            ("MinVersion", ver_xml(&r.min)),
            ("MaxVersion", ver_xml(&r.max)),
            ("HasLowerBound", X::B(r.min.is_some())),
            ("IsMinInclusive", X::B(r.min_in)),
            ("HasUpperBound", X::B(r.max.is_some())),
            ("IsMaxInclusive", X::B(r.max_in)),
            ("HasLowerAndUpperBounds", X::B(r.min.is_some() && r.max.is_some())),
            ("Float", X::Nil),
            ("OriginalString", X::S(r.to_string())),
        ])),
    );
    X::O(DEP, Some(DEP[0].into()), Body::Props(notes(vec![("Name", X::S(d.name.clone())), ("VersionRange", range)])))
}

/// Text of the metadata file.
fn info_text(i: &Installed, style: Style) -> String {
    let p = &i.pkg;
    let when = |d: &Option<DateTime>| d.as_ref().map_or(X::Nil, |d| X::Date(clixml::date(d)));
    if style == Style::Old {
        let mut pubd = p.published;
        if let Some(d) = &mut pubd {
            d.kind = rsh_core::datetime::Kind::Local;
            d.ticks -= d.ticks % 10_000_000;
        }
        let owners = super::feed::words(&p.owners);
        let table = X::O(clixml::TABLE, None, Body::Dict(includes(p).into_iter().map(|(k, l)| (k.to_string(), X::strings(clixml::OBJECTS, &l))).collect()));
        let deps = p.deps.iter().map(|d| X::O(clixml::ORDERED, None, Body::Dict(dep_pairs(d, &p.repo.uri).into_iter().map(|(k, v)| (k.to_string(), X::S(v))).collect()))).collect();
        let more = old_metadata(p).into_iter().map(|(k, v)| (k, X::S(v))).collect();
        return clixml::write(&X::O(
            ITEM,
            None,
            Body::Notes(notes(vec![
                ("Name", X::S(p.id.clone())),
                ("Version", X::S(p.ver.full())),
                ("Type", X::S(kind(p).name().into())),
                ("Description", X::opt(p.description.trim())),
                ("Author", X::opt(&p.authors)),
                ("CompanyName", if owners.len() == 1 { X::S(owners[0].clone()) } else { X::strings(clixml::OBJECTS, &owners) }),
                ("Copyright", X::opt(&p.copyright)),
                ("PublishedDate", when(&pubd)),
                ("InstalledDate", when(&i.at)),
                ("UpdatedDate", when(&i.updated)),
                ("LicenseUri", X::uri(&p.license)),
                ("ProjectUri", X::uri(&p.project)),
                ("IconUri", X::uri(&p.icon)),
                ("Tags", X::strings(clixml::OBJECTS, &plain_tags(p))),
                ("Includes", table),
                ("PowerShellGetFormatVersion", X::Nil),
                ("ReleaseNotes", X::opt(&p.notes)),
                ("Dependencies", X::O(clixml::OBJECTS, None, Body::List(deps))),
                ("RepositorySourceLocation", X::S(p.repo.uri.clone())),
                ("Repository", X::S(p.repo.name.clone())),
                ("PackageManagementProvider", X::S("NuGet".into())),
                ("AdditionalMetadata", X::O(clixml::CUSTOM, None, Body::Notes(more))),
                ("InstalledLocation", X::S(i.location.clone())),
            ])),
        ));
    }
    let table = X::O(
        clixml::TABLE,
        None,
        Body::Dict(includes(p).into_iter().map(|(k, l)| (k.to_string(), if l.is_empty() && !["Cmdlet", "Command", "DscResource"].contains(&k) { X::Nil } else { X::strings(clixml::STRINGS, &l) })).collect()),
    );
    let more = vec![("NormalizedVersion".to_string(), X::S(p.ver.norm())), ("IsPrerelease".to_string(), X::S(if p.ver.pre.is_empty() { "False" } else { "True" }.into()))];
    let k = kind(p);
    let mut l = vec![
        ("Name", X::S(p.id.clone())),
        ("Version", X::S(p.ver.full())),
        ("Type", X::O(ENUM, Some(k.name().into()), Body::Int(k as i64))),
        ("Description", X::S(p.description.clone())),
        ("Author", X::S(p.authors.clone())),
        ("CompanyName", X::S(p.company.clone())),
        ("Copyright", X::S(p.copyright.clone())),
        ("PublishedDate", when(&p.published)),
        ("InstalledDate", when(&i.at)),
        ("IsPrerelease", X::B(!p.ver.pre.is_empty())),
        ("UpdatedDate", when(&i.updated)),
        ("LicenseUri", X::uri(&p.license)),
        ("ProjectUri", X::uri(&p.project)),
        ("IconUri", X::uri(&p.icon)),
        ("Tags", X::strings(clixml::STRINGS, &p.tags)),
        ("Includes", table),
        ("PowerShellGetFormatVersion", X::S(String::new())),
        ("ReleaseNotes", X::S(p.notes.clone())),
        ("Dependencies", X::O(DEPS, None, Body::List(p.deps.iter().map(dep_xml).collect()))),
        ("RepositorySourceLocation", X::S(p.repo.uri.clone())),
        ("Repository", X::S(p.repo.name.clone())),
        ("AdditionalMetadata", X::O(clixml::CUSTOM, None, Body::Notes(more))),
        ("InstalledLocation", X::S(i.location.clone())),
    ];
    if !p.ver.pre.is_empty() {
        l.insert(10, ("Prerelease", X::S(p.ver.pre.clone())));
    }
    clixml::write(&X::O(clixml::CUSTOM, None, Body::Notes(notes(l))))
}
fn kind(p: &Pkg) -> Kind {
    if p.kind == Kind::Script { Kind::Script } else { Kind::Module }
}
/// A dependency as PowerShellGet 2 lists it.
pub fn dep_pairs(d: &Dep, uri: &str) -> Vec<(&'static str, String)> {
    let mut o = vec![("Name", d.name.clone())];
    let r = &d.range;
    let v = match (&r.min, &r.max) {
        (Some(a), Some(b)) if a == b => {
            o.push(("RequiredVersion", a.norm()));
            format!("/[{}]", a.norm())
        }
        (a, b) => {
            o.extend(a.iter().map(|v| ("MinimumVersion", v.norm())));
            o.extend(b.iter().map(|v| ("MaximumVersion", v.norm())));
            match (a, b) {
                (None, None) => String::new(),
                (Some(a), None) => format!("/{}", a.norm()),
                _ => format!("/{}", r.to_string().replace(' ', "")),
            }
        }
    };
    o.push(("CanonicalId", format!("powershellget:{}{v}#{uri}", d.name)));
    o
}

/// Reads one metadata file; `None` when it is not one.
fn read_info(sh: &mut Shell, f: &Path, path: PathBuf) -> Option<Installed> {
    if std::fs::metadata(f).ok()?.len() > 32 << 20 {
        return None;
    }
    let v = clixml::read(&clixml::file_text(&std::fs::read(f).ok()?))?;
    let mut g = |n: &str| sh.try_member(&v, n).ok().flatten().unwrap_or(Value::Null);
    let t = |v: &Value| v.to_string_lossy();
    let list = |v: &Value| v.to_vec().iter().filter(|x| !x.is_null()).map(|x| x.to_string_lossy()).collect::<Vec<_>>();
    let day = |v: &Value| if let Value::Date(d) = v { Some(*d) } else { None };
    let ver_text = t(&g("Version"));
    let pre = t(&g("Prerelease"));
    let mut ver = Ver::parse(&ver_text)?;
    if ver.pre.is_empty() {
        ver.pre = pre;
    }
    let company = g("CompanyName");
    let old = matches!(company, Value::Array(_)) || !g("PackageManagementProvider").is_null();
    let id = Some(t(&g("Name"))).filter(|n| safe_id(n))?;
    let kind = Kind::named(&t(&g("Type")));
    let (deps_v, more_v, inc) = (g("Dependencies"), g("AdditionalMetadata"), g("Includes"));
    let mut tags = list(&g("Tags"));
    if let (true, Value::Hash(h)) = (old, &inc) {
        // The old format keeps the names only in the table.
        for (k, l) in h.entries() {
            tags.extend(list(&l).into_iter().map(|n| format!("PS{}_{n}", k.to_str())));
        }
    }
    let mut pkg = Pkg {
        authors: t(&g("Author")),
        company: if old { String::new() } else { t(&company) },
        owners: list(&company).join(","),
        copyright: t(&g("Copyright")),
        description: t(&g("Description")),
        icon: t(&g("IconUri")),
        license: t(&g("LicenseUri")),
        project: t(&g("ProjectUri")),
        notes: t(&g("ReleaseNotes")),
        published: day(&g("PublishedDate")),
        repo: Rc::new(Repo { name: t(&g("Repository")), uri: t(&g("RepositorySourceLocation")), ..Default::default() }),
        id,
        ver,
        tags,
        kind,
        exact: true,
        ..Default::default()
    };
    let (at, updated, location) = (day(&g("InstalledDate")), day(&g("UpdatedDate")), t(&g("InstalledLocation")));
    for d in deps_v.to_vec() {
        let mut g = |n: &str| sh.try_member(&d, n).ok().flatten().map(|v| v.to_string_lossy()).unwrap_or_default();
        let name = g("Name");
        let v = |t: String| Ver::parse(&t);
        let range = match Range::parse(&g("VersionRange")) {
            Some(r) if r != Range::default() => r,
            _ => v(g("RequiredVersion")).map_or_else(|| Range::from(v(g("MinimumVersion")), v(g("MaximumVersion"))), Range::exact),
        };
        if safe_id(&name) {
            pkg.deps.push(Dep { name, range });
        }
    }
    let mut more = vec![];
    if let Value::Obj(o) = &more_v {
        for (k, m) in &o.members.borrow().0 {
            if let Member::Note(v) = m {
                more.push((k.to_string(), v.to_string_lossy()));
            }
        }
    }
    Some(Installed { pkg: Rc::new(pkg), at, updated, location, path, info: f.to_path_buf(), more, raw: Some(v) })
}

/// All packages with metadata in the given places: by name, newest first.
pub fn installed(sh: &mut Shell, at: &[Dest]) -> Vec<Installed> {
    let mut out: Vec<Installed> = vec![];
    let dirs = |p: &Path| std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect::<Vec<_>>();
    for d in at {
        for m in dirs(&d.modules) {
            for v in std::iter::once(m.clone()).chain(dirs(&m)) {
                let f = v.join(MODULE_INFO);
                if f.is_file() {
                    out.extend(read_info(sh, &f, v));
                }
            }
        }
        for f in std::fs::read_dir(&d.infos).into_iter().flatten().flatten().map(|e| e.path()) {
            let n = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if let Some(name) = n.strip_suffix(SCRIPT_INFO).filter(|n| safe_id(n)) {
                out.extend(read_info(sh, &f, d.scripts.join(format!("{name}.ps1"))).filter(|i| i.pkg.id.eq_ignore_ascii_case(name)));
            }
        }
    }
    out.sort_by(|a, b| rsh_core::text::compare(&a.pkg.id, &b.pkg.id, true).then_with(|| b.pkg.ver.cmp(&a.pkg.ver)));
    out
}

/// A folder of this version exists, with or without metadata.
pub fn present(d: &Dest, id: &str, v: &Ver) -> bool {
    std::fs::read_dir(d.modules.join(id)).into_iter().flatten().flatten().any(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        Ver::parse(&n).is_some_and(|x| x.num == v.num) && e.path().join(format!("{id}.psd1")).is_file()
    })
}

// ---- unpacking -----------------------------------------------------------------------

/// Removes a folder when it goes out of scope.
struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn unique() -> String {
    let mut b = [0; 8];
    rsh_core::dotnet::random_bytes(&mut b);
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// What happens between unpacking and moving into place.
pub type Check<'a> = &'a mut dyn FnMut(&Path, &Pkg) -> R<Option<String>>;

pub enum Bad {
    Io(Error),
    Flow(Flow),
}
impl From<Error> for Bad {
    fn from(e: Error) -> Self {
        Bad::Io(e)
    }
}
impl From<Flow> for Bad {
    fn from(f: Flow) -> Self {
        Bad::Flow(f)
    }
}

fn hide(p: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `w` is a terminated string that outlives the call.
        unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(w.as_ptr(), windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN) };
    }
    #[cfg(not(windows))]
    let _ = p;
}

/// Unpacks next to the target, lets `check` look at the content (it may name
/// the folder of the version) and moves everything into place at once.
pub fn place(p: &Rc<Pkg>, b: Vec<u8>, d: &Dest, style: Style, check: Check, tick: &mut dyn FnMut() -> bool) -> Result<Installed, Bad> {
    if !safe_id(&p.id) {
        return Err(Error::new(ErrorKind::InvalidInput, format!("The package name '{}' is not valid.", p.id)).into());
    }
    std::fs::create_dir_all(&d.modules)?;
    let tmp = Staging(d.modules.join(format!(".{}-{}", p.id, unique())));
    nupkg::unpack(b, &tmp.0, tick)?;
    let find = |ext: &str| std::fs::read_dir(&tmp.0).into_iter().flatten().flatten().map(|e| e.path()).find(|f| f.is_file() && f.file_name().unwrap_or_default().to_string_lossy().eq_ignore_ascii_case(&format!("{}.{ext}", p.id)));
    let script = if find("psd1").is_none() && p.kind == Kind::Script { Some(find("ps1").ok_or_else(|| Error::new(ErrorKind::InvalidData, format!("The package '{}' does not contain the script '{0}.ps1'.", p.id)))?) } else { None };
    let named = check(&tmp.0, p)?;
    let now = DateTime::now();
    // PowerShellGet dates only what it installs, not what it saves.
    let at = (style != Style::Old || d.modules != d.scripts).then_some(now);
    if let Some(s) = script {
        std::fs::create_dir_all(&d.scripts)?;
        let to = d.scripts.join(format!("{}.ps1", p.id));
        let i = Installed { pkg: p.clone(), at: Some(now), location: d.scripts.display().to_string(), path: to.clone(), info: d.infos.join(format!("{}{SCRIPT_INFO}", p.id)), ..Default::default() };
        std::fs::rename(&s, &to)?;
        if style != Style::Bare {
            write_info(&i, style)?;
        }
        return Ok(i);
    }
    let v = named.filter(|v| Ver::parse(v).is_some_and(|x| x.pre.is_empty())).unwrap_or_else(|| p.ver.plain());
    let home = d.modules.join(&p.id);
    let to = home.join(&v);
    let mut i = Installed { pkg: p.clone(), at, location: if style == Style::Old { to.display().to_string() } else { d.modules.display().to_string() }, path: tmp.0.clone(), info: tmp.0.join(MODULE_INFO), ..Default::default() };
    if style != Style::Bare {
        write_info(&i, style)?;
    }
    std::fs::create_dir_all(&home)?;
    let busy = |e: Error| Error::new(e.kind(), format!("The folder '{}' could not be replaced. A file in it may be in use. {e}", to.display()));
    if to.exists() {
        // The old version comes back when the new one cannot take its place.
        let old = Staging(d.modules.join(format!(".{}-{}", p.id, unique())));
        std::fs::rename(&to, &old.0).map_err(busy)?;
        if let Err(e) = std::fs::rename(&tmp.0, &to) {
            std::fs::rename(&old.0, &to)?;
            return Err(busy(e).into());
        }
    } else {
        std::fs::rename(&tmp.0, &to)?;
    }
    i.info = to.join(MODULE_INFO);
    i.path = to;
    Ok(i)
}
fn write_info(i: &Installed, style: Style) -> Io<()> {
    if let Some(d) = i.info.parent() {
        std::fs::create_dir_all(d)?;
    }
    // A hidden file cannot be overwritten, only replaced.
    if i.info.exists() {
        std::fs::remove_file(&i.info)?;
    }
    std::fs::write(&i.info, info_text(i, style))?;
    if style == Style::Old {
        hide(&i.info);
    }
    Ok(())
}

/// Deletes an installed package. Only paths below the given places count.
pub fn remove(i: &Installed, at: &[Dest]) -> Io<()> {
    let inside = at.iter().any(|d| if i.pkg.kind == Kind::Script { i.path.parent() == Some(&d.scripts) && i.info.parent() == Some(&d.infos) } else { i.path != d.modules && i.path.starts_with(&d.modules) && i.info.parent() == Some(&i.path) });
    if !inside {
        return Err(Error::new(ErrorKind::PermissionDenied, format!("'{}' is not inside a package folder and was not removed.", i.path.display())));
    }
    if i.path.is_file() {
        std::fs::remove_file(&i.path)?;
        return std::fs::remove_file(&i.info);
    }
    if i.info.starts_with(&i.path) {
        // Moved away first: a file in use then leaves the module complete.
        let home = i.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let top = at.iter().find(|d| i.path.starts_with(&d.modules)).map(|d| d.modules.clone()).unwrap_or_default();
        let old = Staging(top.join(format!(".{}-{}", i.pkg.id, unique())));
        std::fs::rename(&i.path, &old.0)?;
        std::fs::remove_dir_all(&old.0)?;
        if home != top && std::fs::read_dir(&home)?.next().is_none() {
            std::fs::remove_dir(&home)?;
        }
        return Ok(());
    }
    std::fs::remove_file(&i.info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(n: &str) -> (PathBuf, Vec<u8>) {
        let d = std::env::temp_dir().join(format!("rsh-inst-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/sub")).unwrap();
        std::fs::write(d.join("src/M.psd1"), "@{ModuleVersion='1.4'}").unwrap();
        std::fs::write(d.join("src/sub/x.txt"), "x").unwrap();
        nupkg::pack(&d.join("M.nupkg"), &pkg(Kind::Module), &nupkg::tree(&d.join("src")).unwrap(), false, &mut || true).unwrap();
        let b = std::fs::read(d.join("M.nupkg")).unwrap();
        (d, b)
    }
    fn pkg(kind: Kind) -> Pkg {
        Pkg { id: "M".into(), ver: Ver::parse("1.4-b1").unwrap(), kind, description: "D\r\nE".into(), tags: vec!["PSModule".into(), "PSCommand_Get-It".into(), "a".into()], deps: vec![Dep { name: "D".into(), range: Range::parse("1.0").unwrap() }], repo: Rc::new(Repo { name: "R".into(), uri: "C:\\r".into(), ..Default::default() }), ..Default::default() }
    }
    fn go(d: &Dest, b: &[u8], style: Style) -> Result<Installed, Bad> {
        place(&Rc::new(pkg(Kind::Module)), b.to_vec(), d, style, &mut |_, _| Ok(Some("1.4".into())), &mut || true)
    }

    #[test]
    fn modules_are_placed_found_and_removed() {
        let (t, b) = setup("mod");
        let d = Dest::root(t.join("home"));
        for style in [Style::New, Style::Old] {
            let i = go(&d, &b, style).unwrap_or_else(|_| panic!());
            assert_eq!(i.path, d.modules.join("M").join("1.4"));
            // A second time replaces the first and leaves nothing else behind.
            go(&d, &b, style).unwrap_or_else(|_| panic!());
            assert_eq!(std::fs::read_dir(&d.modules).unwrap().count(), 1);
            let mut sh = Shell::new();
            let l = installed(&mut sh, std::slice::from_ref(&d));
            assert_eq!(l.len(), 1);
            let p = &l[0].pkg;
            assert_eq!((p.id.as_str(), p.ver.norm().as_str(), p.description.as_str(), p.repo.name.as_str()), ("M", "1.4.0-b1", "D\r\nE", "R"));
            assert_eq!((p.deps[0].name.as_str(), p.deps[0].range.to_string().as_str()), ("D", "[1.0.0, )"));
            assert_eq!(p.tagged("PSCommand_"), ["Get-It"]);
            assert!(remove(&l[0], &[Dest::root(t.join("other"))]).is_err());
            remove(&l[0], std::slice::from_ref(&d)).unwrap();
            assert_eq!(std::fs::read_dir(&d.modules).unwrap().count(), 0);
        }
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn a_failed_check_changes_nothing() {
        let (t, b) = setup("chk");
        let d = Dest::flat(t.join("home"));
        go(&d, &b, Style::Bare).unwrap_or_else(|_| panic!());
        std::fs::write(d.modules.join("M/1.4/mine.txt"), "1").unwrap();
        assert!(place(&Rc::new(pkg(Kind::Module)), b.clone(), &d, Style::Bare, &mut |_, _| Err(Flow::Interrupt), &mut || true).is_err());
        assert!(place(&Rc::new(pkg(Kind::Script)), vec![1, 2, 3], &d, Style::Bare, &mut |_, _| Ok(None), &mut || true).is_err());
        assert!(d.modules.join("M/1.4/mine.txt").exists());
        assert_eq!(std::fs::read_dir(&d.modules).unwrap().count(), 1);
        std::fs::remove_dir_all(&t).unwrap();
    }
}
