// Embedded verbatim in the binding crate, and used by Miri and Kani.
// Only the generated function that created this allocation can poll it.
use core::{ffi::c_void, pin::Pin};
use std::boxed::Box;

// Null creates a new future. A resumed or cancelled one must have room
// for this concrete type. The scheduler supplies type identity and pinning.
#[cfg(kani)]
pub(super) fn valid_slot<T>(slot: *mut c_void) -> bool {
    let ptr = slot.cast::<T>();
    ptr.is_null()
        || (ptr.is_aligned() && (core::mem::size_of::<T>() == 0 || kani::mem::is_inbounds(ptr)))
}

/// Initialize once, keep the value pinned through every visit, and drop
/// in place at the first terminal visit. The caller decides when to end.
///
/// # Safety
/// The slot is initially null. For the same call every visit must have
/// the same T, with a live owner for every borrow in T. Visits never race
/// or re-enter, and the caller must finish before releasing those owners.
// SAFETY: Bindgen instantiates this with exactly one concrete future per export.
// KANI: proof_async_future_slot
#[cfg_attr(kani, kani::requires(valid_slot::<T>(*slot)))]
pub(super) unsafe fn visit<T>(
    slot: &mut *mut c_void,
    create: impl FnOnce() -> T,
    finish: impl FnOnce(Pin<&mut T>) -> bool,
) -> bool {
    if slot.is_null() {
        *slot = Box::into_raw(Box::new(create())).cast();
    }
    let ptr = slot.cast::<T>();
    // SAFETY: The slot owns a live Box<T>. There is only one poll at a time.
    // This allocation stays at the same address until it is dropped in place.
    // KANI: proof_async_future_slot
    let pinned = unsafe { Pin::new_unchecked(&mut *ptr) };
    if !finish(pinned) {
        return false;
    }
    *slot = core::ptr::null_mut();
    // SAFETY: The pin's borrow ended above. Reclaim this exact allocation
    // once. Box drops its contents in place, including for !Unpin futures.
    // KANI: proof_async_future_slot
    unsafe { drop(Box::from_raw(ptr)) };
    true
}
