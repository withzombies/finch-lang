//! MIR storage places, projections, compile-time constants, and flat operands.

use crate::ir::types::{FuncId, LocalId, MirType};

/// A single access projection step from a base [`Place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Projection {
    /// Field `i` of a `Struct` or `Tuple` value.
    Field(usize),
    /// Stored property `i` of a reference-counted `Class` object.
    ClassField(usize),
    /// Payload field `field` of an `Enum` variant with active discriminant `tag`.
    VariantPayload {
        /// Active discriminant tag proven by a dominating `SwitchInt`.
        tag: u32,
        /// Payload field index within that variant.
        field: usize,
    },
    /// Bounds-checked element indexing into an `Array` using `LocalId` index.
    Index(LocalId),
}

/// A typed memory/slot location rooted at a function local (`_N`).
///
/// Places describe compiler-internal access paths; Finch exposes no general
/// `AddrOf(Local)` that user code can retain across suspension (historical design archive: `book/mir.md`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Place {
    /// Base local slot.
    pub local: LocalId,
    /// Zero or more nested projections applied left-to-right.
    pub projections: Vec<Projection>,
}

impl Place {
    /// Creates a place referring directly to a local slot with no projections.
    pub const fn local(local: LocalId) -> Self {
        Self {
            local,
            projections: Vec::new(),
        }
    }

    /// A terminal subscript invokes `rt_array_get` and acquires an owned copy.
    /// A write invokes `rt_array_set`, which borrows and retains its input.
    pub fn is_array_element(&self) -> bool {
        matches!(self.projections.last(), Some(Projection::Index(_)))
    }

    /// Every local that a read of this place reads: the base, then the index
    /// of each array element on the way.
    pub fn locals(&self) -> impl Iterator<Item = LocalId> + '_ {
        let indices = self.projections.iter().filter_map(|step| match step {
            Projection::Index(index) => Some(*index),
            _ => None,
        });
        std::iter::once(self.local).chain(indices)
    }

    /// The local, if this place is all of it.
    pub fn whole(&self) -> Option<LocalId> {
        self.is_local().then_some(self.local)
    }

    /// Returns `true` if this place has no projections (refers to the whole local).
    pub fn is_local(&self) -> bool {
        self.projections.is_empty()
    }

    /// Is this a local or a part that the local holds itself? A path through
    /// an object, an enum case or an array element is not.
    pub fn is_inline(&self) -> bool {
        self.projections
            .iter()
            .all(|step| matches!(step, Projection::Field(_)))
    }

    /// Whether the local itself holds this place, also as the payload of a case.
    pub fn is_held(&self) -> bool {
        self.projections.iter().all(|step| {
            matches!(
                step,
                Projection::Field(_) | Projection::VariantPayload { .. }
            )
        })
    }

    /// The part of the local up to the first step that leaves it. Reading this
    /// place reads that part.
    pub fn inline_part(&self) -> Self {
        let steps = self.projections.iter();
        let inside = steps.take_while(|step| matches!(step, Projection::Field(_)));
        Self {
            local: self.local,
            projections: inside.copied().collect(),
        }
    }

    /// The part up to the first element of an array, or all of it.
    pub fn before_element(&self) -> Self {
        let steps = self.projections.iter();
        let around = steps.take_while(|step| !matches!(step, Projection::Index(_)));
        Self {
            local: self.local,
            projections: around.copied().collect(),
        }
    }

    /// Whether an object holds this place. Others can have the object too.
    pub fn is_in_object(&self) -> bool {
        let crosses = |step: &Projection| matches!(step, Projection::ClassField(_));
        self.projections.iter().any(crosses)
    }

    /// Appends a `Struct` / `Tuple` field projection.
    pub fn field(mut self, index: usize) -> Self {
        self.projections.push(Projection::Field(index));
        self
    }

    /// Appends a `Class` stored property projection.
    pub fn class_field(mut self, index: usize) -> Self {
        self.projections.push(Projection::ClassField(index));
        self
    }

    /// Appends an `Enum` variant payload projection.
    pub fn variant_payload(mut self, tag: u32, field: usize) -> Self {
        self.projections
            .push(Projection::VariantPayload { tag, field });
        self
    }

    /// Appends an `Array` index projection.
    pub fn index(mut self, idx: LocalId) -> Self {
        self.projections.push(Projection::Index(idx));
        self
    }

    /// Returns `true` if `self` is a strict prefix of `other` (i.e. `other` is
    /// a sub-place inside `self`), or equal to `other`.
    pub fn is_prefix_of(&self, other: &Place) -> bool {
        self.local == other.local
            && self.projections.len() <= other.projections.len()
            && self.projections == other.projections[..self.projections.len()]
    }

    /// Returns the immediate parent place if `self` has at least one projection.
    pub fn parent(&self) -> Option<Place> {
        if self.projections.is_empty() {
            return None;
        }
        Some(Place {
            local: self.local,
            projections: self.projections[..self.projections.len() - 1].to_vec(),
        })
    }
}

impl From<LocalId> for Place {
    fn from(local: LocalId) -> Self {
        Self::local(local)
    }
}

/// Compile-time constant literal value in MIR.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MirConst {
    /// Unit constant `()`.
    Void,
    /// Boolean constant.
    Bool(bool),
    /// Fixed-width integer constant.
    Int {
        /// Numeric value.
        value: i128,
        /// Bit width (8, 16, 32, or 64).
        bits: u8,
        /// `true` for signed, `false` for unsigned.
        signed: bool,
    },
    /// 64-bit IEEE-754 float stored by canonical raw bit pattern (`f64::to_bits`).
    Float64(u64),
    /// UTF-8 string literal.
    String(String),
    /// A list or dictionary that the program makes once, by the function that
    /// makes it. Nobody counts it. Read it only after [`Self::IsMade`] was true
    /// or after calling that function.
    Made(FuncId, MirType),
    /// Whether the constant that this function makes exists.
    IsMade(FuncId),
    /// Whether everything between the branches of this function that ask with
    /// this number is quiet, see `lower_hir::handed`. Only the finished module
    /// can tell, so `passes::quiet` replaces the branches.
    IsQuiet(u32),
    /// Null raw pointer / empty handle sentinel.
    NullPtr,
    /// Address of a direct MIR function.
    FnPtr(FuncId),
    /// Where packed files stand in the program's list of them, by the name that the
    /// linker knows. Codegen writes the list and picks the number, and the runtime
    /// checks it. See `finch_abi::packed`.
    PackedIndex(String),
    /// Empty CoW buffer sentinel (null handle for empty `String`/`Array`/`Dict`/`Set`).
    EmptyBuffer(MirType),
}

impl MirConst {
    /// Creates a 64-bit signed `Int` constant.
    pub const fn i64(value: i64) -> Self {
        Self::Int {
            value: value as i128,
            bits: 64,
            signed: true,
        }
    }

    /// Creates a 64-bit unsigned `UInt` constant.
    pub const fn u64(value: u64) -> Self {
        Self::Int {
            value: value as i128,
            bits: 64,
            signed: false,
        }
    }

    /// Creates a `Float64` constant from an `f64`.
    pub fn float64(value: f64) -> Self {
        Self::Float64(value.to_bits())
    }

    /// Returns the concrete [`MirType`] of this constant.
    pub fn ty(&self) -> MirType {
        match self {
            Self::Void => MirType::Void,
            Self::Bool(_) | Self::IsMade(_) | Self::IsQuiet(_) => MirType::Bool,
            Self::Int { bits, signed, .. } => MirType::Int {
                bits: *bits,
                signed: *signed,
            },
            Self::Float64(_) => MirType::Float64,
            Self::String(_) => MirType::String,
            Self::NullPtr => MirType::RawPtr,
            Self::FnPtr(_) => MirType::RawPtr,
            Self::PackedIndex(_) => MirType::Int {
                bits: 64,
                signed: true,
            },
            Self::EmptyBuffer(ty) | Self::Made(_, ty) => ty.clone(),
        }
    }
}

/// Flat MIR operand.
///
/// In unelaborated MIR, `Copy(place)` implies copying bits and retaining any
/// owned ARC claims. In elaborated MIR (after `arc_elaborate`), `Copy(place)`
/// copies bits while adjacent `RcInc` statements supply additional claims
/// (historical design archive: `book/mir.md#pass-order-and-a-worked-example`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Operand {
    /// Compile-time constant value.
    Const(MirConst),
    /// Copy bits from a place without invalidating the source slot.
    Copy(Place),
    /// Move ownership out of a place, marking the source slot moved/uninitialized.
    Move(Place),
}

impl Operand {
    /// The null pointer. As a task argument it selects the running task, and
    /// codegen replaces it with the descriptor that a collection call needs.
    pub const NULL: Self = Self::Const(MirConst::NullPtr);

    /// The value in the result slot of a call, which a call for `Void` lacks.
    pub fn result(slot: Option<LocalId>) -> Self {
        slot.map_or_else(Self::const_void, Self::move_local)
    }

    /// Creates a `Void` constant operand.
    pub const fn const_void() -> Self {
        Self::Const(MirConst::Void)
    }

    /// Creates a `Bool` constant operand.
    pub const fn const_bool(value: bool) -> Self {
        Self::Const(MirConst::Bool(value))
    }

    /// Creates a 64-bit signed `Int` constant operand.
    pub const fn const_i64(value: i64) -> Self {
        Self::Const(MirConst::i64(value))
    }

    /// Creates a 64-bit unsigned constant operand.
    pub const fn const_u64(value: u64) -> Self {
        Self::Const(MirConst::u64(value))
    }

    /// Creates a `String` literal constant operand.
    pub fn const_str(value: impl Into<String>) -> Self {
        Self::Const(MirConst::String(value.into()))
    }

    /// Creates the empty value of a string or collection type.
    pub const fn empty(ty: MirType) -> Self {
        Self::Const(MirConst::EmptyBuffer(ty))
    }

    /// Creates a `Copy` operand for a whole local.
    pub const fn copy_local(local: LocalId) -> Self {
        Self::Copy(Place::local(local))
    }

    /// Creates a `Move` operand for a whole local.
    pub const fn move_local(local: LocalId) -> Self {
        Self::Move(Place::local(local))
    }

    /// Copies one field of a tuple or struct.
    pub fn field(value: LocalId, index: usize) -> Self {
        Self::Copy(Place::local(value).field(index))
    }

    /// Copies the only payload of an enum case.
    pub fn payload(value: LocalId, tag: u32) -> Self {
        Self::Copy(Place::local(value).variant_payload(tag, 0))
    }

    /// Returns the referenced [`Place`] if this operand is `Copy` or `Move`.
    pub fn place(&self) -> Option<&Place> {
        match self {
            Self::Const(_) => None,
            Self::Copy(p) | Self::Move(p) => Some(p),
        }
    }

    /// The local that this operand empties.
    pub fn moved(&self) -> Option<LocalId> {
        match self {
            Self::Move(place) => place.whole(),
            Self::Const(_) | Self::Copy(_) => None,
        }
    }

    /// Returns a mutable reference to the [`Place`] if this operand is `Copy` or `Move`.
    pub fn place_mut(&mut self) -> Option<&mut Place> {
        match self {
            Self::Const(_) => None,
            Self::Copy(p) | Self::Move(p) => Some(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FuncId, MirConst, MirType};

    /// A new constant does not compile here before somebody decides what it is.
    fn is_address(constant: &MirConst) -> bool {
        match constant {
            MirConst::String(_)
            | MirConst::Made(..)
            | MirConst::NullPtr
            | MirConst::FnPtr(_)
            | MirConst::EmptyBuffer(_) => true,
            MirConst::Void
            | MirConst::Bool(_)
            | MirConst::Int { .. }
            | MirConst::Float64(_)
            | MirConst::IsMade(_)
            | MirConst::IsQuiet(_)
            | MirConst::PackedIndex(_) => false,
        }
    }

    /// An address with the type of an integer would reach Finch as an `Int`,
    /// which a program can make up.
    #[test]
    fn no_address_has_an_integer_type() {
        let array = MirType::Array(Box::new(MirType::i64()));
        let constants = [
            MirConst::Void,
            MirConst::Bool(true),
            MirConst::i64(1),
            MirConst::u64(1),
            MirConst::float64(1.0),
            MirConst::String("a".to_owned()),
            MirConst::Made(FuncId(0), array.clone()),
            MirConst::IsMade(FuncId(0)),
            MirConst::IsQuiet(0),
            MirConst::NullPtr,
            MirConst::FnPtr(FuncId(0)),
            MirConst::PackedIndex("a".to_owned()),
            MirConst::EmptyBuffer(array),
        ];
        for constant in constants {
            let integer = matches!(constant.ty(), MirType::Int { .. });
            assert!(!(integer && is_address(&constant)), "{constant:?}");
        }
    }
}
