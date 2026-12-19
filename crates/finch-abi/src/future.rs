// The generated Rust package embeds this file verbatim. Use only C-compatible
// fields. The future, Waker and Rust types never leave that package.

/// One poll or cancellation on the worker that owns this green thread.
/// Only `state` survives from one native invocation to the next. `args` points
/// into the suspended task's call record, with the scalar result at offset 0.
#[repr(C)]
pub struct FutureStep {
    pub args: *mut core::ffi::c_void,
    pub state: *mut core::ffi::c_void,
    pub task: u64,
    /// Zero requests destruction without polling. A live registration
    /// always has a nonzero generation, including after wraparound.
    pub generation: u64,
    /// This is the only operation available to a cloned foreign waker.
    pub wake: extern "C" fn(u64, u64),
}

pub const READY: i32 = 0;
/// Local to this protocol. A Rust `Result::Err` is a normal READY payload.
pub const PENDING: i32 = 1;
pub const CANCELLED: i32 = 2;

const _: () = {
    assert!(core::mem::offset_of!(FutureStep, args) == 0);
    assert!(core::mem::size_of::<FutureStep>() == 40);
};
