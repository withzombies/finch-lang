//! Constant-time byte comparison and volatile in-place secret buffer erasure
//! C-ABI intrinsics for Finch (`stdlib/mem/mem.finch`).
//!
//! Zero external crate dependencies: compiled unconditionally and verified
//! directly under Miri (Stacked + Tree Borrows) and Kani.

use crate::batteries::input::{ExclusiveBytes, NewBytes, buffer_export};
use finch_abi::{BufferHeader, EMPTY_BUFFER_HANDLE};

use crate::arc::header::rt_rc_inc;
use crate::batteries::wire::{ct_eq_slices, volatile_zero_bytes, wipe_u8_array_in_place_if_unique};
use crate::collections::array::{array_bytes, array_from_slice, array_meta_ptr};

buffer_export! {
    /// Compares two Finch `[UInt8]` / `String` handles in constant time with
    /// respect to byte contents using branchless XOR and `core::hint::black_box`.
    ///
    /// Returns `1` when lengths and all bytes are equal, `0` otherwise.
    #[builtin("mem", Allocate)]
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
#[builtin("mem", Allocate)]
#[unsafe(no_mangle)]
// KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
pub unsafe extern "C" fn rt_mem_wipe_handle(buf: ExclusiveBytes) -> i64 {
    // SAFETY: Caller guarantees `buf` is null or a live `BufferHeader`.
    // KANI: proof_batteries_mem_ct_eq_and_volatile_wipe
    unsafe { wipe_u8_array_in_place_if_unique(buf) }
}

/// The release callback for a byte of a secret array. An array releases every
/// element before it frees its storage, so the last release overwrites them.
/// The write is volatile, so the compiler must keep it although nobody reads
/// the storage again.
///
/// # Safety
/// `slot` must be valid for a write of one byte.
// KANI: proof_batteries_mem_secret_bytes
pub(crate) unsafe extern "C" fn wipe_byte(slot: *mut u8) {
    // SAFETY: The array owns this initialized byte and gives it up.
    // KANI: proof_batteries_mem_secret_bytes
    unsafe { volatile_zero_bytes(slot, 1) }
}

/// Returns an owned `[UInt8]` with the bytes of `buf` whose storage is
/// overwritten when its last owner releases it. It is `buf` itself if that has
/// one owner, and a copy otherwise. An array copied from the result by an edit
/// or a slice keeps this property. One moved to larger storage leaves its old
/// storage as it was.
///
/// # Safety
/// `buf` must be null or a live Finch `[UInt8]` array. If it has one owner,
/// nobody else may read it during the call.
#[builtin("mem", Allocate)]
#[unsafe(no_mangle)]
// KANI: proof_batteries_mem_secret_bytes
pub unsafe extern "C" fn rt_mem_secret_bytes(buf: ExclusiveBytes) -> NewBytes {
    let slot = buf.cast_const();
    // SAFETY: The caller keeps the array live. Only an array without another
    // owner is changed, so nobody can read its metadata at the same time. The
    // new callback accepts every byte and leaves the layout as it is.
    // KANI: proof_batteries_mem_secret_bytes_copy
    unsafe {
        let bytes = array_bytes(&slot, 1);
        if bytes.is_empty() {
            return EMPTY_BUFFER_HANDLE.cast();
        }
        let mut array = buf.cast::<BufferHeader>();
        if (*array).is_uniquely_owned() {
            rt_rc_inc(buf);
        } else {
            array = array_from_slice(bytes);
        }
        (*array_meta_ptr(array)).ops.release = Some(wipe_byte);
        array.cast()
    }
}
