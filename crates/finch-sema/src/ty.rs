//! Semantic type representation (`Ty`, `IntKind`, `TupleFieldTy`), substitution,
//! and display formatting.

use core::fmt;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::ids::{DefId, TypeParamId, WellKnown};

/// Fixed-width integer type variants in Finch (`guide/src/basics.md#checked-vs-wrapping-arithmetic`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum IntKind {
    /// Primary signed 64-bit integer `Int`.
    Int,
    /// Primary unsigned 64-bit integer `UInt`.
    UInt,
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
}

impl IntKind {
    /// Parses a Finch integer type name.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "Int" => Some(Self::Int),
            "UInt" => Some(Self::UInt),
            "Int8" => Some(Self::Int8),
            "Int16" => Some(Self::Int16),
            "Int32" => Some(Self::Int32),
            "Int64" => Some(Self::Int64),
            "UInt8" => Some(Self::UInt8),
            "UInt16" => Some(Self::UInt16),
            "UInt32" => Some(Self::UInt32),
            "UInt64" => Some(Self::UInt64),
            _ => None,
        }
    }

    /// Returns the canonical Finch surface spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Int => "Int",
            Self::UInt => "UInt",
            Self::Int8 => "Int8",
            Self::Int16 => "Int16",
            Self::Int32 => "Int32",
            Self::Int64 => "Int64",
            Self::UInt8 => "UInt8",
            Self::UInt16 => "UInt16",
            Self::UInt32 => "UInt32",
            Self::UInt64 => "UInt64",
        }
    }

    /// Bit width (8, 16, 32, or 64).
    pub const fn bits(self) -> u8 {
        match self {
            Self::Int8 | Self::UInt8 => 8,
            Self::Int16 | Self::UInt16 => 16,
            Self::Int32 | Self::UInt32 => 32,
            Self::Int | Self::UInt | Self::Int64 | Self::UInt64 => 64,
        }
    }

    /// Whether this integer type is signed.
    pub const fn is_signed(self) -> bool {
        matches!(
            self,
            Self::Int | Self::Int8 | Self::Int16 | Self::Int32 | Self::Int64
        )
    }

    /// Minimum representable value as `i128`.
    pub const fn min_i128(self) -> i128 {
        match self {
            Self::Int | Self::Int64 => i64::MIN as i128,
            Self::Int8 => i8::MIN as i128,
            Self::Int16 => i16::MIN as i128,
            Self::Int32 => i32::MIN as i128,
            Self::UInt | Self::UInt8 | Self::UInt16 | Self::UInt32 | Self::UInt64 => 0,
        }
    }

    /// Maximum representable value as `i128`.
    pub const fn max_i128(self) -> i128 {
        match self {
            Self::Int | Self::Int64 => i64::MAX as i128,
            Self::Int8 => i8::MAX as i128,
            Self::Int16 => i16::MAX as i128,
            Self::Int32 => i32::MAX as i128,
            Self::UInt | Self::UInt64 => u64::MAX as i128,
            Self::UInt8 => u8::MAX as i128,
            Self::UInt16 => u16::MAX as i128,
            Self::UInt32 => u32::MAX as i128,
        }
    }

    /// Returns `true` if `value` fits in this integer type.
    pub const fn fits_i128(self, value: i128) -> bool {
        value >= self.min_i128() && value <= self.max_i128()
    }

    /// Truncates/wraps an `i128` result to this integer type's low bits.
    pub const fn wrap_i128(self, value: i128) -> i128 {
        match self {
            Self::Int8 => (value as i8) as i128,
            Self::Int16 => (value as i16) as i128,
            Self::Int32 => (value as i32) as i128,
            Self::Int | Self::Int64 => (value as i64) as i128,
            Self::UInt8 => (value as u8) as i128,
            Self::UInt16 => (value as u16) as i128,
            Self::UInt32 => (value as u32) as i128,
            Self::UInt | Self::UInt64 => (value as u64) as i128,
        }
    }
}

impl fmt::Display for IntKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One element of a tuple type `(Int, String)` or `(low: Int, high: Int)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TupleFieldTy {
    pub label: Option<String>,
    pub ty: Ty,
}

/// Canonical semantic type in Finch HIR.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Ty {
    /// Unit type `Void` (`()`).
    Void,
    /// Uninhabited empty enum `Never`.
    Never,
    /// Boolean `Bool`.
    Bool,
    /// Signed or unsigned fixed-width integer (`Int`, `UInt8`, ...).
    Int(IntKind),
    /// 64-bit IEEE-754 floating-point number `Float64`.
    Float64,
    /// UTF-8 CoW string `String`.
    String,
    /// CoW array `Array<T>` / `[T]`.
    Array(Box<Ty>),
    /// CoW hash map `Dictionary<K, V>` / `[K: V]`.
    Dict(Box<Ty>, Box<Ty>),
    /// CoW hash set `Set<T>`.
    Set(Box<Ty>),
    /// Tuple with optional field labels.
    Tuple(Vec<TupleFieldTy>),
    /// Optional value `Optional<T>` / `T?`.
    Optional(Box<Ty>),
    /// Fallible result `Result<T, E>`.
    Result { ok: Box<Ty>, err: Box<Ty> },
    /// Value-semantics nominal `struct`.
    Struct { def: DefId, args: Vec<Ty> },
    /// Reference-counted identity `class`.
    Class { def: DefId, args: Vec<Ty> },
    /// Algebraic tagged `enum`.
    Enum { def: DefId, args: Vec<Ty> },
    /// Built-in runtime or external Rust opaque handle (`Scope`, `Mutex`, `Socket`, `Service`, ...).
    Opaque { def: DefId, args: Vec<Ty> },
    /// Named generic type parameter `T`.
    Param { id: TypeParamId, name: String },
    /// Associated type projection `Base.Assoc` (e.g. `C.Item`, `A.Iter.Item`).
    AssocProj {
        base: Box<Ty>,
        trait_def: DefId,
        assoc_name: String,
    },
    /// Function or closure type `(A, B) -> C`.
    Fn {
        params: Vec<Ty>,
        ret: Box<Ty>,
        #[serde(default)]
        param_sending: Vec<bool>,
        #[serde(default)]
        ret_sending: bool,
    },
    /// Existential type `any Trait` or `any Trait & Send`.
    Existential { traits: Vec<DefId>, is_send: bool },
    /// `Self` inside trait declarations before substitution.
    SelfTy,
    /// Internal inference variable (resolved before HIR finalization).
    Infer(u32),
    /// Poison error type to suppress cascading diagnostics.
    Error,
}

impl Ty {
    /// Convenience constructor for primary `Int` (`i64`).
    pub const fn int() -> Self {
        Self::Int(IntKind::Int)
    }

    /// Convenience constructor for `UInt8`.
    pub const fn u8() -> Self {
        Self::Int(IntKind::UInt8)
    }

    /// Convenience constructor for `Optional<T>`.
    pub fn optional(inner: Ty) -> Self {
        Self::Optional(Box::new(inner))
    }

    /// Convenience constructor for `Result<T, E>`.
    pub fn result(ok: Ty, err: Ty) -> Self {
        Self::Result {
            ok: Box::new(ok),
            err: Box::new(err),
        }
    }

    /// Convenience constructor for `Array<T>`.
    pub fn array(elem: Ty) -> Self {
        Self::Array(Box::new(elem))
    }

    /// Convenience constructor for `Dict<K, V>`.
    pub fn dict(key: Ty, val: Ty) -> Self {
        Self::Dict(Box::new(key), Box::new(val))
    }

    /// Convenience constructor for `Set<T>`.
    pub fn set(elem: Ty) -> Self {
        Self::Set(Box::new(elem))
    }

    /// Convenience constructor for an ordinary function type without `sending` flags.
    pub fn func(params: Vec<Ty>, ret: Ty) -> Self {
        let len = params.len();
        Self::Fn {
            params,
            ret: Box::new(ret),
            param_sending: vec![false; len],
            ret_sending: false,
        }
    }

    /// Convenience constructor for a well-known opaque handle type.
    pub fn well_known_opaque(wk: WellKnown, args: Vec<Ty>) -> Self {
        Self::Opaque {
            def: wk.def_id(),
            args,
        }
    }

    /// Convenience constructor for a well-known enum type.
    pub fn well_known_enum(wk: WellKnown, args: Vec<Ty>) -> Self {
        Self::Enum {
            def: wk.def_id(),
            args,
        }
    }

    /// Returns `true` if this type is `Ty::Error`.
    pub const fn is_error(&self) -> bool {
        matches!(self, Self::Error)
    }

    /// Returns `true` if this type is an integer type.
    pub const fn is_int(&self) -> bool {
        matches!(self, Self::Int(_))
    }

    /// Returns `true` if this type is `Ty::Never`.
    pub const fn is_never(&self) -> bool {
        matches!(self, Self::Never)
    }

    /// Returns `true` if this type is `Ty::Scope` (`WellKnown::Scope`).
    pub fn is_scope(&self) -> bool {
        matches!(self, Self::Opaque { def, .. } if *def == WellKnown::Scope.def_id())
    }

    /// Returns the nominal [`DefId`] if this type is a nominal `Struct`, `Class`, `Enum`, or `Opaque`.
    pub const fn nominal_def(&self) -> Option<DefId> {
        match self {
            Self::Struct { def, .. }
            | Self::Class { def, .. }
            | Self::Enum { def, .. }
            | Self::Opaque { def, .. } => Some(*def),
            Self::Optional(_) => Some(WellKnown::Optional.def_id()),
            Self::Result { .. } => Some(WellKnown::Result.def_id()),
            Self::Never => Some(WellKnown::Never.def_id()),
            _ => None,
        }
    }

    /// Returns `true` if `self` contains any `Ty::Error` anywhere inside.
    pub fn contains_error(&self) -> bool {
        match self {
            Self::Error => true,
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Param { .. }
            | Self::SelfTy
            | Self::Infer(_)
            | Self::Existential { .. } => false,
            Self::Array(inner) | Self::Set(inner) | Self::Optional(inner) => inner.contains_error(),
            Self::Dict(k, v) => k.contains_error() || v.contains_error(),
            Self::Result { ok, err } => ok.contains_error() || err.contains_error(),
            Self::Tuple(fields) => fields.iter().any(|f| f.ty.contains_error()),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args.iter().any(Self::contains_error),
            Self::AssocProj { base, .. } => base.contains_error(),
            Self::Fn { params, ret, .. } => {
                params.iter().any(Self::contains_error) || ret.contains_error()
            }
        }
    }

    /// Returns `true` if `self` contains any unresolved `Ty::Infer` variable.
    pub fn contains_infer(&self) -> bool {
        match self {
            Self::Infer(_) => true,
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Param { .. }
            | Self::SelfTy
            | Self::Error
            | Self::Existential { .. } => false,
            Self::Array(inner) | Self::Set(inner) | Self::Optional(inner) => inner.contains_infer(),
            Self::Dict(k, v) => k.contains_infer() || v.contains_infer(),
            Self::Result { ok, err } => ok.contains_infer() || err.contains_infer(),
            Self::Tuple(fields) => fields.iter().any(|f| f.ty.contains_infer()),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args.iter().any(Self::contains_infer),
            Self::AssocProj { base, .. } => base.contains_infer(),
            Self::Fn { params, ret, .. } => {
                params.iter().any(Self::contains_infer) || ret.contains_infer()
            }
        }
    }

    /// Returns `true` if `self` mentions `Ty::SelfTy`.
    pub fn mentions_self(&self) -> bool {
        match self {
            Self::SelfTy => true,
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Param { .. }
            | Self::Infer(_)
            | Self::Error
            | Self::Existential { .. } => false,
            Self::Array(inner) | Self::Set(inner) | Self::Optional(inner) => inner.mentions_self(),
            Self::Dict(k, v) => k.mentions_self() || v.mentions_self(),
            Self::Result { ok, err } => ok.mentions_self() || err.mentions_self(),
            Self::Tuple(fields) => fields.iter().any(|f| f.ty.mentions_self()),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args.iter().any(Self::mentions_self),
            Self::AssocProj { base, .. } => base.mentions_self(),
            Self::Fn { params, ret, .. } => {
                params.iter().any(Self::mentions_self) || ret.mentions_self()
            }
        }
    }

    /// Returns `true` if `self` mentions any associated type projection.
    pub fn mentions_assoc_proj(&self) -> bool {
        match self {
            Self::AssocProj { .. } => true,
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Param { .. }
            | Self::SelfTy
            | Self::Infer(_)
            | Self::Error
            | Self::Existential { .. } => false,
            Self::Array(inner) | Self::Set(inner) | Self::Optional(inner) => {
                inner.mentions_assoc_proj()
            }
            Self::Dict(k, v) => k.mentions_assoc_proj() || v.mentions_assoc_proj(),
            Self::Result { ok, err } => ok.mentions_assoc_proj() || err.mentions_assoc_proj(),
            Self::Tuple(fields) => fields.iter().any(|f| f.ty.mentions_assoc_proj()),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args.iter().any(Self::mentions_assoc_proj),
            Self::Fn { params, ret, .. } => {
                params.iter().any(Self::mentions_assoc_proj) || ret.mentions_assoc_proj()
            }
        }
    }

    /// Substitutes generic type parameters and optional `Self` type.
    pub fn substitute(&self, subst: &HashMap<TypeParamId, Ty>, self_ty: Option<&Ty>) -> Ty {
        match self {
            Self::SelfTy => self_ty.cloned().unwrap_or(Self::SelfTy),
            Self::Param { id, .. } => subst.get(id).cloned().unwrap_or_else(|| self.clone()),
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Infer(_)
            | Self::Error
            | Self::Existential { .. } => self.clone(),
            Self::Array(inner) => Self::Array(Box::new(inner.substitute(subst, self_ty))),
            Self::Set(inner) => Self::Set(Box::new(inner.substitute(subst, self_ty))),
            Self::Optional(inner) => Self::Optional(Box::new(inner.substitute(subst, self_ty))),
            Self::Dict(k, v) => Self::Dict(
                Box::new(k.substitute(subst, self_ty)),
                Box::new(v.substitute(subst, self_ty)),
            ),
            Self::Result { ok, err } => Self::Result {
                ok: Box::new(ok.substitute(subst, self_ty)),
                err: Box::new(err.substitute(subst, self_ty)),
            },
            Self::Tuple(fields) => Self::Tuple(
                fields
                    .iter()
                    .map(|f| TupleFieldTy {
                        label: f.label.clone(),
                        ty: f.ty.substitute(subst, self_ty),
                    })
                    .collect(),
            ),
            Self::Struct { def, args } => Self::Struct {
                def: *def,
                args: args.iter().map(|a| a.substitute(subst, self_ty)).collect(),
            },
            Self::Class { def, args } => Self::Class {
                def: *def,
                args: args.iter().map(|a| a.substitute(subst, self_ty)).collect(),
            },
            Self::Enum { def, args } => Self::Enum {
                def: *def,
                args: args.iter().map(|a| a.substitute(subst, self_ty)).collect(),
            },
            Self::Opaque { def, args } => Self::Opaque {
                def: *def,
                args: args.iter().map(|a| a.substitute(subst, self_ty)).collect(),
            },
            Self::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => Self::AssocProj {
                base: Box::new(base.substitute(subst, self_ty)),
                trait_def: *trait_def,
                assoc_name: assoc_name.clone(),
            },
            Self::Fn {
                params,
                ret,
                param_sending,
                ret_sending,
            } => Self::Fn {
                params: params
                    .iter()
                    .map(|p| p.substitute(subst, self_ty))
                    .collect(),
                ret: Box::new(ret.substitute(subst, self_ty)),
                param_sending: param_sending.clone(),
                ret_sending: *ret_sending,
            },
        }
    }

    /// Formats this type using a lookup function from [`DefId`] to human-readable name.
    pub fn display_with<F>(&self, name_of: &F) -> String
    where
        F: Fn(DefId) -> String,
    {
        match self {
            Self::Void => "Void".to_string(),
            Self::Never => "Never".to_string(),
            Self::Bool => "Bool".to_string(),
            Self::Int(k) => k.as_str().to_string(),
            Self::Float64 => "Float64".to_string(),
            Self::String => "String".to_string(),
            Self::Array(inner) => format!("[{}]", inner.display_with(name_of)),
            Self::Dict(k, v) => {
                format!("[{}: {}]", k.display_with(name_of), v.display_with(name_of))
            }
            Self::Set(inner) => format!("Set<{}>", inner.display_with(name_of)),
            Self::Tuple(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|f| match &f.label {
                        Some(l) => format!("{l}: {}", f.ty.display_with(name_of)),
                        None => f.ty.display_with(name_of),
                    })
                    .collect();
                format!("({})", parts.join(", "))
            }
            Self::Optional(inner) => format!("{}?", inner.display_with(name_of)),
            Self::Result { ok, err } => {
                format!(
                    "Result<{}, {}>",
                    ok.display_with(name_of),
                    err.display_with(name_of)
                )
            }
            Self::Struct { def, args }
            | Self::Class { def, args }
            | Self::Enum { def, args }
            | Self::Opaque { def, args } => {
                let base = name_of(*def);
                if args.is_empty() {
                    base
                } else {
                    let rendered: Vec<String> =
                        args.iter().map(|a| a.display_with(name_of)).collect();
                    format!("{base}<{}>", rendered.join(", "))
                }
            }
            Self::Param { name, .. } => name.clone(),
            Self::AssocProj {
                base, assoc_name, ..
            } => format!("{}.{assoc_name}", base.display_with(name_of)),
            Self::Fn {
                params,
                ret,
                param_sending,
                ret_sending,
            } => {
                let ps: Vec<String> = params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let s = p.display_with(name_of);
                        if param_sending.get(i).copied().unwrap_or(false) {
                            format!("sending {s}")
                        } else {
                            s
                        }
                    })
                    .collect();
                let r = ret.display_with(name_of);
                if *ret_sending {
                    format!("({}) -> sending {r}", ps.join(", "))
                } else {
                    format!("({}) -> {r}", ps.join(", "))
                }
            }
            Self::Existential { traits, is_send } => {
                let mut parts: Vec<String> = traits.iter().map(|t| name_of(*t)).collect();
                if *is_send {
                    parts.push("Send".to_string());
                }
                format!("any {}", parts.join(" & "))
            }
            Self::SelfTy => "Self".to_string(),
            Self::Infer(v) => format!("?T{v}"),
            Self::Error => "<error>".to_string(),
        }
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_with(&|d| format!("{d}")))
    }
}
