//! Script blocks, switch parameters and other small language objects.

use crate::ast::{BlockAst, Source};
use crate::interp::ScopeRef;
use crate::types::Ty;
use crate::value::{NativeObj, Value};
use std::cell::RefCell;
use std::rc::Rc;

pub struct ScriptBlock {
    pub ast: Rc<BlockAst>,
    /// Scope the block is bound to: set for closures and module members.
    pub bound: RefCell<Option<ScopeRef>>,
    pub module: RefCell<Option<Rc<crate::module::Module>>>,
    /// Made from text: runs wherever it is called from.
    pub free: std::cell::Cell<bool>,
    /// `filter` bodies run as a process block.
    pub filter: bool,
    /// Attributes such as `$this` captured for property scripts.
    pub this: RefCell<Option<Value>>,
    /// The delegate type after `[Func[int]] { ... }`.
    pub delegate: Option<Rc<Ty>>,
}

/// Whether script blocks convert to this type.
pub fn is_delegate(t: &Ty) -> bool {
    let n = match t {
        Ty::Named(n) | Ty::Generic(n, _) => n,
        _ => return false,
    };
    matches!(&**n, "System.Action" | "System.Func" | "System.Predicate" | "System.Comparison" | "System.Converter" | "System.EventHandler" | "System.Delegate" | "System.MulticastDelegate" | "System.Threading.ThreadStart" | "System.Threading.ParameterizedThreadStart" | "System.Threading.TimerCallback" | "System.Threading.WaitCallback" | "System.Text.RegularExpressions.MatchEvaluator")
}

impl ScriptBlock {
    pub fn new(ast: Rc<BlockAst>) -> Rc<Self> {
        Rc::new(ScriptBlock { ast, bound: RefCell::new(None), module: RefCell::new(None), free: std::cell::Cell::new(true), filter: false, this: RefCell::new(None), delegate: None })
    }
    /// Source text without the surrounding braces.
    pub fn text(&self) -> &str {
        let t = self.ast.src.slice(self.ast.span);
        t.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(t)
    }
    pub fn source(&self) -> &Rc<Source> {
        &self.ast.src
    }
}

/// `[switch]` value.
pub struct SwitchParam(pub bool);

impl NativeObj for SwitchParam {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.SwitchParameter".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        vec!["IsPresent".into()]
    }
    fn methods(&self) -> &'static [&'static str] {
        &["ToBool"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        n.eq_ignore_ascii_case("IsPresent").then_some(Value::Bool(self.0))
    }
    fn call(&self, _: &mut crate::interp::Shell, _: &Value, n: &str, _: &[Value]) -> Option<crate::value::R<Value>> {
        n.eq_ignore_ascii_case("ToBool").then_some(Ok(Value::Bool(self.0)))
    }
    fn to_str(&self) -> String {
        if self.0 { "True" } else { "False" }.into()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
