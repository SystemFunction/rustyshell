//! ConvertTo-Html.

use crate::{add, net_text};
use rsh_core::dotnet::statics::html_encode;
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::propexpr::{PropExpr, PropKind};
use rsh_core::value::*;
use std::rc::Rc;

struct Col {
    label: Rc<str>,
    expr: PropExpr,
    width: Option<Rc<str>>,
    align: Option<Rc<str>>,
}

#[derive(Default)]
struct ToHtml {
    cols: Option<Vec<Rc<Col>>>,
    count: usize,
}

fn line(cx: &mut Cx, s: impl Into<String>) -> R<()> {
    cx.write(Value::string(s.into()))
}
fn lines(cx: &mut Cx, n: &str) -> R<()> {
    for s in cx.args.strs(n) {
        cx.write(Value::Str(s))?;
    }
    Ok(())
}

impl ToHtml {
    /// Columns for an object, with wildcards resolved.
    fn columns(&self, cx: &mut Cx, v: &Value) -> R<Vec<Rc<Col>>> {
        let spec = cx.args.vec("Property");
        let mut o = vec![];
        if spec.is_empty() {
            let names = match v {
                Value::Hash(h) => h.keys().iter().map(|k| k.to_str()).collect(),
                _ => cx.sh.prop_names(v)?,
            };
            for n in names {
                o.push(Rc::new(Col { label: n.clone(), expr: PropExpr::name(&n), width: None, align: None }));
            }
            return Ok(o);
        }
        for s in spec {
            let e = PropExpr::parse(cx.sh, &s)?;
            let (mut label, mut width, mut align) = (None, None, None);
            if let Value::Hash(h) = &s {
                for (k, x) in h.entries() {
                    let k = k.to_str().to_ascii_lowercase();
                    if !k.is_empty() && ("label".starts_with(&*k) || "name".starts_with(&*k)) {
                        label = Some(x.to_str());
                    } else if !k.is_empty() && "width".starts_with(&*k) {
                        width = Some(x.to_str());
                    } else if !k.is_empty() && "alignment".starts_with(&*k) {
                        align = Some(x.to_str());
                    }
                }
            }
            let many = matches!(e.kind, PropKind::Wild(_));
            for x in e.expand(cx.sh, v)? {
                if let PropKind::Name(n) = &x.kind {
                    if cx.sh.try_member(v, n)?.is_none() && !has(v, n) {
                        continue;
                    }
                }
                let own = match &x.kind {
                    PropKind::Name(n) => n.clone(),
                    _ => x.label.clone(),
                };
                let label = if many { None } else { label.clone() }.unwrap_or(own);
                o.push(Rc::new(Col { label, expr: x, width: width.clone(), align: align.clone() }));
            }
        }
        Ok(o)
    }
}

fn has(v: &Value, n: &str) -> bool {
    matches!(v, Value::Hash(h) if h.get_str(n).is_some()) || matches!(v, Value::Obj(o) if o.members.borrow().get(n).is_some())
}

fn value(cx: &mut Cx, c: &Col, v: &Value) -> R<String> {
    let x = match c.expr.eval(cx.sh, v) {
        Ok(x) => x.unwrap_or(Value::Null),
        Err(Flow::Throw(_)) => Value::Null,
        Err(e) => return Err(e),
    };
    Ok(net_text(cx.sh, &x)?.map_or(String::new(), |t| html_encode(&t)))
}

impl Cmdlet for ToHtml {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        if !cx.switch("Fragment") {
            let (a, b) = if cx.switch("Transitional") { ("Transitional", "transitional") } else { ("Strict", "strict") };
            line(cx, format!("<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 {a}//EN\"  \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-{b}.dtd\">"))?;
            line(cx, "<html xmlns=\"http://www.w3.org/1999/xhtml\">")?;
            line(cx, "<head>")?;
            if let Some(c) = cx.str("Charset") {
                line(cx, format!("<meta charset=\"{c}\">"))?;
            }
            if let Value::Hash(m) = cx.args.val("Meta") {
                for (k, v) in m.entries() {
                    let (k, v) = (k.to_str(), v.to_str());
                    let http = match k.to_ascii_lowercase().as_str() {
                        "content-type" | "default-style" | "x-ua-compatible" => true,
                        "application-name" | "author" | "description" | "generator" | "keywords" | "viewport" => false,
                        _ => {
                            cx.sh.warn(&format!("Accepted meta properties are content-type, default-style, application-name, author, description, generator, keywords, x-ua-compatible, and viewport. The meta pair: {k} and {v} may not function correctly."))?;
                            false
                        }
                    };
                    line(cx, format!("<meta {}=\"{k}\" content=\"{v}\">", if http { "http-equiv" } else { "name" }))?;
                }
            }
            if cx.args.has("Head") {
                lines(cx, "Head")?;
            } else {
                let t = cx.str("Title").unwrap_or_else(|| "HTML TABLE".into());
                line(cx, format!("<title>{t}</title>"))?;
            }
            if let Some(u) = cx.str("CssUri") {
                line(cx, format!("<link rel=\"stylesheet\" type=\"text/css\" href=\"{u}\" />"))?;
            }
            line(cx, "</head><body>")?;
            lines(cx, "Body")?;
        }
        lines(cx, "PreContent")?;
        line(cx, "<table>")
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let v = if cx.piped { std::mem::take(&mut cx.input) } else { cx.args.val("InputObject") };
        if v.is_null() {
            return Ok(());
        }
        self.count += 1;
        if cx.str("As").is_some_and(|a| a.eq_ignore_ascii_case("List")) {
            let cols = self.columns(cx, &v)?;
            if cols.is_empty() {
                return Ok(());
            }
            if self.count > 1 {
                line(cx, "<tr><td><hr></td></tr>")?;
            }
            for c in cols {
                let t = value(cx, &c, &v)?;
                line(cx, format!("<tr><td>{}:</td><td>{t}</td></tr>", c.label))?;
            }
            return Ok(());
        }
        if self.cols.is_none() {
            let cols = self.columns(cx, &v)?;
            if cols.is_empty() {
                return Ok(());
            }
            let mut g = String::from("<colgroup>");
            for c in &cols {
                g.push_str("<col");
                if let Some(w) = &c.width {
                    g.push_str(&format!(" width = \"{w}\""));
                }
                if let Some(a) = &c.align {
                    g.push_str(&format!(" align = \"{a}\""));
                }
                g.push_str("/>");
            }
            line(cx, g + "</colgroup>")?;
            line(cx, format!("<tr>{}</tr>", cols.iter().map(|c| format!("<th>{}</th>", c.label)).collect::<String>()))?;
            self.cols = Some(cols);
        }
        let mut r = String::from("<tr>");
        for c in self.cols.clone().unwrap() {
            r.push_str("<td>");
            r.push_str(&value(cx, &c, &v)?);
            r.push_str("</td>");
        }
        line(cx, r + "</tr>")
    }

    fn end(&mut self, cx: &mut Cx) -> R<()> {
        line(cx, "</table>")?;
        lines(cx, "PostContent")?;
        if !cx.switch("Fragment") {
            line(cx, "</body></html>")?;
        }
        Ok(())
    }
}

pub fn register(sh: &mut Shell) {
    add(sh, &[("convertto-html", CmdletEntry::New(|| Box::<ToHtml>::default()))]);
}
