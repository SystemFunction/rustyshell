//! Type names, `[type]` resolution and value conversion.

use crate::ast::{BlockAst, Expr, Source};
use crate::culture::invariant;
use crate::error::{throw, ErrorRecord, Exception};
use crate::interp::Shell;
use crate::num;
use crate::script::SwitchParam;
use crate::value::*;
use num_traits::ToPrimitive;
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone)]
pub enum Ty {
    Object,
    PSObject,
    Bool,
    Char,
    Byte,
    SByte,
    Short,
    UShort,
    Int,
    UInt,
    Long,
    ULong,
    Single,
    Double,
    Decimal,
    BigInt,
    String,
    DateTime,
    TimeSpan,
    Guid,
    Type,
    Switch,
    ScriptBlock,
    Hashtable,
    Ordered,
    ArrayList,
    Void,
    Array(Rc<Ty>),
    List(Rc<Ty>),
    Dictionary(Rc<(Ty, Ty)>),
    Nullable(Rc<Ty>),
    Enum(Rc<EnumDef>),
    Class(Rc<ClassDef>),
    /// Generic instantiation of a host type, e.g. `HashSet[string]`.
    Generic(Rc<str>, Rc<Vec<Ty>>),
    /// Any other known type, by full name.
    Named(Rc<str>),
}

impl PartialEq for Ty {
    fn eq(&self, o: &Ty) -> bool {
        self.full_name() == o.full_name()
    }
}

#[derive(Clone)]
pub struct EnumDef {
    pub name: Rc<str>,
    pub flags: bool,
    pub members: Vec<(Rc<str>, i64)>,
    /// Number type behind the values; `int` unless stated.
    pub underlying: Ty,
}

impl EnumDef {
    /// The value as a number of the type behind the enum.
    pub fn number(&self, v: i64) -> Value {
        match self.underlying {
            Ty::Long => Value::Long(v),
            Ty::ULong => Value::ULong(v as u64),
            Ty::UInt => Value::UInt(v as u32),
            Ty::Byte => Value::Byte(v as u8),
            Ty::SByte => Value::SByte(v as i8),
            Ty::Short => Value::Short(v as i16),
            Ty::UShort => Value::UShort(v as u16),
            _ => Value::int(v),
        }
    }
    /// Cuts the result of a bit operation to the size of the type.
    pub fn fit(&self, v: i64) -> i64 {
        match self.underlying {
            Ty::UInt => v as u32 as i64,
            Ty::Byte => v as u8 as i64,
            Ty::SByte => v as i8 as i64,
            Ty::Short => v as i16 as i64,
            Ty::UShort => v as u16 as i64,
            Ty::Int => v as i32 as i64,
            _ => v,
        }
    }
    pub fn to_name(&self, v: i64) -> String {
        if let Some((n, _)) = self.members.iter().find(|(_, x)| *x == v) {
            return n.to_string();
        }
        if self.flags && v != 0 {
            let mut left = v;
            let mut names = Vec::new();
            let mut m: Vec<&(Rc<str>, i64)> = self.members.iter().filter(|m| m.1 != 0).collect();
            m.sort_by_key(|m| std::cmp::Reverse(m.1 as u64));
            for (n, x) in m {
                if left & x == *x {
                    names.push(&**n);
                    left &= !x;
                }
            }
            if left == 0 {
                names.reverse();
                return names.join(", ");
            }
        }
        if matches!(self.underlying, Ty::ULong) {
            return (v as u64).to_string();
        }
        v.to_string()
    }
    /// Why a text is no value of this enumeration.
    pub fn mismatch(&self, s: &str) -> String {
        let low = s.trim().to_lowercase();
        let near: Vec<&str> = self.members.iter().map(|m| &*m.0).filter(|n| !low.is_empty() && n.to_lowercase().starts_with(&low)).collect();
        if near.len() > 1 {
            return format!("The identifier name {s} cannot be processed because it is either too similar or identical to the following enumerator names: {}. Use a more specific identifier name.", near.join(", "));
        }
        let all: Vec<&str> = self.members.iter().map(|m| &*m.0).collect();
        format!("Unable to match the identifier name {s} to a valid enumerator name. Specify one of the following enumerator names and try again:\n{}", all.join(", "))
    }
    pub fn parse(&self, s: &str) -> Option<i64> {
        let mut r = 0;
        for p in s.split(',') {
            let p = p.trim();
            r |= match self.members.iter().find(|(n, _)| n.eq_ignore_ascii_case(p)) {
                Some((_, v)) => *v,
                None => match p.parse::<i64>().or_else(|_| p.parse::<u64>().map(|v| v as i64)) {
                    Ok(v) => v,
                    Err(_) => {
                        // Unique prefixes are accepted.
                        let mut c = self.members.iter().filter(|(n, _)| !p.is_empty() && n.len() > p.len() && n.is_char_boundary(p.len()) && n[..p.len()].eq_ignore_ascii_case(p));
                        match (c.next(), c.next()) {
                            (Some((_, v)), None) => *v,
                            _ => return None,
                        }
                    }
                },
            };
        }
        Some(r)
    }
}

pub struct PropDef {
    pub name: Rc<str>,
    pub ty: Ty,
    pub hidden: bool,
    pub is_static: bool,
    /// Index into `ClassAst::props` for the default expression.
    pub ast: usize,
    pub validate: Vec<crate::binder::Validate>,
}

pub struct MethodDef {
    pub name: Rc<str>,
    pub params: Vec<(Rc<str>, u32, Ty)>,
    pub ret: Ty,
    pub is_static: bool,
    pub hidden: bool,
    pub body: Rc<BlockAst>,
    /// Index into `ClassAst::methods`.
    pub ast: usize,
}

pub struct ClassDef {
    pub name: Rc<str>,
    pub base: Option<Rc<ClassDef>>,
    /// Host type at the root of the hierarchy, such as `System.Exception`.
    pub base_native: Option<Ty>,
    pub interfaces: Vec<Rc<str>>,
    pub props: Vec<PropDef>,
    pub methods: Vec<MethodDef>,
    /// Some property of the class or its bases has validation attributes.
    pub checked: bool,
    pub statics: RefCell<Members>,
    /// Whether static members have their values.
    pub ready: std::cell::Cell<bool>,
    /// Error of the static initializer; every use reports it again.
    pub broken: RefCell<Option<Value>>,
    pub ast: Rc<crate::ast::ClassAst>,
    pub scope: crate::interp::ScopeRef,
}

impl ClassDef {
    pub fn derives_from(&self, name: &str) -> bool {
        let mut c = Some(self);
        while let Some(d) = c {
            if d.name.eq_ignore_ascii_case(name) || d.interfaces.iter().any(|i| i.eq_ignore_ascii_case(name)) {
                return true;
            }
            if let Some(n) = &d.base_native {
                let full = n.full_name();
                if full.eq_ignore_ascii_case(name) || (full.ends_with("Exception") && Exception::new(&full, "").is_a(name)) {
                    return true;
                }
            }
            c = d.base.as_deref();
        }
        false
    }
    pub fn chain(self: &Rc<Self>) -> Vec<Rc<ClassDef>> {
        let mut v = vec![self.clone()];
        while let Some(b) = v.last().unwrap().base.clone() {
            v.push(b);
        }
        v
    }
    pub fn root_native(&self) -> Option<Ty> {
        let mut c = self;
        loop {
            if c.base_native.is_some() {
                return c.base_native.clone();
            }
            c = c.base.as_deref()?;
        }
    }
    pub fn default_expr(&self, p: &PropDef) -> Option<&Expr> {
        self.ast.props[p.ast].default.as_ref()
    }
    pub fn source(&self) -> &Rc<Source> {
        &self.ast.src
    }
}

/// `(constructor, full name, accelerators)` of the built-in types.
fn core_types() -> &'static [(&'static str, &'static [&'static str])] {
    &[
        ("System.Object", &["object"]),
        ("System.Management.Automation.PSObject", &["psobject", "pscustomobject"]),
        ("System.Boolean", &["bool"]),
        ("System.Char", &["char"]),
        ("System.Byte", &["byte"]),
        ("System.SByte", &["sbyte"]),
        ("System.Int16", &["short", "int16"]),
        ("System.UInt16", &["ushort", "uint16"]),
        ("System.Int32", &["int", "int32"]),
        ("System.UInt32", &["uint", "uint32"]),
        ("System.Int64", &["long", "int64"]),
        ("System.UInt64", &["ulong", "uint64"]),
        ("System.Single", &["float", "single"]),
        ("System.Double", &["double"]),
        ("System.Decimal", &["decimal"]),
        ("System.Numerics.BigInteger", &["bigint"]),
        ("System.String", &["string"]),
        ("System.DateTime", &["datetime"]),
        ("System.TimeSpan", &["timespan"]),
        ("System.Guid", &["guid"]),
        ("System.Type", &["type", "System.RuntimeType"]),
        ("System.Management.Automation.SwitchParameter", &["switch"]),
        ("System.Management.Automation.ScriptBlock", &["scriptblock"]),
        ("System.Collections.Hashtable", &["hashtable"]),
        ("System.Collections.Specialized.OrderedDictionary", &["ordered"]),
        ("System.Collections.ArrayList", &[]),
        ("System.Void", &["void"]),
    ]
}

fn core_ty(i: usize) -> Ty {
    use Ty::*;
    [
        Object, PSObject, Bool, Char, Byte, SByte, Short, UShort, Int, UInt, Long, ULong, Single, Double, Decimal, BigInt, String, DateTime, TimeSpan, Guid, Type, Switch, ScriptBlock, Hashtable, Ordered,
        ArrayList, Void,
    ][i]
        .clone()
}

/// Other host types and their accelerators. Types listed here resolve in
/// `[name]`; behaviour lives in the `dotnet` module.
const NAMED: &[(&str, &[&str])] = &[
    ("System.Array", &["array"]),
    ("System.Enum", &[]),
    ("System.Math", &[]),
    ("System.MathF", &[]),
    ("System.Convert", &[]),
    ("System.BitConverter", &[]),
    ("System.Buffer", &[]),
    ("System.Random", &[]),
    ("System.Version", &["version"]),
    ("System.Management.Automation.SemanticVersion", &["semver"]),
    ("System.Uri", &["uri"]),
    ("System.UriBuilder", &[]),
    ("System.Environment", &[]),
    ("System.Console", &[]),
    ("System.GC", &[]),
    ("System.Activator", &[]),
    ("System.AppDomain", &[]),
    ("System.AppContext", &[]),
    ("System.IntPtr", &["intptr"]),
    ("System.UIntPtr", &["uintptr"]),
    ("System.DBNull", &[]),
    ("System.__ComObject", &[]),
    ("System.Reflection.Missing", &[]),
    ("System.TimeZoneInfo", &[]),
    ("System.TimeZone", &[]),
    ("System.DateTimeOffset", &[]),
    ("System.DateOnly", &[]),
    ("System.TimeOnly", &[]),
    ("System.StringComparer", &[]),
    ("System.Tuple", &[]),
    ("System.Text.StringBuilder", &[]),
    ("System.Text.Encoding", &[]),
    ("System.Text.UTF8Encoding", &[]),
    ("System.Text.UnicodeEncoding", &[]),
    ("System.Text.ASCIIEncoding", &[]),
    ("System.Text.RegularExpressions.Regex", &["regex"]),
    ("System.Text.RegularExpressions.Match", &[]),
    ("System.Text.RegularExpressions.Group", &[]),
    ("System.Text.RegularExpressions.MatchCollection", &[]),
    ("System.Text.Json.JsonDocument", &[]),
    ("System.Text.Json.JsonSerializer", &[]),
    ("System.Collections.Generic.HashSet", &[]),
    ("System.Linq.Enumerable", &[]),
    ("System.Collections.Generic.SortedSet", &[]),
    ("System.Collections.Generic.Queue", &[]),
    ("System.Collections.Generic.Stack", &[]),
    ("System.Collections.Generic.LinkedList", &[]),
    ("System.Collections.Generic.SortedDictionary", &[]),
    ("System.Collections.Generic.SortedList", &[]),
    ("System.Collections.Generic.KeyValuePair", &[]),
    ("System.Collections.Generic.PriorityQueue", &[]),
    ("System.Collections.Generic.IEnumerable", &[]),
    ("System.Collections.Generic.IList", &[]),
    ("System.Collections.Queue", &[]),
    ("System.Collections.Stack", &[]),
    ("System.Collections.SortedList", &[]),
    ("System.Collections.BitArray", &[]),
    ("System.Collections.IEnumerable", &[]),
    ("System.Collections.IDictionary", &[]),
    ("System.Collections.IList", &[]),
    ("System.Collections.ICollection", &[]),
    ("System.Collections.DictionaryEntry", &[]),
    ("System.Collections.Concurrent.ConcurrentDictionary", &[]),
    ("System.Collections.Concurrent.ConcurrentBag", &[]),
    ("System.Collections.Concurrent.ConcurrentQueue", &[]),
    ("System.Collections.Concurrent.ConcurrentStack", &[]),
    ("System.Collections.ObjectModel.ReadOnlyCollection", &[]),
    ("System.IComparable", &[]),
    ("System.IDisposable", &[]),
    ("System.IEquatable", &[]),
    ("System.IFormattable", &[]),
    ("System.ICloneable", &[]),
    ("System.Delegate", &[]),
    ("System.Action", &[]),
    ("System.Func", &[]),
    ("System.Predicate", &[]),
    ("System.Comparison", &[]),
    ("System.Converter", &[]),
    ("System.MulticastDelegate", &[]),
    ("System.Threading.ThreadStart", &[]),
    ("System.Threading.ParameterizedThreadStart", &[]),
    ("System.Threading.TimerCallback", &[]),
    ("System.Threading.WaitCallback", &[]),
    ("System.Text.RegularExpressions.MatchEvaluator", &[]),
    ("System.EventHandler", &[]),
    ("System.EventArgs", &[]),
    ("System.IO.Path", &[]),
    ("System.IO.File", &[]),
    ("System.IO.Directory", &[]),
    ("System.IO.FileInfo", &[]),
    ("System.IO.DirectoryInfo", &[]),
    ("System.IO.FileSystemInfo", &[]),
    ("System.IO.DriveInfo", &[]),
    ("System.IO.Stream", &[]),
    ("System.IO.StreamReader", &[]),
    ("System.IO.StreamWriter", &[]),
    ("System.IO.StringReader", &[]),
    ("System.IO.StringWriter", &[]),
    ("System.IO.MemoryStream", &[]),
    ("System.IO.FileStream", &[]),
    ("System.IO.BinaryReader", &[]),
    ("System.IO.BinaryWriter", &[]),
    ("System.IO.FileSystemWatcher", &[]),
    ("System.IO.Compression.ZipFile", &[]),
    ("System.IO.Compression.ZipArchive", &[]),
    ("System.IO.Compression.ZipArchiveEntry", &[]),
    ("System.IO.Compression.ZipFileExtensions", &[]),
    ("System.IO.Compression.ZLibStream", &[]),
    ("System.IO.Compression.GZipStream", &[]),
    ("System.IO.Compression.DeflateStream", &[]),
    ("System.IO.TextWriter", &[]),
    ("System.IO.TextReader", &[]),
    ("System.Net.IPAddress", &["ipaddress"]),
    ("System.Net.IPEndPoint", &["IPEndpoint"]),
    ("System.Net.Dns", &[]),
    ("System.Net.WebClient", &[]),
    ("System.Net.WebUtility", &[]),
    ("System.Net.NetworkCredential", &[]),
    ("System.Net.ServicePointManager", &[]),
    ("System.Net.CookieContainer", &[]),
    ("System.Net.Cookie", &[]),
    ("System.Net.CookieCollection", &[]),
    ("System.Net.WebProxy", &[]),
    ("System.Net.WebRequest", &[]),
    ("System.Net.HttpWebRequest", &[]),
    ("System.Net.WebResponse", &[]),
    ("System.Net.HttpWebResponse", &[]),
    ("System.Net.WebException", &[]),
    ("System.Net.Http.HttpClientHandler", &[]),
    ("System.Net.Http.SocketsHttpHandler", &[]),
    ("System.Net.Http.HttpMethod", &[]),
    ("System.Net.Http.HttpRequestMessage", &[]),
    ("System.Net.Http.HttpResponseMessage", &[]),
    ("System.Net.Http.HttpContent", &[]),
    ("System.Net.Http.StringContent", &[]),
    ("System.Net.Http.ByteArrayContent", &[]),
    ("System.Net.Http.StreamContent", &[]),
    ("System.Net.Http.FormUrlEncodedContent", &[]),
    ("System.Net.Http.MultipartContent", &[]),
    ("System.Net.Http.MultipartFormDataContent", &[]),
    ("System.Net.Http.Headers.MediaTypeHeaderValue", &[]),
    ("System.Net.Http.Headers.MediaTypeWithQualityHeaderValue", &[]),
    ("System.Net.Http.Headers.AuthenticationHeaderValue", &[]),
    ("System.Net.Http.Headers.ContentDispositionHeaderValue", &[]),
    ("System.Net.Http.HttpClient", &[]),
    ("System.Net.Http.HttpRequestException", &[]),
    ("System.Collections.Specialized.NameValueCollection", &[]),
    ("System.Net.Security.SslStream", &["System.IO.Stream"]),
    ("System.Net.Sockets.NetworkStream", &["System.IO.Stream"]),
    ("System.Net.Sockets.TcpClient", &[]),
    ("System.Net.Sockets.UdpClient", &[]),
    ("System.Net.Sockets.TcpListener", &[]),
    ("System.Net.NetworkInformation.Ping", &[]),
    ("System.Net.NetworkInformation.PingOptions", &[]),
    ("System.Net.NetworkInformation.PingReply", &[]),
    ("System.Net.NetworkInformation.PingException", &[]),
    ("System.Net.NetworkInformation.PhysicalAddress", &["PhysicalAddress"]),
    ("System.Net.NetworkInformation.NetworkInterface", &[]),
    ("System.Net.Mail.MailAddress", &["mailaddress"]),
    ("System.Web.HttpUtility", &[]),
    ("System.Diagnostics.Process", &[]),
    ("System.Diagnostics.ProcessStartInfo", &[]),
    ("System.Diagnostics.Stopwatch", &[]),
    ("System.Diagnostics.Debug", &[]),
    ("System.Diagnostics.Trace", &[]),
    ("System.Diagnostics.FileVersionInfo", &[]),
    ("System.Diagnostics.EventLog", &[]),
    ("System.ServiceProcess.ServiceController", &[]),
    ("System.Threading.Thread", &[]),
    ("System.Threading.Monitor", &[]),
    ("System.Threading.Mutex", &[]),
    ("System.Threading.Interlocked", &[]),
    ("System.Threading.Tasks.Task", &[]),
    ("System.Threading.CancellationTokenSource", &[]),
    ("System.Threading.CancellationToken", &[]),
    ("System.Threading.EventWaitHandle", &[]),
    ("System.Threading.ManualResetEvent", &[]),
    ("System.Threading.ManualResetEventSlim", &[]),
    ("System.Threading.AutoResetEvent", &[]),
    ("System.Threading.Semaphore", &[]),
    ("System.Threading.SemaphoreSlim", &[]),
    ("System.Threading.CountdownEvent", &[]),
    ("System.Threading.WaitHandle", &[]),
    ("System.Collections.Concurrent.BlockingCollection", &[]),
    ("System.Timers.Timer", &[]),
    ("System.Globalization.CultureInfo", &["cultureinfo"]),
    ("System.Globalization.CultureTypes", &[]),
    ("System.Globalization.CharUnicodeInfo", &[]),
    ("System.Globalization.TextInfo", &[]),
    ("System.Globalization.Calendar", &[]),
    ("System.Globalization.GregorianCalendar", &[]),
    ("System.Globalization.ISOWeek", &[]),
    ("System.Reflection.Assembly", &[]),
    ("System.Runtime.InteropServices.Marshal", &[]),
    ("System.Runtime.InteropServices.RuntimeInformation", &[]),
    ("System.Runtime.InteropServices.OSPlatform", &[]),
    ("System.Security.SecureString", &["securestring"]),
    ("System.Security.Principal.WindowsIdentity", &[]),
    ("System.Security.Principal.WindowsPrincipal", &[]),
    ("System.Security.Principal.NTAccount", &[]),
    ("System.Security.Principal.SecurityIdentifier", &[]),
    ("System.Security.Principal.IdentityReference", &[]),
    ("System.Management.Automation.CmsMessageRecipient", &[]),
    ("System.Security.Cryptography.Pkcs.EnvelopedCms", &[]),
    ("System.Security.AccessControl.FileSystemAccessRule", &["System.Security.AccessControl.AccessRule", "System.Security.AccessControl.AuthorizationRule"]),
    ("System.Security.AccessControl.FileSystemAuditRule", &["System.Security.AccessControl.AuditRule", "System.Security.AccessControl.AuthorizationRule"]),
    ("System.Security.AccessControl.RegistryAccessRule", &["System.Security.AccessControl.AccessRule", "System.Security.AccessControl.AuthorizationRule"]),
    ("System.Security.AccessControl.RegistryAuditRule", &["System.Security.AccessControl.AuditRule", "System.Security.AccessControl.AuthorizationRule"]),
    ("System.Security.AccessControl.FileSecurity", &[]),
    ("System.Security.AccessControl.DirectorySecurity", &[]),
    ("System.Security.AccessControl.RegistrySecurity", &[]),
    ("System.Security.Cryptography.MD5", &[]),
    ("System.Security.Cryptography.SHA1", &[]),
    ("System.Security.Cryptography.SHA256", &[]),
    ("System.Security.Cryptography.SHA384", &[]),
    ("System.Security.Cryptography.SHA512", &[]),
    ("System.Security.Cryptography.HMACSHA1", &[]),
    ("System.Security.Cryptography.HMACSHA256", &[]),
    ("System.Security.Cryptography.HMACSHA512", &[]),
    ("System.Security.Cryptography.HMACSHA384", &[]),
    ("System.Security.Cryptography.HMACMD5", &[]),
    ("System.Security.Cryptography.HMAC", &[]),
    ("System.Security.Cryptography.HashAlgorithm", &[]),
    ("System.Security.Cryptography.HashAlgorithmName", &[]),
    ("System.Security.Cryptography.IncrementalHash", &[]),
    ("System.Security.Cryptography.MD5CryptoServiceProvider", &[]),
    ("System.Security.Cryptography.SHA1CryptoServiceProvider", &[]),
    ("System.Security.Cryptography.SHA1Managed", &[]),
    ("System.Security.Cryptography.SHA256CryptoServiceProvider", &[]),
    ("System.Security.Cryptography.SHA256Managed", &[]),
    ("System.Security.Cryptography.SHA384Managed", &[]),
    ("System.Security.Cryptography.SHA512CryptoServiceProvider", &[]),
    ("System.Security.Cryptography.SHA512Managed", &[]),
    ("System.Security.Cryptography.RandomNumberGenerator", &[]),
    ("System.Security.Cryptography.Aes", &[]),
    ("System.Security.Cryptography.ProtectedData", &[]),
    ("System.Security.Cryptography.X509Certificates.X509Certificate", &["X509Certificate"]),
    ("System.Security.Cryptography.X509Certificates.X509Certificate2", &[]),
    ("System.Security.Cryptography.X509Certificates.X509Store", &[]),
    ("System.Security.Cryptography.X509Certificates.X509Certificate2Collection", &[]),
    ("System.Security.Cryptography.X509Certificates.X509CertificateLoader", &[]),
    ("System.Security.Cryptography.X509Certificates.X509Extension", &[]),
    ("System.Security.Cryptography.X509Certificates.X509ExtensionCollection", &[]),
    ("Microsoft.PowerShell.Commands.X509StoreLocation", &[]),
    ("Microsoft.PowerShell.Commands.EnhancedKeyUsageProperty", &[]),
    ("Microsoft.PowerShell.Commands.EnhancedKeyUsageRepresentation", &[]),
    ("Microsoft.PowerShell.Commands.DnsNameProperty", &[]),
    ("Microsoft.PowerShell.Commands.DnsNameRepresentation", &[]),
    ("Microsoft.PowerShell.Commands.SendAsTrustedIssuerProperty", &[]),
    ("System.Security.Cryptography.X509Certificates.X500DistinguishedName", &["X500DistinguishedName"]),
    ("System.Xml.XmlDocument", &["xml"]),
    ("System.Xml.XmlElement", &[]),
    ("System.Xml.XmlNode", &[]),
    ("System.Xml.XmlAttribute", &[]),
    ("System.Xml.XmlWriter", &[]),
    ("System.Xml.XmlReader", &[]),
    ("System.Xml.XmlNamespaceManager", &[]),
    ("System.Xml.XmlWriterSettings", &[]),
    ("System.Xml.XmlTextWriter", &[]),
    ("System.Xml.XmlReaderSettings", &[]),
    ("System.Xml.XmlTextReader", &[]),
    ("System.Xml.XmlText", &[]),
    ("System.Xml.XmlNodeList", &[]),
    ("System.Xml.NameTable", &[]),
    ("System.Xml.Linq.XDocument", &[]),
    ("System.Xml.Linq.XElement", &[]),
    ("System.Data.DataTable", &[]),
    ("System.Drawing.Color", &[]),
    ("System.Drawing.Point", &[]),
    ("System.Drawing.Size", &[]),
    ("Microsoft.Win32.Registry", &[]),
    ("Microsoft.Win32.RegistryKey", &[]),
    ("Microsoft.Management.Infrastructure.CimInstance", &["ciminstance"]),
    ("Microsoft.Management.Infrastructure.CimClass", &["cimclass"]),
    ("Microsoft.Management.Infrastructure.CimSession", &["CimSession"]),
    ("Microsoft.Management.Infrastructure.CimProperty", &[]),
    ("Microsoft.Management.Infrastructure.CimException", &[]),
    ("Microsoft.Management.Infrastructure.Options.CimSessionOptions", &[]),
    ("Microsoft.Management.Infrastructure.Options.DComSessionOptions", &[]),
    ("Microsoft.Management.Infrastructure.Options.WSManSessionOptions", &[]),
    ("Microsoft.Management.Infrastructure.CimConverter", &["cimconverter"]),
    ("Microsoft.Management.Infrastructure.CimType", &["cimtype"]),
    ("System.Management.ManagementObject", &["wmi"]),
    ("System.Management.ManagementClass", &["wmiclass"]),
    ("System.Management.ManagementObjectSearcher", &["wmisearcher"]),
    ("System.Management.ManagementBaseObject", &[]),
    ("System.Management.ManagementPath", &[]),
    ("System.Management.ManagementScope", &[]),
    ("System.Management.ManagementObjectCollection", &[]),
    ("System.Management.ManagementException", &[]),
    ("System.Management.ManagementEventWatcher", &[]),
    ("System.Management.ManagementDateTimeConverter", &[]),
    ("System.Management.ObjectQuery", &[]),
    ("System.Management.WqlObjectQuery", &[]),
    ("System.Management.SelectQuery", &[]),
    ("System.Management.EventQuery", &[]),
    ("System.Management.WqlEventQuery", &[]),
    ("System.Management.ConnectionOptions", &[]),
    ("System.Management.EnumerationOptions", &[]),
    ("System.Management.ObjectGetOptions", &[]),
    ("System.Management.PutOptions", &[]),
    ("System.Management.DeleteOptions", &[]),
    ("System.Management.InvokeMethodOptions", &[]),
    ("System.Management.EventWatcherOptions", &[]),
    ("System.DirectoryServices.DirectoryEntry", &["adsi"]),
    ("System.DirectoryServices.DirectorySearcher", &["adsisearcher"]),
    ("System.Management.Automation.PSCredential", &["pscredential"]),
    ("System.Management.Automation.PSReference", &["ref"]),
    ("System.Management.Automation.PSVariable", &["psvariable"]),
    ("System.Management.Automation.PSNoteProperty", &["psnoteproperty"]),
    ("System.Management.Automation.PSScriptProperty", &["psscriptproperty"]),
    ("System.Management.Automation.PSAliasProperty", &["psaliasproperty"]),
    ("System.Management.Automation.PSScriptMethod", &["psscriptmethod"]),
    ("System.Management.Automation.PSVariableProperty", &["psvariableproperty"]),
    ("System.Management.Automation.PSPropertyInfo", &[]),
    ("System.Management.Automation.PSMemberInfo", &[]),
    ("System.Management.Automation.PSModuleInfo", &["psmoduleinfo"]),
    ("System.Management.Automation.PowerShell", &["powershell"]),
    ("System.Management.Automation.PSPrimitiveDictionary", &["psprimitivedictionary"]),
    ("System.Management.Automation.PSListModifier", &["pslistmodifier"]),
    ("System.Management.Automation.PSTypeName", &["pstypename"]),
    ("System.Management.Automation.PSTypeNameAttribute", &["pstypenameattribute"]),
    ("System.Management.Automation.PSCustomObject", &[]),
    ("System.Management.Automation.RuntimeDefinedParameter", &[]),
    ("System.Management.Automation.RuntimeDefinedParameterDictionary", &[]),
    ("System.Management.Automation.ParameterAttribute", &["Parameter"]),
    ("System.Management.Automation.CmdletAttribute", &[]),
    ("System.Management.Automation.ValidateSetAttribute", &["ValidateSet"]),
    ("System.Management.Automation.ValidateRangeAttribute", &["ValidateRange"]),
    ("System.Management.Automation.ValidatePatternAttribute", &["ValidatePattern"]),
    ("System.Management.Automation.ValidateNotNullAttribute", &["ValidateNotNull"]),
    ("System.Management.Automation.ValidateNotNullOrEmptyAttribute", &["ValidateNotNullOrEmpty"]),
    ("System.Management.Automation.AliasAttribute", &["Alias"]),
    ("System.Attribute", &[]),
    ("System.Management.Automation.PSCmdlet", &[]),
    ("System.Management.Automation.Cmdlet", &[]),
    ("System.Management.Automation.PSStyle", &[]),
    ("System.Management.Automation.PSSerializer", &[]),
    ("System.Management.Automation.WildcardPattern", &["WildcardPattern"]),
    ("System.Management.Automation.ErrorRecord", &["ErrorRecord"]),
    ("System.Management.Automation.InvocationInfo", &[]),
    ("System.Management.Automation.CompletionResult", &[]),
    ("System.Management.Automation.CommandCompletion", &[]),
    ("System.Management.Automation.LanguagePrimitives", &[]),
    ("System.Management.Automation.Language.Parser", &[]),
    ("System.Management.Automation.Language.Ast", &[]),
    ("System.Management.Automation.Language.ScriptBlockAst", &[]),
    ("System.Management.Automation.Language.ParamBlockAst", &[]),
    ("System.Management.Automation.Language.NamedBlockAst", &[]),
    ("System.Management.Automation.Language.AttributeBaseAst", &[]),
    ("System.Management.Automation.Language.AttributeAst", &[]),
    ("System.Management.Automation.Language.TypeConstraintAst", &[]),
    ("System.Management.Automation.Language.NamedAttributeArgumentAst", &[]),
    ("System.Management.Automation.Language.ParameterAst", &[]),
    ("System.Management.Automation.Language.StatementBlockAst", &[]),
    ("System.Management.Automation.Language.CatchClauseAst", &[]),
    ("System.Management.Automation.Language.MemberAst", &[]),
    ("System.Management.Automation.Language.PropertyMemberAst", &[]),
    ("System.Management.Automation.Language.FunctionMemberAst", &[]),
    ("System.Management.Automation.Language.RedirectionAst", &[]),
    ("System.Management.Automation.Language.MergingRedirectionAst", &[]),
    ("System.Management.Automation.Language.FileRedirectionAst", &[]),
    ("System.Management.Automation.Language.StatementAst", &[]),
    ("System.Management.Automation.Language.TypeDefinitionAst", &[]),
    ("System.Management.Automation.Language.UsingStatementAst", &[]),
    ("System.Management.Automation.Language.FunctionDefinitionAst", &[]),
    ("System.Management.Automation.Language.IfStatementAst", &[]),
    ("System.Management.Automation.Language.DataStatementAst", &[]),
    ("System.Management.Automation.Language.TryStatementAst", &[]),
    ("System.Management.Automation.Language.TrapStatementAst", &[]),
    ("System.Management.Automation.Language.BreakStatementAst", &[]),
    ("System.Management.Automation.Language.ContinueStatementAst", &[]),
    ("System.Management.Automation.Language.ReturnStatementAst", &[]),
    ("System.Management.Automation.Language.ExitStatementAst", &[]),
    ("System.Management.Automation.Language.ThrowStatementAst", &[]),
    ("System.Management.Automation.Language.LabeledStatementAst", &[]),
    ("System.Management.Automation.Language.SwitchStatementAst", &[]),
    ("System.Management.Automation.Language.LoopStatementAst", &[]),
    ("System.Management.Automation.Language.ForEachStatementAst", &[]),
    ("System.Management.Automation.Language.ForStatementAst", &[]),
    ("System.Management.Automation.Language.DoWhileStatementAst", &[]),
    ("System.Management.Automation.Language.DoUntilStatementAst", &[]),
    ("System.Management.Automation.Language.WhileStatementAst", &[]),
    ("System.Management.Automation.Language.PipelineBaseAst", &[]),
    ("System.Management.Automation.Language.ErrorStatementAst", &[]),
    ("System.Management.Automation.Language.ChainableAst", &[]),
    ("System.Management.Automation.Language.PipelineChainAst", &[]),
    ("System.Management.Automation.Language.PipelineAst", &[]),
    ("System.Management.Automation.Language.AssignmentStatementAst", &[]),
    ("System.Management.Automation.Language.CommandBaseAst", &[]),
    ("System.Management.Automation.Language.CommandAst", &[]),
    ("System.Management.Automation.Language.CommandExpressionAst", &[]),
    ("System.Management.Automation.Language.CommandElementAst", &[]),
    ("System.Management.Automation.Language.CommandParameterAst", &[]),
    ("System.Management.Automation.Language.ExpressionAst", &[]),
    ("System.Management.Automation.Language.ErrorExpressionAst", &[]),
    ("System.Management.Automation.Language.TernaryExpressionAst", &[]),
    ("System.Management.Automation.Language.BinaryExpressionAst", &[]),
    ("System.Management.Automation.Language.UnaryExpressionAst", &[]),
    ("System.Management.Automation.Language.AttributedExpressionAst", &[]),
    ("System.Management.Automation.Language.ConvertExpressionAst", &[]),
    ("System.Management.Automation.Language.MemberExpressionAst", &[]),
    ("System.Management.Automation.Language.InvokeMemberExpressionAst", &[]),
    ("System.Management.Automation.Language.TypeExpressionAst", &[]),
    ("System.Management.Automation.Language.VariableExpressionAst", &[]),
    ("System.Management.Automation.Language.ConstantExpressionAst", &[]),
    ("System.Management.Automation.Language.StringConstantExpressionAst", &[]),
    ("System.Management.Automation.Language.ExpandableStringExpressionAst", &[]),
    ("System.Management.Automation.Language.ScriptBlockExpressionAst", &[]),
    ("System.Management.Automation.Language.ArrayLiteralAst", &[]),
    ("System.Management.Automation.Language.HashtableAst", &[]),
    ("System.Management.Automation.Language.ArrayExpressionAst", &[]),
    ("System.Management.Automation.Language.ParenExpressionAst", &[]),
    ("System.Management.Automation.Language.SubExpressionAst", &[]),
    ("System.Management.Automation.Language.UsingExpressionAst", &[]),
    ("System.Management.Automation.Language.IndexExpressionAst", &[]),
    ("System.Management.Automation.Language.IScriptExtent", &[]),
    ("System.Management.Automation.Language.IScriptPosition", &[]),
    ("System.Management.Automation.Language.ParseError", &[]),
    ("System.Management.Automation.Language.Token", &[]),
    ("System.Management.Automation.Language.VariableToken", &[]),
    ("System.Management.Automation.Language.StringToken", &[]),
    ("System.Management.Automation.Language.StringLiteralToken", &[]),
    ("System.Management.Automation.Language.StringExpandableToken", &[]),
    ("System.Management.Automation.Language.NumberToken", &[]),
    ("System.Management.Automation.Language.ParameterToken", &[]),
    ("System.Management.Automation.Language.ITypeName", &[]),
    ("System.Management.Automation.Language.TypeName", &[]),
    ("System.Management.Automation.Language.CodeGeneration", &[]),
    ("System.Management.Automation.Language.NullString", &["NullString"]),
    ("System.Management.Automation.Internal.AutomationNull", &[]),
    ("System.Management.Automation.Host.Coordinates", &[]),
    ("System.Management.Automation.Host.Size", &[]),
    ("System.Management.Automation.Host.Rectangle", &[]),
    ("System.Management.Automation.Runspaces.Runspace", &["runspace"]),
    ("System.Management.Automation.Runspaces.RunspaceFactory", &["runspacefactory"]),
    ("System.Management.Automation.Runspaces.InitialSessionState", &["initialsessionstate"]),
    ("System.Management.Automation.Runspaces.RunspacePool", &[]),
    ("System.Management.Automation.Runspaces.PSSession", &[]),
    ("System.Management.Automation.Runspaces.Command", &[]),
    ("System.Management.Automation.Runspaces.CommandParameter", &[]),
    ("System.Management.Automation.Runspaces.SessionStateVariableEntry", &[]),
    ("System.Management.Automation.Runspaces.SessionStateFunctionEntry", &[]),
    ("System.Management.Automation.Runspaces.SessionStateAliasEntry", &[]),
    ("System.Management.Automation.Runspaces.SessionStateCmdletEntry", &[]),
    ("System.Management.Automation.PSPropertySet", &[]),
    ("System.Management.Automation.PSCommand", &[]),
    ("System.Management.Automation.PSDataCollection", &[]),
    ("System.Management.Automation.PSSerializer", &[]),
    ("System.Management.Automation.PSInvocationSettings", &[]),
    ("System.Management.Automation.ScriptBlock", &[]),
    ("Microsoft.PowerShell.PSConsoleReadLine", &[]),
    ("Microsoft.PowerShell.Commands.PSPropertyExpression", &["pspropertyexpression"]),
    ("Microsoft.PowerShell.Commands.WebRequestSession", &[]),
    ("Microsoft.PowerShell.Commands.HttpResponseException", &[]),
    ("Microsoft.PowerShell.Commands.WebResponseObject", &[]),
    ("Microsoft.PowerShell.Commands.BasicHtmlWebResponseObject", &[]),
];

/// Enums used by scripts that are not part of the exported metadata.
const EXTRA_ENUMS: &str = "\
System.DayOfWeek\tSunday=0,Monday=1,Tuesday=2,Wednesday=3,Thursday=4,Friday=5,Saturday=6
System.ConsoleColor\tBlack=0,DarkBlue=1,DarkGreen=2,DarkCyan=3,DarkRed=4,DarkMagenta=5,DarkYellow=6,Gray=7,DarkGray=8,Blue=9,Green=10,Cyan=11,Red=12,Magenta=13,Yellow=14,White=15
System.ConsoleKey\tBackspace=8,Tab=9,Clear=12,Enter=13,Pause=19,Escape=27,Spacebar=32,PageUp=33,PageDown=34,End=35,Home=36,LeftArrow=37,UpArrow=38,RightArrow=39,DownArrow=40,Insert=45,Delete=46,D0=48,D1=49,D2=50,D3=51,D4=52,D5=53,D6=54,D7=55,D8=56,D9=57,A=65,B=66,C=67,D=68,E=69,F=70,G=71,H=72,I=73,J=74,K=75,L=76,M=77,N=78,O=79,P=80,Q=81,R=82,S=83,T=84,U=85,V=86,W=87,X=88,Y=89,Z=90,F1=112,F2=113,F3=114,F4=115,F5=116,F6=117,F7=118,F8=119,F9=120,F10=121,F11=122,F12=123
System.ConsoleModifiers\tF:None=0,Alt=1,Shift=2,Control=4
System.Management.Automation.Language.TokenKind\tUnknown=0,Variable=1,SplattedVariable=2,Parameter=3,Number=4,Label=5,Identifier=6,Generic=7,NewLine=8,LineContinuation=9,Comment=10,EndOfInput=11,StringLiteral=12,StringExpandable=13,HereStringLiteral=14,HereStringExpandable=15,LParen=16,RParen=17,LCurly=18,RCurly=19,LBracket=20,RBracket=21,AtParen=22,AtCurly=23,DollarParen=24,Semi=25,AndAnd=26,OrOr=27,Ampersand=28,Pipe=29,Comma=30,MinusMinus=31,PlusPlus=32,DotDot=33,ColonColon=34,Dot=35,Exclaim=36,Multiply=37,Divide=38,Rem=39,Plus=40,Minus=41,Equals=42,PlusEquals=43,MinusEquals=44,MultiplyEquals=45,DivideEquals=46,RemainderEquals=47,Redirection=48,RedirectInStd=49,Format=50,Not=51,Bnot=52,And=53,Or=54,Xor=55,Band=56,Bor=57,Bxor=58,Join=59,Ieq=60,Ine=61,Ige=62,Igt=63,Ilt=64,Ile=65,Ilike=66,Inotlike=67,Imatch=68,Inotmatch=69,Ireplace=70,Icontains=71,Inotcontains=72,Iin=73,Inotin=74,Isplit=75,Ceq=76,Cne=77,Cge=78,Cgt=79,Clt=80,Cle=81,Clike=82,Cnotlike=83,Cmatch=84,Cnotmatch=85,Creplace=86,Ccontains=87,Cnotcontains=88,Cin=89,Cnotin=90,Csplit=91,Is=92,IsNot=93,As=94,PostfixPlusPlus=95,PostfixMinusMinus=96,Shl=97,Shr=98,Colon=99,QuestionMark=100,QuestionQuestionEquals=101,QuestionQuestion=102,QuestionDot=103,QuestionLBracket=104,Begin=119,Break=120,Catch=121,Class=122,Continue=123,Data=124,Define=125,Do=126,Dynamicparam=127,Else=128,ElseIf=129,End=130,Exit=131,Filter=132,Finally=133,For=134,Foreach=135,From=136,Function=137,If=138,In=139,Param=140,Process=141,Return=142,Switch=143,Throw=144,Trap=145,Try=146,Until=147,Using=148,Var=149,While=150,Workflow=151,Parallel=152,Sequence=153,InlineScript=154,Configuration=155,DynamicKeyword=156,Public=157,Private=158,Static=159,Interface=160,Enum=161,Namespace=162,Module=163,Type=164,Assembly=165,Command=166,Hidden=167,Base=168,Default=169,Clean=170
System.Management.Automation.Language.RedirectionStream\tAll=0,Output=1,Error=2,Warning=3,Verbose=4,Debug=5,Information=6
System.Management.Automation.Language.UsingStatementKind\tAssembly=0,Command=1,Module=2,Namespace=3,Type=4
System.Management.Automation.Language.StringConstantType\tSingleQuoted=0,SingleQuotedHereString=1,DoubleQuoted=2,DoubleQuotedHereString=3,BareWord=4
System.StringComparison\tCurrentCulture=0,CurrentCultureIgnoreCase=1,InvariantCulture=2,InvariantCultureIgnoreCase=3,Ordinal=4,OrdinalIgnoreCase=5
System.StringSplitOptions\tF:None=0,RemoveEmptyEntries=1,TrimEntries=2
System.MidpointRounding\tToEven=0,AwayFromZero=1,ToZero=2,ToNegativeInfinity=3,ToPositiveInfinity=4
System.DateTimeKind\tUnspecified=0,Utc=1,Local=2
System.Base64FormattingOptions\tF:None=0,InsertLineBreaks=1
System.PlatformID\tWin32S=0,Win32Windows=1,Win32NT=2,WinCE=3,Unix=4,Xbox=5,MacOSX=6,Other=7
System.EnvironmentVariableTarget\tProcess=0,User=1,Machine=2
System.Environment+SpecialFolder\tDesktop=0,Programs=2,MyDocuments=5,Personal=5,Favorites=6,Startup=7,Recent=8,SendTo=9,StartMenu=11,MyMusic=13,MyVideos=14,DesktopDirectory=16,MyComputer=17,NetworkShortcuts=19,Fonts=20,Templates=21,CommonStartMenu=22,CommonPrograms=23,CommonStartup=24,CommonDesktopDirectory=25,ApplicationData=26,PrinterShortcuts=27,LocalApplicationData=28,InternetCache=32,Cookies=33,History=34,CommonApplicationData=35,Windows=36,System=37,ProgramFiles=38,MyPictures=39,UserProfile=40,SystemX86=41,ProgramFilesX86=42,CommonProgramFiles=43,CommonProgramFilesX86=44,CommonTemplates=45,CommonDocuments=46,CommonAdminTools=47,AdminTools=48,CommonMusic=53,CommonPictures=54,CommonVideos=55,Resources=56
System.IO.FileMode\tCreateNew=1,Create=2,Open=3,OpenOrCreate=4,Truncate=5,Append=6
System.IO.FileAccess\tF:Read=1,Write=2,ReadWrite=3
System.IO.FileShare\tF:None=0,Read=1,Write=2,ReadWrite=3,Delete=4,Inheritable=16
System.IO.SearchOption\tTopDirectoryOnly=0,AllDirectories=1
System.IO.SeekOrigin\tBegin=0,Current=1,End=2
System.IO.DriveType\tUnknown=0,NoRootDirectory=1,Removable=2,Fixed=3,Network=4,CDRom=5,Ram=6
System.IO.NotifyFilters\tF:FileName=1,DirectoryName=2,Attributes=4,Size=8,LastWrite=16,LastAccess=32,CreationTime=64,Security=256
System.IO.Compression.CompressionLevel\tOptimal=0,Fastest=1,NoCompression=2,SmallestSize=3
System.IO.Compression.CompressionMode\tDecompress=0,Compress=1
System.IO.Compression.ZipArchiveMode\tRead=0,Create=1,Update=2
System.IO.UnixFileMode\tF:None=0,OtherExecute=1,OtherWrite=2,OtherRead=4,GroupExecute=8,GroupWrite=16,GroupRead=32,UserExecute=64,UserWrite=128,UserRead=256
System.Text.RegularExpressions.RegexOptions\tF:None=0,IgnoreCase=1,Multiline=2,ExplicitCapture=4,Compiled=8,Singleline=16,IgnorePatternWhitespace=32,RightToLeft=64,ECMAScript=256,CultureInvariant=512,NonBacktracking=1024
System.Text.NormalizationForm\tFormC=1,FormD=2,FormKC=5,FormKD=6
System.Globalization.NumberStyles\tF:None=0,AllowLeadingWhite=1,AllowTrailingWhite=2,AllowLeadingSign=4,Integer=7,AllowTrailingSign=8,AllowParentheses=16,AllowDecimalPoint=32,AllowThousands=64,Number=111,AllowExponent=128,Float=167,AllowCurrencySymbol=256,Currency=383,Any=511,AllowHexSpecifier=512,HexNumber=515,AllowBinarySpecifier=1024,BinaryNumber=1027
System.Globalization.DateTimeStyles\tF:None=0,AllowLeadingWhite=1,AllowTrailingWhite=2,AllowInnerWhite=4,AllowWhiteSpaces=7,NoCurrentDateDefault=8,AdjustToUniversal=16,AssumeLocal=32,AssumeUniversal=64,RoundtripKind=128
System.Globalization.CalendarWeekRule\tFirstDay=0,FirstFullWeek=1,FirstFourDayWeek=2
System.Net.SecurityProtocolType\tF:SystemDefault=0,Ssl3=48,Tls=192,Tls11=768,Tls12=3072,Tls13=12288
System.Net.HttpStatusCode\tContinue=100,SwitchingProtocols=101,Processing=102,EarlyHints=103,OK=200,Created=201,Accepted=202,NonAuthoritativeInformation=203,NoContent=204,ResetContent=205,PartialContent=206,MultiStatus=207,MultipleChoices=300,MovedPermanently=301,Found=302,SeeOther=303,NotModified=304,UseProxy=305,TemporaryRedirect=307,PermanentRedirect=308,BadRequest=400,Unauthorized=401,PaymentRequired=402,Forbidden=403,NotFound=404,MethodNotAllowed=405,NotAcceptable=406,ProxyAuthenticationRequired=407,RequestTimeout=408,Conflict=409,Gone=410,LengthRequired=411,PreconditionFailed=412,RequestEntityTooLarge=413,RequestUriTooLong=414,UnsupportedMediaType=415,RequestedRangeNotSatisfiable=416,ExpectationFailed=417,MisdirectedRequest=421,UnprocessableEntity=422,Locked=423,FailedDependency=424,UpgradeRequired=426,PreconditionRequired=428,TooManyRequests=429,RequestHeaderFieldsTooLarge=431,UnavailableForLegalReasons=451,InternalServerError=500,NotImplemented=501,BadGateway=502,ServiceUnavailable=503,GatewayTimeout=504,HttpVersionNotSupported=505,VariantAlsoNegotiates=506,InsufficientStorage=507,LoopDetected=508,NotExtended=510,NetworkAuthenticationRequired=511
System.Net.Sockets.AddressFamily\tUnspecified=0,Unix=1,InterNetwork=2,InterNetworkV6=23
System.Net.Sockets.SocketError\tSuccess=0,SocketError=-1,OperationAborted=995,IOPending=997,Interrupted=10004,AccessDenied=10013,Fault=10014,InvalidArgument=10022,TooManyOpenSockets=10024,WouldBlock=10035,InProgress=10036,AlreadyInProgress=10037,NotSocket=10038,DestinationAddressRequired=10039,MessageSize=10040,ProtocolType=10041,ProtocolOption=10042,ProtocolNotSupported=10043,SocketNotSupported=10044,OperationNotSupported=10045,ProtocolFamilyNotSupported=10046,AddressFamilyNotSupported=10047,AddressAlreadyInUse=10048,AddressNotAvailable=10049,NetworkDown=10050,NetworkUnreachable=10051,NetworkReset=10052,ConnectionAborted=10053,ConnectionReset=10054,NoBufferSpaceAvailable=10055,IsConnected=10056,NotConnected=10057,Shutdown=10058,TimedOut=10060,ConnectionRefused=10061,HostDown=10064,HostUnreachable=10065,ProcessLimit=10067,SystemNotReady=10091,VersionNotSupported=10092,NotInitialized=10093,Disconnecting=10101,TypeNotFound=10109,HostNotFound=11001,TryAgain=11002,NoRecovery=11003,NoData=11004
System.Net.NetworkInformation.IPStatus\tSuccess=0,DestinationNetworkUnreachable=11002,DestinationHostUnreachable=11003,DestinationProtocolUnreachable=11004,DestinationPortUnreachable=11005,NoResources=11006,BadOption=11007,HardwareError=11008,PacketTooBig=11009,TimedOut=11010,BadRoute=11012,TtlExpired=11013,Unknown=-1
System.ServiceProcess.ServiceControllerStatus\tStopped=1,StartPending=2,StopPending=3,Running=4,ContinuePending=5,PausePending=6,Paused=7
System.ServiceProcess.ServiceType\tF:KernelDriver=1,FileSystemDriver=2,Adapter=4,RecognizerDriver=8,Win32OwnProcess=16,Win32ShareProcess=32,InteractiveProcess=256
System.Threading.ApartmentState\tSTA=0,MTA=1,Unknown=2
System.Diagnostics.ProcessPriorityClass\tNormal=32,Idle=64,High=128,RealTime=256,BelowNormal=16384,AboveNormal=32768
System.Runtime.InteropServices.Architecture\tX86=0,X64=1,Arm=2,Arm64=3
System.Security.Principal.WindowsBuiltInRole\tAdministrator=544,User=545,Guest=546,PowerUser=547,AccountOperator=548,SystemOperator=549,PrintOperator=550,BackupOperator=551,Replicator=552
System.Security.Principal.WellKnownSidType\tNullSid=0,WorldSid=1,LocalSid=2,CreatorOwnerSid=3,CreatorGroupSid=4,CreatorOwnerServerSid=5,CreatorGroupServerSid=6,NTAuthoritySid=7,DialupSid=8,NetworkSid=9,BatchSid=10,InteractiveSid=11,ServiceSid=12,AnonymousSid=13,ProxySid=14,EnterpriseControllersSid=15,SelfSid=16,AuthenticatedUserSid=17,RestrictedCodeSid=18,TerminalServerSid=19,RemoteLogonIdSid=20,LogonIdsSid=21,LocalSystemSid=22,LocalServiceSid=23,NetworkServiceSid=24,BuiltinDomainSid=25,BuiltinAdministratorsSid=26,BuiltinUsersSid=27,BuiltinGuestsSid=28,BuiltinPowerUsersSid=29,BuiltinAccountOperatorsSid=30,BuiltinSystemOperatorsSid=31,BuiltinPrintOperatorsSid=32,BuiltinBackupOperatorsSid=33,BuiltinReplicatorSid=34,BuiltinPreWindows2000CompatibleAccessSid=35,BuiltinRemoteDesktopUsersSid=36,BuiltinNetworkConfigurationOperatorsSid=37,AccountAdministratorSid=38,AccountGuestSid=39,AccountKrbtgtSid=40,AccountDomainAdminsSid=41,AccountDomainUsersSid=42,AccountDomainGuestsSid=43,AccountComputersSid=44,AccountControllersSid=45,AccountCertAdminsSid=46,AccountSchemaAdminsSid=47,AccountEnterpriseAdminsSid=48,AccountPolicyAdminsSid=49,AccountRasAndIasServersSid=50,NtlmAuthenticationSid=51,DigestAuthenticationSid=52,SChannelAuthenticationSid=53,ThisOrganizationSid=54,OtherOrganizationSid=55,BuiltinIncomingForestTrustBuildersSid=56,BuiltinPerformanceMonitoringUsersSid=57,BuiltinPerformanceLoggingUsersSid=58,BuiltinAuthorizationAccessSid=59
System.Security.AccessControl.AccessControlModification\tAdd=0,Set=1,Reset=2,Remove=3,RemoveAll=4,RemoveSpecific=5
System.Security.Cryptography.Pkcs.SubjectIdentifierType\tUnknown=0,IssuerAndSerialNumber=1,SubjectKeyIdentifier=2,NoSignature=3
System.Security.Cryptography.Pkcs.RecipientInfoType\tUnknown=0,KeyTransport=1,KeyAgreement=2
System.Security.AccessControl.AuditFlags\tF:None=0,Success=1,Failure=2
System.Security.AccessControl.AccessControlSections\tF:None=0,Audit=1,Access=2,Owner=4,Group=8,All=15
System.Security.AccessControl.RegistryRights\tF:QueryValues=1,SetValue=2,CreateSubKey=4,EnumerateSubKeys=8,Notify=16,CreateLink=32,Delete=65536,ReadPermissions=131072,WriteKey=131078,ReadKey=131097,ExecuteKey=131097,ChangePermissions=262144,TakeOwnership=524288,FullControl=983103
System.Security.AccessControl.AccessControlType\tAllow=0,Deny=1
System.Security.AccessControl.InheritanceFlags\tF:None=0,ContainerInherit=1,ObjectInherit=2
System.Security.AccessControl.PropagationFlags\tF:None=0,NoPropagateInherit=1,InheritOnly=2
System.Security.AccessControl.FileSystemRights\tF:ReadData=1,ListDirectory=1,WriteData=2,CreateFiles=2,AppendData=4,CreateDirectories=4,ReadExtendedAttributes=8,WriteExtendedAttributes=16,ExecuteFile=32,Traverse=32,DeleteSubdirectoriesAndFiles=64,ReadAttributes=128,WriteAttributes=256,Write=278,Delete=65536,ReadPermissions=131072,Read=131209,ReadAndExecute=131241,Modify=197055,ChangePermissions=262144,TakeOwnership=524288,Synchronize=1048576,FullControl=2032127
Microsoft.Win32.RegistryHive\tClassesRoot=-2147483648,CurrentUser=-2147483647,LocalMachine=-2147483646,Users=-2147483645,PerformanceData=-2147483644,CurrentConfig=-2147483643
Microsoft.Win32.RegistryView\tDefault=0,Registry64=256,Registry32=512
System.Management.Automation.ActionPreference\tSilentlyContinue=0,Stop=1,Continue=2,Inquire=3,Ignore=4,Suspend=5,Break=6
System.Management.Automation.ConfirmImpact\tNone=0,Low=1,Medium=2,High=3
System.Management.Automation.CompletionResultType\tText=0,History=1,Command=2,ProviderItem=3,ProviderContainer=4,Property=5,Method=6,ParameterName=7,ParameterValue=8,Variable=9,Namespace=10,Type=11,Keyword=12,DynamicKeyword=13
System.Management.Automation.JobState\tNotStarted=0,Running=1,Completed=2,Failed=3,Stopped=4,Blocked=5,Suspended=6,Disconnected=7,Suspending=8,Stopping=9,AtBreakpoint=10
System.Management.Automation.ErrorView\tNormalView=0,CategoryView=1,ConciseView=2,DetailedView=3
System.Management.Automation.OutputRendering\tHost=0,PlainText=1,Ansi=2
System.Management.Automation.ProgressView\tMinimal=0,Classic=1
System.Management.Automation.PSLanguageMode\tFullLanguage=0,RestrictedLanguage=1,NoLanguage=2,ConstrainedLanguage=3
System.Management.Automation.WildcardOptions\tF:None=0,Compiled=1,IgnoreCase=2,CultureInvariant=4
System.Reflection.BindingFlags\tF:Default=0,IgnoreCase=1,DeclaredOnly=2,Instance=4,Static=8,Public=16,NonPublic=32,FlattenHierarchy=64
System.Xml.XmlNodeType\tNone=0,Element=1,Attribute=2,Text=3,CDATA=4,EntityReference=5,Entity=6,ProcessingInstruction=7,Comment=8,Document=9,DocumentType=10,DocumentFragment=11,Notation=12,Whitespace=13,SignificantWhitespace=14,EndElement=15,EndEntity=16,XmlDeclaration=17
System.Xml.Formatting\tNone=0,Indented=1
System.TypeCode\tEmpty=0,Object=1,DBNull=2,Boolean=3,Char=4,SByte=5,Byte=6,Int16=7,UInt16=8,Int32=9,UInt32=10,Int64=11,UInt64=12,Single=13,Double=14,Decimal=15,DateTime=16,String=18
";

struct Registry {
    core: FxHashMap<String, usize>,
    named: FxHashMap<String, &'static str>,
    enum_lines: FxHashMap<String, &'static str>,
    enums: FxHashMap<String, Rc<EnumDef>>,
}

thread_local! {
    static REG: RefCell<Registry> = RefCell::new(build_registry());
}

fn build_registry() -> Registry {
    let mut r = Registry { core: Default::default(), named: Default::default(), enum_lines: Default::default(), enums: Default::default() };
    let short = |n: &str| n.strip_prefix("System.").map(str::to_ascii_lowercase);
    for (i, (full, acc)) in core_types().iter().enumerate() {
        r.core.insert(full.to_ascii_lowercase(), i);
        if let Some(s) = short(full) {
            r.core.insert(s, i);
        }
        for a in *acc {
            r.core.insert(a.to_ascii_lowercase(), i);
        }
    }
    for (full, acc) in NAMED {
        r.named.insert(full.to_ascii_lowercase(), full);
        if let Some(s) = short(full) {
            r.named.insert(s, full);
        }
        for a in *acc {
            r.named.insert(a.to_ascii_lowercase(), full);
        }
    }
    for (n, full) in ACCELERATORS.lines().filter_map(|l| l.split_once('\t')) {
        let k = n.to_ascii_lowercase();
        if !r.core.contains_key(&k) && !r.named.contains_key(&k) {
            r.named.insert(full.to_ascii_lowercase(), full);
            r.named.insert(k, full);
        }
    }
    for l in include_str!("../data/enums.tsv").lines().chain(include_str!("../data/enums_windows.tsv").lines()).chain(EXTRA_ENUMS.lines()) {
        if let Some((n, _)) = l.split_once('\t') {
            r.enum_lines.insert(n.to_ascii_lowercase(), l);
            if let Some(s) = short(n) {
                r.enum_lines.insert(s, l);
            }
        }
    }
    r
}

/// Host enum by (full or `System.`-less) name.
pub fn enum_def(name: &str) -> Option<Rc<EnumDef>> {
    REG.with(|r| {
        let mut r = r.borrow_mut();
        let k = name.to_ascii_lowercase();
        if let Some(e) = r.enums.get(&k) {
            return Some(e.clone());
        }
        let line = *r.enum_lines.get(&k)?;
        let (n, body) = line.split_once('\t')?;
        let (flags, body) = body.strip_prefix("F:").map_or((false, body), |b| (true, b));
        let members = body.split(',').filter_map(|m| m.split_once('=')).map(|(n, v)| (Rc::from(n), v.parse().unwrap_or(0))).collect();
        let d = Rc::new(EnumDef { name: n.into(), flags, members, underlying: Ty::Int });
        r.enums.insert(k, d.clone());
        Some(d)
    })
}

/// Text or a number as a value of an enumeration known by name.
pub fn to_enum(ty: &str, v: &Value) -> R<Value> {
    let Some(d) = enum_def(ty) else { return Ok(v.clone()) };
    let n = match v {
        Value::Enum(_, n) => Some(*n),
        Value::Str(s) => d.parse(s),
        v => v.as_i64(),
    };
    match n {
        Some(n) => Ok(Value::Enum(d, n)),
        None => {
            let why = d.mismatch(&v.to_str());
            cast_err(v, &Ty::Enum(d.clone()), &why, "SubstringDisambiguationEnumParseThrewAnException")
        }
    }
}

/// `enum_value("System.ConsoleColor", "Red")`
pub fn enum_value(ty: &str, name: &str) -> Value {
    match enum_def(ty) {
        Some(d) => match d.parse(name) {
            Some(v) => Value::Enum(d, v),
            None => Value::str(name),
        },
        None => Value::str(name),
    }
}
pub fn enum_int(ty: &str, v: i64) -> Value {
    enum_def(ty).map_or(Value::int(v), |d| Value::Enum(d, v))
}

/// All type names the shell knows, for completion.
pub fn known_type_names() -> Vec<String> {
    let mut v: Vec<String> = core_types().iter().chain(NAMED).flat_map(|(f, a)| a.iter().map(|s| s.to_string()).chain([f.to_string()])).collect();
    REG.with(|r| v.extend(r.borrow().enum_lines.values().filter_map(|l| l.split_once('\t').map(|x| x.0.to_string()))));
    v.sort();
    v.dedup();
    v
}

const ACCELERATORS: &str = include_str!("../data/accelerators.tsv");

thread_local! {
    /// Accelerators added by scripts.
    static OWN: RefCell<Vec<(String, Ty)>> = const { RefCell::new(Vec::new()) };
}

pub fn add_accelerator(name: &str, t: Ty) {
    remove_accelerator(name);
    OWN.with(|o| o.borrow_mut().push((name.to_string(), t)));
}

pub fn remove_accelerator(name: &str) -> bool {
    OWN.with(|o| {
        let mut o = o.borrow_mut();
        let n = o.len();
        o.retain(|x| !x.0.eq_ignore_ascii_case(name));
        n != o.len()
    })
}

/// All accelerators with their types.
pub fn accelerator_table() -> Vec<(String, Ty)> {
    let mut v: Vec<(String, Ty)> = ACCELERATORS.lines().filter_map(|l| l.split_once('\t')).filter_map(|(n, _)| Some((n.to_string(), builtin(n)?))).collect();
    OWN.with(|o| v.extend(o.borrow().iter().cloned()));
    v
}

/// Accelerator to full name table (`[psobject].Assembly...::Get`).
pub fn accelerators() -> Vec<(&'static str, &'static str)> {
    core_types().iter().chain(NAMED).flat_map(|(f, a)| a.iter().map(move |x| (*x, *f))).collect()
}

/// Names, base types and kinds of .NET types: `i` interface, `a` abstract,
/// `s` sealed, `v` value type.
const TYPES: &str = include_str!("../data/types.tsv");
#[derive(Clone, Copy)]
pub struct TypeInfo {
    pub name: &'static str,
    /// Empty for `System.Object`.
    pub base: &'static str,
    pub kind: &'static str,
}
thread_local! {
    static INFO: FxHashMap<String, TypeInfo> = TYPES
        .lines()
        .filter_map(|l| {
            let mut p = l.split('\t');
            let i = TypeInfo { name: p.next()?, base: p.next()?, kind: p.next()? };
            Some((i.name.to_ascii_lowercase(), i))
        })
        .collect();
}
pub fn type_info(name: &str) -> Option<TypeInfo> {
    INFO.with(|t| t.get(name.to_ascii_lowercase().as_str()).copied())
}

pub fn builtin(name: &str) -> Option<Ty> {
    let k = name.to_ascii_lowercase();
    let r = REG.with(|r| {
        let r = r.borrow();
        if let Some(i) = r.core.get(&k) {
            return Some(core_ty(*i));
        }
        r.named.get(&k).map(|n| Ty::Named(Rc::from(*n)))
    });
    r.or_else(|| enum_def(name).map(Ty::Enum)).or_else(|| (name.contains('.')).then(|| type_info(name).or_else(|| type_info(&format!("System.{name}"))))?.map(|i| Ty::Named(i.name.into()))).or_else(|| {
        // Any exception type can be named, thrown and caught.
        let short = name.rsplit('.').next().unwrap_or(name);
        if k.ends_with("exception") && short.len() > 8 || k == "exception" || k == "system.exception" {
            let full = if name.contains('.') { name.to_string() } else { format!("System.{name}") };
            let known = ["System.Management.Automation.", "System.", "System.IO.", "System.Net.", "Microsoft."];
            if name.contains('.') && known.iter().any(|p| full.to_ascii_lowercase().starts_with(&p.to_ascii_lowercase())) || KNOWN_EXC.iter().any(|e| e.eq_ignore_ascii_case(short)) {
                return Some(Ty::Named(Rc::from(canonical_exception(&full))));
            }
        }
        None
    })
}

const KNOWN_EXC: [&str; 22] = [
    "Exception", "SystemException", "ApplicationException", "ArgumentException", "ArgumentNullException", "ArgumentOutOfRangeException", "ArithmeticException", "DivideByZeroException", "OverflowException",
    "InvalidOperationException", "InvalidCastException", "NotSupportedException", "NotImplementedException", "NullReferenceException", "IndexOutOfRangeException", "FormatException", "TimeoutException",
    "UnauthorizedAccessException", "ObjectDisposedException", "OperationCanceledException", "OutOfMemoryException", "StackOverflowException",
];

fn canonical_exception(full: &str) -> String {
    let short = full.rsplit('.').next().unwrap();
    match KNOWN_EXC.iter().find(|e| e.eq_ignore_ascii_case(short)) {
        Some(e) if full.matches('.').count() == 1 => format!("System.{e}"),
        _ => full.to_string(),
    }
}

/// Splits `A,B[C,D]` at top-level commas.
fn split_args(s: &str) -> Vec<&str> {
    let mut v = Vec::new();
    let (mut d, mut st) = (0, 0);
    for (i, c) in s.char_indices() {
        match c {
            '[' => d += 1,
            ']' => d -= 1,
            ',' if d == 0 => {
                v.push(&s[st..i]);
                st = i + 1;
            }
            _ => {}
        }
    }
    v.push(&s[st..]);
    v
}

impl Ty {
    pub fn full_name(&self) -> String {
        use Ty::*;
        match self {
            Array(t) => format!("{}[]", t.full_name()),
            List(t) => format!("System.Collections.Generic.List`1[[{}]]", t.full_name()).replace("[[", "[").replace("]]", "]"),
            Dictionary(kv) => format!("System.Collections.Generic.Dictionary`2[{},{}]", kv.0.full_name(), kv.1.full_name()),
            Nullable(t) => format!("System.Nullable`1[{}]", t.full_name()),
            Enum(d) => d.name.to_string(),
            Class(c) => c.name.to_string(),
            Generic(n, a) => format!("{n}`{}[{}]", a.len(), a.iter().map(|t| t.full_name()).collect::<Vec<_>>().join(",")),
            Named(n) => n.to_string(),
            t => core_types()[t.core_index()].0.to_string(),
        }
    }
    fn core_index(&self) -> usize {
        use Ty::*;
        match self {
            Object => 0,
            PSObject => 1,
            Bool => 2,
            Char => 3,
            Byte => 4,
            SByte => 5,
            Short => 6,
            UShort => 7,
            Int => 8,
            UInt => 9,
            Long => 10,
            ULong => 11,
            Single => 12,
            Double => 13,
            Decimal => 14,
            BigInt => 15,
            String => 16,
            DateTime => 17,
            TimeSpan => 18,
            Guid => 19,
            Type => 20,
            Switch => 21,
            ScriptBlock => 22,
            Hashtable => 23,
            Ordered => 24,
            ArrayList => 25,
            _ => 26,
        }
    }
    /// `[string]$type`: accelerators where there are any, arguments in brackets.
    pub fn display_name(&self) -> String {
        let of = |n: &str, a: &[&Ty]| format!("{n}[{}]", a.iter().map(|t| t.display_name()).collect::<Vec<_>>().join(","));
        match self {
            Ty::Array(t) => format!("{}[]", t.display_name()),
            Ty::List(t) => of("System.Collections.Generic.List", &[t]),
            Ty::Dictionary(kv) => of("System.Collections.Generic.Dictionary", &[&kv.0, &kv.1]),
            Ty::Nullable(t) => of("System.Nullable", &[t]),
            Ty::Generic(n, a) => of(n, &a.iter().collect::<Vec<_>>()),
            Ty::Named(n) => NAMED.iter().find(|x| x.0 == &**n).and_then(|x| x.1.first()).map_or_else(|| n.to_string(), |a| a.to_string()),
            Ty::Class(_) | Ty::Enum(_) => self.full_name(),
            Ty::PSObject => "psobject".into(),
            t => {
                let (full, acc) = core_types()[t.core_index()];
                acc.first().map_or(full, |a| *a).to_string()
            }
        }
    }
    pub fn short_name(&self) -> String {
        match self {
            Ty::Array(t) => format!("{}[]", t.short_name()),
            Ty::List(_) => "List`1".into(),
            Ty::Dictionary(_) => "Dictionary`2".into(),
            Ty::Nullable(_) => "Nullable`1".into(),
            Ty::Generic(n, a) => format!("{}`{}", n.rsplit('.').next().unwrap(), a.len()),
            t => {
                let n = t.full_name();
                // The arguments of a generic type are not part of its name,
                // the dimensions of an array are.
                let i = n.find('[').unwrap_or(n.len());
                let dims = if n[i..].starts_with("[,") { &n[i..] } else { "" };
                format!("{}{dims}", n[..i].rsplit(['.', '+']).next().unwrap())
            }
        }
    }
    /// Name as shown in command syntax: accelerators such as `int`,
    /// otherwise the type name without its namespace.
    pub fn syntax_name(&self) -> String {
        match self {
            Ty::Array(t) => format!("{}[]", t.syntax_name()),
            Ty::Nullable(t) => t.syntax_name(),
            Ty::Object => "Object".into(),
            Ty::Generic(n, a) => format!("{}[{}]", n.rsplit('.').next().unwrap(), a.iter().map(|t| t.syntax_name()).collect::<Vec<_>>().join(",")),
            Ty::Enum(_) | Ty::Class(_) | Ty::List(_) | Ty::Dictionary(_) => self.short_name(),
            t => {
                let n = t.full_name();
                match core_types().iter().chain(NAMED).find(|x| x.0 == n).and_then(|x| x.1.first()) {
                    Some(a) => a.to_string(),
                    None => t.short_name(),
                }
            }
        }
    }
    pub fn is_value_type(&self) -> bool {
        use Ty::*;
        matches!(
            self,
            Bool | Char | Byte | SByte | Short | UShort | Int | UInt | Long | ULong | Single | Double | Decimal | BigInt | DateTime | TimeSpan | Guid | Switch | Enum(_) | Nullable(_) | Void
        )
    }
    pub fn base_name(&self) -> Option<String> {
        use Ty::*;
        Some(match self {
            Object => return None,
            Enum(_) => "System.Enum".into(),
            Array(_) => "System.Array".into(),
            Class(c) => match (&c.base, &c.base_native) {
                (Some(b), _) => b.name.to_string(),
                (_, Some(n)) => n.full_name(),
                _ => "System.Object".into(),
            },
            Type => "System.Reflection.TypeInfo".into(),
            t if t.is_value_type() => "System.ValueType".into(),
            Named(n) if type_info(n).is_some_and(|i| !i.base.is_empty()) => type_info(n).unwrap().base.into(),
            Named(n) if n.ends_with("Exception") => Exception::new(n, "").type_names().get(1).map_or("System.Object".into(), |s| s.to_string()),
            Named(n) if n.ends_with("+Implementation") => n.trim_end_matches("+Implementation").into(),
            Named(n) if n.starts_with("System.Security.Cryptography.HMAC") && !n.ends_with(".HMAC") => "System.Security.Cryptography.HMAC".into(),
            Named(n) if matches!(&**n, "System.IO.FileInfo" | "System.IO.DirectoryInfo") => "System.IO.FileSystemInfo".into(),
            _ => "System.Object".into(),
        })
    }

    /// `-is`: whether a value is an instance of this type.
    pub fn is_instance(&self, v: &Value) -> bool {
        use Ty::*;
        if v.is_null() {
            return false;
        }
        match (self, v) {
            (Object, _) => return true,
            (PSObject, Value::Obj(o)) => return o.class.is_none(),
            (Hashtable, Value::Hash(h)) => return matches!(h.kind, HashKind::Hashtable | HashKind::OrderedTable),
            (Ordered, Value::Hash(h)) => return h.kind == HashKind::Ordered,
            (Class(c), Value::Obj(o)) => return o.class.as_ref().is_some_and(|k| k.derives_from(&c.name)),
            (Nullable(t), v) => return t.is_instance(v),
            (Array(t), Value::Array(a)) if a.kind == ArrKind::Array => return matches!(**t, Object) && matches!(a.elem, Object) || **t == a.elem,
            (Named(n), v) => {
                let l = n.rsplit('.').next().unwrap();
                match (l, v) {
                    ("Array", Value::Array(a)) => return a.kind == ArrKind::Array,
                    ("Enum", Value::Enum(..)) => return true,
                    ("ValueType", v) => return v.ty().is_value_type(),
                    ("IEnumerable", Value::Array(_) | Value::Hash(_) | Value::Str(_)) => return true,
                    ("IEnumerable", Value::Native(x)) => return x.enumerate().is_some(),
                    ("IList" | "ICollection", Value::Array(_)) => return true,
                    ("IDictionary" | "ICollection", Value::Hash(_)) => return true,
                    ("IComparable" | "IFormattable", v) if v.is_number() || matches!(v, Value::Date(_) | Value::Span(_)) => return true,
                    ("IComparable", Value::Str(_)) => return true,
                    ("PSCustomObject", Value::Obj(o)) => return o.is_custom(),
                    ("Attribute", Value::Obj(o)) if o.class.is_none() => return v.type_name().ends_with("Attribute"),
                    _ => {}
                }
                if let Value::Obj(o) = v {
                    if let Some(c) = &o.class {
                        return c.derives_from(n) || !o.base.borrow().is_null() && self.is_instance(&o.base.borrow());
                    }
                }
                return v.type_names().iter().any(|t| t.eq_ignore_ascii_case(n) || t.split('`').next() == Some(&**n));
            }
            (Type, Value::Type(_)) => return true,
            _ => {}
        }
        if let Value::Obj(o) = v {
            if !o.base.borrow().is_null() {
                return self.is_instance(&o.base.borrow());
            }
        }
        match v {
            Value::Native(_) => v.type_names().iter().any(|t| **t == self.full_name()),
            _ => v.ty() == *self,
        }
    }

    /// The value an unassigned `[T]$x` holds.
    pub fn default_value(&self) -> Value {
        use Ty::*;
        match self {
            Bool => Value::Bool(false),
            Char => Value::Char('\0'),
            Byte => Value::Byte(0),
            SByte => Value::SByte(0),
            Short => Value::Short(0),
            UShort => Value::UShort(0),
            Int => Value::Int(0),
            UInt => Value::UInt(0),
            Long => Value::Long(0),
            ULong => Value::ULong(0),
            Single => Value::Single(0.0),
            Double => Value::Double(0.0),
            Decimal => Value::Decimal(Default::default()),
            BigInt => Value::Big(Default::default()),
            DateTime => Value::Date(crate::datetime::DateTime::new(0, crate::datetime::Kind::Unspecified)),
            TimeSpan => Value::Span(0),
            Guid => Value::Guid([0; 16]),
            Enum(d) => Value::Enum(d.clone(), 0),
            Switch => Value::native(SwitchParam(false)),
            _ => Value::Null,
        }
    }
}

/// Parses text into the native type of `like` (`[version]"1.2" -lt "1.10"`).
pub fn parse_like(like: &Value, s: &str) -> Option<Value> {
    crate::dotnet::parse_native(&like.type_name(), s)
}

fn cast_err<T>(v: &Value, ty: &Ty, why: &str, id: &str) -> R<T> {
    let shown = match v {
        Value::Array(_) => "System.Object[]".to_string(),
        v => v.to_string_lossy(),
    };
    let tail = if why.is_empty() { String::new() } else { format!(" Error: \"{why}\"") };
    let msg = if !why.is_empty() {
        format!("Cannot convert value \"{shown}\" to type \"{}\".{tail}", ty.full_name())
    } else {
        format!("Cannot convert the \"{shown}\" value of type \"{}\" to type \"{}\".", if matches!(ty, Ty::Type) { "System.String".into() } else { v.type_name() }, ty.full_name())
    };
    crate::error::throw_cast(&msg, why, id)
}

fn to_int(v: &Value, ty: &Ty, min: i128, max: i128) -> R<i128> {
    let n: i128 = match v {
        Value::Null | Value::Empty => 0,
        Value::Int(i) => *i as i128,
        Value::Str(s) => {
            let t = s.trim();
            match if t.is_empty() { Some(Value::Int(0)) } else { num::parse_literal(t).or_else(|| num::parse_loose(t)) } {
                Some(n) => return to_int(&n, ty, min, max).or_else(|_| cast_err(v, ty, &format!("Value was either too large or too small for {}.", an(ty)), "InvalidCastFromStringToInteger")),
                None => return cast_err(v, ty, &format!("The input string '{s}' was not in a correct format."), "InvalidCastFromStringToInteger"),
            }
        }
        Value::Char(c) => *c as i128,
        Value::Bool(b) => *b as i128,
        Value::ULong(u) => *u as i128,
        Value::Double(_) | Value::Single(_) => {
            let d = num::round_even(num::to_f64(v).unwrap());
            if !d.is_finite() || d < min as f64 || d > max as f64 {
                return cast_err(v, ty, &format!("Value was either too large or too small for {}.", an(ty)), "InvalidCastIConvertible");
            }
            d as i128
        }
        Value::Decimal(d) => d.round_dp(0).to_i128().unwrap_or(i128::MAX),
        Value::Big(b) => b.to_i128().unwrap_or(i128::MAX),
        Value::Obj(_) if !matches!(v.unwrap_base(), Value::Obj(_)) => return to_int(&v.unwrap_base(), ty, min, max),
        Value::Array(a) if a.items.borrow().len() == 1 => return to_int(&a.items.borrow()[0].clone(), ty, min, max),
        Value::Native(n) if n.downcast::<SwitchParam>().is_some() => v.truthy() as i128,
        v => match v.as_i64() {
            Some(i) => i as i128,
            None => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
        },
    };
    if n < min || n > max {
        return cast_err(v, ty, &format!("Value was either too large or too small for {}.", an(ty)), "InvalidCastIConvertible");
    }
    Ok(n)
}
/// The parsed type name that an unknown type is reported with.
fn type_name_obj(name: &str) -> Value {
    let o = crate::value::obj("System.Management.Automation.Language.TypeName", [("FullName", Value::str(name)), ("Name", Value::str(name)), ("IsArray", Value::Bool(false)), ("IsGeneric", Value::Bool(name.contains('[')))]);
    if let Value::Obj(x) = &o {
        x.members.borrow_mut().set("ToString".into(), crate::value::Member::Note(Value::str(name)));
    }
    o
}

fn an(ty: &Ty) -> String {
    let n = ty.short_name();
    match ty {
        Ty::Int | Ty::Short | Ty::Long => format!("an {n}"),
        Ty::Char => "a character".into(),
        Ty::Byte => "an unsigned byte".into(),
        Ty::SByte => "a signed byte".into(),
        Ty::UInt | Ty::UShort | Ty::ULong => format!("a {n}"),
        _ => format!("a {n}"),
    }
}

impl Shell {
    /// Sets a property of a new object that is made from a table of values.
    fn fill(&mut self, c: &Rc<ClassDef>, o: &Value, name: &str, v: Value) -> R<()> {
        let own = c.chain().iter().any(|d| d.props.iter().any(|p| !p.is_static && p.name.eq_ignore_ascii_case(name)));
        if !own && self.try_member(o, name)?.is_none() {
            let list: Vec<String> = c.chain().iter().flat_map(|d| d.props.iter().filter(|p| !p.is_static && !p.hidden).map(|p| format!("[{} <{}>]", p.name, p.ty.full_name())).collect::<Vec<_>>()).collect();
            let msg = format!("Cannot create object of type \"{0}\". The property '{name}' was not found for the '{0}' object. The settable properties are: {1}.", c.name, list.join(", "));
            return throw("System.Management.Automation.PSInvalidCastException", msg, "ObjectCreationError", "InvalidArgument", Value::Null);
        }
        self.set_member(o, name, v)
    }

    /// Resolves a type name as written between brackets.
    pub fn resolve_type(&self, name: &str) -> Option<Ty> {
        let name = name.trim();
        if let Some(b) = name.strip_suffix("[]") {
            return Some(Ty::Array(Rc::new(self.resolve_type(b)?)));
        }
        if let Some(i) = name.rfind('[').filter(|i| name[i + 1..].strip_suffix(']').is_some_and(|c| !c.is_empty() && c.bytes().all(|b| b == b','))) {
            // `int[,]`
            let e = self.resolve_type(&name[..i])?;
            return Some(Ty::Named(format!("{}{}", e.full_name(), &name[i..]).into()));
        }
        if let Some(i) = name.find('[') {
            let inner = name[i + 1..].strip_suffix(']')?;
            let args: Option<Vec<Ty>> = split_args(inner).into_iter().map(|a| {
                // `[System.String, mscorlib]` names the assembly, too.
                let a = a.trim();
                self.resolve_type(match a.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
                    Some(x) => split_args(x)[0],
                    None => a,
                })
            }).collect();
            let mut args = args?;
            let g = name[..i].split('`').next().unwrap();
            let short = g.rsplit('.').next().unwrap().to_ascii_lowercase();
            return Some(match (short.as_str(), args.len()) {
                ("list" | "collection" | "ilist" | "icollection" | "observablecollection", 1) => Ty::List(Rc::new(args.pop()?)),
                ("dictionary" | "idictionary", 2) => {
                    let v = args.pop()?;
                    Ty::Dictionary(Rc::new((args.pop()?, v)))
                }
                ("nullable", 1) => Ty::Nullable(Rc::new(args.pop()?)),
                _ => {
                    let full = match self.lookup_type(g)? {
                        Ty::Named(n) => n,
                        _ => return None,
                    };
                    Ty::Generic(full, Rc::new(args))
                }
            });
        }
        let name = name.split('`').next().unwrap();
        self.lookup_type(name)
    }

    fn lookup_type(&self, name: &str) -> Option<Ty> {
        if let Some(t) = self.find_user_type(name) {
            return Some(t);
        }
        if let Some(t) = OWN.with(|o| o.borrow().iter().find(|x| x.0.eq_ignore_ascii_case(name)).map(|x| x.1.clone())) {
            return Some(t);
        }
        if let Some(t) = builtin(name) {
            return Some(t);
        }
        match name.to_ascii_lowercase().as_str() {
            "list" | "system.collections.generic.list" | "collections.generic.list" => return Some(Ty::List(Rc::new(Ty::Object))),
            "dictionary" | "system.collections.generic.dictionary" | "collections.generic.dictionary" => return Some(Ty::Dictionary(Rc::new((Ty::Object, Ty::Object)))),
            _ => {}
        }
        // `using namespace X`
        for ns in self.namespaces.borrow().iter() {
            if let Some(t) = builtin(&format!("{ns}.{name}")) {
                return Some(t);
            }
        }
        if name.contains('.') || name.contains("::") {
            return crate::binder::cmdlet_class(name).map(|n| Ty::Named(n.into()));
        }
        // Common short names resolve without a `using` in generic arguments.
        ["System.Collections.Generic", "System.Management.Automation"].iter().find_map(|ns| builtin(&format!("{ns}.{name}")).filter(|_| GENERIC_SHORT.iter().any(|g| g.eq_ignore_ascii_case(name))))
    }

    pub fn type_or_throw(&self, name: &str) -> R<Ty> {
        match self.resolve_type(name) {
            Some(t) => Ok(t),
            None => throw("System.Management.Automation.RuntimeException", format!("Unable to find type [{name}]."), "TypeNotFound", "InvalidOperation", type_name_obj(name)),
        }
    }

    /// Converts a value to a type with PowerShell's cast rules.
    pub fn convert(&mut self, v: &Value, ty: &Ty) -> R<Value> {
        use Ty::*;
        Ok(match ty {
            Object => match v {
                Value::Empty => Value::Null,
                v => v.clone(),
            },
            String => match v {
                Value::Str(_) => v.clone(),
                v => Value::Str(self.to_str(v)?),
            },
            Bool => match v {
                Value::Str(_) | Value::Bool(_) => Value::Bool(v.truthy()),
                v => Value::Bool(v.truthy()),
            },
            Int => match v {
                Value::Int(_) => v.clone(),
                v => Value::Int(to_int(v, ty, i32::MIN as i128, i32::MAX as i128)? as i32),
            },
            Byte => Value::Byte(to_int(v, ty, 0, 255)? as u8),
            SByte => Value::SByte(to_int(v, ty, -128, 127)? as i8),
            Short => Value::Short(to_int(v, ty, i16::MIN as i128, i16::MAX as i128)? as i16),
            UShort => Value::UShort(to_int(v, ty, 0, u16::MAX as i128)? as u16),
            UInt => Value::UInt(to_int(v, ty, 0, u32::MAX as i128)? as u32),
            Long => match v {
                Value::Date(d) => Value::Long(d.ticks),
                Value::Span(t) => Value::Long(*t),
                v => Value::Long(to_int(v, ty, i64::MIN as i128, i64::MAX as i128)? as i64),
            },
            ULong => Value::ULong(to_int(v, ty, 0, u64::MAX as i128)? as u64),
            BigInt => match num::to_big(&match v {
                Value::Str(s) => match s.trim().parse::<num_bigint::BigInt>() {
                    Ok(b) => Value::Big(Rc::new(b)),
                    Err(_) => num::parse_loose(s).unwrap_or(Value::Null),
                },
                v => v.unwrap_base(),
            }) {
                Some(b) => Value::Big(Rc::new(b)),
                None if v.is_null() => ty.default_value(),
                None => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
            },
            Single | Double | Decimal => {
                let n = match v {
                    Value::Null | Value::Empty => Value::Int(0),
                    Value::Str(s) => {
                        let t = s.trim();
                        match num::parse_loose(t) {
                            Some(n) => n,
                            None => return cast_err(v, ty, &format!("The input string '{s}' was not in a correct format."), if matches!(ty, Ty::Decimal) { "InvalidCastFromStringToDecimal" } else { "InvalidCastFromStringToDoubleOrSingle" }),
                        }
                    }
                    Value::Bool(b) => Value::Int(*b as i32),
                    Value::Char(c) => Value::Int(*c as i32),
                    Value::Array(a) if a.items.borrow().len() == 1 => {
                        let x = a.items.borrow()[0].clone();
                        return self.convert(&x, ty);
                    }
                    v => v.unwrap_base(),
                };
                let r = match ty {
                    Decimal => num::to_decimal(&n).map(Value::Decimal),
                    Double => match &n {
                        // Keep the shortest digits when widening a single.
                        Value::Single(f) => Some(Value::Double(*f as f64)),
                        n => num::to_f64(n).map(Value::Double),
                    },
                    _ => num::to_f64(&n).map(|d| Value::Single(d as f32)),
                };
                match r {
                    Some(r) => r,
                    None if n.is_number() && matches!(ty, Decimal) => return cast_err(v, ty, "Value was either too large or too small for a Decimal.", "InvalidCastIConvertible"),
                    None => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
                }
            }
            Char => match v {
                Value::Char(_) => v.clone(),
                Value::Str(s) if s.chars().count() == 1 => Value::Char(s.chars().next().unwrap()),
                Value::Str(_) => return cast_err(v, ty, "String must be exactly one character long.", "InvalidCastParseTargetInvocation"),
                Value::Null | Value::Empty => Value::Char('\0'),
                v => match to_int(v, ty, 0, 0xFFFF)? {
                    n => Value::Char(char::from_u32(n as u32).unwrap_or('\u{fffd}')),
                },
            },
            Switch => match v {
                Value::Native(n) if n.downcast::<SwitchParam>().is_some() => v.clone(),
                Value::Str(_) => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
                v => Value::native(SwitchParam(v.truthy())),
            },
            DateTime => match v {
                Value::Date(_) => v.clone(),
                Value::Str(s) => match crate::datetime::parse(s, &invariant()) {
                    Some(d) => Value::Date(d),
                    None => return cast_err(v, ty, &format!("The string '{s}' was not recognized as a valid DateTime."), "InvalidCastParseTargetInvocationWithFormatProvider"),
                },
                v => match v.as_i64() {
                    Some(t) => Value::Date(crate::datetime::DateTime::new(t, crate::datetime::Kind::Unspecified)),
                    None => match &v.unwrap_base() {
                        d @ Value::Date(_) => d.clone(),
                        _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
                    },
                },
            },
            TimeSpan => match v {
                Value::Span(_) => v.clone(),
                Value::Str(s) => match crate::datetime::parse_span(s) {
                    Some(t) => Value::Span(t),
                    None => return cast_err(v, ty, &format!("String '{s}' was not recognized as a valid TimeSpan."), "InvalidCastParseTargetInvocationWithFormatProvider"),
                },
                v if v.is_number() => Value::Span(to_int(v, &Ty::Long, i64::MIN as i128, i64::MAX as i128)? as i64),
                _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
            },
            Guid => match v {
                Value::Guid(_) => v.clone(),
                Value::Str(s) => match num::parse_guid(s) {
                    Some(g) => Value::Guid(g),
                    None => return cast_err(v, ty, "Unrecognized Guid format.", "InvalidCastParseTargetInvocation"),
                },
                _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
            },
            Type => match v {
                Value::Type(_) => v.clone(),
                Value::Null | Value::Empty => Value::Null,
                v => {
                    let s = v.to_str();
                    match self.resolve_type(&s) {
                        Some(t) => Value::Type(Rc::new(t)),
                        None => return cast_err(v, ty, "", "InvalidCastFromStringToType"),
                    }
                }
            },
            ScriptBlock => match v {
                Value::Block(_) => v.clone(),
                Value::Null | Value::Empty => Value::Null,
                _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
            },
            Hashtable | Ordered => {
                let want = if matches!(ty, Ordered) { HashKind::Ordered } else { HashKind::Hashtable };
                match v {
                    Value::Null | Value::Empty => Value::Null,
                    Value::Hash(h) if h.kind == want => v.clone(),
                    Value::Hash(h) => {
                        let n = PsHash::new(want);
                        for (k, v) in h.entries() {
                            n.set(k, v);
                        }
                        Value::hash(n)
                    }
                    _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
                }
            }
            PSObject => match v {
                Value::Hash(h) => {
                    let o = PsObject::custom();
                    for (k, v) in h.entries() {
                        let k = k.to_str();
                        if k.eq_ignore_ascii_case("PSTypeName") {
                            o.add_type(&v.to_str());
                        } else {
                            o.set(&k, v);
                        }
                    }
                    Value::Obj(Rc::new(o))
                }
                Value::Empty => Value::Null,
                v => v.clone(),
            },
            Void => Value::Empty,
            ArrayList => match v {
                Value::Array(a) if a.kind == ArrKind::ArrayList => v.clone(),
                Value::Null | Value::Empty => Value::Null,
                v => Value::list(ArrKind::ArrayList, Ty::Object, v.to_vec()),
            },
            List(t) => match v {
                Value::Array(a) if a.kind == ArrKind::List && a.elem == **t => v.clone(),
                Value::Null | Value::Empty => Value::Null,
                v => {
                    let items = self.convert_all(v.to_vec(), t)?;
                    Value::list(ArrKind::List, (**t).clone(), items)
                }
            },
            Array(t) => match v {
                Value::Null | Value::Empty => Value::Null,
                Value::Array(a) if a.kind == ArrKind::Array && (matches!((&a.elem, &**t), (Object, Object)) || !matches!(a.elem, Object) && a.elem == **t) => v.clone(),
                Value::Str(s) if matches!(**t, Char) => Value::typed_array(Char, s.chars().map(Value::Char).collect()),
                v => {
                    let items = match v.enumerate() {
                        Some(e) => e,
                        None => vec![v.clone()],
                    };
                    let items = if matches!(**t, Object | PSObject) {
                        items
                    } else {
                        match self.convert_all(items, t) {
                            // A single value is reported with the array type.
                            Err(Flow::Throw(e)) if v.enumerate().is_none() => return cast_err(v, ty, &e.message(), "InvalidCastExceptionScalarToArray"),
                            r => r?,
                        }
                    };
                    Value::typed_array((**t).clone(), items)
                }
            },
            Nullable(t) => match v {
                Value::Null | Value::Empty => Value::Null,
                Value::Str(s) if s.is_empty() => Value::Null,
                v => self.convert(v, t)?,
            },
            Enum(d) => match v {
                Value::Enum(e, _) if e.name == d.name => v.clone(),
                Value::Enum(_, n) => Value::Enum(d.clone(), *n),
                Value::Str(s) => match d.parse(s) {
                    Some(n) => Value::Enum(d.clone(), n),
                    None => {
                        let why = d.mismatch(s);
                        return cast_err(v, ty, &why, "SubstringDisambiguationEnumParseThrewAnException");
                    }
                },
                Value::Array(a) if d.flags => {
                    let mut n = 0;
                    let items = a.items.borrow().clone();
                    for x in &items {
                        if let Value::Enum(_, m) = self.convert(x, ty)? {
                            n |= m;
                        }
                    }
                    Value::Enum(d.clone(), n)
                }
                Value::Null | Value::Empty => return cast_err(&Value::str("null"), ty, "Null cannot be converted to an enumeration value.", "nullToEnumInvalidCast"),
                v => {
                    let n = to_int(v, ty, i64::MIN as i128, i64::MAX as i128)? as i64;
                    if !d.flags && !d.members.iter().any(|m| m.1 == n) {
                        return cast_err(
                            v,
                            ty,
                            &format!("The enumeration value {n} is not defined."),
                            "InvalidCastFromIntegerToEnum",
                        );
                    }
                    Value::Enum(d.clone(), n)
                }
            },
            Class(c) => {
                if ty.is_instance(v) || v.is_null() {
                    return Ok(if v.is_null() { Value::Null } else { v.clone() });
                }
                if let Value::Hash(h) = v {
                    let o = self.new_instance(c, &[])?;
                    for (k, v) in h.entries() {
                        self.fill(c, &o, &k.to_str(), v)?;
                    }
                    return Ok(o);
                }
                if let Value::Obj(p) = v {
                    if p.class.is_none() {
                        let o = self.new_instance(c, &[])?;
                        let m: Vec<_> = p.members.borrow().0.clone();
                        for (k, _) in m {
                            let x = self.get_member(v, &k)?;
                            self.fill(c, &o, &k, x)?;
                        }
                        return Ok(o);
                    }
                }
                match self.new_instance(c, std::slice::from_ref(v)) {
                    Ok(o) => o,
                    Err(Flow::Throw(e)) => return cast_err(v, ty, &e.message(), "InvalidCastConstructorTargetInvocation"),
                    Err(e) => return Err(e),
                }
            }
            Dictionary(kv) => match v {
                Value::Hash(h) if h.kind == HashKind::Dictionary => v.clone(),
                Value::Hash(h) => {
                    let mut n = PsHash::new(HashKind::Dictionary);
                    n.kv = Some(Box::new((**kv).clone()));
                    for (k, x) in h.entries() {
                        n.set(self.convert(&k, &kv.0)?, self.convert(&x, &kv.1)?);
                    }
                    Value::hash(n)
                }
                Value::Null | Value::Empty => Value::Null,
                _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
            },
            Named(_) | Generic(..) => {
                if v.is_null() {
                    return Ok(Value::Null);
                }
                if ty.is_instance(v) {
                    return Ok(v.unwrap_base());
                }
                if let (Value::Block(b), true) = (v, crate::script::is_delegate(ty)) {
                    let d = crate::script::ScriptBlock { ast: b.ast.clone(), bound: RefCell::new(b.bound.borrow().clone()), module: RefCell::new(b.module.borrow().clone()), free: b.free.clone(), filter: b.filter, this: RefCell::new(b.this.borrow().clone()), delegate: Some(Rc::new(ty.clone())) };
                    return Ok(Value::Block(Rc::new(d)));
                }
                match crate::dotnet::convert_named(self, v, ty) {
                    Some(Err(Flow::Throw(e))) if e.exception.as_native::<Exception>().is_some_and(|x| x.is_a("System.Text.RegularExpressions.RegexParseException")) => {
                        return cast_err(v, ty, &e.message(), "InvalidCastFromStringToRegex");
                    }
                    Some(Err(Flow::Throw(e))) if e.exception.as_native::<Exception>().is_some_and(|x| x.is_a("System.ArgumentException") || x.is_a("System.FormatException")) => {
                        return cast_err(v, ty, &e.message(), "InvalidCastParseTargetInvocation");
                    }
                    Some(r) => r?,
                    None => {
                        // A class of another crate may have a constructor for text.
                        if let (Value::Str(_), Named(n)) = (v, ty) {
                            for f in self.ext.constructors.clone() {
                                match f(self, n, std::slice::from_ref(v)) {
                                    Some(Ok(o)) => return Ok(o),
                                    Some(Err(Flow::Throw(e))) => return cast_err(v, ty, &e.message(), "InvalidCastConstructorTargetInvocation"),
                                    Some(Err(e)) => return Err(e),
                                    None => {}
                                }
                            }
                        }
                        // An object may be what a constructor asks for.
                        if let (Value::Native(_), Named(_)) = (v, ty) {
                            if let Some(Ok(o)) = crate::dotnet::construct(self, &Rc::new(ty.clone()), std::slice::from_ref(v)) {
                                return Ok(o);
                            }
                        }
                        // Keys and note properties fill a new object.
                        let fields: Vec<(Rc<str>, Value)> = match v {
                            Value::Hash(h) => h.entries().into_iter().map(|(k, x)| (k.to_str(), x)).collect(),
                            Value::Obj(o) if o.is_custom() => {
                                let names: Vec<Rc<str>> = o.members.borrow().0.iter().map(|m| m.0.clone()).collect();
                                let mut f = Vec::with_capacity(names.len());
                                for n in names {
                                    let x = self.get_member(v, &n)?;
                                    f.push((n, x));
                                }
                                f
                            }
                            _ => return cast_err(v, ty, "", "ConvertToFinalInvalidCastException"),
                        };
                        let Ok(o) = self.construct(&Rc::new(ty.clone()), &[]) else {
                            return cast_err(v, ty, "", "ConvertToFinalInvalidCastException");
                        };
                        for (k, x) in fields {
                            self.set_member(&o, &k, x)?;
                        }
                        o
                    }
                }
            }
        })
    }

    pub fn convert_all(&mut self, v: Vec<Value>, t: &Ty) -> R<Vec<Value>> {
        if matches!(t, Ty::Object) {
            return Ok(v);
        }
        v.iter().map(|x| self.convert(x, t)).collect()
    }

    /// String conversion that honours script-defined ToString().
    /// Text as `ToString()` gives it, for output and formatting.
    pub fn to_text(&mut self, v: &Value) -> R<Rc<str>> {
        match v {
            Value::Type(t) => Ok(t.full_name().into()),
            v => self.to_str(v),
        }
    }

    pub fn to_str(&mut self, v: &Value) -> R<Rc<str>> {
        match v {
            Value::Str(s) => Ok(s.clone()),
            Value::Obj(o) => {
                if let Some(m) = o.members.borrow().get("ToString").cloned() {
                    match m {
                        Member::Method(sb) => {
                            let r = self.call_script_method(&sb, v, &[])?;
                            return Ok(r.to_str());
                        }
                        Member::Note(n) | Member::Prop(n) if o.class.is_none() => return Ok(n.to_str()),
                        _ => {}
                    }
                }
                if o.class.is_some() {
                    if let Some(r) = self.call_class_method(v, "ToString", &[])? {
                        return Ok(r.to_str());
                    }
                }
                Ok(v.to_str())
            }
            Value::Array(a) => {
                let items = a.items.borrow().clone();
                let ofs = match self.get_var("OFS") {
                    Some(o) => o.to_str(),
                    None => Rc::from(" "),
                };
                let mut s = String::new();
                for (i, x) in items.iter().enumerate() {
                    if i > 0 {
                        s.push_str(&ofs);
                    }
                    match x {
                        Value::Array(_) => s.push_str(&x.type_name()),
                        Value::Type(t) => s.push_str(&t.full_name()),
                        Value::Obj(o) if o.is_plain() => {}
                        x => s.push_str(&*self.to_str(x)?),
                    }
                }
                Ok(s.into())
            }
            v => Ok(v.to_ps_str()),
        }
    }
}

const GENERIC_SHORT: [&str; 0] = [];

pub fn decimal_from(v: &Value) -> Option<Decimal> {
    num::to_decimal(v)
}

/// `$null`-safe helper used where an error record is built from a value.
pub fn as_error_record(v: &Value) -> Option<Rc<ErrorRecord>> {
    match v {
        Value::Native(n) => n.downcast::<ErrorRecord>().map(|e| Rc::new(e.clone())),
        _ => None,
    }
}
