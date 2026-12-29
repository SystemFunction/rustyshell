//! The few internal members of PowerShell that well-known script modules
//! reach through reflection, above all to move a script block into another
//! session state.

use crate::dotnet::names;
use crate::error::throw;
use crate::interp::*;
use crate::module::Module;
use crate::shellobj::SessionState;
use crate::value::*;
use std::rc::Rc;

/// Where script blocks are at home: a module, the scope of a closure, or the
/// code outside of modules.
pub struct Internal {
    module: Option<Rc<Module>>,
    scope: Option<ScopeRef>,
}

impl NativeObj for Internal {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.SessionStateInternal".into()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `SessionState.Internal`
    Internal,
    /// `ScriptBlock.SessionStateInternal`
    Block,
    /// `ScriptBlock.SessionState`
    BlockState,
    /// `SessionStateInternal.Module`
    Module,
    /// `EngineIntrinsics._context` and `Cmdlet.Context`
    Context,
}

const MEMBERS: [(&str, &str, bool, Kind); 6] = [
    ("System.Management.Automation.SessionState", "Internal", false, Kind::Internal),
    ("System.Management.Automation.ScriptBlock", "SessionStateInternal", false, Kind::Block),
    ("System.Management.Automation.ScriptBlock", "SessionState", false, Kind::BlockState),
    ("System.Management.Automation.SessionStateInternal", "Module", false, Kind::Module),
    ("System.Management.Automation.EngineIntrinsics", "_context", true, Kind::Context),
    ("System.Management.Automation.Cmdlet", "Context", false, Kind::Context),
];

/// `[type].GetProperty(name, flags)` or `GetField` for one of these members.
pub fn member(ty: &str, name: &str, field: bool) -> Option<Value> {
    let m = MEMBERS.iter().find(|m| m.0 == ty && m.1 == name && m.2 == field)?;
    Some(Value::native(Member(m)))
}

struct Member(&'static (&'static str, &'static str, bool, Kind));

impl Member {
    fn read(&self, sh: &mut Shell, o: &Value) -> Option<Value> {
        let made = |module: Option<Rc<Module>>, scope| Value::native(Internal { module, scope });
        Some(match (self.0 .3, o.unwrap_base()) {
            (Kind::Internal, v) => made(v.as_native::<SessionState>()?.0.clone(), None),
            (Kind::Block, Value::Block(b)) => {
                let (m, s) = (b.module.borrow().clone(), b.bound.borrow().clone());
                let own = matches!((&m, &s), (Some(m), Some(s)) if Rc::ptr_eq(&m.scope, s));
                made(m, s.filter(|_| !own))
            }
            (Kind::BlockState, Value::Block(b)) => Value::native(SessionState(b.module.borrow().clone())),
            (Kind::Module, v) => v.as_native::<Internal>()?.module.clone().map_or(Value::Null, |m| Value::native(crate::members::ModuleObj(m))),
            (Kind::Context, _) => Value::native(crate::shellobj::ExecContext(sh.current_module())),
            _ => return None,
        })
    }
    fn write(&self, o: &Value, v: &Value) -> Option<()> {
        match (self.0 .3, o.unwrap_base()) {
            (Kind::Block | Kind::BlockState, Value::Block(b)) => {
                let (m, s) = match (v.as_native::<Internal>(), v.as_native::<SessionState>()) {
                    (Some(i), _) => (i.module.clone(), i.scope.clone()),
                    (_, Some(s)) => (s.0.clone(), None),
                    _ => return None,
                };
                *b.bound.borrow_mut() = s.or_else(|| m.as_ref().map(|m| m.scope.clone()));
                *b.module.borrow_mut() = m;
                b.free.set(false);
            }
            (Kind::Context, _) => {}
            _ => return None,
        }
        Some(())
    }
}

impl NativeObj for Member {
    fn type_name(&self) -> Rc<str> {
        if self.0 .2 { "System.Reflection.RtFieldInfo" } else { "System.Reflection.RuntimePropertyInfo" }.into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        names(&["Name", "CanRead", "CanWrite"])
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "name" => Value::str(self.0 .1),
            "canread" => Value::Bool(true),
            "canwrite" => Value::Bool(self.0 .3 == Kind::Block),
            _ => return None,
        })
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let done = match (n.to_ascii_lowercase().as_str(), a.len()) {
            ("getvalue", 1..=5) => self.read(sh, &a[0]),
            ("setvalue", 2..=6) => self.write(&a[0], &a[1]).map(|()| Value::Empty),
            _ => return None,
        };
        Some(done.map_or_else(|| throw("System.Reflection.TargetException", "Object does not match target type.", "TargetException", "NotSpecified", Value::Null), Ok))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `[scriptblock].GetConstructor(...)`: makes a block from its syntax tree.
pub struct BlockMaker;

impl NativeObj for BlockMaker {
    fn type_name(&self) -> Rc<str> {
        "System.Reflection.RuntimeConstructorInfo".into()
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        if !n.eq_ignore_ascii_case("Invoke") {
            return None;
        }
        let ast = a.first()?.to_vec().into_iter().next()?;
        Some(sh.call_member(&ast, "GetScriptBlock", &[]))
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// An object standing for a cmdlet class such as
/// `Microsoft.PowerShell.Commands.GetDateCommand`.
pub fn cmdlet_object(ty: &str) -> Option<Value> {
    crate::binder::cmdlet_class(ty).map(|n| obj(&n, []))
}

// ---- providers as objects ------------------------------------------------------

/// `$ExecutionContext.InvokeProvider` and its parts, `SessionState.Drive` and
/// `SessionState.Provider`. The calls are handed to the commands.
pub struct Provider {
    of: Option<Rc<Module>>,
    part: &'static str,
}

const PARTS: [(&str, &[&str]); 7] = [
    ("Item", &["Clear", "Copy", "Exists", "Get", "Invoke", "IsContainer", "Move", "New", "Remove", "Rename", "Set"]),
    ("ChildItem", &["Get", "GetNames", "HasChild"]),
    ("Content", &["Clear"]),
    ("Property", &["Clear", "Copy", "Get", "Move", "New", "Remove", "Rename", "Set"]),
    ("SecurityDescriptor", &["Get", "Set"]),
    ("Drive", &["Get", "GetAll", "GetAllAtScope", "GetAllForProvider", "GetAtScope", "New", "Remove"]),
    ("Provider", &["Get", "GetAll", "GetOne"]),
];

impl Provider {
    pub fn new(of: Option<Rc<Module>>, part: &'static str) -> Value {
        Value::native(Provider { of, part })
    }

    /// Runs a command and gives what it wrote; errors end the call.
    fn run(&self, sh: &mut Shell, cmd: &str, args: &[(&str, &Value)], on: &[(&str, bool)]) -> R<Vec<Value>> {
        let mut p: Vec<(&str, Value)> = args.iter().filter(|a| !a.1.is_null()).map(|a| (a.0, a.1.clone())).collect();
        p.extend(on.iter().filter(|a| a.1).map(|a| (a.0, Value::Bool(true))));
        p.push(("ErrorAction", Value::str("Stop")));
        sh.call_command(&format!("Microsoft.PowerShell.Management\\{cmd}"), &p, None)
    }
}

impl NativeObj for Provider {
    fn type_name(&self) -> Rc<str> {
        match self.part {
            "" => "System.Management.Automation.ProviderIntrinsics".into(),
            "Drive" => "System.Management.Automation.DriveManagementIntrinsics".into(),
            "Provider" => "System.Management.Automation.CmdletProviderManagementIntrinsics".into(),
            p => format!("System.Management.Automation.{p}CmdletProviderIntrinsics").into(),
        }
    }
    fn props(&self) -> Vec<Rc<str>> {
        match self.part {
            "" => PARTS[..5].iter().map(|p| p.0.into()).collect(),
            "Drive" => names(&["Current"]),
            _ => vec![],
        }
    }
    fn get(&self, n: &str) -> Option<Value> {
        let p = PARTS[..5].iter().find(|p| self.part.is_empty() && p.0.eq_ignore_ascii_case(n))?;
        Some(Provider::new(self.of.clone(), p.0))
    }
    fn methods(&self) -> &'static [&'static str] {
        PARTS.iter().find(|p| p.0 == self.part).map_or(&[], |p| p.1)
    }
    fn call(&self, sh: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let current = self.part == "Drive" && n.eq_ignore_ascii_case("get_Current");
        if !current && !self.methods().iter().any(|m| m.eq_ignore_ascii_case(n)) {
            return None;
        }
        let home = sh.home(self.of.as_ref());
        let old = std::mem::replace(&mut sh.scope, home);
        let r = self.invoke(sh, &n.to_ascii_lowercase(), a);
        sh.scope = old;
        Some(match r {
            Err(Flow::Throw(e)) => Err(crate::members::invocation_error(&e, n, a.len())),
            r => r,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Provider {
    fn invoke(&self, sh: &mut Shell, n: &str, a: &[Value]) -> R<Value> {
        let null = Value::Null;
        let x = |i: usize| a.get(i).unwrap_or(&null);
        let yes = |i: usize| a.get(i).is_some_and(|v| v.truthy());
        // The path, literal if the last argument of the long form says so.
        let path = |literal: usize| (if yes(literal) { "LiteralPath" } else { "Path" }, x(0));
        let list = |v: Vec<Value>| Value::list(ArrKind::List, crate::types::Ty::PSObject, v);
        let first = |v: Vec<Value>| v.into_iter().next().unwrap_or(Value::Null);
        Ok(match (self.part, n) {
            ("Item", "exists") => first(self.run(sh, "Test-Path", &[path(2)], &[])?),
            ("Item", "iscontainer") => first(self.run(sh, "Test-Path", &[path(9), ("PathType", &Value::str("Container"))], &[])?),
            ("Item", "get") => list(self.run(sh, "Get-Item", &[path(2)], &[("Force", yes(1))])?),
            ("Item", "set") => list(self.run(sh, "Set-Item", &[path(3), ("Value", x(1))], &[("Force", yes(2)), ("PassThru", true)])?),
            ("Item", "clear") => list(self.run(sh, "Clear-Item", &[path(2)], &[("Force", yes(1))])?),
            ("Item", "copy") => list(self.run(sh, "Copy-Item", &[path(5), ("Destination", x(1))], &[("Recurse", yes(2)), ("Force", yes(4)), ("PassThru", true)])?),
            ("Item", "move") => list(self.run(sh, "Move-Item", &[path(3), ("Destination", x(1))], &[("Force", yes(2)), ("PassThru", true)])?),
            ("Item", "rename") => list(self.run(sh, "Rename-Item", &[path(9), ("NewName", x(1))], &[("Force", yes(2)), ("PassThru", true)])?),
            ("Item", "remove") => {
                self.run(sh, "Remove-Item", &[path(3)], &[("Recurse", yes(1)), ("Force", yes(2))])?;
                Value::Empty
            }
            ("Item", "invoke") => {
                self.run(sh, "Invoke-Item", &[path(1)], &[])?;
                Value::Empty
            }
            ("Item", "new") => {
                let name = Some(x(1)).filter(|v| !v.to_str().is_empty()).unwrap_or(&null);
                let kind = Some(x(2)).filter(|v| !v.to_str().is_empty()).unwrap_or(&null);
                list(self.run(sh, "New-Item", &[("Path", x(0)), ("Name", name), ("ItemType", kind), ("Value", x(3))], &[("Force", yes(4))])?)
            }
            ("ChildItem", "haschild") => Value::Bool(!self.run(sh, "Get-ChildItem", &[path(2)], &[("Force", yes(1))])?.is_empty()),
            ("ChildItem", "get") => {
                let long = a.len() == 5;
                let depth = if long { x(2) } else { &null };
                let k = usize::from(long);
                list(self.run(sh, "Get-ChildItem", &[path(3 + k), ("Depth", depth)], &[("Recurse", yes(1)), ("Force", yes(2 + k))])?)
            }
            ("ChildItem", "getnames") => list(self.run(sh, "Get-ChildItem", &[path(4)], &[("Name", true), ("Recurse", yes(2)), ("Force", yes(3))])?),
            ("Content", "clear") => {
                self.run(sh, "Clear-Content", &[path(2)], &[("Force", yes(1))])?;
                Value::Empty
            }
            ("Property", "get") => list(self.run(sh, "Get-ItemProperty", &[path(2), ("Name", x(1))], &[])?),
            ("Property", "set") => list(self.run(sh, "Set-ItemProperty", &[path(3), ("InputObject", x(1))], &[("Force", yes(2)), ("PassThru", true)])?),
            ("Property", "clear") => list(self.run(sh, "Clear-ItemProperty", &[path(3), ("Name", x(1))], &[("Force", yes(2))])?),
            ("Property", "new") => list(self.run(sh, "New-ItemProperty", &[path(5), ("Name", x(1)), ("PropertyType", x(2)), ("Value", x(3))], &[("Force", yes(4))])?),
            ("Property", "remove") => {
                self.run(sh, "Remove-ItemProperty", &[path(3), ("Name", x(1))], &[("Force", yes(2))])?;
                Value::Empty
            }
            ("Property", "rename") => list(self.run(sh, "Rename-ItemProperty", &[path(4), ("Name", x(1)), ("NewName", x(2))], &[("Force", yes(3)), ("PassThru", true)])?),
            ("Property", op @ ("copy" | "move")) => {
                let cmd = if op == "copy" { "Copy-ItemProperty" } else { "Move-ItemProperty" };
                list(self.run(sh, cmd, &[path(5), ("Name", x(1)), ("Destination", x(2))], &[("Force", yes(4)), ("PassThru", true)])?)
            }
            ("Drive", "get_current") => first(self.run(sh, "Get-Location", &[], &[])?.into_iter().map(|l| sh.get_member(&l, "Drive")).collect::<R<_>>()?),
            ("Drive", "get") => first(self.run(sh, "Get-PSDrive", &[("LiteralName", x(0))], &[])?),
            ("Drive", "getatscope") => first(self.run(sh, "Get-PSDrive", &[("LiteralName", x(0)), ("Scope", x(1))], &[])?),
            ("Drive", "getall") => list(self.run(sh, "Get-PSDrive", &[], &[])?),
            ("Drive", "getallatscope") => list(self.run(sh, "Get-PSDrive", &[("Scope", x(0))], &[])?),
            ("Drive", "getallforprovider") => list(self.run(sh, "Get-PSDrive", &[("PSProvider", x(0))], &[])?),
            ("Drive", "remove") => {
                self.run(sh, "Remove-PSDrive", &[("LiteralName", x(0)), ("Scope", x(2))], &[("Force", yes(1))])?;
                Value::Empty
            }
            ("Drive", "new") => {
                let of = |sh: &mut Shell, p: &str| sh.get_member(x(0), p);
                let (name, prov, root, about) = (of(sh, "Name")?, of(sh, "Provider")?, of(sh, "Root")?, of(sh, "Description")?);
                let prov = sh.get_member(&prov, "Name")?;
                first(self.run(sh, "New-PSDrive", &[("Name", &name), ("PSProvider", &prov), ("Root", &root), ("Description", &about), ("Scope", x(1))], &[])?)
            }
            ("Provider", "getone") => first(self.run(sh, "Get-PSProvider", &[("PSProvider", x(0))], &[])?),
            ("Provider", "get") => list(self.run(sh, "Get-PSProvider", &[("PSProvider", x(0))], &[])?),
            ("Provider", "getall") => list(self.run(sh, "Get-PSProvider", &[], &[])?),
            ("SecurityDescriptor", "get") => list(sh.call_command("Microsoft.PowerShell.Security\\Get-Acl", &[("Path", x(0).clone()), ("ErrorAction", Value::str("Stop"))], None)?),
            _ => return crate::members::no_overload(n, a.len()),
        })
    }
}
