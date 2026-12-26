//! Explicit TOML inventory manifest, a deterministic fixture for the tests.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

use crate::error::{BindgenError, UnsupportedItemInfo};

use super::types::{
    CrateInventory, OpaqueTypeKind, ReceiverKind, RustFunctionItem, RustParam, RustType,
    RustTypeItem,
};

/// Explicit checked inventory manifest format (`guide/src/json-and-rust-interop.md#selected-exports-exports--`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitInventory {
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version.
    #[serde(default)]
    pub crate_version: Option<String>,
    /// Declared nominal types.
    #[serde(default)]
    pub types: Vec<ExplicitTypeEntry>,
    /// Declared functions and methods.
    #[serde(default)]
    pub functions: Vec<ExplicitFunctionEntry>,
    /// Optional explicitly recorded unsupported public items (e.g. `pub trait`).
    #[serde(default)]
    pub unsupported_items: Vec<ExplicitUnsupportedEntry>,
}

/// Type entry in [`ExplicitInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitTypeEntry {
    /// Canonical Rust path (e.g. `Regex`).
    pub path: String,
    /// `Struct` or `Enum` (defaults to `Struct`).
    #[serde(default = "default_opaque_kind")]
    pub kind: OpaqueTypeKind,
    /// Visibility (defaults to `true`).
    #[serde(default = "default_true")]
    pub is_pub: bool,
    /// Generic parameters, if any.
    #[serde(default)]
    pub generics: Vec<String>,
}

/// Function/method entry in [`ExplicitInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitFunctionEntry {
    /// Canonical Rust path (e.g. `add`, `Regex::new`, `Regex::is_match`).
    pub path: String,
    /// Visibility (defaults to `true`).
    #[serde(default = "default_true")]
    pub is_pub: bool,
    /// Receiver kind (defaults to `None`).
    #[serde(default = "default_receiver")]
    pub receiver: ReceiverKind,
    /// Generic parameter names.
    #[serde(default)]
    pub generics: Vec<String>,
    /// Whether declared `async fn`.
    #[serde(default)]
    pub is_async: bool,
    /// Whether declared `unsafe fn`.
    #[serde(default)]
    pub is_unsafe: bool,
    /// Non-receiver parameters (`name` + Rust `ty` string).
    #[serde(default)]
    pub params: Vec<ExplicitParamEntry>,
    /// Rust return type string (defaults to `"()"`).
    #[serde(default = "default_unit_str")]
    pub return_type: String,
}

/// Parameter entry in [`ExplicitFunctionEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitParamEntry {
    /// Parameter name.
    pub name: String,
    /// Rust type expression string (e.g. `"&str"`, `"i64"`, `"Option<String>"`).
    pub ty: String,
}

/// Unsupported public item entry in [`ExplicitInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitUnsupportedEntry {
    /// Canonical Rust path.
    pub path: String,
    /// Reason why it is unsupported.
    pub reason: String,
}

const fn default_true() -> bool {
    true
}

const fn default_opaque_kind() -> OpaqueTypeKind {
    OpaqueTypeKind::Struct
}

const fn default_receiver() -> ReceiverKind {
    ReceiverKind::None
}

fn default_unit_str() -> String {
    "()".to_string()
}

impl ExplicitInventory {
    /// Parses an explicit inventory TOML document.
    pub fn from_toml_str(src: &str) -> Result<Self, BindgenError> {
        toml::from_str(src).map_err(|err| BindgenError::InventoryParse {
            path: PathBuf::from("<explicit-inventory>"),
            message: err.to_string(),
        })
    }

    /// Converts this explicit manifest into a [`CrateInventory`].
    pub fn into_inventory(self) -> CrateInventory {
        let mut inv = CrateInventory {
            crate_name: self.crate_name,
            crate_version: self.crate_version,
            types: BTreeMap::new(),
            functions: BTreeMap::new(),
            unsupported_public_items: Vec::new(),
        };

        for ty in self.types {
            let name = ty.path.rsplit("::").next().unwrap_or(&ty.path).to_string();
            inv.types.insert(
                ty.path.clone(),
                RustTypeItem {
                    rust_path: ty.path,
                    name,
                    kind: ty.kind,
                    is_pub: ty.is_pub,
                    generics: ty.generics,
                    source_file: None,
                    line: None,
                },
            );
        }

        for func in self.functions {
            let (owner_type, item_name) = split_owner_and_item(&func.path, &inv.types);
            let requires_static_input =
                func.params.iter().any(|param| param.ty.contains("'static"));
            let params = func
                .params
                .into_iter()
                .map(|p| RustParam {
                    name: p.name,
                    ty: RustType::parse(&p.ty, owner_type.as_deref(), &func.generics)
                        .resolve_self(owner_type.as_deref()),
                })
                .collect();
            let return_type =
                RustType::parse(&func.return_type, owner_type.as_deref(), &func.generics)
                    .resolve_self(owner_type.as_deref());
            inv.functions.insert(
                func.path.clone(),
                RustFunctionItem {
                    rust_path: func.path,
                    owner_type,
                    item_name,
                    is_pub: func.is_pub,
                    receiver: func.receiver,
                    generics: func.generics,
                    is_async: func.is_async,
                    requires_static_input,
                    is_unsafe: func.is_unsafe,
                    params,
                    return_type,
                    source_file: None,
                    line: None,
                },
            );
        }

        for unsup in self.unsupported_items {
            inv.unsupported_public_items.push(UnsupportedItemInfo {
                rust_path: unsup.path,
                reason: unsup.reason,
                suggestion:
                    "switch to a selected export list in `finch.toml` or write a concrete adapter"
                        .to_string(),
            });
        }

        inv
    }
}

fn split_owner_and_item(
    path: &str,
    known_types: &BTreeMap<String, RustTypeItem>,
) -> (Option<String>, String) {
    if let Some((prefix, leaf)) = path.rsplit_once("::") {
        // Treat `Type::method` as owned if `prefix` is a known type or its last segment
        // starts with an uppercase ASCII letter (standard Rust type convention).
        let last_seg = prefix.rsplit("::").next().unwrap_or(prefix);
        let looks_like_type = known_types.contains_key(prefix)
            || last_seg
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase());
        if looks_like_type {
            return (Some(prefix.to_string()), leaf.to_string());
        }
        return (None, leaf.to_string());
    }
    (None, path.to_string())
}
