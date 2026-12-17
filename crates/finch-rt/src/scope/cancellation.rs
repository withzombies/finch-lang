//! Shareable permanent idempotent [`Cancellation`] handle and
//! [`with_cancellation`] boundary (`book/tasks.md#cancelling-several-operations-together`).

use std::sync::{Arc, Mutex};

use crate::scope::scope::Scope;
use crate::sync::bridge::{Interruption, TaskId, scheduler_hooks};

/// Error returned by [`with_cancellation`] (`book/tasks.md#cancelling-one-operation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancellationError<E> {
    /// The local [`Cancellation`] handle cancelled this operation.
    Cancelled,
    /// The operation itself returned a domain error `E`.
    Operation(E),
}

/// Complete outcome of running [`with_cancellation`], distinguishing an
/// enclosing ancestor cancellation from local handle cancellation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WithCancellationOutcome<T, E> {
    /// Body completed or local cancellation won.
    Result(Result<T, CancellationError<E>>),
    /// An ancestor cancellation or outer targeted scope interruption overrode
    /// this boundary (no inner recovery!).
    AncestorInterrupted(Interruption),
}

struct Registration {
    reg_id: u64,
    scope: Arc<Scope>,
    task_id: TaskId,
    published: bool,
}

struct CancellationState {
    cancelled: bool,
    next_reg_id: u64,
    registrations: Vec<Registration>,
}

/// Shareable, permanent, idempotent cancellation handle (`tasks.Cancellation`).
///
/// Intentionally provides **no** `reset()` method: create a fresh handle for
/// replacement work so delayed requests through an old copy cannot affect new
/// operations (`book/tasks.md#cancelling-several-operations-together`).
#[derive(Clone)]
pub struct Cancellation {
    inner: Arc<Mutex<CancellationState>>,
}

impl Default for Cancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl Cancellation {
    /// Creates a fresh uncancelled handle.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(CancellationState {
                cancelled: false,
                next_reg_id: 1,
                registrations: Vec::new(),
            })),
        }
    }

    /// Returns `true` if [`Self::cancel`] has already been called.
    pub fn is_cancelled(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.cancelled
    }

    /// Returns the number of currently active (unretired) registrations on this
    /// handle (useful for testing leak-free retirement).
    pub fn active_registration_count(&self) -> usize {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.registrations.len()
    }

    /// Permanently requests cancellation of all pending operations registered
    /// with this handle.
    ///
    /// Idempotent and safe to call concurrently from multiple copies/tasks.
    /// Wakes registered tasks **outside** the handle's lock.
    pub fn cancel(&self) {
        let targets: Vec<(Arc<Scope>, TaskId)> = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.cancelled {
                return;
            }
            st.cancelled = true;
            st.registrations
                .iter()
                .filter(|r| !r.published)
                .map(|r| (Arc::clone(&r.scope), r.task_id))
                .collect()
        };

        let hooks = scheduler_hooks();
        for (scope, task_id) in targets {
            scope.cancel();
            hooks.notify_task_interrupted(task_id, Interruption::Targeted(scope.id()));
        }
    }
}

/// Result produced by a body closure inside [`with_cancellation`].
pub enum BodyOutcome<T, E> {
    /// Operation produced a `Result<T, E>`.
    Result(Result<T, E>),
    /// Operation observed an interruption (cancellation or targeted scope signal).
    Interrupted(Interruption),
}

/// Runs `body` on the **calling task** inside a nested cancellation boundary
/// bound to `stop`.
///
/// - Preserves `current_task_id()`.
/// - If `stop` is already cancelled on entry, skips `body` immediately and
///   returns `Result(Err(CancellationError::Cancelled))`.
/// - Serializes registration, result publication, and cancellation under
///   `stop`'s lock: a published result wins for this operation even if `stop`
///   is cancelled during child drain.
/// - Always drains the nested boundary scope before returning.
/// - Ancestor cancellation or outer targeted interruptions override local
///   recovery, including if they arrive during drain.
pub fn with_cancellation<T, E, F>(
    stop: &Cancellation,
    parent_scope: Option<Arc<Scope>>,
    body: F,
) -> WithCancellationOutcome<T, E>
where
    F: FnOnce(&Arc<Scope>) -> BodyOutcome<T, E>,
{
    let hooks = scheduler_hooks();
    let boundary = Scope::begin(parent_scope);

    // If an ancestor is already cancelled/interrupted, propagate immediately
    // without running body or returning local `.cancelled`.
    if let Some(outer) = boundary.has_outer_interruption() {
        boundary.end();
        return WithCancellationOutcome::AncestorInterrupted(outer);
    }

    let task_id = hooks.current_task_id();
    let reg_id = {
        let mut st = stop.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            drop(st);
            boundary.end();
            return WithCancellationOutcome::Result(Err(CancellationError::Cancelled));
        }
        let reg_id = st.next_reg_id;
        st.next_reg_id += 1;
        st.registrations.push(Registration {
            reg_id,
            scope: Arc::clone(&boundary),
            task_id,
            published: false,
        });
        reg_id
    };

    // Execute `body` directly on the calling task.
    let body_outcome = body(&boundary);

    // Serialize result publication against `stop.cancel()` and retire our
    // registration immediately.
    let published_result: Option<Result<T, E>> = {
        let mut st = stop.inner.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = if st.cancelled {
            // `stop.cancel()` won before publication.
            None
        } else {
            match body_outcome {
                BodyOutcome::Result(res) => {
                    if let Some(reg) = st.registrations.iter_mut().find(|r| r.reg_id == reg_id) {
                        reg.published = true;
                    }
                    Some(res)
                }
                BodyOutcome::Interrupted(_) => None,
            }
        };
        st.registrations.retain(|r| r.reg_id != reg_id);
        outcome
    };

    // Always drain children spawned inside the boundary scope with cancellation
    // masked (`book/tasks.md`).
    let drain_exit = boundary.drain();
    boundary.end();

    // Ancestor cancellation (including arriving during drain!) always overrides
    // local recovery.
    if let Some(outer) = boundary.has_outer_interruption() {
        return WithCancellationOutcome::AncestorInterrupted(outer);
    }
    if let crate::scope::scope::ScopeExitOutcome::Interrupted(outer) = drain_exit {
        return WithCancellationOutcome::AncestorInterrupted(outer);
    }

    match published_result {
        Some(Ok(val)) => WithCancellationOutcome::Result(Ok(val)),
        Some(Err(err)) => WithCancellationOutcome::Result(Err(CancellationError::Operation(err))),
        None => WithCancellationOutcome::Result(Err(CancellationError::Cancelled)),
    }
}
