//! Package feeds: OData (NuGet v2), JSON (NuGet v3), container registries
//! and plain folders.

use super::version::{Range, Ver, Want};
use super::repo::GALLERY;
use crate::auth;
use crate::http::{Client, Fail, Kind as FailKind, Req};
use crate::json::{self, J};
use crate::xml::{self, Node};
use crate::zip;
use rsh_core::datetime::DateTime;
use rsh_core::dotnet::{escape_uri, statics::base64, UriObj};
use rsh_core::interp::Shell;
use rsh_core::text::Wildcard;
use rsh_core::value::Flow;
use std::collections::HashSet;
use std::rc::Rc;

// ---- repositories and packages --------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Api {
    #[default]
    Unknown,
    V2,
    V3,
    Local,
    NugetServer,
    ContainerRegistry,
}
impl Api {
    pub const ALL: [(&'static str, Api); 6] =
        [("Unknown", Api::Unknown), ("V2", Api::V2), ("V3", Api::V3), ("Local", Api::Local), ("NugetServer", Api::NugetServer), ("ContainerRegistry", Api::ContainerRegistry)];
    pub fn named(t: &str) -> Option<Api> {
        Api::ALL.iter().find(|a| a.0.eq_ignore_ascii_case(t)).map(|a| a.1)
    }
    pub fn name(self) -> &'static str {
        Api::ALL[self as usize].0
    }
    /// Derived from the address when nothing was given.
    pub fn guess(u: &UriObj) -> Api {
        let p = u.path.trim_end_matches('/').to_ascii_lowercase();
        let h = u.host.to_ascii_lowercase();
        match u.scheme.as_str() {
            "file" => Api::Local,
            _ if h.ends_with(".azurecr.io") || h == "mcr.microsoft.com" => Api::ContainerRegistry,
            _ if p.ends_with("/v2") => Api::V2,
            _ if p.ends_with("/index.json") => Api::V3,
            _ if p.ends_with("/nuget") => Api::NugetServer,
            _ => Api::Unknown,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Repo {
    pub name: String,
    pub uri: String,
    pub trusted: bool,
    pub priority: i64,
    pub api: Api,
    pub provider: String,
    /// Vault and secret name; the secret itself is never stored here.
    pub credential: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    None,
    Module,
    Script,
    Nupkg,
}
impl Kind {
    pub fn name(self) -> &'static str {
        ["None", "Module", "Script", "Nupkg"][self as usize]
    }
    pub fn named(t: &str) -> Kind {
        [Kind::Module, Kind::Script, Kind::Nupkg].into_iter().find(|k| k.name().eq_ignore_ascii_case(t)).unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct Dep {
    pub name: String,
    pub range: Range,
}

#[derive(Clone, Debug, Default)]
pub enum Place {
    #[default]
    Nowhere,
    Url(String),
    File(String),
    /// Layer of a container image: address and `sha256:` digest.
    Blob(String, String),
}

#[derive(Clone, Debug, Default)]
pub struct Pkg {
    pub id: String,
    pub ver: Ver,
    pub authors: String,
    pub company: String,
    pub owners: String,
    pub copyright: String,
    pub description: String,
    pub icon: String,
    pub license: String,
    pub project: String,
    pub notes: String,
    pub published: Option<DateTime>,
    pub tags: Vec<String>,
    pub deps: Vec<Dep>,
    pub kind: Kind,
    /// Must be accepted before the package is unpacked.
    pub ask_license: bool,
    /// Hidden packages are found only by their exact version.
    pub unlisted: bool,
    /// Algorithm and base64 text announced by the feed.
    pub hash: Option<(String, String)>,
    pub place: Place,
    /// Remaining fields as the feed names them.
    pub props: Vec<(String, String)>,
    pub repo: Rc<Repo>,
    /// Found by an exact version.
    pub exact: bool,
}

impl Pkg {
    pub fn prop(&self, n: &str) -> &str {
        self.props.iter().find(|p| p.0.eq_ignore_ascii_case(n)).map_or("", |p| &p.1)
    }
    /// Names behind tags such as `PSCommand_Get-It`.
    pub fn tagged(&self, prefix: &str) -> Vec<String> {
        self.tags.iter().filter(|t| t.len() > prefix.len() && t.is_char_boundary(prefix.len()) && t[..prefix.len()].eq_ignore_ascii_case(prefix)).map(|t| t[prefix.len()..].to_string()).collect()
    }
    pub fn has_tag(&self, t: &str) -> bool {
        self.tags.iter().any(|x| x.eq_ignore_ascii_case(t))
    }
    fn kind_from_tags(&mut self) {
        self.kind = if self.has_tag("PSScript") {
            Kind::Script
        } else if self.has_tag("PSModule") {
            Kind::Module
        } else {
            Kind::Nupkg
        };
    }
}

// ---- failures ----------------------------------------------------------------------

pub enum Trouble {
    /// Interrupts and errors of the caller.
    Flow(Flow),
    /// The server does not know the address.
    Missing,
    Text(String),
}
impl From<Flow> for Trouble {
    fn from(f: Flow) -> Self {
        Trouble::Flow(f)
    }
}
impl From<Fail> for Trouble {
    fn from(f: Fail) -> Self {
        match f.kind {
            FailKind::Interrupt => Trouble::Flow(Flow::Interrupt),
            _ if f.inner.is_empty() || f.msg.contains(&f.inner) => Trouble::Text(f.msg),
            _ => Trouble::Text(format!("{} {}", f.msg, f.inner)),
        }
    }
}
impl From<std::io::Error> for Trouble {
    fn from(e: std::io::Error) -> Self {
        Trouble::Text(e.to_string())
    }
}
pub type Out<T> = Result<T, Trouble>;

fn bad<T>(m: impl Into<String>) -> Out<T> {
    Err(Trouble::Text(m.into()))
}

/// Largest answer that is not a package.
const MAX_TEXT: usize = 64 << 20;
/// Largest package.
const MAX_PACKAGE: u64 = 1 << 31;
const PAGE: usize = 100;

// ---- requests ------------------------------------------------------------------------

/// What a search looks for besides the name.
#[derive(Default, Clone)]
pub struct Query {
    /// Wildcard pattern; empty for all.
    pub name: String,
    /// Search text in the notation of the server.
    pub text: String,
    pub kind: Kind,
    pub pre: bool,
}

pub struct Feed {
    pub repo: Rc<Repo>,
    client: Client,
    login: Option<auth::Login>,
    agent: String,
}

fn quote(t: &str) -> String {
    escape_uri(&format!("'{}'", t.replace('\'', "''")), false)
}

impl Feed {
    pub fn new(sh: &mut Shell, repo: Rc<Repo>, login: Option<auth::Login>) -> Feed {
        Feed { repo, client: Client::new(sh), login, agent: crate::web::user_agent() }
    }
    pub fn with_proxy(mut self, proxy: Option<&str>, login: Option<auth::Login>) -> Feed {
        if let Some(p) = proxy {
            self.client.opts.proxy = crate::http::Proxy::Fixed(Rc::new(UriObj::new(p)));
        }
        self.client.opts.proxy_login = login;
        self
    }
    fn base(&self) -> &str {
        self.repo.uri.trim_end_matches('/')
    }
    fn local_dir(&self) -> String {
        folder_of(&self.repo.uri)
    }
    /// Same scheme, host and port as the repository.
    fn ours(&self, url: &str) -> bool {
        let (a, b) = (UriObj::new(url), UriObj::new(&self.repo.uri));
        a.scheme == b.scheme && a.host.eq_ignore_ascii_case(&b.host) && a.port == b.port
    }
    fn request(&self, method: &str, url: &str, accept: &str) -> Req {
        let mut q = Req::new(method, url).with("User-Agent", &self.agent);
        if !accept.is_empty() {
            q = q.with("Accept", accept);
        }
        // The login belongs to the repository only; redirects drop it.
        if let Some(l) = self.login.as_ref().filter(|_| self.ours(url)) {
            q = q.with("Authorization", &format!("Basic {}", base64(format!("{}:{}", l.user, l.pass).as_bytes())));
        }
        q
    }
    fn fetch(&self, url: &str, accept: &str, max: u64) -> Out<Vec<u8>> {
        use std::io::Read;
        let r = self.client.send(self.request("GET", url, accept))?;
        match r.status {
            200..=299 => {}
            404 => return Err(Trouble::Missing),
            401 | 403 => return bad(format!("The repository '{}' refused the request: {} ({}). Check the credentials.", self.repo.name, r.status, r.reason)),
            s => return bad(format!("Response returned status code: {s} ({}).", r.reason)),
        }
        let mut v = vec![];
        r.body.take(max + 1).read_to_end(&mut v).map_err(|e| Trouble::Text(e.to_string()))?;
        if v.len() as u64 > max {
            return bad("The answer of the repository is too large.");
        }
        Ok(v)
    }
    fn text(&self, url: &str, accept: &str) -> Out<String> {
        Ok(String::from_utf8_lossy(&self.fetch(url, accept, MAX_TEXT as u64)?).into_owned())
    }
    fn json(&self, url: &str, accept: &str) -> Out<J> {
        json::parse(&self.text(url, accept)?).ok_or_else(|| Trouble::Text(format!("The repository '{}' sent an answer that is not valid JSON.", self.repo.name)))
    }

    // ---- public questions ----

    /// The newest version, or `None`.
    pub fn latest(&self, id: &str, pre: bool) -> Out<Option<Pkg>> {
        if matches!(self.repo.api, Api::V2 | Api::NugetServer) {
            let f = if pre { "IsAbsoluteLatestVersion" } else { "IsLatestVersion" };
            let l = self.odata_page(&format!("{}/FindPackagesById()?id={}&$filter={f}", self.base(), quote(id)))?.0;
            if let Some(p) = l.into_iter().filter(|p| p.id.eq_ignore_ascii_case(id)).max_by(|a, b| a.ver.cmp(&b.ver)) {
                return Ok(Some(p));
            }
        }
        if self.repo.api == Api::ContainerRegistry {
            let Some(v) = self.image_tags(id)?.into_iter().filter(|v| pre || v.pre.is_empty()).max() else { return Ok(None) };
            return self.image(id, &v).map(Some);
        }
        Ok(self.listed(id, &Want::Latest, pre)?.into_iter().next())
    }
    /// Versions that satisfy the request, newest first.
    pub fn listed(&self, id: &str, want: &Want, pre: bool) -> Out<Vec<Pkg>> {
        let mut l = match (self.repo.api, want) {
            (Api::V2 | Api::NugetServer, Want::Exact(v)) => self.odata_page(&format!("{}/FindPackagesById()?id={}&$filter={}", self.base(), quote(id), escape_uri(&format!("NormalizedVersion eq '{}'", v.norm()), false)))?.0,
            (Api::V2 | Api::NugetServer, _) => {
                let mut l = vec![];
                self.odata(&format!("{}/FindPackagesById()?id={}&$inlinecount=allpages", self.base(), quote(id)), None, &mut |p| {
                    l.push(p);
                    Ok(())
                })?;
                l
            }
            (Api::V3, _) => self.registrations(id, want)?,
            (Api::Local, _) => self.folder(Some(id))?,
            (Api::ContainerRegistry, _) => {
                let mut vs: Vec<Ver> = self.image_tags(id)?.into_iter().filter(|v| want.holds(v) && (pre || want.pre() || v.pre.is_empty())).collect();
                vs.sort();
                vs.reverse();
                vs.iter().map(|v| self.image(id, v)).collect::<Out<Vec<_>>>()?
            }
            (Api::Unknown, _) => return bad(format!("The type of the repository '{}' is not known. Set it with 'Set-PSResourceRepository -ApiVersion'.", self.repo.name)),
        };
        let exact = matches!(want, Want::Exact(_));
        l.retain(|p| p.id.eq_ignore_ascii_case(id) && want.holds(&p.ver) && (exact || (!p.unlisted && (pre || want.pre() || p.ver.pre.is_empty()))));
        l.sort_by(|a, b| b.ver.cmp(&a.ver));
        l.dedup_by(|a, b| a.ver == b.ver);
        l.iter_mut().for_each(|p| p.exact = exact);
        Ok(l)
    }
    /// Newest versions of all packages that match.
    pub fn search(&self, q: &Query, give: &mut dyn FnMut(Pkg) -> Out<()>) -> Out<()> {
        let pat = Wildcard::new(if q.name.is_empty() { "*" } else { &q.name }, true);
        let mut keep = |p: Pkg| -> Out<()> {
            if pat.is_match(&p.id) && (q.kind == Kind::None || p.kind == q.kind) && !p.unlisted {
                give(p)?;
            }
            Ok(())
        };
        match self.repo.api {
            Api::V2 | Api::NugetServer => {
                let mut f = String::from(if q.pre { "IsAbsoluteLatestVersion" } else { "IsLatestVersion" });
                for (i, part) in q.name.split(['*', '?']).enumerate() {
                    // Sets such as [ab] are only checked here.
                    if part.is_empty() || part.contains(['[', ']', '`']) {
                        continue;
                    }
                    let t = part.replace('\'', "''");
                    f += &if i == 0 { format!(" and startswith(Id, '{t}')") } else { format!(" and substringof('{t}', Id)") };
                }
                // The gallery sends large pages only for the plain list of all
                // packages, so the kind is picked out here.
                let all = q.name.trim_matches('*').is_empty() && q.text.is_empty();
                match q.kind {
                    _ if all => {}
                    Kind::Module => f += " and substringof('PSModule', Tags) eq true",
                    Kind::Script => f += " and substringof('PSScript', Tags) eq true",
                    _ => {}
                }
                let text = if q.text.is_empty() { String::new() } else { format!("&searchTerm={}", quote(&q.text)) };
                let order = if all || !q.text.is_empty() { "&$orderby=Id" } else { "&$orderby=Id%20desc" };
                let mut from = vec![self.base().to_string()];
                if all && from[0].eq_ignore_ascii_case(GALLERY) {
                    // The gallery lists scripts under an address of their own.
                    let scripts = format!("{GALLERY}/items/psscript");
                    match q.kind {
                        Kind::Module => {}
                        Kind::Script => from = vec![scripts],
                        _ => from.insert(0, scripts),
                    }
                }
                for b in from {
                    let u = format!("{b}/Search()?$filter={}{text}{order}&$inlinecount=allpages&includePrerelease={}", escape_uri(&f, false), q.pre);
                    self.odata(&u, Some(if all { 2000 } else { PAGE }), &mut keep)?;
                }
                Ok(())
            }
            Api::V3 => self.search_v3(q, &mut keep),
            Api::Local => {
                let mut l = self.folder(None)?;
                l.retain(|p| q.pre || p.ver.pre.is_empty());
                l.sort_by(|a, b| a.id.to_lowercase().cmp(&b.id.to_lowercase()).then_with(|| b.ver.cmp(&a.ver)));
                l.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
                let tags: Vec<&str> = q.text.split("tag:").map(|t| t.trim().trim_matches('"')).filter(|t| !t.is_empty()).collect();
                l.into_iter().filter(|p| tags.iter().all(|t| p.has_tag(t))).try_for_each(keep)
            }
            Api::ContainerRegistry => {
                if !q.text.is_empty() {
                    return bad(format!("Find by tag, command or DSC resource is not supported for the repository '{}'.", self.repo.name));
                }
                let c = self.json(&format!("{}/v2/_catalog", self.base()), "")?;
                let names = strings(c.get("repositories"));
                for n in names.iter().filter_map(|n| self.image_name(n)).filter(|n| pat.is_match(n)) {
                    if let Some(p) = self.latest(&n, q.pre)? {
                        keep(p)?;
                    }
                }
                Ok(())
            }
            Api::Unknown => bad(format!("The type of the repository '{}' is not known. Set it with 'Set-PSResourceRepository -ApiVersion'.", self.repo.name)),
        }
    }
    /// The package itself, checked against the announced hash.
    pub fn download(&self, p: &Pkg) -> Out<Vec<u8>> {
        let (b, want) = match &p.place {
            Place::Nowhere => return bad(format!("The repository '{}' gives no download address for '{}'.", self.repo.name, p.id)),
            Place::File(f) => (std::fs::read(f)?, p.hash.clone()),
            Place::Url(u) => (self.fetch(u, "", MAX_PACKAGE)?, p.hash.clone()),
            Place::Blob(u, d) => {
                let b = self.fetch(u, "", MAX_PACKAGE)?;
                let Some(h) = d.strip_prefix("sha256:") else { return bad(format!("The digest '{d}' uses an unknown algorithm.")) };
                if !auth::hex(&auth::hash("SHA256", &b)).eq_ignore_ascii_case(h) {
                    return mismatch(p);
                }
                (b, None)
            }
        };
        if let Some((alg, h)) = want {
            if matches!(alg.to_ascii_uppercase().as_str(), "SHA512" | "SHA256") && base64(&auth::hash(&alg.to_ascii_uppercase(), &b)) != h {
                return mismatch(p);
            }
        }
        Ok(b)
    }

    /// Where new packages are sent.
    pub fn push_address(&self) -> Out<String> {
        match self.repo.api {
            Api::V3 => self.service("PackagePublish"),
            _ => Ok(format!("{}/package/", self.base())),
        }
    }

    // ---- NuGet v2 ----

    /// All entries behind an address. `page` adds `$skip`/`$top`.
    fn odata(&self, url: &str, page: Option<usize>, give: &mut dyn FnMut(Pkg) -> Out<()>) -> Out<()> {
        let (mut skip, mut seen) = (0, HashSet::new());
        let mut at = page.map_or(url.to_string(), |n| format!("{url}&$skip=0&$top={n}"));
        loop {
            let (l, next, count) = self.odata_page(&at)?;
            let n = l.len();
            l.into_iter().try_for_each(&mut *give)?;
            skip += n;
            seen.insert(at);
            at = match (page, next) {
                (Some(k), _) if n > 0 && skip < count => format!("{url}&$skip={skip}&$top={k}"),
                // A continuation has to stay on the same server.
                (None, Some(x)) if self.ours(&x) && !seen.contains(&x) => x,
                _ => return Ok(()),
            };
        }
    }
    fn odata_page(&self, url: &str) -> Out<(Vec<Pkg>, Option<String>, usize)> {
        let t = self.text(url, "application/atom+xml,application/xml")?;
        let doc = xml::parse(&t).ok_or_else(|| Trouble::Text(format!("The repository '{}' sent an answer that is not a package feed.", self.repo.name)))?;
        let Some(feed) = doc.elems().next() else { return Ok((vec![], None, 0)) };
        let list = if feed.local() == "entry" { vec![feed.clone()] } else { feed.elems().filter(|e| e.local() == "entry").cloned().collect() };
        let next = feed.elems().find(|e| e.local() == "link" && e.attr("rel") == Some("next")).and_then(|l| l.attr("href")).map(String::from);
        Ok((list.iter().filter_map(|e| self.entry(e)).collect(), next, feed.child_text("count").parse().unwrap_or(0)))
    }
    fn entry(&self, e: &Rc<Node>) -> Option<Pkg> {
        let props: Vec<(String, String)> = e.child("properties")?.elems().map(|p| (p.local().to_string(), p.inner_text())).collect();
        let t = |n: &str| props.iter().find(|p| p.0.eq_ignore_ascii_case(n)).map(|p| p.1.clone()).unwrap_or_default();
        let id = [t("Id"), e.child_text("title")].into_iter().find(|s| !s.is_empty()).filter(|s| safe_id(s))?;
        let ver = Ver::parse(&t("Version")).or_else(|| Ver::parse(&t("NormalizedVersion")))?;
        let published = json::date(&t("Published"));
        let src = e.child("content").and_then(|c| c.attr("src")).filter(|u| self.ours(u)).map(String::from);
        let p = Pkg {
            place: Place::Url(src.unwrap_or_else(|| format!("{}/package/{}/{}", self.base(), escape_uri(&id, false), ver.norm()))),
            hash: Some((t("PackageHashAlgorithm"), t("PackageHash"))).filter(|h| !h.1.is_empty()),
            unlisted: published.is_some_and(|d| d.year() < 1901),
            authors: t("Authors"),
            company: t("CompanyName"),
            owners: t("Owners"),
            copyright: t("Copyright"),
            description: t("Description"),
            icon: t("IconUrl"),
            license: t("LicenseUrl"),
            project: t("ProjectUrl"),
            notes: t("ReleaseNotes"),
            ask_license: t("RequireLicenseAcceptance") == "true",
            tags: words(&t("Tags")),
            deps: t("Dependencies").split('|').filter_map(dependency).collect(),
            repo: self.repo.clone(),
            published,
            id,
            ver,
            ..Default::default()
        };
        Pkg { props, ..p }.typed()
    }

    // ---- NuGet v3 ----

    fn service(&self, kind: &str) -> Out<String> {
        let i = self.json(self.base(), "")?;
        let Some(J::Arr(l)) = i.get("resources") else { return bad(format!("The repository '{}' has no service index.", self.repo.name)) };
        // The newest variant of a service has the longest type name.
        let of = |j: &J| j.get("@type").map(J::text).filter(|t| t == kind || t.strip_prefix(kind).is_some_and(|r| r.starts_with('/')));
        l.iter().filter_map(|j| of(j).map(|t| (t.len(), j))).max_by_key(|x| x.0).and_then(|x| x.1.get("@id")).map(|u| u.text().trim_end_matches('/').to_string()).filter(|u| u.starts_with("https:") || self.ours(u)).ok_or_else(|| Trouble::Text(format!("The repository '{}' does not offer the service '{kind}'.", self.repo.name)))
    }
    fn registrations(&self, id: &str, want: &Want) -> Out<Vec<Pkg>> {
        let base = self.service("RegistrationsBaseUrl")?;
        let i = match self.json(&format!("{base}/{}/index.json", escape_uri(&id.to_lowercase(), false)), "") {
            Err(Trouble::Missing) => return Ok(vec![]),
            r => r?,
        };
        let mut out = vec![];
        let Some(J::Arr(pages)) = i.get("items") else { return Ok(out) };
        for p in pages {
            let end = |k: &str| p.get(k).and_then(|v| Ver::parse(&v.text()));
            if let (Want::Exact(v), Some(a), Some(b)) = (want, end("lower"), end("upper")) {
                if *v < a || *v > b {
                    continue;
                }
            }
            let own;
            let items = match p.get("items") {
                Some(J::Arr(l)) => l,
                _ => {
                    let u = p.get("@id").map(J::text).unwrap_or_default();
                    if !u.starts_with(&base) {
                        continue;
                    }
                    own = self.json(&u, "")?;
                    let Some(J::Arr(l)) = own.get("items") else { continue };
                    l
                }
            };
            for x in items {
                let Some(e) = x.get("catalogEntry") else { continue };
                if let Some(mut k) = self.catalog(e) {
                    let u = x.get("packageContent").or_else(|| e.get("packageContent")).map(J::text).unwrap_or_default();
                    k.place = if u.starts_with("https:") || self.ours(&u) { Place::Url(u) } else { Place::Nowhere };
                    out.push(k);
                }
            }
        }
        Ok(out)
    }
    fn catalog(&self, e: &J) -> Option<Pkg> {
        let t = |n: &str| match e.get(n) {
            Some(J::Arr(l)) => l.iter().map(J::text).collect::<Vec<_>>().join(", "),
            Some(v) => v.text(),
            None => String::new(),
        };
        let id = t("id");
        let mut deps: Vec<Dep> = vec![];
        if let Some(J::Arr(g)) = e.get("dependencyGroups") {
            for d in g.iter().filter_map(|g| g.get("dependencies")).flat_map(|d| if let J::Arr(l) = d { l.as_slice() } else { &[] }) {
                let name = d.get("id").map(J::text).unwrap_or_default();
                if let Some(range) = Range::parse(&d.get("range").map(J::text).unwrap_or_default()).filter(|_| safe_id(&name) && !deps.iter().any(|x| x.name.eq_ignore_ascii_case(&name))) {
                    deps.push(Dep { name, range });
                }
            }
        }
        let tags = match e.get("tags") {
            Some(J::Arr(l)) => l.iter().flat_map(|t| words(&t.text())).collect(),
            Some(t) => words(&t.text()),
            None => vec![],
        };
        let published = json::date(&t("published"));
        Pkg {
            ver: Ver::parse(&t("version"))?,
            unlisted: e.get("listed").is_some_and(|l| matches!(l, J::Bool(false))),
            authors: t("authors"),
            copyright: t("copyright"),
            description: t("description"),
            icon: t("iconUrl"),
            license: t("licenseUrl"),
            project: t("projectUrl"),
            notes: t("releaseNotes"),
            ask_license: t("requireLicenseAcceptance") == "true",
            id: Some(id).filter(|i| safe_id(i))?,
            published,
            tags,
            deps,
            repo: self.repo.clone(),
            ..Default::default()
        }
        .typed()
    }
    fn search_v3(&self, q: &Query, give: &mut dyn FnMut(Pkg) -> Out<()>) -> Out<()> {
        let base = self.service("SearchQueryService")?;
        let word = if q.text.is_empty() { q.name.split(['*', '?', '[', ']']).max_by_key(|s| s.len()).unwrap_or("").to_string() } else { q.text.clone() };
        if word.is_empty() {
            return bad(format!("Finding all packages is not supported for the repository '{}'.", self.repo.name));
        }
        let mut skip = 0;
        loop {
            let a = self.json(&format!("{base}?q={}&prerelease={}&semVerLevel=2.0.0&skip={skip}&take={PAGE}", escape_uri(&word, false), q.pre), "")?;
            let Some(J::Arr(l)) = a.get("data") else { return Ok(()) };
            let total = a.get("totalHits").and_then(|n| n.text().parse::<usize>().ok()).unwrap_or(0);
            skip += l.len();
            for e in l {
                if let Some(p) = self.catalog(e) {
                    give(p)?;
                }
            }
            // The service stops at 3000 results.
            if l.is_empty() || skip >= total.min(3000) {
                return Ok(());
            }
        }
    }

    // ---- folders ----

    fn folder(&self, id: Option<&str>) -> Out<Vec<Pkg>> {
        let dir = self.local_dir();
        let l = std::fs::read_dir(&dir).map_err(|_| Trouble::Text(format!("The folder '{dir}' of the repository '{}' could not be read.", self.repo.name)))?;
        let mut out = vec![];
        for f in l.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("nupkg"))) {
            let stem = f.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
            if id.is_some_and(|i| !stem.starts_with(&format!("{}.", i.to_lowercase()))) {
                continue;
            }
            // A damaged file must not hide the others.
            let Ok(mut z) = zip::open(&f.to_string_lossy()) else { continue };
            if let Some(mut p) = super::nupkg::spec(&mut z).ok().flatten() {
                p.place = Place::File(f.to_string_lossy().into_owned());
                p.repo = self.repo.clone();
                out.push(p);
            }
        }
        Ok(out)
    }

    // ---- container registries ----

    fn image_path(&self, id: &str) -> String {
        let l = id.to_lowercase();
        if UriObj::new(&self.repo.uri).host.eq_ignore_ascii_case("mcr.microsoft.com") { format!("psresource/{l}") } else { l }
    }
    fn image_name(&self, path: &str) -> Option<String> {
        let id = if UriObj::new(&self.repo.uri).host.eq_ignore_ascii_case("mcr.microsoft.com") { path.strip_prefix("psresource/")? } else { path };
        safe_id(id).then(|| id.to_string())
    }
    fn image_tags(&self, id: &str) -> Out<Vec<Ver>> {
        let j = self.json(&format!("{}/v2/{}/tags/list", self.base(), self.image_path(id)), "")?;
        Ok(strings(j.get("tags")).iter().filter_map(|t| Ver::parse(t)).collect())
    }
    fn image(&self, id: &str, v: &Ver) -> Out<Pkg> {
        let path = self.image_path(id);
        let m = self.json(&format!("{}/v2/{path}/manifests/{}", self.base(), v.norm()), "application/vnd.oci.image.manifest.v1+json")?;
        let layer = match m.get("layers") {
            Some(J::Arr(l)) => l.first().cloned(),
            _ => None,
        };
        let Some(layer) = layer else { return bad(format!("The image of '{id}' in '{}' has no content.", self.repo.name)) };
        let note = |n: &str| layer.get("annotations").and_then(|a| a.get(n)).map(J::text).unwrap_or_default();
        let digest = layer.get("digest").map(J::text).unwrap_or_default();
        let title = note("org.opencontainers.image.title");
        let meta = json::parse(&note("metadata")).unwrap_or(J::Null);
        let mut p = manifest_pkg(&meta);
        p.id = if title.eq_ignore_ascii_case(id) { title } else { id.to_string() };
        p.ver = v.clone();
        p.kind = Kind::named(&note("resourceType"));
        p.place = Place::Blob(format!("{}/v2/{path}/blobs/{digest}", self.base()), digest);
        p.repo = self.repo.clone();
        Ok(p)
    }
}

impl Pkg {
    fn typed(mut self) -> Option<Pkg> {
        self.kind_from_tags();
        // Old modules of the gallery have no tag that says so.
        if self.kind == Kind::Nupkg {
            self.kind = Kind::Module;
        }
        Some(self)
    }
}

/// `Name:[1.0, ):framework`
fn dependency(t: &str) -> Option<Dep> {
    let mut f = t.split(':');
    let name = f.next().filter(|n| safe_id(n))?.to_string();
    Some(Dep { name, range: Range::parse(f.next().unwrap_or(""))? })
}

/// Fields of a module manifest stored as JSON.
fn manifest_pkg(m: &J) -> Pkg {
    let t = |n: &str| m.get(n).map(J::text).unwrap_or_default();
    let data = m.get("PrivateData").and_then(|p| p.get("PSData"));
    let d = |n: &str| data.and_then(|p| p.get(n)).or_else(|| m.get(n)).map(J::text).unwrap_or_default();
    let tags = data.and_then(|p| p.get("Tags")).or_else(|| m.get("Tags"));
    let deps = match m.get("RequiredModules") {
        Some(J::Arr(l)) => l.iter().filter_map(|r| {
            let name = match r {
                J::Str(s) => s.clone(),
                r => r.get("ModuleName")?.text(),
            };
            let v = |k: &str| r.get(k).and_then(|v| Ver::parse(&v.text()));
            let range = v("RequiredVersion").map_or_else(|| Range::from(v("ModuleVersion"), v("MaximumVersion")), Range::exact);
            safe_id(&name).then_some(Dep { name, range })
        }).collect(),
        _ => vec![],
    };
    Pkg {
        authors: t("Author"),
        company: t("CompanyName"),
        copyright: t("Copyright"),
        description: t("Description"),
        notes: d("ReleaseNotes"),
        license: d("LicenseUri"),
        project: d("ProjectUri"),
        icon: d("IconUri"),
        ask_license: d("RequireLicenseAcceptance").eq_ignore_ascii_case("true"),
        tags: if let Some(J::Str(s)) = tags { words(s) } else { strings(tags) },
        deps,
        ..Default::default()
    }
}

fn mismatch<T>(p: &Pkg) -> Out<T> {
    bad(format!("The package '{}' version '{}' does not match the hash announced by the repository and was not used.", p.id, p.ver))
}
fn strings(j: Option<&J>) -> Vec<String> {
    match j {
        Some(J::Arr(l)) => l.iter().map(J::text).collect(),
        _ => vec![],
    }
}
pub fn words(t: &str) -> Vec<String> {
    t.split([' ', ',', ';', '\t', '\r', '\n']).filter(|w| !w.is_empty()).map(String::from).collect()
}
/// Package names become folder and file names, so they are checked strictly.
pub fn safe_id(t: &str) -> bool {
    !t.is_empty() && t.len() <= 100 && !t.starts_with('.') && !t.ends_with('.') && !t.contains("..") && t.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-')) && !reserved(t)
}
fn reserved(t: &str) -> bool {
    let s = t.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(s.as_str(), "CON" | "PRN" | "AUX" | "NUL") || s.len() == 4 && (s.starts_with("COM") || s.starts_with("LPT")) && s.ends_with(|c: char| c.is_ascii_digit())
}
pub fn folder_of(uri: &str) -> String {
    let u = UriObj::new(uri);
    // A plain path is taken as it is, percent signs included.
    if !uri.trim_start().get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return uri.to_string();
    }
    let p = rsh_core::dotnet::text::unescape_uri(&u.path, false);
    if u.host.is_empty() { p.trim_start_matches('/').replace('/', "\\") } else { format!("\\\\{}{}", u.host, p.replace('/', "\\")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        assert!(["Az.Accounts", "a", "PS_x-1", "Größe"].iter().all(|t| safe_id(t)));
        assert!(["", ".", "..", "a/b", "a\\b", "..\\x", "a..b", "C:x", "con", "NUL.txt", "com1", "a b", ".x", "x."].iter().all(|t| !safe_id(t)));
    }

    #[test]
    fn kinds_of_repositories() {
        let g = |t: &str| Api::guess(&UriObj::new(t));
        assert_eq!(g("https://www.powershellgallery.com/api/v2"), Api::V2);
        assert_eq!(g("https://api.nuget.org/v3/index.json"), Api::V3);
        assert_eq!(g("C:\\repo"), Api::Local);
        assert_eq!(g("https://mcr.microsoft.com"), Api::ContainerRegistry);
        assert_eq!(folder_of("C:\\a b\\c"), "C:\\a b\\c");
        assert_eq!(folder_of("file:///C:/a%20b/c"), "C:\\a b\\c");
    }
}
