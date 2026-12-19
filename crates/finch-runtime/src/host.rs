//! C ABI shared with finch-rt/src/ffi/rust_runtime.rs. Neither library
//! needs to know how the other lays out an executor or a Rust future.

pub(crate) type Callback = extern "C" fn(u64);

// SAFETY: Only integers and non-null functions receiving integer keys
// cross these entry points. A callback must be callable from any thread.
// The private timer token always goes back to the poller that created it.
#[cfg(not(test))]
unsafe extern "C" {
    #[link_name = "rt_rust_timer_after"]
    pub(crate) safe fn timer(nanos: u64, key: u64, fire: Callback) -> u64;
    #[link_name = "rt_rust_timer_cancel"]
    pub(crate) safe fn cancel_timer(id: u64);
    #[link_name = "rt_rust_submit"]
    pub(crate) safe fn submit(key: u64, run: Callback) -> i32;
    fn rt_cancel_is_requested(task: *mut core::ffi::c_void) -> u8;
}

#[cfg(not(test))]
pub(crate) fn cancelled() -> bool {
    // SAFETY: A null task selects the current Finch task. The runtime
    // neither reads a foreign pointer nor retains one across this call.
    unsafe { rt_cancel_is_requested(core::ptr::null_mut()) != 0 }
}

#[cfg(test)]
pub(crate) use crate::tests::host::{cancel_timer, cancelled, submit, timer};
