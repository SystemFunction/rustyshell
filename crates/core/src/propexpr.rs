//! Property expressions: names, wildcards, script blocks and calculated
//! properties (`@{ Name = 'x'; Expression = { ... } }`).

use crate::error::throw;
use crate::format::{Align, SelGet, Selector};
use crate::interp::Shell;
use crate::script::ScriptBlock;
use crate::text::Wildcard;
use crate::value::*;
use std::rc::Rc;

#[derive(Clone)]
pub enum PropKind {
    Name(Rc<str>),
    Wild(Rc<Wildcard>),
    Block(Rc<ScriptBlock>),
}

#[derive(Clone)]
pub struct PropExpr {
    pub label: Rc<str>,
    pub kind: PropKind,
    pub descending: Option<bool>,
    pub format: Option<Rc<str>>,
    pub width: usize,
    pub align: Align,
}

impl PropExpr {
    pub fn name(n: &str) -> PropExpr {
        PropExpr { label: n.into(), kind: PropKind::Name(n.into()), descending: None, format: None, width: 0, align: Align::Auto }
    }

    pub fn parse(sh: &mut Shell, v: &Value) -> R<PropExpr> {
        Ok(match v {
            Value::Block(b) => PropExpr { label: b.text().into(), kind: PropKind::Block(b.clone()), ..Self::name("") },
            Value::Hash(h) => {
                let mut p = Self::name("");
                let mut labelled = false;
                let mut has_expr = false;
                for (k, x) in h.entries() {
                    let k = k.to_string_lossy().to_ascii_lowercase();
                    // Unambiguous prefixes are enough.
                    let is = |n: &str| !k.is_empty() && n.starts_with(&k);
                    if is("name") || is("label") {
                        p.label = x.to_str();
                        labelled = true;
                    } else if is("expression") {
                        has_expr = true;
                        p.kind = match &x {
                            Value::Block(b) => PropKind::Block(b.clone()),
                            x => PropKind::Name(x.to_str()),
                        };
                        if !labelled {
                            p.label = match &x {
                                Value::Block(b) => b.text().into(),
                                x => x.to_str(),
                            };
                        }
                    } else if is("descending") {
                        p.descending = Some(sh_true(&x));
                    } else if is("ascending") && !(k == "a" && matches!(x, Value::Str(_))) {
                        p.descending = Some(!sh_true(&x));
                    } else if is("formatstring") {
                        p.format = Some(x.to_str());
                    } else if is("width") {
                        p.width = x.as_i64().unwrap_or(0).max(0) as usize;
                    } else if is("alignment") {
                        p.align = match x.to_str().to_ascii_lowercase().chars().next() {
                            Some('r') => Align::Right,
                            Some('c') => Align::Center,
                            _ => Align::Left,
                        };
                    } else if !is("depth") {
                        return throw("System.NotSupportedException", format!("The {k} key is not valid."), "DictionaryKeyIllegal", "InvalidArgument", Value::Null);
                    }
                }
                if !has_expr {
                    let n = p.label.clone();
                    p.kind = PropKind::Name(n);
                }
                p
            }
            v => {
                let n = sh.to_str(v)?;
                if Wildcard::has_wildcards(&n) {
                    PropExpr { kind: PropKind::Wild(Rc::new(Wildcard::new(&n, true))), ..Self::name(&n) }
                } else {
                    Self::name(&n)
                }
            }
        })
    }

    pub fn parse_all(sh: &mut Shell, v: &[Value]) -> R<Vec<PropExpr>> {
        v.iter().map(|x| Self::parse(sh, x)).collect()
    }

    /// Value for one object; `None` if a named property does not exist.
    pub fn eval(&self, sh: &mut Shell, v: &Value) -> R<Option<Value>> {
        match &self.kind {
            PropKind::Name(n) => sh.try_member(v, n),
            PropKind::Block(b) => sh.call_block_with(b, Some(v.clone()), &[]).map(Some),
            PropKind::Wild(w) => {
                for n in sh.prop_names(v)? {
                    if w.is_match(&n) {
                        return sh.try_member(v, &n);
                    }
                }
                Ok(None)
            }
        }
    }

    /// Replaces a wildcard by the matching properties of `v`.
    pub fn expand(&self, sh: &mut Shell, v: &Value) -> R<Vec<PropExpr>> {
        match &self.kind {
            PropKind::Wild(w) => {
                // The keys of a hashtable come before its properties.
                if let Value::Hash(h) = v.unwrap_base() {
                    if matches!(h.kind, HashKind::Hashtable | HashKind::OrderedTable) {
                        let keys: Vec<Rc<str>> = h.entries().into_iter().map(|(k, _)| Rc::from(k.to_string_lossy())).filter(|k: &Rc<str>| w.is_match(k)).collect();
                        if !keys.is_empty() {
                            return Ok(keys.iter().map(|n| PropExpr { descending: self.descending, ..Self::name(n) }).collect());
                        }
                    }
                }
                let mut names = if crate::members::type_first(v) { sh.type_props(v, w) } else { sh.prop_sets(v).into_iter().filter(|s| w.is_match(&s.0)).flat_map(|s| s.1.to_vec()).collect() };
                let all = sh.prop_names(v)?;
                let added = all.iter().take(crate::members::added_props(v)).filter(|n| w.is_match(n)).cloned();
                names.splice(..0, added);
                names.extend(all.into_iter().filter(|n| w.is_match(n)));
                let mut seen: Vec<Rc<str>> = Vec::with_capacity(names.len());
                for n in names {
                    if !seen.iter().any(|x| eq_ci(x, &n)) {
                        seen.push(n);
                    }
                }
                Ok(seen.into_iter().map(|n| PropExpr { descending: self.descending, ..Self::name(&n) }).collect())
            }
            PropKind::Name(n) if !sh.state.type_data.is_empty() => match sh.prop_sets(v).into_iter().find(|s| eq_ci(&s.0, n)) {
                Some((_, p)) => Ok(p.iter().map(|n| PropExpr { descending: self.descending, ..Self::name(n) }).collect()),
                None => Ok(vec![self.clone()]),
            },
            _ => Ok(vec![self.clone()]),
        }
    }

    pub fn selector(&self) -> Selector {
        Selector {
            label: self.label.clone(),
            get: match &self.kind {
                PropKind::Block(b) => SelGet::Block(b.clone()),
                PropKind::Name(n) => SelGet::Name(n.clone()),
                PropKind::Wild(_) => SelGet::Name(self.label.clone()),
            },
            width: self.width,
            align: self.align,
            format: self.format.clone(),
        }
    }
}

fn sh_true(v: &Value) -> bool {
    v.truthy()
}
