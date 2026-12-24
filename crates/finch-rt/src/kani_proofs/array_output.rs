//! Exercise a single live array through the same publication boundary as
//! stream collection and parallel map. The caller keeps a separate claim,
//! so final release inside the bounded fixture would be premature. Native
//! tests also exercise final destruction with actual reference elements.

use crate::arc::header::{rt_rc_dec, rt_rc_inc};
use crate::arc::obj_claim::Claim;
use crate::collections::array::{
    ARRAY_ACYCLIC_DESC, ArrayMeta, array_elem_ops_copy, array_elem_ops_rc, array_free_storage_only,
    rt_array_get, rt_array_len,
};
use crate::stream::elem_box::{ElemBox, I64_OPS};
use crate::stream::pipe::{ArrayBuilder, finish_array, write_array_result};
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::Ordering::Relaxed;
#[cfg(kani)]
use finch_abi::ObjHeader;
use finch_abi::{BufferHeader, CallStatus};

#[cfg(kani)]
type Array = *mut BufferHeader;

#[cfg(kani)]
pub(crate) fn identity(result: &Result<Claim, ()>) -> Option<Array> {
    result.as_ref().ok().map(|array| array.as_ptr().cast())
}

// The status must distinguish failure from a successful empty array.
// The frame permits writing only this slot, including on cancellation.
#[cfg(kani)]
pub(crate) fn committed(expected: Option<Array>, slot: &MaybeUninit<Array>, status: u8) -> bool {
    if !kani::mem::can_dereference(slot.as_ptr()) {
        return false;
    }
    // SAFETY: The post-state contains an initialized pointer. It is only
    // compared here, never used as the address of a buffer.
    let written = unsafe { slot.assume_init_read() };
    match CallStatus::from_u8(status) {
        Some(CallStatus::Ok) => expected == Some(written),
        Some(CallStatus::Cancel) => expected.is_none() && written.is_null(),
        _ => false,
    }
}

#[cfg(kani)]
unsafe fn reject_drop(_: *mut ObjHeader) {
    panic!("the independent array owner is still live")
}

fn check_slot(empty: bool, cancelled: bool) {
    // The publication contract does not allocate. Keep a complete,
    // single-element array live under an independent stack owner so
    // allocation accounting is outside the frame of the operation.
    #[repr(C)]
    struct One {
        header: BufferHeader,
        meta: ArrayMeta,
        value: i64,
    }
    let storage = One {
        header: BufferHeader::new_local(&ARRAY_ACYCLIC_DESC, 1, 1),
        meta: ArrayMeta {
            ops: I64_OPS,
            data_offset: core::mem::offset_of!(One, value),
            total_alloc_size: core::mem::size_of::<One>(),
            alloc_align: core::mem::align_of::<One>(),
        },
        value: 7,
    };
    let mut slot = MaybeUninit::new(ptr::dangling_mut());
    let raw = if empty || cancelled {
        ptr::null_mut()
    } else {
        (&raw const storage).cast_mut().cast::<BufferHeader>()
    };
    let result = if cancelled {
        Err(())
    } else {
        // SAFETY: The caller holds the original claim for the entire
        // operation. The function receives a separate, transferable one.
        Ok(unsafe { Claim::retain(raw.cast()) })
    };
    let status = write_array_result(result, &mut slot);
    // SAFETY: The slot started initialized, even if a mutant skipped the write.
    let array = unsafe { slot.assume_init() };
    assert!(
        array == raw,
        "the result slot must receive exactly the published pointer"
    );
    let expected_status = if cancelled {
        CallStatus::Cancel
    } else {
        CallStatus::Ok
    };
    assert!(
        status == expected_status.as_u8(),
        "empty success must not be confused with cancellation"
    );
    if !array.is_null() {
        assert_eq!(storage.header.header.strong_count(Relaxed), 2);
        // SAFETY: The slot holds exactly the claim transferred by the
        // call. Returning it leaves the original stack owner in place.
        unsafe { rt_rc_dec(array.cast()) };
    }
    assert_eq!(storage.header.header.strong_count(Relaxed), 1);
    #[cfg(kani)]
    {
        kani::cover!(
            cancelled && array.is_null(),
            "cancel clears an existing slot"
        );
        kani::cover!(
            !cancelled && array.is_null(),
            "success with the empty sentinel"
        );
        kani::cover!(!array.is_null(), "transfer a live allocation");
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::stream::pipe::write_array_result)
)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, reject_drop)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_array_output_contract() {
    #[cfg(kani)]
    check_slot(kani::any(), kani::any());
    #[cfg(not(kani))]
    {
        check_slot(true, false);
        check_slot(false, false);
        check_slot(false, true);
    }
}

fn publish(value: u8, cancelled: bool, omitted: bool) {
    let mut batch = ArrayBuilder::new(array_elem_ops_copy::<u8>(), false, 0);
    // SAFETY: The item and operations both specify a plain byte.
    unsafe { batch.push(ElemBox::scalar(value)) };
    let original = batch.buffer();
    assert!(!original.is_null(), "a live scalar must allocate an array");
    // SAFETY: The builder still holds its live buffer. Acquire an independent
    // owner to observe both the accepted and declined paths.
    unsafe { rt_rc_inc(original.cast()) };
    let marker = ptr::dangling_mut();
    let mut out = marker;
    let slot = if omitted {
        ptr::null_mut()
    } else {
        &raw mut out
    };
    let result = if cancelled {
        drop(batch);
        Err(())
    } else {
        Ok(batch)
    };
    // SAFETY: The provided slot is writable and disjoint from the array.
    let status = unsafe { finish_array(result, slot) };
    let accepted = !omitted && !cancelled;
    let expected = if omitted {
        marker
    } else if cancelled {
        ptr::null_mut()
    } else {
        original
    };
    assert!(out == expected, "publication must honor the caller's slot");
    let expected_status = if cancelled {
        CallStatus::Cancel
    } else {
        CallStatus::Ok
    };
    assert!(
        status == expected_status.as_u8(),
        "omitting the slot must preserve completion status"
    );
    // SAFETY: The observer keeps the original allocation live through
    // inspection. Only an actual recipient may release a second claim.
    unsafe {
        let owners = (*original).header.strong_count(Relaxed);
        assert!(
            owners == 1 + usize::from(accepted),
            "only a published array may have a second owner"
        );
        assert_eq!(rt_array_len(original), 1);
        let mut read = !value;
        rt_array_get(original, 0, &raw mut read);
        assert!(
            read == value,
            "publication must preserve the scalar payload"
        );
        if accepted {
            rt_rc_dec(out.cast());
        }
        assert_eq!((*original).header.strong_count(Relaxed), 1);
        array_free_storage_only(original.cast());
    }
    #[cfg(kani)]
    {
        kani::cover!(accepted && value == u8::MAX, "live output transferred once");
        kani::cover!(
            !cancelled && omitted && value == 0,
            "unwanted output released"
        );
        kani::cover!(cancelled && !omitted, "cancelled after a partial result");
        kani::cover!(cancelled && omitted, "cancellation with no output");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, reject_drop)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(kani, kani::stub(crate::trap::at_caller, super::array::reject_bounds))]
pub(super) fn proof_array_builder_publication() {
    #[cfg(kani)]
    publish(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    for cancelled in [false, true] {
        for omitted in [false, true] {
            publish(0, cancelled, omitted);
            publish(u8::MAX, cancelled, omitted);
        }
    }
}

/// Never perform a mismatched push, even in a negative test. Equal width
/// does not make scalar bytes a reference. Storage checks are necessary
/// but do not identify every possible type-erased aggregate.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, reject_drop)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
pub(super) fn proof_array_item_storage() {
    #[cfg(kani)]
    let word: i64 = kani::any();
    #[cfg(not(kani))]
    let word = i64::MIN;
    let scalar = ElemBox::scalar(word);
    let handles = array_elem_ops_rc();
    assert_eq!(handles.elem_size, I64_OPS.elem_size);
    assert_eq!(handles.elem_align, I64_OPS.elem_align);
    assert!(scalar.compatible_storage(&I64_OPS));
    assert!(
        !scalar.compatible_storage(&handles),
        "a scalar cannot supply a handle claim"
    );
    assert!(
        !scalar.compatible_storage(&array_elem_ops_copy::<[i64; 2]>()),
        "different sizes must be rejected"
    );
    assert!(
        !scalar.compatible_storage(&array_elem_ops_copy::<[u8; 8]>()),
        "a byte array lacks word alignment"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            word == 0 && !scalar.compatible_storage(&handles),
            "zero is still scalar"
        );
        kani::cover!(
            word == -1 && scalar.compatible_storage(&I64_OPS),
            "all scalar bits set"
        );
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_array_output_contract();
    proof_array_builder_publication();
    proof_array_item_storage();
}

#[test]
fn array_ownership_cases() {
    smoke();
}
