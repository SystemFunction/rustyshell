//! `Select-Xml` and `ConvertTo-Xml`.

use crate::xml::{self, Kind, Node, NodeRef};
use crate::xmlobj::{select, wrap, wrap_doc, NsManager, XNode};
use crate::{add, files};
use rsh_core::error::throw;
use rsh_core::format::{col, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry, Cx};
use rsh_core::value::*;

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["Microsoft.PowerShell.Commands.SelectXmlInfo"],
    group: None,
    kind: ViewKind::Table { cols: &[col("Node", 0, Get::P("Node")), col("Path", 0, Get::P("Path")), col("Pattern", 0, Get::P("Pattern"))], autosize: true },
}];

fn hits(cx: &mut Cx, n: &NodeRef, doc: &NodeRef, path: &str) -> R<()> {
    let q = cx.str("XPath").unwrap_or_default();
    let m = NsManager::default();
    let mut any = false;
    if let Some(Value::Hash(h)) = cx.args.get("Namespace") {
        for (k, v) in h.entries() {
            any = true;
            m.0.borrow_mut().push((k.to_str(), v.to_str()));
        }
    }
    let r = select(n, &q, any.then_some(&m));
    let Some(v) = cx.soften(r)? else { return Ok(()) };
    for x in v {
        let o = obj("Microsoft.PowerShell.Commands.SelectXmlInfo", [("Node", wrap(&x, doc)), ("Path", Value::str(path)), ("Pattern", Value::str(&q))]);
        cx.write(o)?;
    }
    Ok(())
}

fn text(cx: &mut Cx, t: &str, path: &str) -> R<()> {
    match xml::parse(t, false) {
        Ok(d) => hits(cx, &d.clone(), &d, path),
        Err(e) => {
            let (msg, target) = if path == "InputStream" { (e, Value::str(t)) } else { (format!("Cannot load the '{path}' file as XML: {e}"), Value::str(path)) };
            cx.err("System.Xml.XmlException", msg, "ProcessingFile", "InvalidData", target)
        }
    }
}

fn select_xml(cx: &mut Cx) -> R<()> {
    if cx.args.has("Content") {
        for t in cx.args.strs("Content") {
            text(cx, &t, "InputStream")?;
        }
        return Ok(());
    }
    if cx.args.has("Xml") {
        for v in cx.args.vec("Xml") {
            let Some(x) = v.as_native::<XNode>() else { continue };
            hits(cx, &x.node, &x.doc, "InputStream")?;
        }
        return Ok(());
    }
    for f in files::sources(cx)? {
        let r = std::fs::read(&f);
        let r = rsh_core::error::io(r, &f);
        if let Some(b) = cx.soften(r)? {
            text(cx, &crate::xmlobj::decode(&b), &f)?;
        }
    }
    Ok(())
}

// ---- ConvertTo-Xml ---------------------------------------------------------------

fn full_type(v: &Value) -> String {
    match v {
        Value::Obj(o) if !o.base.borrow().is_null() => full_type(&o.base.borrow()),
        Value::Obj(o) if o.is_custom() => "System.Management.Automation.PSCustomObject".into(),
        v => v.type_name().to_string(),
    }
}

/// Text of values without inner structure.
fn plain(v: &Value) -> Option<String> {
    Some(match v {
        Value::Str(s) => s.to_string(),
        Value::Bool(_) => v.to_string_lossy(),
        Value::Date(d) => rsh_core::datetime::format(d, "G", &rsh_core::culture::invariant()),
        Value::Enum(..) | Value::Hash(_) | Value::Array(_) | Value::Obj(_) | Value::Type(_) | Value::Big(_) => return None,
        Value::Native(n) if matches!(&*n.0.obj.type_name(), "System.Uri" | "System.Version") => v.to_string_lossy(),
        Value::Native(_) => return None,
        v => v.to_string_lossy(),
    })
}

struct Conv {
    types: bool,
}
impl Conv {
    fn element(&self, name: Option<&str>, tag: &str, ty: &str) -> NodeRef {
        let e = Node::new(Kind::Element, tag, "", "");
        if let Some(n) = name {
            e.set_attr("Name", "", n);
        }
        if self.types {
            e.set_attr("Type", "", ty);
        }
        e
    }
    fn value(&self, sh: &mut Shell, v: &Value, name: Option<&str>, tag: &str, depth: i64) -> R<NodeRef> {
        if v.is_null() {
            return Ok(self.element(name, tag, "System.Object"));
        }
        let b = v.unwrap_base();
        let e = self.element(name, tag, &full_type(v));
        if let Some(t) = plain(&b) {
            if !t.is_empty() {
                e.set_text(&t);
            } else {
                e.flag.set(false);
            }
            return Ok(e);
        }
        match &b {
            Value::Hash(h) => {
                for (k, x) in h.entries() {
                    e.append(self.value(sh, &k, Some("Key"), "Property", depth)?);
                    e.append(self.value(sh, &x, Some("Value"), "Property", depth)?);
                }
                return Ok(e);
            }
            _ => {
                if let Some(items) = b.enumerate() {
                    for x in items {
                        e.append(self.value(sh, &x, None, "Property", depth)?);
                    }
                    return Ok(e);
                }
            }
        }
        if depth <= 0 || matches!(b, Value::Enum(..) | Value::Type(_)) {
            let t = sh.to_str(v)?;
            e.set_text(&t);
            return Ok(e);
        }
        for n in sh.prop_names(v)? {
            let x = match sh.try_member(v, &n) {
                Ok(x) => x.unwrap_or(Value::Null),
                Err(Flow::Throw(_)) => continue,
                Err(e) => return Err(e),
            };
            e.append(self.value(sh, &x, Some(&n), "Property", depth - 1)?);
        }
        Ok(e)
    }
}

const DECL: &str = "version=\"1.0\" encoding=\"utf-8\"";

fn convert(cx: &mut Cx, items: Vec<Value>) -> R<()> {
    let depth = cx.int("Depth").unwrap_or(1);
    if depth < 1 {
        return throw(
            "System.Management.Automation.ParameterBindingValidationException",
            format!("Cannot validate argument on parameter 'Depth'. The {depth} argument is less than the minimum allowed range of 1. Supply an argument that is greater than or equal to 1 and then try the command again."),
            "ParameterArgumentValidationError",
            "InvalidData",
            Value::Null,
        );
    }
    let c = Conv { types: !cx.switch("NoTypeInformation") };
    let how = cx.str("As").map_or("document".into(), |s| s.to_ascii_lowercase());
    let mut nodes = Vec::with_capacity(items.len());
    for v in &items {
        nodes.push(c.value(cx.sh, v, None, "Object", depth)?);
    }
    if how == "stream" {
        cx.write(Value::string(format!("<?xml {DECL}?>")))?;
        cx.write(Value::str("<Objects>"))?;
        for n in nodes {
            cx.write(Value::string(xml::pretty_with(&n, "  ", "\r\n", false)))?;
        }
        return cx.write(Value::str("</Objects>"));
    }
    let doc = Node::document();
    doc.append(Node::new(Kind::Declaration, "xml", "", DECL));
    let root = Node::new(Kind::Element, "Objects", "", "");
    for n in nodes {
        root.append(n);
    }
    doc.append(root);
    if how == "string" {
        return cx.write(Value::string(xml::pretty_with(&doc, "  ", "\r\n", false)));
    }
    cx.write(wrap_doc(&doc))
}

pub fn register(sh: &mut Shell) {
    rsh_core::format::register_views(VIEWS);
    add(sh, &[("select-xml", CmdletEntry::Proc(select_xml)), ("convertto-xml", CmdletEntry::All(convert))]);
}
