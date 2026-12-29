//! RustyShell core: parser, interpreter, object model, formatting.

#![allow(clippy::too_many_arguments, clippy::type_complexity, clippy::mutable_key_type, clippy::large_enum_variant)]

/// Boilerplate shared by all `NativeObj` implementations.
#[macro_export]
macro_rules! as_any {
    () => {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    };
}

pub mod ast;
pub mod astobj;
pub mod semantic;
pub mod reflect;
pub mod binder;
pub mod culture;
pub mod datetime;
pub mod dotnet;
pub mod encoding;
pub mod error;
mod flat;
pub mod fmtstr;
pub mod format;
pub mod host;
mod icu;
pub mod internals;
pub mod interp;
pub mod members;
pub mod module;
pub mod native;
pub mod num;
pub mod ops;
pub mod parser;
pub mod pipeline;
pub mod propexpr;
mod quick;
pub mod provider;
pub mod proxy;
pub mod script;
pub mod session;
pub mod shellobj;
pub mod state;
pub mod sym;
pub mod text;
pub mod types;
pub mod value;
pub mod wire;

/// PowerShell language version this shell is modelled on.
pub const PS_VERSION: (u32, u32, u32) = (7, 7, 1);
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
