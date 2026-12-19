//! Constant-time byte comparison and volatile in-place secret buffer erasure
//! C-ABI intrinsics for Finch (`stdlib/mem/mem.finch`).
//!
//! Zero external crate dependencies: compiled unconditionally and verified
//! directly under Miri (Stacked + Tree Borrows) and Kani.

use crate::batteries::input::buffer_export;
use finch_abi::ObjHeader;

use crate::batteries::wire::{ct_eq_slices, wipe_u8_array_in_place_if_unique};

buffer_export! {
    /// Compares two Finch `[UInt8]` / `String` handles in constant time with
    /// respect to byte contents using branchless XOR and `core::hint::black_box`.
    ///
    /// Returns `1` when lengths and all bytes are equal, `0` otherwise.
    fn rt_mem_ct_eq(a: bytes, b: bytes) -> i64 => mem_ct_eq;
}

fn mem_ct_eq(a_bytes: &[u8], b_bytes: &[u8]) -> i64 {
    i64::from(ct_eq_slices(a_bytes, b_bytes))
}

/// Overwrites all live bytes of a uniquely owned (`strong == 1`) Finch `[UInt8]`
/// buffer with `0u8` using `core::ptr::write_volatile` + a `SeqCst` compiler fence.
///
/// Returns `1` if the buffer was empty or scrubbed in place, and `0` if the
/// buffer is shared (`strong > 1`) or not a `[UInt8]` array (so the caller can
/// drop its reference and replace with a fresh zeroed buffer without mutating
/// shared CoW aliases).
///
/// # Safety
/// `buf` must be null or a valid live Finch `BufferHeader`.
#[unsafe(no_mangle)]
// KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
pub unsafe extern "C" fn rt_mem_wipe_handle(buf: *mut ObjHeader) -> i64 {
    // SAFETY: Caller guarantees `buf` is null or a live `BufferHeader`.
    // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
    unsafe { wipe_u8_array_in_place_if_unique(buf) }
}
