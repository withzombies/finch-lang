//! FFI-bridgeable Rust/Finch type models, validation, conversion, and item metadata.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::UnsupportedItemInfo;

use super::lexer::{
    is_builtin_scalar_name, is_simple_nominal_path, normalize_whitespace, split_generic_type,
    split_top_level_comma, strip_module_prefixes, strip_ref_prefix, strip_std_prefix,
};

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
        if let Some((is_mut, rest)) = strip_ref_prefix(s) {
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
    /// The opaque types that a call needs: the owner, the parameters and the result.
    pub(super) fn collect_opaque_types(&self, out: &mut BTreeSet<String>) {
        out.extend(self.owner_type.clone());
        for param in &self.params {
            param.ty.collect_opaque_types(out);
        }
        self.return_type.collect_opaque_types(out);
    }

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
