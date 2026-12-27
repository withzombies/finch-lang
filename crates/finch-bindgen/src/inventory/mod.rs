//! Rust crate public API inventory extraction and two export policies
//! (`exports = [...]` vs `exports = "*"`) (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

mod collector;
#[cfg(test)]
mod explicit;
mod lexer;
mod resolve;
mod types;

#[cfg(test)]
mod tests;

pub(crate) use collector::read_cargo_package_metadata;
pub use collector::{ExtractContext, extract_crate_inventory, parse_rust_source};
pub use resolve::{ResolvedExports, resolve_exports};
pub use types::{
    CrateInventory, FinchType, OpaqueTypeKind, ReceiverKind, RustFunctionItem, RustItemSource,
    RustParam, RustType, RustTypeItem,
};
