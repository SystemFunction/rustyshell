//! The `WSMan:` drive: settings of the management service of the computers
//! that are connected.

use crate::wsman::*;
use rsh_core::binder::{provider_params, ProviderArgs};
use rsh_core::error::throw;
use rsh_core::format::{col, register_views, ColDef, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::provider::{decorate, not_found_error, Drive, Loc, Provider};
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const NS: &str = "Microsoft.WSMan.Management.";
/// Containers of a computer in display order, with the resource of those
/// that are lists.
const TOP: [(&str, Option<&str>); 6] = [
    ("Client", None),
    ("Service", None),
    ("Shell", None),
    ("Listener", Some("winrm/config/listener")),
    ("Plugin", Some("winrm/config/plugin")),
    ("ClientCertificate", Some("winrm/config/service/certmapping")),
];

#[derive(Clone)]
struct Node {
    name: String,
    /// Settings have a value, containers have items.
    value: Option<Value>,
    source: Option<String>,
    keys: Vec<String>,
    items: Vec<Node>,
}

impl Node {
    fn leaf(name: &str, v: Value) -> Node {
        Node { name: name.into(), value: Some(v), source: None, keys: vec![], items: vec![] }
    }
    fn dir(name: &str, items: Vec<Node>) -> Node {
        Node { name: name.into(), value: None, source: None, keys: vec![], items }
    }
    /// Elements with children are containers, the others settings.
    fn from(e: &Elem) -> Node {
        if e.kids.is_empty() {
            return Node { source: e.attr("Source").map(String::from), ..Node::leaf(&e.name, Value::string(e.inner())) };
        }
        Node::dir(&e.name, e.kids.iter().map(Node::from).collect())
    }
    fn find(&self, n: &str) -> Option<&Node> {
        self.items.iter().find(|x| eq_ci(&x.name, n))
    }
}

/// A name for items that have none, the same in every session.
fn label(kind: &str, of: &str) -> String {
    let h = of.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    format!("{kind}_{}", h & 0x7fff_ffff)
}

/// A listener or certificate mapping; its keys tell it apart.
fn record(kind: &str, keys: &[&str], e: &Elem) -> Node {
    let mut items = Vec::new();
    for k in &e.kids {
        let n = if k.name == "ListeningOn" { label("ListeningOn", &k.inner()) } else { k.name.clone() };
        items.push(Node { source: k.attr("Source").map(String::from), ..Node::leaf(&n, Value::string(k.inner())) });
    }
    let keys: Vec<String> = keys.iter().filter_map(|k| e.kid(k).map(|v| format!("{k}={}", v.inner()))).collect();
    Node { keys: keys.clone(), ..Node::dir(&label(kind, &keys.join("|")), items) }
}

fn attrs(e: &Elem) -> Vec<Node> {
    e.attrs.iter().map(|(n, v)| Node::leaf(n, Value::str(v))).collect()
}
fn plugin(e: &Elem) -> Node {
    let list = |n: &str| {
        let mut o = Vec::new();
        e.all(n, &mut o);
        o
    };
    let name = e.attr("Name").unwrap_or_default();
    let params = list("Param").iter().map(|p| Node::leaf(p.attr("Name").unwrap_or_default(), Value::str(p.attr("Value").unwrap_or_default()))).collect();
    let resources = list("Resource")
        .iter()
        .map(|r| {
            let uri = r.attr("ResourceUri").unwrap_or_default();
            let mut items = attrs(r);
            for n in ["ExactMatch", "SupportsOptions"] {
                if r.attr(n).is_none() {
                    items.push(Node::leaf(n, Value::Bool(false)));
                }
            }
            let caps = r.kids.iter().filter(|k| k.name == "Capability").map(|k| Value::str(k.attr("Type").unwrap_or_default())).collect();
            items.push(Node::leaf("Capability", Value::typed_array(Ty::Object, caps)));
            let rules = r.kids.iter().filter(|k| k.name == "Security").map(|s| Node::dir(&label("Security", s.attr("Uri").unwrap_or(uri)), attrs(s))).collect();
            items.push(Node::dir("Security", rules));
            Node { keys: vec![format!("ResourceURI={uri}")], ..Node::dir(&label("Resource", uri), items) }
        })
        .collect();
    let mut items = attrs(e);
    items.push(Node::dir("InitializationParameters", params));
    items.push(Node::dir("Resources", resources));
    items.push(Node::dir("Quotas", list("Quotas").first().map(|q| attrs(q)).unwrap_or_default()));
    Node { keys: vec![format!("Name={name}")], ..Node::dir(name, items) }
}

// ---- access ---------------------------------------------------------------------------

/// Answers are kept for a moment: a listing asks for each item again.
#[derive(Default)]
struct Cache(RefCell<Vec<(String, Instant, Rc<Node>)>>);

fn cache(sh: &mut Shell) -> Rc<Cache> {
    sh.ext.get::<Cache>("wsman-cache")
}

fn parts(p: &str) -> Vec<&str> {
    p.split(['\\', '/']).filter(|s| !s.is_empty()).collect()
}
fn missing<T>(l: &Loc) -> R<T> {
    Err(Flow::Throw(Rc::new(not_found_error(&l.display()))))
}
fn not_here<T>(cmd: &str) -> R<T> {
    throw("System.InvalidOperationException", format!("This command cannot be used in the current path because {cmd} is not supported at this level of Provider path."), "WsManError", "InvalidOperation", Value::Null)
}

fn computers(sh: &mut Shell) -> Vec<String> {
    let mut o = vec!["localhost".to_string()];
    o.extend(sessions(sh).0.borrow().iter().map(|s| s.0.clone()).filter(|n| n != "localhost"));
    o
}

fn link(sh: &mut Shell, host: &str) -> R<Session> {
    if let Some(s) = sessions(sh).0.borrow().iter().find(|s| eq_ci(&s.0, host)) {
        return Ok(s.1.clone());
    }
    if !service_running() {
        // Starting it is left to the user.
        need_admin()?;
        return refuse("This command cannot be executed because the WinRM Service is not started. Start it with: Start-Service WinRM");
    }
    Session::local()
}

fn unreadable<T>() -> R<T> {
    refuse("The answer of the service is not valid XML.")
}

/// Everything below a top container, or below the computer itself.
fn load(sh: &mut Shell, host: &str, part: Option<&str>) -> R<Rc<Node>> {
    let list = part.and_then(|p| TOP.iter().find(|t| eq_ci(t.0, p))).and_then(|t| t.1.map(|u| (t.0, u)));
    let key = format!("{}|{}", host.to_lowercase(), list.map_or("", |l| l.0));
    let c = cache(sh);
    if let Some(x) = c.0.borrow().iter().find(|x| x.0 == key && x.1.elapsed() < Duration::from_secs(2)) {
        return Ok(x.2.clone());
    }
    let s = link(sh, host)?;
    let node = match list {
        Some((name, uri)) => {
            let mut items = Vec::new();
            for x in s.list(uri)? {
                let Some(e) = Elem::parse(&x) else { return unreadable() };
                items.push(match name {
                    "Listener" => record("Listener", &["Address", "Transport"], &e),
                    "Plugin" => plugin(&e),
                    _ => record("ClientCertificate", &["Issuer", "Subject", "Uri"], &e),
                });
            }
            Node::dir(name, items)
        }
        None => {
            let Some(e) = Elem::parse(&s.get(&Value::str("winrm/config"))?) else { return unreadable() };
            let all = Node::from(&e);
            let mut items: Vec<Node> = all.items.iter().filter(|n| n.value.is_some()).cloned().collect();
            for (n, uri) in TOP {
                // The service calls the shell settings by their old name.
                let from = if n == "Shell" { "Winrs" } else { n };
                items.push(Node::dir(n, if uri.is_some() { vec![] } else { all.find(from).map(|x| x.items.clone()).unwrap_or_default() }));
            }
            Node::dir(host, items)
        }
    };
    let node = Rc::new(node);
    let mut c = c.0.borrow_mut();
    c.retain(|x| x.0 != key);
    c.push((key, Instant::now(), node.clone()));
    Ok(node)
}

/// The item at a path below the drive.
fn node(sh: &mut Shell, p: &[&str]) -> R<Option<Node>> {
    let Some(host) = p.first() else {
        let items = computers(sh).iter().map(|c| Node::dir(c, vec![])).collect();
        return Ok(Some(Node::dir("WSMan", items)));
    };
    if !computers(sh).iter().any(|c| eq_ci(c, host)) {
        return Ok(None);
    }
    let list = p.get(1).is_some_and(|n| TOP.iter().any(|t| t.1.is_some() && eq_ci(t.0, n)));
    let root = load(sh, host, p.get(1).copied())?;
    let mut n = &*root;
    for x in &p[if list { 2 } else { 1 }..] {
        match n.find(x) {
            Some(k) => n = k,
            None => return Ok(None),
        }
    }
    Ok(Some(n.clone()))
}

fn typed(v: Value, extra: &str) -> Value {
    if let (Value::Obj(o), false) = (&v, extra.is_empty()) {
        let mut t = o.types.borrow().to_vec();
        t.insert(0, format!("{}#{extra}", t[0]).into());
        *o.types.borrow_mut() = t.into();
    }
    v
}

fn shape(n: &Node, l: &Loc) -> Value {
    let p = parts(&l.path);
    let kind = Value::str(if n.value.is_none() { "Container" } else { "System.String" });
    let name = Value::str(&n.name);
    let v = match (&n.value, p.len()) {
        (None, 0) => obj(&format!("{NS}WSManConfigElement"), [("Name", name), ("TypeNameOfElement", kind.clone()), ("Type", kind)]),
        (None, 1) => typed(
            obj(&format!("{NS}WSManConfigContainerElement"), [("Keys", Value::Null), ("Name", Value::str(p[0])), ("TypeNameOfElement", kind.clone()), ("Type", kind)]),
            "ComputerLevel",
        ),
        (None, _) if !n.keys.is_empty() => obj(
            &format!("{NS}WSManConfigContainerElement"),
            [("Keys", Value::strings(n.keys.iter().map(|k| &**k))), ("Name", name), ("TypeNameOfElement", kind.clone()), ("Type", kind)],
        ),
        (value, _) => {
            let param = p.len() == 5 && eq_ci(p[3], "InitializationParameters");
            typed(
                obj(
                    &format!("{NS}WSManConfigLeafElement"),
                    [
                        ("SourceOfValue", Value::opt_str(n.source.clone())),
                        ("Value", value.clone().unwrap_or(Value::Null)),
                        ("Name", name),
                        ("TypeNameOfElement", kind.clone()),
                        ("Type", kind),
                    ],
                ),
                if param { "InitParams" } else { "" },
            )
        }
    };
    decorate(&v, l, n.value.is_none());
    v
}

/// Resource and XML that change one setting.
fn change(p: &[&str], keys: &[String], v: &str) -> Option<(String, Vec<(String, String)>, String)> {
    let (name, dirs) = p.split_last()?;
    let dirs = &dirs[1..];
    let (path, root, keys) = match dirs {
        [] => (String::new(), "Config".to_string(), vec![]),
        [l, _] if eq_ci(l, "Listener") => ("/listener".into(), "Listener".into(), keys.iter().filter_map(|k| k.split_once('=')).map(|(a, b)| (a.to_string(), b.to_string())).collect()),
        [l, ..] if TOP.iter().any(|t| t.1.is_some() && eq_ci(t.0, l)) => return None,
        d => {
            let d: Vec<String> = d.iter().map(|x| if eq_ci(x, "Shell") { "winrs".into() } else { x.to_lowercase() }).collect();
            let last = if dirs.len() == 1 && eq_ci(dirs[0], "Shell") { "Winrs" } else { dirs[dirs.len() - 1] };
            (format!("/{}", d.join("/")), last.to_string(), vec![])
        }
    };
    let xml = format!("<cfg:{root} xmlns:cfg=\"{CONFIG_NS}{path}\"><cfg:{name}>{}</cfg:{name}></cfg:{root}>", escape(v));
    Some((format!("winrm/config{path}"), keys, xml))
}

fn option(sh: &mut Shell, n: &str) -> bool {
    sh.ext.get::<RefCell<ProviderArgs>>("provider-args").borrow().iter().any(|x| *x.0 == *n && x.1.truthy())
}

pub struct Settings;

impl Provider for Settings {
    fn name(&self) -> &'static str {
        "WSMan"
    }
    fn module(&self) -> &'static str {
        "Microsoft.WSMan.Management"
    }
    fn caps(&self) -> &'static str {
        "Credentials"
    }
    fn nested(&self) -> bool {
        true
    }
    fn exists(&self, sh: &mut Shell, p: &str) -> bool {
        let p = parts(p);
        // Computers are known without asking them.
        match p[..] {
            [] => true,
            [c] => computers(sh).iter().any(|x| eq_ci(x, c)),
            _ => matches!(node(sh, &p), Ok(Some(_))),
        }
    }
    fn is_container(&self, sh: &mut Shell, p: &str) -> bool {
        let p = parts(p);
        p.len() < 2 || matches!(node(sh, &p), Ok(Some(n)) if n.value.is_none())
    }
    fn names(&self, sh: &mut Shell, p: &str) -> R<Vec<(String, bool)>> {
        Ok(node(sh, &parts(p))?.map(|n| n.items.iter().map(|x| (x.name.clone(), x.value.is_none())).collect()).unwrap_or_default())
    }
    fn item(&self, sh: &mut Shell, l: &Loc) -> R<Value> {
        let p = parts(&l.path);
        if let [c] = p[..] {
            return if computers(sh).iter().any(|x| eq_ci(x, c)) { Ok(shape(&Node::dir(c, vec![]), l)) } else { missing(l) };
        }
        match node(sh, &p)? {
            Some(n) => Ok(shape(&n, l)),
            None => missing(l),
        }
    }
    fn set_item(&self, sh: &mut Shell, l: &Loc, v: &Value) -> R<()> {
        let p = parts(&l.path);
        let Some(old) = node(sh, &p)? else { return missing(l) };
        if old.value.is_none() || p.len() < 2 {
            return not_here("Set-Item");
        }
        if matches!(v, Value::Array(_)) {
            return throw("System.InvalidOperationException", "Cannot convert 'System.Object[]' to the type 'System.String' required by the parameter. Specified method is not supported.", "WsManError", "InvalidOperation", Value::Null);
        }
        let mut text = sh.to_str(v)?.to_string();
        let parent = node(sh, &p[..p.len() - 1])?;
        // Names keep the case the service gave them.
        let mut full: Vec<&str> = p.clone();
        if let Some(n) = full.last_mut() {
            *n = &old.name;
        }
        let trusted = eq_ci(&old.name, "TrustedHosts");
        if trusted && option(sh, "Concatenate") {
            let now = old.value.as_ref().map(|v| v.to_str().to_string()).unwrap_or_default();
            if now.split(',').any(|h| eq_ci(h.trim(), text.trim())) {
                return Ok(());
            }
            if !now.is_empty() {
                text = format!("{now},{text}");
            }
        }
        if !option(sh, "Force") {
            let ask = if trusted {
                Some("The computers in the list of trusted hosts might not be authenticated, and the client might send them credentials. Do you want to change the list?")
            } else if eq_ci(&old.name, "RootSDDL") {
                Some("RootSDDL is the default security descriptor of WinRM resources without one of their own. Do you want to change it?")
            } else {
                None
            };
            if ask.is_some_and(|q| !sure(sh, "WinRM Security Configuration.", q)) {
                return Ok(());
            }
        }
        let Some((uri, keys, xml)) = change(&full, &parent.map(|n| n.keys).unwrap_or_default(), &text) else { return not_here("Set-Item") };
        let s = link(sh, p[0])?;
        let r = s.resource(&uri, &keys)?;
        cache(sh).0.borrow_mut().clear();
        s.put(&r, &xml).map(|_| ())
    }
    fn new_item(&self, _: &mut Shell, _: &Loc, _: Option<&str>, _: Option<&Value>, _: bool) -> R<Value> {
        not_here("New-Item")
    }
    fn remove(&self, sh: &mut Shell, l: &Loc, _: bool, _: bool) -> R<()> {
        let p = parts(&l.path);
        let uri = match p[..] {
            [_, l, _] if eq_ci(l, "Listener") => TOP[3].1,
            [_, l, _] if eq_ci(l, "Plugin") => TOP[4].1,
            [_, l, _] if eq_ci(l, "ClientCertificate") => TOP[5].1,
            _ => return not_here("Remove-Item"),
        };
        let Some(n) = node(sh, &p)? else { return missing(l) };
        let keys: Vec<(String, String)> = n.keys.iter().filter_map(|k| k.split_once('=')).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let s = link(sh, p[0])?;
        let r = s.resource(uri.unwrap_or_default(), &keys)?;
        cache(sh).0.borrow_mut().clear();
        s.delete(&r)
    }
}

const GROUP: Option<(&str, Get)> = Some(("   WSManConfig: ", Get::P("PSParentPath")));
const TYPE: ColDef = col("Type", 15, Get::P("TypeNameOfElement"));
static VIEWS: &[ViewDef] = &[
    ViewDef { types: &["Microsoft.WSMan.Management.WSManConfigContainerElement#ComputerLevel"], group: GROUP, kind: ViewKind::Table { cols: &[col("ComputerName", 45, Get::P("Name")), col("Type", 20, Get::P("TypeNameOfElement"))], autosize: false } },
    ViewDef { types: &["Microsoft.WSMan.Management.WSManConfigLeafElement#InitParams"], group: GROUP, kind: ViewKind::Table { cols: &[col("ParamName", 30, Get::P("Name")), col("ParamValue", 20, Get::P("Value"))], autosize: false } },
    ViewDef { types: &["Microsoft.WSMan.Management.WSManConfigContainerElement"], group: GROUP, kind: ViewKind::Table { cols: &[TYPE, col("Keys", 35, Get::P("Keys")), col("Name", 0, Get::P("Name"))], autosize: false } },
    ViewDef {
        types: &["Microsoft.WSMan.Management.WSManConfigLeafElement"],
        group: GROUP,
        kind: ViewKind::Table { cols: &[TYPE, col("Name", 30, Get::P("Name")), col("SourceOfValue", 15, Get::P("SourceOfValue")), col("Value", 0, Get::P("Value"))], autosize: false },
    },
    ViewDef { types: &["Microsoft.WSMan.Management.WSManConfigElement"], group: GROUP, kind: ViewKind::Table { cols: &[TYPE, col("Name", 30, Get::P("Name"))], autosize: false } },
];

pub fn register(sh: &mut Shell) {
    register_views(VIEWS);
    provider_params("set-item", "Concatenate|switch||*::|");
    sh.ext.providers.push(Rc::new(Settings));
    let mut d = Drive::new("WSMan", "WSMan", "");
    d.description = "Root of WsMan Config Storage.".into();
    sh.state.drives.push(d);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        let (u, k, x) = change(&["c", "Client", "Auth", "Basic"], &[], "a<b").unwrap();
        assert_eq!((&*u, k.len()), ("winrm/config/client/auth", 0));
        assert_eq!(x, "<cfg:Auth xmlns:cfg=\"http://schemas.microsoft.com/wbem/wsman/1/config/client/auth\"><cfg:Basic>a&lt;b</cfg:Basic></cfg:Auth>");
        let (u, _, x) = change(&["c", "Shell", "IdleTimeout"], &[], "1").unwrap();
        assert!(u == "winrm/config/winrs" && x.starts_with("<cfg:Winrs xmlns"));
        let (u, k, _) = change(&["c", "Listener", "Listener_1", "Port"], &["Address=*".into(), "Transport=HTTP".into()], "1").unwrap();
        assert_eq!((&*u, k.len()), ("winrm/config/listener", 2));
        assert!(change(&["c", "Plugin", "p", "Enabled"], &[], "true").is_none());
    }

    #[test]
    fn plugins() {
        let e = Elem::parse("<PlugInConfiguration xmlns=\"n\" Name=\"p\" Enabled=\"True\"><InitializationParameters><Param Name=\"a\" Value=\"1\"/></InitializationParameters><Resources><Resource ResourceUri=\"u\"><Security Uri=\"u\" Sddl=\"s\"/><Capability Type=\"Shell\"/></Resource></Resources><Quotas MaxUsers=\"5\"/></PlugInConfiguration>").unwrap();
        let n = plugin(&e);
        assert_eq!((&*n.name, n.items.len()), ("p", 5));
        assert_eq!(n.find("Resources").unwrap().items[0].items.len(), 5);
        assert_eq!(n.find("quotas").unwrap().items[0].name, "MaxUsers");
    }
}
