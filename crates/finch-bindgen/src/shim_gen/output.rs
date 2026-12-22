// Embedded verbatim in the generated crate. Output slots are uninitialized.

/// # Safety
/// The active slot is live, writable, exclusive and holds no value to drop.
// SAFETY: The call frame lends one output slot of the declared ABI type.
// KANI: proof_shim_output
#[cfg_attr(kani, kani::requires(kani::mem::can_write(out)))]
pub(super) unsafe fn write<T>(out: *mut T, value: T) {
    if out.is_null() || !out.is_aligned() {
        std::process::abort();
    }
    // SAFETY: The caller supplies writable storage. Never read its old bytes.
    // KANI: proof_shim_output
    unsafe { out.write(value) };
}

/// # Safety
/// For Some, out satisfies write's contract. For None it can even be null.
// SAFETY: The caller supplies storage for the active result only.
// KANI: proof_shim_output
#[cfg_attr(kani, kani::requires(value.is_none() || kani::mem::can_write(out)))]
pub(super) unsafe fn optional<T>(out: *mut T, value: Option<T>) -> u8 {
    match value {
        Some(v) => {
            // SAFETY: Some selects the live payload slot.
            // KANI: proof_shim_output
            unsafe { write(out, v) };
            1
        }
        None => 0,
    }
}
