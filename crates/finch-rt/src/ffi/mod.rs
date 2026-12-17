//! Foreign Function Interface (FFI) native call bridge and borrow pinning.

pub mod bridge;

pub use bridge::{
    FfiBorrowGuard, FfiCallOutcome, FfiCallRecord, call_blocking_owned, call_direct, rt_ffi_call,
    rt_ffi_call_blocking,
};
