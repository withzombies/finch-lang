//! Shareable permanent idempotent [`Cancellation`] handle and
//! [`with_cancellation`] boundary (`guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`).

use std::sync::{Arc, Mutex};

use crate::scope::scope::Scope;
use crate::sync::bridge::Interruption;

/// Error returned by [`with_cancellation`] (`guide/src/stdlib/tasks.md#taskswithcancellation`).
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
/// operations (`guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`).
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
        let targets: Vec<Arc<Scope>> = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.cancelled {
                return;
            }
            st.cancelled = true;
            st.registrations
                .iter()
                .filter(|r| !r.published)
                .map(|r| Arc::clone(&r.scope))
                .collect()
        };

        for scope in targets {
            scope.cancel();
            scope.notify_owner_targeted();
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
    let boundary = Scope::begin(parent_scope);

    // If an ancestor is already cancelled/interrupted, propagate immediately
    // without running body or returning local `.cancelled`.
    if let Some(outer) = boundary.has_outer_interruption() {
        boundary.end();
        return WithCancellationOutcome::AncestorInterrupted(outer);
    }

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

    // Cancel any leftover children inside the cancellation boundary and drain
    // with cancellation masked (`guide/src/stdlib/tasks.md`).
    boundary.cancel();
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

// ---------------------------------------------------------------------------
// C ABI: `tasks.Cancellation` handles and `tasks.withCancellation`
// ---------------------------------------------------------------------------

use finch_abi::tbb::with_cancellation_status;
use finch_abi::{CANCELLATION_TYPE_ID, CallStatus, ObjHeader, RtBodyThunk, TypeDesc};

use crate::arc::rt_handle::{destroy_boxed, handle_desc, handle_ref, new_handle};

/// Boxed payload of a `tasks.Cancellation` handle.
pub(crate) struct CancellationData {
    handle: Cancellation,
}

/// Static descriptor of `tasks.Cancellation` handles.
pub(crate) static CANCELLATION_DESC: TypeDesc =
    handle_desc(CANCELLATION_TYPE_ID, destroy_boxed::<CancellationData>);

fn cancellation_of(obj: *const ObjHeader) -> Option<Cancellation> {
    // SAFETY: Callers pass null or a live handle they hold a claim on.
    // KANI: proof_cancellation_c_abi_shims
    unsafe { handle_ref::<CancellationData>(obj, &CANCELLATION_DESC) }.map(|d| d.handle.clone())
}

/// Pure mapping from a [`with_cancellation`] outcome to the
/// `rt_tasks_with_cancellation_run` return code.
pub(crate) const fn with_cancellation_code(completed: bool, ancestor: bool) -> u8 {
    if ancestor {
        with_cancellation_status::ANCESTOR_INTERRUPTED
    } else if completed {
        with_cancellation_status::COMPLETED
    } else {
        with_cancellation_status::CANCELLED_BY_HANDLE
    }
}

/// `tasks.Cancellation()`: creates a fresh shareable handle (`+1`).
#[unsafe(no_mangle)]
pub extern "C" fn rt_cancellation_new() -> *mut ObjHeader {
    new_handle(
        &CANCELLATION_DESC,
        CancellationData {
            handle: Cancellation::new(),
        },
    )
}

/// `token.cancel()`: permanently and idempotently cancels every operation
/// registered with the handle (borrowed `+0`), interrupting parked tasks.
/// Never parks.
///
/// # Safety
/// `handle` must be null or a live `Cancellation` handle.
// KANI: proof_cancellation_c_abi_shims
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_cancellation_cancel(handle: *const ObjHeader) {
    if let Some(c) = cancellation_of(handle) {
        c.cancel();
    }
}

/// `token.isCancelled`: `true` once `cancel()` was called.
///
/// # Safety
/// `handle` must be null or a live `Cancellation` handle.
// KANI: proof_cancellation_c_abi_shims
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_cancellation_is_cancelled(handle: *const ObjHeader) -> bool {
    cancellation_of(handle).is_some_and(|c| c.is_cancelled())
}

/// `tasks.withCancellation(token) { ... }`: runs `body_thunk(ctx)` on the
/// calling task inside a cancellation boundary bound to `handle`.
///
/// Returns `0` when the body completed (its result lives in `ctx`; a body
/// `Err` status also counts as completed), `1` when this handle cancelled the
/// body (skipped if already cancelled on entry, or interrupted mid-flight —
/// parked waits wake immediately), and `2` when an ancestor interrupted the
/// boundary (propagate `CallStatus::Cancel`).
///
/// # Safety
/// `handle` must be null or a live `Cancellation` handle (null behaves like a
/// never-cancelled handle); `body_thunk` must be valid for `ctx`.
// KANI: proof_cancellation_c_abi_shims
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_tasks_with_cancellation_run(
    handle: *const ObjHeader,
    body_thunk: RtBodyThunk,
    ctx: *mut u8,
) -> u8 {
    let stop = cancellation_of(handle).unwrap_or_default();
    let outcome = with_cancellation::<(), (), _>(&stop, None, |boundary| {
        // SAFETY: Caller guarantees `body_thunk` is valid for `ctx`.
        // KANI: proof_cancellation_c_abi_shims
        let status = unsafe { body_thunk(ctx) };
        if status == CallStatus::Cancel.as_u8() {
            BodyOutcome::Interrupted(Interruption::Targeted(boundary.id()))
        } else {
            BodyOutcome::Result(Ok(()))
        }
    });
    match outcome {
        WithCancellationOutcome::Result(Ok(())) => with_cancellation_code(true, false),
        WithCancellationOutcome::Result(Err(CancellationError::Operation(()))) => {
            with_cancellation_code(true, false)
        }
        WithCancellationOutcome::Result(Err(CancellationError::Cancelled)) => {
            with_cancellation_code(false, false)
        }
        WithCancellationOutcome::AncestorInterrupted(_) => with_cancellation_code(false, true),
    }
}
