//! Error records and exceptions.

use crate::ast::{Source, Span};
use crate::interp::Shell;
use crate::value::{Flow, NativeObj, Value, R};
use std::cell::RefCell;
use std::rc::Rc;

pub struct Exception {
    pub ty: Rc<str>,
    pub message: RefCell<Rc<str>>,
    pub inner: Option<Value>,
    pub data: Value,
    /// Extra properties such as `ParamName` or `Response`.
    pub props: Vec<(Rc<str>, Value)>,
    /// Error id and category for the `ErrorRecord` property.
    pub record: RefCell<Option<(Rc<str>, Rc<str>)>>,
}

impl Exception {
    pub fn new(ty: &str, msg: &str) -> Self {
        Exception { ty: Rc::from(ty), message: RefCell::new(Rc::from(msg)), inner: None, data: Value::hash(crate::value::PsHash::table()), props: vec![], record: RefCell::new(None) }
    }
    /// Known base types between `ty` and `System.Exception`.
    pub fn chain(ty: &str) -> Vec<&'static str> {
        let short = ty.rsplit('.').next().unwrap_or(ty);
        let mut v: Vec<&'static str> = match short {
            "ArgumentNullException" | "ArgumentOutOfRangeException" => vec!["System.ArgumentException", "System.SystemException"],
            "PSArgumentException" => vec!["System.ArgumentException", "System.SystemException"],
            "PSArgumentNullException" => vec!["System.ArgumentNullException", "System.ArgumentException", "System.SystemException"],
            "PSArgumentOutOfRangeException" => vec!["System.ArgumentOutOfRangeException", "System.ArgumentException", "System.SystemException"],
            "FileNotFoundException" | "DirectoryNotFoundException" | "PathTooLongException" | "DriveNotFoundException" | "EndOfStreamException" => vec!["System.IO.IOException", "System.SystemException"],
            "ItemNotFoundException" => vec!["System.Management.Automation.SessionStateException", "System.Management.Automation.RuntimeException", "System.SystemException"],
            "DivideByZeroException" | "OverflowException" => vec!["System.ArithmeticException", "System.SystemException"],
            "PSInvalidCastException" => vec!["System.InvalidCastException", "System.SystemException"],
            "CommandNotFoundException" | "MethodInvocationException" | "SetValueException" | "GetValueException" | "ParameterBindingException" | "MethodException" | "ActionPreferenceStopException"
            | "PropertyNotFoundException" | "ExtendedTypeSystemException" | "ParseException" | "ScriptCallDepthException" | "SessionStateException" | "PSInvalidOperationException" => {
                vec!["System.Management.Automation.RuntimeException", "System.SystemException"]
            }
            "ArgumentTransformationMetadataException" | "ValidationMetadataException" => {
                vec!["System.Management.Automation.MetadataException", "System.Management.Automation.RuntimeException", "System.SystemException"]
            }
            "SessionStateUnauthorizedAccessException" => vec!["System.Management.Automation.SessionStateException", "System.Management.Automation.RuntimeException", "System.SystemException"],
            "ParameterBindingValidationException" | "ParameterBindingArgumentTransformationException" => {
                vec!["System.Management.Automation.ParameterBindingException", "System.Management.Automation.RuntimeException", "System.SystemException"]
            }
            "ObjectDisposedException" => vec!["System.InvalidOperationException", "System.SystemException"],
            "HttpResponseException" => vec!["System.Net.Http.HttpRequestException"],
            "Exception" => return vec![],
            "SystemException" => vec![],
            _ if crate::types::type_info(ty).is_some_and(|i| !i.base.is_empty()) => {
                let mut b = vec![];
                let mut n = ty;
                while let Some(i) = crate::types::type_info(n).filter(|i| !i.base.is_empty() && i.base != "System.Exception") {
                    b.push(i.base);
                    n = i.base;
                }
                if b.last().is_some_and(|l| l.starts_with("System.Management.") || l.ends_with("ArgumentException") || l.ends_with("InvalidOperationException")) {
                    b.push("System.SystemException");
                }
                b
            }
            _ if ty.starts_with("System.") => vec!["System.SystemException"],
            _ => vec![],
        };
        v.push("System.Exception");
        v
    }
    pub fn is_a(&self, name: &str) -> bool {
        self.ty.eq_ignore_ascii_case(name) || Self::chain(&self.ty).iter().any(|t| t.eq_ignore_ascii_case(name))
    }
}

impl NativeObj for Exception {
    fn type_name(&self) -> Rc<str> {
        self.ty.clone()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v = vec![self.ty.clone()];
        v.extend(Self::chain(&self.ty).into_iter().map(Rc::from));
        v.push(Rc::from("System.Object"));
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = self.props.iter().map(|p| p.0.clone()).filter(|p| &**p != "HResult").collect();
        if self.is_a("System.Management.Automation.RuntimeException") {
            v.extend(["ErrorRecord", "WasThrownFromThrowStatement"].map(Rc::from));
        }
        v.extend(["TargetSite", "Message", "Data", "InnerException", "HelpLink", "Source", "HResult", "StackTrace"].map(Rc::from));
        v
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetBaseException", "GetType", "ToString"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        if let Some((_, v)) = self.props.iter().find(|p| p.0.eq_ignore_ascii_case(n)) {
            return Some(v.clone());
        }
        Some(match n.to_ascii_lowercase().as_str() {
            "message" => Value::Str(self.message.borrow().clone()),
            "innerexception" => self.inner.clone().unwrap_or(Value::Null),
            "data" => self.data.clone(),
            "errorrecord" if self.is_a("System.Management.Automation.RuntimeException") => {
                let msg = self.message.borrow().clone();
                let (id, cat) = self.record.borrow().clone().unwrap_or(("RuntimeException".into(), "NotSpecified".into()));
                // A thrown text is not an error id of its own.
                let id = if id == msg { "RuntimeException".into() } else { id };
                Value::native(ErrorRecord::new("System.Management.Automation.ParentContainsErrorRecordException", &msg, &id, &cat, Value::Null))
            }
            "wasthrownfromthrowstatement" if self.is_a("System.Management.Automation.RuntimeException") => Value::Bool(self.record.borrow().as_ref().is_some_and(|r| r.0 == *self.message.borrow())),
            "hresult" => Value::Int(hresult(&self.ty)),
            "helplink" | "source" | "stacktrace" | "targetsite" => Value::Null,
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, me: &Value, n: &str, _: &[Value]) -> Option<R<Value>> {
        if n.eq_ignore_ascii_case("GetBaseException") {
            let mut cur = me.clone();
            while let Some(i) = cur.as_native::<Exception>().and_then(|e| e.inner.clone()) {
                cur = i;
            }
            return Some(Ok(cur));
        }
        None
    }
    fn to_str(&self) -> String {
        format!("{}: {}", self.ty, self.message.borrow())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Number .NET gives to exceptions of a type.
fn hresult(ty: &str) -> i32 {
    match ty.rsplit('.').next().unwrap_or(ty) {
        "ArgumentException" | "PSArgumentException" => -2147024809,
        "ArgumentNullException" | "PSArgumentNullException" | "NullReferenceException" => -2147467261,
        "ArgumentOutOfRangeException" | "PSArgumentOutOfRangeException" => -2146233086,
        "FileNotFoundException" => -2147024894,
        "DirectoryNotFoundException" => -2147024893,
        "IOException" => -2146232800,
        "PathTooLongException" => -2147024690,
        "UnauthorizedAccessException" => -2147024891,
        "FormatException" => -2146233033,
        "InvalidCastException" | "PSInvalidCastException" => -2147467262,
        "InvalidOperationException" | "PSInvalidOperationException" => -2146233079,
        "NotSupportedException" | "PSNotSupportedException" => -2146233067,
        "PlatformNotSupportedException" => -2146233031,
        "NotImplementedException" | "PSNotImplementedException" => -2147467263,
        "DivideByZeroException" => -2147352558,
        "ArithmeticException" => -2147024362,
        "OverflowException" => -2146233066,
        "KeyNotFoundException" => -2146232969,
        "TimeoutException" => -2146233083,
        "ObjectDisposedException" | "PSObjectDisposedException" => -2146232798,
        "IndexOutOfRangeException" => -2146233080,
        "Win32Exception" => -2147467259,
        "XmlException" => -2146232000,
        "OperationCanceledException" => -2146233029,
        "SecurityException" => -2146233078,
        "Exception" | "HttpRequestException" | "HttpResponseException" | "WriteErrorException" => -2146233088,
        _ => -2146233087,
    }
}

/// Where in a script something happened.
#[derive(Clone)]
pub struct Position {
    pub src: Rc<Source>,
    pub span: Span,
}

#[derive(Clone)]
pub struct ErrorRecord {
    pub exception: Value,
    pub id: Rc<str>,
    pub category: Rc<str>,
    pub activity: RefCell<Rc<str>>,
    pub reason: Rc<str>,
    pub target: Value,
    pub details: RefCell<Option<Rc<str>>>,
    pub pos: RefCell<Option<Position>>,
    /// Command that reported the error.
    pub command: RefCell<Option<Rc<str>>>,
    pub stack: RefCell<Rc<str>>,
    /// Raised by the parser: rendered with a `ParserError:` title.
    pub parse: bool,
    /// Ends the script, not just the statement (`throw`, `-ErrorAction Stop`).
    pub fatal: std::cell::Cell<bool>,
    /// See `THROWN`, `HARD` and `STOPPED`.
    pub how: std::cell::Cell<u8>,
    /// Set by `ThrowTerminatingError()`: the frame of the command that ends.
    pub leave: std::cell::Cell<usize>,
    /// Identity that survives cloning.
    pub serial: u64,
}

/// Raised by a `throw` statement.
pub const THROWN: u8 = 1;
/// Passes every statement up to the next `catch`, whatever the preference.
pub const HARD: u8 = 2;
/// A plain error that the preference `Stop` made terminating.
pub const STOPPED: u8 = 4;
/// Already carries the command that it ended.
pub const WRAPPED: u8 = 8;

impl ErrorRecord {
    pub fn is(&self, how: u8) -> bool {
        self.how.get() & how != 0
    }
    /// Ends everything up to the next `catch`.
    pub fn harden(&self, how: u8) {
        self.fatal.set(true);
        self.how.set(self.how.get() | HARD | how);
    }
    /// The error as the caller of a command sees it that was ended by an error
    /// from inside: with the name and the place of the command.
    pub fn leaving(self: Rc<Self>, name: &str, at: impl FnOnce() -> Position) -> Rc<Self> {
        if self.is(STOPPED | WRAPPED | THROWN) || self.leave.get() != 0 {
            return self;
        }
        let mut n = (*self).clone();
        let block = name.is_empty() || name.starts_with('<');
        if !block && !n.id.is_empty() && !n.id.contains(',') {
            n.id = format!("{},{}", n.id, crate::binder::class_name(name).as_deref().unwrap_or(name)).into();
        }
        n.fatal.set(false);
        n.how.set(WRAPPED);
        n.command = RefCell::new(Some(name.into()).filter(|_| !block));
        n.activity = RefCell::new(if block { "" } else { name }.into());
        n.pos = RefCell::new(Some(at()));
        Rc::new(n)
    }
    pub fn new(ty: &str, msg: impl AsRef<str>, id: &str, category: &str, target: Value) -> Self {
        Self::from_exception(Value::native(Exception::new(ty, msg.as_ref())), id, category, target)
    }
    pub fn from_exception(exception: Value, id: &str, category: &str, target: Value) -> Self {
        let tn = exception.type_name();
        if let Some(e) = exception.as_native::<Exception>() {
            e.record.borrow_mut().get_or_insert_with(|| (id.into(), category.into()));
        }
        ErrorRecord {
            reason: tn.rsplit('.').next().unwrap_or("").into(),
            exception,
            id: id.into(),
            category: category.into(),
            activity: RefCell::new("".into()),
            target,
            details: RefCell::new(None),
            pos: RefCell::new(None),
            command: RefCell::new(None),
            stack: RefCell::new("".into()),
            parse: false,
            fatal: std::cell::Cell::new(false),
            how: Default::default(),
            leave: Default::default(),
            serial: crate::pipeline::next_serial(),
        }
    }
    pub fn exception_message(&self) -> Rc<str> {
        if let Some(e) = self.exception.as_native::<Exception>() {
            return e.message.borrow().clone();
        }
        if let Value::Obj(o) = &self.exception {
            if let Some(m) = o.note("Message") {
                return m.to_str();
            }
            if let Some(e) = o.base.borrow().as_native::<Exception>() {
                return e.message.borrow().clone();
            }
        }
        self.exception.to_str()
    }
    pub fn message(&self) -> Rc<str> {
        self.details.borrow().clone().unwrap_or_else(|| self.exception_message())
    }
    pub fn category_info(&self) -> String {
        let mut t = match &self.target {
            Value::Null | Value::Empty => String::new(),
            v => shorten(&v.to_string_lossy()),
        };
        // Long names keep their start and end.
        let n = t.chars().count();
        if n > 40 {
            t = t.chars().take(19).chain(['\u{2026}']).chain(t.chars().skip(n - 19)).collect();
        }
        let tt = if self.target.is_null() { String::new() } else { self.target.type_name().rsplit('.').next().unwrap_or("").to_string() };
        // Long parts keep their first and last 19 characters.
        let short = |s: &str| {
            let n = s.chars().count();
            if n <= 40 { s.to_string() } else { s.chars().take(19).chain(std::iter::once('…')).chain(s.chars().skip(n - 19)).collect() }
        };
        format!("{}: ({}:{}) [{}], {}", self.category, short(&t), short(&tt), short(&self.activity.borrow()), self.reason)
    }
}

/// Long target names keep their two ends.
fn shorten(s: &str) -> String {
    let n = s.chars().count();
    if n <= 40 {
        return s.to_string();
    }
    let head: String = s.chars().take(19).collect();
    let tail: String = s.chars().skip(n - 19).collect();
    format!("{head}…{tail}")
}

impl NativeObj for ErrorRecord {
    fn type_name(&self) -> Rc<str> {
        "System.Management.Automation.ErrorRecord".into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Exception", "TargetObject", "CategoryInfo", "FullyQualifiedErrorId", "ErrorDetails", "InvocationInfo", "ScriptStackTrace", "PipelineIterationInfo"].map(Rc::from).to_vec()
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "exception" => self.exception.clone(),
            "targetobject" => self.target.clone(),
            "fullyqualifiederrorid" => {
                let c = self.command.borrow();
                let c = c.as_deref().unwrap_or("");
                // Errors of the language itself keep their bare id.
                let own = self.id.is_empty()
                    || self.id.contains(',')
                    || matches!(&*self.id, "RuntimeException" | "CommandNotImplemented")
                    || &*self.id == "CommandNotFoundException" && !c.eq_ignore_ascii_case("Get-Command")
                    || c.is_empty()
                    || c.starts_with('<')
                    || c.eq_ignore_ascii_case("Write-Error");
                match crate::binder::class_name(c) {
                    _ if own => Value::Str(self.id.clone()),
                    Some(t) => Value::string(format!("{},{t}", self.id)),
                    None => Value::string(format!("{},{c}", self.id)),
                }
            }
            "categoryinfo" => {
                let o = crate::value::obj(
                    "System.Management.Automation.ErrorCategoryInfo",
                    [
                        ("Category", Value::Str(self.category.clone())),
                        ("Activity", Value::Str(self.activity.borrow().clone())),
                        ("Reason", Value::Str(self.reason.clone())),
                        ("TargetName", Value::Str(self.target.to_str())),
                        ("TargetType", Value::Str(if self.target.is_null() { "".into() } else { self.target.type_name().rsplit('.').next().unwrap().into() })),
                    ],
                );
                if let Value::Obj(x) = &o {
                    x.members.borrow_mut().set("ToString".into(), crate::value::Member::Note(Value::string(self.category_info())));
                }
                o
            }
            "errordetails" => match &*self.details.borrow() {
                Some(d) => crate::value::obj("System.Management.Automation.ErrorDetails", [("Message", Value::Str(d.clone())), ("RecommendedAction", Value::str(""))]),
                None => Value::Null,
            },
            "invocationinfo" => match &*self.pos.borrow() {
                Some(p) => invocation_info(p, self.command.borrow().clone()),
                None => Value::Null,
            },
            "scriptstacktrace" => Value::Str(self.stack.borrow().clone()),
            "pipelineiterationinfo" => Value::array(vec![]),
            _ => return None,
        })
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        if n.eq_ignore_ascii_case("ErrorDetails") {
            *self.details.borrow_mut() = if v.is_null() { None } else { Some(v.to_str()) };
            return Some(Ok(()));
        }
        None
    }
    fn to_str(&self) -> String {
        self.message().to_string()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The command an error came from.
fn command_named(n: &str) -> Value {
    let (ty, kind) = if crate::binder::class_name(n).is_some() { ("CmdletInfo", "Cmdlet") } else { ("FunctionInfo", "Function") };
    let v = crate::value::obj(&format!("System.Management.Automation.{ty}"), [("Name", Value::str(n)), ("CommandType", crate::types::enum_value("System.Management.Automation.CommandTypes", kind))]);
    if let Value::Obj(o) = &v {
        o.members.borrow_mut().set("ToString".into(), crate::value::Member::Note(Value::str(n)));
    }
    v
}

pub fn invocation_info(p: &Position, cmd: Option<Rc<str>>) -> Value {
    let (line, col) = p.src.line_col(p.span.0);
    let text = p.src.line_text(line);
    let whole = {
        let end = p.src.text[p.span.0 as usize..].find('\n').map_or("", |i| if p.src.text[..p.span.0 as usize + i].ends_with('\r') { "\r\n" } else { "\n" });
        format!("{text}{end}")
    };
    // The name as it was typed.
    let typed = p.src.slice(p.span).split(|c: char| c.is_whitespace() || c == ';' || c == '|').next().unwrap_or("");
    let called = match &cmd {
        Some(c) if !typed.is_empty() && !typed.eq_ignore_ascii_case(c) && (matches!(typed, "&" | ".") || crate::session::builtin_alias(typed).is_some_and(|t| t.eq_ignore_ascii_case(c))) => Some(Rc::from(typed)),
        c => c.clone(),
    };
    let file: Rc<str> = p.src.file.clone().unwrap_or_else(|| "".into());
    let root = std::path::Path::new(&*file).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let at = if file.is_empty() { "line".to_string() } else { file.to_string() };
    crate::value::obj(
        "System.Management.Automation.InvocationInfo",
        [
            ("MyCommand", cmd.as_deref().map_or(Value::Null, command_named)),
            ("ScriptLineNumber", Value::Int(line as i32)),
            ("OffsetInLine", Value::Int(col as i32)),
            ("ScriptName", Value::Str(file)),
            ("Line", Value::string(whole)),
            ("Statement", Value::str(p.src.slice(p.span))),
            ("PositionMessage", Value::string(format!("At {at}:{line} char:{col}\n+ {}\n+ {}{}", text.trim_start(), " ".repeat((col - 1).saturating_sub(text.len() - text.trim_start().len())), "~".repeat((p.span.1 - p.span.0).max(1) as usize)))),
            ("PSScriptRoot", Value::string(root.clone())),
            ("PSCommandPath", Value::opt_str(p.src.file.clone())),
            ("InvocationName", Value::opt_str(called)),
        ],
    )
}

/// Shorthand for raising a terminating error.
/// The exception with `inner` as its cause.
pub fn caused(ty: &str, msg: &str, inner: Option<Value>) -> Value {
    let mut e = Exception::new(ty, msg);
    e.inner = inner;
    Value::native(e)
}

/// The cause of an exception.
pub fn inner_of(v: &Value) -> Option<Value> {
    match v {
        Value::Native(n) => n.get("InnerException"),
        Value::Obj(o) => o.base.borrow().as_native::<Exception>().and_then(|e| e.inner.clone()),
        _ => None,
    }
    .filter(|v| !v.is_null())
}

/// Conversion failures are runtime errors caused by an invalid cast, which in
/// turn names the parse or range problem.
pub fn throw_cast<T>(msg: &str, why: &str, id: &str) -> R<T> {
    let root = if why.contains("correct format") || why.contains("not recognized") || why.contains("exactly one character") || why.contains("was specified") {
        Some("System.FormatException")
    } else if why.contains("regular expression") || why.contains("at offset") {
        Some("System.Text.RegularExpressions.RegexParseException")
    } else if why.contains("too large or too small") {
        Some("System.OverflowException")
    } else if why.contains("valid enumerator name") {
        Some(RUNTIME)
    } else {
        None
    };
    let cast = caused(CAST, msg, root.map(|t| Value::native(Exception::new(t, why))));
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(caused(RUNTIME, msg, Some(cast)), id, "InvalidArgument", Value::Null))))
}
const RUNTIME: &str = "System.Management.Automation.RuntimeException";
const CAST: &str = "System.Management.Automation.PSInvalidCastException";

/// Cause to attach when a conversion failure is reported by something else.
pub fn cast_cause(e: &ErrorRecord) -> Option<Value> {
    inner_of(&e.exception).or_else(|| Some(e.exception.clone()))
}

pub fn throw<T>(ty: &str, msg: impl AsRef<str>, id: &str, category: &str, target: Value) -> R<T> {
    Err(Flow::Throw(Rc::new(ErrorRecord::new(ty, msg, id, category, target))))
}
pub fn runtime<T>(msg: impl AsRef<str>, id: &str) -> R<T> {
    throw("System.Management.Automation.RuntimeException", msg, id, "InvalidOperation", Value::Null)
}
pub fn invalid_arg<T>(msg: impl AsRef<str>) -> R<T> {
    throw("System.ArgumentException", msg, "ArgumentException", "InvalidArgument", Value::Null)
}

/// Maps an I/O error to the exception .NET would raise.
pub fn io_error(e: &std::io::Error, path: &str) -> ErrorRecord {
    use std::io::ErrorKind::*;
    let (ty, msg, id, cat) = match e.kind() {
        NotFound => ("System.IO.FileNotFoundException", format!("Could not find file '{path}'."), "FileNotFound", "ObjectNotFound"),
        PermissionDenied => ("System.UnauthorizedAccessException", format!("Access to the path '{path}' is denied."), "UnauthorizedAccess", "PermissionDenied"),
        AlreadyExists => ("System.IO.IOException", format!("The file '{path}' already exists."), "IOException", "ResourceExists"),
        _ if e.raw_os_error() == Some(32) => ("System.IO.IOException", format!("The process cannot access the file '{path}' because it is being used by another process."), "IOException", "ResourceBusy"),
        _ => ("System.IO.IOException", format!("{} : '{path}'.", crate::provider::filesystem::os_text(e)), "IOException", "WriteError"),
    };
    ErrorRecord::new(ty, msg, id, cat, Value::str(path))
}
pub fn io<T>(r: std::io::Result<T>, path: &str) -> R<T> {
    r.map_err(|e| Flow::Throw(Rc::new(io_error(&e, path))))
}
