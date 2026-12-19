//! Non-parking entry points for the `finch-runtime` Rust adapter library.
//!
//! Calls originate on the worker's native stack, so they can submit work
//! but cannot park. A callback receives only its originating library's
//! integer key. That library owns all Rust objects behind the key and can
//! revoke a queued job or ignore a late notification without an FFI borrow.

use crate::sched::{
    TimerToken, blocking_pool::BlockingError, current_task, worker::active_runtime_inner,
};
use std::time::Duration;

type Notify = extern "C" fn(u64);

/// Arm a one-shot poller timer for this task. Zero means registration failed.
/// The callback may race the return to the caller. Never block the poller.
#[unsafe(no_mangle)]
pub extern "C" fn rt_rust_timer_after(nanos: u64, key: u64, fire: Option<Notify>) -> u64 {
    let (Some(_), Some(runtime), Some(fire)) = (current_task(), active_runtime_inner(), fire)
    else {
        return 0;
    };
    runtime
        .poller
        .schedule_callback_timer(Duration::from_nanos(nanos), Box::new(move || fire(key)))
        .map_or(0, |timer| timer.id)
}

/// Cancel on the task that armed the timer. A callback that already won
/// the race may still arrive, so the adapter retires the key first.
#[unsafe(no_mangle)]
pub extern "C" fn rt_rust_timer_cancel(id: u64) {
    if id != 0
        && current_task().is_some()
        && let Some(runtime) = active_runtime_inner()
    {
        runtime.poller.cancel_timer(TimerToken { id });
    }
}

/// Submit a fully owned Rust job. Return 0 for accepted, 1 for temporary
/// saturation and -1 for no available executor. No waiting for queue space.
#[unsafe(no_mangle)]
pub extern "C" fn rt_rust_submit(key: u64, run: Option<Notify>) -> i32 {
    let (Some(_), Some(runtime), Some(run)) = (current_task(), active_runtime_inner(), run) else {
        return -1;
    };
    match runtime.blocking_pool.submit(move || run(key)) {
        Ok(_) => 0,
        Err(BlockingError::QueueFull) => 1,
        Err(BlockingError::ShutDown | BlockingError::Cancelled) => -1,
    }
}
