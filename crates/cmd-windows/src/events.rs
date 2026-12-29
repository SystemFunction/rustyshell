//! Get-WinEvent and New-WinEvent.

use crate::evt::*;
use crate::sid::Sid;
use rsh_core::datetime;
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::format::{register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::text::Wildcard;
use rsh_core::value::*;
use std::cell::Cell;
use std::rc::Rc;
use windows::Win32::System::Diagnostics::Etw::{EventRegister, EventUnregister, EventWrite, EVENT_DATA_DESCRIPTOR, EVENT_DESCRIPTOR, REGHANDLE};
use windows::Win32::System::EventLog::*;

pub const COMMANDS: &[(&str, CmdletEntry)] = &[("get-winevent", CmdletEntry::New(|| Box::<GetEvents>::default())), ("new-winevent", CmdletEntry::New(|| Box::<NewEvent>::default()))];

const MAX_LOGS: usize = 256;

static VIEWS: &[ViewDef] = &[
    ViewDef {
        types: &["System.Diagnostics.Eventing.Reader.EventLogRecord"],
        group: Some(("   ProviderName: ", Get::P("ProviderName"))),
        kind: ViewKind::Table {
            cols: &[
                rsh_core::format::col("TimeCreated", 25, Get::P("TimeCreated")),
                rsh_core::format::rcol("Id", 8, Get::P("Id")),
                rsh_core::format::col("LevelDisplayName", 16, Get::P("LevelDisplayName")),
                rsh_core::format::col("Message", 0, Get::P("Message")),
            ],
            autosize: false,
        },
    },
    ViewDef {
        types: &["System.Diagnostics.Eventing.Reader.EventLogConfiguration"],
        group: None,
        kind: ViewKind::Table {
            cols: &[
                rsh_core::format::col("LogMode", 9, Get::P("LogMode")),
                rsh_core::format::rcol("MaximumSizeInBytes", 18, Get::P("MaximumSizeInBytes")),
                rsh_core::format::rcol("RecordCount", 11, Get::P("RecordCount")),
                rsh_core::format::col("LogName", 0, Get::P("LogName")),
            ],
            autosize: false,
        },
    },
    ViewDef {
        types: &["System.Diagnostics.Eventing.Reader.ProviderMetadata"],
        group: None,
        kind: ViewKind::List(&[
            rsh_core::format::col("Name", 0, Get::P("Name")),
            rsh_core::format::col("LogLinks", 0, Get::P("LogLinks")),
            rsh_core::format::col("Opcodes", 0, Get::P("Opcodes")),
            rsh_core::format::col("Tasks", 0, Get::P("Tasks")),
        ]),
    },
];

/// Loads views and type data with the first command that needs them.
pub fn prepare(sh: &mut Shell) {
    if sh.ext.get::<Cell<bool>>("evt-ready").replace(true) {
        return;
    }
    register_views(VIEWS);
    for (t, p) in [
        ("EventLogConfiguration", &["LogName", "MaximumSizeInBytes", "RecordCount", "LogMode"][..]),
        ("EventLogRecord", &["TimeCreated", "ProviderName", "Id", "Message"]),
        ("ProviderMetadata", &["Name", "LogLinks"]),
    ] {
        sh.state.display_sets.insert(format!("{READER}{t}").to_ascii_lowercase(), p.iter().map(|p| Rc::from(*p)).collect());
    }
    sh.state.type_data.entry(format!("{READER}ProviderMetadata").to_ascii_lowercase()).or_default().set("ProviderName".into(), Member::Alias("Name".into()));
}

// ---- errors ----------------------------------------------------------------------

fn plain(msg: String, id: &str, cat: &str, target: Value) -> ErrorRecord {
    ErrorRecord::new("System.Exception", msg, id, cat, target)
}

fn stop<T>(msg: String, id: &str, cat: &str, target: Value) -> R<T> {
    Err(Flow::Throw(Rc::new(plain(msg, id, cat, target))))
}

/// Error about an object the API could not open.
fn unavailable(e: &windows::core::Error, msg: String, id: &str) -> ErrorRecord {
    let mut x = Exception::new("System.Exception", &msg);
    x.inner = Some(exception(e));
    ErrorRecord::from_exception(Value::native(x), id, "NotSpecified", Value::Null)
}

fn log_unavailable(log: &str, e: &windows::core::Error) -> ErrorRecord {
    let x = exception(e);
    let why = x.as_native::<Exception>().map(|x| x.message.borrow().to_string()).unwrap_or_default();
    unavailable(e, format!("To access the '{log}' log start PowerShell with elevated user rights.  Error: {why}"), "LogInfoUnavailable")
}

fn provider_unavailable(name: &str, e: &windows::core::Error) -> ErrorRecord {
    unavailable(e, format!("Could not retrieve information about the {name} provider. Error: {}.", message(e)), "ProviderMetadataUnavailable")
}

// ---- Get-WinEvent ----------------------------------------------------------------

#[derive(Default)]
struct GetEvents {
    /// Logs, providers or paths collected from the pipeline.
    names: Vec<Rc<str>>,
}

/// Providers wanted from each log, both in lower case.
type ByLog = Vec<(String, Vec<String>)>;

struct Query<'a, 'b> {
    cx: &'a mut Cx<'b>,
    sess: Rc<Session>,
    computer: Rc<str>,
    oldest: bool,
    force: bool,
    xpath: Rc<str>,
}

fn matches(pattern: &str, w: &Wildcard, name: &str) -> bool {
    if Wildcard::has_wildcards(pattern) { w.is_match(name) } else { pattern.eq_ignore_ascii_case(name) }
}

impl Query<'_, '_> {
    fn no_logs(&self, pattern: &str, target: Value) -> ErrorRecord {
        plain(format!("There is not an event log on the {} computer that matches \"{pattern}\".", self.computer), "NoMatchingLogsFound", "ObjectNotFound", target)
    }
    fn no_providers(&self, pattern: &str, target: Value) -> ErrorRecord {
        plain(format!("There is not an event provider on the {} computer that matches \"{pattern}\".", self.computer), "NoMatchingProvidersFound", "ObjectNotFound", target)
    }

    fn list_logs(&mut self) -> R<()> {
        let all = self.sess.logs().or_else(ended)?;
        for p in self.cx.args.strs("ListLog") {
            let (w, wild) = (Wildcard::new(&p, true), Wildcard::has_wildcards(&p));
            let mut found = false;
            for n in all.iter().filter(|n| matches(&p, &w, n)) {
                self.cx.sh.check_interrupt()?;
                let c = Channel::open(&self.sess, n).and_then(|mut c| {
                    if !self.force && wild && c.direct() {
                        return Ok(None);
                    }
                    found = true;
                    c.read_state(&self.sess)?;
                    Ok(Some(c))
                });
                match c {
                    Ok(Some(c)) => self.cx.write(Value::native(c))?,
                    Ok(None) => {}
                    Err(e) if code(&e) == 5 => {
                        let mut x = Exception::new("System.UnauthorizedAccessException", &format!("Access denied for log: '{n}'."));
                        x.inner = Some(exception(&e));
                        self.cx.error(ErrorRecord::from_exception(Value::native(x), "LogInfoNoAccess", "PermissionDenied", Value::str(n)))?;
                    }
                    Err(e) => self.cx.error(log_unavailable(n, &e))?,
                }
            }
            if !found {
                let e = self.no_logs(&p, Value::Null);
                self.cx.error(e)?;
            }
        }
        Ok(())
    }

    fn list_providers(&mut self) -> R<()> {
        let all = self.sess.providers().or_else(ended)?;
        for p in self.cx.args.strs("ListProvider") {
            let w = Wildcard::new(&p, true);
            let mut found = false;
            for n in all.iter().filter(|n| matches(&p, &w, n)) {
                self.cx.sh.check_interrupt()?;
                match self.sess.provider(n) {
                    Ok(p) => {
                        found = true;
                        self.cx.write(Value::native(p))?;
                    }
                    Err(e) => self.cx.error(provider_unavailable(n, &e))?,
                }
            }
            if !found {
                let e = self.no_providers(&p, Value::Null);
                self.cx.error(e)?;
            }
        }
        Ok(())
    }

    /// Reports a log that cannot be read in the wanted direction.
    fn check_log(&mut self, name: &str) -> R<()> {
        match Channel::open(&self.sess, name) {
            Err(e) if matches!(code(&e), 2 | 15002 | 15007) => {
                let e = self.no_logs(name, Value::str(name));
                self.cx.error(e)
            }
            Err(e) => self.cx.error(log_unavailable(name, &e)),
            Ok(c) if !self.oldest && c.direct() => stop(
                format!("The {name} event log can be read only in the forward chronological order because it is an analytical or a debug log. To see events from the {name} event log, use the Oldest parameter in the command."),
                "SpecifyOldestForLog",
                "InvalidArgument",
                Value::str(name),
            ),
            Ok(_) => Ok(()),
        }
    }

    fn check_file(&self, name: &str) -> R<()> {
        let l = name.to_ascii_lowercase();
        if self.oldest || !(l.ends_with(".etl") || l.ends_with(".evt")) {
            return Ok(());
        }
        stop(
            format!("The {name} event log file can be read only in the forward chronological order because it is an .etl or an .evt file. To see events from the {name} event log, use the Oldest parameter in the command."),
            "SpecifyOldestForEtlEvt",
            "InvalidArgument",
            Value::str(name),
        )
    }

    fn find_logs(&mut self, patterns: &[Rc<str>]) -> R<Vec<String>> {
        let all = self.sess.logs().or_else(ended)?;
        let mut o: Vec<String> = Vec::new();
        for p in patterns {
            let (w, wild) = (Wildcard::new(p, true), Wildcard::has_wildcards(p));
            let mut found = false;
            for n in all.iter().filter(|n| matches(p, &w, n)) {
                let direct = match Channel::open(&self.sess, n) {
                    Ok(c) => c.direct(),
                    Err(e) => {
                        self.cx.error(log_unavailable(n, &e))?;
                        continue;
                    }
                };
                if direct {
                    if wild && !self.force {
                        continue;
                    }
                    self.check_log(n)?;
                }
                let l = n.to_lowercase();
                if !o.contains(&l) {
                    o.push(l);
                }
                found = true;
            }
            if !found {
                let e = self.no_logs(p, Value::Str(p.clone()));
                self.cx.error(e)?;
            }
        }
        Ok(o)
    }

    /// Logs the matching providers write to.
    fn find_providers(&mut self, patterns: &[Rc<str>]) -> R<ByLog> {
        let all = self.sess.providers().or_else(ended)?;
        let mut o: ByLog = Vec::new();
        for p in patterns {
            let w = Wildcard::new(p, true);
            let mut found = false;
            for n in all.iter().filter(|n| matches(p, &w, n)) {
                self.cx.sh.check_interrupt()?;
                self.cx.sh.verbose(&format!("Found matching provider: {n}"))?;
                found = true;
                let m = match self.sess.provider(n) {
                    Ok(m) => m,
                    Err(e) => {
                        self.cx.error(provider_unavailable(n, &e))?;
                        continue;
                    }
                };
                let low = n.to_lowercase();
                for log in m.log_names() {
                    let l = log.to_lowercase();
                    if let Some(x) = o.iter_mut().find(|x| x.0 == l) {
                        if !x.1.contains(&low) {
                            x.1.push(low.clone());
                            self.cx.sh.verbose(&format!("The {n} provider writes events to the {log} log."))?;
                        }
                        continue;
                    }
                    match Channel::open(&self.sess, &log) {
                        Ok(c) if c.direct() => {
                            if !self.force {
                                continue;
                            }
                            self.check_log(&log)?;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            self.cx.error(provider_unavailable(n, &e))?;
                            break;
                        }
                    }
                    self.cx.sh.verbose(&format!("The {n} provider writes events to the {log} log."))?;
                    o.push((l, vec![low.clone()]));
                }
            }
            if !found {
                let e = self.no_providers(p, Value::Str(p.clone()));
                self.cx.error(e)?;
            }
        }
        Ok(o)
    }

    /// Log files named by a path that may have wildcards.
    fn files(&mut self, path: &str) -> R<Vec<String>> {
        let found = match self.cx.sh.expand_path(path, false, true) {
            Ok(f) => f,
            Err(Flow::Throw(e)) => {
                // Errors about the path have no identifier of their own.
                self.cx.error(ErrorRecord::from_exception(e.exception.clone(), "", "ObjectNotFound", Value::str(path)))?;
                return Ok(vec![]);
            }
            Err(e) => return Err(e),
        };
        let mut o = Vec::new();
        for l in found {
            if !l.is_fs() {
                self.cx.error(plain(format!("The {path} path does not appear to be a valid log file path. Specify a valid file system path."), "NotAFileSystemPath", "InvalidArgument", Value::str(path)))?;
                continue;
            }
            let low = l.path.to_ascii_lowercase();
            if ![".evt", ".evtx", ".etl"].iter().any(|x| low.ends_with(x)) {
                if !Wildcard::has_wildcards(path) {
                    self.cx.error(plain(
                        format!("The {} file does not appear to be a valid log file. Specify only .evtx, .etl, or .evt files as values of the Path parameter.", l.path),
                        "NotALogFile",
                        "InvalidArgument",
                        Value::str(path),
                    ))?;
                }
                continue;
            }
            self.check_file(&l.path)?;
            o.push(l.path.to_lowercase());
        }
        Ok(o)
    }

    fn read(&mut self, path: Option<&str>, q: &str, mut flags: u32) -> R<()> {
        flags |= if self.oldest { EvtQueryForwardDirection.0 } else { EvtQueryReverseDirection.0 };
        let max = self.cx.args.val("MaxEvents").as_i64().map_or(usize::MAX, |n| n as usize);
        let mut r = self.sess.query(path, q, flags).or_else(ended)?;
        let mut n = 0;
        while n < max {
            match r.read(max - n) {
                Ok(Some(e)) => self.cx.write(Value::native(e))?,
                Ok(None) => break,
                Err(e) => {
                    self.cx.error(ErrorRecord::from_exception(exception(&e), &message(&e), "NotSpecified", Value::Null))?;
                    break;
                }
            }
            n += 1;
            if n % 64 == 0 {
                self.cx.sh.check_interrupt()?;
            }
        }
        if n == 0 {
            self.cx.error(plain("No events were found that match the specified selection criteria.".into(), "NoMatchingEventsFound", "ObjectNotFound", Value::Null))?;
        }
        Ok(())
    }

    /// Structured query over several logs or files.
    fn structured(&mut self, parts: &[(String, String)], flags: u32) -> R<()> {
        let mut q = "<QueryList>".to_string();
        for (i, (log, x)) in parts.iter().enumerate() {
            q += &format!("<Query Id=\"{i}\" Path=\"{log}\"><Select Path=\"{log}\">{x}</Select></Query>");
        }
        q += "</QueryList>";
        self.cx.sh.verbose(&format!("Constructed structured query:\n{q}."))?;
        self.read(None, &q, flags | EvtQueryTolerateQueryErrors.0)
    }

    fn by_log(&mut self, names: &[Rc<str>]) -> R<()> {
        let logs = self.find_logs(names)?;
        let x = self.xpath.clone();
        match &logs[..] {
            [] => Ok(()),
            [l] => self.read(Some(l), &x, EvtQueryChannelPath.0),
            l if l.len() > MAX_LOGS => {
                stop(format!("Log count ({}) is exceeded Windows Event Log API limit ({MAX_LOGS}). Adjust filter to return less log names.", l.len()), "LogCountLimitExceeded", "LimitsExceeded", Value::Null)
            }
            l => {
                let p: Vec<_> = l.iter().map(|l| (l.clone(), x.to_string())).collect();
                self.structured(&p, EvtQueryChannelPath.0)
            }
        }
    }

    fn by_provider(&mut self, names: &[Rc<str>]) -> R<()> {
        let logs = self.find_providers(names)?;
        let x = self.xpath.clone();
        // The filter of the user and the providers must both match.
        let filter = |p: &[String]| {
            let pred = provider_test(p);
            match x.rfind(']') {
                Some(i) if &*x != "*" => format!("{} and {pred}{}", &x[..i], &x[i..]),
                _ => format!("{x}[{pred}]"),
            }
        };
        match &logs[..] {
            [] => Ok(()),
            [(l, p)] => {
                self.cx.sh.verbose(&format!("Log {l} will be queried"))?;
                self.read(Some(l), &filter(p), EvtQueryChannelPath.0)
            }
            l => {
                let p: Vec<_> = l.iter().map(|(l, p)| (l.clone(), filter(p))).collect();
                self.structured(&p, EvtQueryChannelPath.0)
            }
        }
    }

    fn by_file(&mut self, paths: &[Rc<str>]) -> R<()> {
        let mut files = Vec::new();
        for p in paths {
            for f in self.files(p)? {
                self.cx.sh.verbose(&format!("Found file {f}"))?;
                files.push(f);
            }
        }
        let x = self.xpath.clone();
        match &files[..] {
            [] => Ok(()),
            [f] => self.read(Some(f), &x, EvtQueryFilePath.0),
            l => {
                let p: Vec<_> = l.iter().map(|f| (format!("file://{f}"), x.to_string())).collect();
                self.structured(&p, EvtQueryFilePath.0)
            }
        }
    }

    fn by_xml(&mut self) -> R<()> {
        let v = self.cx.args.val("FilterXml");
        let q = match self.cx.sh.try_member(&v, "OuterXml") {
            Ok(Some(x)) if !x.is_null() => x.to_string_lossy(),
            _ => v.to_string_lossy(),
        };
        if !self.oldest {
            for p in selected(&q) {
                if p.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("file://")) {
                    self.check_file(&p)?;
                } else {
                    self.check_log(&p)?;
                }
            }
        }
        self.read(None, &q, EvtQueryChannelPath.0)
    }

    fn by_hash(&mut self) -> R<()> {
        let list = self.cx.args.vec("FilterHashtable");
        for h in list.iter().filter_map(hash) {
            for (k, v) in h.entries() {
                if v.is_null() || matches!(&v, Value::Array(a) if a.items.borrow().iter().any(|x| x.is_null())) {
                    return stop(format!("A null value was encountered in the {} hash table key. Null values are not permitted.", k.to_str()), "NullNotAllowedInHashtable", "InvalidArgument", k);
                }
            }
        }
        let (mut q, mut id) = ("<QueryList>".to_string(), 0);
        for h in list.iter().filter_map(hash) {
            self.hash_query(&h, &mut q, &mut id)?;
        }
        q += "</QueryList>";
        self.cx.sh.verbose(&format!("Constructed structured query:\n{q}."))?;
        self.read(None, &q, EvtQueryFilePath.0 | EvtQueryTolerateQueryErrors.0)
    }

    fn hash_query(&mut self, h: &PsHash, out: &mut String, id: &mut u32) -> R<()> {
        let texts = |v: Option<Value>| -> Option<Vec<Rc<str>>> { v.map(|v| each(&v).iter().map(|x| x.to_str()).collect()) };
        let (logs, paths, providers) = (texts(h.get(&Value::str("LogName"))), texts(h.get(&Value::str("Path"))), texts(h.get(&Value::str("ProviderName"))));
        if logs.is_none() && paths.is_none() && providers.is_none() {
            return stop("You must specify at least one Log, Provider or Path key-value pair.".into(), "LogProviderOrPathNeeded", "InvalidArgument", Value::Null);
        }
        // Log or file, then the test for the providers.
        let mut from: Vec<(String, String)> = Vec::new();
        let only = logs.is_none() && paths.is_none();
        for l in self.find_logs(&logs.unwrap_or_default())? {
            from.push((l, String::new()));
        }
        for p in paths.unwrap_or_default() {
            for f in self.files(&p)? {
                from.push((format!("file://{f}"), String::new()));
            }
        }
        if let Some(p) = providers {
            let by = self.find_providers(&p)?;
            if only {
                from = by.iter().map(|(l, p)| (l.clone(), provider_test(p))).collect();
            } else {
                let mut every: Vec<String> = Vec::new();
                for n in by.iter().flat_map(|x| &x.1) {
                    if !every.contains(n) {
                        every.push(n.clone());
                    }
                }
                let before = from.len();
                let mut keep = Vec::new();
                for (l, _) in from {
                    if l.starts_with("file://") {
                        keep.push((l, provider_test(&every)));
                    } else if let Some(x) = by.iter().find(|x| x.0 == l) {
                        keep.push((l, provider_test(&x.1)));
                    } else {
                        self.cx.sh.verbose(&format!("The specified providers do not write events to the {l} log. This log will be ignored."))?;
                    }
                }
                if before > keep.len() && keep.is_empty() {
                    self.cx.error(plain("The specified providers do not write events to any of the specified logs.".into(), "LogsAndProvidersDontOverlap", "InvalidArgument", Value::Null))?;
                }
                from = keep;
            }
        }
        if from.is_empty() {
            return Ok(());
        }
        let test = self.test(h)?;
        let suppress = match h.get(&Value::str("SuppressHashFilter")) {
            Some(Value::Hash(s)) => self.test(&s)?,
            _ => String::new(),
        };
        for (l, p) in from {
            let all: Vec<&str> = [p.as_str(), test.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
            let all = if all.is_empty() { String::new() } else { format!("[{}]", all.join(" and ")) };
            *out += &format!("<Query Id=\"{id}\" Path=\"{l}\"><Select Path=\"{l}\">*{all}</Select>");
            if !suppress.is_empty() {
                *out += &format!("<Suppress>*[{suppress}]</Suppress>");
            }
            *out += "</Query>";
            *id += 1;
        }
        Ok(())
    }

    /// Conditions of a filter table.
    fn test(&mut self, h: &PsHash) -> R<String> {
        let mut o: Vec<String> = Vec::new();
        let mut timed = false;
        let either = |v: &Value, f: &dyn Fn(&str) -> String| {
            let p: Vec<String> = each(v).iter().map(|x| f(&x.to_str())).collect();
            if matches!(v, Value::Array(_)) { format!("({})", p.join(" or ")) } else { p.concat() }
        };
        for (k, v) in h.entries() {
            let name = k.to_str();
            match name.to_ascii_lowercase().as_str() {
                "logname" | "path" | "providername" | "suppresshashfilter" => {}
                "id" => o.push(either(&v, &|x| format!("(System/EventID={x})"))),
                "level" => o.push(either(&v, &|x| format!("(System/Level={x})"))),
                "keywords" => {
                    let (mut mask, mut any) = (0i64, matches!(v, Value::Array(_)));
                    for x in each(&v) {
                        let t = x.to_str();
                        match t.trim().parse::<i64>() {
                            Ok(n) => (mask, any) = (mask | n, true),
                            Err(_) => self.cx.error(plain(format!("Invalid value '{t}' specified for keyword."), "KeywordLongExpected", "InvalidArgument", Value::Null))?,
                        }
                    }
                    if any {
                        o.push(format!("System[band(Keywords,{mask})]"));
                    }
                }
                "starttime" | "endtime" if timed => {}
                "starttime" | "endtime" => {
                    timed = true;
                    let mut p = Vec::new();
                    let mut bad = false;
                    for (key, op) in [("StartTime", "&gt;="), ("EndTime", "&lt;=")] {
                        let Some(v) = h.get(&Value::str(key)) else { continue };
                        match self.utc(&v)? {
                            Some(t) => p.push(format!("@SystemTime{op}'{t}'")),
                            None => bad = true,
                        }
                    }
                    if !bad {
                        o.push(format!("(System/TimeCreated[{}])", p.join(" and ")));
                    }
                }
                "data" => o.push(either(&v, &|x| format!("(EventData/Data='{x}')"))),
                "userid" => {
                    let t = v.to_str();
                    match Sid::parse(&t).or_else(|| Sid::of_account(&t)) {
                        Some(s) => o.push(format!("(System/Security[@UserID='{}'])", s.text())),
                        None => {
                            return throw(
                                "System.Security.Principal.IdentityNotMappedException",
                                "Some or all identity references could not be translated.",
                                "System.Security.Principal.IdentityNotMappedException",
                                "NotSpecified",
                                Value::Null,
                            )
                        }
                    }
                }
                _ => o.push(either(&v, &|x| format!("((EventData[Data[@Name='{name}']='{x}']) or (UserData/*/{name}='{x}'))"))),
            }
        }
        Ok(o.join(" and "))
    }

    /// Time of a filter in the form queries use. Times count in whole seconds
    /// and as local time.
    fn utc(&mut self, v: &Value) -> R<Option<String>> {
        let c = rsh_core::culture::current();
        let d = match v {
            Value::Date(d) => Some(*d),
            v => datetime::parse(&v.to_str(), &c),
        };
        let Some(d) = d else {
            self.cx.error(plain(format!("The following value is not in a valid DateTime format: {}.", v.to_str()), "DateTimeExpected", "InvalidArgument", Value::Null))?;
            return Ok(None);
        };
        let ticks = if matches!(v, Value::Date(_)) { d.ticks - d.ticks % datetime::TICKS_SEC } else { d.ticks };
        let d = datetime::DateTime::new(ticks, datetime::Kind::Local).to_utc();
        Ok(Some(format!("{}Z", datetime::format(&d, "yyyy-MM-ddTHH:mm:ss.fff", &rsh_core::culture::invariant()))))
    }
}

fn hash(v: &Value) -> Option<Rc<PsHash>> {
    match v {
        Value::Hash(h) => Some(h.clone()),
        _ => None,
    }
}

fn each(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.items.borrow().clone(),
        v => vec![v.clone()],
    }
}

fn provider_test(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    let n: Vec<String> = names.iter().map(|n| format!("@Name='{n}'")).collect();
    format!("System/Provider[{}]", n.join(" or "))
}

/// `Path` attributes of the `Select` elements in a query.
fn selected(q: &str) -> Vec<String> {
    let mut o = Vec::new();
    for e in q.split("<Select").skip(1) {
        let head = &e[..e.find('>').unwrap_or(e.len())];
        let low = head.to_ascii_lowercase();
        let Some(i) = low.find("path") else { continue };
        let rest = head[i + 4..].trim_start().trim_start_matches('=').trim_start();
        let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else { continue };
        if let Some(p) = rest[1..].split(quote).next() {
            o.push(p.to_string());
        }
    }
    o
}

impl GetEvents {
    fn run(cx: &mut Cx, f: impl FnOnce(&mut Query) -> R<()>) -> R<()> {
        prepare(cx.sh);
        let computer = cx.args.str("ComputerName").filter(|c| !c.is_empty());
        let cred = crate::cim::arg(cx, "Credential").and_then(|c| c.as_native::<rsh_core::dotnet::Credential>().map(|c| (c.user.clone(), c.pass.clone())));
        let sess = Session::open(computer.as_deref(), cred.as_ref().map(|(u, p)| (&**u, &**p))).or_else(ended)?;
        let xpath = cx.args.str("FilterXPath").unwrap_or_else(|| "*".into());
        let (oldest, force) = (cx.args.switch("Oldest"), cx.args.switch("Force"));
        f(&mut Query { cx, sess, computer: computer.unwrap_or_else(|| "localhost".into()), oldest, force, xpath })
    }
}

impl Cmdlet for GetEvents {
    fn process(&mut self, cx: &mut Cx) -> R<()> {
        crate::counter::positive(cx, "MaxEvents")?;
        match &*cx.args.set_name() {
            "ListLogSet" => Self::run(cx, |q| q.list_logs()),
            "ListProviderSet" => Self::run(cx, |q| q.list_providers()),
            "HashQuerySet" => Self::run(cx, |q| q.by_hash()),
            "XmlQuerySet" => Self::run(cx, |q| q.by_xml()),
            "GetProviderSet" => {
                self.names.extend(cx.args.strs("ProviderName"));
                Ok(())
            }
            "FileSet" => {
                self.names.extend(cx.args.strs("Path"));
                Ok(())
            }
            _ => {
                self.names.extend(cx.args.strs("LogName"));
                Ok(())
            }
        }
    }
    fn end(&mut self, cx: &mut Cx) -> R<()> {
        let mut names = std::mem::take(&mut self.names);
        match &*cx.args.set_name() {
            "GetProviderSet" => Self::run(cx, |q| q.by_provider(&names)),
            "FileSet" => Self::run(cx, |q| q.by_file(&names)),
            "GetLogSet" => {
                if names.is_empty() {
                    names.push("*".into());
                }
                Self::run(cx, |q| q.by_log(&names))
            }
            _ => Ok(()),
        }
    }
}

// ---- New-WinEvent ----------------------------------------------------------------

#[derive(Default)]
struct NewEvent {
    event: Option<([u8; 16], EVENT_DESCRIPTOR)>,
}

fn write_error<T>(msg: String) -> R<T> {
    let t = "Microsoft.PowerShell.Commands.EventWriteException";
    throw(t, msg, t, "NotSpecified", Value::Null)
}

/// Data items a template declares.
fn template_items(t: &str) -> usize {
    t.matches("<data ").count()
}

impl Cmdlet for NewEvent {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        let bad = |m: String| throw("System.ArgumentException", m, "System.ArgumentException", "NotSpecified", Value::Null);
        let name = cx.args.str("ProviderName").unwrap_or_default();
        let (id, version) = (cx.args.int("Id").unwrap_or(0), cx.args.val("Version").as_i64());
        let sess = Session::open(None, None).or_else(ended)?;
        let Some(real) = sess.providers().or_else(ended)?.into_iter().find(|n| n.eq_ignore_ascii_case(&name)) else {
            return bad(format!("No provider found with name {name}."));
        };
        let p = match sess.provider(&real) {
            Ok(p) => p,
            Err(e) => return throw("System.Exception", format!("Could not retrieve information about the {real} provider. Error: {}.", message(&e)), "System.Exception", "NotSpecified", Value::Null),
        };
        let mut found = Vec::new();
        for e in p.events().unwrap_or_default() {
            if cx.sh.get_member(e, "Id")?.as_i64() == Some(id) {
                found.push(e.clone());
            }
        }
        let e = match (version, &found[..]) {
            (_, []) => return write_error(format!("Event cannot be written because there are no events defined with id {id} for the provider {name}.  Please correct the event id and try again.")),
            (None, [e]) => e.clone(),
            (None, _) => return write_error(format!("Event cannot be written because multiple events with id {id} have been defined for provider {name}.  Please provide a version for the event and try again.")),
            (Some(v), l) => {
                let mut hit = None;
                for e in l {
                    if cx.sh.get_member(e, "Version")?.as_i64() == Some(v) {
                        hit = Some(e.clone());
                        break;
                    }
                }
                match hit {
                    Some(e) => e,
                    None => return write_error(format!("Event cannot be written because the specified version {v} for event {id} is not defined for the provider {name}.  Please correct the version and try again.")),
                }
            }
        };
        let template = cx.sh.get_member(&e, "Template")?;
        if !template.is_null() && template_items(&template.to_string_lossy()) != cx.args.vec("Payload").len() {
            cx.sh.warn(&format!("Provided payload does not match with the template that was defined for event id {id}. The defined template is following: {}", template.to_str()))?;
        }
        let mut num = |a: &str, b: &str| -> R<i64> {
            let v = cx.sh.get_member(&e, a)?;
            Ok(cx.sh.get_member(&v, b)?.as_i64().unwrap_or(0))
        };
        let (level, opcode, task) = (num("Level", "Value")?, num("Opcode", "Value")?, num("Task", "Value")?);
        let mut keyword = 0;
        for k in cx.sh.get_member(&e, "Keywords")?.to_vec() {
            keyword |= cx.sh.get_member(&k, "Value")?.as_i64().unwrap_or(0);
        }
        let link = cx.sh.get_member(&e, "LogLink")?;
        let log = cx.sh.get_member(&link, "LogName")?.to_str();
        let links = p.log_names();
        let channel = links.iter().position(|l| l.eq_ignore_ascii_case(&log)).unwrap_or(links.len());
        let Value::Guid(guid) = p.id() else { return Ok(()) };
        self.event = Some((
            guid,
            EVENT_DESCRIPTOR { Id: id as u16, Version: version.or(cx.sh.get_member(&e, "Version")?.as_i64()).unwrap_or(0) as u8, Channel: channel as u8, Level: level as u8, Opcode: opcode as u8, Task: task as u16, Keyword: keyword as u64 },
        ));
        Ok(())
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        let Some((g, d)) = &self.event else { return Ok(()) };
        let data: Vec<Vec<u8>> = cx.args.vec("Payload").iter().flat_map(payload).collect();
        let guid = windows::core::GUID {
            data1: u32::from_be_bytes([g[0], g[1], g[2], g[3]]),
            data2: u16::from_be_bytes([g[4], g[5]]),
            data3: u16::from_be_bytes([g[6], g[7]]),
            data4: [g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]],
        };
        let items: Vec<EVENT_DATA_DESCRIPTOR> = data.iter().map(|b| EVENT_DATA_DESCRIPTOR { Ptr: b.as_ptr() as u64, Size: b.len() as u32, ..Default::default() }).collect();
        unsafe {
            let mut h = REGHANDLE::default();
            if EventRegister(&guid, None, None, &mut h) == 0 {
                // As in PowerShell, a write nobody listens to is no error.
                EventWrite(h, d, (!items.is_empty()).then_some(&items[..]));
                EventUnregister(h);
            }
        }
        Ok(())
    }
}

/// Bytes of a value in the layout event templates use.
fn payload(v: &Value) -> Vec<Vec<u8>> {
    vec![match v.unwrap_base() {
        Value::Int(n) => n.to_le_bytes().to_vec(),
        Value::UInt(n) => n.to_le_bytes().to_vec(),
        Value::Long(n) | Value::Span(n) => n.to_le_bytes().to_vec(),
        Value::ULong(n) => n.to_le_bytes().to_vec(),
        Value::Short(n) => n.to_le_bytes().to_vec(),
        Value::UShort(n) => n.to_le_bytes().to_vec(),
        Value::Byte(n) => vec![n],
        Value::SByte(n) => vec![n as u8],
        Value::Char(c) => (c as u32 as u16).to_le_bytes().to_vec(),
        Value::Double(n) => n.to_le_bytes().to_vec(),
        Value::Single(n) => n.to_le_bytes().to_vec(),
        Value::Bool(b) => (b as i32).to_le_bytes().to_vec(),
        Value::Guid(g) => vec![g[3], g[2], g[1], g[0], g[5], g[4], g[7], g[6], g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]],
        Value::Date(d) => (d.to_utc().ticks - datetime::FILETIME_EPOCH).to_le_bytes().to_vec(),
        Value::Array(a) if a.elem == rsh_core::types::Ty::Byte => {
            let b: Vec<u8> = a.items.borrow().iter().filter_map(|x| x.as_i64()).map(|x| x as u8).collect();
            return vec![(b.len() as u32).to_le_bytes().to_vec(), b];
        }
        v => v.to_str().encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect(),
    }]
}

/// `EventLogConfiguration` for scripts that change a log.
pub fn construct(_: &mut Shell, ty: &str, a: &[Value]) -> Option<R<Value>> {
    match (ty.strip_prefix(READER)?, a) {
        ("EventLogConfiguration", [n]) => Some(Session::open(None, None).and_then(|s| Channel::open(&s, &n.to_str())).map(Value::native).or_else(ended)),
        ("ProviderMetadata", [n]) => Some(Session::open(None, None).and_then(|s| s.provider(&n.to_str())).map(Value::native).or_else(ended)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_paths() {
        let q = r#"<QueryList><Query Id="0"><Select Path="System">*</Select><Select path = 'file://c:\a.etl'>*</Select><Select>*</Select></Query></QueryList>"#;
        assert_eq!(selected(q), ["System", r"file://c:\a.etl"]);
    }
}
