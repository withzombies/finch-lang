//! A batch owns its elements until either the caller takes the buffer or
//! the completed, incomplete or cancelled builder drops.
use super::*;
use crate::arc::header::rt_rc_dec;
use crate::arc::rt_handle::{HandleDesc, new_handle};
use crate::collections::array::{array_elem_ops_copy, rt_array_get, rt_array_len};
use crate::collections::array_par::rt_array_par_map;
use crate::scope::{
    BodyOutcome, Cancellation, CancellationError, WithCancellationOutcome, with_cancellation,
};
use crate::stream::{rt_stream_to_array, with_internal_scope};
use core::ptr;
use finch_abi::ObjHeader;

static TRACKED: HandleDesc<Arc<()>> = HandleDesc::new(0x5003_0002);

#[cfg(test)]
fn tracked_array(owner: &Arc<()>) -> ArrayBuilder {
    let ops = array_elem_ops_rc();
    let raw = new_handle(&TRACKED, owner.clone());
    let mut batch = ArrayBuilder::new(ops, false, 0);
    // SAFETY: The new handle contributes one owned ARC slot, exactly the
    // type described by both the box and the destination.
    unsafe {
        let item = ElemBox::from_owned((&raw const raw).cast(), ops);
        assert!(item.compatible_storage(&ops));
        assert!(!item.compatible_storage(&array_elem_ops_copy::<i64>()));
        batch.push(item);
    }
    assert_eq!(Arc::strong_count(owner), 2);
    batch
}

#[test]
fn delivered_array_transfers_its_child_and_a_declined_array_releases_it() {
    let owner = Arc::new(());
    let array = tracked_array(&owner);
    let mut slot = MaybeUninit::uninit();
    // SAFETY: The success path initializes the slot. Array get returns
    // a separate ARC claim. Release both of the recipient's claims.
    unsafe {
        assert_eq!(
            finish_array(Ok(array), slot.as_mut_ptr()),
            CallStatus::Ok.as_u8()
        );
        let out = slot.assume_init();
        assert_eq!(rt_array_len(out), 1);
        let mut retained = ptr::null_mut::<ObjHeader>();
        rt_array_get(out, 0, (&raw mut retained).cast());
        assert!(!retained.is_null());
        rt_rc_dec(out.cast());
        assert_eq!(Arc::strong_count(&owner), 2);
        rt_rc_dec(retained);
    }
    assert_eq!(Arc::strong_count(&owner), 1);

    let declined = tracked_array(&owner);
    // SAFETY: The caller supplies no output and receives no claim.
    assert_eq!(
        unsafe { finish_array(Ok(declined), ptr::null_mut()) },
        CallStatus::Ok.as_u8()
    );
    assert_eq!(Arc::strong_count(&owner), 1);
    drop(tracked_array(&owner));
    assert_eq!(Arc::strong_count(&owner), 1);
}

#[test]
fn cancellation_during_drain_releases_the_pending_array_and_clears_the_slot() {
    let token = Cancellation::new();
    let owner = Arc::new(());
    let state = with_cancellation(&token, None, |_| {
        let stop = token.clone();
        let result = with_internal_scope(|scope| {
            scope.register_on_cancel(Arc::new(move || stop.cancel()));
            Ok(tracked_array(&owner))
        });
        assert!(result.is_err());
        assert_eq!(Arc::strong_count(&owner), 1);
        let mut out = ptr::dangling_mut();
        // SAFETY: The writable slot is a sentinel, never a claim.
        let status = unsafe { finish_array(result, &raw mut out) };
        assert_eq!(status, CallStatus::Cancel.as_u8());
        assert!(out.is_null());
        BodyOutcome::<(), ()>::Result(Ok(()))
    });
    assert_eq!(
        state,
        WithCancellationOutcome::Result(Err(CancellationError::Cancelled))
    );
}

#[test]
fn scalar_sizes_and_handle_operations_are_not_interchangeable() {
    let scalar = ElemBox::scalar(17_i64);
    let ops = array_elem_ops_copy::<i64>();
    let handles = array_elem_ops_rc();
    assert_eq!(ops.elem_size, handles.elem_size);
    assert_eq!(ops.elem_align, handles.elem_align);
    assert!(!scalar.compatible_storage(&handles));
    assert!(!scalar.compatible_storage(&array_elem_ops_copy::<[u8; 8]>()));
    assert!(!ElemBox::scalar(1_u8).compatible_storage(&ops));

    // Exercise only valid pushes, including a zero-sized element, heap
    // alignment and enough items to grow the first four-slot allocation.
    macro_rules! check {
        ($ty:ty, $value:expr) => {{
            let ops = array_elem_ops_copy::<$ty>();
            let mut batch = ArrayBuilder::new(ops, false, 0);
            for _ in 0..7 {
                let item = ElemBox::scalar($value);
                assert!(item.compatible_storage(&ops));
                // SAFETY: The scalar and its table use the exact same type.
                unsafe { batch.push(item) };
            }
            // SAFETY: The batch contains seven initialized elements. The
            // last element is copied into matching storage before release.
            unsafe {
                let arr = batch.finish();
                assert_eq!(rt_array_len(arr), 7);
                let mut slot = MaybeUninit::<$ty>::uninit();
                rt_array_get(arr, 6, slot.as_mut_ptr().cast());
                assert_eq!(slot.assume_init(), $value);
                rt_rc_dec(arr.cast());
            }
        }};
    }
    check!((), ());
    check!(u8, u8::MAX);
    check!(i64, i64::MIN);
    check!(u128, u128::MAX);
}

#[test]
fn the_two_array_abis_agree_on_null_slots_and_distinguish_empty_from_cancel() {
    let ops = array_elem_ops_copy::<i64>();
    for omitted in [false, true] {
        let marker = ptr::dangling_mut();
        let mut out = marker;
        let slot = |p| if omitted { ptr::null_mut() } else { p };
        // SAFETY: The null stream is empty, a null map callback cancels,
        // and a supplied slot is valid. The marker is never dereferenced.
        unsafe {
            let empty = rt_stream_to_array(ptr::null_mut(), &ops, false, slot(&raw mut out));
            assert_eq!(empty, CallStatus::Ok.as_u8());
            assert_eq!(out, if omitted { marker } else { ptr::null_mut() });
            out = marker;
            let cancelled = rt_array_par_map(
                ptr::null(),
                1,
                true,
                ptr::null(),
                ptr::null_mut(),
                &ops,
                &ops,
                false,
                slot(&raw mut out),
            );
            assert_eq!(cancelled, CallStatus::Cancel.as_u8());
            assert_eq!(out, if omitted { marker } else { ptr::null_mut() });
        }
    }
}
