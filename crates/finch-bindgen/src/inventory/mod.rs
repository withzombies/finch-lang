//! Rust crate public API inventory extraction, explicit inventory manifests,
//! two export policies (`exports = [...]` vs `exports = "*"`), and API snapshot
//! comparison (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

mod collector;
mod explicit;
mod lexer;
mod resolve;
mod snapshot;
mod types;

#[cfg(test)]
mod tests;

pub(crate) use collector::read_cargo_package_metadata;
pub use collector::{ExtractContext, extract_crate_inventory, parse_rust_source};
pub use explicit::{
    CrateInventory, ExplicitFunctionEntry, ExplicitInventory, ExplicitParamEntry,
    ExplicitTypeEntry, ExplicitUnsupportedEntry,
};
pub use resolve::{ResolvedExports, resolve_exports};
pub use snapshot::{ApiDiff, ApiSnapshot};
pub use types::{
    FinchType, OpaqueTypeKind, ReceiverKind, RustFunctionItem, RustParam, RustType, RustTypeItem,
};
