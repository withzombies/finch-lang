//! Direct foreign-call boundary tracking (`Running -> InForeign(g) -> HandedOff(g)`)
//! and per-worker native stack leasing.

use std::sync::Arc;
use std::time::Instant;

use super::{
    ACTIVE_WORKER_TLS, NATIVE_STACK_BUSY, WorkerSlot, active_runtime_inner, set_tls_holds_permit,
};
use crate::sched::stack::GuardedStack;
use crate::sched::sysmon::WorkerState;

/// RAII guard bracketing a blocking C/OS call with `enter_worker_foreign()` /
/// `exit_worker_foreign()` so `sysmon` can transition the worker from
/// `InForeign(g)` to `HandedOff(g)` and release its execution permit while the
/// OS thread is blocked.
///
/// Acts as a no-op when called outside a Finch worker OS thread (or when the
/// worker is not currently in `WorkerState::Running`). Callers must not hold
/// any scheduler lock across `enter()` or `drop()`.
pub(crate) struct WorkerForeignGuard {
    entry: Option<(Arc<WorkerSlot>, u64)>,
}

impl WorkerForeignGuard {
    /// Enters the current worker's `InForeign(g)` boundary if executing on a Finch worker thread.
    pub(crate) fn enter() -> Self {
        Self {
            entry: enter_worker_foreign(),
        }
    }
}

impl Drop for WorkerForeignGuard {
    fn drop(&mut self) {
        if let Some((worker, foreign_gen)) = self.entry.take() {
            exit_worker_foreign(&worker, foreign_gen);
        }
    }
}

/// Enters the direct foreign-call boundary on the current worker (`Running -> InForeign(g)`),
/// returning `(worker_slot, foreign_gen)` if running on a Finch worker thread.
pub(crate) fn enter_worker_foreign() -> Option<(Arc<WorkerSlot>, u64)> {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` points to this worker thread's live `WorkerTls`.
        // KANI: proof_worker_tls_null_and_field_access_safety
        let worker = unsafe { Arc::clone(&(*ptr).worker) };
        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        let task_id = match ctrl.state {
            WorkerState::Running { task_id, .. } => task_id,
            _ => return None,
        };
        ctrl.foreign_gen = ctrl.foreign_gen.wrapping_add(1).max(1);
        let gen_id = ctrl.foreign_gen;
        ctrl.state = WorkerState::InForeign {
            foreign_gen: gen_id,
            task_id,
            entered_at: Instant::now(),
        };
        drop(ctrl);
        Some((worker, gen_id))
    })
}

/// Exits the direct foreign-call boundary (`InForeign(g) -> Running` or
/// `HandedOff(g) -> WaitingForPermit -> Running` acquiring a permit fairly).
pub(crate) fn exit_worker_foreign(worker: &Arc<WorkerSlot>, expected_gen: u64) {
    let Some(rt) = active_runtime_inner() else {
        return;
    };
    let need_permit = {
        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        let task_epoch = ctrl.current_task.as_ref().map_or(0, |t| t.dispatch_epoch());
        match ctrl.state {
            WorkerState::InForeign {
                foreign_gen,
                task_id,
                entered_at,
            } if foreign_gen == expected_gen => {
                ctrl.total_foreign_time += entered_at.elapsed();
                ctrl.state = WorkerState::Running {
                    task_id,
                    task_epoch,
                    started_at: Instant::now(),
                };
                None
            }
            WorkerState::HandedOff {
                foreign_gen,
                task_id,
            } if foreign_gen == expected_gen => {
                ctrl.state = WorkerState::WaitingForPermit {
                    foreign_gen,
                    task_id,
                };
                Some((task_id, task_epoch))
            }
            _ => return,
        }
    };

    if let Some((task_id, task_epoch)) = need_permit {
        // `sysmon` already released our previous permit when transitioning `InForeign -> HandedOff`.
        ACTIVE_WORKER_TLS.with(|cell| {
            let ptr = cell.get();
            // SAFETY: `ptr` is null or points to this worker thread's exclusively owned `WorkerTls`.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let _ = unsafe { set_tls_holds_permit(ptr, false) };
        });

        let acquired = rt.permits.acquire_fair(&rt.shutdown);
        ACTIVE_WORKER_TLS.with(|cell| {
            let ptr = cell.get();
            // SAFETY: `ptr` is null or points to this worker thread's exclusively owned `WorkerTls`.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let _ = unsafe { set_tls_holds_permit(ptr, acquired) };
        });

        let mut ctrl = worker.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.state = WorkerState::Running {
            task_id,
            task_epoch,
            started_at: Instant::now(),
        };
        drop(ctrl);
        rt.monitor.worker_started();
    }
}

/// A nested call already on the native stack must continue from the current
/// stack pointer. Switching back to the top would overwrite its caller.
pub(crate) fn with_worker_native_stack<R>(f: impl FnOnce(Option<&GuardedStack>) -> R) -> R {
    ACTIVE_WORKER_TLS.with(|cell| {
        let ptr = cell.get();
        if ptr.is_null() {
            return f(None);
        }
        NATIVE_STACK_BUSY.with(|busy| {
            let Some(_lease) = crate::sched::native::claim(busy) else {
                return f(None);
            };
            // SAFETY: `ptr` points to this worker thread's live `WorkerTls` and `native_call_stack`
            // is exclusively owned by this OS worker thread for the lifetime of the lease.
            // KANI: proof_worker_tls_null_and_field_access_safety
            let stack_ref = unsafe { &(*ptr).native_call_stack };
            crate::sched::segments::without_floor(|| f(Some(stack_ref)))
        })
    })
}
