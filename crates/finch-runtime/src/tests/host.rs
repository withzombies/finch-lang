//! A deterministic host. In unit tests link the exported C names to the SDK's
//! actual imports. Kani substitutes only these four foreign callees, with one
//! request per trace. The native tests drive the callback queue across threads.

use crate::host::Callback;
use std::cell::Cell;

thread_local! {
    #[cfg(kani)]
    static QUEUE: Cell<Option<(u64, Callback)>> = const { Cell::new(None) };
    #[cfg(not(kani))]
    static QUEUE: std::cell::RefCell<Vec<(u64, Callback)>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(crate) static STOPS: Cell<u8> = const { Cell::new(0) };
    pub(crate) static STOPPED: Cell<Option<u64>> = const { Cell::new(None) };
    pub(crate) static TIMER: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    pub(crate) static TOKEN: Cell<u64> = const { Cell::new(1 << 63) };
    pub(crate) static STATUS: Cell<i32> = const { Cell::new(0) };
    pub(crate) static SUBMITTED: Cell<Option<u64>> = const { Cell::new(None) };
    pub(crate) static CANCELLED: Cell<bool> = const { Cell::new(false) };
    pub(crate) static CURRENT_TASK: Cell<Option<bool>> = const { Cell::new(None) };
}

// SAFETY: The test executable supplies this C symbol instead of finch-rt.
// KANI: proof_host_registration
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rt_rust_timer_after(nanos: u64, key: u64, fire: Callback) -> u64 {
    TIMER.set(Some((nanos, key)));
    let token = TOKEN.get();
    if token != 0 {
        TOKEN.set(token.wrapping_add(1));
        if nanos == 1 {
            fire(key);
        } else {
            enqueue(key, fire);
        }
    }
    token
}

// SAFETY: Only the test executable exports this timer cancellation hook.
// KANI: proof_host_registration
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rt_rust_timer_cancel(id: u64) {
    STOPS.set(STOPS.get().saturating_add(1));
    STOPPED.set(Some(id));
}

// SAFETY: Only the test executable exports this pool hook.
// KANI: proof_host_registration
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rt_rust_submit(key: u64, run: Callback) -> i32 {
    SUBMITTED.set(Some(key));
    let status = STATUS.get();
    if status == 0 {
        enqueue(key, run);
    }
    status
}

// SAFETY: Only the test executable exports this hook. The pointer is never read.
// KANI: proof_current_task_cancellation
#[unsafe(no_mangle)]
pub(crate) extern "C" fn rt_cancel_is_requested(task: *mut core::ffi::c_void) -> bool {
    CURRENT_TASK.set(Some(task.is_null()));
    CANCELLED.get()
}

fn enqueue(key: u64, callback: Callback) {
    #[cfg(not(kani))]
    QUEUE.with_borrow_mut(|q| q.push((key, callback)));
    #[cfg(kani)]
    assert!(
        QUEUE.replace(Some((key, callback))).is_none(),
        "one pending registration"
    );
}

pub(crate) fn next() -> Option<(u64, Callback)> {
    #[cfg(not(kani))]
    {
        QUEUE.with_borrow_mut(|q| (!q.is_empty()).then(|| q.remove(0)))
    }
    #[cfg(kani)]
    {
        QUEUE.take()
    }
}
