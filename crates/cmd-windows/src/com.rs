//! COM automation: `New-Object -ComObject` and the VARIANT conversions that
//! the WMI commands share.

use rsh_core::datetime::{DateTime, Kind};
use rsh_core::error::{throw, ErrorRecord, Exception};
use rsh_core::interp::Shell;
use rsh_core::members::PsRef;
use rsh_core::types::Ty;
use rsh_core::value::*;
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use windows::core::{Interface, BSTR, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::DECIMAL;
use windows::Win32::System::Com::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Variant::*;

const LCID_USER: u32 = 0x400;
const DISPID_NEWENUM: i32 = -4;
const DISPID_PROPERTYPUT: i32 = -3;
const DISPID_VALUE: i32 = 0;

const DISP_E_MEMBERNOTFOUND: i32 = 0x8002_0003_u32 as i32;
const DISP_E_PARAMNOTFOUND: i32 = 0x8002_0004_u32 as i32;
const DISP_E_TYPEMISMATCH: i32 = 0x8002_0005_u32 as i32;
const DISP_E_EXCEPTION: i32 = 0x8002_0009_u32 as i32;
const DISP_E_OVERFLOW: i32 = 0x8002_000A_u32 as i32;
const DISP_E_BADPARAMCOUNT: i32 = 0x8002_000E_u32 as i32;

/// Joins the thread to COM once. Scripts run in a single-threaded apartment.
pub fn init() {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if !DONE.with(|d| d.replace(true)) {
        // S_FALSE and RPC_E_CHANGED_MODE both leave a usable apartment.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    }
}

// ---- errors --------------------------------------------------------------------

/// Text of a system error, without the trailing line break.
pub fn message(hr: i32) -> String {
    let m = HRESULT(hr).message();
    let m = m.trim_end();
    let control = match hr as u32 {
        0x800A_0006 => "OVERFLOW",
        0x800A_0007 => "OUTOFMEMORY",
        0x800A_0009 => "SUBSCRIPTOUTOFRANGE",
        0x800A_000B => "DIVISIONBYZERO",
        0x800A_0035 => "FILENOTFOUND",
        0x800A_0039 => "DEVICEIOERROR",
        0x800A_003A => "FILEALREADYEXISTS",
        0x800A_003D => "DISKFULL",
        0x800A_003E => "ENDOFFILE",
        0x800A_0046 => "PERMISSIONDENIED",
        0x800A_004C => "PATHNOTFOUND",
        _ => "",
    };
    if !control.is_empty() {
        format!("0x{hr:08X} (CTL_E_{control})")
    } else if m.is_empty() {
        format!("Exception from HRESULT: 0x{hr:08X}")
    } else {
        m.to_string()
    }
}

/// The exception type .NET picks for an HRESULT.
pub fn exception_type(hr: i32) -> &'static str {
    match hr as u32 {
        0x8007_0002 | 0x800A_0035 => "System.IO.FileNotFoundException",
        0x8007_0003 | 0x800A_004C => "System.IO.DirectoryNotFoundException",
        0x8007_0005 | 0x800A_0046 => "System.UnauthorizedAccessException",
        0x8007_0057 => "System.ArgumentException",
        0x8007_000E | 0x800A_0007 => "System.OutOfMemoryException",
        0x8000_4001 => "System.NotImplementedException",
        0x8000_4002 => "System.InvalidCastException",
        0x8000_4003 => "System.NullReferenceException",
        0x8007_00CE => "System.IO.PathTooLongException",
        0x8007_0026 | 0x800A_003E => "System.IO.EndOfStreamException",
        0x8002_0012 | 0x800A_000B => "System.DivideByZeroException",
        0x800A_0006 | 0x8007_0216 => "System.OverflowException",
        0x800A_0009 => "System.IndexOutOfRangeException",
        0x800A_0039 => "System.IO.IOException",
        _ => "System.Runtime.InteropServices.COMException",
    }
}

pub fn com_exception(ty: &str, hr: i32, msg: &str) -> Exception {
    let mut e = Exception::new(ty, msg);
    if ty.ends_with("COMException") {
        e.props.push(("ErrorCode".into(), Value::Int(hr)));
    }
    e.props.push(("HResult".into(), Value::Int(hr)));
    e
}

fn raise<T>(e: Exception) -> R<T> {
    let id = e.ty.clone();
    Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(e), &id, "OperationStopped", Value::Null))))
}

/// Raises the exception for a failed call.
pub fn fail<T>(hr: i32) -> R<T> {
    let ty = exception_type(hr);
    let m = message(hr);
    raise(com_exception(ty, hr, &if ty.ends_with("COMException") { format!("{m} (0x{hr:08X})") } else { m }))
}

pub fn check<T>(r: windows::core::Result<T>) -> R<T> {
    r.or_else(|e| fail(e.code().0))
}

// ---- values --------------------------------------------------------------------

const OA_EPOCH: i64 = 599_264_352_000_000_000;

pub fn from_oa(d: f64) -> DateTime {
    let mut ms = (d * 86_400_000.0 + if d >= 0.0 { 0.5 } else { -0.5 }) as i64;
    if ms < 0 {
        // Before the epoch the fraction still counts forwards.
        ms -= (ms % 86_400_000) * 2;
    }
    DateTime::new(OA_EPOCH + ms * 10_000, Kind::Unspecified)
}

pub fn to_oa(t: i64) -> f64 {
    let ms = (t - OA_EPOCH) / 10_000;
    let day = 86_400_000;
    if ms < 0 && ms % day != 0 {
        let frac = ms.rem_euclid(day);
        return ((ms - frac) - frac) as f64 / day as f64;
    }
    ms as f64 / day as f64
}

fn from_decimal(d: &DECIMAL) -> Value {
    let (scale, sign) = unsafe { (d.Anonymous1.Anonymous.scale, d.Anonymous1.Anonymous.sign) };
    let lo = unsafe { d.Anonymous2.Lo64 };
    Value::Decimal(Decimal::from_parts(lo as u32, (lo >> 32) as u32, d.Hi32, sign & 0x80 != 0, scale as u32))
}

fn to_decimal(d: &Decimal) -> DECIMAL {
    let u = d.unpack();
    let mut o = DECIMAL { Hi32: u.hi, ..Default::default() };
    o.Anonymous1.Anonymous.scale = u.scale as u8;
    o.Anonymous1.Anonymous.sign = if u.negative { 0x80 } else { 0 };
    o.Anonymous2.Lo64 = (u.mid as u64) << 32 | u.lo as u64;
    o
}

pub fn db_null() -> Value {
    obj("System.DBNull", [("ToString", Value::str(""))])
}

/// The value of an omitted optional argument.
pub struct Missing;
impl NativeObj for Missing {
    fn type_name(&self) -> Rc<str> {
        "System.Reflection.Missing".into()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn from_variant(v: &VARIANT) -> Value {
    unsafe {
        let head = &v.Anonymous.Anonymous;
        let vt = head.vt;
        let u = &head.Anonymous;
        if vt.0 & VT_BYREF.0 != 0 {
            let mut o = VARIANT::default();
            return if VariantCopyInd(&mut o, v).is_ok() { from_variant(&o) } else { Value::Null };
        }
        if vt.0 & VT_ARRAY.0 != 0 {
            return from_safearray(u.parray);
        }
        match vt {
            VT_NULL => db_null(),
            VT_I1 => Value::SByte(u.cVal),
            VT_UI1 => Value::Byte(u.bVal),
            VT_I2 => Value::Short(u.iVal),
            VT_UI2 => Value::UShort(u.uiVal),
            VT_I4 | VT_INT | VT_ERROR | VT_HRESULT => {
                if vt == VT_ERROR && u.scode == DISP_E_PARAMNOTFOUND {
                    return Value::native(Missing);
                }
                Value::Int(u.lVal)
            }
            VT_UI4 | VT_UINT => Value::UInt(u.ulVal),
            VT_I8 => Value::Long(u.llVal),
            VT_UI8 => Value::ULong(u.ullVal),
            VT_R4 => Value::Single(u.fltVal),
            VT_R8 => Value::Double(u.dblVal),
            VT_BOOL => Value::Bool(u.boolVal.0 != 0),
            VT_CY => Value::Decimal(Decimal::from_i128_with_scale(u.cyVal.int64 as i128, 4)),
            VT_DATE => Value::Date(from_oa(u.date)),
            VT_BSTR => Value::string(u.bstrVal.to_string()),
            VT_DECIMAL => from_decimal(&v.Anonymous.decVal),
            VT_DISPATCH => u.pdispVal.as_ref().map_or(Value::Null, |d| ComObj::wrap(d.clone())),
            VT_UNKNOWN => u.punkVal.as_ref().map_or(Value::Null, |p| ComObj::wrap_unknown(p.clone())),
            _ => Value::Null,
        }
    }
}

fn elem_ty(vt: VARENUM) -> Ty {
    match vt {
        VT_I1 => Ty::SByte,
        VT_UI1 => Ty::Byte,
        VT_I2 => Ty::Short,
        VT_UI2 => Ty::UShort,
        VT_I4 | VT_INT => Ty::Int,
        VT_UI4 | VT_UINT => Ty::UInt,
        VT_I8 => Ty::Long,
        VT_UI8 => Ty::ULong,
        VT_R4 => Ty::Single,
        VT_R8 => Ty::Double,
        VT_BOOL => Ty::Bool,
        VT_BSTR => Ty::String,
        VT_DATE => Ty::DateTime,
        VT_CY | VT_DECIMAL => Ty::Decimal,
        _ => Ty::Object,
    }
}

fn vt_of(t: &Ty) -> VARENUM {
    match t {
        Ty::SByte => VT_I1,
        Ty::Byte => VT_UI1,
        Ty::Short => VT_I2,
        Ty::UShort | Ty::Char => VT_UI2,
        Ty::Int => VT_I4,
        Ty::UInt => VT_UI4,
        Ty::Long => VT_I8,
        Ty::ULong => VT_UI8,
        Ty::Single => VT_R4,
        Ty::Double => VT_R8,
        Ty::Bool => VT_BOOL,
        Ty::String => VT_BSTR,
        Ty::DateTime => VT_DATE,
        Ty::Decimal => VT_DECIMAL,
        _ => VT_VARIANT,
    }
}

/// Reads one element into a fresh VARIANT.
unsafe fn element(psa: *const SAFEARRAY, vt: VARENUM, idx: &[i32]) -> VARIANT {
    let mut v = VARIANT::default();
    let ok = match vt {
        VT_VARIANT => SafeArrayGetElement(psa, idx.as_ptr(), &mut v as *mut _ as *mut c_void),
        VT_DECIMAL => {
            let mut d = DECIMAL::default();
            let r = SafeArrayGetElement(psa, idx.as_ptr(), &mut d as *mut _ as *mut c_void);
            v.Anonymous.decVal = d;
            (*v.Anonymous.Anonymous).vt = VT_DECIMAL;
            return if r.is_ok() { v } else { VARIANT::default() };
        }
        _ => {
            let h = &mut *v.Anonymous.Anonymous;
            let r = SafeArrayGetElement(psa, idx.as_ptr(), &mut h.Anonymous as *mut _ as *mut c_void);
            if r.is_ok() {
                h.vt = vt;
            }
            r
        }
    };
    let _ = ok;
    v
}

pub unsafe fn from_safearray(psa: *const SAFEARRAY) -> Value {
    if psa.is_null() {
        return Value::Null;
    }
    let vt = SafeArrayGetVartype(psa).unwrap_or(VT_VARIANT);
    let rank = SafeArrayGetDim(psa);
    let mut dims: Vec<(i32, usize)> = Vec::new();
    for d in 1..=rank {
        let l = SafeArrayGetLBound(psa, d).unwrap_or(0);
        let u = SafeArrayGetUBound(psa, d).unwrap_or(l - 1);
        dims.push((l, (u - l + 1).max(0) as usize));
    }
    let total: usize = dims.iter().map(|d| d.1).product();
    if rank == 1 && vt == VT_UI1 {
        let mut p: *mut c_void = std::ptr::null_mut();
        if SafeArrayAccessData(psa, &mut p).is_ok() {
            let v = Value::bytes(std::slice::from_raw_parts(p as *const u8, total));
            let _ = SafeArrayUnaccessData(psa);
            return v;
        }
    }
    let mut items = Vec::with_capacity(total);
    let mut idx: Vec<i32> = dims.iter().map(|d| d.0).collect();
    for _ in 0..total {
        items.push(from_variant(&element(psa, vt, &idx)));
        // Row-major order: the last index runs fastest.
        for k in (0..idx.len()).rev() {
            idx[k] += 1;
            if idx[k] < dims[k].0 + dims[k].1 as i32 {
                break;
            }
            idx[k] = dims[k].0;
        }
    }
    if rank == 1 {
        Value::typed_array(elem_ty(vt), items)
    } else {
        Value::native(MultiArray { dims, elem: elem_ty(vt), items: RefCell::new(items) })
    }
}

unsafe fn put(psa: *mut SAFEARRAY, vt: VARENUM, idx: &[i32], v: &VARIANT) -> windows::core::Result<()> {
    let u = &v.Anonymous.Anonymous.Anonymous;
    let p: *const c_void = match vt {
        VT_VARIANT => v as *const _ as *const c_void,
        // Strings and interfaces are passed as the pointer itself.
        VT_BSTR | VT_DISPATCH | VT_UNKNOWN => u.byref as *const c_void,
        VT_DECIMAL => &v.Anonymous.decVal as *const _ as *const c_void,
        _ => u as *const _ as *const c_void,
    };
    SafeArrayPutElement(psa, idx.as_ptr(), p)
}

fn array_variant(vt: VARENUM, psa: *mut SAFEARRAY) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let h = &mut *v.Anonymous.Anonymous;
        h.vt = VARENUM(VT_ARRAY.0 | vt.0);
        h.Anonymous.parray = psa;
    }
    v
}

/// One-dimensional array of `vt` elements.
pub fn vector(vt: VARENUM, items: &[Value]) -> R<VARIANT> {
    unsafe {
        let psa = SafeArrayCreateVector(vt, 0, items.len() as u32);
        if psa.is_null() {
            return fail(0x8007_000E_u32 as i32);
        }
        let out = array_variant(vt, psa);
        if vt == VT_UI1 {
            let mut p: *mut c_void = std::ptr::null_mut();
            check(SafeArrayAccessData(psa, &mut p))?;
            for (i, x) in items.iter().enumerate() {
                *(p as *mut u8).add(i) = x.as_i64().unwrap_or(0) as u8;
            }
            let _ = SafeArrayUnaccessData(psa);
            return Ok(out);
        }
        for (i, x) in items.iter().enumerate() {
            let x = to_variant(x)?;
            check(put(psa, vt, &[i as i32], &x))?;
        }
        Ok(out)
    }
}

fn scalar(vt: VARENUM, f: impl FnOnce(&mut VARIANT_0_0_0)) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let h = &mut *v.Anonymous.Anonymous;
        h.vt = vt;
        f(&mut h.Anonymous);
    }
    v
}

pub fn bstr(s: &str) -> VARIANT {
    VARIANT::from(BSTR::from(s))
}

pub fn to_variant(v: &Value) -> R<VARIANT> {
    Ok(match v {
        Value::Null | Value::Empty => VARIANT::default(),
        Value::Bool(b) => VARIANT::from(*b),
        Value::Char(c) => VARIANT::from(*c as u32 as u16),
        Value::Byte(n) => VARIANT::from(*n),
        Value::SByte(n) => VARIANT::from(*n),
        Value::Short(n) => VARIANT::from(*n),
        Value::UShort(n) => VARIANT::from(*n),
        Value::Int(n) => VARIANT::from(*n),
        Value::UInt(n) => VARIANT::from(*n),
        Value::Long(n) => scalar(VT_I8, |u| u.llVal = *n),
        Value::ULong(n) => scalar(VT_UI8, |u| u.ullVal = *n),
        Value::Single(n) => VARIANT::from(*n),
        Value::Double(n) => VARIANT::from(*n),
        Value::Decimal(d) => {
            let mut o = VARIANT::default();
            unsafe {
                o.Anonymous.decVal = to_decimal(d);
                (*o.Anonymous.Anonymous).vt = VT_DECIMAL;
            }
            o
        }
        Value::Date(d) => scalar(VT_DATE, |u| u.date = to_oa(d.ticks)),
        Value::Enum(_, n) => VARIANT::from(*n as i32),
        Value::Array(a) => {
            let items = a.items.borrow();
            let vt = if a.kind == ArrKind::ArrayList { VT_VARIANT } else { vt_of(&a.elem) };
            return vector(vt, &items);
        }
        Value::Native(n) => {
            if let Some(c) = n.downcast::<ComObj>() {
                return match (&*c.disp.borrow(), &*c.unk.borrow()) {
                    (Some(d), _) => Ok(VARIANT::from(d.clone())),
                    (None, Some(u)) => Ok(VARIANT::from(u.clone())),
                    _ => released(),
                };
            }
            if n.downcast::<Missing>().is_some() {
                return Ok(scalar(VT_ERROR, |u| u.scode = DISP_E_PARAMNOTFOUND));
            }
            if let Some(s) = n.downcast::<rsh_core::script::SwitchParam>() {
                return Ok(VARIANT::from(s.0));
            }
            if let Some(a) = n.downcast::<MultiArray>() {
                return a.to_variant();
            }
            if let Some(items) = n.enumerate() {
                return vector(VT_VARIANT, &items);
            }
            bstr(&n.to_str())
        }
        Value::Obj(o) => {
            let b = o.base.borrow().clone();
            if !b.is_null() {
                return to_variant(&b);
            }
            if &*v.type_name() == "System.DBNull" {
                return Ok(scalar(VT_NULL, |_| {}));
            }
            bstr(&v.to_str())
        }
        v => bstr(&v.to_str()),
    })
}

/// An array with several dimensions, such as the values of an Excel range.
pub struct MultiArray {
    /// Lower bound and length of each dimension.
    pub dims: Vec<(i32, usize)>,
    pub elem: Ty,
    pub items: RefCell<Vec<Value>>,
}

impl MultiArray {
    fn offset(&self, i: &[Value]) -> Option<R<usize>> {
        if i.len() != self.dims.len() {
            return None;
        }
        let mut at = 0usize;
        for (x, (l, n)) in i.iter().zip(&self.dims) {
            let k = x.as_i64()? - *l as i64;
            if k < 0 || k >= *n as i64 {
                return Some(throw("System.IndexOutOfRangeException", "Index was outside the bounds of the array.", "System.IndexOutOfRangeException", "OperationStopped", Value::Null));
            }
            at = at * n + k as usize;
        }
        Some(Ok(at))
    }
    fn to_variant(&self) -> R<VARIANT> {
        let vt = vt_of(&self.elem);
        let b: Vec<SAFEARRAYBOUND> = self.dims.iter().map(|d| SAFEARRAYBOUND { cElements: d.1 as u32, lLbound: d.0 }).collect();
        unsafe {
            let psa = SafeArrayCreate(vt, b.len() as u32, b.as_ptr());
            if psa.is_null() {
                return fail(0x8007_000E_u32 as i32);
            }
            let out = array_variant(vt, psa);
            let mut idx: Vec<i32> = self.dims.iter().map(|d| d.0).collect();
            for x in self.items.borrow().iter() {
                let x = to_variant(x)?;
                check(put(psa, vt, &idx, &x))?;
                for k in (0..idx.len()).rev() {
                    idx[k] += 1;
                    if idx[k] < self.dims[k].0 + self.dims[k].1 as i32 {
                        break;
                    }
                    idx[k] = self.dims[k].0;
                }
            }
            Ok(out)
        }
    }
}

impl NativeObj for MultiArray {
    fn type_name(&self) -> Rc<str> {
        format!("{}[{}]", self.elem.full_name(), ",".repeat(self.dims.len() - 1)).into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        vec![self.type_name(), "System.Array".into(), "System.Object".into()]
    }
    fn props(&self) -> Vec<Rc<str>> {
        ["Length", "LongLength", "Rank", "Count"].map(Rc::from).to_vec()
    }
    fn methods(&self) -> &'static [&'static str] {
        &["GetLength", "GetLowerBound", "GetUpperBound", "GetValue", "SetValue"]
    }
    fn get(&self, n: &str) -> Option<Value> {
        let len = self.items.borrow().len();
        Some(match n.to_ascii_lowercase().as_str() {
            "length" | "count" => Value::Int(len as i32),
            "longlength" => Value::Long(len as i64),
            "rank" => Value::Int(self.dims.len() as i32),
            _ => return None,
        })
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        let dim = |a: &[Value]| a.first().and_then(|v| v.as_i64()).and_then(|i| self.dims.get(i as usize).copied());
        match n.to_ascii_lowercase().as_str() {
            "getlength" => dim(a).map(|d| Ok(Value::Int(d.1 as i32))),
            "getlowerbound" => dim(a).map(|d| Ok(Value::Int(d.0))),
            "getupperbound" => dim(a).map(|d| Ok(Value::Int(d.0 + d.1 as i32 - 1))),
            "getvalue" => self.index_many(a),
            "setvalue" => self.set_index_many(a.get(1..)?, &a[0]).map(|r| r.map(|_| Value::Empty)),
            _ => None,
        }
    }
    fn index_many(&self, i: &[Value]) -> Option<R<Value>> {
        Some(self.offset(i)?.map(|k| self.items.borrow()[k].clone()))
    }
    fn set_index_many(&self, i: &[Value], v: &Value) -> Option<R<()>> {
        Some(self.offset(i)?.map(|k| self.items.borrow_mut()[k] = v.clone()))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        Some(self.items.borrow().clone())
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- type information ----------------------------------------------------------

const GET: u8 = 1;
const PUT: u8 = 2;
const PUTREF: u8 = 4;
const CALL: u8 = 8;

struct ComMember {
    name: Rc<str>,
    id: i32,
    kinds: u8,
    /// The getter needs arguments.
    params: bool,
    void: bool,
    /// Signatures for `Get-Member`.
    defs: Vec<String>,
}

struct ComType {
    guid: GUID,
    members: Vec<ComMember>,
    by_name: FxHashMap<String, usize>,
}

impl ComType {
    fn find(&self, n: &str) -> Option<&ComMember> {
        self.by_name.get(&n.to_ascii_lowercase()).map(|i| &self.members[*i])
    }
    fn enumerable(&self) -> bool {
        self.members.iter().any(|m| m.id == DISPID_NEWENUM)
    }
}

unsafe fn type_text(ti: &ITypeInfo, t: &TYPEDESC) -> String {
    let u = &t.Anonymous;
    match t.vt {
        VT_PTR => return if u.lptdesc.is_null() { "Unknown!".into() } else { type_text(ti, &*u.lptdesc) },
        VT_SAFEARRAY => return if u.lptdesc.is_null() { "SAFEARRAY()".into() } else { format!("SAFEARRAY({})", type_text(ti, &*u.lptdesc)) },
        VT_USERDEFINED => {
            let mut n = BSTR::new();
            let mut ctx = 0u32;
            if let Ok(r) = ti.GetRefTypeInfo(u.hreftype) {
                if r.GetDocumentation(-1, Some(&mut n), None, &mut ctx, None).is_ok() {
                    return n.to_string();
                }
            }
            return "UnknownCustomtype".into();
        }
        _ => {}
    }
    match t.vt {
        VT_I1 => "char",
        VT_I2 => "short",
        VT_I4 | VT_INT | VT_HRESULT => "int",
        VT_I8 => "int64",
        VT_R4 => "float",
        VT_R8 => "double",
        VT_UI1 => "byte",
        VT_UI2 => "ushort",
        VT_UI4 | VT_UINT => "uint",
        VT_UI8 => "uint64",
        VT_BSTR | VT_LPSTR | VT_LPWSTR => "string",
        VT_DATE => "Date",
        VT_BOOL => "bool",
        VT_CY => "currency",
        VT_DECIMAL => "decimal",
        VT_CLSID => "clsid",
        VT_DISPATCH => "IDispatch",
        VT_UNKNOWN => "IUnknown",
        VT_VARIANT => "Variant",
        VT_VOID => "void",
        VT_ARRAY => "object[]",
        _ => "Unknown!",
    }
    .into()
}

unsafe fn load_type(disp: &IDispatch) -> Option<Rc<ComType>> {
    thread_local!(static CACHE: RefCell<FxHashMap<u128, Rc<ComType>>> = RefCell::default());
    if disp.GetTypeInfoCount().ok()? == 0 {
        return None;
    }
    let mut ti = disp.GetTypeInfo(0, LCID_USER).ok()?;
    let mut pa = ti.GetTypeAttr().ok()?;
    if (*pa).typekind == TKIND_COCLASS {
        // Use the default interface of the class.
        let n = (*pa).cImplTypes;
        ti.ReleaseTypeAttr(pa);
        let mut found = None;
        for i in 0..n as u32 {
            if ti.GetImplTypeFlags(i).is_ok_and(|f| f.contains(IMPLTYPEFLAG_FDEFAULT) && !f.contains(IMPLTYPEFLAG_FSOURCE)) {
                found = ti.GetRefTypeOfImplType(i).ok().and_then(|h| ti.GetRefTypeInfo(h).ok());
                break;
            }
        }
        ti = found?;
        pa = ti.GetTypeAttr().ok()?;
    }
    if (*pa).typekind == TKIND_INTERFACE && (*pa).wTypeFlags & TYPEFLAG_FDUAL.0 as u16 != 0 {
        // The dispatch half of a dual interface also lists inherited members.
        if let Ok(d) = ti.GetRefTypeOfImplType(u32::MAX).and_then(|h| ti.GetRefTypeInfo(h)) {
            ti.ReleaseTypeAttr(pa);
            ti = d;
            pa = ti.GetTypeAttr().ok()?;
        }
    }
    let guid = (*pa).guid;
    let (nf, nv) = ((*pa).cFuncs, (*pa).cVars);
    ti.ReleaseTypeAttr(pa);
    let named = guid != GUID::zeroed();
    if named {
        if let Some(t) = CACHE.with(|c| c.borrow().get(&guid.to_u128()).cloned()) {
            return Some(t);
        }
    }
    let mut t = ComType { guid, members: Vec::new(), by_name: FxHashMap::default() };
    let add = |t: &mut ComType, name: String, id: i32, kind: u8, params: bool, void: bool, def: String| {
        let k = name.to_ascii_lowercase();
        match t.by_name.get(&k) {
            Some(i) => {
                let m = &mut t.members[*i];
                m.kinds |= kind;
                if kind & (GET | CALL) != 0 {
                    m.params = params;
                    m.void = void;
                    if m.defs.is_empty() || kind & CALL != 0 {
                        m.defs.push(def);
                    }
                } else if m.defs.is_empty() {
                    m.defs.push(def);
                }
            }
            None => {
                t.by_name.insert(k, t.members.len());
                t.members.push(ComMember { name: name.into(), id, kinds: kind, params, void, defs: vec![def] });
            }
        }
    };
    for i in 0..nf as u32 {
        let Ok(pf) = ti.GetFuncDesc(i) else { continue };
        let f = &*pf;
        // Hidden and restricted members (IUnknown, IDispatch) are not listed.
        let restricted = f.wFuncFlags.0 & FUNCFLAG_FRESTRICTED.0 != 0;
        let mut names = vec![BSTR::new(); f.cParams as usize + 1];
        let mut got = 0u32;
        if (!restricted || f.memid == DISPID_NEWENUM) && ti.GetNames(f.memid, &mut names, &mut got).is_ok() && got > 0 {
            let kind = match f.invkind {
                INVOKE_PROPERTYGET => GET,
                INVOKE_PROPERTYPUT => PUT,
                INVOKE_PROPERTYPUTREF => PUTREF,
                _ => CALL,
            };
            let ret = type_text(&ti, &f.elemdescFunc.tdesc);
            let mut args = Vec::new();
            let mut required = 0;
            for k in 0..f.cParams as usize {
                let e = &*f.lprgelemdescParam.add(k);
                // A setter ends with the new value, which has no name.
                if kind & (PUT | PUTREF) != 0 && k + 1 == f.cParams as usize {
                    break;
                }
                let flags = e.Anonymous.paramdesc.wParamFlags;
                if flags.0 & (PARAMFLAG_FRETVAL.0 | PARAMFLAG_FLCID.0) != 0 {
                    continue;
                }
                if flags.0 & PARAMFLAG_FOPT.0 == 0 && (k as i16) < f.cParams - f.cParamsOpt.max(0) {
                    required += 1;
                }
                let n = names.get(k + 1).map(|b| b.to_string()).unwrap_or_default();
                args.push(format!("{} {n}", type_text(&ti, &e.tdesc)));
            }
            let _ = required;
            let params = !args.is_empty();
            let name = names[0].to_string();
            add(&mut t, name.clone(), f.memid, kind, params, ret == "void", format!("{ret} {name} ({})", args.join(", ")));
        }
        ti.ReleaseFuncDesc(pf);
    }
    for i in 0..nv as u32 {
        let Ok(pv) = ti.GetVarDesc(i) else { continue };
        let v = &*pv;
        let mut names = vec![BSTR::new(); 1];
        let mut got = 0u32;
        if v.varkind == VAR_DISPATCH && ti.GetNames(v.memid, &mut names, &mut got).is_ok() && got > 0 {
            let ret = type_text(&ti, &v.elemdescVar.tdesc);
            let name = names[0].to_string();
            let ro = v.wVarFlags.0 & VARFLAG_FREADONLY.0 != 0;
            add(&mut t, name.clone(), v.memid, if ro { GET } else { GET | PUT }, false, false, format!("{ret} {name} ()"));
        }
        ti.ReleaseVarDesc(pv);
    }
    let t = Rc::new(t);
    if named {
        CACHE.with(|c| c.borrow_mut().insert(guid.to_u128(), t.clone()));
    }
    Some(t)
}

// ---- objects -------------------------------------------------------------------

pub struct ComObj {
    disp: RefCell<Option<IDispatch>>,
    unk: RefCell<Option<windows::core::IUnknown>>,
    info: OnceCell<Option<Rc<ComType>>>,
    /// Asked before and found not to be a collection.
    single: Cell<bool>,
}

enum Fail {
    Hr(i32),
    Info { hr: i32, text: String, source: String },
    Flow(Flow),
}
impl From<Flow> for Fail {
    fn from(f: Flow) -> Fail {
        Fail::Flow(f)
    }
}

fn released<T>() -> R<T> {
    raise(Exception::new("System.Runtime.InteropServices.InvalidComObjectException", "COM object that has been separated from its underlying RCW cannot be used."))
}

impl ComObj {
    pub fn wrap(d: IDispatch) -> Value {
        Value::native(ComObj { disp: RefCell::new(Some(d)), unk: RefCell::new(None), info: OnceCell::new(), single: Cell::new(false) })
    }
    pub fn wrap_unknown(u: windows::core::IUnknown) -> Value {
        match u.cast::<IDispatch>() {
            Ok(d) => Self::wrap(d),
            Err(_) => Value::native(ComObj { disp: RefCell::new(None), unk: RefCell::new(Some(u)), info: OnceCell::new(), single: Cell::new(true) }),
        }
    }
    pub fn unknown(&self) -> Option<windows::core::IUnknown> {
        self.unk.borrow().clone().or_else(|| self.dispatch().and_then(|d| d.cast().ok()))
    }
    pub fn dispatch(&self) -> Option<IDispatch> {
        self.disp.borrow().clone()
    }
    fn info(&self) -> Option<Rc<ComType>> {
        self.info.get_or_init(|| self.dispatch().and_then(|d| unsafe { load_type(&d) })).clone()
    }
    fn dispid(&self, d: &IDispatch, name: &str) -> Option<i32> {
        if let Some(m) = self.info().as_ref().and_then(|t| t.find(name)) {
            return Some(m.id);
        }
        let h = HSTRING::from(name);
        let p = PCWSTR(h.as_ptr());
        let mut id = 0i32;
        unsafe { d.GetIDsOfNames(&GUID::zeroed(), &p, 1, LCID_USER, &mut id).ok()? };
        Some(id)
    }

    fn invoke(&self, d: &IDispatch, id: i32, flags: u16, args: &[Value], put: Option<&Value>) -> Result<Value, Fail> {
        // Arguments go in reverse order; the new value of a property is named.
        let mut raw: Vec<VARIANT> = Vec::with_capacity(args.len() + 1);
        let mut refs: Vec<(usize, Box<VARIANT>)> = Vec::new();
        if let Some(v) = put {
            raw.push(to_variant(v)?);
        }
        for a in args.iter().rev() {
            if let Some(r) = a.as_native::<PsRef>() {
                let mut b = Box::new(to_variant(&r.read())?);
                let p: *mut VARIANT = &mut *b;
                raw.push(scalar(VARENUM(VT_BYREF.0 | VT_VARIANT.0), |u| u.pvarVal = p));
                refs.push((raw.len() - 1, b));
            } else {
                raw.push(to_variant(a)?);
            }
        }
        let mut named = DISPID_PROPERTYPUT;
        let p = DISPPARAMS {
            rgvarg: raw.as_mut_ptr(),
            rgdispidNamedArgs: if put.is_some() { &mut named } else { std::ptr::null_mut() },
            cArgs: raw.len() as u32,
            cNamedArgs: put.is_some() as u32,
        };
        let mut out = VARIANT::default();
        let mut ex = EXCEPINFO::default();
        let mut bad = 0u32;
        let r = unsafe { d.Invoke(id, &GUID::zeroed(), LCID_USER, DISPATCH_FLAGS(flags), &p, if put.is_some() { None } else { Some(&mut out) }, Some(&mut ex), Some(&mut bad)) };
        for (i, b) in refs {
            // The caller's variable takes the value written by the server.
            let k = raw.len() - 1 - i;
            if let Some(r) = args.get(k).and_then(|a| a.as_native::<PsRef>()) {
                r.write(from_variant(&b));
            }
        }
        match r {
            Ok(()) => Ok(from_variant(&out)),
            Err(e) if e.code().0 == DISP_E_EXCEPTION => {
                if let Some(f) = ex.pfnDeferredFillIn {
                    let _ = unsafe { f(&mut ex) };
                }
                let (text, source) = (ex.bstrDescription.to_string(), ex.bstrSource.to_string());
                let hr = if ex.scode != 0 { ex.scode } else { ex.wCode as i32 };
                unsafe {
                    std::mem::ManuallyDrop::drop(&mut ex.bstrDescription);
                    std::mem::ManuallyDrop::drop(&mut ex.bstrSource);
                    std::mem::ManuallyDrop::drop(&mut ex.bstrHelpFile);
                }
                Err(Fail::Info { hr, text, source })
            }
            Err(e) => Err(Fail::Hr(e.code().0)),
        }
    }

    fn report<T>(&self, f: Fail, name: &str, argc: usize) -> R<T> {
        match f {
            Fail::Hr(DISP_E_BADPARAMCOUNT) => throw(
                "System.Management.Automation.MethodException",
                format!("Cannot find an overload for \"{name}\" and the argument count: \"{argc}\""),
                "RuntimeException",
                "NotSpecified",
                Value::Null,
            ),
            Fail::Flow(f) => Err(f),
            Fail::Info { hr, text, source } => {
                let ty = exception_type(hr);
                let text = if !text.is_empty() {
                    text
                } else if ty.ends_with("COMException") {
                    format!("{} (0x{hr:08X})", message(hr))
                } else {
                    message(hr)
                };
                let mut e = com_exception(ty, hr, &text);
                e.props.push(("Source".into(), Value::string(source)));
                raise(e)
            }
            Fail::Hr(hr) => {
                let ty = match hr {
                    DISP_E_MEMBERNOTFOUND => "System.MissingMemberException",
                    DISP_E_OVERFLOW => "System.OverflowException",
                    DISP_E_TYPEMISMATCH => return raise(com_exception("System.ArgumentException", hr, &format!("Could not convert argument 0 for call to {name}."))),
                    _ => return fail(hr),
                };
                raise(com_exception(ty, hr, &format!("Error while invoking {name}.")))
            }
        }
    }

    fn get_prop(&self, name: &str) -> Option<R<Value>> {
        let d = match self.dispatch() {
            Some(d) => d,
            None if self.unk.borrow().is_none() => return Some(released()),
            None => return None,
        };
        if let Some(m) = self.info().as_ref().and_then(|t| t.find(name)) {
            if m.kinds & GET == 0 || m.params {
                return None;
            }
        }
        let id = self.dispid(&d, name)?;
        match self.invoke(&d, id, DISPATCH_PROPERTYGET.0, &[], None) {
            Ok(v) => Some(Ok(v)),
            // Late-bound methods and indexers are not properties.
            Err(Fail::Hr(DISP_E_MEMBERNOTFOUND | DISP_E_BADPARAMCOUNT)) => None,
            Err(f) => Some(self.report(f, name, 0)),
        }
    }

    fn put_prop(&self, name: &str, args: &[Value], v: &Value) -> Option<R<()>> {
        let Some(d) = self.dispatch() else { return Some(released()) };
        let kinds = self.info().as_ref().and_then(|t| t.find(name)).map(|m| m.kinds);
        if kinds.is_some_and(|k| k & (PUT | PUTREF) == 0) {
            return None;
        }
        let id = self.dispid(&d, name)?;
        Some(self.assign(&d, id, name, kinds, args, v))
    }

    fn assign(&self, d: &IDispatch, id: i32, name: &str, kinds: Option<u8>, args: &[Value], v: &Value) -> R<()> {
        let object = v.as_native::<ComObj>().is_some();
        let order: &[u16] = match kinds {
            Some(k) if k & PUT == 0 => &[DISPATCH_PROPERTYPUTREF.0],
            Some(k) if k & PUTREF == 0 => &[DISPATCH_PROPERTYPUT.0],
            _ if object => &[DISPATCH_PROPERTYPUTREF.0, DISPATCH_PROPERTYPUT.0],
            _ => &[DISPATCH_PROPERTYPUT.0, DISPATCH_PROPERTYPUTREF.0],
        };
        let mut last = Fail::Hr(DISP_E_MEMBERNOTFOUND);
        for (i, f) in order.iter().enumerate() {
            match self.invoke(d, id, *f, args, Some(v)) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let retry = matches!(e, Fail::Hr(DISP_E_MEMBERNOTFOUND | DISP_E_TYPEMISMATCH));
                    if i == 0 || !retry {
                        last = e;
                    }
                    if !retry {
                        break;
                    }
                }
            }
        }
        self.report(last, name, args.len())
    }

    pub fn call_method(&self, name: &str, args: &[Value]) -> Option<R<Value>> {
        let d = match self.dispatch() {
            Some(d) => d,
            None if self.unk.borrow().is_none() => return Some(released()),
            None => return None,
        };
        let info = self.info();
        let m = info.as_ref().and_then(|t| t.find(name));
        if m.is_some_and(|m| m.kinds & (GET | CALL) == 0) {
            return None;
        }
        let id = self.dispid(&d, name)?;
        let flags = match m {
            Some(m) if m.kinds & GET == 0 => DISPATCH_METHOD.0,
            _ => DISPATCH_METHOD.0 | DISPATCH_PROPERTYGET.0,
        };
        match self.invoke(&d, id, flags, args, None) {
            Ok(v) => Some(Ok(if v.is_null() && m.is_some_and(|m| m.void) { Value::Empty } else { v })),
            // `$shell.SpecialFolders('Desktop')`: the arguments belong to the
            // default member of the collection in the property.
            Err(Fail::Hr(DISP_E_BADPARAMCOUNT | DISP_E_MEMBERNOTFOUND)) if !args.is_empty() && m.is_some_and(|m| m.kinds & GET != 0 && !m.params) => {
                let c = match self.invoke(&d, id, DISPATCH_PROPERTYGET.0, &[], None) {
                    Ok(v) => v,
                    Err(f) => return Some(self.report(f, name, 0)),
                };
                match c.as_native::<ComObj>().and_then(|c| c.default_member(args)) {
                    Some(r) => Some(r),
                    None => Some(self.report(Fail::Hr(DISP_E_BADPARAMCOUNT), name, args.len())),
                }
            }
            Err(f) => Some(self.report(f, name, args.len())),
        }
    }

    fn default_member(&self, args: &[Value]) -> Option<R<Value>> {
        let d = self.dispatch()?;
        match self.invoke(&d, DISPID_VALUE, DISPATCH_METHOD.0 | DISPATCH_PROPERTYGET.0, args, None) {
            Ok(v) => Some(Ok(v)),
            Err(Fail::Hr(DISP_E_MEMBERNOTFOUND)) => None,
            Err(f) => Some(self.report(f, "[DISPID=0]", args.len())),
        }
    }

    fn items(&self) -> Option<Vec<Value>> {
        if self.single.get() {
            return None;
        }
        let r = (|| {
            let d = self.dispatch()?;
            if self.info().is_some_and(|t| !t.enumerable()) {
                return None;
            }
            let p = DISPPARAMS::default();
            let mut out = VARIANT::default();
            unsafe {
                d.Invoke(DISPID_NEWENUM, &GUID::zeroed(), LCID_USER, DISPATCH_FLAGS(DISPATCH_METHOD.0 | DISPATCH_PROPERTYGET.0), &p, Some(&mut out), None, None).ok()?;
                let u = &out.Anonymous.Anonymous;
                let e: IEnumVARIANT = match u.vt {
                    VT_UNKNOWN => u.Anonymous.punkVal.as_ref()?.cast().ok()?,
                    VT_DISPATCH => u.Anonymous.pdispVal.as_ref()?.cast().ok()?,
                    _ => return None,
                };
                let mut items = Vec::new();
                loop {
                    let mut v = [VARIANT::default()];
                    let mut n = 0u32;
                    let r = e.Next(&mut v, &mut n);
                    if n == 0 || r.is_err() {
                        break;
                    }
                    items.push(from_variant(&v[0]));
                }
                Some(items)
            }
        })();
        if r.is_none() {
            self.single.set(true);
        }
        r
    }

    /// Lets go of the server object.
    fn release(&self) {
        *self.disp.borrow_mut() = None;
        *self.unk.borrow_mut() = None;
    }
}

impl NativeObj for ComObj {
    fn type_name(&self) -> Rc<str> {
        "System.__ComObject".into()
    }
    fn type_names(&self) -> Vec<Rc<str>> {
        let mut v: Vec<Rc<str>> = Vec::new();
        if let Some(t) = self.info() {
            v.push(format!("System.__ComObject#{{{}}}", format!("{:?}", t.guid).to_ascii_lowercase()).into());
        }
        v.extend(["System.__ComObject", "System.MarshalByRefObject", "System.Object"].map(Rc::from));
        v
    }
    fn props(&self) -> Vec<Rc<str>> {
        self.info().map(|t| t.members.iter().filter(|m| m.kinds & (GET | PUT | PUTREF) != 0 && m.kinds & CALL == 0 && !m.params && m.id != DISPID_NEWENUM).map(|m| m.name.clone()).collect()).unwrap_or_default()
    }
    fn foreign(&self) -> bool {
        true
    }
    fn member_defs(&self) -> Option<Vec<(String, &'static str, String)>> {
        let t = self.info()?;
        let mut o = Vec::new();
        for m in t.members.iter().filter(|m| m.id != DISPID_NEWENUM) {
            let text = m.defs.join(", ");
            if m.kinds & CALL != 0 {
                o.push((m.name.to_string(), "Method", text));
                continue;
            }
            let mut d = text;
            d.push(' ');
            if m.kinds & GET != 0 {
                d.push_str("{get} ");
            }
            if m.kinds & PUT != 0 {
                d.push_str("{set} ");
            }
            if m.kinds & PUTREF != 0 {
                d.push_str("{set by ref} ");
            }
            o.push((m.name.to_string(), if m.params { "ParameterizedProperty" } else { "Property" }, d));
        }
        Some(o)
    }
    fn set(&self, n: &str, v: &Value) -> Option<R<()>> {
        Some(self.put_prop(n, &[], v).unwrap_or_else(|| {
            throw(
                "System.Management.Automation.SetValueInvocationException",
                format!("Exception setting \"{n}\": \"The property '{n}' cannot be found on this object. Verify that the property exists and can be set.\""),
                "ExceptionWhenSetting",
                "NotSpecified",
                Value::Null,
            )
        }))
    }
    fn call(&self, _: &mut Shell, _: &Value, n: &str, a: &[Value]) -> Option<R<Value>> {
        // The engine asks for properties and indexed setters by these names.
        if let Some(p) = n.strip_prefix("get_") {
            if a.is_empty() {
                return self.get_prop(p);
            }
        }
        if let (Some(p), Some((v, args))) = (n.strip_prefix("set_"), a.split_last()) {
            return self.put_prop(p, args, v).map(|r| r.map(|_| Value::Empty));
        }
        self.call_method(n, a)
    }
    fn index_many(&self, i: &[Value]) -> Option<R<Value>> {
        self.default_member(i)
    }
    fn index(&self, i: &Value) -> Option<Value> {
        self.default_member(std::slice::from_ref(i)).and_then(|r| r.ok())
    }
    fn set_index(&self, i: &Value, v: &Value) -> Option<R<()>> {
        self.set_index_many(std::slice::from_ref(i), v)
    }
    fn set_index_many(&self, i: &[Value], v: &Value) -> Option<R<()>> {
        let d = self.dispatch()?;
        Some(self.assign(&d, DISPID_VALUE, "[DISPID=0]", None, i, v))
    }
    fn enumerate(&self) -> Option<Vec<Value>> {
        self.items()
    }
    fn equals(&self, o: &dyn NativeObj) -> bool {
        let Some(o) = o.as_any().downcast_ref::<ComObj>() else { return false };
        let id = |c: &ComObj| c.dispatch().and_then(|d| d.cast::<windows::core::IUnknown>().ok()).or_else(|| c.unk.borrow().clone()).map(|u| u.as_raw());
        id(self).is_some() && id(self) == id(o)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---- creation ------------------------------------------------------------------

fn class_id(name: &str) -> Result<GUID, i32> {
    init();
    let h = HSTRING::from(name);
    let r = unsafe { if name.starts_with('{') { CLSIDFromString(&h) } else { CLSIDFromProgIDEx(&h) } };
    r.map_err(|e| e.code().0)
}

pub fn create_class(id: &GUID) -> windows::core::Result<Value> {
    init();
    let u: windows::core::IUnknown = unsafe { CoCreateInstance(id, None, CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER | CLSCTX_REMOTE_SERVER)? };
    Ok(ComObj::wrap_unknown(u))
}

/// Starts the server registered under a ProgID.
pub fn create(name: &str) -> Result<Value, (GUID, i32)> {
    let id = class_id(name).map_err(|_| (GUID::zeroed(), 0x8004_0154_u32 as i32))?;
    create_class(&id).map_err(|e| (id, e.code().0))
}

fn symbol(hr: i32) -> &'static str {
    match hr as u32 {
        0x8004_0154 => " (REGDB_E_CLASSNOTREG)",
        0x8007_0005 => " (E_ACCESSDENIED)",
        0x8000_4002 => " (E_NOINTERFACE)",
        0x8007_0057 => " (E_INVALIDARG)",
        _ => "",
    }
}

fn new_com(_: &mut Shell, name: &str) -> R<Value> {
    create(name).or_else(|(id, hr)| {
        let m = message(hr);
        let e = com_exception(
            "System.Runtime.InteropServices.COMException",
            hr,
            &format!("Retrieving the COM class factory for component with CLSID {{{id:?}}} failed due to the following error: {:08x} {m} (0x{hr:08X}{}).", hr as u32, symbol(hr)),
        );
        Err(Flow::Throw(Rc::new(ErrorRecord::from_exception(Value::native(e), "NoCOMClassIdentified,Microsoft.PowerShell.Commands.NewObjectCommand", "ResourceUnavailable", Value::Null))))
    })
}

const CLASS: &str = "System.__ComObject";

fn statics(sh: &mut Shell, ty: &str, name: &str, args: Option<&[Value]>) -> Option<R<Value>> {
    let l = name.to_ascii_lowercase();
    match (ty, l.as_str(), args) {
        ("System.Type", "missing", None) | ("System.Reflection.Missing", "value", None) => Some(Ok(Value::native(Missing))),
        ("System.Type" | "System.RuntimeType", "gettypefromprogid" | "gettypefromclsid", Some(a)) => {
            let n = match a.first()? {
                Value::Guid(_) => format!("{{{}}}", a[0].to_str()),
                v if l == "gettypefromclsid" => format!("{{{}}}", v.to_str().trim_matches(['{', '}'])),
                v => v.to_str().to_string(),
            };
            Some(match class_id(&n) {
                Ok(id) => Ok(Value::Type(Rc::new(Ty::Named(format!("{CLASS}+{{{id:?}}}").into())))),
                Err(hr) if a.get(1).is_some_and(|v| v.truthy()) => fail(hr),
                Err(_) => Ok(Value::Null),
            })
        }
        ("System.Runtime.InteropServices.Marshal", _, Some(a)) => {
            let com = a.first().and_then(|v| v.unwrap_base().as_native::<ComObj>().map(|_| v.unwrap_base()));
            Some(match l.as_str() {
                "releasecomobject" | "finalreleasecomobject" => match com {
                    Some(c) => {
                        c.as_native::<ComObj>().unwrap().release();
                        Ok(Value::Int(0))
                    }
                    None => throw("System.ArgumentException", "The object's type must be __ComObject or derived from __ComObject. (Parameter 'o')", "ArgumentException", "NotSpecified", Value::Null),
                },
                "iscomobject" => Ok(Value::Bool(com.is_some())),
                "bindtomoniker" => {
                    init();
                    let h = HSTRING::from(&*a.first()?.to_str());
                    let r: windows::core::Result<windows::core::IUnknown> = unsafe { CoGetObject(&h, None) };
                    check(r).map(ComObj::wrap_unknown)
                }
                "getexceptionforhr" => {
                    let hr = a.first()?.as_i64()? as i32;
                    if hr >= 0 {
                        return Some(Ok(Value::Null));
                    }
                    let ty = exception_type(hr);
                    let m = message(hr);
                    Ok(Value::native(com_exception(ty, hr, &if ty.ends_with("COMException") { format!("{m} (0x{hr:08X})") } else { m })))
                }
                "throwexceptionforhr" => {
                    let hr = a.first()?.as_i64()? as i32;
                    if hr >= 0 {
                        Ok(Value::Empty)
                    } else {
                        fail(hr)
                    }
                }
                _ => {
                    let _ = sh;
                    return None;
                }
            })
        }
        _ => None,
    }
}

fn construct(_: &mut Shell, ty: &str, _: &[Value]) -> Option<R<Value>> {
    let id = ty.strip_prefix(CLASS)?.strip_prefix('+')?;
    Some(match class_id(id) {
        Ok(id) => check(create_class(&id)),
        Err(hr) => fail(hr),
    })
}

pub fn register(sh: &mut Shell) {
    sh.ext.com = Some(Rc::new(new_com));
    sh.ext.statics.push(Rc::new(statics));
    sh.ext.constructors.push(Rc::new(construct));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsh_core::datetime::TICKS_DAY;

    #[test]
    fn automation_dates() {
        for t in [OA_EPOCH, OA_EPOCH + TICKS_DAY / 4, OA_EPOCH - TICKS_DAY * 3 / 4, 638_397_758_450_000_000] {
            assert_eq!(from_oa(to_oa(t)).ticks, t);
        }
    }

    #[test]
    fn variants() {
        for v in [Value::Int(-5), Value::Long(1 << 40), Value::Bool(true), Value::str("a"), Value::Byte(3), Value::Double(0.5), Value::Decimal(Decimal::new(-12345, 3)), Value::Null] {
            assert!(from_variant(&to_variant(&v).ok().unwrap()).same(&v));
        }
        let a = from_variant(&to_variant(&Value::strings(["x", "y"])).ok().unwrap());
        assert_eq!((&*a.type_name(), &*a.to_str()), ("System.String[]", "x y"));
        let m = MultiArray { dims: vec![(1, 2), (1, 3)], elem: Ty::Object, items: RefCell::new((0..6).map(Value::Int).collect()) };
        let b = from_variant(&m.to_variant().ok().unwrap());
        let b = b.as_native::<MultiArray>().unwrap();
        assert_eq!(b.index_many(&[Value::Int(2), Value::Int(1)]).unwrap().ok().unwrap().as_i64(), Some(3));
    }
}
