//! Foreign Function Interface (FFI) native call bridge and borrow pinning.

pub mod bridge;
pub(crate) mod future;
mod rust_runtime;
pub use future::rt_ffi_call_async;
pub use rust_runtime::{rt_rust_submit, rt_rust_timer_after, rt_rust_timer_cancel};
mod buffer;
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) use buffer::output_slot;
pub(crate) use buffer::{Input, borrow_finch_string, write_out_slot, write_out_slot_with};

pub use bridge::{
    FfiBorrowGuard, FfiCallOutcome, FfiCallRecord, call_blocking_owned, call_direct, rt_ffi_call,
    rt_ffi_call_blocking, rt_ffi_call_joined,
};
