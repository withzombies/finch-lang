//! Concrete nominal layout definitions and static witness table metadata stored
//! on [`MirModule`](crate::ir::MirModule).

use finch_abi::TypeFlags;
use finch_diagnostics::Span;

use crate::ir::types::{
    ClassId, EnumId, FuncId, MirType, OpaqueId, StructId, TraitId, WitnessTableId,
};

/// Add the flags for a type that is shareable, can be part of a cycle, can
/// reach one and has a `drop` method, in this order.
const fn with_flags(mut bits: u32, [send, cycles, reaches, drops]: [bool; 4]) -> TypeFlags {
    if send {
        bits |= TypeFlags::SHAREABLE.bits();
    }
    if cycles {
        bits |= TypeFlags::CAN_CYCLE.bits();
    }
    if reaches {
        bits |= TypeFlags::REACHES_CYCLE.bits();
    }
    if drops {
        bits |= TypeFlags::HAS_DROP.bits();
    }
    TypeFlags::from_bits(bits)
}

/// Stored field metadata for a `struct` or `class`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDef {
    /// Field name (for pretty-printing and diagnostics).
    pub name: String,
    /// Concrete monomorphized field type.
    pub ty: MirType,
    /// `true` for `var`, `false` for `let`.
    pub is_mutable: bool,
    /// `true` for `weak var` (stored class properties holding optional class references only).
    pub is_weak: bool,
    /// Declaration source span.
    pub span: Span,
}

impl FieldDef {
    const fn new(name: String, ty: MirType, is_mutable: bool, is_weak: bool) -> Self {
        Self {
            name,
            ty,
            is_mutable,
            is_weak,
            span: Span::DUMMY,
        }
    }

    /// Constructs a strong immutable (`let`) field definition.
    pub fn immutable(name: impl Into<String>, ty: MirType) -> Self {
        Self::new(name.into(), ty, false, false)
    }

    /// Constructs a strong mutable (`var`) field definition.
    pub fn mutable(name: impl Into<String>, ty: MirType) -> Self {
        Self::new(name.into(), ty, true, false)
    }

    /// Constructs a `weak var` field definition (class properties only).
    pub fn weak(name: impl Into<String>, ty: MirType) -> Self {
        Self::new(name.into(), ty, true, true)
    }

    /// Attaches a declaration span.
    pub const fn with_span(mut self, span: Span) -> Self {
        self.span = span;
        self
    }
}

/// Concrete monomorphized `struct` layout definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructDef {
    /// Unique ID in [`MirModule::structs`](crate::ir::MirModule::structs).
    pub id: StructId,
    /// Monomorphized display name (e.g. `"ScreenState"`, `"Point"`).
    pub name: String,
    /// Stored fields in declaration order.
    pub fields: Vec<FieldDef>,
    /// Whether this struct conforms to `Send`.
    pub is_send: bool,
    /// Always `false` for value-semantics structs unless explicitly marked.
    pub can_cycle: bool,
    /// `true` if any stored field transitively reaches a cyclic class.
    pub reaches_cycle: bool,
    /// Always `false` for Finch structs (kept for uniform ABI metadata).
    pub has_drop: bool,
    /// Declaration source span.
    pub span: Span,
}

impl StructDef {
    /// Computes [`TypeFlags`] for descriptor emission when boxed (e.g. inside an existential).
    pub const fn type_flags(&self) -> TypeFlags {
        with_flags(
            0,
            [
                self.is_send,
                self.can_cycle,
                self.reaches_cycle,
                self.has_drop,
            ],
        )
    }
}

/// One variant of a concrete monomorphized `enum`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariantDef {
    /// Integer discriminant tag (0-based by default).
    pub tag: u32,
    /// Variant case name (e.g. `"ok"`, `"err"`, `"some"`, `"none"`).
    pub name: String,
    /// Payload field types carried by this variant.
    pub fields: Vec<MirType>,
    /// Declaration source span.
    pub span: Span,
}

impl EnumVariantDef {
    /// Constructs an enum variant definition.
    pub fn new(tag: u32, name: impl Into<String>, fields: Vec<MirType>) -> Self {
        Self {
            tag,
            name: name.into(),
            fields,
            span: Span::DUMMY,
        }
    }
}

/// The tags of the cases of the enums that the compiler itself reads and
/// writes. They follow the order of the declarations in the prelude.
pub const OPT_NONE_TAG: u32 = 0;
pub const OPT_SOME_TAG: u32 = 1;
pub const RES_OK_TAG: u32 = 0;
pub const RES_ERR_TAG: u32 = 1;
pub const ORDER_LESS_TAG: u32 = 0;
pub const ORDER_EQUAL_TAG: u32 = 1;
pub const ORDER_GREATER_TAG: u32 = 2;

/// Whether an enum is the `Optional` or the `Result` of the prelude. Lowering
/// records it by the identity of the declaration, so that a later stage does
/// not judge by the names or the number of the cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnumShape {
    /// `.none` with [`OPT_NONE_TAG`] and `.some(T)` with [`OPT_SOME_TAG`].
    Optional,
    /// `.ok(T)` with [`RES_OK_TAG`] and `.err(E)` with [`RES_ERR_TAG`].
    Result,
    /// Any other enum.
    #[default]
    Other,
}

/// Concrete monomorphized tagged `enum` layout definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDef {
    /// Unique ID in [`MirModule::enums`](crate::ir::MirModule::enums).
    pub id: EnumId,
    /// Monomorphized display name (e.g. `"Optional<Int>"`, `"Result<User, FetchError>"`).
    pub name: String,
    /// Variants ordered by declaration/tag. Empty for `Never`.
    pub variants: Vec<EnumVariantDef>,
    /// Whether this is an `Optional`, a `Result` or another enum.
    pub shape: EnumShape,
    /// Whether all payloads conform to `Send`.
    pub is_send: bool,
    /// Always `false` for value-semantics enums unless explicitly marked.
    pub can_cycle: bool,
    /// `true` if any variant payload can transitively reach a cyclic class.
    pub reaches_cycle: bool,
    /// A small payload field that uses the room between the tag and the other
    /// fields, so that it does not make the enum larger.
    pub beside_tag: Option<usize>,
    /// Always `false` for Finch enums (kept for uniform ABI metadata).
    pub has_drop: bool,
    /// Declaration source span.
    pub span: Span,
}

impl EnumDef {
    /// Looks up a variant by discriminant tag.
    pub fn variant_by_tag(&self, tag: u32) -> Option<&EnumVariantDef> {
        self.variants.iter().find(|v| v.tag == tag)
    }

    /// The one payload of the case with this tag.
    fn payload(&self, tag: u32) -> Option<&MirType> {
        match self.variant_by_tag(tag)?.fields.as_slice() {
            [payload] => Some(payload),
            _ => None,
        }
    }

    /// What `.some` holds, if this is an `Optional`.
    pub fn optional_payload(&self) -> Option<&MirType> {
        let none = self.variant_by_tag(OPT_NONE_TAG)?;
        if self.shape != EnumShape::Optional || self.variants.len() != 2 || !none.fields.is_empty()
        {
            return None;
        }
        self.payload(OPT_SOME_TAG)
    }

    /// What `.ok` and `.err` hold, if this is a `Result`.
    pub fn result_parts(&self) -> Option<(&MirType, &MirType)> {
        if self.shape != EnumShape::Result || self.variants.len() != 2 {
            return None;
        }
        Some((self.payload(RES_OK_TAG)?, self.payload(RES_ERR_TAG)?))
    }

    /// Computes [`TypeFlags`] for descriptor emission.
    pub const fn type_flags(&self) -> TypeFlags {
        with_flags(
            0,
            [
                self.is_send,
                self.can_cycle,
                self.reaches_cycle,
                self.has_drop,
            ],
        )
    }
}

/// Specialization tag distinguishing compiler-known cursor and runtime-backing
/// classes from ordinary user classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassKind {
    /// Ordinary user-defined reference-counted `class`.
    User,
    /// Compiler-owned box containing the native lock and its protected value.
    MutexStorage,
    /// A reference with isolated state accessible only inside a turn.
    Actor,
    /// Direct cursor over a range of integers (`fields`: `[index: T, bound: T, available: Bool]`).
    RangeCursor {
        /// `true` for `ClosedRange` (`...`), `false` for half-open `Range` (`..<`).
        inclusive: bool,
    },
    /// Direct `Array<T>` cursor (`fields`: `[snapshot: Array<T>, index: Int, len: Int]`).
    ArrayCursor {
        /// Element type `T` yielded by the cursor.
        elem_ty: MirType,
    },
    /// Grapheme or UTF-8 byte traversal over a retained string snapshot.
    /// Both store a byte offset and a byte length.
    StringCursor,
    /// Compiler-owned closure environment or shared mutable capture cell.
    ClosureEnv,
    /// Shared lazy first-read `par let` join slot.
    JoinSlot {
        /// Resolved value type `T`.
        value_ty: MirType,
    },
}

/// Concrete monomorphized reference-counted `class` layout definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDef {
    /// Unique ID in [`MirModule::classes`](crate::ir::MirModule::classes).
    pub id: ClassId,
    /// Monomorphized display name (e.g. `"Node"`, `"Token"`, `"ArrayCursor<Int>"`).
    pub name: String,
    /// Stored fields in declaration order.
    pub fields: Vec<FieldDef>,
    /// `true` if this class implements `Drop`.
    pub has_drop: bool,
    /// Optional compiled `Drop.drop` hook function ID.
    pub drop_fn: Option<FuncId>,
    /// `true` if instances of this class can directly participate in strong cycles.
    pub can_cycle: bool,
    /// `true` if instances of this class can transitively reach a strong cycle.
    pub reaches_cycle: bool,
    /// True for actor handles and classes whose stored state is safe to share.
    pub is_send: bool,
    /// Compiler-recognized class specialization (e.g. `RangeCursor`, `ArrayCursor`).
    pub kind: ClassKind,
    /// Declaration source span.
    pub span: Span,
}

impl ClassDef {
    /// Is this a `let` field that only the construction of the object writes?
    /// The runtime changes its own kinds of objects as it likes.
    pub(crate) fn is_fixed(&self, field: usize) -> bool {
        matches!(
            self.kind,
            ClassKind::User | ClassKind::Actor | ClassKind::ClosureEnv
        ) && self
            .fields
            .get(field)
            .is_some_and(|field| !field.is_mutable && !field.is_weak)
    }

    /// Computes [`TypeFlags`] for runtime `TypeDesc` emission.
    pub const fn type_flags(&self) -> TypeFlags {
        let mut bits = TypeFlags::IS_CLASS.bits();
        if matches!(self.kind, ClassKind::Actor) {
            bits |= TypeFlags::IS_ACTOR.bits() | TypeFlags::SHAREABLE.bits();
        }
        if matches!(self.kind, ClassKind::MutexStorage) {
            bits |= TypeFlags::IS_MUTEX.bits();
        }
        with_flags(
            bits,
            [
                self.is_send,
                self.can_cycle,
                self.reaches_cycle,
                self.has_drop,
            ],
        )
    }
}

/// Opaque runtime or FFI handle metadata (e.g. `Scope`, `Mutex`, `Socket`, `Channel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpaqueDef {
    /// Unique ID in [`MirModule::opaques`](crate::ir::MirModule::opaques).
    pub id: OpaqueId,
    /// Display name (e.g. `"Channel<Node>"`, `"Mutex<Int>"`, `"Scope"`).
    pub name: String,
    /// Whether this handle participates in ARC retain/release.
    pub needs_arc: bool,
    /// Imported descriptor for a Rust box held inside a Finch ARC object.
    pub rust_descriptor: Option<String>,
    /// Single-owner storage, independently of task shareability.
    pub is_storage: bool,
    /// Whether this handle conforms to `Send`.
    pub is_send: bool,
    /// Whether this handle can directly participate in a strong cycle.
    pub can_cycle: bool,
    /// Whether this handle can transitively reach a strong cycle.
    pub reaches_cycle: bool,
    /// Whether final release invokes a custom drop/cleanup hook.
    pub has_drop: bool,
}

/// Static trait witness table descriptor emitted into read-only data by codegen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessTableDef {
    /// Unique ID in [`MirModule::witness_tables`](crate::ir::MirModule::witness_tables).
    pub id: WitnessTableId,
    /// Deterministic symbol name (e.g. `"witness$Point$Display"`).
    pub name: String,
    /// Ordered trait bounds. Each contributes its methods in declaration order.
    pub traits: Vec<TraitId>,
    /// Concrete boxed type implementing the trait.
    pub concrete_ty: MirType,
    /// Method function IDs ordered by trait method slot.
    pub methods: Vec<FuncId>,
    /// Runtime descriptor flags for the boxed concrete type.
    pub type_flags: TypeFlags,
}
