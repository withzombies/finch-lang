//! Concrete layouts for small, fully initialized dictionaries and the
//! solver boundaries used only for byte-sized edits and final disposal.

use crate::collections::array::{
    ElemOps, ElementOwnership, array_elem_ops_copy, array_elem_ops_rc,
};
use crate::collections::dict::*;
use finch_abi::{BufferHeader, ObjHeader, TypeDesc, TypeFlags};

pub(super) fn bytes<T>(value: &T) -> *const u8 {
    core::ptr::from_ref(value).cast()
}

pub(super) const A: u64 = 0x0123_4567_89ab_cdef;
pub(super) const B: u64 = 0x8010_2030_4050_6070;

// Two colliding keys must reach slot 7 and wrap to slot 0. Avoid making
// the solver derive the collision from the scalar hash implementation.
// SAFETY: A fixed home bucket does not dereference the borrowed key.
unsafe extern "C" fn last_bucket(_: *const u8, _: u64, _: u64) -> u64 {
    7
}

pub(super) fn byte_ops() -> DictOps {
    DictOps {
        key: array_elem_ops_copy::<u8>(),
        val: array_elem_ops_copy::<u8>(),
        hash: last_bucket,
        eq: rt_key_eq_u8,
    }
}

// SAFETY: The caller provides an exclusively owned byte map with a spare slot.
pub(super) unsafe fn put(d: *mut BufferHeader, mut key: u8, mut value: u8) {
    // SAFETY: The temporary slots are distinct and have no ARC requirements.
    unsafe { dict_insert_owned_in_place(d, &raw mut key, &raw mut value) }
}

/// A real eight-bucket byte layout, with no allocation or drop glue. Borrow
/// only through the whole fixture pointer so the slots retain provenance.
#[repr(C)]
pub(super) struct Bytes {
    pub(super) header: BufferHeader,
    meta: DictMeta,
    pub(super) states: [u8; 8],
    pub(super) keys: [u8; 8],
    pub(super) values: [u8; 8],
}

impl Bytes {
    pub(super) fn single(key: u8, value: u8) -> Self {
        let mut data = Self::pair(0);
        data.header.len = 1;
        data.states[0] = 0;
        data.keys[7] = key;
        data.values[7] = value;
        data
    }

    pub(super) fn pair(second: u8) -> Self {
        Self {
            header: BufferHeader::new_local(&DICT_TYPE_DESC, 2, 8),
            meta: DictMeta {
                ops: byte_ops(),
                seed0: A,
                seed1: B,
                states_offset: core::mem::offset_of!(Self, states),
                keys_offset: core::mem::offset_of!(Self, keys),
                vals_offset: core::mem::offset_of!(Self, values),
                total_alloc_size: core::mem::size_of::<Self>(),
                alloc_align: core::mem::align_of::<Self>(),
            },
            states: [1, 0, 0, 0, 0, 0, 0, 1],
            keys: [9, 0, 0, 0, 0, 0, 0, 3],
            values: [second, 0, 0, 0, 0, 0, 0, 15],
        }
    }
}

// A final release here would try to destroy a stack fixture. The checker
// must fail on that edge, even when the TLS worklist itself is unavailable.
// SAFETY: This failure sentinel inspects no memory and never returns.
#[cfg(kani)]
pub(super) unsafe fn unexpected_final_release(_: *mut finch_abi::ObjHeader) {
    panic!("unexpected final release of a borrowed test fixture")
}

#[cfg(kani)]
pub(super) fn unexpected_allocation(_: usize, _: DictOps, _: u64, _: u64) -> *mut BufferHeader {
    panic!("an in-place edit must not allocate a new table")
}

// The real utility uses a 128-byte stack scratch area, then a heap
// fallback. These byte-only calls need one byte of independent storage.
// SAFETY: The callback may use the byte only for this invocation.
#[cfg(kani)]
pub(super) unsafe fn byte_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert!(size == 1 && align == 1, "expect only byte-sized operations");
    let mut slot = core::mem::MaybeUninit::<u8>::uninit();
    f(slot.as_mut_ptr())
}

// Specialize the callback table to these byte fixtures so CBMC need not
// recover each indirect target from a freshly allocated byte buffer.
// SAFETY: The two incoming bytes are initialized and the destination is unique.
#[cfg(kani)]
pub(super) unsafe fn insert_byte(dst: *mut BufferHeader, k: *mut u8, v: *mut u8) {
    // SAFETY: dst is newly allocated, with a byte layout checked here.
    unsafe {
        let stored = *dict_meta_ptr(dst);
        let ops = byte_ops();
        assert!(core::ptr::fn_addr_eq(stored.ops.hash, ops.hash));
        assert!(core::ptr::fn_addr_eq(stored.ops.eq, ops.eq));
        fn check_plain_byte(elem: ElemOps) {
            assert_eq!(elem.elem_size, 1);
            assert_eq!(elem.elem_align, 1);
            assert_eq!(elem.ownership, ElementOwnership::SHARED_LEAF);
            assert!(elem.retain.is_none() && elem.release.is_none() && elem.visit_strong.is_none());
        }
        check_plain_byte(stored.ops.key);
        check_plain_byte(stored.ops.val);
        let meta = DictMeta { ops, ..stored };
        dict_insert_with_meta(dst, &meta, k, v);
    }
}

pub(super) static LEAF: TypeDesc = TypeDesc {
    type_id: 0x5754,
    size: size_of::<ObjHeader>(),
    align: align_of::<ObjHeader>(),
    payload_offset: size_of::<ObjHeader>(),
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

// SAFETY: The dictionary supplies two valid, initialized pointer slots.
unsafe extern "C" fn same_handle(left: *const u8, right: *const u8) -> bool {
    // SAFETY: The handle fixture supplies properly aligned pointer slots.
    unsafe { *left.cast::<*mut ObjHeader>() == *right.cast::<*mut ObjHeader>() }
}

#[repr(C)]
pub(super) struct Handles {
    pub(super) header: BufferHeader,
    pub(super) meta: DictMeta,
    states: [u8; 8],
    pub(super) keys: [*mut ObjHeader; 8],
    pub(super) values: [*mut ObjHeader; 8],
}

fn handles() -> ElemOps {
    ElemOps {
        ownership: ElementOwnership::SHARED_LEAF,
        ..array_elem_ops_rc()
    }
}

impl Handles {
    pub(super) fn single(key: *mut ObjHeader, value: *mut ObjHeader) -> Self {
        let ops = DictOps {
            key: handles(),
            val: handles(),
            hash: last_bucket,
            eq: same_handle,
        };
        assert!(
            matches!(compute_dict_layout(8, ops), Some((s, k, v, layout))
                if s == core::mem::offset_of!(Self,states)
                && k == core::mem::offset_of!(Self,keys)
                && v == core::mem::offset_of!(Self,values)
                && layout.size() == size_of::<Self>()
                && layout.align() == align_of::<Self>()),
            "the handle fixture must match the heap layout"
        );
        let mut data = Self {
            header: BufferHeader::new_local(&DICT_TYPE_DESC, 1, 8),
            meta: DictMeta {
                ops,
                seed0: A,
                seed1: B,
                states_offset: core::mem::offset_of!(Self, states),
                keys_offset: core::mem::offset_of!(Self, keys),
                vals_offset: core::mem::offset_of!(Self, values),
                total_alloc_size: size_of::<Self>(),
                alloc_align: align_of::<Self>(),
            },
            states: [0, 0, 0, 0, 0, 0, 0, 1],
            keys: [core::ptr::null_mut(); 8],
            values: [core::ptr::null_mut(); 8],
        };
        data.keys[7] = key;
        data.values[7] = value;
        data
    }
}

pub(super) struct Seen {
    pub(super) key: *mut ObjHeader,
    pub(super) value: *mut ObjHeader,
    pub(super) keys: usize,
    pub(super) values: usize,
    pub(super) unknown: usize,
}

pub(super) extern "C" fn count_child(child: *mut ObjHeader, ctx: *mut u8) {
    // SAFETY: The visitor runs synchronously on the single live context.
    let seen = unsafe { &mut *ctx.cast::<Seen>() };
    if child == seen.key {
        seen.keys += 1;
    } else if child == seen.value {
        seen.values += 1;
    } else {
        seen.unknown += 1;
    }
}

// Stop just before deallocation on a stack-backed Kani fixture. A sidecar
// after the table keeps the expected final counts independent of slot writes.
// proof_dict_allocation_wrappers exercises the real deallocation kernel.
// Native and Miri run the complete destructor on an owned heap allocation.
#[cfg(kani)]
#[repr(C)]
pub(super) struct Disposal {
    table: Handles,
    key: *const ObjHeader,
    value: *const ObjHeader,
    remaining: isize,
    pub(super) requested: bool,
}

#[cfg(kani)]
impl Disposal {
    pub(super) fn watch(table: Handles, remaining: isize) -> Self {
        Self {
            key: table.keys[7],
            value: table.values[7],
            table,
            remaining,
            requested: false,
        }
    }
}

// SAFETY: The only caller is the descriptor of the live table at offset
// zero of a Disposal. Its children have independent owners throughout.
#[cfg(kani)]
pub(super) unsafe fn observe_final_free(obj: *mut ObjHeader) {
    use core::sync::atomic::Ordering::Relaxed;
    assert!(!obj.is_null());
    // SAFETY: The proof passes the whole fixture pointer through the hook.
    // Both copied leaf pointers are initialized and outlive this callback.
    unsafe {
        let observation = &mut *obj.cast::<Disposal>();
        assert!(!observation.requested, "dispose the table exactly once");
        assert_eq!(observation.table.header.header.count.load(Relaxed), 0);
        assert_eq!(
            (*observation.key).count.load(Relaxed),
            1,
            "release exactly one owned key claim"
        );
        assert_eq!(
            (*observation.value).count.load(Relaxed),
            observation.remaining,
            "release exactly one present value claim"
        );
        observation.requested = true;
    }
}

// SAFETY: Each nested call receives independent, aligned storage for one
// handle, which the callback can use only until it returns.
#[cfg(kani)]
pub(super) unsafe fn handle_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert_eq!(size, size_of::<*mut ObjHeader>());
    assert_eq!(align, align_of::<*mut ObjHeader>());
    let mut slot = core::mem::MaybeUninit::<*mut ObjHeader>::uninit();
    f(slot.as_mut_ptr().cast())
}
