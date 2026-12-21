//! C ABI shared with finch-rt/src/ffi/rust_runtime.rs. Neither library
//! needs to know how the other lays out an executor or a Rust future.

pub(crate) type Callback = extern "C" fn(u64);

// SAFETY: The timer and pool take integers and a non-null C callback
// callable on any thread. The originating task returns its timer token.
// The cancellation selector may be null to query that task.
// KANI: proof_host_registration
unsafe extern "C" {
    #[link_name = "rt_rust_timer_after"]
    pub(crate) safe fn timer(nanos: u64, key: u64, fire: Callback) -> u64;
    #[link_name = "rt_rust_timer_cancel"]
    pub(crate) safe fn cancel_timer(id: u64);
    #[link_name = "rt_rust_submit"]
    pub(crate) safe fn submit(key: u64, run: Callback) -> i32;
    fn rt_cancel_is_requested(task: *mut core::ffi::c_void) -> u8;
}

pub(crate) fn cancelled() -> bool {
    // SAFETY: A null task selects the current Finch task. The runtime
    // neither reads a foreign pointer nor retains one across this call.
    // KANI: proof_current_task_cancellation
    unsafe { rt_cancel_is_requested(core::ptr::null_mut()) != 0 }
}
