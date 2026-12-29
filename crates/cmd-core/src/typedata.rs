//! Members added to types: `Update-`, `Get-` and `Remove-TypeData`.

use crate::add;
use crate::clixml::{parse, Node};
use rsh_core::error::throw;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::cell::RefCell;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[("update-typedata", Proc(update)), ("get-typedata", All(get)), ("remove-typedata", All(remove))]);
}

const RT: &str = "System.Management.Automation.RuntimeException";
const NS: &str = "System.Management.Automation.Runspaces.";

/// What `Update-TypeData` stores besides members.
#[derive(Clone, Default)]
struct Info {
    name: Rc<str>,
    /// `SerializationDepth`, `StringSerializationSource`, …
    props: Vec<(&'static str, Value)>,
}

/// Types changed in this session, in order.
#[derive(Default)]
struct Changed(RefCell<Vec<Info>>);

const PROPS: &[&str] = &["TypeConverter", "TypeAdapter", "SerializationMethod", "TargetTypeForDeserialization", "SerializationDepth", "DefaultDisplayProperty", "InheritPropertySerializationSet", "StringSerializationSource", "DefaultKeyPropertySet", "PropertySerializationSet"];

fn note(sh: &mut Shell, name: &str, k: Option<(&'static str, Value)>) {
    let c = sh.ext.get::<Changed>("type-info");
    let mut l = c.0.borrow_mut();
    let i = match l.iter().position(|x| x.name.eq_ignore_ascii_case(name)) {
        Some(i) => i,
        None => {
            l.push(Info { name: name.into(), props: vec![] });
            l.len() - 1
        }
    };
    if let Some((k, v)) = k {
        l[i].props.retain(|p| p.0 != k);
        l[i].props.push((k, v));
    }
}

/// Script block from source text.
pub fn block_of(sh: &Shell, text: &str) -> R<Rc<ScriptBlock>> {
    Ok(ScriptBlock::new(sh.parse(text, None)?))
}

/// Adds a member; an existing one stays unless `force` is set.
fn put(sh: &mut Shell, ty: &str, name: &str, m: Member, force: bool) -> bool {
    note(sh, ty, None);
    let t = sh.state.type_data.entry(ty.to_ascii_lowercase()).or_default();
    if !force && t.get(name).is_some() {
        return false;
    }
    t.set(name.into(), m);
    true
}

fn update(cx: &mut Cx) -> R<()> {
    if &*cx.args.set_name() == "FileSet" {
        return update_files(cx);
    }
    if cx.args.has("TypeData") {
        for d in cx.args.vec("TypeData") {
            from_object(cx, &d)?;
        }
        return Ok(());
    }
    let Some(ty) = cx.str("TypeName").filter(|t| !t.trim().is_empty()) else { return Ok(()) };
    let fail = |m: String, id: &str| throw("System.InvalidOperationException", m, id, "InvalidOperation", Value::Null);
    let member = cx.args.get("MemberType").map(|m| m.to_string_lossy());
    let force = cx.switch("Force");
    let mut any = false;
    let mut new = None;
    match &member {
        Some(kind) => {
            let Some(name) = cx.str("MemberName") else {
                return fail(format!("The MemberName parameter is required for the type \"{kind}\". Please specify the MemberName parameter."), "MemberNameShouldBeSpecified");
            };
            let (v, w) = (cx.args.get("Value").cloned(), cx.args.get("SecondValue").cloned());
            if v.is_none() && !(w.is_some() && kind.ends_with("eProperty") || w.is_some() && kind == "ScriptProperty") {
                return fail(format!("The Value parameter is required for the type \"{kind}\". Please specify the Value parameter."), "ValueShouldBeSpecified");
            }
            if w.is_some() && matches!(kind.as_str(), "NoteProperty" | "ScriptMethod" | "CodeMethod") {
                return fail(format!("The SecondValue parameter is not necessary for a member of type \"{kind}\", and should not be specified. Do not specify the SecondValue parameter when updating this member type."), "SecondValueShouldNotBeSpecified");
            }
            let block = |cx: &mut Cx, v: Option<Value>| -> R<Option<Rc<ScriptBlock>>> {
                match v {
                    None | Some(Value::Null) => Ok(None),
                    Some(v) => match cx.sh.convert(&v, &Ty::ScriptBlock)? {
                        Value::Block(b) => Ok(Some(b)),
                        _ => Ok(None),
                    },
                }
            };
            let m = match kind.as_str() {
                "NoteProperty" => Member::Note(v.unwrap_or(Value::Null)),
                "AliasProperty" => {
                    let to = v.map(|v| v.to_str()).unwrap_or_default();
                    match w {
                        // The alias converts to another type.
                        Some(t) => {
                            let t = cx.sh.convert(&t, &Ty::Type)?;
                            let text = format!("[{}]$this.{{{to}}}", t.to_string_lossy());
                            Member::Script { get: Some(block_of(cx.sh, &text)?), set: None }
                        }
                        None => Member::Alias(to),
                    }
                }
                "ScriptProperty" => Member::Script { get: block(cx, v)?, set: block(cx, w)? },
                "ScriptMethod" => match block(cx, v)? {
                    Some(b) => Member::Method(b),
                    None => return Ok(()),
                },
                _ => {
                    let v = v.or(w).unwrap_or(Value::Null);
                    let t = v.type_name();
                    return throw("System.Management.Automation.PSInvalidCastException", format!("Cannot convert the \"{}\" value of type \"{t}\" to type \"System.Reflection.MethodInfo\".", v.to_string_lossy()), "ConvertToFinalInvalidCastException", "InvalidArgument", Value::Null);
                }
            };
            new = Some((name, m));
            any = true;
        }
        None if ["MemberName", "Value", "SecondValue"].iter().any(|p| cx.args.has(p)) => {
            return fail("The MemberName, Value, and SecondValue parameters cannot be specified without the MemberType parameter.".into(), "MemberTypeIsMissing");
        }
        None => {}
    }
    let set = cx.args.strs("DefaultDisplayPropertySet");
    any |= !set.is_empty() || PROPS.iter().any(|p| cx.args.has(p));
    if !any {
        return cx.err("System.InvalidOperationException", format!("No member is specified for the update on type \"{ty}\"."), "TypeDataEmpty", "InvalidOperation", Value::Null);
    }
    if !cx.should_process(&format!("Name of type: {ty}"), "Update TypeData")? {
        return Ok(());
    }
    if let Some((name, m)) = new {
        if !put(cx.sh, &ty, &name, m, force) {
            return cx.err(RT, format!("Error in TypeData \"{ty}\": The member {name} is already present."), "TypesDynamicUpdateException", "InvalidOperation", Value::Null);
        }
    }
    for p in PROPS {
        if let Some(v) = cx.args.get(p).cloned() {
            note(cx.sh, &ty, Some((p, v)));
        }
    }
    if !set.is_empty() {
        note(cx.sh, &ty, None);
        cx.sh.state.display_sets.insert(ty.to_ascii_lowercase(), set);
    }
    Ok(())
}

/// Members of an object `Get-TypeData` returned.
fn from_object(cx: &mut Cx, d: &Value) -> R<()> {
    let ty = cx.sh.get_member(d, "TypeName")?.to_str();
    if !cx.should_process(&format!("Name of type: {ty}"), "Update TypeData")? {
        return Ok(());
    }
    if let Value::Hash(h) = cx.sh.get_member(d, "Members")? {
        for (k, x) in h.entries() {
            let kind = x.type_name().rsplit('.').next().unwrap_or("").to_string();
            let block = |sh: &mut Shell, n: &str| sh.get_member(&x, n).map(|b| if let Value::Block(b) = b { Some(b) } else { None });
            let m = match kind.as_str() {
                "NotePropertyData" => Member::Note(cx.sh.get_member(&x, "Value")?),
                "AliasPropertyData" => Member::Alias(cx.sh.get_member(&x, "ReferencedMemberName")?.to_str()),
                "ScriptPropertyData" => Member::Script { get: block(cx.sh, "GetScriptBlock")?, set: block(cx.sh, "SetScriptBlock")? },
                "ScriptMethodData" => match block(cx.sh, "Script")? {
                    Some(b) => Member::Method(b),
                    None => continue,
                },
                _ => continue,
            };
            let force = cx.switch("Force");
            if !put(cx.sh, &ty, &k.to_str(), m, force) {
                cx.err(RT, format!("Error in TypeData \"{ty}\": The member {} is already present.", k.to_string_lossy()), "TypesDynamicUpdateException", "InvalidOperation", Value::Null)?;
            }
        }
    }
    Ok(())
}

/// Files named by a parameter; missing ones and wrong extensions are errors.
pub fn files(cx: &mut Cx, param: &str, id: &str) -> R<Vec<String>> {
    let mut o = Vec::new();
    for p in cx.args.strs(param) {
        let l = match cx.sh.expand_path(&p, false, true) {
            Ok(l) => l.iter().map(|x| x.path.clone()).filter(|p| std::path::Path::new(p).is_file()).collect(),
            Err(Flow::Throw(_)) => vec![],
            Err(e) => return Err(e),
        };
        if l.is_empty() {
            let f = cx.sh.resolve_fs_path(&p);
            cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), id, "InvalidOperation", Value::Str(p))?;
        }
        for f in l {
            if f.to_ascii_lowercase().ends_with(".ps1xml") {
                o.push(f);
            } else {
                cx.err("System.Management.Automation.PSInvalidOperationException", format!("Cannot read the file \"{f}\"  because it does not have the file name extension \"ps1xml\"."), "WrongExtension", "InvalidArgument", Value::Null)?;
            }
        }
    }
    Ok(o)
}

fn update_files(cx: &mut Cx) -> R<()> {
    let first = files(cx, "PrependPath", "TypesPrependPathException")?;
    let last = files(cx, "AppendPath", "TypesAppendPathException")?;
    for (l, force) in [(first, true), (last, false)] {
        for f in l {
            if !cx.should_process(&format!("FileName: {f}"), "Update TypeData")? {
                continue;
            }
            if let Err(m) = load_types(cx.sh, &f, force)? {
                cx.err(RT, m, "TypesXmlUpdateException", "InvalidOperation", Value::Null)?;
            }
        }
    }
    Ok(())
}

/// Loads a `types.ps1xml` file. The inner error is a message for the user.
pub fn load_types(sh: &mut Shell, path: &str, force: bool) -> R<Result<(), String>> {
    let text = match std::fs::read(path) {
        Ok(b) => rsh_core::encoding::decode_auto(&b),
        Err(e) => return Ok(Err(format!("{path}, {path} : Exception: {e}"))),
    };
    let root = match parse(text.trim_start_matches('\u{feff}')) {
        Ok(r) => r,
        Err(m) => return Ok(Err(format!("{path}, {path} : Exception: {m}"))),
    };
    let Some(types) = root.kid("Types") else {
        return Ok(Err(format!("{path}, {path}(0) : Error: Node \"Types\" was not found. It should occur only once under \"Document\". The parent node, \"Document\", will be ignored.")));
    };
    let mut bad = Vec::new();
    for t in types.all("Type") {
        let Some(name) = t.value("Name").filter(|n| !n.is_empty()) else {
            bad.push(format!("{path}, {path} : Error: Node \"Name\" was not found. It should occur only once under \"Type\". The parent node, \"Type\", will be ignored."));
            continue;
        };
        if let Some(m) = t.kid("Members") {
            for k in &m.kids {
                match read_member(sh, k)? {
                    Ok(Some((n, m))) => {
                        put(sh, name, &n, m, force);
                    }
                    Ok(None) if k.name == "MemberSet" && k.value("Name") == Some("PSStandardMembers") => standard(sh, name, k),
                    Ok(None) => {}
                    Err(e) => bad.push(format!("{path}, {path} : Error in type \"{name}\": {e}")),
                }
            }
        }
        for p in ["TypeConverter", "TypeAdapter"] {
            if let Some(v) = t.kid(p).and_then(|k| k.value("TypeName")) {
                note(sh, name, Some((p, Value::str(v))));
            }
        }
    }
    Ok(if bad.is_empty() { Ok(()) } else { Err(bad.join("\n")) })
}

fn names(n: &Node) -> Vec<Rc<str>> {
    n.kid("ReferencedProperties").map(|r| r.all("Name").map(|x| Rc::from(x.text.trim())).collect()).unwrap_or_default()
}

/// Display and serialization settings.
fn standard(sh: &mut Shell, ty: &str, set: &Node) {
    let Some(m) = set.kid("Members") else { return };
    for k in &m.kids {
        let Some(n) = k.value("Name") else { continue };
        match n {
            "DefaultDisplayPropertySet" => {
                note(sh, ty, None);
                sh.state.display_sets.insert(ty.to_ascii_lowercase(), names(k));
            }
            "DefaultKeyPropertySet" | "PropertySerializationSet" => {
                let p = if n.starts_with('D') { "DefaultKeyPropertySet" } else { "PropertySerializationSet" };
                note(sh, ty, Some((p, Value::array(names(k).into_iter().map(Value::Str).collect()))));
            }
            _ => {
                if let (Some(p), Some(v)) = (PROPS.iter().find(|p| **p == n), k.value("Value")) {
                    let v = v.parse().map(Value::Int).unwrap_or_else(|_| Value::str(v));
                    note(sh, ty, Some((p, v)));
                }
            }
        }
    }
}

type Read = Result<Option<(Rc<str>, Member)>, String>;

fn read_member(sh: &mut Shell, k: &Node) -> R<Read> {
    let Some(name) = k.value("Name").filter(|n| !n.is_empty()) else {
        return Ok(Err(format!("Node \"Name\" was not found. It should occur only once under \"{}\".", k.name)));
    };
    let block = |sh: &mut Shell, n: &str| -> R<Result<Option<Rc<ScriptBlock>>, String>> {
        match k.kid(n).map(|x| x.text.trim()) {
            None | Some("") => Ok(Ok(None)),
            Some(t) => match block_of(sh, t) {
                Ok(b) => Ok(Ok(Some(b))),
                Err(Flow::Throw(e)) => Ok(Err(e.message().to_string())),
                Err(e) => Err(e),
            },
        }
    };
    macro_rules! ok {
        ($e:expr) => {
            match $e {
                Ok(x) => x,
                Err(m) => return Ok(Err(m)),
            }
        };
    }
    let m = match k.name {
        "NoteProperty" => {
            let v = Value::str(k.value("Value").unwrap_or(""));
            Member::Note(match k.value("TypeName") {
                Some(t) => {
                    let ty = sh.resolve_type(t).unwrap_or(Ty::String);
                    sh.convert(&v, &ty)?
                }
                None => v,
            })
        }
        "AliasProperty" => match (k.value("ReferencedMemberName"), k.value("TypeName")) {
            (Some(r), Some(t)) => Member::Script { get: Some(block_of(sh, &format!("[{t}]$this.{{{r}}}"))?), set: None },
            (Some(r), None) => Member::Alias(r.into()),
            _ => return Ok(Err("Node \"ReferencedMemberName\" was not found.".into())),
        },
        "ScriptProperty" => Member::Script { get: ok!(block(sh, "GetScriptBlock")?), set: ok!(block(sh, "SetScriptBlock")?) },
        "ScriptMethod" => match ok!(block(sh, "Script")?) {
            Some(b) => Member::Method(b),
            None => return Ok(Err("Node \"Script\" was not found.".into())),
        },
        "PropertySet" => Member::PropertySet(Rc::new(names(k))),
        // Code members point to .NET methods, which do not exist here.
        _ => return Ok(Ok(None)),
    };
    Ok(Ok(Some((name.into(), m))))
}

// ---- Get- and Remove-TypeData -------------------------------------------------------------------

fn member_data(n: &str, m: &Member) -> Value {
    let name = ("Name", Value::str(n));
    let hidden = ("IsHidden", Value::Bool(false));
    let block = |b: &Option<Rc<ScriptBlock>>| b.clone().map_or(Value::Null, Value::Block);
    match m {
        Member::Note(v) | Member::Prop(v) => obj(&format!("{NS}NotePropertyData"), [("Value", v.clone()), name, hidden]),
        Member::Alias(r) => obj(&format!("{NS}AliasPropertyData"), [("ReferencedMemberName", Value::Str(r.clone())), ("MemberType", Value::Null), name, hidden]),
        Member::Script { get, set } => obj(&format!("{NS}ScriptPropertyData"), [("GetScriptBlock", block(get)), ("SetScriptBlock", block(set)), name, hidden]),
        Member::Method(b) => obj(&format!("{NS}ScriptMethodData"), [("Script", Value::Block(b.clone())), name]),
        Member::PropertySet(p) => obj(&format!("{NS}PropertySetData"), [("ReferencedProperties", Value::array(p.iter().cloned().map(Value::Str).collect())), name, hidden]),
    }
}

fn set_data(l: Value) -> Value {
    obj(&format!("{NS}PropertySetData"), [("ReferencedProperties", l), ("Name", Value::Null), ("IsHidden", Value::Bool(false))])
}

fn describe(sh: &mut Shell, name: &str) -> Value {
    let low = name.to_ascii_lowercase();
    let c = sh.ext.get::<Changed>("type-info");
    let info = c.0.borrow().iter().find(|x| x.name.eq_ignore_ascii_case(name)).cloned().unwrap_or_default();
    let mut h = PsHash::new(HashKind::Dictionary);
    h.kv = Some(Box::new((Ty::String, Ty::Named(format!("{NS}TypeMemberData").into()))));
    if let Some((_, l)) = BUILTIN.iter().find(|b| b.0.eq_ignore_ascii_case(name)) {
        for m in l.split(',').filter(|m| !m.is_empty()) {
            let (n, k) = m.split_once(':').unwrap_or((m, "Code"));
            h.set(Value::str(n), obj(&format!("{NS}{k}{}Data", if n == "ToString" { "Method" } else { "Property" }), [("Name", Value::str(n)), ("IsHidden", Value::Bool(false))]));
        }
    }
    if let Some(m) = sh.state.type_data.get(&low) {
        for (n, m) in &m.0 {
            h.set(Value::str(n), member_data(n, m));
        }
    }
    let p = |k: &str, d: Value| info.props.iter().find(|x| x.0 == k).map_or(d, |x| x.1.clone());
    let set = |k: &str| match p(k, Value::Null) {
        Value::Null => Value::Null,
        v => set_data(v),
    };
    let display = sh.state.display_sets.get(&low).map_or(Value::Null, |l| set_data(Value::array(l.iter().cloned().map(Value::Str).collect())));
    obj(&format!("{NS}TypeData"), [
        ("TypeName", Value::str(name)),
        ("Members", Value::hash(h)),
        ("TypeConverter", p("TypeConverter", Value::Null)),
        ("TypeAdapter", p("TypeAdapter", Value::Null)),
        ("IsOverride", Value::Bool(false)),
        ("SerializationMethod", p("SerializationMethod", Value::Null)),
        ("TargetTypeForDeserialization", p("TargetTypeForDeserialization", Value::Null)),
        ("SerializationDepth", p("SerializationDepth", Value::UInt(0))),
        ("DefaultDisplayProperty", p("DefaultDisplayProperty", Value::Null)),
        ("InheritPropertySerializationSet", p("InheritPropertySerializationSet", Value::Bool(false))),
        ("StringSerializationSource", p("StringSerializationSource", Value::Null)),
        ("StringSerializationSourceProperty", Value::Null),
        ("DefaultDisplayPropertySet", display),
        ("DefaultKeyPropertySet", set("DefaultKeyPropertySet")),
        ("PropertySerializationSet", set("PropertySerializationSet")),
    ])
}

fn get(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let c = cx.sh.ext.get::<Changed>("type-info");
    let mut all: Vec<Rc<str>> = BUILTIN.iter().map(|b| Rc::from(b.0)).collect();
    for i in c.0.borrow().iter() {
        if !all.iter().any(|a| a.eq_ignore_ascii_case(&i.name)) {
            all.push(i.name.clone());
        }
    }
    let want: Vec<Rc<str>> = if items.is_empty() { cx.args.strs("TypeName") } else { items.iter().map(|v| v.to_str()).collect() };
    let want: Vec<Wildcard> = want.iter().map(|w| Wildcard::new(w, true)).collect();
    for n in all {
        if want.is_empty() || want.iter().any(|w| w.is_match(&n)) {
            let v = describe(cx.sh, &n);
            cx.write(v)?;
        }
    }
    Ok(())
}

fn remove(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    for p in cx.args.strs("Path") {
        let f = cx.sh.resolve_fs_path(&p);
        if !std::path::Path::new(&f).is_file() {
            cx.err("System.Management.Automation.ItemNotFoundException", format!("Cannot find path '{f}' because it does not exist."), "TypePathException", "InvalidOperation", Value::Str(p))?;
            continue;
        }
        let text = std::fs::read(&f).map(|b| rsh_core::encoding::decode_auto(&b)).unwrap_or_default();
        let Ok(root) = parse(text.trim_start_matches('\u{feff}')) else { continue };
        let l: Vec<String> = root.kid("Types").map(|t| t.all("Type").filter_map(|t| t.value("Name").map(String::from)).collect()).unwrap_or_default();
        if cx.should_process(&format!("Name of file: {f}"), "Remove TypeData")? {
            l.iter().for_each(|n| {
                forget(cx.sh, n);
            });
        }
    }
    let mut l: Vec<Rc<str>> = Vec::new();
    for v in items.into_iter().chain(cx.args.vec("TypeData")).chain(cx.args.vec("TypeName")) {
        let n = match cx.sh.try_member(&v, "TypeName")? {
            Some(n) if !matches!(v, Value::Str(_)) => n.to_str(),
            _ => v.to_str(),
        };
        if !l.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
            l.push(n);
        }
    }
    for n in l {
        if cx.should_process(&format!("Name of type: {n}"), "Remove TypeData")? && !forget(cx.sh, &n) {
            cx.err(RT, format!("Error in TypeData \"{n}\": The type \"{n}\" was not found. The type name value must be the full name of the type. Verify the type name and run the command again."), "TypesDynamicRemoveException", "InvalidOperation", Value::Null)?;
        }
    }
    Ok(())
}

fn forget(sh: &mut Shell, n: &str) -> bool {
    let low = n.to_ascii_lowercase();
    let c = sh.ext.get::<Changed>("type-info");
    let k = c.0.borrow().len();
    c.0.borrow_mut().retain(|x| !x.name.eq_ignore_ascii_case(n));
    let known = c.0.borrow().len() < k;
    let known = sh.state.type_data.remove(&low).is_some() || known;
    sh.state.display_sets.remove(&low).is_some() || known
}

/// Types whose extra members are part of this program, with those members.
const BUILTIN: &[(&str, &str)] = &[
    ("System.DateTime", "DateTime:Script"),
    ("System.Diagnostics.FileVersionInfo", "FileVersionRaw:Script,ProductVersionRaw:Script"),
    ("System.Diagnostics.Process", "Company:Script,CPU:Script,Description:Script,FileVersion:Script,Handles:Alias,Name:Alias,NPM:Alias,Path:Script,PM:Alias,Product:Script,ProductVersion:Script,SI:Alias,VM:Alias,WS:Alias,Parent:Code,CommandLine:Script"),
    ("System.Diagnostics.ProcessModule", "Company:Script,Description:Script,FileVersion:Script,Product:Script,ProductVersion:Script,Size:Script"),
    ("System.Exception", ""),
    ("System.Globalization.CultureInfo", ""),
    ("System.Guid", "Guid:Script"),
    ("System.IO.DirectoryInfo", "BaseName:Script,LastWriteTimeString:Code,LengthString:Code,LinkType:Code,Mode:Code,ModeWithoutHardLink:Code,NameString:Code,ResolvedTarget:Code,Target:Alias"),
    ("System.IO.FileInfo", "BaseName:Script,LastWriteTimeString:Code,LengthString:Code,LinkType:Code,Mode:Code,ModeWithoutHardLink:Code,NameString:Code,ResolvedTarget:Code,Target:Alias,VersionInfo:Script"),
    ("System.Management.Automation.AliasInfo", "HelpUri:Script,ResolvedCommandName:Script,DisplayName:Script"),
    ("System.Management.Automation.ApplicationInfo", "FileVersionInfo:Script"),
    ("System.Management.Automation.CmdletInfo", "DLL:Script"),
    ("System.Management.Automation.CommandInfo", "HelpUri:Script,Namespace:Alias"),
    ("System.Management.Automation.ErrorRecord", "PSMessageDetails:Script"),
    ("System.Management.Automation.Job", "State:Script"),
    ("System.Management.Automation.JobStateInfo", ""),
    ("System.Management.Automation.ParameterSetMetadata", "Flags:Code"),
    ("System.Management.Automation.PSCredential", ""),
    ("System.Management.Automation.PSDriveInfo", "Free:Script,Used:Script"),
    ("System.Management.Automation.PSModuleInfo", ""),
    ("System.Management.Automation.Runspaces.PSSession", "State:Script,IdleTimeout:Script,OutputBufferingMode:Script,DisconnectedOn:Script,ExpiresOn:Script"),
    ("System.Management.Automation.ScriptBlock", ""),
    ("System.Management.Automation.SwitchParameter", ""),
    ("System.Management.ManagementObject", ""),
    ("System.Net.IPAddress", "IPAddressToString:Script"),
    ("System.Net.Mail.MailAddress", ""),
    ("System.Security.AccessControl.ObjectSecurity", "Path:Code,Owner:Code,Group:Code,Access:Code,Sddl:Script,AccessToString:Script,AuditToString:Script"),
    ("System.Security.Cryptography.X509Certificates.X509Certificate2", "DnsNameList:Script,EnhancedKeyUsageList:Script,SendAsTrustedIssuer:Script"),
    ("System.ServiceProcess.ServiceController", "Name:Alias,RequiredServices:Alias"),
    ("System.Text.RegularExpressions.Match", ""),
    ("System.TimeSpan", ""),
    ("System.Version", ""),
    ("System.Xml.XmlElement", ""),
    ("System.Xml.XmlNode", "ToString:Code"),
    ("System.Xml.XmlNodeList", "ToString:Code"),
    ("Microsoft.PowerShell.Commands.HistoryInfo", ""),
    ("Microsoft.PowerShell.Commands.PSPropertyExpression", ""),
    ("Microsoft.PowerShell.Commands.ModuleSpecification", ""),
    ("Deserialized.System.Diagnostics.Process", ""),
    ("Deserialized.System.Enum", "Value:Script"),
    ("Deserialized.System.Management.Automation.Breakpoint", ""),
    ("Deserialized.System.Management.Automation.JobStateInfo", ""),
    ("Deserialized.System.Management.Automation.ParameterSetMetadata", ""),
    ("Deserialized.System.Management.Automation.PSCredential", ""),
    ("Deserialized.System.Management.Automation.PSPrimitiveDictionary", ""),
    ("Deserialized.System.Management.Automation.SwitchParameter", ""),
    ("Deserialized.System.Net.IPAddress", ""),
    ("Deserialized.System.Net.Mail.MailAddress", ""),
    ("Deserialized.System.ServiceProcess.ServiceController", ""),
    ("Deserialized.System.Globalization.CultureInfo", ""),
];
