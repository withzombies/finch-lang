// Embedded verbatim in the generated crate.
use super::__finch_free_guard::{FreeBufDecision, classify_free_buf_args};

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
