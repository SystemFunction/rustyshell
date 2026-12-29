//! Registered repositories: `*-PSResourceRepository`.

use super::feed::{folder_of, Api, Repo};
use super::nupkg::xml_text;
use crate::xml;
use rsh_core::dotnet::{names, UriObj};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::interp::Shell;
use rsh_core::pipeline::Cx;
use rsh_core::text::Wildcard;
use rsh_core::types::enum_int;
use rsh_core::value::*;
use std::io::{Error, ErrorKind, Result as Io};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const GALLERY: &str = "https://www.powershellgallery.com/api/v2";
const MAR: &str = "https://mcr.microsoft.com/";
const TY: &str = "Microsoft.PowerShell.PSResourceGet.UtilClasses.PSRepositoryInfo";

// ---- the settings file ------------------------------------------------------------

/// Folder for settings of the current user.
pub fn local_data() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| rsh_core::provider::special_folder("LocalApplicationData").map(PathBuf::from)).unwrap_or_default()
}
pub fn store() -> PathBuf {
    local_data().join("PSResourceGet").join("PSResourceRepository.xml")
}
fn gallery() -> Repo {
    Repo { name: "PSGallery".into(), uri: GALLERY.into(), priority: 50, api: Api::V2, provider: "None".into(), ..Default::default() }
}
fn registry() -> Repo {
    Repo { name: "MicrosoftArtifactRegistry".into(), uri: MAR.into(), priority: 40, trusted: true, api: Api::ContainerRegistry, provider: "None".into(), ..Default::default() }
}
pub fn defaults() -> Vec<Repo> {
    vec![registry(), gallery()]
}

/// Sorted by priority and name. A missing file stands for the defaults.
pub fn load(p: &Path) -> Io<Vec<Repo>> {
    let b = match std::fs::read(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(defaults()),
        r => r?,
    };
    let bad = || Error::new(ErrorKind::InvalidData, format!("The repository settings in '{}' could not be read. Repair the file or run Reset-PSResourceRepository.", p.display()));
    let doc = xml::parse(&super::clixml::file_text(&b)).ok_or_else(bad)?;
    let root = doc.elems().next().filter(|r| r.name == "configuration").ok_or_else(bad)?;
    let mut l: Vec<Repo> = vec![];
    for r in root.elems().filter(|e| e.name == "Repository") {
        let a = |n: &str| r.attr(n).unwrap_or("").to_string();
        let uri = [a("Url"), a("Uri")].into_iter().find(|u| !u.is_empty()).ok_or_else(bad)?;
        l.push(Repo {
            name: Some(a("Name")).filter(|n| !n.is_empty()).ok_or_else(bad)?,
            trusted: a("Trusted").eq_ignore_ascii_case("true"),
            priority: a("Priority").parse().unwrap_or(50),
            api: Api::named(&a("APIVersion")).unwrap_or_else(|| Api::guess(&UriObj::new(&uri))),
            provider: Some(a("CredentialProvider")).filter(|p| !p.is_empty()).unwrap_or_else(|| "None".into()),
            credential: r.attr("VaultName").zip(r.attr("SecretName")).map(|(a, b)| (a.into(), b.into())),
            uri,
        });
    }
    sort(&mut l);
    Ok(l)
}
fn sort(l: &mut [Repo]) {
    l.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| rsh_core::text::compare(&a.name, &b.name, true)));
}
pub fn save(p: &Path, l: &[Repo]) -> Io<()> {
    let mut o = String::from("\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<configuration>\r\n");
    for r in l {
        let q = |t: &str| xml_text(t).replace('\r', "").replace('\n', " ");
        o += &format!("  <Repository Name=\"{}\" Url=\"{}\" APIVersion=\"{}\" Priority=\"{}\" Trusted=\"{}\"", q(&r.name), q(&r.uri), r.api.name(), r.priority, r.trusted);
        if let Some((v, s)) = &r.credential {
            o += &format!(" VaultName=\"{}\" SecretName=\"{}\"", q(v), q(s));
        }
        o += &format!(" CredentialProvider=\"{}\" />\r\n", q(&r.provider));
    }
    replace(p, (o + "</configuration>").as_bytes())
}
/// Replaces a file in one step, so that a crash cannot leave half of it.
pub fn replace(p: &Path, b: &[u8]) -> Io<()> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let t = p.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&t, b).and_then(|_| std::fs::rename(&t, p)).inspect_err(|_| {
        let _ = std::fs::remove_file(&t);
    })
}

// ---- objects -------------------------------------------------------------------------

pub struct RepoObj(pub Rc<Repo>);
impl NativeObj for RepoObj {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn type_name(&self) -> Rc<str> {
        TY.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Name", "Uri", "Trusted", "Priority", "CredentialInfo", "CredentialProvider", "ApiVersion", "IsAllowedByPolicy"])
    }
    fn methods(&self) -> &'static [&'static str] {
        &["IsContainerRegistry"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let r = &self.0;
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(&r.name),
            "uri" => Value::native(UriObj::new(&r.uri)),
            "trusted" => Value::Bool(r.trusted),
            "priority" => Value::Int(r.priority as i32),
            "credentialinfo" => r.credential.as_ref().map_or(Value::Null, |(v, s)| obj("Microsoft.PowerShell.PSResourceGet.UtilClasses.PSCredentialInfo", [("VaultName", Value::str(v)), ("SecretName", Value::str(s)), ("Credential", Value::Null)])),
            "credentialprovider" => Value::str(&r.provider),
            "apiversion" => enum_int(&format!("{TY}+APIVersion"), r.api as i64),
            "isallowedbypolicy" => Value::Bool(true),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        (n.eq_ignore_ascii_case("IsContainerRegistry") && a.is_empty()).then(|| Ok(Value::Bool(self.0.api == Api::ContainerRegistry)))
    }
}
fn show(r: &Repo) -> Value {
    Value::native(RepoObj(Rc::new(r.clone())))
}

pub fn read() -> R<Vec<Repo>> {
    let p = store();
    load(&p).or_else(|e| throw("System.Management.Automation.PSInvalidOperationException", e.to_string(), "RepositoryStoreError", "ReadError", Value::string(p.display().to_string())))
}
fn write(l: &mut [Repo]) -> R<()> {
    sort(l);
    let p = store();
    save(&p, l).or_else(|e| throw("System.Management.Automation.PSInvalidOperationException", format!("The repository settings could not be saved: {e}"), "RepositoryStoreError", "WriteError", Value::string(p.display().to_string())))
}

/// Repositories for a search, in order of priority.
pub fn pick(cx: &mut Cx, helper: &str) -> R<Vec<Rc<Repo>>> {
    let all = read()?;
    let want = cx.args.strs("Repository");
    if want.is_empty() {
        return Ok(all.into_iter().map(Rc::new).collect());
    }
    let l: Vec<Rc<Repo>> = all.into_iter().filter(|r| want.iter().any(|w| Wildcard::new(w, true).is_match(&r.name))).map(Rc::new).collect();
    let missing = want.iter().any(|w| !l.iter().any(|r| Wildcard::new(w, true).is_match(&r.name)));
    if missing {
        cx.err("System.Management.Automation.PSArgumentException", "Cannot resolve -Repository name. Run 'Get-PSResourceRepository' to view all registered repositories.", "RepositoryNameIsNotResolved", "InvalidArgument", me(helper))?;
    }
    Ok(l)
}
/// Stand-in for the command object in error records.
pub fn me(n: &str) -> Value {
    obj(&format!("Microsoft.PowerShell.PSResourceGet.Cmdlets.{n}"), [])
}

// ---- commands ---------------------------------------------------------------------------

pub fn get(cx: &mut Cx) -> R<()> {
    let all = read()?;
    let want: Vec<Rc<str>> = cx.args.strs("Name").into_iter().filter(|n| !n.is_empty()).collect();
    if want.is_empty() {
        return cx.write_all(all.iter().map(show));
    }
    let mut given: Vec<&Repo> = vec![];
    for n in &want {
        let w = Wildcard::new(n, true);
        let l: Vec<&Repo> = all.iter().filter(|r| w.is_match(&r.name)).collect();
        if l.is_empty() && !Wildcard::has_wildcards(n) {
            cx.err("System.Management.Automation.PSInvalidOperationException", format!("Unable to find repository with Name '{n}'.  Use Get-PSResourceRepository to see all available repositories."), "ErrorGettingSpecifiedRepo", "InvalidOperation", me("GetPSResourceRepository"))?;
        }
        given.extend(l.into_iter().filter(|r| !given.iter().any(|g| std::ptr::eq(*g, *r))).collect::<Vec<_>>());
    }
    cx.write_all(given.into_iter().map(show).collect::<Vec<_>>())
}

struct Change {
    name: String,
    uri: Option<String>,
    trusted: Option<bool>,
    priority: Option<i64>,
    api: Option<Api>,
    credential: Option<(String, String)>,
    provider: Option<String>,
}
fn arg(ty: &str, msg: impl AsRef<str>, id: &str, target: &str) -> ErrorRecord {
    ErrorRecord::new(ty, msg, id, "InvalidArgument", me(target))
}
const ARG: &str = "System.ArgumentException";
const PSARG: &str = "System.Management.Automation.PSArgumentException";

fn credential(sh: &mut Shell, v: &Value) -> R<Option<(String, String)>> {
    if v.is_null() {
        return Ok(None);
    }
    if let Value::Hash(h) = v {
        let t = |k: &str| h.get_str(k).map(|v| v.to_string_lossy()).unwrap_or_default();
        return Ok(Some((t("VaultName"), t("SecretName"))).filter(|x| !x.0.is_empty() && !x.1.is_empty()));
    }
    let mut t = |k: &str| sh.get_member(v, k).map(|v| v.to_string_lossy());
    Ok(Some((t("VaultName")?, t("SecretName")?)).filter(|x| !x.0.is_empty() && !x.1.is_empty()))
}
fn address(sh: &Shell, t: &str) -> Option<String> {
    let u = UriObj::new(t);
    match u.scheme.as_str() {
        "http" | "https" | "ftp" if !u.host.is_empty() => Some(t.trim().to_string()),
        "file" => Some(folder_of(t)),
        "" if t.starts_with(['.', '\\', '/', '~']) => Some(sh.resolve_fs_path(t)),
        _ => None,
    }
}
fn from_args(cx: &mut Cx, name: &str) -> R<Change> {
    let bound = |cx: &Cx, n: &str| cx.args.has(n).then(|| cx.args.val(n).clone());
    let cred = bound(cx, "CredentialInfo");
    Ok(Change {
        name: name.into(),
        uri: cx.str("Uri").map(|u| u.to_string()),
        trusted: cx.args.has("Trusted").then(|| cx.switch("Trusted")),
        priority: cx.int("Priority"),
        api: cx.str("ApiVersion").and_then(|a| Api::named(&a)),
        credential: match cred {
            Some(c) => credential(cx.sh, &c)?,
            None => None,
        },
        provider: cx.str("CredentialProvider").map(|p| p.to_string()),
    })
}
fn from_table(sh: &mut Shell, h: &PsHash) -> R<Change> {
    let t = |k: &str| h.get_str(k).filter(|v| !v.is_null());
    let cred = t("CredentialInfo").unwrap_or(Value::Null);
    Ok(Change {
        name: t("Name").map(|v| v.to_string_lossy()).unwrap_or_default(),
        uri: t("Uri").map(|v| v.to_string_lossy()),
        trusted: t("Trusted").map(|v| v.truthy()),
        priority: t("Priority").and_then(|v| v.as_i64().or_else(|| v.to_str().parse().ok())),
        api: t("ApiVersion").and_then(|v| Api::named(&v.to_str())),
        credential: credential(sh, &cred)?,
        provider: t("CredentialProvider").map(|v| v.to_string_lossy()),
    })
}
fn tables(cx: &Cx) -> Vec<Rc<PsHash>> {
    cx.args.val("Repository").to_vec().into_iter().filter_map(|v| if let Value::Hash(h) = v { Some(h) } else { None }).collect()
}

pub fn register(cx: &mut Cx) -> R<()> {
    const ME: &str = "RegisterPSResourceRepository";
    let mut list: Vec<(Change, bool)> = vec![];
    if cx.switch("PSGallery") {
        list.push((Change { uri: Some(GALLERY.into()), api: Some(Api::V2), ..from_args(cx, "PSGallery")? }, true));
    } else if cx.switch("MicrosoftArtifactRegistry") {
        let c = from_args(cx, "MicrosoftArtifactRegistry")?;
        list.push((Change { uri: Some(MAR.into()), api: Some(Api::ContainerRegistry), priority: c.priority.or(Some(40)), trusted: c.trusted.or(Some(true)), ..c }, true));
    } else if cx.args.has("Repository") {
        for h in tables(cx) {
            if h.get_str("PSGallery").is_some_and(|v| v.truthy()) {
                let c = from_table(cx.sh, &h)?;
                list.push((Change { name: "PSGallery".into(), uri: Some(GALLERY.into()), api: Some(Api::V2), ..c }, true));
            } else {
                list.push((from_table(cx.sh, &h)?, false));
            }
        }
    } else {
        let n = cx.str("Name").unwrap_or_default().trim().to_string();
        list.push((from_args(cx, &n)?, false));
    }
    for (c, known) in list {
        if c.name.is_empty() || Wildcard::has_wildcards(&c.name) {
            cx.error(arg(PSARG, "The name of a repository cannot be empty and cannot contain wildcards.", "ErrorInNameParameterSet", ME))?;
            continue;
        }
        if !known && c.name.eq_ignore_ascii_case("PSGallery") {
            cx.error(arg("System.Management.Automation.PSInvalidOperationException", "Cannot register PSGallery with -Name parameter. Try: Register-PSResourceRepository -PSGallery", "ErrorInNameParameterSet", ME))?;
            continue;
        }
        let given = c.uri.clone().unwrap_or_default();
        let Some(uri) = address(cx.sh, &given) else {
            return Err(Flow::Throw(Rc::new(arg(PSARG, format!("The provided Uri is not valid: {given}. It must be of Uri Scheme: HTTP, HTTPS, FTP or a file path"), "InvalidUri", ME))));
        };
        let Some(priority) = Some(c.priority.unwrap_or(50)).filter(|p| (0..=100).contains(p)) else {
            cx.error(arg(PSARG, format!("The priority of the repository '{}' must be between 0 and 100.", c.name), "ErrorInNameParameterSet", ME))?;
            continue;
        };
        if !cx.should_process(&c.name, "Register repository to repository store")? {
            continue;
        }
        let mut all = read()?;
        if let Some(i) = all.iter().position(|r| r.name.eq_ignore_ascii_case(&c.name)) {
            if !cx.switch("Force") {
                cx.error(arg("System.Management.Automation.PSInvalidOperationException", format!("The PSResource Repository '{}' already exists.", c.name), "ErrorInNameParameterSet", ME))?;
                continue;
            }
            all.remove(i);
        }
        let api = c.api.unwrap_or_else(|| Api::guess(&UriObj::new(&uri)));
        let r = Repo { name: c.name, uri, trusted: c.trusted.unwrap_or(false), priority, api, provider: c.provider.unwrap_or_else(|| "None".into()), credential: c.credential };
        all.push(r.clone());
        write(&mut all)?;
        if r.api == Api::Unknown {
            cx.sh.warn(&format!("The type of the repository '{}' could not be derived from its address. Set it with 'Set-PSResourceRepository -ApiVersion'.", r.name))?;
        }
        if cx.switch("PassThru") {
            cx.write(show(&r))?;
        }
    }
    Ok(())
}

pub fn set(cx: &mut Cx) -> R<()> {
    const ME: &str = "SetPSResourceRepository";
    let list = if cx.args.has("Repository") {
        let mut l = vec![];
        for h in tables(cx) {
            l.push(from_table(cx.sh, &h)?);
        }
        l
    } else {
        let n = cx.str("Name").unwrap_or_default().to_string();
        vec![from_args(cx, &n)?]
    };
    for c in list {
        if c.uri.is_none() && c.trusted.is_none() && c.priority.is_none() && c.api.is_none() && c.credential.is_none() && c.provider.is_none() {
            return Err(Flow::Throw(Rc::new(arg(ARG, "Must set Uri, Priority, Trusted, ApiVersion, CredentialInfo, or CredentialProvider parameter", "SetRepositoryParameterBindingFailure", ME))));
        }
        let uri = match &c.uri {
            None => None,
            Some(u) => match address(cx.sh, u) {
                Some(a) => Some(a),
                None => return Err(Flow::Throw(Rc::new(arg(PSARG, format!("The provided Uri is not valid: {u}. It must be of Uri Scheme: HTTP, HTTPS, FTP or a file path"), "InvalidUri", ME)))),
            },
        };
        if c.priority.is_some_and(|p| !(0..=100).contains(&p)) {
            cx.error(arg(PSARG, format!("The priority of the repository '{}' must be between 0 and 100.", c.name), "ErrorInNameParameterSet", ME))?;
            continue;
        }
        if !cx.should_process(&c.name, "Set repository's value(s) in repository store")? {
            continue;
        }
        let mut all = read()?;
        let Some(r) = all.iter_mut().find(|r| r.name.eq_ignore_ascii_case(&c.name)) else {
            cx.error(arg(ARG, format!("Cannot find the repository '{}' because it does not exist. Try registering the repository using 'Register-PSResourceRepository'", c.name), "ErrorInNameParameterSet", ME))?;
            continue;
        };
        if r.name.eq_ignore_ascii_case("PSGallery") && uri.is_some() {
            cx.error(arg(ARG, "The PSGallery repository has a predefined Uri. Setting the -Uri parameter for this repository is not allowed. Please run 'Register-PSResourceRepository -PSGallery' to register the PowerShell Gallery.", "ErrorInNameParameterSet", ME))?;
            continue;
        }
        if let Some(u) = uri {
            r.api = c.api.unwrap_or_else(|| Api::guess(&UriObj::new(&u)));
            r.uri = u;
        }
        r.api = c.api.unwrap_or(r.api);
        r.trusted = c.trusted.unwrap_or(r.trusted);
        r.priority = c.priority.unwrap_or(r.priority);
        r.credential = c.credential.or(r.credential.take());
        r.provider = c.provider.unwrap_or(std::mem::take(&mut r.provider));
        let r = r.clone();
        write(&mut all)?;
        if cx.switch("PassThru") {
            cx.write(show(&r))?;
        }
    }
    Ok(())
}

pub fn unregister(cx: &mut Cx) -> R<()> {
    let names = cx.args.strs("Name");
    let shown = names.join(", ");
    if !cx.should_process(&shown, "Unregister repositories from repository store")? {
        return Ok(());
    }
    let mut all = read()?;
    for n in names {
        let Some(i) = all.iter().position(|r| r.name.eq_ignore_ascii_case(&n)) else {
            cx.err("System.Management.Automation.PSInvalidOperationException", format!("Unable to find repository '{n}'. Use Get-PSResourceRepository to see all available repositories."), "ErrorUnregisteringSpecifiedRepo", "InvalidOperation", me("UnregisterPSResourceRepository"))?;
            continue;
        };
        let r = all.remove(i);
        write(&mut all)?;
        if cx.switch("PassThru") {
            cx.write(show(&r))?;
        }
    }
    Ok(())
}

pub fn reset(cx: &mut Cx) -> R<()> {
    if cx.should_process(&store().display().to_string(), "Reset repository store and create new PSRepositories.xml file with PSGallery and MAR registered")? {
        let mut l = defaults();
        write(&mut l)?;
        if cx.switch("PassThru") {
            cx.write_all(l.iter().map(show))?;
        }
    }
    Ok(())
}

/// Takes over repositories registered for PowerShellGet 2.
pub fn import(cx: &mut Cx) -> R<()> {
    let old = super::legacy::load(&super::legacy::store()).or_else(|e| throw("System.InvalidOperationException", e.to_string(), "ImportRepositoryError", "ReadError", Value::Null))?;
    let mut all = read()?;
    for o in old.into_iter().filter(|o| !o.name.eq_ignore_ascii_case("PSGallery")) {
        let at = all.iter().position(|r| r.name.eq_ignore_ascii_case(&o.name));
        if at.is_some() && !cx.switch("Force") {
            cx.sh.warn(&format!("The repository '{}' is already registered. Use -Force to replace it.", o.name))?;
            continue;
        }
        if cx.should_process(&o.name, "Import repository")? {
            if let Some(i) = at {
                all.remove(i);
            }
            let uri = address(cx.sh, &o.source).unwrap_or(o.source);
            all.push(Repo { api: Api::guess(&UriObj::new(&uri)), name: o.name, trusted: o.trusted, priority: 50, provider: "None".into(), uri, credential: None });
            write(&mut all)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let d = std::env::temp_dir().join(format!("rsh-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("a").join("r.xml");
        assert_eq!(load(&p).unwrap().iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["MicrosoftArtifactRegistry", "PSGallery"]);
        let mut l = defaults();
        l.push(Repo { name: "A & \"B\"".into(), uri: "C:\\x".into(), priority: 10, api: Api::Local, provider: "None".into(), credential: Some(("v".into(), "s".into())), trusted: true });
        save(&p, &l).unwrap();
        let r = load(&p).unwrap();
        assert_eq!((r[0].name.as_str(), r[0].api, r[0].credential.clone(), r[0].trusted), ("A & \"B\"", Api::Local, Some(("v".into(), "s".into())), true));
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        std::fs::write(&p, "<configuration><Repository").unwrap();
        assert!(load(&p).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
