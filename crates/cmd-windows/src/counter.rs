//! Get-Counter over the performance data helper (PDH).

use rsh_core::datetime::{DateTime, Kind, FILETIME_EPOCH};
use rsh_core::error::{throw, ErrorRecord};
use rsh_core::format::{register_views, Get, ViewDef, ViewKind};
use rsh_core::interp::Shell;
use rsh_core::pipeline::{Cmdlet, CmdletEntry, Cx};
use rsh_core::script::ScriptBlock;
use rsh_core::text::Wildcard;
use rsh_core::types::{enum_int, Ty};
use rsh_core::value::*;
use std::cell::Cell;
use std::rc::Rc;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::System::Diagnostics::Debug::{FormatMessageW, FORMAT_MESSAGE_ALLOCATE_BUFFER, FORMAT_MESSAGE_FROM_HMODULE, FORMAT_MESSAGE_IGNORE_INSERTS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::*;

pub const COMMANDS: &[(&str, CmdletEntry)] = &[("get-counter", CmdletEntry::New(|| Box::<GetCounter>::default()))];

const NS: &str = "Microsoft.PowerShell.Commands.GetCounter.";
const DEFAULT: &[&str] = &[
    r"\network interface(*)\bytes total/sec",
    r"\processor(_total)\% processor time",
    r"\memory\% committed bytes in use",
    r"\memory\cache faults/sec",
    r"\physicaldisk(_total)\% disk time",
    r"\physicaldisk(_total)\current disk queue length",
];

static VIEWS: &[ViewDef] = &[ViewDef {
    types: &["Microsoft.PowerShell.Commands.GetCounter.PerformanceCounterSampleSet"],
    group: None,
    kind: ViewKind::Wrapped(&[rsh_core::format::col("Timestamp", 25, Get::P("Timestamp")), rsh_core::format::col("CounterSamples", 100, Get::P("Readings"))]),
}];

/// All paths and values of a sample set as text.
const READINGS: &str = "($this.CounterSamples | ForEach-Object { \"$($_.Path) :`n$($_.CookedValue.ToString())`n`n\" }) -join ''";

fn prepare(sh: &mut Shell) -> R<()> {
    if sh.ext.get::<Cell<bool>>("counter-ready").replace(true) {
        return Ok(());
    }
    register_views(VIEWS);
    let set = |t: &str| format!("{NS}{t}").to_ascii_lowercase();
    sh.state.display_sets.insert(set("PerformanceCounterSample"), ["Path", "InstanceName", "CookedValue"].map(Rc::from).to_vec());
    sh.state.display_sets.insert(set("PerformanceCounterSampleSet"), ["Timestamp", "Readings"].map(Rc::from).to_vec());
    let get = ScriptBlock::new(sh.parse(READINGS, None)?);
    sh.state.type_data.entry(set("PerformanceCounterSampleSet")).or_default().set("Readings".into(), Member::Script { get: Some(get), set: None });
    sh.state.type_data.entry(set("CounterSet")).or_default().set("Counter".into(), Member::Alias("Paths".into()));
    Ok(())
}

// ---- PDH ---------------------------------------------------------------------------

fn multi(b: &[u16]) -> Vec<String> {
    b.split(|c| *c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

/// Calls a function twice: for the size, then for the text.
fn text(mut f: impl FnMut(Option<PWSTR>, &mut u32) -> u32) -> Result<Vec<u16>, u32> {
    let mut n = 0;
    match f(None, &mut n) {
        PDH_MORE_DATA => {}
        0 if n == 0 => return Ok(vec![]),
        0 => {}
        e => return Err(e),
    }
    loop {
        let mut b = vec![0u16; n as usize + 1];
        n += 1;
        match f(Some(PWSTR(b.as_mut_ptr())), &mut n) {
            0 => {
                b.truncate(n as usize);
                return Ok(b);
            }
            PDH_MORE_DATA => {}
            e => return Err(e),
        }
    }
}

fn wide(s: Option<&str>) -> Option<HSTRING> {
    s.map(HSTRING::from)
}
fn ptr(s: &Option<HSTRING>) -> PCWSTR {
    s.as_ref().map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr()))
}

fn objects(machine: Option<&str>) -> Result<Vec<String>, u32> {
    let m = wide(machine);
    // The first call loads the list of a computer.
    text(|b, n| unsafe { PdhEnumObjectsW(PCWSTR::null(), ptr(&m), b, n, PERF_DETAIL_WIZARD, b.is_none()) }).map(|b| multi(&b))
}

/// Counters and instances of a set.
fn items(machine: Option<&str>, set: &str) -> Result<(Vec<String>, Vec<String>), u32> {
    let (m, s) = (wide(machine), HSTRING::from(set));
    let (mut c, mut i) = (0, 0);
    let call = |cb: Option<PWSTR>, c: &mut u32, ib: Option<PWSTR>, i: &mut u32| unsafe { PdhEnumObjectItemsW(PCWSTR::null(), ptr(&m), &s, cb, c, ib, i, PERF_DETAIL_WIZARD, 0) };
    match call(None, &mut c, None, &mut i) {
        PDH_MORE_DATA => {}
        0 | PDH_CSTATUS_NO_INSTANCE | PDH_CSTATUS_NO_OBJECT => return Ok(Default::default()),
        e => return Err(e),
    }
    loop {
        let (mut cb, mut ib) = (vec![0u16; c as usize + 1], vec![0u16; i as usize + 1]);
        let r = call(Some(PWSTR(cb.as_mut_ptr())), &mut c, (i > 0).then_some(PWSTR(ib.as_mut_ptr())), &mut i);
        match r {
            0 => {
                let mut inst = multi(&ib[..(i as usize).min(ib.len())]);
                // The set can have instances but has none at the moment.
                if i > 0 && inst.is_empty() {
                    inst.push("*".into());
                }
                return Ok((multi(&cb[..(c as usize).min(cb.len())]), inst));
            }
            // Instances may have started in the meantime.
            PDH_MORE_DATA => {}
            e => return Err(e),
        }
    }
}

fn expand(path: &str) -> Result<Vec<String>, u32> {
    let p = HSTRING::from(path);
    text(|b, n| unsafe { PdhExpandWildCardPathW(PCWSTR::null(), &p, b, n, PDH_REFRESHCOUNTERS) }).map(|b| multi(&b))
}

fn valid(path: &str) -> bool {
    unsafe { PdhValidatePathW(&HSTRING::from(path)) == 0 }
}

/// An open query with its counters.
struct Query {
    h: PDH_HQUERY,
    counters: Vec<Counter>,
}
struct Counter {
    h: PDH_HCOUNTER,
    path: Rc<str>,
    instance: Value,
}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.h) };
    }
}

impl Query {
    fn open() -> Result<Query, u32> {
        let mut h = PDH_HQUERY::default();
        match unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut h) } {
            0 => Ok(Query { h, counters: vec![] }),
            e => Err(e),
        }
    }
    fn add(&mut self, path: &str) -> Result<(), u32> {
        let low = path.to_lowercase();
        if self.counters.iter().any(|c| *c.path == *low) {
            return Ok(());
        }
        let mut h = PDH_HCOUNTER::default();
        match unsafe { PdhAddCounterW(self.h, &HSTRING::from(path), 0, &mut h) } {
            0 => {
                self.counters.push(Counter { h, instance: instance(&low), path: low.into() });
                Ok(())
            }
            e => Err(e),
        }
    }
}

/// Name in parentheses behind the set of a path, without parent and number.
fn instance(path: &str) -> Value {
    let body = path.trim_start_matches('\\');
    let body = if path.starts_with(r"\\") { body.split_once('\\').map_or("", |x| x.1) } else { body };
    // Names may contain backslashes and parentheses themselves.
    let Some(open) = body.find('(').filter(|i| !body[..*i].contains('\\')) else { return Value::Null };
    let Some(close) = body.rfind(")\\") else { return Value::Null };
    let name = &body[open + 1..close.max(open + 1)];
    let name = name.rsplit_once('/').map_or(name, |x| x.1);
    let name = match name.rsplit_once('#') {
        Some((n, k)) if !k.is_empty() && k.bytes().all(|c| c.is_ascii_digit()) => n,
        _ => name,
    };
    Value::str(name)
}

fn info(h: PDH_HCOUNTER) -> Option<(Vec<u64>, u32)> {
    let mut n = 0;
    if unsafe { PdhGetCounterInfoW(h, false, &mut n, None) } != PDH_MORE_DATA {
        return None;
    }
    let mut b = vec![0u64; n as usize / 8 + 1];
    let r = unsafe { PdhGetCounterInfoW(h, false, &mut n, Some(b.as_mut_ptr() as *mut _)) };
    (r == 0).then_some((b, n))
}

/// Path in the language of the system for a path with English names.
fn translate(path: &str) -> Result<String, u32> {
    let q = Query::open()?;
    let mut h = PDH_HCOUNTER::default();
    match unsafe { PdhAddEnglishCounterW(q.h, &HSTRING::from(path), 0, &mut h) } {
        0 => {}
        e => return Err(e),
    }
    let (b, _) = info(h).ok_or(PDH_INVALID_PATH)?;
    let i = unsafe { &*(b.as_ptr() as *const PDH_COUNTER_INFO_W) };
    unsafe { i.szFullPath.to_string() }.map_err(|_| PDH_INVALID_PATH)
}

/// Text of a status code.
fn describe(code: u32) -> String {
    unsafe {
        if let Ok(m) = GetModuleHandleW(windows::core::w!("pdh.dll")) {
            let mut p = PWSTR::null();
            let n = FormatMessageW(FORMAT_MESSAGE_ALLOCATE_BUFFER | FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS, Some(m.0), code, 0, PWSTR(&mut p as *mut PWSTR as *mut u16), 0, None);
            if n > 0 {
                let t = String::from_utf16_lossy(std::slice::from_raw_parts(p.0, n as usize)).trim_end().to_string();
                LocalFree(Some(HLOCAL(p.0 as *mut _)));
                return t;
            }
        }
    }
    format!("Internal performance counter API call failed. Error: {code:08x}.")
}

fn plain(msg: String, id: &str, cat: &str, target: Value) -> ErrorRecord {
    ErrorRecord::new("System.Exception", msg, id, cat, target)
}

fn api_error(code: u32) -> ErrorRecord {
    plain(describe(code), "CounterApiError", "InvalidResult", Value::Null)
}

fn stop<T>(e: ErrorRecord) -> R<T> {
    Err(Flow::Throw(Rc::new(e)))
}

// ---- objects -----------------------------------------------------------------------

/// `CounterSet`. Its paths are built when a script asks for them.
struct CounterSet {
    name: Rc<str>,
    machine: Rc<str>,
    counters: Vec<String>,
    instances: Vec<String>,
}

impl CounterSet {
    fn root(&self) -> String {
        if &*self.machine == "." { format!("\\{}", self.name) } else { format!("{}\\{}", self.machine, self.name) }
    }
}

fn strings(v: Vec<String>) -> Value {
    Value::list(ArrKind::List, Ty::String, v.into_iter().map(Value::string).collect())
}

impl NativeObj for CounterSet {
    fn type_name(&self) -> Rc<str> {
        format!("{NS}CounterSet").into()
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["CounterSetName", "MachineName", "CounterSetType", "Description", "Paths", "PathsWithInstances"].map(Rc::from).to_vec()
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let t = "System.Collections.Specialized.StringCollection";
        let l = [("CounterSetName", "string"), ("CounterSetType", "System.Diagnostics.PerformanceCounterCategoryType"), ("Description", "string"), ("MachineName", "string"), ("Paths", t), ("PathsWithInstances", t)];
        Some(l.iter().map(|(n, t)| (n.to_string(), "Property", format!("{t} {n} {{get;}}"))).collect())
    }
    fn get(&self, n: &str) -> Option<Value> {
        Some(match n.to_ascii_lowercase().as_str() {
            "countersetname" => Value::Str(self.name.clone()),
            "machinename" => Value::Str(self.machine.clone()),
            "countersettype" => enum_int("System.Diagnostics.PerformanceCounterCategoryType", (self.instances.len() > 1) as i64),
            "description" => Value::str(""),
            "paths" => {
                let (r, all) = (self.root(), if self.instances.is_empty() { "" } else { "(*)" });
                strings(self.counters.iter().map(|c| format!("{r}{all}\\{c}")).collect())
            }
            "pathswithinstances" => {
                let r = self.root();
                strings(self.counters.iter().flat_map(|c| self.instances.iter().map(move |i| (c, i))).map(|(c, i)| format!("{r}({i})\\{c}")).collect())
            }
            _ => return None,
        })
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Values of all counters after a collection.
fn samples(q: &Query, stamp: i64) -> (Value, Vec<u32>) {
    let local = |ft: i64| Value::Date(DateTime::new(ft + FILETIME_EPOCH, Kind::Local));
    let (mut o, mut status) = (Vec::new(), Vec::new());
    for c in &q.counters {
        let i = info(c.h);
        let (kind, scale) = i.as_ref().map_or((0, 0), |(b, _)| {
            let i = unsafe { &*(b.as_ptr() as *const PDH_COUNTER_INFO_W) };
            (i.dwType, i.lDefaultScale as u32)
        });
        let mut base = 0i64;
        unsafe { PdhGetCounterTimeBase(c.h, &mut base) };
        let mut raw = PDH_RAW_COUNTER::default();
        let mut fmt = PDH_FMT_COUNTERVALUE::default();
        let r = unsafe { PdhGetRawCounterValue(c.h, None, &mut raw) };
        let f = if r == 0 { unsafe { PdhGetFormattedCounterValue(c.h, PDH_FMT(PDH_FMT_DOUBLE.0 | 0x8000), None, &mut fmt) } } else { r };
        let time = if r == 0 { (raw.TimeStamp.dwHighDateTime as i64) << 32 | raw.TimeStamp.dwLowDateTime as i64 } else { stamp };
        let bad = match (r, f) {
            (0, 0) => fmt.CStatus,
            _ if raw.CStatus != 0 => raw.CStatus,
            _ => f,
        };
        status.push(if f == 0 { 0 } else { f });
        let kind = if r == 0 { kind } else { 1_073_939_459 };
        o.push((
            bad,
            obj(
                &format!("{NS}PerformanceCounterSample"),
                [
                    ("Path", Value::Str(c.path.clone())),
                    ("InstanceName", c.instance.clone()),
                    ("CookedValue", Value::Double(if f == 0 { unsafe { fmt.Anonymous.doubleValue } } else { 0.0 })),
                    ("RawValue", Value::ULong(raw.FirstValue as u64)),
                    ("SecondValue", Value::ULong(raw.SecondValue as u64)),
                    ("MultipleCount", Value::UInt(raw.MultiCount)),
                    ("CounterType", enum_int("System.Diagnostics.PerformanceCounterType", kind as i64)),
                    ("Timestamp", local(time)),
                    ("Timestamp100NSec", Value::ULong(time as u64)),
                    ("Status", Value::UInt(bad)),
                    ("DefaultScale", Value::UInt(scale)),
                    ("TimeBase", Value::ULong(base as u64)),
                ],
            ),
        ));
    }
    let any = o.iter().find(|x| x.0 != 0).map_or(0, |x| x.0);
    let list = Value::typed_array(Ty::Named(format!("{NS}PerformanceCounterSample").into()), o.into_iter().map(|x| x.1).collect());
    // The first entry tells whether any value is unusable.
    status.insert(0, any);
    (obj(&format!("{NS}PerformanceCounterSampleSet"), [("Timestamp", local(stamp)), ("CounterSamples", list)]), status)
}

// ---- command -------------------------------------------------------------------------

#[derive(Default)]
struct GetCounter {
    paths: Vec<Rc<str>>,
}

/// Refuses numbers below one, as the declared range of a parameter does.
pub fn positive(cx: &mut Cx, name: &str) -> R<()> {
    match cx.args.val(name).as_i64() {
        Some(n) if n < 1 => throw(
            "System.Management.Automation.ParameterBindingValidationException",
            format!("Cannot validate argument on parameter '{name}'. The {n} argument is less than the minimum allowed range of 1. Supply an argument that is greater than or equal to 1 and then try the command again."),
            "ParameterArgumentValidationError",
            "InvalidData",
            Value::Null,
        ),
        _ => Ok(()),
    }
}

impl Cmdlet for GetCounter {
    fn begin(&mut self, cx: &mut Cx) -> R<()> {
        prepare(cx.sh)?;
        positive(cx, "SampleInterval")?;
        positive(cx, "MaxSamples")?;
        if cx.args.switch("Continuous") && cx.args.has("MaxSamples") {
            return stop(plain("The Continuous parameter and the MaxSamples parameter cannot be used in the same command.".into(), "CounterContinuousOrMaxSamples", "InvalidArgument", Value::Null));
        }
        Ok(())
    }

    fn process(&mut self, cx: &mut Cx) -> R<()> {
        if !cx.args.has("ListSet") {
            self.paths.extend(cx.args.strs("Counter"));
            return Ok(());
        }
        let machines = cx.args.strs("ComputerName");
        if machines.is_empty() {
            return list_sets(cx, None);
        }
        machines.iter().try_for_each(|m| list_sets(cx, Some(m)))
    }

    fn end(&mut self, cx: &mut Cx) -> R<()> {
        if cx.args.has("ListSet") {
            return Ok(());
        }
        let given = !self.paths.is_empty();
        if !given {
            self.paths = DEFAULT.iter().map(|p| Rc::from(*p)).collect();
        }
        let mut paths: Vec<String> = Vec::new();
        let machines = cx.args.strs("ComputerName");
        for p in &self.paths {
            if machines.is_empty() || p.starts_with(r"\\") {
                paths.push(p.to_string());
                continue;
            }
            for m in &machines {
                let host = if m.starts_with(r"\\") { m.to_string() } else { format!(r"\\{m}") };
                paths.push(format!("{host}{}{p}", if p.starts_with('\\') { "" } else { "\\" }));
            }
        }
        let mut q = match Query::open() {
            Ok(q) => q,
            Err(e) => return stop(api_error(e)),
        };
        let mut last = 0;
        for p in &paths {
            // Names count in the language of the system; English ones work too.
            let found = if given { expand(p).or_else(|e| translate(p).and_then(|t| expand(&t)).map_err(|_| e)) } else { translate(p).and_then(|t| expand(&t)) };
            let found = match found {
                Ok(f) => f,
                Err(e) => {
                    cx.error(api_error(e))?;
                    continue;
                }
            };
            for f in found {
                if !valid(&f) {
                    cx.error(plain(format!("The {p} performance counter path is not valid."), "CounterPathIsInvalid", "InvalidResult", Value::Null))?;
                } else if let Err(e) = q.add(&f) {
                    last = e;
                }
            }
        }
        if q.counters.is_empty() {
            return if last == 0 { Ok(()) } else { stop(api_error(last)) };
        }
        self.sample(cx, &q)
    }
}

impl GetCounter {
    fn sample(&self, cx: &mut Cx, q: &Query) -> R<()> {
        let pause = cx.args.int("SampleInterval").unwrap_or(1) as u64 * 1000;
        let max = if cx.args.switch("Continuous") { i64::MAX } else { cx.args.val("MaxSamples").as_i64().unwrap_or(1) };
        // Rates need a sample to compare with.
        let (mut first, mut n) = (true, 0);
        loop {
            let mut stamp = 0;
            let mut r = unsafe { PdhCollectQueryDataWithTime(q.h, &mut stamp) };
            if r == 0 && !first {
                let (set, status) = samples(q, stamp);
                r = if status[1..].iter().all(|s| *s != 0) { status[1..].last().copied().unwrap_or(0) } else { 0 };
                if r == 0 {
                    if status[0] != 0 {
                        cx.error(plain(
                            "The data in one of the performance counter samples is not valid. View the Status property for each PerformanceCounterSample object to make sure it contains valid data.".into(),
                            "CounterApiError",
                            "InvalidResult",
                            Value::Null,
                        ))?;
                    }
                    cx.write(set)?;
                    n += 1;
                }
            }
            match r {
                0 => first = false,
                PDH_NO_DATA | PDH_INVALID_DATA => {
                    cx.error(api_error(r))?;
                    first = true;
                    n += 1;
                }
                e => return stop(api_error(e)),
            }
            if n >= max {
                return Ok(());
            }
            cx.sh.sleep(pause)?;
        }
    }
}

fn list_sets(cx: &mut Cx, machine: Option<&str>) -> R<()> {
    let all = match objects(machine) {
        Ok(a) => a,
        Err(e) => {
            let m = machine.unwrap_or("");
            return cx.error(plain(
                format!("Could not find any performance counter sets on the {m} computer: error {e:08x}. Verify that the {m} computer exists, that it is discoverable, and that you have sufficient privileges to view performance counter data on that computer."),
                "NoCounterSetsOnComputer",
                "InvalidResult",
                machine.map_or(Value::Null, Value::str),
            ));
        }
    };
    let host: Rc<str> = match machine {
        None => ".".into(),
        Some(m) if m.starts_with(r"\\") => m.into(),
        Some(m) => format!(r"\\{m}").into(),
    };
    for p in cx.args.strs("ListSet") {
        let w = Wildcard::new(&p, true);
        let mut found = false;
        for s in all.iter().filter(|s| w.is_match(s)) {
            cx.sh.check_interrupt()?;
            let (c, i) = match items(machine, s) {
                Ok(x) => x,
                Err(PDH_ACCESS_DENIED) => {
                    cx.error(plain(format!("Cannot retrieve information about the {s} performance counter set because access was denied."), "CounterSetEnumAccessDenied", "InvalidResult", Value::Null))?;
                    continue;
                }
                Err(e) => {
                    cx.error(api_error(e))?;
                    continue;
                }
            };
            found = true;
            let mut counters: Vec<String> = Vec::with_capacity(c.len());
            for x in c {
                if !counters.contains(&x) {
                    counters.push(x);
                }
            }
            cx.write(Value::native(CounterSet { name: s.as_str().into(), machine: host.clone(), counters, instances: i }))?;
        }
        if !found {
            cx.error(plain(
                format!("Cannot find any performance counter sets on the {} computer that match the following: {p}.", machine.unwrap_or("localhost")),
                "NoMatchingCounterSetsFound",
                "ObjectNotFound",
                Value::Null,
            ))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instances() {
        let i = |p: &str| instance(p).to_string_lossy();
        assert_eq!(i(r"\\pc\processor(_total)\% time"), "_total");
        assert_eq!(i(r"\thread(chrome/12#3)\% time"), "12");
        assert_eq!(i(r"\\pc\net(intel(r) card)\bytes"), "intel(r) card");
        assert!(instance(r"\\pc\memory\cache faults/sec").is_null());
    }
}
