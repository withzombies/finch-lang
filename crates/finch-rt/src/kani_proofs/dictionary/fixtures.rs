//! Dictionaries of object handles, and the parts of the checks that read
//! them. `kani_proofs::table` has the byte fixtures.

use super::super::table::*;
use crate::collections::array::array_elem_ops_string;
use crate::collections::dict::*;
use crate::collections::table::Table;
use finch_abi::{BufferHeader, ObjHeader, TypeDesc, TypeFlags};

/// The key and value in one bucket of a byte dictionary.
// SAFETY: The caller holds a claim on a byte dictionary with this bucket.
pub(super) unsafe fn bucket(d: *mut BufferHeader, slot: usize) -> Option<(u8, u8)> {
    let mut found = None;
    // SAFETY: See above. Every occupied bucket holds two bytes.
    unsafe {
        Table::<DictOps>::open(d)?.all(|at, entry| {
            if at == slot {
                found = Some((*entry.key, *entry.val));
            }
            true
        });
    }
    found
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

/// One occupied bucket whose key and value own the given objects.
pub(super) fn handles(
    key: *mut ObjHeader,
    value: *mut ObjHeader,
) -> Fixture<DictOps, *mut ObjHeader, *mut ObjHeader> {
    let ops = DictOps {
        key: array_elem_ops_string(),
        val: array_elem_ops_string(),
        hash: last_bucket,
        eq: same_handle,
    };
    Fixture::new(ops, [(key, value)])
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

// SAFETY: Each nested call receives independent, aligned storage for one
// handle, which the callback can use only until it returns.
#[cfg(kani)]
pub(super) unsafe fn handle_temp<R>(size: usize, align: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert_eq!(size, size_of::<*mut ObjHeader>());
    assert_eq!(align, align_of::<*mut ObjHeader>());
    let mut slot = core::mem::MaybeUninit::<*mut ObjHeader>::uninit();
    f(slot.as_mut_ptr().cast())
}
