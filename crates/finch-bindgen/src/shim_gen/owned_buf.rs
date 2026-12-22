// Embedded verbatim in the generated crate.
use super::__finch_free_guard::{FreeBufDecision, classify_free_buf_args};

// Only the prefix has to be initialized. The remainder is spare capacity.
// Original allocator, exact layout and sole ownership remain ABI obligations.
#[cfg(kani)]
fn returned_storage(ptr: *mut u8, len: usize, cap: usize) -> bool {
    len <= cap
        && cap <= isize::MAX as usize
        && (cap == 0
            || (!ptr.is_null()
                && kani::mem::can_write(core::ptr::slice_from_raw_parts_mut(ptr, cap))
                && (len == 0
                    || kani::mem::can_dereference(core::ptr::slice_from_raw_parts(ptr, len)))))
}

/// C-ABI transfer record for an owned Rust String or Vec<u8> buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinchOwnedBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

pub(super) fn transfer(bytes: Vec<u8>) -> FinchOwnedBuf {
    let mut md = core::mem::ManuallyDrop::new(bytes);
    let len = md.len();
    let cap = md.capacity();
    let ptr = md.as_mut_ptr();
    FinchOwnedBuf { ptr, len, cap }
}

/// # Safety
/// The input is the unchanged, unclaimed record from transfer or an empty
/// sentinel. No outstanding borrow may survive reclaiming the allocation.
// SAFETY: The sole owner hands back this allocator's original allocation.
// KANI: proof_shim_owned_buffer
#[cfg_attr(kani, kani::requires(returned_storage(ptr, len, cap)))]
pub(super) unsafe fn reclaim(ptr: *mut u8, len: usize, cap: usize) -> Vec<u8> {
    match classify_free_buf_args(ptr.is_null(), len, cap) {
        FreeBufDecision::NoOp => Vec::new(),
        FreeBufDecision::AbortInvalid => std::process::abort(),
        FreeBufDecision::FreeVec => {
            // SAFETY: The guard checks pointer and size bounds. The caller
            // supplies the exact original allocation and both lengths.
            // KANI: proof_shim_owned_buffer
            unsafe { Vec::from_raw_parts(ptr, len, cap) }
        }
    }
}
