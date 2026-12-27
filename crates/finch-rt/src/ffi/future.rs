//! Drive a Rust future from its owning Finch task. A poll uses the worker's
//! native stack. Waiting always happens back on the task stack, so
//! another task can reuse the native stack while this one is suspended.

use core::ffi::c_void;
use finch_abi::future::{CANCELLED, FutureStep, PENDING, READY};

use super::bridge::call_direct;
use crate::sched::{NativeThunkFn, current_task, yield_current_task};
use crate::sync::{TaskId, WaitResult, WaiterHandle, scheduler_hooks};

/// Safe from any thread. No raw pointer, borrowed buffer, future or task
/// reference can escape in the foreign waker. Stale generations are ignored.
extern "C" fn wake(task: u64, generation: u64) {
    if generation != 0 {
        scheduler_hooks().wake_waiter(&WaiterHandle {
            task_id: TaskId(task),
            generation,
        });
    }
}

/// Reject a wrapper that would resume with an uninitialized result, strand
/// an owned future, or poll again after cancellation. Codegen traps errors.
pub(crate) fn validate_step(status: i32, cancelling: bool, state_live: bool) -> i32 {
    match (status, cancelling, state_live) {
        (READY, false, false) | (PENDING, false, true) | (CANCELLED, true, false) => status,
        _ => -libc::EPROTO,
    }
}

/// The argument/result area belongs to the suspended caller. The wrapper
/// alone interprets the state pointer and frees it on both terminal paths.
pub(crate) fn step(
    frame: &mut FutureStep,
    generation: u64,
    invoke: impl FnOnce(*mut c_void) -> i32,
) -> i32 {
    frame.generation = generation;
    let status = invoke(core::ptr::from_mut(frame).cast());
    validate_step(status, generation == 0, !frame.state.is_null())
}

fn drive(args: *mut c_void, mut invoke: impl FnMut(*mut c_void) -> i32) -> i32 {
    let hooks = scheduler_hooks();
    let mut frame = FutureStep {
        args,
        state: core::ptr::null_mut(),
        task: hooks.current_task_id().0,
        generation: 0,
        wake,
    };
    loop {
        if hooks.check_interruption().is_some() {
            // Even cancellation before poll 1 must take and drop any Rust
            // boxes whose ownership the caller already transferred.
            return step(&mut frame, 0, invoke);
        }

        // Publish before polling. A synchronous wake from inside poll is
        // recorded and consumed by park_waiter without ever going to sleep.
        let wait = hooks.create_waiter();
        let status = step(&mut frame, wait.generation, &mut invoke);
        if status != PENDING {
            hooks.retire_waiter(&wait);
            return status;
        }
        // A wake during poll is consumed synchronously by park_waiter.
        // Remember it so Pending can still give another ready task a turn.
        let already_notified = !hooks.wait_is_pending(wait);
        let outcome = hooks.park_waiter(&wait, true);
        hooks.retire_waiter(&wait);
        if let WaitResult::Interrupted(_) = outcome {
            return step(&mut frame, 0, invoke);
        }
        // Never yield inside poll on the shared native stack. At this
        // point the native call has returned and the old wait is retired.
        if already_notified || current_task().is_some_and(|task| task.is_yield_requested()) {
            yield_current_task();
        }
    }
}

/// Drive an imported async function to readiness or cancellation. Only a
/// READY return initializes the caller's output slots.
///
/// # Safety
/// `args` points to a stable, writable call record. The companion thunk
/// must accept a `FutureStep` and keep all borrows inside this invocation.
/// It must destroy its state synchronously before either terminal return.
// SAFETY: Generated callers own the fixed frame and select the matching thunk.
// KANI: proof_ffi_async_step
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_ffi_call_async(thunk: Option<NativeThunkFn>, args: *mut c_void) -> i32 {
    let Some(thunk) = thunk.filter(|_| !args.is_null()) else {
        return -libc::EINVAL;
    };
    drive(args, |frame| {
        // SAFETY: step lends its live frame exclusively to this invocation.
        // The thunk and args satisfy the contract above and never migrate.
        // KANI: proof_ffi_async_step
        unsafe { call_direct(thunk, frame) }.status
    })
}
