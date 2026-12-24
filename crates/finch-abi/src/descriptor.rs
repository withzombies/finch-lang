//! Static runtime type descriptors, trait witness tables, and boxed existentials.
//!
//! These `#[repr(C)]` structures are emitted into read-only data sections by
//! `finch-codegen` and read by `finch-rt` during ARC destruction, cycle
//! collection, publication promotion, and dynamic `any Trait` dispatch.

use core::ops::{BitAnd, BitOr, BitOrAssign};

use crate::header::ObjHeader;

/// Callback invoked by `TypeDesc::visit_strong` for each owned heap child.
pub type VisitCallbackFn = extern "C" fn(child: *mut ObjHeader, ctx: *mut u8);

/// User-defined `Drop.drop` hook invoked once on final strong release after
/// weak invalidation and before field teardown (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
pub type DropHookFn = extern "C" fn(payload: *mut u8);

/// Compiler-generated field teardown routine releasing owned child claims.
pub type DestroyFieldsFn = extern "C" fn(payload: *mut u8);

/// Compiler-generated strong-reference enumerator for cycle collection and
/// publication graph discovery (`guide/src/stdlib/intro.md#value-vs-reference-semantics`).
pub type VisitStrongFn = extern "C" fn(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8);

/// Compiler-generated promotion routine switching reachable local children to
/// shared mode before cross-task publication.
pub type PromoteChildrenFn = extern "C" fn(payload: *mut u8);

/// Bitflags describing static ownership, concurrency, and layout properties of
/// a heap-allocated Finch type.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TypeFlags(pub u32);

impl TypeFlags {
    /// No flags set.
    pub const NONE: Self = Self(0);
    /// The type conforms to `Send` and may be shared across tasks.
    pub const SHAREABLE: Self = Self(1 << 0);
    /// Instances of this type can directly participate in strong reference cycles.
    pub const CAN_CYCLE: Self = Self(1 << 1);
    /// Instances of this type can transitively reach a cyclic type.
    pub const REACHES_CYCLE: Self = Self(1 << 2);
    /// Allocation payload length varies per instance (e.g. CoW buffers).
    pub const VARIABLE_SIZE: Self = Self(1 << 3);
    /// Nominal reference-counted Finch `class` (supports `weak var` & identity).
    pub const IS_CLASS: Self = Self(1 << 4);
    /// The class defines a `Drop` conformance (`drop_hook` is populated).
    pub const HAS_DROP: Self = Self(1 << 5);
    /// Shared actor identity. A turn protects its private object graph.
    pub const IS_ACTOR: Self = Self(1 << 6);
    /// The box of a mutex. Its payload starts with a pointer to the native
    /// lock. The value behind it can change whenever that lock is free.
    pub const IS_MUTEX: Self = Self(1 << 7);

    /// Creates an empty flag set.
    pub const fn empty() -> Self {
        Self::NONE
    }

    /// Creates flags from raw bits.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the raw bit representation.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Combines two flag sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns `true` when `SHAREABLE` is set.
    pub const fn is_shareable(self) -> bool {
        self.contains(Self::SHAREABLE)
    }

    /// Returns `true` when `CAN_CYCLE` is set.
    pub const fn can_cycle(self) -> bool {
        self.contains(Self::CAN_CYCLE)
    }

    /// Returns `true` when `REACHES_CYCLE` is set.
    pub const fn reaches_cycle(self) -> bool {
        self.contains(Self::REACHES_CYCLE)
    }

    /// Returns `true` when `VARIABLE_SIZE` is set.
    pub const fn is_variable_size(self) -> bool {
        self.contains(Self::VARIABLE_SIZE)
    }

    /// Returns `true` when `IS_CLASS` is set.
    pub const fn is_class(self) -> bool {
        self.contains(Self::IS_CLASS)
    }

    /// Returns `true` when the allocation is an actor.
    pub const fn is_actor(self) -> bool {
        self.contains(Self::IS_ACTOR)
    }

    /// Returns `true` when the allocation holds a mutex and its value.
    pub const fn is_mutex(self) -> bool {
        self.contains(Self::IS_MUTEX)
    }

    /// Returns `true` when `HAS_DROP` is set.
    pub const fn has_drop(self) -> bool {
        self.contains(Self::HAS_DROP)
    }
}

impl BitOr for TypeFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for TypeFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for TypeFlags {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Static runtime descriptor for a heap-allocated Finch object or buffer.
///
/// Explicitly aligned to at least 8 bytes (`align(8)`) so pointers to
/// `TypeDesc` always have zeroed low 3 bits for `ObjHeader` cycle-color and
/// buffered tag packing.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
pub struct TypeDesc {
    /// Stable hash/ID identifying the concrete monomorphized type.
    pub type_id: u64,
    /// Fixed byte size of the object allocation (or header+fixed prefix when `VARIABLE_SIZE`).
    pub size: usize,
    /// Required allocation alignment in bytes (must be a non-zero power of two).
    pub align: usize,
    /// Byte offset from the start of `ObjHeader` to the object payload.
    pub payload_offset: usize,
    /// Static ownership, concurrency, and cycle metadata flags.
    pub flags: TypeFlags,
    /// Optional user-defined `Drop.drop` hook (classes without cycles only).
    pub drop_hook: Option<DropHookFn>,
    /// Optional generated field teardown hook (`None` for scalar-only payloads).
    pub destroy_fields: Option<DestroyFieldsFn>,
    /// Optional generated strong-child visitor (`None` for leaf payloads).
    pub visit_strong: Option<VisitStrongFn>,
    /// Optional generated child promotion hook (`None` for leaf payloads).
    pub promote_children: Option<PromoteChildrenFn>,
}

/// No-op field destructor for callers that prefer a non-null function pointer.
pub extern "C" fn noop_destroy_fields(_payload: *mut u8) {}

/// No-op strong-child visitor for leaf payloads.
pub extern "C" fn noop_visit_strong(_payload: *mut u8, _callback: VisitCallbackFn, _ctx: *mut u8) {}

/// No-op promotion routine for leaf payloads.
pub extern "C" fn noop_promote_children(_payload: *mut u8) {}

/// `Sync`-safe wrapper for a read-only erased function pointer stored in a
/// static [`WitnessTable`] method array.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodPtr(pub *const ());

// SAFETY: Sharing a MethodPtr permits copying an opaque address. No safe
// operation dereferences it or invokes it as a function. The proof checks
// the representation and static reads. Sync itself relies on this API rule.
// KANI: proof_witness_table_read_only_lookup
unsafe impl Sync for MethodPtr {}

/// Static dispatch table for a concrete type's conformance to a Finch trait.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct WitnessTable {
    /// Descriptor of the concrete boxed type implementing the trait.
    pub type_desc: *const TypeDesc,
    /// Stable ID identifying the trait protocol.
    pub trait_id: u64,
    /// Number of directly callable methods in the first part of `methods`.
    pub method_count: usize,
    /// The first `method_count` entries hold raw method addresses. Codegen
    /// appends one unboxing thunk per method for existential calls. A table
    /// built with `from_static` contains only the supplied method slots.
    pub methods: *const *const (),
}

// SAFETY: A shared table only exposes numbers and opaque addresses. Reading
// through an address requires the unsafe caller to ensure stable storage.
// Kani checks bounded reads. Native and Miri tests exercise shared readers.
// KANI: proof_witness_table_read_only_lookup
unsafe impl Sync for WitnessTable {}

impl WitnessTable {
    /// Constructs a `WitnessTable` from static descriptor and method slice references.
    pub const fn from_static(
        type_desc: &'static TypeDesc,
        trait_id: u64,
        methods: &'static [MethodPtr],
    ) -> Self {
        Self {
            type_desc: type_desc as *const TypeDesc,
            trait_id,
            method_count: methods.len(),
            methods: methods.as_ptr().cast::<*const ()>(),
        }
    }

    // Check the declared extent without reading through an unverified base.
    // Empty static slices may have a dangling but aligned base. Null denotes
    // absent storage for any count. Reading a slot does not authorize a call.
    #[cfg(kani)]
    fn readable_methods(&self) -> bool {
        self.methods.is_null()
            || self.method_count == 0
            || (self.method_count <= isize::MAX as usize / size_of::<*const ()>()
                && kani::mem::can_dereference(core::ptr::slice_from_raw_parts(
                    self.methods,
                    self.method_count,
                )))
    }

    /// Reads a raw method slot, excluding any unboxing thunks. An absent
    /// table or out-of-range index returns `None`. A stored null address
    /// is returned as `Some(null)` and must never be called.
    ///
    /// # Safety
    /// If `self.methods` is non-null, it must point to a valid, properly aligned
    /// array of at least `self.method_count` initialized `*const ()` pointers.
    /// No other thread may modify the selected slot during this read.
    // SAFETY: The caller guarantees a stable method array for this lookup.
    // KANI: proof_witness_table_read_only_lookup
    #[cfg_attr(kani, kani::requires(self.readable_methods()))]
    pub unsafe fn method_ptr(&self, slot: usize) -> Option<*const ()> {
        if slot >= self.method_count || self.methods.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `self.methods` points to at least
        // `self.method_count` initialized pointers and `slot < self.method_count`.
        // KANI: proof_witness_table_read_only_lookup
        Some(unsafe { *self.methods.add(slot) })
    }
}

/// Two-word boxed existential representation for `any Trait` / `any Trait & Send`
/// (`guide/src/traits-and-generics.md`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExistentialBox {
    /// Pointer to the heap-allocated ARC box header holding the concrete value.
    pub payload: *mut ObjHeader,
    /// Pointer to the trait witness table for the concrete boxed type.
    pub witness: *const WitnessTable,
}

impl ExistentialBox {
    /// Creates a null existential box sentinel.
    pub const fn null() -> Self {
        Self {
            payload: core::ptr::null_mut(),
            witness: core::ptr::null(),
        }
    }

    /// Creates an existential box from a heap payload header and witness table.
    pub const fn from_parts(payload: *mut ObjHeader, witness: *const WitnessTable) -> Self {
        Self { payload, witness }
    }

    /// Returns `true` if either pointer is null.
    pub fn is_null(self) -> bool {
        self.payload.is_null() || self.witness.is_null()
    }
}

const _: () = {
    use crate::header::{OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE};
    use crate::shim_desc::{self, FinchTypeDesc};
    use core::mem::{align_of, offset_of, size_of};

    assert!(align_of::<TypeDesc>() >= 8);
    assert!(size_of::<ExistentialBox>() == 2 * size_of::<usize>());
    assert!(align_of::<ExistentialBox>() == align_of::<usize>());

    assert!(size_of::<FinchTypeDesc>() == size_of::<TypeDesc>());
    assert!(align_of::<FinchTypeDesc>() == align_of::<TypeDesc>());
    assert!(offset_of!(FinchTypeDesc, type_id) == offset_of!(TypeDesc, type_id));
    assert!(offset_of!(FinchTypeDesc, size) == offset_of!(TypeDesc, size));
    assert!(offset_of!(FinchTypeDesc, align) == offset_of!(TypeDesc, align));
    assert!(offset_of!(FinchTypeDesc, payload_offset) == offset_of!(TypeDesc, payload_offset));
    assert!(offset_of!(FinchTypeDesc, flags) == offset_of!(TypeDesc, flags));
    assert!(offset_of!(FinchTypeDesc, drop_hook) == offset_of!(TypeDesc, drop_hook));
    assert!(offset_of!(FinchTypeDesc, destroy_fields) == offset_of!(TypeDesc, destroy_fields));
    assert!(offset_of!(FinchTypeDesc, visit_strong) == offset_of!(TypeDesc, visit_strong));
    assert!(offset_of!(FinchTypeDesc, promote_children) == offset_of!(TypeDesc, promote_children));
    assert!(shim_desc::OBJ_HEADER_SIZE == OBJ_HEADER_SIZE);
    assert!(shim_desc::OBJ_HEADER_ALIGN == OBJ_HEADER_ALIGN);
    assert!(shim_desc::FLAG_SHAREABLE == TypeFlags::SHAREABLE.bits());
    assert!(shim_desc::FLAG_IS_CLASS == TypeFlags::IS_CLASS.bits());
    assert!(shim_desc::FLAG_HAS_DROP == TypeFlags::HAS_DROP.bits());
    assert!(
        shim_desc::opaque_handle_flags(false)
            == TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP).bits()
    );
    assert!(
        shim_desc::opaque_handle_flags(true)
            == TypeFlags::IS_CLASS
                .union(TypeFlags::HAS_DROP)
                .union(TypeFlags::SHAREABLE)
                .bits()
    );
};

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn dummy_method() -> i64 {
        42
    }

    static TEST_DESC: TypeDesc = TypeDesc {
        type_id: 0x1234_5678,
        size: 32,
        align: 8,
        payload_offset: 16,
        flags: TypeFlags::SHAREABLE.union(TypeFlags::IS_CLASS),
        drop_hook: None,
        destroy_fields: Some(noop_destroy_fields),
        visit_strong: Some(noop_visit_strong),
        promote_children: Some(noop_promote_children),
    };

    static TEST_METHODS: [MethodPtr; 1] = [MethodPtr(dummy_method as *const ())];
    static TEST_WITNESS: WitnessTable = WitnessTable::from_static(&TEST_DESC, 99, &TEST_METHODS);

    #[test]
    fn shared_readers_observe_the_same_immutable_method_table() {
        fn require_sync<T: Sync>() {}
        require_sync::<TypeDesc>();
        require_sync::<MethodPtr>();
        require_sync::<WitnessTable>();

        let table = WitnessTable::from_static(&TEST_DESC, u64::MAX, &TEST_METHODS);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    assert_eq!(table.type_desc, &raw const TEST_DESC);
                    assert_eq!(table.trait_id, u64::MAX);
                    // SAFETY: The borrowed table points at a read-only static
                    // array of one method throughout both readers' lifetimes.
                    unsafe {
                        assert_eq!(table.method_ptr(0), Some(TEST_METHODS[0].0));
                        assert_eq!(table.method_ptr(1), None);
                        assert_eq!(table.method_ptr(usize::MAX), None);
                    }
                });
            }
        });
    }

    #[test]
    fn type_flags_operations() {
        let mut flags = TypeFlags::empty();
        assert!(!flags.is_shareable());
        assert!(!flags.can_cycle());
        assert!(!flags.reaches_cycle());
        assert!(!flags.is_variable_size());
        assert!(!flags.is_class());
        assert!(!flags.has_drop());

        flags |= TypeFlags::IS_CLASS | TypeFlags::HAS_DROP;
        assert!(flags.is_class());
        assert!(flags.has_drop());
        assert!(!flags.can_cycle());
        assert_eq!(flags & TypeFlags::IS_CLASS, TypeFlags::IS_CLASS);
        assert_eq!(
            TypeFlags::from_bits(flags.bits()),
            TypeFlags::IS_CLASS | TypeFlags::HAS_DROP
        );
    }

    #[test]
    fn type_desc_alignment_guarantees_three_low_tag_bits() {
        assert!(core::mem::align_of::<TypeDesc>() >= 8);
        let addr = (&TEST_DESC as *const TypeDesc).addr();
        assert_eq!(addr & 0b111, 0);
    }

    #[test]
    fn witness_table_and_existential_box() {
        assert_eq!(TEST_WITNESS.trait_id, 99);
        assert_eq!(TEST_WITNESS.method_count, 1);

        // SAFETY: `TEST_WITNESS` was created from static `TEST_METHODS`.
        let slot0 = unsafe { TEST_WITNESS.method_ptr(0) };
        assert_eq!(slot0, Some(TEST_METHODS[0].0));
        // SAFETY: `TEST_WITNESS` was created from static `TEST_METHODS`.
        let slot1 = unsafe { TEST_WITNESS.method_ptr(1) };
        assert_eq!(slot1, None);

        let empty = ExistentialBox::null();
        assert!(empty.is_null());

        let boxed = ExistentialBox::from_parts(
            core::ptr::without_provenance_mut(0x1000),
            &TEST_WITNESS as *const WitnessTable,
        );
        assert!(!boxed.is_null());
        assert_eq!(
            core::mem::size_of::<ExistentialBox>(),
            2 * core::mem::size_of::<usize>()
        );
    }

    #[test]
    fn miri_existential_box_heap_and_inline_dispatch_and_drop() {
        use std::alloc::{Layout, alloc, dealloc};

        #[repr(C)]
        struct BoxedPair {
            header: ObjHeader,
            a: i64,
            b: i64,
        }

        extern "C" fn sum_pair(payload: *const u8) -> i64 {
            // SAFETY: `payload` points to two consecutive `i64`s after `ObjHeader`.
            unsafe {
                let p = payload.cast::<i64>();
                *p + *p.add(1)
            }
        }

        static PAIR_DESC: TypeDesc = TypeDesc {
            type_id: 0xDEAD_BEEF_0001,
            size: core::mem::size_of::<BoxedPair>(),
            align: core::mem::align_of::<BoxedPair>(),
            payload_offset: crate::header::OBJ_HEADER_SIZE,
            flags: TypeFlags::SHAREABLE,
            drop_hook: None,
            destroy_fields: None,
            visit_strong: None,
            promote_children: None,
        };
        static PAIR_METHODS: [MethodPtr; 1] = [MethodPtr(sum_pair as *const ())];
        static PAIR_WITNESS: WitnessTable =
            WitnessTable::from_static(&PAIR_DESC, 101, &PAIR_METHODS);

        // 1. Inline/stack `ExistentialBox` payload read/write & dispatch.
        let mut stack_box = BoxedPair {
            header: ObjHeader::new_local(&PAIR_DESC),
            a: 17,
            b: 25,
        };
        let stack_ex = ExistentialBox::from_parts(
            core::ptr::addr_of_mut!(stack_box).cast::<ObjHeader>(),
            &PAIR_WITNESS,
        );
        assert!(!stack_ex.is_null());
        // SAFETY: `stack_ex` points to live `stack_box` and static `PAIR_WITNESS`.
        unsafe {
            let fn_ptr = (*stack_ex.witness)
                .method_ptr(0)
                .unwrap_or(core::ptr::null());
            assert!(!fn_ptr.is_null());
            let dispatch: extern "C" fn(*const u8) -> i64 = core::mem::transmute(fn_ptr);
            let payload_ptr = stack_ex
                .payload
                .cast::<u8>()
                .add((*stack_ex.payload).desc().payload_offset);
            assert_eq!(dispatch(payload_ptr), 42);
        }

        // 2. Heap-allocated `ExistentialBox` read/write/dispatch/dealloc (zero leaks under Miri).
        let layout = Layout::new::<BoxedPair>();
        // SAFETY: Allocates, initializes, dispatches, drops in place, and frees `BoxedPair`.
        unsafe {
            let raw = alloc(layout).cast::<BoxedPair>();
            assert!(!raw.is_null());
            raw.write(BoxedPair {
                header: ObjHeader::new_shared(&PAIR_DESC),
                a: 100,
                b: -58,
            });
            let heap_ex = ExistentialBox::from_parts(raw.cast::<ObjHeader>(), &PAIR_WITNESS);
            let fn_ptr = (*heap_ex.witness)
                .method_ptr(0)
                .unwrap_or(core::ptr::null());
            let dispatch: extern "C" fn(*const u8) -> i64 = core::mem::transmute(fn_ptr);
            let payload_ptr = heap_ex
                .payload
                .cast::<u8>()
                .add((*heap_ex.payload).desc().payload_offset);
            assert_eq!(dispatch(payload_ptr), 42);
            assert_eq!((*heap_ex.witness).method_ptr(1), None);
            core::ptr::drop_in_place(raw);
            dealloc(raw.cast::<u8>(), layout);
        }

        // 3. Null `methods` witness table returns `None` without dereferencing.
        let null_wt = WitnessTable {
            type_desc: &PAIR_DESC,
            trait_id: 102,
            method_count: 4,
            methods: core::ptr::null(),
        };
        // SAFETY: `null_wt.methods` is null, which `method_ptr` explicitly guards.
        assert_eq!(unsafe { null_wt.method_ptr(0) }, None);
    }
}
