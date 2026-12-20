//! Rust crate public API inventory extraction, explicit inventory manifests,
//! two export policies (`exports = [...]` vs `exports = "*"`), and API snapshot
//! comparison (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use finch_abi::SupportedTarget;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{BindgenError, UnsupportedItemInfo};
use crate::manifest::{ExportPolicy, RustPackageConfig};

/// FFI-bridgeable Rust type classification.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RustType {
    /// `i8`
    I8,
    /// `i16`
    I16,
    /// `i32`
    I32,
    /// `i64`
    I64,
    /// `u8`
    U8,
    /// `u16`
    U16,
    /// `u32`
    U32,
    /// `u64`
    U64,
    /// `isize`
    Isize,
    /// `usize`
    Usize,
    /// `f64`
    F64,
    /// `bool`
    Bool,
    /// `()`
    Unit,
    /// `&str`
    StrRef,
    /// `String`
    StringOwned,
    /// `&[u8]`
    ByteSliceRef,
    /// `Vec<u8>`
    VecU8,
    /// `Option<T>`
    Option(Box<RustType>),
    /// `Result<T, E>`
    Result {
        /// Success type `T`.
        ok: Box<RustType>,
        /// Error type `E`.
        err: Box<RustType>,
    },
    /// Owned opaque Rust struct/enum (e.g. `Regex`, `Error`).
    Opaque(String),
    /// Shared borrowed opaque Rust struct/enum (`&Regex`).
    OpaqueRef(String),
    /// Mutable borrowed opaque Rust struct/enum (`&mut Regex`).
    OpaqueMutRef(String),
    /// Owned `Self`.
    SelfVal,
    /// Borrowed `&Self`.
    SelfRef,
    /// Mutable borrowed `&mut Self`.
    SelfMutRef,
    /// Any type not directly bridgeable across the C ABI.
    Unsupported(String),
}

impl RustType {
    /// Parses a Rust type expression string into a [`RustType`].
    pub fn parse(raw: &str, owner_type: Option<&str>, generic_params: &[String]) -> Self {
        let s = raw.trim();
        if s.is_empty() || s == "()" {
            return Self::Unit;
        }

        // Reject callbacks, closures, function pointers, raw pointers, and tuples upfront.
        if s.starts_with("fn(")
            || s.starts_with("fn (")
            || s.starts_with("extern ")
            || s.starts_with("unsafe fn")
            || s.starts_with("impl ")
            || s.starts_with("dyn ")
            || s.starts_with('*')
            || (s.starts_with('(') && s.ends_with(')'))
        {
            return Self::Unsupported(s.to_string());
        }

        // Handle reference types: `&T`, `&'a T`, `&mut T`, `&'a mut T`.
        if let Some(after_amp) = s.strip_prefix('&') {
            let mut rest = after_amp.trim_start();
            // Strip optional lifetime `'a` / `'static`.
            if let Some(after_tick) = rest.strip_prefix('\'') {
                let end = after_tick
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after_tick.len());
                rest = after_tick[end..].trim_start();
            }
            let is_mut = if let Some(after_mut) = rest.strip_prefix("mut")
                && after_mut
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '[' || c == '(')
            {
                rest = after_mut.trim_start();
                true
            } else {
                false
            };

            if !is_mut {
                if rest == "str" {
                    return Self::StrRef;
                }
                if normalize_whitespace(rest) == "[u8]" {
                    return Self::ByteSliceRef;
                }
                if rest == "Self" {
                    return Self::SelfRef;
                }
                if is_simple_nominal_path(rest) && !generic_params.iter().any(|g| g == rest) {
                    let clean = strip_module_prefixes(rest);
                    if owner_type.is_some_and(|o| o == clean) {
                        return Self::OpaqueRef(clean.to_string());
                    }
                    if is_builtin_scalar_name(clean) || matches!(clean, "String" | "str") {
                        return Self::Unsupported(s.to_string());
                    }
                    return Self::OpaqueRef(clean.to_string());
                }
                return Self::Unsupported(s.to_string());
            } else {
                if rest == "Self" {
                    return Self::SelfMutRef;
                }
                if is_simple_nominal_path(rest) && !generic_params.iter().any(|g| g == rest) {
                    let clean = strip_module_prefixes(rest);
                    if is_builtin_scalar_name(clean) || matches!(clean, "String" | "str") {
                        return Self::Unsupported(s.to_string());
                    }
                    return Self::OpaqueMutRef(clean.to_string());
                }
                return Self::Unsupported(s.to_string());
            }
        }

        // Check generic type parameter references (e.g. `T`).
        if generic_params.iter().any(|g| g == s) {
            return Self::Unsupported(s.to_string());
        }

        // Handle generic containers: `Option<T>`, `Result<T, E>`, `Vec<u8>`.
        if let Some((head, args_str)) = split_generic_type(s) {
            let clean_head = strip_std_prefix(head);
            let args = split_top_level_comma(args_str);
            match (clean_head, args.as_slice()) {
                ("Option", [inner]) => {
                    return Self::Option(Box::new(Self::parse(inner, owner_type, generic_params)));
                }
                ("Result", [ok, err]) => {
                    return Self::Result {
                        ok: Box::new(Self::parse(ok, owner_type, generic_params)),
                        err: Box::new(Self::parse(err, owner_type, generic_params)),
                    };
                }
                ("Vec", [elem]) if elem.trim() == "u8" => {
                    return Self::VecU8;
                }
                _ => return Self::Unsupported(s.to_string()),
            }
        }

        // Scalar and built-in owned types.
        let clean = strip_std_prefix(s);
        match clean {
            "i8" => Self::I8,
            "i16" => Self::I16,
            "i32" => Self::I32,
            "i64" => Self::I64,
            "u8" => Self::U8,
            "u16" => Self::U16,
            "u32" => Self::U32,
            "u64" => Self::U64,
            "isize" => Self::Isize,
            "usize" => Self::Usize,
            "f64" => Self::F64,
            "bool" => Self::Bool,
            "String" => Self::StringOwned,
            "Self" => Self::SelfVal,
            "f32" | "char" | "str" | "!" => Self::Unsupported(s.to_string()),
            _ => {
                if is_simple_nominal_path(s) {
                    Self::Opaque(strip_module_prefixes(s).to_string())
                } else {
                    Self::Unsupported(s.to_string())
                }
            }
        }
    }

    /// Resolves `Self` / `&Self` / `&mut Self` into concrete opaque type names
    /// when inside an `impl Owner` block.
    pub fn resolve_self(&self, owner_type: Option<&str>) -> Self {
        match self {
            Self::SelfVal => match owner_type {
                Some(o) => Self::Opaque(o.to_string()),
                None => Self::Unsupported("Self".to_string()),
            },
            Self::SelfRef => match owner_type {
                Some(o) => Self::OpaqueRef(o.to_string()),
                None => Self::Unsupported("&Self".to_string()),
            },
            Self::SelfMutRef => match owner_type {
                Some(o) => Self::OpaqueMutRef(o.to_string()),
                None => Self::Unsupported("&mut Self".to_string()),
            },
            Self::Option(inner) => Self::Option(Box::new(inner.resolve_self(owner_type))),
            Self::Result { ok, err } => Self::Result {
                ok: Box::new(ok.resolve_self(owner_type)),
                err: Box::new(err.resolve_self(owner_type)),
            },
            other => other.clone(),
        }
    }

    /// Returns `true` if this type is a fixed-width scalar primitive.
    pub const fn is_scalar(&self) -> bool {
        matches!(
            self,
            Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
                | Self::Isize
                | Self::Usize
                | Self::F64
                | Self::Bool
        )
    }

    /// Validates whether this type is supported in a **parameter** position.
    pub fn validate_param(&self) -> Result<(), String> {
        match self {
            Self::I8
            | Self::I16
            | Self::I32
            | Self::I64
            | Self::U8
            | Self::U16
            | Self::U32
            | Self::U64
            | Self::Isize
            | Self::Usize
            | Self::F64
            | Self::Bool
            | Self::StrRef
            | Self::StringOwned
            | Self::ByteSliceRef
            | Self::VecU8
            | Self::Opaque(_)
            | Self::OpaqueRef(_)
            | Self::OpaqueMutRef(_)
            | Self::SelfVal
            | Self::SelfRef
            | Self::SelfMutRef => Ok(()),
            Self::Option(inner) => match inner.as_ref() {
                Self::Option(_) | Self::Result { .. } | Self::Unit => Err(format!(
                    "nested or unit optional parameter `{self}` requires a concrete Rust adapter"
                )),
                other => other.validate_param(),
            },
            Self::Unit => Err("unit `()` parameter is not supported in C-ABI bindings".to_string()),
            Self::Result { .. } => Err(format!(
                "`Result` parameter `{self}` is not supported; pass concrete values or write an adapter"
            )),
            Self::Unsupported(raw) => {
                if raw.contains("Fn")
                    || raw.starts_with("fn")
                    || raw.starts_with("unsafe fn")
                    || raw.contains("extern")
                {
                    Err(format!(
                        "callback parameter `{raw}` cannot be passed directly. Rust may call it after return or on a thread without a Finch task. Keep the callback in Rust and send owned data to Finch as in `stress/rust_callbacks/tickets`"
                    ))
                } else {
                    Err(format!("unsupported parameter type `{raw}`"))
                }
            }
        }
    }

    /// Validates whether this type is supported in a **return** position.
    pub fn validate_return(&self) -> Result<(), String> {
        match self {
            Self::I8
            | Self::I16
            | Self::I32
            | Self::I64
            | Self::U8
            | Self::U16
            | Self::U32
            | Self::U64
            | Self::Isize
            | Self::Usize
            | Self::F64
            | Self::Bool
            | Self::Unit
            | Self::StringOwned
            | Self::VecU8
            // A returned string or byte slice is copied while the Rust
            // borrow is live. No Rust lifetime appears in Finch.
            | Self::StrRef
            | Self::ByteSliceRef
            | Self::Opaque(_)
            | Self::SelfVal => Ok(()),
            Self::OpaqueRef(_)
            | Self::OpaqueMutRef(_)
            | Self::SelfRef
            | Self::SelfMutRef => Err(format!(
                "borrowed return type `{self}` cannot safely outlive the C-ABI call; write a small Rust adapter returning an owned type"
            )),
            Self::Option(inner) => match inner.as_ref() {
                Self::Option(_) | Self::Result { .. } => Err(format!(
                    "nested optional/result return `{self}` requires a concrete Rust adapter"
                )),
                other => other.validate_return(),
            },
            Self::Result { ok, err } => {
                if matches!(ok.as_ref(), Self::Result { .. }) {
                    return Err(format!(
                        "nested `Result` return `{self}` requires a concrete Rust adapter"
                    ));
                }
                if matches!(err.as_ref(), Self::Option(_) | Self::Result { .. }) {
                    return Err(format!(
                        "nested `Result` error type `{err}` requires a concrete Rust adapter"
                    ));
                }
                ok.validate_return()?;
                err.validate_return()
            }
            Self::Unsupported(raw) => Err(format!("unsupported return type `{raw}`")),
        }
    }

    /// Collects all opaque Rust type names referenced anywhere inside this type.
    pub fn collect_opaque_types(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Opaque(name) | Self::OpaqueRef(name) | Self::OpaqueMutRef(name) => {
                out.insert(name.clone());
            }
            Self::Option(inner) => inner.collect_opaque_types(out),
            Self::Result { ok, err } => {
                ok.collect_opaque_types(out);
                err.collect_opaque_types(out);
            }
            _ => {}
        }
    }

    /// Converts a validated [`RustType`] into its corresponding [`FinchType`].
    pub fn to_finch_type(
        &self,
        type_renames: &BTreeMap<String, String>,
    ) -> Result<FinchType, String> {
        Ok(match self {
            Self::I8 => FinchType::Int8,
            Self::I16 => FinchType::Int16,
            Self::I32 => FinchType::Int32,
            Self::I64 | Self::Isize => FinchType::Int,
            Self::U8 => FinchType::UInt8,
            Self::U16 => FinchType::UInt16,
            Self::U32 => FinchType::UInt32,
            Self::U64 | Self::Usize => FinchType::UInt,
            Self::F64 => FinchType::Float64,
            Self::Bool => FinchType::Bool,
            Self::Unit => FinchType::Void,
            Self::StrRef | Self::StringOwned => FinchType::String,
            Self::ByteSliceRef | Self::VecU8 => FinchType::Bytes,
            Self::Option(inner) => {
                FinchType::Optional(Box::new(inner.to_finch_type(type_renames)?))
            }
            Self::Result { ok, err } => FinchType::Result {
                ok: Box::new(ok.to_finch_type(type_renames)?),
                err: Box::new(err.to_finch_type(type_renames)?),
            },
            Self::Opaque(name) | Self::OpaqueRef(name) | Self::OpaqueMutRef(name) => {
                let mapped = type_renames
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| name.clone());
                FinchType::Opaque(mapped)
            }
            Self::SelfVal | Self::SelfRef | Self::SelfMutRef => {
                return Err("unresolved `Self` type outside an `impl` owner".to_string());
            }
            Self::Unsupported(raw) => {
                return Err(format!("cannot convert unsupported Rust type `{raw}`"));
            }
        })
    }
}

impl fmt::Display for RustType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::I8 => f.write_str("i8"),
            Self::I16 => f.write_str("i16"),
            Self::I32 => f.write_str("i32"),
            Self::I64 => f.write_str("i64"),
            Self::U8 => f.write_str("u8"),
            Self::U16 => f.write_str("u16"),
            Self::U32 => f.write_str("u32"),
            Self::U64 => f.write_str("u64"),
            Self::Isize => f.write_str("isize"),
            Self::Usize => f.write_str("usize"),
            Self::F64 => f.write_str("f64"),
            Self::Bool => f.write_str("bool"),
            Self::Unit => f.write_str("()"),
            Self::StrRef => f.write_str("&str"),
            Self::StringOwned => f.write_str("String"),
            Self::ByteSliceRef => f.write_str("&[u8]"),
            Self::VecU8 => f.write_str("Vec<u8>"),
            Self::Option(inner) => write!(f, "Option<{inner}>"),
            Self::Result { ok, err } => write!(f, "Result<{ok}, {err}>"),
            Self::Opaque(name) => f.write_str(name),
            Self::OpaqueRef(name) => write!(f, "&{name}"),
            Self::OpaqueMutRef(name) => write!(f, "&mut {name}"),
            Self::SelfVal => f.write_str("Self"),
            Self::SelfRef => f.write_str("&Self"),
            Self::SelfMutRef => f.write_str("&mut Self"),
            Self::Unsupported(raw) => f.write_str(raw),
        }
    }
}

/// Finch surface type emitted into [`crate::summary::BindingPackageSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FinchType {
    /// `Int` (64-bit signed integer).
    Int,
    /// `Int8`
    Int8,
    /// `Int16`
    Int16,
    /// `Int32`
    Int32,
    /// `UInt` (64-bit unsigned integer).
    UInt,
    /// `UInt8`
    UInt8,
    /// `UInt16`
    UInt16,
    /// `UInt32`
    UInt32,
    /// `Float64`
    Float64,
    /// `Bool`
    Bool,
    /// `Void`
    Void,
    /// `String`
    String,
    /// `[UInt8]`
    Bytes,
    /// `T?`
    Optional(Box<FinchType>),
    /// `Result<T, E>`
    Result {
        /// Success type `T`.
        ok: Box<FinchType>,
        /// Error type `E`.
        err: Box<FinchType>,
    },
    /// Opaque Finch handle class wrapping a Rust type.
    Opaque(String),
}

impl fmt::Display for FinchType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => f.write_str("Int"),
            Self::Int8 => f.write_str("Int8"),
            Self::Int16 => f.write_str("Int16"),
            Self::Int32 => f.write_str("Int32"),
            Self::UInt => f.write_str("UInt"),
            Self::UInt8 => f.write_str("UInt8"),
            Self::UInt16 => f.write_str("UInt16"),
            Self::UInt32 => f.write_str("UInt32"),
            Self::Float64 => f.write_str("Float64"),
            Self::Bool => f.write_str("Bool"),
            Self::Void => f.write_str("Void"),
            Self::String => f.write_str("String"),
            Self::Bytes => f.write_str("[UInt8]"),
            Self::Optional(inner) => write!(f, "{inner}?"),
            Self::Result { ok, err } => write!(f, "Result<{ok}, {err}>"),
            Self::Opaque(name) => f.write_str(name),
        }
    }
}

impl FromStr for FinchType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if let Some(inner) = trimmed.strip_suffix('?') {
            return Ok(Self::Optional(Box::new(Self::from_str(inner)?)));
        }
        if let Some(rest) = trimmed
            .strip_prefix("Result<")
            .and_then(|r| r.strip_suffix('>'))
        {
            let parts = split_top_level_comma(rest);
            if parts.len() != 2 {
                return Err(format!("invalid Finch `Result` type `{trimmed}`"));
            }
            return Ok(Self::Result {
                ok: Box::new(Self::from_str(&parts[0])?),
                err: Box::new(Self::from_str(&parts[1])?),
            });
        }
        Ok(match trimmed {
            "Int" | "Int64" => Self::Int,
            "Int8" => Self::Int8,
            "Int16" => Self::Int16,
            "Int32" => Self::Int32,
            "UInt" | "UInt64" => Self::UInt,
            "UInt8" => Self::UInt8,
            "UInt16" => Self::UInt16,
            "UInt32" => Self::UInt32,
            "Float64" => Self::Float64,
            "Bool" => Self::Bool,
            "Void" => Self::Void,
            "String" => Self::String,
            "[UInt8]" => Self::Bytes,
            other if !other.is_empty() => Self::Opaque(other.to_string()),
            _ => return Err("empty Finch type".to_string()),
        })
    }
}

impl Serialize for FinchType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for FinchType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Method receiver kind on a Rust `impl` item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReceiverKind {
    /// Free function or associated (`static`) method with no `self` parameter.
    None,
    /// Consuming receiver (`self`).
    ByValue,
    /// Shared borrow receiver (`&self`).
    SharedRef,
    /// Mutable borrow receiver (`&mut self`).
    MutRef,
}

/// A single non-receiver parameter of a Rust function or method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustParam {
    /// Rust parameter identifier.
    pub name: String,
    /// Parsed Rust parameter type.
    pub ty: RustType,
}

/// Kind of nominal opaque Rust type (`struct` or `enum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OpaqueTypeKind {
    /// Rust `struct`.
    Struct,
    /// Rust `enum` (opaque across the C ABI, e.g. `regex::Error`).
    Enum,
}

/// A nominal Rust `struct` or `enum` discovered in the crate inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustTypeItem {
    /// Canonical path within the crate (e.g. `Regex`, `inner::Error`).
    pub rust_path: String,
    /// Leaf type identifier.
    pub name: String,
    /// `struct` or `enum`.
    pub kind: OpaqueTypeKind,
    /// `true` iff publicly reachable from the crate root.
    pub is_pub: bool,
    /// Declared generic parameters (non-empty means unsupported for direct C-ABI binding).
    pub generics: Vec<String>,
    /// Optional source file where the item was found.
    pub source_file: Option<String>,
    /// Optional 1-based line number.
    pub line: Option<usize>,
}

/// A Rust free function or inherent `impl` method discovered in the crate inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustFunctionItem {
    /// Canonical path within the crate (e.g. `add`, `Regex::new`, `Regex::is_match`).
    pub rust_path: String,
    /// Owning nominal type path for inherent `impl` items, if any.
    pub owner_type: Option<String>,
    /// Leaf function or method name.
    pub item_name: String,
    /// `true` iff publicly reachable from the crate root.
    pub is_pub: bool,
    /// Receiver kind (`None` for free functions and associated functions).
    pub receiver: ReceiverKind,
    /// Generic parameters on the function or its enclosing `impl` block.
    pub generics: Vec<String>,
    /// `true` if declared `async fn`.
    pub is_async: bool,
    /// An input lifetime or bound outlives a Finch call. A borrowed return
    /// may still be static because the wrapper copies it before returning.
    pub requires_static_input: bool,
    /// `true` if declared `unsafe fn`.
    pub is_unsafe: bool,
    /// Non-receiver parameters.
    pub params: Vec<RustParam>,
    /// Return type.
    pub return_type: RustType,
    /// Optional source file where the item was found.
    pub source_file: Option<String>,
    /// Optional 1-based line number.
    pub line: Option<usize>,
}

impl RustFunctionItem {
    /// Formats a canonical Rust signature string for API snapshots and diffs.
    pub fn canonical_signature(&self) -> String {
        let mut parts = Vec::new();
        match self.receiver {
            ReceiverKind::None => {}
            ReceiverKind::ByValue => parts.push("self".to_string()),
            ReceiverKind::SharedRef => parts.push("&self".to_string()),
            ReceiverKind::MutRef => parts.push("&mut self".to_string()),
        }
        for p in &self.params {
            parts.push(format!("{}: {}", p.name, p.ty));
        }
        let gen_part = if self.generics.is_empty() {
            String::new()
        } else {
            format!("<{}>", self.generics.join(", "))
        };
        let async_prefix = if self.is_async { "async " } else { "" };
        let unsafe_prefix = if self.is_unsafe { "unsafe " } else { "" };
        format!(
            "{async_prefix}{unsafe_prefix}fn {}{gen_part}({}) -> {}",
            self.rust_path,
            parts.join(", "),
            self.return_type
        )
    }

    /// Checks whether this function is directly bridgeable across the Finch C ABI.
    pub fn validate_bridgeable(&self, pkg_name: &str) -> Result<(), UnsupportedItemInfo> {
        let suggestion = format!(
            "add a concrete Rust adapter or switch `[rust.{pkg_name}].exports` to a selected export list"
        );
        if !self.generics.is_empty() {
            return Err(UnsupportedItemInfo {
                rust_path: self.rust_path.clone(),
                reason: format!(
                    "generic function `<{}>` cannot be exported across a concrete C ABI",
                    self.generics.join(", ")
                ),
                suggestion,
            });
        }
        if self.requires_static_input {
            return Err(UnsupportedItemInfo {
                rust_path: self.rust_path.clone(),
                reason: "a Finch borrow lasts for one call and cannot satisfy a `'static` input. Take an owned value in a Rust adapter".into(),
                suggestion,
            });
        }
        if self.is_unsafe {
            return Err(UnsupportedItemInfo {
                rust_path: self.rust_path.clone(),
                reason:
                    "`unsafe fn` cannot be wrapped automatically without an explicit safe adapter"
                        .to_string(),
                suggestion,
            });
        }
        for param in &self.params {
            let resolved = param.ty.resolve_self(self.owner_type.as_deref());
            if let Err(reason) = resolved.validate_param() {
                return Err(UnsupportedItemInfo {
                    rust_path: self.rust_path.clone(),
                    reason: format!("parameter `{}`: {reason}", param.name),
                    suggestion,
                });
            }
        }
        let resolved_ret = self.return_type.resolve_self(self.owner_type.as_deref());
        if let Err(reason) = resolved_ret.validate_return() {
            return Err(UnsupportedItemInfo {
                rust_path: self.rust_path.clone(),
                reason: format!("return type: {reason}"),
                suggestion,
            });
        }
        Ok(())
    }
}

/// Complete inventory of public (and known private) items discovered in a Rust crate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CrateInventory {
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version string.
    pub crate_version: Option<String>,
    /// All nominal structs/enums keyed by canonical crate path.
    pub types: BTreeMap<String, RustTypeItem>,
    /// All free functions and inherent methods keyed by canonical crate path.
    pub functions: BTreeMap<String, RustFunctionItem>,
    /// Non-function/non-struct public items that cannot cross the C ABI
    /// (e.g. `pub trait`, `pub static`), surfaced in whole-crate `"*"` mode.
    pub unsupported_public_items: Vec<UnsupportedItemInfo>,
}

/// Explicit checked inventory manifest format (`guide/src/json-and-rust-interop.md#selected-exports-exports--`).
///
/// Serves both as a deterministic fixture format and as the fallback when source
/// extraction cannot reconstruct a crate's public surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitParamEntry {
    /// Parameter name.
    pub name: String,
    /// Rust type expression string (e.g. `"&str"`, `"i64"`, `"Option<String>"`).
    pub ty: String,
}

/// Unsupported public item entry in [`ExplicitInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// Reads and parses an explicit inventory TOML file from disk.
    pub fn from_path(path: &Path) -> Result<Self, BindgenError> {
        let content = fs::read_to_string(path).map_err(|err| BindgenError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        toml::from_str(&content).map_err(|err| BindgenError::InventoryParse {
            path: path.to_path_buf(),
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

/// Active compilation configuration used when filtering `#[cfg(...)]` attributes
/// during Rust source extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractContext {
    /// Target platform being bound.
    pub target: SupportedTarget,
    /// Enabled Cargo feature names.
    pub features: BTreeSet<String>,
}

impl ExtractContext {
    /// Creates an extraction context for a target and Cargo feature list.
    pub fn new(target: SupportedTarget, features: impl IntoIterator<Item = String>) -> Self {
        Self {
            target,
            features: features.into_iter().collect(),
        }
    }

    /// Evaluates a simple `#[cfg(...)]` predicate string against this target & features.
    fn eval_cfg(&self, expr: &str) -> bool {
        let s = expr.trim();
        if s.is_empty() {
            return true;
        }
        if let Some(inner) = strip_call(s, "all") {
            return split_top_level_comma(inner)
                .iter()
                .all(|part| self.eval_cfg(part));
        }
        if let Some(inner) = strip_call(s, "any") {
            return split_top_level_comma(inner)
                .iter()
                .any(|part| self.eval_cfg(part));
        }
        if let Some(inner) = strip_call(s, "not") {
            return !self.eval_cfg(inner);
        }
        if s == "test" || s == "doc" || s == "windows" {
            return false;
        }
        if s == "unix" {
            return true;
        }
        if let Some((key, val)) = s.split_once('=') {
            let key = key.trim();
            let val = val.trim().trim_matches('"');
            match key {
                "feature" => return self.features.contains(val),
                "target_os" => {
                    let expected = match self.target {
                        SupportedTarget::MacOsArm64 => "macos",
                        SupportedTarget::LinuxArm64 | SupportedTarget::LinuxX64 => "linux",
                    };
                    return val == expected;
                }
                "target_arch" => {
                    let expected = match self.target {
                        SupportedTarget::MacOsArm64 | SupportedTarget::LinuxArm64 => "aarch64",
                        SupportedTarget::LinuxX64 => "x86_64",
                    };
                    return val == expected;
                }
                "target_family" => return val == "unix",
                _ => return true,
            }
        }
        true
    }
}

/// Scans a Rust crate directory (reading `Cargo.toml` if present and walking
/// `src/lib.rs` plus `mod` files and `pub use` re-exports) to build a [`CrateInventory`].
pub fn extract_crate_inventory(
    crate_dir: &Path,
    ctx: &ExtractContext,
) -> Result<CrateInventory, BindgenError> {
    let (crate_name, crate_version) = read_cargo_package_metadata(crate_dir)?;
    let lib_rs = crate_dir.join("src").join("lib.rs");
    if !lib_rs.exists() {
        return Err(BindgenError::InventoryParse {
            path: lib_rs,
            message: "expected `src/lib.rs` in Rust library crate".to_string(),
        });
    }

    let mut parser = CrateSourceCollector::new(crate_name, crate_version, ctx.clone());
    parser.parse_file(&lib_rs, &[], true)?;
    parser.apply_reexports();
    Ok(parser.finish())
}

/// Parses a single Rust source string into a [`CrateInventory`] (useful for unit
/// tests and single-file crates).
pub fn parse_rust_source(
    crate_name: impl Into<String>,
    source: &str,
    ctx: &ExtractContext,
) -> Result<CrateInventory, BindgenError> {
    let mut collector = CrateSourceCollector::new(crate_name.into(), None, ctx.clone());
    collector.parse_str(source, Path::new("src/lib.rs"), &[], true)?;
    collector.apply_reexports();
    Ok(collector.finish())
}

/// Reads `[package]` `name` and `version` from `Cargo.toml` if present.
fn read_cargo_package_metadata(crate_dir: &Path) -> Result<(String, Option<String>), BindgenError> {
    let cargo_toml = crate_dir.join("Cargo.toml");
    if !cargo_toml.exists() {
        let fallback = crate_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("rust_crate")
            .replace('-', "_");
        return Ok((fallback, None));
    }
    let content = fs::read_to_string(&cargo_toml).map_err(|err| BindgenError::Io {
        path: cargo_toml.clone(),
        message: err.to_string(),
    })?;
    let value: toml::Value =
        toml::from_str(&content).map_err(|err| BindgenError::InventoryParse {
            path: cargo_toml,
            message: err.to_string(),
        })?;
    let pkg = value.get("package").and_then(toml::Value::as_table);
    let name = pkg
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(|s| s.replace('-', "_"))
        .unwrap_or_else(|| "rust_crate".to_string());
    let version = pkg
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(ToString::to_string);
    Ok((name, version))
}

/// Resolved binding surface after applying [`ExportPolicy`] to a [`CrateInventory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedExports {
    /// Finch package name (`[rust.<pkg>]`).
    pub package_name: String,
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version.
    pub crate_version: Option<String>,
    /// Applied export policy.
    pub policy: ExportPolicy,
    /// Opaque Rust types required by the exported surface (deterministic order).
    pub exported_types: Vec<RustTypeItem>,
    /// Exported functions and inherent methods (deterministic order).
    pub exported_functions: Vec<RustFunctionItem>,
    /// Public functions/methods present in the crate but excluded by a selected
    /// export list, used to emit actionable `finch-sema` hints.
    pub unselected_public_functions: Vec<RustFunctionItem>,
}

/// Applies the declared [`ExportPolicy`] (`Selected` vs `All` / `"*"`) to `inventory`.
pub fn resolve_exports(
    package_name: &str,
    config: &RustPackageConfig,
    inventory: &CrateInventory,
) -> Result<ResolvedExports, BindgenError> {
    let mut exported_func_map: BTreeMap<String, RustFunctionItem> = BTreeMap::new();
    let mut required_type_names: BTreeSet<String> = BTreeSet::new();

    match &config.exports {
        ExportPolicy::Selected(paths) => {
            for path in paths {
                if let Some(func) = inventory.functions.get(path) {
                    if !func.is_pub {
                        return Err(BindgenError::PrivateExport {
                            package: package_name.to_string(),
                            rust_path: path.clone(),
                        });
                    }
                    if let Err(item) = func.validate_bridgeable(package_name) {
                        return Err(BindgenError::UnsupportedItem {
                            package: package_name.to_string(),
                            item,
                        });
                    }
                    // Pulling in a method or signature type pulls in the opaque type
                    // itself, WITHOUT pulling in unselected methods on that type.
                    if let Some(owner) = &func.owner_type {
                        required_type_names.insert(owner.clone());
                    }
                    for param in &func.params {
                        param.ty.collect_opaque_types(&mut required_type_names);
                    }
                    func.return_type
                        .collect_opaque_types(&mut required_type_names);
                    exported_func_map.insert(func.rust_path.clone(), func.clone());
                } else if let Some(ty) = inventory.types.get(path) {
                    if !ty.is_pub {
                        return Err(BindgenError::PrivateExport {
                            package: package_name.to_string(),
                            rust_path: path.clone(),
                        });
                    }
                    if !ty.generics.is_empty() {
                        return Err(BindgenError::UnsupportedItem {
                            package: package_name.to_string(),
                            item: UnsupportedItemInfo {
                                rust_path: ty.rust_path.clone(),
                                reason: format!(
                                    "generic type `<{}>` cannot be exported across a concrete C ABI",
                                    ty.generics.join(", ")
                                ),
                                suggestion: format!(
                                    "wrap a concrete instantiation in a companion Rust adapter for `[rust.{package_name}]`"
                                ),
                            },
                        });
                    }
                    required_type_names.insert(ty.rust_path.clone());
                } else {
                    return Err(BindgenError::MissingExport {
                        package: package_name.to_string(),
                        rust_path: path.clone(),
                    });
                }
            }
        }
        ExportPolicy::All => {
            let mut unsupported: Vec<UnsupportedItemInfo> = Vec::new();

            // Check non-function/non-struct public items (e.g. `pub trait`).
            for item in &inventory.unsupported_public_items {
                unsupported.push(item.clone());
            }

            // Check every public struct/enum.
            for ty in inventory.types.values().filter(|t| t.is_pub) {
                if !ty.generics.is_empty() {
                    unsupported.push(UnsupportedItemInfo {
                        rust_path: ty.rust_path.clone(),
                        reason: format!(
                            "generic type `<{}>` cannot be exported across a concrete C ABI",
                            ty.generics.join(", ")
                        ),
                        suggestion: format!(
                            "use a selected export list in `[rust.{package_name}].exports` or provide a concrete adapter"
                        ),
                    });
                } else {
                    required_type_names.insert(ty.rust_path.clone());
                }
            }

            // Check every public function and inherent method.
            for func in inventory.functions.values().filter(|f| f.is_pub) {
                match func.validate_bridgeable(package_name) {
                    Ok(()) => {
                        if let Some(owner) = &func.owner_type {
                            required_type_names.insert(owner.clone());
                        }
                        for param in &func.params {
                            param.ty.collect_opaque_types(&mut required_type_names);
                        }
                        func.return_type
                            .collect_opaque_types(&mut required_type_names);
                        exported_func_map.insert(func.rust_path.clone(), func.clone());
                    }
                    Err(info) => {
                        unsupported.push(info);
                    }
                }
            }

            if !unsupported.is_empty() {
                unsupported.sort_by(|a, b| a.rust_path.cmp(&b.rust_path));
                return Err(BindgenError::UnsupportedWholeCrateItems {
                    package: package_name.to_string(),
                    items: unsupported,
                });
            }
        }
    }

    // Resolve all required opaque types; synthesize opaque stubs if a signature
    // references an external public type (e.g. `Error` from a subcrate) that was
    // not defined in the scanned file, while rejecting known-private or generic ones.
    let mut exported_types = Vec::new();
    for ty_name in &required_type_names {
        if let Some(ty) = inventory.types.get(ty_name) {
            if !ty.is_pub {
                return Err(BindgenError::PrivateExport {
                    package: package_name.to_string(),
                    rust_path: ty.rust_path.clone(),
                });
            }
            if !ty.generics.is_empty() {
                return Err(BindgenError::UnsupportedItem {
                    package: package_name.to_string(),
                    item: UnsupportedItemInfo {
                        rust_path: ty.rust_path.clone(),
                        reason: format!(
                            "referenced generic type `<{}>` cannot cross the C ABI",
                            ty.generics.join(", ")
                        ),
                        suggestion: "wrap a concrete specialization in an adapter crate"
                            .to_string(),
                    },
                });
            }
            exported_types.push(ty.clone());
        } else {
            let leaf = ty_name.rsplit("::").next().unwrap_or(ty_name).to_string();
            exported_types.push(RustTypeItem {
                rust_path: ty_name.clone(),
                name: leaf,
                kind: OpaqueTypeKind::Struct,
                is_pub: true,
                generics: Vec::new(),
                source_file: None,
                line: None,
            });
        }
    }

    // Validate `blocking`, `send_types`, `renames`, and `labels` contracts against
    // the resolved surface so typos fail upfront before linking.
    if config.runtime == crate::manifest::AsyncRuntime::Tokio
        && !exported_func_map.values().any(|f| f.is_async)
    {
        return Err(BindgenError::InvalidContract {
            package: package_name.to_owned(),
            message: "`runtime = \"tokio\"` requires at least one selected `async fn`".into(),
        });
    }
    for blocking_path in &config.blocking {
        if exported_func_map
            .get(blocking_path)
            .is_some_and(|f| f.is_async)
        {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_owned(),
                message: format!(
                    "`{blocking_path}` is an `async fn`. Remove it from `blocking` so Finch can park between polls"
                ),
            });
        }
        if !exported_func_map.contains_key(blocking_path) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`blocking` entry `{blocking_path}` does not match any exported function"
                ),
            });
        }
    }
    for send_ty in &config.send_types {
        if !required_type_names.contains(send_ty) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`send_types` entry `{send_ty}` does not match any exported opaque type"
                ),
            });
        }
    }
    for rename_key in config.renames.keys() {
        if !exported_func_map.contains_key(rename_key) && !required_type_names.contains(rename_key)
        {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!(
                    "`renames` key `{rename_key}` does not match any exported function or type"
                ),
            });
        }
    }
    for label_key in config.labels.keys() {
        if !exported_func_map.contains_key(label_key) {
            return Err(BindgenError::InvalidContract {
                package: package_name.to_string(),
                message: format!("`labels` key `{label_key}` does not match any exported function"),
            });
        }
    }

    let unselected_public_functions: Vec<RustFunctionItem> = inventory
        .functions
        .values()
        .filter(|f| f.is_pub && !exported_func_map.contains_key(&f.rust_path))
        .cloned()
        .collect();

    Ok(ResolvedExports {
        package_name: package_name.to_string(),
        crate_name: inventory.crate_name.clone(),
        crate_version: inventory.crate_version.clone(),
        policy: config.exports.clone(),
        exported_types,
        exported_functions: exported_func_map.into_values().collect(),
        unselected_public_functions,
    })
}

/// Serializable API surface snapshot for tracking crate upgrades (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiSnapshot {
    /// Rust crate name.
    pub crate_name: String,
    /// Optional crate version.
    #[serde(default)]
    pub crate_version: Option<String>,
    /// Exported public type paths in sorted order.
    #[serde(default)]
    pub types: Vec<String>,
    /// Exported public functions mapped from canonical Rust path to signature string.
    #[serde(default)]
    pub functions: BTreeMap<String, String>,
}

/// Difference between two [`ApiSnapshot`]s across crate upgrades.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApiDiff {
    /// Types newly added in the newer snapshot.
    pub added_types: Vec<String>,
    /// Types removed from the older snapshot.
    pub removed_types: Vec<String>,
    /// Functions newly added in the newer snapshot `(path, signature)`.
    pub added_functions: Vec<(String, String)>,
    /// Functions removed from the older snapshot `(path, old_signature)`.
    pub removed_functions: Vec<(String, String)>,
    /// Functions whose signature changed `(path, old_signature, new_signature)`.
    pub changed_functions: Vec<(String, String, String)>,
}

impl ApiDiff {
    /// Returns `true` when there are no additions, removals, or signature changes.
    pub fn is_empty(&self) -> bool {
        self.added_types.is_empty()
            && self.removed_types.is_empty()
            && self.added_functions.is_empty()
            && self.removed_functions.is_empty()
            && self.changed_functions.is_empty()
    }
}

impl ApiSnapshot {
    /// Builds a snapshot from resolved exports.
    pub fn from_resolved(resolved: &ResolvedExports) -> Self {
        let mut types: Vec<String> = resolved
            .exported_types
            .iter()
            .map(|t| t.rust_path.clone())
            .collect();
        types.sort();
        types.dedup();

        let mut functions = BTreeMap::new();
        for f in &resolved.exported_functions {
            functions.insert(f.rust_path.clone(), f.canonical_signature());
        }

        Self {
            crate_name: resolved.crate_name.clone(),
            crate_version: resolved.crate_version.clone(),
            types,
            functions,
        }
    }

    /// Serializes this snapshot to deterministic TOML text.
    pub fn to_toml_string(&self) -> Result<String, BindgenError> {
        toml::to_string_pretty(self).map_err(|err| BindgenError::Serialization {
            message: err.to_string(),
        })
    }

    /// Parses an [`ApiSnapshot`] from TOML text.
    pub fn from_toml_str(src: &str) -> Result<Self, BindgenError> {
        toml::from_str(src).map_err(|err| BindgenError::Serialization {
            message: err.to_string(),
        })
    }

    /// Computes additions, removals, and signature changes from `self` (old) to `newer`.
    pub fn diff(&self, newer: &Self) -> ApiDiff {
        let old_types: BTreeSet<&String> = self.types.iter().collect();
        let new_types: BTreeSet<&String> = newer.types.iter().collect();

        let added_types = new_types
            .difference(&old_types)
            .map(|s| (*s).clone())
            .collect();
        let removed_types = old_types
            .difference(&new_types)
            .map(|s| (*s).clone())
            .collect();

        let mut added_functions = Vec::new();
        let mut removed_functions = Vec::new();
        let mut changed_functions = Vec::new();

        for (path, new_sig) in &newer.functions {
            match self.functions.get(path) {
                None => added_functions.push((path.clone(), new_sig.clone())),
                Some(old_sig) if old_sig != new_sig => {
                    changed_functions.push((path.clone(), old_sig.clone(), new_sig.clone()));
                }
                Some(_) => {}
            }
        }
        for (path, old_sig) in &self.functions {
            if !newer.functions.contains_key(path) {
                removed_functions.push((path.clone(), old_sig.clone()));
            }
        }

        ApiDiff {
            added_types,
            removed_types,
            added_functions,
            removed_functions,
            changed_functions,
        }
    }
}

// ============================================================================
// Pure-Rust Lightweight Lexer & Item Collector
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokKind {
    Ident(String),
    Lifetime(String),
    Punct(char),
    DoubleColon,
    Arrow,
    Literal(String),
}

#[derive(Debug, Clone)]
struct Tok {
    kind: TokKind,
    line: usize,
}

#[derive(Debug, Clone)]
struct ReexportSpec {
    target_mod: Vec<String>,
    source_path: String,
    alias: Option<String>,
    is_glob: bool,
}

struct CrateSourceCollector {
    inventory: CrateInventory,
    ctx: ExtractContext,
    reexports: Vec<ReexportSpec>,
    /// Items declared with bare `pub` in their defining scope (even if their
    /// enclosing module is private and the item is re-exported via `pub use`).
    declared_pub_types: BTreeSet<String>,
    declared_pub_fns: BTreeSet<String>,
}

impl CrateSourceCollector {
    fn new(crate_name: String, crate_version: Option<String>, ctx: ExtractContext) -> Self {
        Self {
            inventory: CrateInventory {
                crate_name,
                crate_version,
                types: BTreeMap::new(),
                functions: BTreeMap::new(),
                unsupported_public_items: Vec::new(),
            },
            ctx,
            reexports: Vec::new(),
            declared_pub_types: BTreeSet::new(),
            declared_pub_fns: BTreeSet::new(),
        }
    }

    fn parse_file(
        &mut self,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let src = fs::read_to_string(file_path).map_err(|err| BindgenError::Io {
            path: file_path.to_path_buf(),
            message: err.to_string(),
        })?;
        self.parse_str(&src, file_path, mod_path, mod_is_pub)
    }

    fn parse_str(
        &mut self,
        src: &str,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let tokens = tokenize_rust(src);
        let mut idx = 0;
        self.parse_items_in_scope(&tokens, &mut idx, None, file_path, mod_path, mod_is_pub)
    }

    fn parse_items_in_scope(
        &mut self,
        tokens: &[Tok],
        idx: &mut usize,
        stop_at_rbrace: Option<()>,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
    ) -> Result<(), BindgenError> {
        let mut active_cfg = true;

        'items: while *idx < tokens.len() {
            if stop_at_rbrace.is_some() && is_punct(&tokens[*idx], '}') {
                *idx += 1;
                return Ok(());
            }

            // Handle outer and inner attributes `#[...]` / `#![...]`.
            if is_punct(&tokens[*idx], '#') {
                *idx += 1;
                let is_inner = *idx < tokens.len() && is_punct(&tokens[*idx], '!');
                if is_inner {
                    *idx += 1;
                }
                if *idx < tokens.len() && is_punct(&tokens[*idx], '[') {
                    let attr_text = collect_delimited_text(tokens, idx, '[', ']');
                    if !is_inner && let Some(cfg_body) = strip_call(attr_text.trim(), "cfg") {
                        active_cfg = active_cfg && self.ctx.eval_cfg(cfg_body);
                    }
                    continue;
                }
                continue;
            }

            // Visibility modifier (`pub`, `pub(crate)`, etc.).
            let item_is_pub = parse_visibility(tokens, idx);
            let effectively_pub = mod_is_pub && item_is_pub;
            let cfg_enabled = active_cfg;
            active_cfg = true;

            if *idx >= tokens.len() {
                break;
            }

            // Skip optional qualifiers (`const`, `async`, `unsafe`, `extern "..."`, `default`).
            let mut is_async = false;
            let mut is_unsafe = false;
            loop {
                if *idx >= tokens.len() {
                    break;
                }
                match &tokens[*idx].kind {
                    TokKind::Ident(kw) if kw == "async" => {
                        is_async = true;
                        *idx += 1;
                    }
                    TokKind::Ident(kw) if kw == "unsafe" => {
                        is_unsafe = true;
                        *idx += 1;
                    }
                    TokKind::Ident(kw) if kw == "const" => {
                        // Distinguish `const fn` from `const FOO: T = ...;`
                        if matches!(
                            tokens.get(*idx + 1).map(|t| &t.kind),
                            Some(TokKind::Ident(next)) if next == "fn" || next == "unsafe" || next == "extern"
                        ) {
                            *idx += 1;
                        } else {
                            break;
                        }
                    }
                    TokKind::Ident(kw) if kw == "extern" => {
                        *idx += 1;
                        if matches!(tokens.get(*idx).map(|t| &t.kind), Some(TokKind::Literal(_))) {
                            *idx += 1;
                        }
                        // A foreign block is a complete item. Restart at the
                        // next item's attributes and visibility (or module end).
                        if *idx < tokens.len() && is_punct(&tokens[*idx], '{') {
                            skip_balanced(tokens, idx, '{', '}');
                            continue 'items;
                        }
                    }
                    _ => break,
                }
            }

            if *idx >= tokens.len() {
                break;
            }

            let line = tokens[*idx].line;
            match &tokens[*idx].kind {
                TokKind::Ident(kw) if kw == "fn" => {
                    *idx += 1;
                    if let Some(func) = parse_fn_item(
                        tokens,
                        idx,
                        None,
                        &[],
                        mod_path,
                        effectively_pub,
                        is_async,
                        is_unsafe,
                        Some(file_path.display().to_string()),
                        Some(line),
                    ) && cfg_enabled
                    {
                        if item_is_pub {
                            self.declared_pub_fns.insert(func.rust_path.clone());
                        }
                        self.inventory
                            .functions
                            .insert(func.rust_path.clone(), func);
                    }
                }
                TokKind::Ident(kw) if kw == "struct" || kw == "enum" => {
                    let kind = if kw == "struct" {
                        OpaqueTypeKind::Struct
                    } else {
                        OpaqueTypeKind::Enum
                    };
                    *idx += 1;
                    if let Some(name) = next_ident(tokens, idx) {
                        let generics = parse_generic_params(tokens, idx);
                        skip_item_tail(tokens, idx);
                        if cfg_enabled {
                            let rust_path = join_mod_path(mod_path, &name);
                            if item_is_pub {
                                self.declared_pub_types.insert(rust_path.clone());
                            }
                            self.inventory.types.insert(
                                rust_path.clone(),
                                RustTypeItem {
                                    rust_path,
                                    name,
                                    kind,
                                    is_pub: effectively_pub,
                                    generics,
                                    source_file: Some(file_path.display().to_string()),
                                    line: Some(line),
                                },
                            );
                        }
                    } else {
                        skip_item_tail(tokens, idx);
                    }
                }
                TokKind::Ident(kw) if kw == "impl" => {
                    *idx += 1;
                    self.parse_impl_block(
                        tokens,
                        idx,
                        file_path,
                        mod_path,
                        mod_is_pub,
                        cfg_enabled,
                    );
                }
                TokKind::Ident(kw) if kw == "mod" => {
                    *idx += 1;
                    if let Some(mod_name) = next_ident(tokens, idx) {
                        let mut sub_path = mod_path.to_vec();
                        sub_path.push(mod_name.clone());
                        if *idx < tokens.len() && is_punct(&tokens[*idx], '{') {
                            *idx += 1;
                            if cfg_enabled {
                                self.parse_items_in_scope(
                                    tokens,
                                    idx,
                                    Some(()),
                                    file_path,
                                    &sub_path,
                                    effectively_pub,
                                )?;
                            } else {
                                // Skip disabled inline module body.
                                let mut depth = 1usize;
                                while *idx < tokens.len() && depth > 0 {
                                    if is_punct(&tokens[*idx], '{') {
                                        depth += 1;
                                    } else if is_punct(&tokens[*idx], '}') {
                                        depth -= 1;
                                    }
                                    *idx += 1;
                                }
                            }
                        } else if *idx < tokens.len() && is_punct(&tokens[*idx], ';') {
                            *idx += 1;
                            if cfg_enabled
                                && let Some(sub_file) = resolve_mod_file(file_path, &mod_name)
                            {
                                self.parse_file(&sub_file, &sub_path, effectively_pub)?;
                            }
                        } else {
                            skip_item_tail(tokens, idx);
                        }
                    } else {
                        skip_item_tail(tokens, idx);
                    }
                }
                TokKind::Ident(kw) if kw == "use" => {
                    *idx += 1;
                    let use_tokens = collect_until_semicolon(tokens, idx);
                    if cfg_enabled && effectively_pub {
                        let specs = parse_use_tree(&use_tokens, mod_path);
                        self.reexports.extend(specs);
                    }
                }
                TokKind::Ident(kw) if kw == "trait" => {
                    *idx += 1;
                    let name = next_ident(tokens, idx).unwrap_or_else(|| "<trait>".to_string());
                    skip_item_tail(tokens, idx);
                    if cfg_enabled && effectively_pub {
                        let rust_path = join_mod_path(mod_path, &name);
                        self.inventory
                            .unsupported_public_items
                            .push(UnsupportedItemInfo {
                                rust_path,
                                reason: "Rust traits cannot be exported directly across the C ABI"
                                    .to_string(),
                                suggestion:
                                    "use a selected export list in `finch.toml` or expose concrete wrapper functions"
                                        .to_string(),
                            });
                    }
                }
                TokKind::Ident(kw) if kw == "static" || kw == "const" || kw == "type" => {
                    let kind_label = kw.clone();
                    *idx += 1;
                    let name = next_ident(tokens, idx).unwrap_or_else(|| "<item>".to_string());
                    skip_item_tail(tokens, idx);
                    if cfg_enabled && effectively_pub && kind_label == "static" {
                        let rust_path = join_mod_path(mod_path, &name);
                        self.inventory
                            .unsupported_public_items
                            .push(UnsupportedItemInfo {
                            rust_path,
                            reason:
                                "mutable or global `pub static` items cannot be exported directly"
                                    .to_string(),
                            suggestion: "expose an accessor function or use selected exports"
                                .to_string(),
                        });
                    }
                }
                _ => {
                    *idx += 1;
                }
            }
        }
        Ok(())
    }

    fn parse_impl_block(
        &mut self,
        tokens: &[Tok],
        idx: &mut usize,
        file_path: &Path,
        mod_path: &[String],
        mod_is_pub: bool,
        cfg_enabled: bool,
    ) {
        let impl_generics = parse_generic_params(tokens, idx);

        // Scan header tokens up to `{` to distinguish `impl Trait for Type` from `impl Type`.
        let header_start = *idx;
        let mut depth_angle = 0usize;
        let mut depth_paren = 0usize;
        let mut is_trait_impl = false;
        while *idx < tokens.len() && !is_punct(&tokens[*idx], '{') {
            if is_punct(&tokens[*idx], '<') {
                depth_angle += 1;
            } else if is_punct(&tokens[*idx], '>') {
                depth_angle = depth_angle.saturating_sub(1);
            } else if is_punct(&tokens[*idx], '(') {
                depth_paren += 1;
            } else if is_punct(&tokens[*idx], ')') {
                depth_paren = depth_paren.saturating_sub(1);
            } else if depth_angle == 0
                && depth_paren == 0
                && matches!(&tokens[*idx].kind, TokKind::Ident(kw) if kw == "for")
            {
                is_trait_impl = true;
            }
            *idx += 1;
        }
        let header_end = *idx;

        if *idx >= tokens.len() || !is_punct(&tokens[*idx], '{') {
            return;
        }

        if is_trait_impl || !cfg_enabled {
            skip_balanced(tokens, idx, '{', '}');
            return;
        }

        // Extract target type path from header (before any `<...>` or `where`).
        let mut target_segments = Vec::new();
        let mut h = header_start;
        while h < header_end {
            match &tokens[h].kind {
                TokKind::Ident(kw) if kw == "where" => break,
                TokKind::Ident(ident) => {
                    target_segments.push(ident.clone());
                    h += 1;
                    if h < header_end && matches!(tokens[h].kind, TokKind::DoubleColon) {
                        h += 1;
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        let raw_owner = target_segments.join("::");
        if raw_owner.is_empty() {
            skip_balanced(tokens, idx, '{', '}');
            return;
        }
        let owner_path = join_mod_path(mod_path, &raw_owner);

        // Enter `{ ... }` of inherent `impl`.
        *idx += 1;
        let mut item_cfg = true;
        while *idx < tokens.len() {
            if is_punct(&tokens[*idx], '}') {
                *idx += 1;
                break;
            }
            if is_punct(&tokens[*idx], '#') {
                *idx += 1;
                if *idx < tokens.len() && is_punct(&tokens[*idx], '!') {
                    *idx += 1;
                }
                if *idx < tokens.len() && is_punct(&tokens[*idx], '[') {
                    let attr = collect_delimited_text(tokens, idx, '[', ']');
                    if let Some(cfg_body) = strip_call(attr.trim(), "cfg") {
                        item_cfg = item_cfg && self.ctx.eval_cfg(cfg_body);
                    }
                }
                continue;
            }

            let method_is_pub = parse_visibility(tokens, idx);
            let cfg_ok = item_cfg;
            item_cfg = true;

            let mut is_async = false;
            let mut is_unsafe = false;
            loop {
                if *idx >= tokens.len() {
                    break;
                }
                match &tokens[*idx].kind {
                    TokKind::Ident(kw) if kw == "async" => {
                        is_async = true;
                        *idx += 1;
                    }
                    TokKind::Ident(kw) if kw == "unsafe" => {
                        is_unsafe = true;
                        *idx += 1;
                    }
                    TokKind::Ident(kw) if kw == "const" => {
                        if matches!(
                            tokens.get(*idx + 1).map(|t| &t.kind),
                            Some(TokKind::Ident(next)) if next == "fn" || next == "unsafe"
                        ) {
                            *idx += 1;
                        } else {
                            break;
                        }
                    }
                    TokKind::Ident(kw) if kw == "extern" => {
                        *idx += 1;
                        if matches!(tokens.get(*idx).map(|t| &t.kind), Some(TokKind::Literal(_))) {
                            *idx += 1;
                        }
                    }
                    _ => break,
                }
            }

            if *idx >= tokens.len() {
                break;
            }
            let line = tokens[*idx].line;
            if matches!(&tokens[*idx].kind, TokKind::Ident(kw) if kw == "fn") {
                *idx += 1;
                if let Some(func) = parse_fn_item(
                    tokens,
                    idx,
                    Some(&owner_path),
                    &impl_generics,
                    mod_path,
                    mod_is_pub && method_is_pub,
                    is_async,
                    is_unsafe,
                    Some(file_path.display().to_string()),
                    Some(line),
                ) && cfg_ok
                {
                    if method_is_pub {
                        self.declared_pub_fns.insert(func.rust_path.clone());
                    }
                    self.inventory
                        .functions
                        .insert(func.rust_path.clone(), func);
                }
            } else {
                skip_item_tail(tokens, idx);
            }
        }
    }

    /// Promotes items re-exported through `pub use` into the crate's public surface.
    fn apply_reexports(&mut self) {
        let reexports = std::mem::take(&mut self.reexports);
        for spec in reexports {
            let clean_src = spec
                .source_path
                .trim_start_matches("crate::")
                .trim_start_matches("self::");

            if spec.is_glob {
                let prefix = format!("{clean_src}::");
                let matching_types: Vec<RustTypeItem> = self
                    .inventory
                    .types
                    .values()
                    .filter(|t| {
                        t.rust_path.starts_with(&prefix)
                            && self.declared_pub_types.contains(&t.rust_path)
                    })
                    .cloned()
                    .collect();
                for ty in matching_types {
                    let leaf = ty.rust_path.trim_start_matches(&prefix);
                    if !leaf.contains("::") {
                        self.promote_type(&ty, &spec.target_mod, leaf);
                    }
                }

                let matching_funcs: Vec<RustFunctionItem> = self
                    .inventory
                    .functions
                    .values()
                    .filter(|f| {
                        f.owner_type.is_none()
                            && f.rust_path.starts_with(&prefix)
                            && self.declared_pub_fns.contains(&f.rust_path)
                    })
                    .cloned()
                    .collect();
                for func in matching_funcs {
                    let leaf = func.rust_path.trim_start_matches(&prefix);
                    if !leaf.contains("::") {
                        let new_path = join_mod_path(&spec.target_mod, leaf);
                        let mut promoted = func.clone();
                        promoted.rust_path = new_path.clone();
                        promoted.is_pub = true;
                        self.declared_pub_fns.insert(new_path.clone());
                        self.inventory.functions.insert(new_path, promoted);
                    }
                }
            } else {
                let exported_leaf = spec
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| clean_src.rsplit("::").next().unwrap_or(clean_src));

                if let Some(ty) = self.inventory.types.get(clean_src).cloned()
                    && self.declared_pub_types.contains(&ty.rust_path)
                {
                    self.promote_type(&ty, &spec.target_mod, exported_leaf);
                }
                if let Some(func) = self.inventory.functions.get(clean_src).cloned()
                    && self.declared_pub_fns.contains(&func.rust_path)
                {
                    let new_path = join_mod_path(&spec.target_mod, exported_leaf);
                    let mut promoted = func;
                    promoted.rust_path = new_path.clone();
                    promoted.item_name = exported_leaf.to_string();
                    promoted.is_pub = true;
                    self.declared_pub_fns.insert(new_path.clone());
                    self.inventory.functions.insert(new_path, promoted);
                }
            }
        }
    }

    fn promote_type(&mut self, orig: &RustTypeItem, target_mod: &[String], exported_leaf: &str) {
        let new_type_path = join_mod_path(target_mod, exported_leaf);
        let mut promoted_ty = orig.clone();
        promoted_ty.rust_path = new_type_path.clone();
        promoted_ty.name = exported_leaf.to_string();
        promoted_ty.is_pub = true;
        self.declared_pub_types.insert(new_type_path.clone());
        self.inventory
            .types
            .insert(new_type_path.clone(), promoted_ty);

        // Lift inherent methods defined on `orig.rust_path` to `new_type_path`,
        // preserving private method visibility so private methods stay rejected!
        let methods: Vec<RustFunctionItem> = self
            .inventory
            .functions
            .values()
            .filter(|f| f.owner_type.as_deref() == Some(orig.rust_path.as_str()))
            .cloned()
            .collect();
        for mut m in methods {
            let method_was_declared_pub = self.declared_pub_fns.contains(&m.rust_path);
            let new_method_path = format!("{new_type_path}::{}", m.item_name);
            m.rust_path = new_method_path.clone();
            m.owner_type = Some(new_type_path.clone());
            // Rewrite references to the original internal type path inside signatures.
            for p in &mut m.params {
                p.ty = rewrite_opaque_name(&p.ty, &orig.rust_path, &new_type_path);
            }
            m.return_type = rewrite_opaque_name(&m.return_type, &orig.rust_path, &new_type_path);
            m.is_pub = method_was_declared_pub;
            if method_was_declared_pub {
                self.declared_pub_fns.insert(new_method_path.clone());
            }
            self.inventory.functions.insert(new_method_path, m);
        }
    }

    fn finish(self) -> CrateInventory {
        self.inventory
    }
}

fn rewrite_opaque_name(ty: &RustType, from: &str, to: &str) -> RustType {
    match ty {
        RustType::Opaque(n) if n == from => RustType::Opaque(to.to_string()),
        RustType::OpaqueRef(n) if n == from => RustType::OpaqueRef(to.to_string()),
        RustType::OpaqueMutRef(n) if n == from => RustType::OpaqueMutRef(to.to_string()),
        RustType::Option(inner) => RustType::Option(Box::new(rewrite_opaque_name(inner, from, to))),
        RustType::Result { ok, err } => RustType::Result {
            ok: Box::new(rewrite_opaque_name(ok, from, to)),
            err: Box::new(rewrite_opaque_name(err, from, to)),
        },
        other => other.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_fn_item(
    tokens: &[Tok],
    idx: &mut usize,
    owner_type: Option<&str>,
    impl_generics: &[String],
    mod_path: &[String],
    is_pub: bool,
    is_async: bool,
    is_unsafe: bool,
    source_file: Option<String>,
    line: Option<usize>,
) -> Option<RustFunctionItem> {
    let item_name = next_ident(tokens, idx)?;
    let inputs_start = *idx;
    let mut generics = impl_generics.to_vec();
    generics.extend(parse_generic_params(tokens, idx));

    // Parse parameter list `(...)`.
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], '(') {
        skip_item_tail(tokens, idx);
        return None;
    }
    let param_tokens = collect_balanced_tokens(tokens, idx, '(', ')');
    let (receiver, params) = parse_fn_params(&param_tokens, owner_type, &generics);
    let static_bound =
        |tok: &Tok| matches!(&tok.kind, TokKind::Lifetime(name) if name == "'static");
    let static_input = tokens[inputs_start..*idx].iter().any(static_bound);

    // Parse optional return type `-> RetType`.
    let return_type = if *idx < tokens.len() && matches!(tokens[*idx].kind, TokKind::Arrow) {
        *idx += 1;
        let ret_str = collect_type_until_body_or_where(tokens, idx);
        RustType::parse(&ret_str, owner_type, &generics).resolve_self(owner_type)
    } else {
        RustType::Unit
    };

    // A where bound can extend an otherwise ordinary input borrow to
    // 'static. The body and the return type impose no such requirement.
    let requires_static_input = static_input
        || tokens[*idx..]
            .iter()
            .take_while(|t| !is_punct(t, '{') && !is_punct(t, ';'))
            .any(static_bound);
    skip_item_tail(tokens, idx);

    let rust_path = match owner_type {
        Some(owner) => format!("{owner}::{item_name}"),
        None => join_mod_path(mod_path, &item_name),
    };

    Some(RustFunctionItem {
        rust_path,
        owner_type: owner_type.map(ToString::to_string),
        item_name,
        is_pub,
        receiver,
        generics,
        is_async,
        requires_static_input,
        is_unsafe,
        params,
        return_type,
        source_file,
        line,
    })
}

fn parse_fn_params(
    tokens: &[Tok],
    owner_type: Option<&str>,
    generics: &[String],
) -> (ReceiverKind, Vec<RustParam>) {
    let mut receiver = ReceiverKind::None;
    let mut params = Vec::new();
    let chunks = split_tokens_top_level_comma(tokens);

    for (i, chunk) in chunks.iter().enumerate() {
        if chunk.is_empty() {
            continue;
        }
        let text = render_tokens(chunk);
        let trimmed = text.trim();

        // Check for `self`, `mut self`, `&self`, `&'a self`, `&mut self`, `&'a mut self`.
        if i == 0 && owner_type.is_some() && is_receiver_param(trimmed) {
            if trimmed.starts_with('&') {
                if trimmed.contains("mut ") || trimmed.ends_with("mut self") {
                    receiver = ReceiverKind::MutRef;
                } else {
                    receiver = ReceiverKind::SharedRef;
                }
            } else {
                receiver = ReceiverKind::ByValue;
            }
            continue;
        }

        // Split `name: Type` at the first top-level `:`.
        if let Some(colon_pos) = find_top_level_colon(chunk) {
            let name_tokens = &chunk[..colon_pos];
            let ty_tokens = &chunk[colon_pos + 1..];
            let name = name_tokens
                .iter()
                .rev()
                .find_map(|t| match &t.kind {
                    TokKind::Ident(id) if id != "mut" && id != "ref" => Some(id.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| format!("arg{i}"));
            let ty_str = render_tokens(ty_tokens);
            let ty = RustType::parse(&ty_str, owner_type, generics).resolve_self(owner_type);
            params.push(RustParam { name, ty });
        }
    }

    (receiver, params)
}

fn is_receiver_param(trimmed: &str) -> bool {
    if trimmed == "self" || trimmed == "mut self" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix('&') {
        let rest = rest.trim_start();
        let rest = if let Some(after_tick) = rest.strip_prefix('\'') {
            let end = after_tick
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after_tick.len());
            after_tick[end..].trim_start()
        } else {
            rest
        };
        let rest = rest
            .strip_prefix("mut")
            .map(str::trim_start)
            .unwrap_or(rest);
        return rest == "self";
    }
    false
}

fn parse_use_tree(tokens: &[Tok], target_mod: &[String]) -> Vec<ReexportSpec> {
    let mut out = Vec::new();
    let mut idx = 0;
    parse_use_tree_rec(tokens, &mut idx, "", target_mod, &mut out);
    out
}

fn parse_use_tree_rec(
    tokens: &[Tok],
    idx: &mut usize,
    prefix: &str,
    target_mod: &[String],
    out: &mut Vec<ReexportSpec>,
) {
    let mut segs = Vec::new();
    while *idx < tokens.len() {
        match &tokens[*idx].kind {
            TokKind::Ident(id) if id == "as" => {
                *idx += 1;
                let alias = next_ident(tokens, idx);
                let full = concat_rust_path(prefix, &segs.join("::"));
                out.push(ReexportSpec {
                    target_mod: target_mod.to_vec(),
                    source_path: full,
                    alias,
                    is_glob: false,
                });
                return;
            }
            TokKind::Ident(id) => {
                segs.push(id.clone());
                *idx += 1;
            }
            TokKind::DoubleColon => {
                *idx += 1;
            }
            TokKind::Punct('*') => {
                *idx += 1;
                let full = concat_rust_path(prefix, &segs.join("::"));
                out.push(ReexportSpec {
                    target_mod: target_mod.to_vec(),
                    source_path: full,
                    alias: None,
                    is_glob: true,
                });
                return;
            }
            TokKind::Punct('{') => {
                let inner = collect_balanced_tokens(tokens, idx, '{', '}');
                let sub_prefix = concat_rust_path(prefix, &segs.join("::"));
                for chunk in split_tokens_top_level_comma(&inner) {
                    if !chunk.is_empty() {
                        let mut sub_idx = 0;
                        parse_use_tree_rec(&chunk, &mut sub_idx, &sub_prefix, target_mod, out);
                    }
                }
                return;
            }
            TokKind::Punct(',') => {
                *idx += 1;
                break;
            }
            _ => {
                *idx += 1;
            }
        }
    }

    if !segs.is_empty() {
        let full = concat_rust_path(prefix, &segs.join("::"));
        out.push(ReexportSpec {
            target_mod: target_mod.to_vec(),
            source_path: full,
            alias: None,
            is_glob: false,
        });
    }
}

fn concat_rust_path(prefix: &str, suffix: &str) -> String {
    if prefix.is_empty() {
        suffix.to_string()
    } else if suffix.is_empty() || suffix == "self" {
        prefix.to_string()
    } else {
        format!("{prefix}::{suffix}")
    }
}

fn resolve_mod_file(current_file: &Path, mod_name: &str) -> Option<PathBuf> {
    let parent = current_file.parent()?;
    let stem = current_file.file_stem()?.to_str()?;
    let base_dir = if stem == "lib" || stem == "mod" || stem == "main" {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    let direct = base_dir.join(format!("{mod_name}.rs"));
    if direct.exists() {
        return Some(direct);
    }
    let nested = base_dir.join(mod_name).join("mod.rs");
    if nested.exists() {
        return Some(nested);
    }
    None
}

fn parse_visibility(tokens: &[Tok], idx: &mut usize) -> bool {
    if *idx < tokens.len() && matches!(&tokens[*idx].kind, TokKind::Ident(kw) if kw == "pub") {
        *idx += 1;
        if *idx < tokens.len() && is_punct(&tokens[*idx], '(') {
            // `pub(crate)`, `pub(super)`, `pub(in ...)` are NOT crate-public.
            skip_balanced(tokens, idx, '(', ')');
            return false;
        }
        true
    } else {
        false
    }
}

fn parse_generic_params(tokens: &[Tok], idx: &mut usize) -> Vec<String> {
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], '<') {
        return Vec::new();
    }
    let inner = collect_balanced_tokens(tokens, idx, '<', '>');
    let mut params = Vec::new();
    for chunk in split_tokens_top_level_comma(&inner) {
        if let Some(first) = chunk.first() {
            match &first.kind {
                TokKind::Ident(kw) if kw == "const" => {
                    if let Some(Tok {
                        kind: TokKind::Ident(name),
                        ..
                    }) = chunk.get(1)
                    {
                        params.push(format!("const {name}"));
                    }
                }
                TokKind::Ident(name) => params.push(name.clone()),
                // Lifetimes like `'a` do not prevent concrete C-ABI bindings on their own
                // when they only annotate `&'a str` / `&'a [u8]` inputs.
                TokKind::Lifetime(_) => {}
                _ => {}
            }
        }
    }
    params
}

fn next_ident(tokens: &[Tok], idx: &mut usize) -> Option<String> {
    if let Some(Tok {
        kind: TokKind::Ident(s),
        ..
    }) = tokens.get(*idx)
    {
        *idx += 1;
        Some(s.clone())
    } else {
        None
    }
}

fn is_punct(tok: &Tok, ch: char) -> bool {
    matches!(tok.kind, TokKind::Punct(c) if c == ch)
}

fn skip_balanced(tokens: &[Tok], idx: &mut usize, open: char, close: char) {
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], open) {
        return;
    }
    *idx += 1;
    let mut depth = 1usize;
    while *idx < tokens.len() && depth > 0 {
        if is_punct(&tokens[*idx], open) {
            depth += 1;
        } else if is_punct(&tokens[*idx], close) {
            depth -= 1;
        }
        *idx += 1;
    }
}

fn collect_balanced_tokens(tokens: &[Tok], idx: &mut usize, open: char, close: char) -> Vec<Tok> {
    if *idx >= tokens.len() || !is_punct(&tokens[*idx], open) {
        return Vec::new();
    }
    *idx += 1;
    let mut out = Vec::new();
    let mut depth = 1usize;
    while *idx < tokens.len() && depth > 0 {
        if is_punct(&tokens[*idx], open) {
            depth += 1;
            out.push(tokens[*idx].clone());
        } else if is_punct(&tokens[*idx], close) {
            depth -= 1;
            if depth > 0 {
                out.push(tokens[*idx].clone());
            }
        } else {
            out.push(tokens[*idx].clone());
        }
        *idx += 1;
    }
    out
}

fn collect_delimited_text(tokens: &[Tok], idx: &mut usize, open: char, close: char) -> String {
    let inner = collect_balanced_tokens(tokens, idx, open, close);
    render_tokens(&inner)
}

fn collect_until_semicolon(tokens: &[Tok], idx: &mut usize) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    while *idx < tokens.len() {
        if is_punct(&tokens[*idx], '{') || is_punct(&tokens[*idx], '(') {
            depth += 1;
        } else if is_punct(&tokens[*idx], '}') || is_punct(&tokens[*idx], ')') {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && is_punct(&tokens[*idx], ';') {
            *idx += 1;
            break;
        }
        out.push(tokens[*idx].clone());
        *idx += 1;
    }
    out
}

fn collect_type_until_body_or_where(tokens: &[Tok], idx: &mut usize) -> String {
    let mut out = Vec::new();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while *idx < tokens.len() {
        let tok = &tokens[*idx];
        if angle == 0 && paren == 0 && bracket == 0 {
            if is_punct(tok, '{') || is_punct(tok, ';') {
                break;
            }
            if matches!(&tok.kind, TokKind::Ident(kw) if kw == "where") {
                break;
            }
        }
        if is_punct(tok, '<') {
            angle += 1;
        } else if is_punct(tok, '>') {
            angle = angle.saturating_sub(1);
        } else if is_punct(tok, '(') {
            paren += 1;
        } else if is_punct(tok, ')') {
            paren = paren.saturating_sub(1);
        } else if is_punct(tok, '[') {
            bracket += 1;
        } else if is_punct(tok, ']') {
            bracket = bracket.saturating_sub(1);
        }
        out.push(tok.clone());
        *idx += 1;
    }
    render_tokens(&out)
}

fn skip_item_tail(tokens: &[Tok], idx: &mut usize) {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while *idx < tokens.len() {
        let tok = &tokens[*idx];
        if paren == 0 && bracket == 0 {
            if is_punct(tok, ';') {
                *idx += 1;
                return;
            }
            if is_punct(tok, '{') {
                skip_balanced(tokens, idx, '{', '}');
                return;
            }
        }
        if is_punct(tok, '(') {
            paren += 1;
        } else if is_punct(tok, ')') {
            paren = paren.saturating_sub(1);
        } else if is_punct(tok, '[') {
            bracket += 1;
        } else if is_punct(tok, ']') {
            bracket = bracket.saturating_sub(1);
        }
        *idx += 1;
    }
}

fn split_tokens_top_level_comma(tokens: &[Tok]) -> Vec<Vec<Tok>> {
    let mut res = Vec::new();
    let mut cur = Vec::new();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for tok in tokens {
        if angle == 0 && paren == 0 && bracket == 0 && brace == 0 && is_punct(tok, ',') {
            res.push(std::mem::take(&mut cur));
            continue;
        }
        if is_punct(tok, '<') {
            angle += 1;
        } else if is_punct(tok, '>') {
            angle = angle.saturating_sub(1);
        } else if is_punct(tok, '(') {
            paren += 1;
        } else if is_punct(tok, ')') {
            paren = paren.saturating_sub(1);
        } else if is_punct(tok, '[') {
            bracket += 1;
        } else if is_punct(tok, ']') {
            bracket = bracket.saturating_sub(1);
        } else if is_punct(tok, '{') {
            brace += 1;
        } else if is_punct(tok, '}') {
            brace = brace.saturating_sub(1);
        }
        cur.push(tok.clone());
    }
    if !cur.is_empty() {
        res.push(cur);
    }
    res
}

fn find_top_level_colon(tokens: &[Tok]) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut angle = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if paren == 0 && bracket == 0 && angle == 0 && is_punct(tok, ':') {
            return Some(i);
        }
        if is_punct(tok, '(') {
            paren += 1;
        } else if is_punct(tok, ')') {
            paren = paren.saturating_sub(1);
        } else if is_punct(tok, '[') {
            bracket += 1;
        } else if is_punct(tok, ']') {
            bracket = bracket.saturating_sub(1);
        } else if is_punct(tok, '<') {
            angle += 1;
        } else if is_punct(tok, '>') {
            angle = angle.saturating_sub(1);
        }
    }
    None
}

fn render_tokens(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for (i, tok) in tokens.iter().enumerate() {
        if i > 0 {
            let prev = &tokens[i - 1].kind;
            let need_space = matches!(
                (prev, &tok.kind),
                (TokKind::Ident(_), TokKind::Ident(_))
                    | (TokKind::Lifetime(_), TokKind::Ident(_))
                    | (TokKind::Lifetime(_), TokKind::Punct('['))
                    | (TokKind::Punct(','), _)
                    | (TokKind::Punct('='), _)
                    | (_, TokKind::Punct('='))
                    | (TokKind::Arrow, _)
                    | (_, TokKind::Arrow)
            );
            if need_space {
                out.push(' ');
            }
        }
        match &tok.kind {
            TokKind::Ident(s) | TokKind::Lifetime(s) | TokKind::Literal(s) => out.push_str(s),
            TokKind::Punct(c) => out.push(*c),
            TokKind::DoubleColon => out.push_str("::"),
            TokKind::Arrow => out.push_str("->"),
        }
    }
    out
}

fn tokenize_rust(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `//...`
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal `r"..."`, `r#"..."#`, `br#"..."#`
        if (b == b'r' || (b == b'b' && bytes.get(i + 1) == Some(&b'r')))
            && let Some((lit, new_i, added_lines)) = try_scan_raw_string(src, i)
        {
            tokens.push(Tok {
                kind: TokKind::Literal(lit),
                line,
            });
            line += added_lines;
            i = new_i;
            continue;
        }
        // Standard string literal `"..."` or byte string `b"..."`
        if b == b'"' || (b == b'b' && bytes.get(i + 1) == Some(&b'"')) {
            let start = i;
            if b == b'b' {
                i += 1;
            }
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Literal(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Lifetime `'a` or char literal `'x'` / `'\n'`
        if b == b'\'' {
            let start = i;
            i += 1;
            if i < bytes.len() && bytes[i] == b'\\' {
                // Escaped char literal.
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                tokens.push(Tok {
                    kind: TokKind::Literal(src[start..i].to_string()),
                    line,
                });
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                // Single-char literal `'a'`.
                i += 2;
                tokens.push(Tok {
                    kind: TokKind::Literal(src[start..i].to_string()),
                    line,
                });
                continue;
            }
            // Lifetime `'ident`
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Lifetime(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Identifier or raw identifier `r#ident`
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            if b == b'r' && bytes.get(i + 1) == Some(&b'#') {
                i += 2;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Tok {
                    kind: TokKind::Ident(src[start + 2..i].to_string()),
                    line,
                });
                continue;
            }
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Ident(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(Tok {
                kind: TokKind::Literal(src[start..i].to_string()),
                line,
            });
            continue;
        }
        // Two-char punctuation `::` and `->`
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            tokens.push(Tok {
                kind: TokKind::DoubleColon,
                line,
            });
            i += 2;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'>') {
            tokens.push(Tok {
                kind: TokKind::Arrow,
                line,
            });
            i += 2;
            continue;
        }
        // Single-char punctuation
        tokens.push(Tok {
            kind: TokKind::Punct(b as char),
            line,
        });
        i += 1;
    }

    tokens
}

fn try_scan_raw_string(src: &str, start: usize) -> Option<(String, usize, usize)> {
    let bytes = src.as_bytes();
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let mut added_lines = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            added_lines += 1;
        }
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                let end = i + 1 + hashes;
                return Some((src[start..end].to_string(), end, added_lines));
            }
        }
        i += 1;
    }
    Some((src[start..].to_string(), bytes.len(), added_lines))
}

// ============================================================================
// String & Path Helpers
// ============================================================================

fn join_mod_path(mod_path: &[String], leaf: &str) -> String {
    if mod_path.is_empty() {
        leaf.to_string()
    } else {
        format!("{}::{leaf}", mod_path.join("::"))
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

fn strip_call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(name)?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inner)
}

fn normalize_whitespace(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn strip_std_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    for prefix in [
        "::std::string::",
        "std::string::",
        "::alloc::string::",
        "alloc::string::",
        "::std::vec::",
        "std::vec::",
        "::alloc::vec::",
        "alloc::vec::",
        "::std::option::",
        "std::option::",
        "::core::option::",
        "core::option::",
        "::std::result::",
        "std::result::",
        "::core::result::",
        "core::result::",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest;
        }
    }
    trimmed
}

fn strip_module_prefixes(s: &str) -> &str {
    s.trim()
        .trim_start_matches("::")
        .trim_start_matches("crate::")
        .trim_start_matches("self::")
}

fn is_builtin_scalar_name(s: &str) -> bool {
    matches!(
        s,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "isize"
            | "usize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
    )
}

fn is_simple_nominal_path(s: &str) -> bool {
    let trimmed = s.trim().trim_start_matches("::");
    if trimmed.is_empty() {
        return false;
    }
    trimmed.split("::").all(|seg| {
        let mut chars = seg.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        (first.is_ascii_alphabetic() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn split_generic_type(s: &str) -> Option<(&str, &str)> {
    let open = s.find('<')?;
    if !s.ends_with('>') {
        return None;
    }
    let head = s[..open].trim();
    let args = &s[open + 1..s.len() - 1];
    Some((head, args))
}

fn split_top_level_comma(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;

    for ch in s.chars() {
        match ch {
            '<' => {
                angle += 1;
                cur.push(ch);
            }
            '>' => {
                angle = angle.saturating_sub(1);
                cur.push(ch);
            }
            '(' => {
                paren += 1;
                cur.push(ch);
            }
            ')' => {
                paren = paren.saturating_sub(1);
                cur.push(ch);
            }
            '[' => {
                bracket += 1;
                cur.push(ch);
            }
            ']' => {
                bracket = bracket.saturating_sub(1);
                cur.push(ch);
            }
            ',' if angle == 0 && paren == 0 && bracket == 0 => {
                parts.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::FinchManifest;

    const SAMPLE_RUST_CRATE: &str = r#"
mod internal {
    pub struct HiddenHelper;

    pub struct Regex {
        pattern: String,
    }

    pub enum Error {
        Syntax(String),
    }

    impl Regex {
        pub fn new(pattern: &str) -> Result<Self, Error> {
            let _ = pattern;
            Err(Error::Syntax(String::new()))
        }

        pub fn is_match(&self, text: &str) -> bool {
            let _ = text;
            false
        }

        pub fn find_first(&self, text: &str) -> Option<String> {
            let _ = text;
            None
        }

        fn secret_helper(&self) -> i64 {
            1
        }
    }
}

pub use internal::{Regex, Error};

pub fn first_word(input: &str) -> Option<String> {
    input.split_whitespace().next().map(str::to_owned)
}

pub fn parse<T>(input: &str) -> Option<T> {
    let _ = input;
    None
}

fn private_add(a: i64, b: i64) -> i64 {
    a + b
}
"#;

    #[test]
    fn foreign_blocks_do_not_consume_the_following_items_modifiers() {
        let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
        let source = r#"
            unsafe extern "C" { fn strlen(s: *const i8) -> usize; }
            pub fn byte_count(s: &str) -> usize { s.len() }

            pub mod inner {
                unsafe extern "C" { fn close(fd: i32) -> i32; }
                pub async fn read() -> usize { 42 }
                unsafe extern "C" { fn getpid() -> i32; }
            }
            pub extern "C" fn answer() -> i32 { 42 }
        "#;
        let inv = parse_rust_source("adapter", source, &ctx).expect("parse adapter");
        for name in ["byte_count", "inner::read", "answer"] {
            let function = &inv.functions[name];
            assert!(function.is_pub, "{name} lost its visibility");
            assert!(!function.is_unsafe, "{name} inherited unsafe");
        }
        assert!(inv.functions["inner::read"].is_async);
        assert_eq!(inv.functions.len(), 3, "foreign declarations stay private");
    }

    #[test]
    fn parses_reexports_methods_and_generics() {
        let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
        let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).expect("parse ok");

        assert!(inv.types.contains_key("Regex"));
        assert!(inv.types.contains_key("Error"));
        assert!(inv.functions.contains_key("Regex::new"));
        assert!(inv.functions.contains_key("Regex::is_match"));
        assert!(inv.functions.contains_key("Regex::find_first"));
        assert!(inv.functions.contains_key("first_word"));
        assert!(inv.functions.contains_key("parse"));
        assert!(inv.functions.contains_key("private_add"));
        assert!(!inv.functions["private_add"].is_pub);

        let re_new = &inv.functions["Regex::new"];
        assert!(re_new.is_pub);
        assert_eq!(re_new.receiver, ReceiverKind::None);
        assert_eq!(
            re_new.return_type,
            RustType::Result {
                ok: Box::new(RustType::Opaque("Regex".to_string())),
                err: Box::new(RustType::Opaque("Error".to_string())),
            }
        );

        let is_match = &inv.functions["Regex::is_match"];
        assert_eq!(is_match.receiver, ReceiverKind::SharedRef);
        assert_eq!(is_match.params.len(), 1);
        assert_eq!(is_match.params[0].ty, RustType::StrRef);
        assert_eq!(is_match.return_type, RustType::Bool);

        let parse_fn = &inv.functions["parse"];
        assert_eq!(parse_fn.generics, vec!["T".to_string()]);
    }

    #[test]
    fn selected_exports_skip_unreferenced_generic_and_do_not_expose_unselected_methods() {
        let manifest_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["Regex::new", "Regex::is_match"]
"#;
        let (manifest, target) =
            FinchManifest::parse_str(manifest_src, Some("aarch64-apple-darwin")).unwrap();
        let ctx = ExtractContext::new(target, []);
        let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

        let resolved = resolve_exports("sample", &manifest.rust["sample"], &inv)
            .expect("selected export should ignore unreferenced generic `parse<T>`");

        let exported_names: Vec<&str> = resolved
            .exported_functions
            .iter()
            .map(|f| f.rust_path.as_str())
            .collect();
        assert_eq!(exported_names, vec!["Regex::is_match", "Regex::new"]);

        // Pulling in `Regex` for `Regex::new` must NOT expose `Regex::find_first`.
        assert!(
            resolved
                .unselected_public_functions
                .iter()
                .any(|f| f.rust_path == "Regex::find_first")
        );

        let exported_types: Vec<&str> = resolved
            .exported_types
            .iter()
            .map(|t| t.rust_path.as_str())
            .collect();
        assert_eq!(exported_types, vec!["Error", "Regex"]);
    }

    #[test]
    fn whole_crate_export_rejects_generic_with_explicit_diagnostic_naming_item() {
        let manifest_src = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = "*"
"#;
        let (manifest, target) =
            FinchManifest::parse_str(manifest_src, Some("aarch64-apple-darwin")).unwrap();
        let ctx = ExtractContext::new(target, []);
        let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

        let err = resolve_exports("sample", &manifest.rust["sample"], &inv)
            .expect_err("whole-crate export must reject unsupported generic `parse<T>`");

        match err {
            BindgenError::UnsupportedWholeCrateItems { package, items } => {
                assert_eq!(package, "sample");
                assert!(
                    items.iter().any(|i| i.rust_path == "parse"),
                    "diagnostic must explicitly name `parse`: {items:?}"
                );
            }
            other => panic!("expected UnsupportedWholeCrateItems, got {other:?}"),
        }
    }

    #[test]
    fn selected_exports_reject_missing_and_private_items() {
        let ctx = ExtractContext::new(SupportedTarget::MacOsArm64, []);
        let inv = parse_rust_source("sample", SAMPLE_RUST_CRATE, &ctx).unwrap();

        let missing_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["does_not_exist"]
"#;
        let (m, _) = FinchManifest::parse_str(missing_toml, Some("aarch64-apple-darwin")).unwrap();
        assert!(matches!(
            resolve_exports("sample", &m.rust["sample"], &inv),
            Err(BindgenError::MissingExport { ref rust_path, .. }) if rust_path == "does_not_exist"
        ));

        let private_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.sample]
path = "../sample"
exports = ["private_add"]
"#;
        let (m, _) = FinchManifest::parse_str(private_toml, Some("aarch64-apple-darwin")).unwrap();
        assert!(matches!(
            resolve_exports("sample", &m.rust["sample"], &inv),
            Err(BindgenError::PrivateExport { ref rust_path, .. }) if rust_path == "private_add"
        ));
    }

    #[test]
    fn explicit_inventory_and_api_snapshot_diff_work() {
        let inv_v1 = ExplicitInventory::from_toml_str(
            r#"
crate_name = "stats"
crate_version = "0.1.0"

[[functions]]
path = "mean"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "f64"

[[functions]]
path = "count"
params = [{ name = "a", ty = "i64" }]
return_type = "i64"
"#,
        )
        .unwrap()
        .into_inventory();

        let inv_v2 = ExplicitInventory::from_toml_str(
            r#"
crate_name = "stats"
crate_version = "0.2.0"

[[functions]]
path = "mean"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "Option<f64>"

[[functions]]
path = "median"
params = [{ name = "bytes", ty = "&[u8]" }]
return_type = "Option<f64>"
"#,
        )
        .unwrap()
        .into_inventory();

        let cfg_toml = r#"
[package]
name = "app"
version = "0.1.0"

[rust.stats]
path = "../stats"
exports = "*"
"#;
        let (m, _) = FinchManifest::parse_str(cfg_toml, Some("aarch64-apple-darwin")).unwrap();
        let r1 = resolve_exports("stats", &m.rust["stats"], &inv_v1).unwrap();
        let r2 = resolve_exports("stats", &m.rust["stats"], &inv_v2).unwrap();

        let s1 = ApiSnapshot::from_resolved(&r1);
        let s2 = ApiSnapshot::from_resolved(&r2);

        let serialized = s1.to_toml_string().unwrap();
        let roundtrip = ApiSnapshot::from_toml_str(&serialized).unwrap();
        assert_eq!(s1, roundtrip);

        let diff = s1.diff(&s2);
        assert!(!diff.is_empty());
        assert_eq!(diff.added_functions.len(), 1);
        assert_eq!(diff.added_functions[0].0, "median");
        assert_eq!(diff.removed_functions.len(), 1);
        assert_eq!(diff.removed_functions[0].0, "count");
        assert_eq!(diff.changed_functions.len(), 1);
        assert_eq!(diff.changed_functions[0].0, "mean");
    }

    #[test]
    fn cfg_feature_and_target_filtering_works() {
        let src = r#"
#[cfg(feature = "extra")]
pub fn extra_fn(x: i64) -> i64 { x }

#[cfg(target_os = "macos")]
pub fn macos_only() -> i64 { 1 }

#[cfg(target_os = "linux")]
pub fn linux_only() -> i64 { 2 }
"#;
        let mac_no_feat = ExtractContext::new(SupportedTarget::MacOsArm64, []);
        let inv1 = parse_rust_source("plat", src, &mac_no_feat).unwrap();
        assert!(inv1.functions.contains_key("macos_only"));
        assert!(!inv1.functions.contains_key("linux_only"));
        assert!(!inv1.functions.contains_key("extra_fn"));

        let linux_with_feat =
            ExtractContext::new(SupportedTarget::LinuxArm64, ["extra".to_string()]);
        let inv2 = parse_rust_source("plat", src, &linux_with_feat).unwrap();
        assert!(!inv2.functions.contains_key("macos_only"));
        assert!(inv2.functions.contains_key("linux_only"));
        assert!(inv2.functions.contains_key("extra_fn"));
    }
}
