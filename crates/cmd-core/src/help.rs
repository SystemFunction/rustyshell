//! `Get-Help`: help generated from command metadata and from comments.

use crate::add;
use crate::variables::unsupported;
use rsh_core::ast::BlockAst;
use rsh_core::binder::{self, CmdMeta, ParamMeta, SetInfo, Validate, ALL_SETS};
use rsh_core::format::{col, register_views, text_width, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{CmdletEntry::*, CommandRef, Cx};
use rsh_core::provider::CmdInfo;
use rsh_core::text::Wildcard;
use rsh_core::types::Ty;
use rsh_core::value::*;
use std::rc::Rc;

pub fn register(sh: &mut Shell) {
    add(sh, &[("get-help", Proc(get_help)), ("update-help", Proc(update_help)), ("save-help", Proc(update_help))]);
    register_views(VIEWS);
}

static VIEWS: &[ViewDef] = &[
    ViewDef { types: &["HelpInfo", "HelpInfo#DetailedView", "HelpInfo#FullView", "HelpInfo#ExamplesView"], group: None, kind: ViewKind::Text(render) },
    ViewDef { types: &["MamlCommandHelpInfo#parameter", "ExtendedCmdletHelpInfo#parameter"], group: None, kind: ViewKind::Text(render_param) },
    ViewDef {
        types: &["HelpInfoShort"],
        group: None,
        kind: ViewKind::Table { autosize: false, cols: &[
            col("Name", 33, Get::P("Name")),
            col("Category", 9, Get::P("Category")),
            col("Module", 25, Get::P("ModuleName")),
            col("Synopsis", 0, Get::F(|sh, v| Ok(sh.get_member(v, "Synopsis")?.to_str().trim().lines().next().unwrap_or("").to_string()))),
        ] },
    },
];

// ---- comment-based help --------------------------------------------------------------

#[derive(Default)]
struct Doc {
    synopsis: Option<String>,
    description: Option<String>,
    params: Vec<(String, String)>,
    examples: Vec<String>,
    inputs: Vec<String>,
    outputs: Vec<String>,
    notes: Option<String>,
    links: Vec<String>,
    component: Option<String>,
    role: Option<String>,
    functionality: Option<String>,
    forward: Option<String>,
    external: bool,
}

/// Removes the comment marks and splits the text into lines.
fn comment_lines(raw: &str) -> Vec<String> {
    let t = raw.trim();
    if let Some(t) = t.strip_prefix("<#") {
        return t.strip_suffix("#>").unwrap_or(t).lines().map(|l| l.trim_end().to_string()).collect();
    }
    t.lines().map(|l| l.trim().trim_start_matches('#').trim_end().to_string()).collect()
}

/// Drops blank lines around a section and the indentation all lines share.
fn dedent(l: &[String]) -> String {
    let a = l.iter().position(|x| !x.trim().is_empty()).unwrap_or(l.len());
    let b = l.iter().rposition(|x| !x.trim().is_empty()).map_or(a, |x| x + 1);
    let l = &l[a..b.max(a)];
    let ind = l.iter().filter(|x| !x.trim().is_empty()).map(|x| x.len() - x.trim_start().len()).min().unwrap_or(0);
    l.iter().map(|x| x.get(ind..).unwrap_or("")).collect::<Vec<_>>().join("\n")
}

fn parse_doc(raw: &str) -> Option<Doc> {
    let mut d = Doc::default();
    let mut cur: Option<(String, String)> = None;
    let mut body: Vec<String> = Vec::new();
    let mut any = false;
    let close = |d: &mut Doc, cur: &mut Option<(String, String)>, body: &mut Vec<String>| {
        let Some((k, arg)) = cur.take() else {
            body.clear();
            return true;
        };
        let t = dedent(body);
        body.clear();
        let one = |t: String| (!t.is_empty()).then_some(t);
        match k.as_str() {
            "synopsis" => d.synopsis = one(t),
            "description" => d.description = one(t),
            "parameter" => d.params.push((arg, t)),
            "example" => d.examples.push(t),
            "inputs" => d.inputs.push(t),
            "outputs" => d.outputs.push(t),
            "notes" => d.notes = one(t),
            "link" => d.links.push(if t.is_empty() { arg } else { t }),
            "component" => d.component = one(t),
            "role" => d.role = one(t),
            "functionality" => d.functionality = one(t),
            "forwardhelptargetname" => d.forward = Some(arg),
            "externalhelp" => d.external = true,
            "forwardhelpcategory" | "remotehelprunspace" => {}
            _ => return false,
        }
        true
    };
    for l in comment_lines(raw) {
        let t = l.trim();
        let word = t.strip_prefix('.').map(|r| r.split_whitespace().next().unwrap_or("")).filter(|w| w.len() > 2 && w.chars().all(|c| c.is_ascii_alphabetic()));
        if let Some(w) = word {
            if !close(&mut d, &mut cur, &mut body) {
                return None;
            }
            any = true;
            cur = Some((w.to_ascii_lowercase(), t[1 + w.len()..].trim().to_string()));
        } else {
            body.push(l);
        }
    }
    (close(&mut d, &mut cur, &mut body) && any).then_some(d)
}

/// Comments next to a parameter describe it.
fn param_comments(b: &BlockAst) -> Vec<String> {
    let Some(pb) = &b.params else { return vec![] };
    let src = &b.src.text;
    let grab = |s: &str| -> String {
        let mut o: Vec<String> = Vec::new();
        let mut rest = s;
        while let Some(i) = rest.find('#') {
            let block = i > 0 && rest.as_bytes()[i - 1] == b'<';
            let (st, en) = if block { (i - 1, rest[i..].find("#>").map_or(rest.len(), |e| i + e + 2)) } else { (i, rest[i..].find('\n').map_or(rest.len(), |e| i + e)) };
            o.extend(comment_lines(&rest[st..en]));
            rest = &rest[en..];
        }
        dedent(&o)
    };
    let mut out = Vec::new();
    for (i, p) in pb.params.iter().enumerate() {
        let from = if i == 0 { b.span.0 as usize } else { pb.params[i - 1].span.1 as usize };
        let mut lead = src.get(from..p.span.0 as usize).unwrap_or("");
        if i == 0 {
            // Only what follows the opening parenthesis belongs to the parameter.
            let l = lead.to_ascii_lowercase();
            lead = l.rfind("param").and_then(|k| lead[k..].find('(').map(|q| &lead[k + q + 1..])).unwrap_or("");
        } else {
            // The rest of the line is about the parameter before.
            lead = lead.find('\n').map_or("", |k| &lead[k..]);
        }
        let mut t = grab(lead);
        if t.is_empty() {
            let line = src.get(p.span.1 as usize..).unwrap_or("").split('\n').next().unwrap_or("");
            let after = line.trim_start().trim_start_matches(',').trim_start();
            if after.starts_with('#') || after.starts_with("<#") {
                t = grab(after);
            }
        }
        out.push(t);
    }
    out
}

// ---- help topics ------------------------------------------------------------------------

struct Topic {
    name: String,
    category: &'static str,
    module: String,
    meta: Rc<CmdMeta>,
    doc: Option<Doc>,
    /// Descriptions and default values of the parameters.
    about: Vec<(String, String)>,
    aliases: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Detailed,
    Full,
    Examples,
}

struct HelpObj {
    topic: Rc<Topic>,
    mode: Mode,
    short: bool,
}

fn typed(props: Vec<(&str, Value)>) -> Value {
    let o = PsObject::custom();
    for (k, v) in props {
        o.add(k, v);
    }
    Value::Obj(Rc::new(o))
}
fn text(s: &str) -> Value {
    Value::array(vec![typed(vec![("Text", Value::str(s))])])
}

impl Topic {
    fn full_name(&self, p: &ParamMeta) -> String {
        if self.doc.is_some() {
            p.ty.short_name()
        } else {
            binder::type_label(&self.meta, p)
        }
    }

    fn values(&self, p: &ParamMeta) -> Option<Vec<String>> {
        if let Ty::Enum(e) = &p.ty {
            return Some(e.members.iter().map(|m| m.0.to_string()).collect());
        }
        if self.doc.is_some() {
            return None;
        }
        p.validate.iter().find_map(|v| match v {
            Validate::Set { values, .. } => Some(values.iter().map(|c| c.to_string()).collect()),
            _ => None,
        })
    }

    /// Syntax lines, with the values of enumerations spelled out.
    fn syntax(&self, spelled: bool) -> Vec<String> {
        let m = &self.meta;
        let mut l = binder::syntax_with(m, &self.name, |p| match self.values(p) {
            Some(v) if spelled => format!("{{{}}}", v.join(" | ")),
            _ => format!("<{}>", self.full_name(p)),
        });
        if !m.advanced && !m.is_cmdlet {
            let tail = if self.doc.is_some() { "[<CommonParameters>]" } else { "" };
            l.iter_mut().for_each(|x| *x = format!("{} {tail}", x.trim_end()));
        }
        l
    }

    fn params(&self) -> Vec<&ParamMeta> {
        let mut v: Vec<&ParamMeta> = self.meta.params.iter().filter(|p| !p.hidden).collect();
        if self.doc.is_none() {
            v.sort_by_key(|p| p.name.to_lowercase());
        }
        v
    }

    fn about(&self, p: &ParamMeta) -> (String, String) {
        self.meta.params.iter().position(|q| q.name == p.name).and_then(|i| self.about.get(i).cloned()).unwrap_or_default()
    }

    /// The table of facts below a parameter.
    fn facts(&self, p: &ParamMeta) -> Vec<(&'static str, String)> {
        let s = |f: fn(&SetInfo) -> bool| p.sets.iter().any(f);
        let pipe = match (s(|s| s.by_value), s(|s| s.by_name)) {
            (true, true) => "true (ByValue, ByPropertyName)",
            (true, false) => "true (ByValue)",
            (false, true) => "true (ByPropertyName)",
            _ => "false",
        };
        let pos = p.sets.iter().find_map(|s| s.pos);
        let need = s(|s| s.mandatory).to_string();
        if self.doc.is_some() {
            return vec![
                ("Required?", need),
                ("Position?", pos.map_or("named".into(), |x| (x + 1).to_string())),
                ("Default value", self.about(p).1),
                ("Accept pipeline input?", pipe.into()),
                ("Aliases", p.aliases.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")),
                ("Accept wildcard characters?", "false".into()),
            ];
        }
        let sets: Vec<String> = self.meta.set_names.iter().enumerate().filter(|(i, _)| p.sets.iter().any(|s| s.mask != ALL_SETS && s.mask & (1 << i) != 0)).map(|(_, n)| n.to_string()).collect();
        vec![
            ("Required?", need),
            ("Position?", pos.map_or("Named".into(), |x| x.to_string())),
            ("Accept pipeline input?", pipe.into()),
            ("Parameter set name", if sets.is_empty() { "(All)".into() } else { sets.join(", ") }),
            ("Aliases", if p.aliases.is_empty() { "None".into() } else { p.aliases.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ") }),
            ("Dynamic?", "false".into()),
            ("Accept wildcard characters?", "false".into()),
        ]
    }

    fn head(&self, p: &ParamMeta) -> String {
        match (&self.doc, p.is_switch, &p.ty) {
            (Some(_), true, _) => format!("-{} [<SwitchParameter>]", p.name),
            (None, true, _) => format!("-{}", p.name),
            (Some(_), _, Ty::Enum(_)) => format!("-{}", p.name),
            _ => format!("-{} <{}>", p.name, self.full_name(p)),
        }
    }

    fn param_value(self: &Rc<Topic>, p: &ParamMeta) -> Value {
        let (about, default) = self.about(p);
        let f = self.facts(p);
        let g = |k: &str| Value::string(f.iter().find(|x| x.0 == k).map_or(String::new(), |x| x.1.clone()));
        let ty = self.full_name(p);
        let mut v = vec![("name", Value::Str(p.name.clone()))];
        if self.doc.is_some() {
            v.push(("description", if about.is_empty() { Value::Null } else { text(&about) }));
            v.push(("defaultValue", Value::string(default)));
        }
        v.push(("parameterValue", Value::str(&ty)));
        v.push(("type", typed(vec![("name", Value::str(&ty))])));
        v.push(("required", g("Required?")));
        v.push(("globbing", Value::str("false")));
        v.push(("pipelineInput", g("Accept pipeline input?")));
        v.push(("position", g("Position?")));
        if self.doc.is_none() {
            v.push(("aliases", g("Aliases")));
            v.push(("parameterSetName", g("Parameter set name")));
            v.push(("isDynamic", Value::str("false")));
        }
        let o = typed(v);
        if let Value::Obj(o) = &o {
            let kind = if self.doc.is_some() { "MamlCommandHelpInfo#parameter" } else { "ExtendedCmdletHelpInfo#parameter" };
            *o.types.borrow_mut() = vec![Rc::from(kind)].into();
        }
        o
    }

    fn online(&self) -> Option<String> {
        if let Some(d) = &self.doc {
            return d.links.iter().find(|l| l.starts_with("http")).cloned();
        }
        self.meta.is_cmdlet.then(|| format!("https://learn.microsoft.com/powershell/module/{}/{}", self.module.to_ascii_lowercase(), self.name.to_ascii_lowercase()))
    }

    fn synopsis(&self) -> String {
        match &self.doc {
            Some(d) => d.synopsis.clone().unwrap_or_default(),
            None => format!("\r\n{}\r\n", self.syntax(false).join("\r\n\r\n")),
        }
    }

    fn remarks(&self) -> String {
        if self.meta.is_cmdlet {
            format!(
                "This help was made from the metadata of the command. It has no descriptions.\n    -- To read the full topic in a browser, type: \"Get-Help {} -Online\" or\n       go to {}.",
                self.name,
                self.online().unwrap_or_default()
            )
        } else {
            "None".into()
        }
    }
}

/// `PS > ` and the code of an example, the rest as remarks.
fn split_example(e: &str) -> (String, String, String) {
    let l = e.trim_start();
    let at = l.find("PS>").filter(|i| *i == 0 || l[..*i].ends_with('\\') && *i < 4);
    let (intro, body) = match at {
        Some(i) => (l[..i + 3].to_string(), &l[i + 3..]),
        None => ("PS > ".to_string(), e),
    };
    let lines: Vec<&str> = body.lines().collect();
    let k = lines.iter().position(|x| x.trim().is_empty()).unwrap_or(lines.len());
    let rest = lines.get(k + 1..).unwrap_or(&[]).join("\n");
    (intro, lines[..k].join("\n"), rest)
}

fn example_title(i: usize) -> String {
    format!("-------------------------- EXAMPLE {} --------------------------", i + 1)
}

impl NativeObj for HelpObj {
    fn type_name(&self) -> Rc<str> {
        self.type_names()[0].clone()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        if self.short {
            return vec!["HelpInfoShort".into()];
        }
        let base: &[&str] = if self.topic.doc.is_some() { &["MamlCommandHelpInfo", "HelpInfo"] } else { &["ExtendedCmdletHelpInfo", "CmdletHelpInfo", "HelpInfo"] };
        let tail = match self.mode {
            Mode::Normal => "",
            Mode::Detailed => "#DetailedView",
            Mode::Full => "#FullView",
            Mode::Examples => "#ExamplesView",
        };
        base.iter().map(|b| format!("{b}{tail}").into()).collect()
    }
    fn props(&self) -> Vec<Rc<str>> {
        let l: &[&str] = if self.topic.doc.is_some() {
            &["description", "examples", "relatedLinks", "details", "parameters", "syntax", "inputTypes", "returnValues", "alertSet", "Name", "Category", "Synopsis", "Component", "Role", "Functionality", "ModuleName"]
        } else {
            &["CommonParameters", "details", "Syntax", "parameters", "inputTypes", "relatedLinks", "returnValues", "aliases", "remarks", "alertSet", "description", "examples", "Synopsis", "ModuleName", "Name", "Category", "Component", "Role", "Functionality"]
        };
        l.iter().map(|x| Rc::from(*x)).collect()
    }
    fn get(&self, n: &str) -> Option<Value> {
        let t = &self.topic;
        let d = t.doc.as_ref();
        let opt = |s: Option<&String>| s.map_or(Value::Null, |s| Value::str(s));
        let types = |l: &[String], a: &'static str, b: &'static str| {
            if l.is_empty() {
                return Value::Null;
            }
            typed(vec![(a, Value::array(l.iter().map(|x| typed(vec![(b, typed(vec![("name", Value::str(x))]))])).collect()))])
        };
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(&t.name),
            "category" => Value::str(t.category),
            "synopsis" => Value::string(t.synopsis()),
            "modulename" => Value::str(&t.module),
            "component" => opt(d.and_then(|d| d.component.as_ref())),
            "role" => opt(d.and_then(|d| d.role.as_ref())),
            "functionality" => opt(d.and_then(|d| d.functionality.as_ref())),
            "commonparameters" if d.is_none() => Value::Bool(t.meta.advanced || t.meta.is_cmdlet),
            "details" => {
                let mut v = vec![("name", Value::str(&t.name))];
                match d {
                    Some(d) => v.extend(d.synopsis.as_ref().map(|s| ("description", text(s)))),
                    None => {
                        let (a, b) = t.name.split_once('-').unwrap_or(("", ""));
                        v.push(("noun", Value::str(b)));
                        v.push(("verb", Value::str(a)));
                    }
                }
                typed(v)
            }
            "syntax" => {
                let n = t.meta.set_names.len().max(1);
                let items = (0..n)
                    .map(|i| {
                        let mask = if t.meta.set_names.is_empty() { ALL_SETS } else { 1 << i };
                        let ps = binder::syntax_params(&t.meta, mask).into_iter().map(|(p, _)| t.param_value(p)).collect();
                        typed(vec![("name", Value::str(&t.name)), ("parameter", Value::array(ps))])
                    })
                    .collect();
                typed(vec![("syntaxItem", Value::array(items))])
            }
            "parameters" => typed(vec![("parameter", Value::array(t.params().into_iter().map(|p| t.param_value(p)).collect()))]),
            "description" => d.and_then(|d| d.description.as_ref()).map_or(Value::Null, |s| text(s)),
            "examples" => match d {
                Some(d) if !d.examples.is_empty() => {
                    let l = d.examples.iter().enumerate().map(|(i, e)| {
                        let (a, b, c) = split_example(e);
                        let mut rem = vec![typed(vec![("Text", Value::string(c))])];
                        rem.extend((0..4).map(|_| typed(vec![("Text", Value::str(""))])));
                        typed(vec![("title", Value::string(example_title(i))), ("introduction", text(&a)), ("code", Value::string(b)), ("remarks", Value::array(rem))])
                    });
                    typed(vec![("example", Value::array(l.collect()))])
                }
                _ => Value::Null,
            },
            "alertset" => match d.and_then(|d| d.notes.as_ref()) {
                Some(n) => typed(vec![("alert", text(n))]),
                None => Value::Null,
            },
            "inputtypes" => types(&inputs(t), "inputType", "type"),
            "returnvalues" => types(&outputs(t), "returnValue", "type"),
            "relatedlinks" => {
                let l: Vec<String> = match d {
                    Some(d) => d.links.clone(),
                    None => t.online().into_iter().collect(),
                };
                if l.is_empty() {
                    return Some(Value::Null);
                }
                typed(vec![("navigationLink", Value::array(l.iter().map(|x| typed(vec![(if x.starts_with("http") { "uri" } else { "linkText" }, Value::str(x))])).collect()))])
            }
            "aliases" if d.is_none() => Value::string(if t.aliases.is_empty() { "None\r\n".into() } else { t.aliases.join("\r\n") + "\r\n" }),
            "remarks" if d.is_none() => Value::string(t.remarks()),
            _ => return None,
        })
    }
    fn to_str(&self) -> String {
        format!("@{{Name={}; Category={}; Synopsis={}}}", self.topic.name, self.topic.category, self.topic.synopsis())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn inputs(t: &Topic) -> Vec<String> {
    match &t.doc {
        Some(d) => d.inputs.clone(),
        None => {
            let mut v: Vec<String> = Vec::new();
            for p in t.meta.params.iter().filter(|p| p.sets.iter().any(|s| s.by_value)) {
                let n = binder::declared_type(&t.meta, p).filter(|n| n.contains('.')).map_or_else(|| p.ty.full_name(), |n| n.trim_start_matches("enum:").to_string());
                if !v.contains(&n) {
                    v.push(n);
                }
            }
            v
        }
    }
}
fn outputs(t: &Topic) -> Vec<String> {
    match &t.doc {
        Some(d) if !d.outputs.is_empty() => d.outputs.clone(),
        _ => t.meta.output.iter().map(|o| o.to_string()).collect(),
    }
}

// ---- text ----------------------------------------------------------------------------------

struct Page {
    out: String,
    width: usize,
}
impl Page {
    /// Text with an indent, wrapped after blanks.
    fn put(&mut self, ind: usize, t: &str) {
        let pad = " ".repeat(ind);
        let room = self.width.saturating_sub(1 + ind).max(20);
        for l in t.lines() {
            let mut line = String::new();
            let mut n = 0;
            for w in l.split_inclusive(' ') {
                let k = w.trim_end_matches(' ').chars().count();
                if n > 0 && n + k > room {
                    self.out.push_str(&format!("{pad}{line}\n"));
                    line.clear();
                    n = 0;
                }
                line.push_str(w);
                n += w.chars().count();
                // A word that does not fit at all is cut.
                while n > room && line.trim_end().chars().count() > room {
                    let cut: String = line.chars().take(room).collect();
                    line = line.chars().skip(room).collect();
                    n = line.chars().count();
                    self.out.push_str(&format!("{pad}{cut}\n"));
                }
            }
            self.out.push_str(&format!("{pad}{line}\n"));
        }
    }
    fn blank(&mut self, ind: usize) {
        self.out.push_str(&" ".repeat(ind));
        self.out.push('\n');
    }
    fn head(&mut self, t: &str) {
        self.out.push_str(t);
        self.out.push('\n');
    }
}

const COMMON: &str = "This cmdlet supports the common parameters: Verbose, Debug,
ErrorAction, ErrorVariable, WarningAction, WarningVariable,
OutBuffer, PipelineVariable, and OutVariable. For more information, see
about_CommonParameters (https://go.microsoft.com/fwlink/?LinkID=113216). ";

fn put_facts(p: &mut Page, ind: usize, f: &[(&'static str, String)]) {
    for (k, v) in f {
        // The label of long facts is followed by two blanks.
        p.head(&format!("{}{:<29}{v}", " ".repeat(ind), k));
    }
}

fn render(sh: &mut Shell, v: &Value) -> R<String> {
    let Some(h) = v.as_native::<HelpObj>() else { return Ok(String::new()) };
    let t = &h.topic;
    let mut p = Page { out: String::new(), width: text_width(sh) };
    p.head("NAME");
    p.put(4, &t.name);
    let detail = matches!(h.mode, Mode::Detailed | Mode::Full);
    let full = h.mode == Mode::Full;
    let Some(d) = &t.doc else {
        // Generated from metadata.
        if h.mode != Mode::Examples {
            p.blank(4);
            p.head("SYNTAX");
            for l in t.syntax(true) {
                p.put(4, &l);
                p.blank(4);
            }
        }
        if detail {
            p.blank(4);
            p.head("PARAMETERS");
            for q in t.params() {
                p.put(4, &t.head(q));
                if full {
                    p.blank(8);
                    put_facts(&mut p, 8, &t.facts(q));
                    p.blank(8);
                } else {
                    p.blank(4);
                }
            }
            if t.meta.advanced || t.meta.is_cmdlet {
                p.put(4, "<CommonParameters>");
                p.put(8, COMMON);
                p.blank(4);
            }
        }
        if full {
            for (k, l) in [("INPUTS", inputs(t)), ("OUTPUTS", outputs(t))] {
                p.blank(4);
                p.head(k);
                p.put(4, &if l.is_empty() { "None".into() } else { l.join("\n") });
                p.blank(4);
            }
            p.blank(4);
        } else {
            p.blank(0);
        }
        p.head("ALIASES");
        p.put(4, &if t.aliases.is_empty() { "None".into() } else { t.aliases.join("\n") });
        p.blank(4);
        p.blank(0);
        p.head("REMARKS");
        p.put(4, &t.remarks());
        p.blank(0);
        return Ok(p.out.strip_suffix('\n').unwrap_or(&p.out).to_string());
    };
    p.blank(4);
    p.head("SYNOPSIS");
    p.put(4, d.synopsis.as_deref().unwrap_or(""));
    p.blank(4);
    p.blank(4);
    if h.mode != Mode::Examples {
        p.head("SYNTAX");
        for l in t.syntax(true) {
            p.put(4, &l);
            p.blank(4);
        }
        p.blank(4);
        p.head("DESCRIPTION");
        p.put(4, d.description.as_deref().unwrap_or(""));
        p.blank(4);
        p.blank(0);
    }
    if h.mode == Mode::Normal {
        p.head("RELATED LINKS");
        links(&mut p, d);
        p.blank(0);
    }
    if detail {
        p.head("PARAMETERS");
        for q in t.params() {
            p.put(4, &t.head(q));
            p.put(8, &t.about(q).0);
            p.blank(8);
            if full {
                put_facts(&mut p, 8, &t.facts(q));
                p.blank(8);
            }
        }
        if t.meta.should_process {
            for n in ["-WhatIf [<SwitchParameter>]", "-Confirm [<SwitchParameter>]"] {
                p.put(4, n);
                p.blank(8);
                if full {
                    put_facts(&mut p, 8, &["Required?", "Position?", "Default value", "Accept pipeline input?", "Aliases", "Accept wildcard characters?"].map(|k| {
                        (k, match k {
                            "Position?" => "named".to_string(),
                            "Default value" | "Aliases" => String::new(),
                            _ => "false".into(),
                        })
                    }));
                    p.blank(8);
                }
            }
        }
        p.put(4, "<CommonParameters>");
        p.put(8, COMMON);
        p.blank(4);
    }
    if full {
        for (k, l) in [("INPUTS", inputs(t)), ("OUTPUTS", outputs(t))] {
            p.head(k);
            for x in &l {
                p.put(4, x);
                p.blank(4);
            }
            p.blank(4);
        }
        if let Some(n) = &d.notes {
            p.head("NOTES");
            p.blank(4);
            p.put(4, n);
            p.blank(4);
        }
    }
    if h.mode != Mode::Normal {
        for (i, e) in d.examples.iter().enumerate() {
            let (a, b, c) = split_example(e);
            p.put(4, &example_title(i));
            p.blank(4);
            p.put(4, &format!("{a}{b}"));
            p.blank(4);
            if c.is_empty() {
                p.blank(4);
            }
            p.put(4, &c);
            for _ in 0..4 {
                p.blank(4);
            }
        }
        if full {
            p.blank(4);
            p.head("RELATED LINKS");
            links(&mut p, d);
        }
    }
    if matches!(h.mode, Mode::Normal | Mode::Detailed) {
        p.head("REMARKS");
        let n = &t.name;
        p.put(4, &format!("To see the examples, type: \"Get-Help {n} -Examples\""));
        p.put(4, &format!("For more information, type: \"Get-Help {n} -Detailed\""));
        p.put(4, &format!("For technical information, type: \"Get-Help {n} -Full\""));
        if t.online().is_some() {
            p.put(4, &format!("For online help, type: \"Get-Help {n} -Online\""));
        }
    }
    Ok(p.out)
}

fn links(p: &mut Page, d: &Doc) {
    for l in &d.links {
        // Links to other topics keep the blank in front of their empty address.
        p.put(4, &if l.starts_with("http") { l.clone() } else { format!("{l} ") });
    }
}

fn render_param(sh: &mut Shell, v: &Value) -> R<String> {
    let Value::Obj(o) = v else { return Ok(String::new()) };
    let g = |k: &str| o.note(k).map_or(String::new(), |v| v.to_string_lossy());
    let maml = o.note("defaultValue").is_some();
    let mut p = Page { out: String::new(), width: text_width(sh) };
    let ty = g("parameterValue");
    p.head(&match ty.as_str() {
        "switch" => format!("-{}", g("name")),
        "SwitchParameter" => format!("-{} [<SwitchParameter>]", g("name")),
        _ => format!("-{} <{ty}>", g("name")),
    });
    if maml {
        if let Some(t) = o.note("description").and_then(|d| d.to_vec().first().cloned()) {
            let t = sh.get_member(&t, "Text")?.to_str();
            p.put(4, &t);
        }
    }
    p.blank(4);
    let mut f = vec![("Required?", g("required")), ("Position?", g("position"))];
    if maml {
        f.push(("Default value", g("defaultValue")));
    }
    f.push(("Accept pipeline input?", g("pipelineInput")));
    if !maml {
        f.push(("Parameter set name", g("parameterSetName")));
    }
    f.push(("Aliases", g("aliases")));
    if !maml {
        f.push(("Dynamic?", g("isDynamic")));
    }
    f.push(("Accept wildcard characters?", g("globbing")));
    put_facts(&mut p, 4, &f);
    p.blank(4);
    Ok(p.out)
}

// ---- finding topics --------------------------------------------------------------------------

/// Topics of the online reference that describe the language.
const ABOUT: &str = "Aliases Alias_Provider Arithmetic_Operators Arrays Assignment_Operators Automatic_Variables Break Built-in_Functions Calculated_Properties Case-Sensitivity Certificate_Provider Character_Encoding CimSession Classes Classes_Constructors Classes_Inheritance Classes_Methods Classes_Properties Command_Precedence Command_Syntax Comment_Based_Help Comments CommonParameters Comparison_Operators Continue Core_Commands Data_Files Data_Sections Debuggers Do DscLogResource Enum Environment_Provider Environment_Variables Error_Handling Eventlogs Execution_Policies Experimental_Features Feedback_Providers FileSystem_Provider For Foreach Format.ps1xml Function_Provider Functions Functions_Advanced Functions_Advanced_Methods Functions_Advanced_Parameters Functions_Argument_Completion Functions_CmdletBindingAttribute Functions_OutputTypeAttribute Group_Policy_Settings Hash_Tables Hidden History If Intrinsic_Members Job_Details Jobs Join Language_Keywords Language_Modes Line_Editing Locations Logging_Non-Windows Logging_Windows Logical_Operators Math Member-Access_Enumeration Methods Module_Manifests Modules Namespaces Numeric_Literals Object_Creation Objects Operator_Precedence Operators Output_Streams PackageManagement Parameter_Binding Parameter_Sets Parameters Parameters_Default_Values Parsing Path_Syntax Pipeline_Chain_Operators Pipelines PowerShell_Config PowerShell_Editions Preference_Variables Profiles Prompts Properties Providers PSConsoleHostReadLine PSCustomObject PSItem PSModulePath PSReadLine Quoting_Rules Redirection Ref Registry_Provider Regular_Expressions Remote Remote_Disconnected_Sessions Remote_FAQ Remote_Jobs Remote_Output Remote_Requirements Remote_Troubleshooting Remote_Variables Requires Reserved_Words Return Run_With_PowerShell Scheduled_Jobs Scopes Script_Blocks Script_Internationalization Scripts Session_Configuration_Files Session_Configurations Signing Simplified_Syntax Special_Characters Splatting Split Suspend-Job_Resume-Job Switch System_Color Tab_Expansion Telemetry Temporary_Console Thread_Jobs Throw Tools_Env_Var Trap Try_Catch_Finally Type_Accelerators Type_Conversion Type_Operators Types.ps1xml Update_Notifications Updatable_Help Using Variable_Provider Variables While Wildcards Windows_PowerShell_Compatibility Windows_RT WSMan_Provider";

fn about_url(n: &str) -> String {
    let sub = if n.eq_ignore_ascii_case("PSReadLine") { "psreadline" } else { "microsoft.powershell.core" };
    format!("https://learn.microsoft.com/powershell/module/{sub}/about/about_{}", n.to_ascii_lowercase())
}

fn topic_of(sh: &mut Shell, c: &CmdInfo, shown: Option<String>, depth: u8) -> R<Option<Rc<Topic>>> {
    let c = CmdInfo { cmd: c.cmd.clone(), alias: None };
    let Some(meta) = c.meta(sh)? else { return Ok(None) };
    let (mut doc, mut about, mut help) = (None, vec![], None);
    match &c.cmd {
        CommandRef::Function(f) => {
            help = f.help.clone().or_else(|| f.block.ast.help.clone());
            about = describe_params(&f.block.ast, &meta);
        }
        CommandRef::Script(p) => {
            let Ok(t) = rsh_core::pipeline::read_script(p) else { return Ok(None) };
            let b = sh.parse(&t, Some(p.clone()))?;
            help = b.help.clone();
            about = describe_params(&b, &meta);
        }
        _ => {}
    }
    if let Some(h) = &help {
        doc = parse_doc(h);
        // Wrappers point to the help of the command they wrap.
        if let Some(t) = doc.as_ref().and_then(|d| d.forward.clone()).filter(|_| depth < 5) {
            if let Some(c) = sh.try_resolve(&t)? {
                return topic_of(sh, &CmdInfo { cmd: c, alias: None }, None, depth + 1);
            }
        }
        doc = doc.filter(|d| !d.external);
    }
    if let Some(d) = &doc {
        for (i, p) in meta.params.iter().enumerate() {
            if let Some((_, t)) = d.params.iter().find(|x| x.0.eq_ignore_ascii_case(&p.name)) {
                about.resize_with(about.len().max(i + 1), Default::default);
                about[i].0 = t.clone();
            }
        }
    }
    let name = shown.unwrap_or_else(|| c.name().to_string());
    let mut aliases: Vec<String> = sh.all_aliases().iter().filter(|a| a.target.eq_ignore_ascii_case(&name)).map(|a| a.name.to_string()).collect();
    aliases.sort();
    let category = match c.kind() {
        "Cmdlet" => "Cmdlet",
        "ExternalScript" => "ExternalScript",
        "Filter" => "Filter",
        _ => "Function",
    };
    Ok(Some(Rc::new(Topic { name, category, module: c.module().to_string(), meta, doc, about, aliases })))
}

fn describe_params(b: &BlockAst, m: &CmdMeta) -> Vec<(String, String)> {
    let notes = param_comments(b);
    let Some(pb) = &b.params else { return vec![] };
    pb.params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let switch = m.params.iter().any(|q| q.is_switch && q.name == p.name);
            let default = match (&p.default, binder::const_default(b, i)) {
                (_, Some(v)) => v.to_string_lossy(),
                (Some(e), None) => b.src.slice(e.span).to_string(),
                (None, None) if switch => "False".into(),
                _ => String::new(),
            };
            (notes.get(i).cloned().unwrap_or_default(), default)
        })
        .collect()
}

fn get_help(cx: &mut Cx) -> R<()> {
    let name = cx.str("Name").map(|n| n.to_string()).unwrap_or_default();
    let cats: Vec<String> = cx.args.strs("Category").iter().map(|c| c.to_ascii_lowercase()).collect();
    if cx.args.has("ShowWindow") && cx.switch("ShowWindow") {
        return unsupported(cx, "help windows need the .NET desktop runtime. Use Get-Help without -ShowWindow.");
    }
    if name.is_empty() || name.eq_ignore_ascii_case("default") {
        return cx.write(Value::str(INTRO));
    }
    let mode = if cx.switch("Full") {
        Mode::Full
    } else if cx.switch("Detailed") {
        Mode::Detailed
    } else if cx.switch("Examples") {
        Mode::Examples
    } else {
        Mode::Normal
    };
    let has_cat = |c: &str| cats.is_empty() || cats.iter().any(|x| x == "all" || x.eq_ignore_ascii_case(c));
    // Topics about the language are only linked.
    if name.to_ascii_lowercase().starts_with("about") && has_cat("HelpFile") {
        let w = Wildcard::new(&name, true);
        let l: Vec<&str> = ABOUT.split(' ').filter(|n| w.is_match(&format!("about_{n}"))).collect();
        if !l.is_empty() {
            return about(cx, &l);
        }
    }
    let wild = Wildcard::has_wildcards(&name);
    let mut found: Vec<Rc<Topic>> = Vec::new();
    if !wild {
        if let Some(c) = cx.sh.try_resolve(&name)? {
            let path = matches!(c, CommandRef::Script(_)).then(|| match &c {
                CommandRef::Script(p) => p.to_string(),
                _ => String::new(),
            });
            found.extend(topic_of(cx.sh, &CmdInfo { cmd: c, alias: None }, path, 0)?);
        }
    }
    if found.is_empty() {
        // An unknown word also finds commands that contain it.
        let w = Wildcard::new(&if wild { name.clone() } else { format!("*{name}*") }, true);
        for (n, _, _) in binder::all_cmdlet_names() {
            if w.is_match(n) {
                if let Some(c) = cx.sh.builtin(&n.to_ascii_lowercase()) {
                    found.extend(topic_of(cx.sh, &CmdInfo { cmd: c, alias: None }, None, 9)?);
                }
            }
        }
        for f in cx.sh.all_functions() {
            if w.is_match(&f.name) {
                found.extend(topic_of(cx.sh, &CmdInfo { cmd: CommandRef::Function(f), alias: None }, None, 9)?);
            }
        }
        found.sort_by_key(|t| t.name.to_lowercase());
    }
    let fits = |cx: &Cx, k: &str, v: Option<&String>| {
        let l = cx.args.strs(k);
        l.is_empty() || l.iter().any(|p| v.is_some_and(|v| Wildcard::new(p, true).is_match(v)))
    };
    found.retain(|t| {
        let d = t.doc.as_ref();
        has_cat(t.category) && fits(cx, "Component", d.and_then(|d| d.component.as_ref())) && fits(cx, "Role", d.and_then(|d| d.role.as_ref())) && fits(cx, "Functionality", d.and_then(|d| d.functionality.as_ref()))
    });
    if found.is_empty() {
        if wild {
            return Ok(());
        }
        return cx.err(
            "Microsoft.PowerShell.Commands.HelpNotFoundException",
            format!("Get-Help could not find {name} in a help file in this session. To get help online, search for the help topic at https://learn.microsoft.com/powershell."),
            "HelpNotFound",
            "ResourceUnavailable",
            Value::Null,
        );
    }
    if cx.switch("Online") {
        let Some(u) = found[0].online() else {
            return cx.err("System.Management.Automation.PSInvalidOperationException", "The online version of this Help topic cannot be displayed because the Internet address (URI) of the Help topic is not specified in the command code or in the help file for the command.", "InvalidOperation", "InvalidOperation", Value::Null);
        };
        return open_url(cx, &u);
    }
    let pats = cx.args.strs("Parameter");
    if !pats.is_empty() {
        for t in &found {
            let mut any = false;
            for p in t.params() {
                if pats.iter().any(|w| Wildcard::new(w, true).is_match(&p.name)) {
                    any = true;
                    cx.write(t.param_value(p))?;
                }
            }
            if !any {
                let l = pats.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
                cx.err("System.Management.Automation.PSArgumentException", format!("No parameter matches criteria {l}."), "NoParmsFound", "InvalidArgument", Value::native(HelpObj { topic: t.clone(), mode: Mode::Normal, short: false }))?;
            }
        }
        return Ok(());
    }
    let short = found.len() > 1;
    for t in found {
        cx.write(Value::native(HelpObj { topic: t, mode, short }))?;
    }
    Ok(())
}

fn about(cx: &mut Cx, l: &[&str]) -> R<()> {
    if cx.switch("Online") {
        return open_url(cx, &about_url(l[0]));
    }
    if let [n] = l {
        return cx.write(Value::string(format!(
            "TOPIC\n    about_{n}\n\nSHORT DESCRIPTION\n    The texts of the about topics are not part of this shell. Read this one online:\n    {}\n    or type: \"Get-Help about_{n} -Online\"\n",
            about_url(n)
        )));
    }
    for n in l {
        let o = PsObject::typed("HelpInfoShort");
        o.add("Name", Value::string(format!("about_{n}")));
        o.add("Category", Value::str("HelpFile"));
        o.add("ModuleName", Value::str(""));
        o.add("Synopsis", Value::string(about_url(n)));
        cx.write(Value::Obj(Rc::new(o)))?;
    }
    Ok(())
}

const INTRO: &str = "TOPIC
    RustyShell help

SHORT DESCRIPTION
    Shows help about commands. Syntax and parameters come from the commands
    themselves, descriptions from comments in functions and scripts.

EXAMPLES
    Get-Help Get-Process              syntax of a command
    Get-Help Get-Process -Full        all parameters with their details
    Get-Help Get-Process -Parameter Id
    Get-Help Get-Process -Online      opens the online reference
    Get-Help *-Item                   lists the commands that match a pattern
    Get-Help about_*                  lists topics about the language
    Get-Command -Noun Item            finds commands by verb, noun or module
";

/// Opens an address in the default browser.
fn open_url(cx: &mut Cx, u: &str) -> R<()> {
    #[cfg(windows)]
    let r = std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", u]).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(u).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(u).spawn();
    match r {
        Ok(_) => Ok(()),
        Err(e) => cx.err("System.InvalidOperationException", format!("The address {u} could not be opened: {e}"), "InvalidOperation", "InvalidOperation", Value::str(u)),
    }
}

fn update_help(cx: &mut Cx) -> R<()> {
    cx.sh.warn("Help is generated from the commands themselves, so there are no help files to download. Use Get-Help <name> -Online for the full topic.")
}
