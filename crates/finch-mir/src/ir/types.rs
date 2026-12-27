//! Core MIR identifiers and concrete monomorphized types (`MirType`).
//!
//! Every nominal type (`Struct`, `Enum`, `Class`, `OpaqueHandle`) is referenced
//! by an index ID stored in [`MirModule`](crate::ir::MirModule). Ownership and
//! concurrency queries (`needs_arc`, `is_send`, `reaches_cycle`, `can_cycle`)
//! resolve nominal definitions through the module and handle recursive type
//! graphs safely.

use core::fmt;
use std::collections::HashSet;

use crate::ir::layout::FieldDef;
use crate::ir::module::MirModule;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub u32);

        impl $name {
            /// Creates a typed ID from a raw `u32` index.
            pub const fn new(raw: u32) -> Self {
                Self(raw)
            }

            /// Returns the underlying `u32` index.
            pub const fn raw(self) -> u32 {
                self.0
            }

            /// Returns the index as `usize` for slice indexing.
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
    };
}

define_id!(
    /// Index of a concrete struct layout in [`MirModule::structs`].
    StructId,
    "struct#"
);
define_id!(
    /// Index of a concrete enum layout in [`MirModule::enums`].
    EnumId,
    "enum#"
);
define_id!(
    /// Index of a concrete class layout in [`MirModule::classes`].
    ClassId,
    "class#"
);
define_id!(
    /// Stable ID of a Finch trait protocol.
    TraitId,
    "trait#"
);
define_id!(
    /// Index of an opaque runtime/FFI handle type in [`MirModule::opaques`].
    OpaqueId,
    "opaque#"
);
define_id!(
    /// Index of a function in [`MirModule::functions`].
    FuncId,
    "fn#"
);
define_id!(
    /// Index of a static trait witness table in [`MirModule::witness_tables`].
    WitnessTableId,
    "witness#"
);
define_id!(
    /// Index of a local slot in [`MirFunction::locals`](crate::ir::MirFunction::locals).
    ///
    /// `_0` is always reserved for the function's return slot; `_1..` are
    /// parameters followed by user and temporary locals.
    LocalId,
    "_"
);
define_id!(
    /// Index of a basic block in [`MirFunction::blocks`](crate::ir::MirFunction::blocks).
    ///
    /// `bb0` is always the function entry block.
    BlockId,
    "bb"
);
define_id!(
    /// Index of a lexical/cleanup scope in [`MirFunction::scopes`](crate::ir::MirFunction::scopes).
    ScopeId,
    "scope#"
);
define_id!(
    /// Index of a `scoped` exit action obligation in
    /// [`MirFunction::exit_actions`](crate::ir::MirFunction::exit_actions).
    ExitActionId,
    "exit#"
);

impl LocalId {
    /// Reserved local ID `_0` for a function's return slot.
    pub const RETURN_PLACE: Self = Self(0);
}

impl BlockId {
    /// Reserved basic block ID `bb0` for a function's entry block.
    pub const ENTRY: Self = Self(0);
}

impl ScopeId {
    /// Reserved scope ID `scope#0` for a function's root lexical scope.
    pub const ROOT: Self = Self(0);
}

/// Calling convention carried by a closure through copies, storage and calls.
/// This is MIR metadata. The native closure remains a pair of pointers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ClosureAbi {
    /// The entry returns its value directly or through a hidden result pointer.
    Direct,
    /// The first argument is an outcome record, followed by the environment.
    /// Source closures use `None`. Explicitly fallible MIR also describes
    /// the error payload so that the caller reserves space for either result.
    Outcome(Option<Box<MirType>>),
}

impl ClosureAbi {
    /// Check the hidden argument and error payload against the entry function.
    pub fn matches_entry(&self, entry: &crate::ir::MirFunction) -> bool {
        let outcome = entry.is_cancellable || entry.error_ty.is_some();
        match self {
            Self::Direct => !outcome,
            Self::Outcome(error) => outcome && entry.error_ty.as_ref() == error.as_deref(),
        }
    }
}

/// Concrete monomorphized MIR type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MirType {
    /// Unit type `Void` (`()`).
    Void,
    /// Boolean (`Bool`), canonical `0` or `1`.
    Bool,
    /// Fixed-width signed or unsigned integer (`Int` = 64-bit signed, etc.).
    Int {
        /// Bit width (8, 16, 32, or 64).
        bits: u8,
        /// `true` for signed (`Int8..Int64`), `false` for unsigned (`UInt8..UInt64`).
        signed: bool,
    },
    /// 64-bit IEEE-754 floating-point number (`Float64`).
    Float64,
    /// Copy-on-Write UTF-8 string handle (`String`).
    String,
    /// Copy-on-Write array handle (`Array<T>`).
    Array(Box<MirType>),
    /// Copy-on-Write hash map handle (`Dictionary<K, V>`).
    Dict(Box<MirType>, Box<MirType>),
    /// Copy-on-Write hash set handle (`Set<T>`).
    Set(Box<MirType>),
    /// Lazy/concurrent pull-based stream handle (`Stream<T>`).
    Stream(Box<MirType>),
    /// Fixed-arity heterogeneous tuple `(T0, T1, ...)`.
    Tuple(Vec<MirType>),
    /// Concrete monomorphized value-semantics `struct`.
    Struct(StructId),
    /// Concrete monomorphized tagged `enum` (including `Optional<T>`, `Result<T, E>`, `Never`).
    Enum(EnumId),
    /// Concrete monomorphized reference-counted `class`.
    Class(ClassId),
    /// Non-capturing function pointer.
    FnPtr {
        /// Parameter types.
        params: Vec<MirType>,
        /// Return type.
        ret: Box<MirType>,
    },
    /// Capturing closure `{ fn_ptr, env_ptr }`.
    Closure {
        /// The entry's calling convention, independent of the caller's own ABI.
        abi: ClosureAbi,
        /// Parameter types.
        params: Vec<MirType>,
        /// Return type.
        ret: Box<MirType>,
        /// Whether several tasks may hold and call the closure.
        is_send: bool,
    },
    /// Boxed existential `{ payload_ptr, witness_table_ptr }` (`any Trait`).
    Existential {
        /// Trait protocols carried by this existential.
        traits: Vec<TraitId>,
        /// Whether `& Send` is part of the existential bound.
        is_send: bool,
    },
    /// Opaque runtime or FFI handle (e.g. `Scope`, `Mutex`, `Socket`, `File`, `Channel`).
    OpaqueHandle(OpaqueId),
    /// Compiler-internal raw pointer (e.g. runtime task/scope/outcome pointer).
    /// Never exposed directly to safe Finch code.
    RawPtr,
}

/// The types that end with their owner. A weak field owns nothing.
fn strong_fields(fields: &[FieldDef]) -> impl Iterator<Item = &MirType> {
    fields.iter().filter(|f| !f.is_weak).map(|f| &f.ty)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArcQuery {
    /// Does the value own a counted reference?
    Managed,
    /// Can a weak reference see the value end?
    ObservableRelease,
    /// Can the last release run a `drop` method? Every handle counts here,
    /// even one without a hook. See the open question in `contains_claim`.
    RunsMethod,
}

impl MirType {
    /// Primary Finch signed integer (`Int` = 64-bit signed).
    pub const fn i64() -> Self {
        Self::Int {
            bits: 64,
            signed: true,
        }
    }

    /// Primary Finch unsigned integer (`UInt` = 64-bit unsigned).
    pub const fn u64() -> Self {
        Self::Int {
            bits: 64,
            signed: false,
        }
    }

    /// 32-bit signed integer (`Int32`).
    pub const fn i32() -> Self {
        Self::Int {
            bits: 32,
            signed: true,
        }
    }

    /// 32-bit unsigned integer (`UInt32`).
    pub const fn u32() -> Self {
        Self::Int {
            bits: 32,
            signed: false,
        }
    }

    /// 16-bit signed integer (`Int16`).
    pub const fn i16() -> Self {
        Self::Int {
            bits: 16,
            signed: true,
        }
    }

    /// 16-bit unsigned integer (`UInt16`).
    pub const fn u16() -> Self {
        Self::Int {
            bits: 16,
            signed: false,
        }
    }

    /// 8-bit signed integer (`Int8`).
    pub const fn i8() -> Self {
        Self::Int {
            bits: 8,
            signed: true,
        }
    }

    /// 8-bit unsigned integer (`UInt8`).
    pub const fn u8() -> Self {
        Self::Int {
            bits: 8,
            signed: false,
        }
    }

    /// Constructs `Array(Box::new(elem))`.
    pub fn array(elem: MirType) -> Self {
        Self::Array(Box::new(elem))
    }

    /// Constructs `Dict(Box::new(key), Box::new(val))`.
    pub fn dict(key: MirType, val: MirType) -> Self {
        Self::Dict(Box::new(key), Box::new(val))
    }

    /// Constructs `Set(Box::new(elem))`.
    pub fn set(elem: MirType) -> Self {
        Self::Set(Box::new(elem))
    }

    /// Constructs `Stream(Box::new(elem))`.
    pub fn stream(elem: MirType) -> Self {
        Self::Stream(Box::new(elem))
    }

    /// Plain values with no address, identity or cleanup obligation.
    /// Several managed handles also use scalar machine registers.
    pub const fn is_plain_scalar(&self) -> bool {
        matches!(
            self,
            Self::Bool
                | Self::Int {
                    bits: 8 | 16 | 32 | 64,
                    ..
                }
                | Self::Float64
        )
    }

    /// Returns `true` if values of this type own one or more ARC heap claims
    /// that must be retained on copy and released on overwrite/scope exit.
    pub fn needs_arc(&self, module: &MirModule) -> bool {
        self.contains_claim(module, ArcQuery::Managed, &mut HashSet::new())
    }

    /// Whether the last release can run a `drop` method of the program or of
    /// the library. An object without one ends unseen, except by a weak
    /// reference. A closure, trait object, stream or handle can hide any type.
    pub(crate) fn release_runs_a_method(&self, module: &MirModule) -> bool {
        self.contains_claim(module, ArcQuery::RunsMethod, &mut HashSet::new())
    }

    /// A weak observer can see the end of a class lifetime even without
    /// `Drop`. An aggregate owns its elements. A closure, trait object or
    /// stream can hide such an owner. Plain string and number buffers have
    /// no such observer and remain eligible for last-use moves.
    pub(crate) fn release_is_observable(&self, module: &MirModule) -> bool {
        self.contains_claim(module, ArcQuery::ObservableRelease, &mut HashSet::new())
    }

    /// One walk answers every [`ArcQuery`]. `seen` holds the declared types
    /// that the walk has entered, so a type that contains itself ends it.
    fn contains_claim<'a>(
        &'a self,
        module: &'a MirModule,
        query: ArcQuery,
        seen: &mut HashSet<&'a Self>,
    ) -> bool {
        let runs_method = query == ArcQuery::RunsMethod;
        match self {
            Self::Void
            | Self::Bool
            | Self::Int { .. }
            | Self::Float64
            | Self::FnPtr { .. }
            | Self::RawPtr => false,
            Self::Closure { .. } | Self::Existential { .. } | Self::Stream(_) => true,
            // An object without `drop` ends unseen and then releases its fields.
            Self::Class(id) => {
                !runs_method
                    || seen.insert(self)
                        && module.class_def(*id).is_none_or(|def| {
                            def.has_drop
                                || strong_fields(&def.fields)
                                    .any(|ty| ty.contains_claim(module, query, seen))
                        })
            }
            Self::String => query == ArcQuery::Managed,
            Self::Array(elem) | Self::Set(elem) => {
                query == ArcQuery::Managed || elem.contains_claim(module, query, seen)
            }
            Self::Dict(key, value) => {
                query == ArcQuery::Managed
                    || key.contains_claim(module, query, seen)
                    || value.contains_claim(module, query, seen)
            }
            // Open question: for a handle without a hook, such as
            // `Semaphore`, `ObservableRelease` says no and `RunsMethod` says
            // yes. Each keeps the answer it had before the two walks became
            // one. Which answer the language wants is undecided, and it
            // changes which collection updates happen in place.
            Self::OpaqueHandle(id) => module.opaque_def(*id).is_none_or(|def| match query {
                ArcQuery::Managed => def.needs_arc,
                ArcQuery::ObservableRelease => def.has_drop,
                ArcQuery::RunsMethod => true,
            }),
            Self::Tuple(elems) => elems
                .iter()
                .any(|ty| ty.contains_claim(module, query, seen)),
            // Only the question about methods assumes the worst of a
            // declaration that the module does not have.
            Self::Struct(id) => {
                seen.insert(self)
                    && module.struct_def(*id).map_or(runs_method, |def| {
                        strong_fields(&def.fields).any(|ty| ty.contains_claim(module, query, seen))
                    })
            }
            Self::Enum(id) => {
                seen.insert(self)
                    && module.enum_def(*id).map_or(runs_method, |def| {
                        def.variants
                            .iter()
                            .flat_map(|v| &v.fields)
                            .any(|ty| ty.contains_claim(module, query, seen))
                    })
            }
        }
    }

    /// Returns `true` for a closure of any signature.
    pub fn is_closure(&self) -> bool {
        matches!(self, Self::Closure { .. })
    }

    /// The same closure type without its `& Send` promise.
    #[must_use]
    pub fn without_send(mut self) -> Self {
        if let Self::Closure { is_send, .. } = &mut self {
            *is_send = false;
        }
        self
    }

    /// Returns `true` if values of this type conform to `Send` and may be
    /// safely shared across tasks.
    pub fn is_send(&self, module: &MirModule) -> bool {
        match self {
            Self::Void
            | Self::Bool
            | Self::Int { .. }
            | Self::Float64
            | Self::String
            | Self::FnPtr { .. } => true,
            Self::RawPtr => false,
            Self::Array(elem) | Self::Set(elem) | Self::Stream(elem) => elem.is_send(module),
            Self::Dict(k, v) => k.is_send(module) && v.is_send(module),
            Self::Tuple(elems) => elems.iter().all(|e| e.is_send(module)),
            Self::Struct(id) => module.struct_def(*id).is_some_and(|def| def.is_send),
            Self::Enum(id) => module.enum_def(*id).is_some_and(|def| def.is_send),
            Self::Class(id) => module.class_def(*id).is_some_and(|def| def.is_send),
            Self::Closure { is_send, .. } | Self::Existential { is_send, .. } => *is_send,
            Self::OpaqueHandle(id) => module.opaque_def(*id).is_some_and(|def| def.is_send),
        }
    }

    /// Returns `true` if values of this type can directly participate in a
    /// strong reference cycle (i.e. a cyclic `class`).
    pub fn can_cycle(&self, module: &MirModule) -> bool {
        match self {
            Self::Class(id) => module.class_def(*id).is_some_and(|def| def.can_cycle),
            Self::Struct(id) => module.struct_def(*id).is_some_and(|def| def.can_cycle),
            Self::Enum(id) => module.enum_def(*id).is_some_and(|def| def.can_cycle),
            Self::OpaqueHandle(id) => module.opaque_def(*id).is_some_and(|def| def.can_cycle),
            _ => false,
        }
    }

    /// Returns `true` if values of this type can transitively reach a cyclic
    /// heap object (requiring cyclic `RcDec` / `FlushSuspects` before handoff).
    pub fn reaches_cycle(&self, module: &MirModule) -> bool {
        match self {
            Self::Void
            | Self::Bool
            | Self::Int { .. }
            | Self::Float64
            | Self::String
            | Self::FnPtr { .. }
            | Self::RawPtr
            | Self::Stream(_) => false,
            Self::Array(elem) | Self::Set(elem) => elem.reaches_cycle(module),
            Self::Dict(k, v) => k.reaches_cycle(module) || v.reaches_cycle(module),
            Self::Tuple(elems) => elems.iter().any(|e| e.reaches_cycle(module)),
            Self::Struct(id) => module.struct_def(*id).is_some_and(|def| def.reaches_cycle),
            Self::Enum(id) => module.enum_def(*id).is_some_and(|def| def.reaches_cycle),
            Self::Class(id) => module
                .class_def(*id)
                .is_some_and(|def| def.reaches_cycle || def.can_cycle),
            // Existentials and closures may capture or box cyclic classes unless
            // proven acyclic by specialization.
            Self::Closure { .. } | Self::Existential { .. } => true,
            Self::OpaqueHandle(id) => module
                .opaque_def(*id)
                .is_some_and(|def| def.reaches_cycle || def.can_cycle),
        }
    }

    /// Returns `true` if values of this type contain shareable ARC leaf claims
    /// that require `MakeSharedLeaves` when transferred exclusively via `sending`.
    ///
    /// Pure byte buffers (`String`, `Array<Int>`, etc.) with no nested ARC
    /// references can stay in local count mode on exclusive transfer
    /// (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`; historical design archive: `book/handoff.md#site-selection-in-mir`).
    pub fn has_shareable_leaves(&self, module: &MirModule) -> bool {
        match self {
            Self::Void
            | Self::Bool
            | Self::Int { .. }
            | Self::Float64
            | Self::String
            | Self::FnPtr { .. }
            | Self::RawPtr
            | Self::Stream(_) => false,
            Self::Array(elem) | Self::Set(elem) => elem.needs_arc(module),
            Self::Dict(k, v) => k.needs_arc(module) || v.needs_arc(module),
            Self::Tuple(elems) => elems.iter().any(|e| e.needs_arc(module)),
            Self::Struct(id) => module.struct_def(*id).is_some_and(|def| {
                def.fields
                    .iter()
                    .any(|f| !f.is_weak && f.ty.needs_arc(module))
            }),
            Self::Enum(id) => module.enum_def(*id).is_some_and(|def| {
                def.variants
                    .iter()
                    .any(|v| v.fields.iter().any(|ty| ty.needs_arc(module)))
            }),
            Self::Class(id) => module.class_def(*id).is_some_and(|def| {
                def.fields
                    .iter()
                    .any(|f| !f.is_weak && f.ty.needs_arc(module))
            }),
            Self::Closure { .. } | Self::Existential { .. } => true,
            Self::OpaqueHandle(id) => module.opaque_def(*id).is_some_and(|def| def.needs_arc),
        }
    }

    /// Returns `true` if this type is `MirType::Void`.
    pub const fn is_void(&self) -> bool {
        matches!(self, Self::Void)
    }
}

impl MirType {
    /// A storage handle can be pinned for a scoped borrow, but cannot be
    /// copied into an independent owner.
    pub fn is_storage(&self, module: &crate::ir::MirModule) -> bool {
        match self {
            Self::Class(id) => module
                .class_def(*id)
                .is_some_and(|d| matches!(d.kind, crate::ir::ClassKind::MutexStorage)),
            Self::OpaqueHandle(id) => module.opaque_def(*id).is_some_and(|d| d.is_storage),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use finch_diagnostics::Span;

    use super::MirType;
    use crate::ir::{ClassKind, FieldDef, MirModule};

    /// The three questions about a release differ for an object without
    /// `drop`, for a handle without a hook and for a string.
    #[test]
    fn one_walk_keeps_the_three_answers_apart() {
        let mut m = MirModule::new("release");
        let class = |m: &mut MirModule, name, fields, has_drop| {
            let kind = ClassKind::User;
            m.add_class(
                name,
                fields,
                has_drop,
                false,
                false,
                false,
                kind,
                Span::DUMMY,
            )
        };
        let plain = MirType::Class(class(&mut m, "Plain", vec![], false));
        let hooked = MirType::Class(class(&mut m, "Hooked", vec![], true));
        let inner = vec![FieldDef::immutable("inner", hooked.clone())];
        let owner = MirType::Class(class(&mut m, "Owner", inner, false));
        let mut weak = FieldDef::immutable("inner", hooked.clone());
        weak.is_weak = true;
        let watcher = MirType::Class(class(&mut m, "Watcher", vec![weak], false));
        // An object that holds itself ends the walk.
        let ring_id = class(&mut m, "Ring", vec![], false);
        let ring = MirType::Class(ring_id);
        m.classes[ring_id.index()]
            .fields
            .push(FieldDef::immutable("next", ring.clone()));
        let semaphore =
            MirType::OpaqueHandle(m.add_opaque("Semaphore", true, true, false, false, false));
        let scope = MirType::OpaqueHandle(m.add_opaque("Scope", false, false, false, false, false));
        let file = MirType::OpaqueHandle(m.add_opaque("File", true, false, false, false, true));

        // (type, counted, a weak reference sees the end, the end runs a method)
        let cases = [
            (MirType::i64(), false, false, false),
            (MirType::String, true, false, false),
            (MirType::array(MirType::i64()), true, false, false),
            (plain.clone(), true, true, false),
            (MirType::array(plain), true, true, false),
            (hooked.clone(), true, true, true),
            (owner, true, true, true),
            (watcher, true, true, false),
            (ring, true, true, false),
            (
                MirType::Tuple(vec![MirType::i64(), hooked]),
                true,
                true,
                true,
            ),
            (semaphore, true, false, true),
            (scope, false, false, true),
            (file, true, true, true),
            (MirType::stream(MirType::i64()), true, true, true),
        ];
        for (ty, counted, observable, runs_method) in cases {
            assert_eq!(ty.needs_arc(&m), counted, "counted: {ty:?}");
            assert_eq!(
                ty.release_is_observable(&m),
                observable,
                "observable: {ty:?}"
            );
            assert_eq!(ty.release_runs_a_method(&m), runs_method, "method: {ty:?}");
        }
    }
}
