//! Reuse one guarded worker stack for synchronous, stack-heavy Rust kernels.
//! No queue, thread hop or copy of a live task frame is involved. Do not use
//! this for parking a green task, polling a future or running user code.
//! Blocking functions also need the scheduler’s foreign-call protocol.

use std::cell::Cell;
use std::ffi::c_void;

use super::context::{NativeThunkFn, call_on_native_stack};
use super::worker::with_worker_native_stack;

pub(crate) struct Lease<'a>(&'a Cell<bool>);

pub(crate) fn claim(busy: &Cell<bool>) -> Option<Lease<'_>> {
    if busy.replace(true) {
        None
    } else {
        Some(Lease(busy))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct Call<F, R> {
    work: Option<F>,
    result: Option<R>,
}

/// # Safety
/// `raw` is the exclusive pointer to the live `Call<F, R>` in `dispatch`.
/// Neither the pointer nor any borrow of the call may escape.
// KANI: proof_native_stack_borrowed_call
#[inline(never)]
unsafe extern "C" fn invoke<F: FnOnce() -> R, R>(raw: *mut c_void) -> i32 {
    // SAFETY: The paired dispatcher passes this exact type and retains
    // ownership on the inactive stack until the synchronous return.
    // KANI: proof_native_stack_borrowed_call
    let call = unsafe { &mut *raw.cast::<Call<F, R>>() };
    let Some(work) = call.work.take() else {
        return -1;
    };
    call.result = Some(work());
    0
}

/// Keep the closure and result slots on the original stack. A large
/// scratch allocation belongs inside the closure, never in its captures.
pub(crate) fn dispatch<F: FnOnce() -> R, R>(
    work: F,
    run: impl FnOnce(NativeThunkFn, *mut c_void) -> i32,
) -> Option<R> {
    let mut call = Call {
        work: Some(work),
        result: None,
    };
    let status = run(invoke::<F, R>, (&raw mut call).cast());
    if status == 0 { call.result } else { None }
}

/// Run a synchronous kernel on this OS worker. Nested calls continue
/// below the caller's frames. A caller outside Finch keeps its OS stack.
pub(crate) fn on_worker<R>(work: impl FnOnce() -> R) -> R {
    with_worker_native_stack(|stack| {
        let Some(stack) = stack else {
            return work();
        };
        let reply = dispatch(work, |thunk, arg| {
            // SAFETY: The worker lease excludes reentry and suspension
            // until the stack is restored. The thunk runs synchronously
            // once, never unwinds across the ABI, and borrows only
            // dispatch's live call record.
            // KANI: proof_native_stack_borrowed_call
            unsafe { call_on_native_stack(stack, thunk, arg) }
        });
        // A missing reply would mean the native trampoline violated its
        // single-call ABI. There is no second copy of an FnOnce to retry.
        reply.unwrap_or_else(|| std::process::abort())
    })
}

/// A native library may block the OS thread or use large internal frames.
/// The guard lets another worker take over while the call is blocked.
/// The lease ends before reclaiming the worker permit. The function must
/// return synchronously without parking the task or calling Finch code.
pub(crate) fn foreign<R>(work: impl FnOnce() -> R) -> R {
    let _foreign = super::worker::WorkerForeignGuard::enter();
    on_worker(work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_worker_a_borrow_stays_live() {
        let mut bytes = vec![1, 2, 3];
        let tail = on_worker(|| on_worker(|| &mut bytes[1..]));
        tail.reverse();
        assert_eq!(bytes, [1, 3, 2]);
    }

    #[test]
    fn dispatch_transfers_a_noncopy_value_once_and_drops_unrun_work() {
        let mut calls = 0;
        let text = String::from("borrowed task frame");
        let result = dispatch(
            || {
                calls += 1;
                text
            },
            |thunk, arg| {
                // SAFETY: This is the synchronous dispatcher's live record.
                let status = unsafe { thunk(arg) };
                // SAFETY: The record stays live after taking its closure.
                assert_eq!(unsafe { thunk(arg) }, -1);
                status
            },
        );
        assert_eq!(result.as_deref(), Some("borrowed task frame"));
        assert_eq!(calls, 1);

        let value = std::rc::Rc::new(7);
        let copy = value.clone();
        assert_eq!(dispatch(move || copy, |_, _| -1), None);
        assert_eq!(std::rc::Rc::strong_count(&value), 1);
    }

    #[test]
    fn a_nested_lease_cannot_reset_the_active_stack() {
        let busy = Cell::new(false);
        let lease = claim(&busy);
        assert!(lease.is_some());
        assert!(claim(&busy).is_none());
        assert!(busy.get());
        drop(lease);
        assert!(claim(&busy).is_some());
        assert!(!busy.get());
    }

    #[cfg(not(any(miri, kani)))]
    #[test]
    fn real_worker_switches_reenters_then_returns_to_the_task() -> std::io::Result<()> {
        use crate::sched::{Runtime, RuntimeConfig, yield_current_task};
        use std::hint::black_box;

        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })?;
        let (tx, rx) = std::sync::mpsc::channel();
        for n in 0..8_u64 {
            let tx = tx.clone();
            runtime.spawn(move || {
                let Some(range) = with_worker_native_stack(|stack| {
                    stack.map(|s| s.stack_lo().addr()..s.stack_hi().addr())
                }) else {
                    return;
                };
                let mut answer = n;
                let task = black_box(&answer as *const u64).addr();
                let result = on_worker(|| {
                    let mut canary = black_box([n; 64]);
                    let outer = black_box(canary.as_ptr()).addr();
                    let nested = on_worker(|| {
                        let local = black_box(n + 1);
                        canary[0] = local;
                        answer += local;
                        black_box(&local as *const u64).addr()
                    });
                    (outer, nested, canary[0], canary[63])
                });
                yield_current_task();
                let again = on_worker(|| {
                    let local = black_box(answer);
                    black_box(&local as *const u64).addr()
                });
                let _ = tx.send((range, task, result, again, answer, n));
            })?;
        }
        drop(tx);
        runtime.wait_idle();
        runtime.shutdown();
        let results: Vec<_> = rx.into_iter().collect();
        assert_eq!(results.len(), 8);
        for (range, task, (outer, inner, first, last), again, answer, n) in results {
            assert!(!range.contains(&task));
            assert!(range.contains(&outer) && range.contains(&inner) && range.contains(&again));
            assert_eq!((first, last, answer), (n + 1, n, 2 * n + 1));
        }
        Ok(())
    }
}
