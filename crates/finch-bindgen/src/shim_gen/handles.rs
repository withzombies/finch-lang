// Embedded verbatim in the generated crate. Null and alignment can be checked
// here. The argument and ARC protocols supply the type, liveness and aliasing.
fn check<T>(ptr: *const T) {
    if ptr.is_null() || !ptr.is_aligned() {
        std::process::abort();
    }
}

// A zero-sized Box has an aligned, non-null token but no allocation.
// Ownership and alias exclusion still come from the calling convention.
#[cfg(kani)]
fn live<T>(raw: *const u8) -> bool {
    let ptr = raw.cast::<T>();
    !ptr.is_null()
        && ptr.is_aligned()
        && (core::mem::size_of::<T>() == 0 || kani::mem::can_dereference(ptr))
}

/// # Safety
/// The handle must point to a live T, shared for the entire borrow.
// SAFETY: The binding holds the handle owner across this borrow.
// KANI: proof_shim_handle
#[cfg_attr(kani, kani::requires(live::<T>(raw)))]
pub(super) unsafe fn shared<'a, T>(raw: *const u8) -> &'a T {
    let ptr = raw.cast::<T>();
    check(ptr);
    // SAFETY: The caller supplies a live, shared T and check verifies alignment.
    // KANI: proof_shim_handle
    unsafe { &*ptr }
}

/// # Safety
/// The handle must point to a live T, exclusively accessible for the borrow.
// SAFETY: The binding requires exclusive access across this borrow.
// KANI: proof_shim_handle
#[cfg_attr(kani, kani::requires(live::<T>(raw)))]
pub(super) unsafe fn exclusive<'a, T>(raw: *mut u8) -> &'a mut T {
    let ptr = raw.cast::<T>();
    check(ptr);
    // SAFETY: The caller has exclusive access to the checked live T.
    // KANI: proof_shim_handle
    unsafe { &mut *ptr }
}

/// # Safety
/// The caller relinquishes one unconsumed Box::into_raw allocation of T.
// SAFETY: Either the consuming call or the final release owns the handle.
// KANI: proof_shim_handle
#[cfg_attr(kani, kani::requires(live::<T>(raw)))]
pub(super) unsafe fn take<T>(raw: *mut u8) -> Box<T> {
    let ptr = raw.cast::<T>();
    check(ptr);
    // SAFETY: The caller transferred the original allocation exactly once.
    // KANI: proof_shim_handle
    unsafe { Box::from_raw(ptr) }
}

/// # Safety
/// A non-null handle must satisfy take's transfer contract.
// SAFETY: Called only on final release, including the empty-handle sentinel.
// KANI: proof_shim_handle
#[cfg_attr(kani, kani::requires(raw.is_null() || live::<T>(raw)))]
pub(super) unsafe fn release<T>(raw: *mut u8) {
    if !raw.is_null() {
        // SAFETY: The final owner supplies the live box once.
        // KANI: proof_shim_handle
        drop(unsafe { take::<T>(raw) });
    }
}

/// # Safety
/// A non-null payload contains one initialized handle pointer.
// SAFETY: Final ARC release lends the live, aligned payload for this read.
// KANI: proof_shim_handle
#[cfg_attr(kani, kani::requires(slot.is_null() || live::<*mut u8>(slot)))]
pub(super) unsafe fn payload(slot: *mut u8) -> *mut u8 {
    if slot.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: The ARC payload holds an initialized pointer, read before teardown.
    // KANI: proof_shim_handle
    *unsafe { shared::<*mut u8>(slot) }
}
