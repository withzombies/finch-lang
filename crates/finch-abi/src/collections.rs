//! Collection operation records shared by native code generation and the runtime.
//! Callbacks receive addresses of initialized slots of their concrete type.

use crate::{BUFFER_HEADER_SIZE, VisitCallbackFn, aligned_payload_offset};
use core::mem::{align_of, offset_of, size_of};

/// A collection can be shared only when all its elements can be shared.
/// Its storage may close a cycle through any element, including a nested buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementOwnership {
    pub is_send: bool,
    pub reaches_cycle: bool,
}

impl ElementOwnership {
    /// Plain values and immutable leaves such as strings.
    pub const SHARED_LEAF: Self = Self {
        is_send: true,
        reaches_cycle: false,
    };

    /// A native ARC handle whose concrete type is unavailable.
    pub const UNKNOWN: Self = Self {
        is_send: false,
        reaches_cycle: true,
    };

    /// Both the key and the value are owned by a dictionary entry.
    pub const fn pair(self, other: Self) -> Self {
        Self {
            is_send: self.is_send && other.is_send,
            reaches_cycle: self.reaches_cycle || other.reaches_cycle,
        }
    }
}

pub type ElemRetainFn = unsafe extern "C" fn(elem_ptr: *const u8);
pub type ElemReleaseFn = unsafe extern "C" fn(elem_ptr: *mut u8);
pub type ElemVisitFn = unsafe extern "C" fn(elem_ptr: *mut u8, cb: VisitCallbackFn, ctx: *mut u8);
pub type KeyHashFn = unsafe extern "C" fn(key_ptr: *const u8, seed0: u64, seed1: u64) -> u64;
pub type KeyEqFn = unsafe extern "C" fn(lhs: *const u8, rhs: *const u8) -> bool;

/// Runtime operations for a concrete element type, including embedded ARC claims.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ElemOps {
    /// Zero for a zero-sized element.
    pub elem_size: usize,
    /// Nonzero power of two.
    pub elem_align: usize,
    pub retain: Option<ElemRetainFn>,
    pub release: Option<ElemReleaseFn>,
    pub visit_strong: Option<ElemVisitFn>,
    pub ownership: ElementOwnership,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DictOps {
    pub key: ElemOps,
    pub val: ElemOps,
    pub hash: KeyHashFn,
    pub eq: KeyEqFn,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SetOps {
    pub key: ElemOps,
    pub hash: KeyHashFn,
    pub eq: KeyEqFn,
}

/// What an array says about its elements, after its [`BufferHeader`](crate::BufferHeader). The
/// elements follow at [`array_data_offset`], `ops.elem_size` bytes apart.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArrayMeta {
    pub ops: ElemOps,
    pub data_offset: usize,
    pub total_alloc_size: usize,
    pub alloc_align: usize,
}

/// The bytes before the elements, if they needed no alignment.
pub const ARRAY_PREFIX_SIZE: usize = BUFFER_HEADER_SIZE + size_of::<ArrayMeta>();

/// Where the elements of an array start. The runtime allocates with this
/// distance, and compiled code reads elements with it.
#[must_use]
#[inline]
pub const fn array_data_offset(elem_align: usize) -> usize {
    aligned_payload_offset(ARRAY_PREFIX_SIZE, elem_align)
}

// All supported targets have 64-bit pointers. Codegen uses these same records
// with offset_of! and size_of! to emit data and callback relocations.
const _: () = {
    // Elements of every type start at the same distance.
    assert!(ARRAY_PREFIX_SIZE == 112 && array_data_offset(1) == array_data_offset(16));
    assert!(size_of::<ArrayMeta>() == 72 && offset_of!(ArrayMeta, ops) == 0);
    assert!(size_of::<ElemOps>() == 48 && align_of::<ElemOps>() == 8);
    assert!(offset_of!(ElemOps, elem_size) == 0);
    assert!(offset_of!(ElemOps, elem_align) == 8);
    assert!(offset_of!(ElemOps, retain) == 16);
    assert!(offset_of!(ElemOps, release) == 24);
    assert!(offset_of!(ElemOps, visit_strong) == 32);
    assert!(offset_of!(ElemOps, ownership.is_send) == 40);
    assert!(offset_of!(ElemOps, ownership.reaches_cycle) == 41);
    assert!(size_of::<DictOps>() == 112 && align_of::<DictOps>() == 8);
    assert!(offset_of!(DictOps, key) == 0);
    assert!(offset_of!(DictOps, val) == 48);
    assert!(offset_of!(DictOps, hash) == 96);
    assert!(offset_of!(DictOps, eq) == 104);
    assert!(size_of::<SetOps>() == 64 && align_of::<SetOps>() == 8);
    assert!(offset_of!(SetOps, key) == 0);
    assert!(offset_of!(SetOps, hash) == 48);
    assert!(offset_of!(SetOps, eq) == 56);
};
