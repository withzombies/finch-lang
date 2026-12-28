//! Semantic type representation (`Ty`, `IntKind`, `TupleFieldTy`), substitution,
//! and display formatting.

use core::fmt;
use std::collections::HashMap;

use finch_abi::int_range::IntRange;
use finch_diagnostics::codes;

use serde::{Deserialize, Serialize};

use crate::ids::{DefId, TypeParamId, WellKnown};

/// A type without a declaration whose methods the compiler registers. It is
/// the key of [`SemaContext::builtin_methods`](crate::collect::SemaContext::builtin_methods).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuiltinOwner {
    Array,
    Dict,
    Set,
    String,
    /// Every integer width shares one set of methods.
    Int,
    Float64,
    Optional,
    Result,
}

impl BuiltinOwner {
    pub const ALL: [Self; 8] = [
        Self::Array,
        Self::Dict,
        Self::Set,
        Self::String,
        Self::Int,
        Self::Float64,
        Self::Optional,
        Self::Result,
    ];

    /// The owner of the built-in methods of a receiver of type `ty`.
    pub fn of(ty: &Ty) -> Option<Self> {
        match ty {
            Ty::Array(_) => Some(Self::Array),
            Ty::Dict(..) => Some(Self::Dict),
            Ty::Set(_) => Some(Self::Set),
            Ty::String => Some(Self::String),
            Ty::Int(_) => Some(Self::Int),
            Ty::Float64 => Some(Self::Float64),
            Ty::Optional(_) => Some(Self::Optional),
            Ty::Result { .. } => Some(Self::Result),
            _ => None,
        }
    }

    /// The owner of the static built-in methods of a type named in source.
    /// `Optional` and `Result` are declared enums and are not found by name.
    pub fn named(name: &str) -> Option<Self> {
        BuiltinType::from_name(name)?.method_owner()
    }

    /// The first part of a method's key in `stdlib/native-docs.tsv`.
    /// A dictionary's rows start with `Dict.`.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Dict => "Dict",
            other => other.type_name(),
        }
    }

    /// The name of the type in source and in the documentation.
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Array => "Array",
            Self::Dict => "Dictionary",
            Self::Set => "Set",
            Self::String => "String",
            Self::Int => "Int",
            Self::Float64 => "Float64",
            Self::Optional => "Optional",
            Self::Result => "Result",
        }
    }
}

/// A type that the compiler knows by its name in source. The name wins over
/// a declaration with the same name, in an annotation and before a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinType {
    Void,
    Never,
    Bool,
    Float64,
    String,
    SelfType,
    Int(IntKind),
    Array,
    Set,
    /// Written `Dictionary` or `Map`.
    Dictionary,
    Optional,
    Result,
}

impl BuiltinType {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "Void" => Self::Void,
            "Never" => Self::Never,
            "Bool" => Self::Bool,
            "Float64" => Self::Float64,
            "String" => Self::String,
            "Self" => Self::SelfType,
            "Array" => Self::Array,
            "Set" => Self::Set,
            "Dictionary" | "Map" => Self::Dictionary,
            "Optional" => Self::Optional,
            "Result" => Self::Result,
            other => Self::Int(IntKind::from_name(other)?),
        })
    }

    /// The names of the type parameters, which give the arity.
    pub const fn params(self) -> &'static [&'static str] {
        match self {
            Self::Array | Self::Set | Self::Optional => &["T"],
            Self::Dictionary => &["K", "V"],
            Self::Result => &["T", "E"],
            _ => &[],
        }
    }

    /// Whether the type holds elements, so that `Set<Int>.from(...)` may
    /// write type arguments before the dot.
    pub const fn is_container(self) -> bool {
        matches!(self, Self::Array | Self::Set | Self::Dictionary)
    }

    /// The container behind `ty`, and the types of its items.
    pub fn of_container(ty: &Ty) -> Option<(Self, Vec<Ty>)> {
        Some(match ty {
            Ty::Array(item) => (Self::Array, vec![(**item).clone()]),
            Ty::Set(item) => (Self::Set, vec![(**item).clone()]),
            Ty::Dict(key, value) => (Self::Dictionary, vec![(**key).clone(), (**value).clone()]),
            _ => return None,
        })
    }

    /// The type of an annotation. `args` holds one type for each of
    /// [`params`](Self::params); a missing one becomes an error type.
    pub fn instantiate(self, args: impl IntoIterator<Item = Ty>, self_ty: Option<&Ty>) -> Ty {
        let mut args = args.into_iter();
        let mut arg = || args.next().unwrap_or(Ty::Error);
        match self {
            Self::Void => Ty::Void,
            Self::Never => Ty::Never,
            Self::Bool => Ty::Bool,
            Self::Float64 => Ty::Float64,
            Self::String => Ty::String,
            Self::SelfType => self_ty.cloned().unwrap_or(Ty::SelfTy),
            Self::Int(kind) => Ty::Int(kind),
            Self::Array => Ty::array(arg()),
            Self::Set => Ty::set(arg()),
            Self::Dictionary => Ty::dict(arg(), arg()),
            Self::Optional => Ty::optional(arg()),
            Self::Result => Ty::result(arg(), arg()),
        }
    }

    /// The type before the dot of a static call. `hint`, the type that the
    /// place of the call expects, gives the arguments that the source leaves
    /// out. `Optional`, `Result`, `Void`, `Never` and `Self` have no result:
    /// `Optional.some(x)` names an enum case.
    pub fn with_hint(self, targs: &[Ty], hint: Option<&Ty>) -> Option<Ty> {
        let first = || targs.first().cloned();
        Some(match self {
            Self::Bool => Ty::Bool,
            Self::Float64 => Ty::Float64,
            Self::String => Ty::String,
            Self::Int(kind) => Ty::Int(kind),
            Self::Array => Ty::array(first().or_else(|| match hint {
                Some(Ty::Array(inner)) => Some((**inner).clone()),
                _ => None,
            })?),
            Self::Set => Ty::set(first().or_else(|| match hint {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            })?),
            Self::Dictionary => match (targs, hint) {
                ([key, value, ..], _) => Ty::dict(key.clone(), value.clone()),
                (_, Some(Ty::Dict(key, value))) => Ty::dict((**key).clone(), (**value).clone()),
                _ => return None,
            },
            Self::Void | Self::Never | Self::SelfType | Self::Optional | Self::Result => {
                return None;
            }
        })
    }

    /// The owner of the static built-in methods. `Optional` and `Result`
    /// are declared enums, whose cases and methods their declarations give.
    pub const fn method_owner(self) -> Option<BuiltinOwner> {
        match self {
            Self::Array => Some(BuiltinOwner::Array),
            Self::Dictionary => Some(BuiltinOwner::Dict),
            Self::Set => Some(BuiltinOwner::Set),
            Self::String => Some(BuiltinOwner::String),
            Self::Float64 => Some(BuiltinOwner::Float64),
            Self::Int(_) => Some(BuiltinOwner::Int),
            Self::Void
            | Self::Never
            | Self::Bool
            | Self::SelfType
            | Self::Optional
            | Self::Result => None,
        }
    }
}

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

    /// Every integer type, `Int` and `UInt` first.
    pub const ALL: [Self; 10] = [
        Self::Int,
        Self::UInt,
        Self::Int8,
        Self::Int16,
        Self::Int32,
        Self::Int64,
        Self::UInt8,
        Self::UInt16,
        Self::UInt32,
        Self::UInt64,
    ];

    /// The width, the sign and the limits that follow from them.
    pub const fn range(self) -> IntRange {
        match self {
            Self::Int8 => IntRange::I8,
            Self::Int16 => IntRange::I16,
            Self::Int32 => IntRange::I32,
            Self::Int | Self::Int64 => IntRange::I64,
            Self::UInt8 => IntRange::U8,
            Self::UInt16 => IntRange::U16,
            Self::UInt32 => IntRange::U32,
            Self::UInt | Self::UInt64 => IntRange::U64,
        }
    }

    /// Bit width (8, 16, 32, or 64).
    pub const fn bits(self) -> u8 {
        self.range().bits()
    }

    /// Whether this integer type is signed.
    pub const fn is_signed(self) -> bool {
        self.range().is_signed()
    }

    /// Minimum representable value as `i128`.
    pub const fn min_i128(self) -> i128 {
        self.range().min()
    }

    /// Maximum representable value as `i128`.
    pub const fn max_i128(self) -> i128 {
        self.range().max()
    }

    /// Read-only type properties available to both constant folding and editors.
    pub const fn limits(self) -> [(&'static str, i128); 2] {
        [("min", self.min_i128()), ("max", self.max_i128())]
    }

    /// Returns `true` if `value` fits in this integer type.
    pub const fn fits_i128(self, value: i128) -> bool {
        self.range().fits(value)
    }

    /// The lexer stores an unsigned magnitude. Apply the sign before checking
    /// the target width so that e.g. `-128` fits in `Int8`. A cast from u128
    /// would reinterpret very large positive literals as negative values.
    pub(crate) fn literal_value(self, magnitude: u128, negative: bool) -> Option<i128> {
        let value = i128::try_from(magnitude).ok()?;
        let value = if negative {
            value.checked_neg()?
        } else {
            value
        };
        self.fits_i128(value).then_some(value)
    }

    /// Truncates/wraps an `i128` result to this integer type's low bits.
    pub const fn wrap_i128(self, value: i128) -> i128 {
        self.range().wrap(value)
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

// Syntax depth alone cannot bound types assembled from several declarations
// or inferred from successive bindings like `let pair = (previous, previous)`.
const MAX_TYPE_DEPTH: usize = 128;
const MAX_TYPE_COMPONENTS: usize = 4096;

/// Report the same expansion limit during inference and specialization.
pub fn expansion_error(span: crate::Span) -> crate::Diagnostic {
    crate::Diagnostic::error("expanded type is too complex")
        .with_code(codes::E0377)
        .with_primary_label(span, format!(
            "a type can have at most {MAX_TYPE_DEPTH} levels and {MAX_TYPE_COMPONENTS} components"
        ))
        .with_help("give repeated parts a named struct or enum instead of expanding them inline")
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
        /// `((A) -> B) & Send`. Several tasks may call the value at once.
        #[serde(default)]
        is_send: bool,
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

    /// Convenience constructor for a tuple without labels.
    pub fn tuple(fields: impl IntoIterator<Item = Ty>) -> Self {
        let field = |ty| TupleFieldTy { label: None, ty };
        Self::Tuple(fields.into_iter().map(field).collect())
    }

    /// Convenience constructor for an ordinary function type.
    pub fn func(params: Vec<Ty>, ret: Ty) -> Self {
        Self::Fn {
            params,
            ret: Box::new(ret),
            is_send: false,
        }
    }

    /// Whether this is a function type, and which promise it makes.
    pub fn function_is_send(&self) -> Option<bool> {
        match self {
            Self::Fn { is_send, .. } => Some(*is_send),
            _ => None,
        }
    }

    /// The same function type with or without its `& Send` promise.
    pub fn with_function_send(mut self, send: bool) -> Self {
        if let Self::Fn { is_send, .. } = &mut self {
            *is_send = send;
        }
        self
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

    /// Whether this is the type that the compiler knows as `wk`, with any
    /// type arguments.
    pub fn is_well_known(&self, wk: WellKnown) -> bool {
        self.nominal_def() == Some(wk.def_id())
    }

    /// A validated Unicode code point, as opposed to a visible character.
    pub fn is_unicode_scalar(&self) -> bool {
        self.is_well_known(WellKnown::UnicodeScalar)
    }

    /// Comparing these values calls no function. They include the validated
    /// code point stored in a UnicodeScalar.
    pub fn has_scalar_equality(&self) -> bool {
        matches!(self, Self::Bool | Self::Int(_) | Self::Float64) || self.is_unicode_scalar()
    }

    /// Prelude enums have compiler-assigned identities, independent of source spelling.
    pub fn is_prelude_enum(&self) -> bool {
        matches!(self, Self::Enum { def, .. } if WellKnown::from_def_id(*def).is_some())
    }

    /// Error enums that the compiler registers and describes. A program can
    /// print one without importing a module. `JsonError` belongs to `json`,
    /// which describes it in Finch.
    pub fn is_prelude_error(&self) -> bool {
        matches!(self, Self::Enum { def, .. } if matches!(
            WellKnown::from_def_id(*def),
            Some(
                WellKnown::IOError
                    | WellKnown::EncodeError
                    | WellKnown::DecodeError
                    | WellKnown::ServiceError
                    | WellKnown::StartupError
                    | WellKnown::TimeoutError
                    | WellKnown::CancellationError
            )
        ))
    }

    /// `Range` or `ClosedRange`. Both hold two bounds of the element type.
    pub fn is_range(&self) -> bool {
        matches!(self, Self::Opaque { def, .. }
            if *def == WellKnown::Range.def_id() || *def == WellKnown::ClosedRange.def_id())
    }

    /// The type of both bounds, whether or not the range can be walked.
    pub fn range_element(&self) -> Option<&Self> {
        match self {
            Self::Opaque { args, .. } if self.is_range() => args.first(),
            _ => None,
        }
    }

    /// The one rule for walking a range. Only an integer has a next value.
    /// `Iterable` and `Sequence` follow from it, and with them loops,
    /// cursors, views, streams and `exactCount()`.
    pub fn walked_range_element(&self) -> Option<&Self> {
        self.range_element()
            .filter(|element| matches!(element, Self::Int(_) | Self::Error))
    }

    /// Returns `true` if this type is `Ty::Never`.
    pub const fn is_never(&self) -> bool {
        matches!(self, Self::Never)
    }

    /// Returns `true` if this type is `Ty::Scope` (`WellKnown::Scope`).
    pub fn is_scope(&self) -> bool {
        matches!(self, Self::Opaque { def, .. } if *def == WellKnown::Scope.def_id())
    }

    /// Only the built-in storage objects have a single owner. A reference to
    /// an object that owns one remains copyable. Aliases have been resolved.
    pub fn is_noncopyable(&self) -> bool {
        matches!(self, Self::Opaque { def, .. }
            if *def == WellKnown::Atomic.def_id() || *def == WellKnown::Mutex.def_id())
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

    /// The declaration and arguments of a struct, class, enum or opaque type.
    /// `T?`, `Result<T, E>` and `Never` have variants of their own and are not
    /// answered here, unlike in [`Self::nominal_def`].
    pub fn declared(&self) -> Option<(DefId, &[Self])> {
        match self {
            Self::Struct { def, args }
            | Self::Class { def, args }
            | Self::Enum { def, args }
            | Self::Opaque { def, args } => Some((*def, args)),
            _ => None,
        }
    }

    /// The same declared type with other arguments. Any other type is unchanged.
    fn with_args(&self, args: Vec<Self>) -> Self {
        match self {
            Self::Struct { def, .. } => Self::Struct { def: *def, args },
            Self::Class { def, .. } => Self::Class { def: *def, args },
            Self::Enum { def, .. } => Self::Enum { def: *def, args },
            Self::Opaque { def, .. } => Self::Opaque { def: *def, args },
            _ => self.clone(),
        }
    }

    /// The arguments of a nominal type, in the order of its parameters.
    pub fn nominal_args(&self) -> Vec<Self> {
        match self {
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args.clone(),
            Self::Optional(value) => vec![(**value).clone()],
            Self::Result { ok, err } => vec![(**ok).clone(), (**err).clone()],
            _ => Vec::new(),
        }
    }

    /// The declaration of a nominal type together with its arguments.
    pub fn nominal(&self) -> Option<(DefId, Vec<Self>)> {
        Some((self.nominal_def()?, self.nominal_args()))
    }

    /// Search the type expression, without expanding nominal declarations.
    /// Every type query follows the same children and stops at its first hit.
    pub(crate) fn find_component(&self, mut matches: impl FnMut(&Ty) -> bool) -> Option<&Ty> {
        self.search(&mut matches)
    }

    pub(crate) fn visit_components(&self, mut visit: impl FnMut(&Ty)) {
        self.search(&mut |ty| {
            visit(ty);
            false
        });
    }

    /// Compare the parts of two types that have the same constructor and
    /// number of parts, and stop when `check` fails. The result is `None` for
    /// any other pair. Tuple labels and parameter transfers are not compared.
    pub(crate) fn all_parts(
        &self,
        other: &Self,
        check: &mut dyn FnMut(&Self, &Self) -> bool,
    ) -> Option<bool> {
        let every = |xs: &[Self], ys: &[Self], check: &mut dyn FnMut(&Self, &Self) -> bool| {
            (xs.len() == ys.len()).then(|| xs.iter().zip(ys).all(|(x, y)| check(x, y)))
        };
        match (self, other) {
            (Self::Array(x), Self::Array(y))
            | (Self::Set(x), Self::Set(y))
            | (Self::Optional(x), Self::Optional(y)) => Some(check(x, y)),
            (Self::Dict(x1, x2), Self::Dict(y1, y2))
            | (Self::Result { ok: x1, err: x2 }, Self::Result { ok: y1, err: y2 }) => {
                Some(check(x1, y1) && check(x2, y2))
            }
            (Self::Tuple(xs), Self::Tuple(ys)) => {
                (xs.len() == ys.len()).then(|| xs.iter().zip(ys).all(|(x, y)| check(&x.ty, &y.ty)))
            }
            (
                Self::Fn {
                    params: xs, ret: x, ..
                },
                Self::Fn {
                    params: ys, ret: y, ..
                },
            ) => every(xs, ys, check).map(|same| same && check(x, y)),
            (Self::Struct { def: a, args: xs }, Self::Struct { def: b, args: ys })
            | (Self::Class { def: a, args: xs }, Self::Class { def: b, args: ys })
            | (Self::Enum { def: a, args: xs }, Self::Enum { def: b, args: ys })
            | (Self::Opaque { def: a, args: xs }, Self::Opaque { def: b, args: ys })
                if a == b =>
            {
                every(xs, ys, check)
            }
            _ => None,
        }
    }

    /// Whether `check` holds for each value that a collection, an optional, a
    /// result or a tuple holds directly. It runs in declaration order and stops
    /// at the first failure. The arguments of a declared type do not count,
    /// since only its declaration knows whether it stores them.
    pub fn all_children(&self, mut check: impl FnMut(&Self) -> bool) -> bool {
        match self {
            Self::Array(t) | Self::Set(t) | Self::Optional(t) => check(t),
            Self::Dict(k, v) | Self::Result { ok: k, err: v } => check(k) && check(v),
            Self::Tuple(fields) => fields.iter().all(|f| check(&f.ty)),
            _ => true,
        }
    }

    /// Whether two tuples have the same labels, or two function types
    /// transfer the same values and make the same promise about tasks.
    /// Other pairs have nothing to compare.
    pub(crate) fn same_labels_and_transfers(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Tuple(xs), Self::Tuple(ys)) => {
                xs.iter().map(|x| &x.label).eq(ys.iter().map(|y| &y.label))
            }
            (Self::Fn { is_send: p, .. }, Self::Fn { is_send: q, .. }) => p == q,
            _ => true,
        }
    }

    fn search(&self, matches: &mut impl FnMut(&Ty) -> bool) -> Option<&Ty> {
        self.search_at(1, &mut |ty, _| matches(ty))
    }

    fn search_at(&self, depth: usize, matches: &mut impl FnMut(&Ty, usize) -> bool) -> Option<&Ty> {
        if matches(self, depth) {
            return Some(self);
        }
        match self {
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
            | Self::Existential { .. } => None,
            Self::Array(t) | Self::Set(t) | Self::Optional(t) | Self::AssocProj { base: t, .. } => {
                t.search_at(depth + 1, matches)
            }
            Self::Dict(k, v) | Self::Result { ok: k, err: v } => k
                .search_at(depth + 1, matches)
                .or_else(|| v.search_at(depth + 1, matches)),
            Self::Tuple(fields) => fields
                .iter()
                .find_map(|f| f.ty.search_at(depth + 1, matches)),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => args
                .iter()
                .find_map(|arg| arg.search_at(depth + 1, matches)),
            Self::Fn { params, ret, .. } => params
                .iter()
                .chain([ret.as_ref()])
                .find_map(|t| t.search_at(depth + 1, matches)),
        }
    }

    /// Count the expanded type before copying arguments into an alias or
    /// specialization. A parameter is replaced once, even for `f<T>(x: T)`
    /// calling itself with the very same `T`. Count each occurrence separately.
    pub fn fits_expansion(
        &self,
        subst: Option<&HashMap<TypeParamId, Ty>>,
        self_ty: Option<&Ty>,
    ) -> bool {
        let mut count = 0;
        self.search_at(1, &mut |ty, depth| {
            let argument = match ty {
                Self::Param { id, .. } => subst.and_then(|s| s.get(id)),
                Self::SelfTy => self_ty,
                _ => None,
            };
            if let Some(replacement) = argument {
                return replacement
                    .search_at(depth, &mut |_, n| {
                        count += 1;
                        count > MAX_TYPE_COMPONENTS || n > MAX_TYPE_DEPTH
                    })
                    .is_some();
            }
            count += 1;
            count > MAX_TYPE_COMPONENTS || depth > MAX_TYPE_DEPTH
        })
        .is_none()
    }

    /// Returns `true` if this type contains an error anywhere inside.
    pub fn contains_error(&self) -> bool {
        self.find_component(Self::is_error).is_some()
    }

    /// Returns `true` if this type contains an unresolved inference variable.
    pub fn contains_infer(&self) -> bool {
        self.find_component(|t| matches!(t, Self::Infer(_)))
            .is_some()
    }

    /// Returns `true` if this type mentions the trait's Self type.
    pub fn mentions_self(&self) -> bool {
        self.find_component(|t| matches!(t, Self::SelfTy)).is_some()
    }

    /// Returns `true` if this type mentions a generic type parameter.
    pub fn mentions_param(&self) -> bool {
        self.find_component(|t| matches!(t, Self::Param { .. } | Self::SelfTy))
            .is_some()
    }

    /// Returns `true` if this type mentions an associated type projection.
    pub fn mentions_assoc_proj(&self) -> bool {
        self.find_component(|t| matches!(t, Self::AssocProj { .. }))
            .is_some()
    }

    /// Substitutes generic type parameters and optional `Self` type.
    pub fn substitute(&self, subst: &HashMap<TypeParamId, Ty>, self_ty: Option<&Ty>) -> Ty {
        match self {
            Self::SelfTy => self_ty.cloned().unwrap_or(Self::SelfTy),
            Self::Param { id, .. } => subst.get(id).cloned().unwrap_or_else(|| self.clone()),
            _ => self.map_children(|child| child.substitute(subst, self_ty)),
        }
    }

    /// Rebuild this type by transforming each direct child once. The caller
    /// controls recursion, including whether to expand an associated type.
    /// Labels and ownership annotations survive every such transformation.
    pub fn map_children(&self, mut map: impl FnMut(&Ty) -> Ty) -> Ty {
        match self {
            Self::Param { .. }
            | Self::SelfTy
            | Self::Void
            | Self::Never
            | Self::Bool
            | Self::Int(_)
            | Self::Float64
            | Self::String
            | Self::Infer(_)
            | Self::Error
            | Self::Existential { .. } => self.clone(),
            Self::Array(inner) => Self::Array(Box::new(map(inner))),
            Self::Set(inner) => Self::Set(Box::new(map(inner))),
            Self::Optional(inner) => Self::Optional(Box::new(map(inner))),
            Self::Dict(k, v) => Self::Dict(Box::new(map(k)), Box::new(map(v))),
            Self::Result { ok, err } => Self::Result {
                ok: Box::new(map(ok)),
                err: Box::new(map(err)),
            },
            Self::Tuple(fields) => Self::Tuple(
                fields
                    .iter()
                    .map(|f| TupleFieldTy {
                        label: f.label.clone(),
                        ty: map(&f.ty),
                    })
                    .collect(),
            ),
            Self::Struct { args, .. }
            | Self::Class { args, .. }
            | Self::Enum { args, .. }
            | Self::Opaque { args, .. } => self.with_args(args.iter().map(&mut map).collect()),
            Self::AssocProj {
                base,
                trait_def,
                assoc_name,
            } => Self::AssocProj {
                base: Box::new(map(base)),
                trait_def: *trait_def,
                assoc_name: assoc_name.clone(),
            },
            Self::Fn {
                params,
                ret,
                is_send,
            } => Self::Fn {
                params: params.iter().map(&mut map).collect(),
                ret: Box::new(map(ret)),
                is_send: *is_send,
            },
        }
    }

    /// Rebuild this type with `map` applied to every definition it names, at
    /// any depth. `map` meets them in a fixed order, which a caller that
    /// allocates on a miss relies on: the head of a nominal type before its
    /// arguments, the base of a projection before its trait and the traits of
    /// an existential from left to right.
    pub fn map_defs(&self, map: &mut impl FnMut(DefId) -> DefId) -> Ty {
        let head = match self {
            Self::Struct { def, .. }
            | Self::Class { def, .. }
            | Self::Enum { def, .. }
            | Self::Opaque { def, .. } => Some(map(*def)),
            _ => None,
        };
        let mut mapped = self.map_children(|child| child.map_defs(map));
        match &mut mapped {
            Self::Struct { def, .. }
            | Self::Class { def, .. }
            | Self::Enum { def, .. }
            | Self::Opaque { def, .. } => *def = head.unwrap_or(*def),
            Self::AssocProj { trait_def, .. } => *trait_def = map(*trait_def),
            Self::Existential { traits, .. } => {
                for trait_def in traits {
                    *trait_def = map(*trait_def);
                }
            }
            _ => {}
        }
        mapped
    }

    /// Formats this type for a reader, with the names that `names` knows.
    pub fn display_with(&self, names: &impl TypeNames) -> String {
        match self {
            Self::Void => "Void".to_string(),
            Self::Never => "Never".to_string(),
            Self::Bool => "Bool".to_string(),
            Self::Int(k) => k.as_str().to_string(),
            Self::Float64 => "Float64".to_string(),
            Self::String => "String".to_string(),
            Self::Array(inner) => format!("[{}]", inner.display_with(names)),
            Self::Dict(k, v) => {
                format!("[{}: {}]", k.display_with(names), v.display_with(names))
            }
            Self::Set(inner) => format!("Set<{}>", inner.display_with(names)),
            Self::Tuple(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|f| match &f.label {
                        Some(l) => format!("{l}: {}", f.ty.display_with(names)),
                        None => f.ty.display_with(names),
                    })
                    .collect();
                format!("({})", parts.join(", "))
            }
            Self::Optional(inner) => match inner.as_ref() {
                Self::Fn { .. } => format!("({})?", inner.display_with(names)),
                _ => format!("{}?", inner.display_with(names)),
            },
            Self::Result { ok, err } => {
                format!(
                    "Result<{}, {}>",
                    ok.display_with(names),
                    err.display_with(names)
                )
            }
            Self::Struct { def, args }
            | Self::Class { def, args }
            | Self::Enum { def, args }
            | Self::Opaque { def, args } => {
                let base = names.name_of(*def);
                if args.is_empty() {
                    base
                } else {
                    let rendered: Vec<String> =
                        args.iter().map(|a| a.display_with(names)).collect();
                    format!("{base}<{}>", rendered.join(", "))
                }
            }
            Self::Param { name, .. } => name.clone(),
            Self::AssocProj {
                base, assoc_name, ..
            } => format!("{}.{assoc_name}", base.display_with(names)),
            Self::Fn {
                params,
                ret,
                is_send,
            } => {
                let ps: Vec<String> = params.iter().map(|p| p.display_with(names)).collect();
                let r = ret.display_with(names);
                let plain = format!("({}) -> {r}", ps.join(", "));
                if *is_send {
                    format!("({plain}) & Send")
                } else {
                    plain
                }
            }
            Self::Existential { traits, is_send } => {
                let mut parts: Vec<String> = traits.iter().map(|t| names.name_of(*t)).collect();
                if *is_send && !names.implies_send(traits) {
                    parts.push("Send".to_string());
                }
                format!("any {}", parts.join(" & "))
            }
            Self::SelfTy => "Self".to_string(),
            Self::Infer(_) => "_".to_string(),
            Self::Error => "<error>".to_string(),
        }
    }
}

/// What a type needs to know about its declarations to be shown.
pub trait TypeNames {
    fn name_of(&self, def: DefId) -> String;
    /// Whether one of these traits needs `Send`, so `any Clock` says enough.
    fn implies_send(&self, traits: &[DefId]) -> bool;
}

struct Numbers;

impl TypeNames for Numbers {
    fn name_of(&self, def: DefId) -> String {
        def.to_string()
    }

    fn implies_send(&self, _: &[DefId]) -> bool {
        false
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_with(&Numbers))
    }
}
