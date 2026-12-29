//! Case-insensitive name interning for variables.

use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::Rc;

struct Table {
    map: FxHashMap<Rc<str>, u32>,
    names: Vec<Rc<str>>,
}

thread_local! {
    static T: RefCell<Table> = RefCell::new(Table { map: Default::default(), names: vec![] });
}

pub fn intern(name: &str) -> u32 {
    T.with(|t| {
        let mut t = t.borrow_mut();
        let low = if name.bytes().any(|b| b.is_ascii_uppercase() || b >= 128) { name.to_lowercase().into() } else { std::borrow::Cow::Borrowed(name) };
        if let Some(i) = t.map.get(&*low) {
            return *i;
        }
        let i = t.names.len() as u32;
        t.names.push(name.into());
        t.map.insert(low.as_ref().into(), i);
        i
    })
}

/// The name as first written.
pub fn name(sym: u32) -> Rc<str> {
    T.with(|t| t.borrow().names[sym as usize].clone())
}
