//! Acyclic handle and byte fixtures for the array ABI proofs.
#[cfg(kani)]
use crate::collections::array::{ARRAY_ACYCLIC_DESC, ArrayMeta};
use crate::collections::array::{
    ElemOps, ElementOwnership, array_elem_ops_rc, compute_array_layout, read_array_meta,
    rt_array_data_ptr, rt_array_len, rt_array_new,
};
#[cfg(kani)]
use core::mem::{MaybeUninit, offset_of};
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use finch_abi::{BufferHeader, OBJ_HEADER_SIZE, TypeDesc, TypeFlags};
pub(super) static LEAF: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_0041_5252,
    size: OBJ_HEADER_SIZE,
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::SHAREABLE,
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

pub(super) const OPS: ElemOps = ElemOps {
    ownership: ElementOwnership::SHARED_LEAF,
    ..array_elem_ops_rc()
};

// SAFETY: Stub for final release. Reaching this function falsifies the proof.
#[cfg(kani)]
pub(super) unsafe fn reject_nested_drop(_: *mut finch_abi::ObjHeader) {
    panic!("lost the external owner")
}

// SAFETY: Caller owns the final array claim and has retired any real handles.
pub(super) unsafe fn retire(array: *mut BufferHeader) {
    // SAFETY: No slot owns a resource by this point.
    unsafe {
        assert!(
            !array.is_null() && (*array).header.strong_count(Relaxed) == 1,
            "array claim leaked"
        );
        crate::collections::array::array_free_storage_only(array.cast());
    }
}

/// Stands in for the growth of a full byte array, which `proof_array_enlarge`
/// checks, so that the solver knows the size of each copy. It always moves
/// the elements and frees their old slots.
///
/// # Safety
/// The same requirements as the real function, for at most two elements.
#[cfg(kani)]
pub(super) unsafe fn enlarge_bytes(
    buf: *mut BufferHeader,
    _: &crate::collections::array::ArrayMeta,
    needed: usize,
) -> *mut BufferHeader {
    // SAFETY: The caller gives up the old array, whose elements fit in the
    // new one.
    unsafe {
        let len = (*buf).len;
        assert!(needed > (*buf).cap && needed <= 4 && len <= 2);
        assert!(
            (*buf).header.strong_count(Relaxed) == 1,
            "enlarge a shared array"
        );
        let next = rt_array_new(4, &BYTE_OPS);
        let (from, to) = (rt_array_data_ptr(buf), rt_array_data_ptr(next).cast_mut());
        for i in 0..len {
            to.add(i).write(from.add(i).read());
        }
        (*next).len = len;
        crate::collections::array::array_free_storage_only(buf.cast());
        next
    }
}

// Kani may otherwise dispatch an erased callback to *any* function with
// the matching lowered ABI (including the array descriptor itself). Only
// specialize the operations after reading and validating every field. Keep
// the actual data offset, allocation layout and incoming pointers.
#[cfg(kani)]
// SAFETY: The buffer is live and its array metadata is initialized.
unsafe fn specialize(
    buf: *mut BufferHeader,
    expected: ElemOps,
) -> crate::collections::array::ArrayMeta {
    use crate::collections::array::array_meta_ptr;
    // SAFETY: Same contract as the production reader.
    let meta = unsafe { *array_meta_ptr(buf) };
    let ops = meta.ops;
    assert!(ops.elem_size == expected.elem_size && ops.elem_align == expected.elem_align);
    assert!(ops.ownership == expected.ownership);
    macro_rules! same_callback {
        ($field:ident) => {
            match (ops.$field, expected.$field) {
                (Some(actual), Some(wanted)) => {
                    assert!(core::ptr::fn_addr_eq(actual, wanted));
                }
                (None, None) => {}
                _ => panic!("incorrect callback presence"),
            }
        };
    }
    same_callback!(retain);
    same_callback!(release);
    same_callback!(visit_strong);
    ArrayMeta {
        ops: expected,
        ..meta
    }
}

#[cfg(kani)]
// SAFETY: This specialized reader has the same contract as `read_array_meta`.
pub(super) unsafe fn u32_meta(buf: *mut BufferHeader) -> crate::collections::array::ArrayMeta {
    // SAFETY: Every live buffer in the first push holds copied u32 values.
    unsafe { specialize(buf, crate::collections::array::array_elem_ops_copy::<u32>()) }
}

#[cfg(kani)]
// SAFETY: This specialized reader has the same contract as `read_array_meta`.
pub(super) unsafe fn plain_meta(buf: *mut BufferHeader) -> crate::collections::array::ArrayMeta {
    // SAFETY: Both arrays of the proof hold bytes without callbacks.
    unsafe { specialize(buf, crate::collections::array::array_elem_ops_copy::<u8>()) }
}

#[cfg(kani)]
// SAFETY: This specialized reader has the same contract as `read_array_meta`.
pub(super) unsafe fn byte_meta(buf: *mut BufferHeader) -> crate::collections::array::ArrayMeta {
    // SAFETY: Every live input or replacement throughout this proof holds bytes.
    unsafe { specialize(buf, BYTE_OPS) }
}

/// The operations of an array of secret bytes.
pub(super) const SECRET_OPS: ElemOps = ElemOps {
    release: Some(crate::batteries::mem_rt::wipe_byte),
    ..crate::collections::array::array_elem_ops_copy::<u8>()
};

#[cfg(kani)]
// SAFETY: This specialized reader has the same contract as `read_array_meta`.
pub(super) unsafe fn secret_meta(buf: *mut BufferHeader) -> crate::collections::array::ArrayMeta {
    // SAFETY: The proof makes one array, with these operations.
    unsafe { specialize(buf, SECRET_OPS) }
}

#[cfg(kani)]
// SAFETY: This specialized reader has the same contract as `read_array_meta`.
pub(super) unsafe fn child_meta(buf: *mut BufferHeader) -> crate::collections::array::ArrayMeta {
    // SAFETY: This descriptor is invoked on a buffer of child handles.
    unsafe { specialize(buf, OPS) }
}

// A callback log distinguishes retaining the prefix from retaining the
// payload. Plain bytes have no resource to clean up. The probes run in one
// smoke test or one isolated Kani harness. The event digits are:
// 1 = retain first, 2 = retain last, 3 = release first, 4 = release last.
pub(super) static EVENTS: AtomicUsize = AtomicUsize::new(0);
// SAFETY: The caller supplies a readable byte slot.
unsafe extern "C" fn retain_byte(p: *const u8) {
    // SAFETY: The byte callback runs only after its slot is initialized.
    let event = if unsafe { p.read() } < 128 { 1 } else { 2 };
    EVENTS.store(EVENTS.load(Relaxed) * 10 + event, Relaxed);
}
// SAFETY: The caller supplies a readable byte slot.
unsafe extern "C" fn release_byte(p: *mut u8) {
    // SAFETY: This is an initialized byte displaced by assignment.
    let event = if unsafe { p.read() } < 128 { 3 } else { 4 };
    EVENTS.store(EVENTS.load(Relaxed) * 10 + event, Relaxed);
}
pub(super) const BYTE_OPS: ElemOps = ElemOps {
    retain: Some(retain_byte),
    release: Some(release_byte),
    ..crate::collections::array::array_elem_ops_copy::<u8>()
};

pub(super) fn pair(first: u8, copy: bool) -> *mut BufferHeader {
    // SAFETY: The fixture installs both initialized byte slots before
    // publishing the length. A snapshot owns a second independent claim.
    unsafe {
        let buffer = rt_array_new(2, &BYTE_OPS);
        let slots = rt_array_data_ptr(buffer).cast_mut();
        slots.write(first);
        slots.add(1).write(!first);
        (*buffer).len = 2;
        if copy {
            (*buffer).header.count.store(2, Relaxed);
        }
        EVENTS.store(0, Relaxed);
        buffer
    }
}

// SAFETY: The snapshot is still alive and this fixture owns its final claim.
pub(super) unsafe fn retire_original(old: *mut BufferHeader, first: u8) {
    // SAFETY: The snapshot is still alive and this fixture owns its final claim.
    unsafe {
        assert_pair(old, first);
        retire(old);
    }
}

// SAFETY: The fixture still owns a claim on both initialized slots.
pub(super) unsafe fn assert_pair(old: *mut BufferHeader, first: u8) {
    // SAFETY: The two original bytes are still live.
    unsafe {
        let data = rt_array_data_ptr(old);
        assert!(
            rt_array_len(old) == 2 && data.read() == first && data.add(1).read() == !first,
            "old snapshot changed"
        );
    }
}

/// Lend an array that must still have one owner when the edit returns.
/// Native tests and Miri use the runtime allocation. Kani keeps the
/// metadata typed, so it can resolve callbacks without a symbolic heap.
pub(super) fn with_slots<const CAP: usize>(
    bytes: &[u8],
    ops: ElemOps,
    shared: bool,
    body: impl FnOnce(*mut BufferHeader),
) {
    assert!(!bytes.is_empty() && bytes.len() <= CAP);
    assert!(ops.elem_size == 1 && ops.elem_align == 1);
    assert!(ops.ownership == ElementOwnership::SHARED_LEAF);
    let offset = finch_abi::collections::array_data_offset(1);
    let size = offset + CAP;
    let align = align_of::<BufferHeader>();
    assert!(
        compute_array_layout(CAP, ops).is_some_and(|(data, layout)| {
            data == offset && layout.size() == size && layout.align() == align
        }),
        "the byte fixture must match the heap layout"
    );

    // An ordinary C struct would hide a one-byte overrun in its trailing
    // padding. Pack the storage, then prove its size and actual alignment
    // before using the typed pointer. Never borrow a packed field.
    #[cfg(kani)]
    #[repr(C, packed)]
    struct Storage<const N: usize> {
        header: BufferHeader,
        meta: ArrayMeta,
        values: [MaybeUninit<u8>; N],
    }
    #[cfg(kani)]
    let mut storage = Storage::<CAP> {
        header: BufferHeader::new_local(&ARRAY_ACYCLIC_DESC, 0, CAP),
        meta: ArrayMeta {
            ops,
            data_offset: offset,
            total_alloc_size: size,
            alloc_align: align,
        },
        values: [MaybeUninit::uninit(); CAP],
    };
    #[cfg(kani)]
    let buf = {
        let ptr = (&raw mut storage).cast::<BufferHeader>();
        assert!(size_of::<Storage<CAP>>() == size && offset_of!(Storage<CAP>, values) == offset);
        assert!(offset_of!(Storage<CAP>, meta) == size_of::<BufferHeader>());
        assert!(ptr.is_aligned(), "aligned byte array header");
        ptr
    };
    #[cfg(not(kani))]
    // SAFETY: The operations describe the bytes copied below.
    let buf = unsafe { rt_array_new(CAP, &ops) };

    // SAFETY: Both layouts have room for the initialized prefix. The
    // caller keeps one claim and may give a second one to the edit.
    unsafe {
        rt_array_data_ptr(buf)
            .cast_mut()
            .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        (*buf).len = bytes.len();
        if shared {
            (*buf).header.count.store(2, Relaxed);
        }
        body(buf);
        let meta = read_array_meta(buf);
        assert!(
            (*buf).header.strong_count(Relaxed) == 1,
            "array claim leaked"
        );
        assert!(
            (*buf).cap == CAP
                && meta.data_offset == offset
                && meta.total_alloc_size == size
                && meta.alloc_align == align,
            "the original array must keep its layout"
        );
        #[cfg(not(kani))]
        retire(buf);
    }
}

/// A full array can move, so it starts on the heap in both modes.
/// Otherwise the original survives as the result or as a snapshot.
///
/// # Safety
/// The edit consumes one claim and returns one claim on its result.
/// It must fit in `CAP` slots and may read the slot until the array moves.
// SAFETY: A replacement must be a heap array that `retire` can release.
pub(super) unsafe fn edit_one<const CAP: usize>(
    first: u8,
    copy: bool,
    full: bool,
    edit: impl FnOnce(*mut BufferHeader, *const u8) -> *mut BufferHeader,
) {
    let check = |old: *mut BufferHeader| {
        // SAFETY: The first slot is live on entry. Only a second claim
        // lets us read it after an edit that returns a new buffer.
        unsafe {
            let slot = rt_array_data_ptr(old);
            EVENTS.store(0, Relaxed);
            let next = edit(old, slot);
            assert!(
                (next != old) == copy || (full && !copy),
                "edit chose wrong storage"
            );
            if full || copy {
                retire(next);
            }
            if copy {
                assert!(
                    rt_array_len(old) == 1 && slot.read() == first,
                    "old snapshot changed"
                );
                if full {
                    retire(old);
                }
            }
        }
    };
    if full {
        // SAFETY: Initialize the only slot before publishing the length.
        unsafe {
            let old = rt_array_new(1, &BYTE_OPS);
            rt_array_data_ptr(old).cast_mut().write(first);
            (*old).len = 1;
            if copy {
                (*old).header.count.store(2, Relaxed);
            }
            check(old);
        }
    } else {
        with_slots::<CAP>(&[first], BYTE_OPS, copy, check);
    }
}
