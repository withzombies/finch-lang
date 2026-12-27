//! Shareable permanent idempotent [`Cancellation`] handle and
//! [`with_cancellation`] boundary (`guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::scope::scope::Scope;
use crate::sync::bridge::{Interruption, ScopeId};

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

#[derive(Default)]
struct CancellationState {
    cancelled: bool,
    registrations: BTreeMap<ScopeId, Arc<Scope>>,
}

/// Shareable, permanent, idempotent cancellation handle (`tasks.Cancellation`).
///
/// Intentionally provides **no** `reset()` method: create a fresh handle for
/// replacement work so delayed requests through an old copy cannot affect new
/// operations (`guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`).
#[derive(Clone, Default)]
pub struct Cancellation {
    inner: Arc<Mutex<CancellationState>>,
}

impl Cancellation {
    /// Creates a fresh uncancelled handle.
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, boundary: &Arc<Scope>) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancelled {
            return false;
        }
        st.registrations.insert(boundary.id(), Arc::clone(boundary));
        true
    }

    /// Exactly one of publication and cancellation removes a registration.
    fn publish(&self, id: ScopeId) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.registrations.remove(&id).is_some()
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
        let targets = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.cancelled = true;
            std::mem::take(&mut st.registrations)
        };

        for scope in targets.into_values() {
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
    let _external_wake = crate::sync::actor::waits::interruptible();
    let boundary = match Scope::begin_boundary(parent_scope) {
        Ok(scope) => scope,
        Err(outer) => return WithCancellationOutcome::AncestorInterrupted(outer),
    };
    if !stop.register(&boundary) {
        boundary.end();
        return WithCancellationOutcome::Result(Err(CancellationError::Cancelled));
    }

    let outcome = body(&boundary);
    let published = stop.publish(boundary.id());
    if let Some(outer) = boundary.finish_boundary() {
        return WithCancellationOutcome::AncestorInterrupted(outer);
    }

    match outcome {
        BodyOutcome::Result(result) if published => {
            WithCancellationOutcome::Result(result.map_err(CancellationError::Operation))
        }
        _ => WithCancellationOutcome::Result(Err(CancellationError::Cancelled)),
    }
}

// ---------------------------------------------------------------------------
// C ABI: `tasks.Cancellation` handles and `tasks.withCancellation`
// ---------------------------------------------------------------------------

use finch_abi::tbb::with_cancellation_status;
use finch_abi::{CANCELLATION_TYPE_ID, CallStatus, ObjHeader, RtBodyThunk};

use crate::arc::rt_handle::{HandleDesc, handle_ref, new_handle};

/// Boxed payload of a `tasks.Cancellation` handle.
pub(crate) struct CancellationData {
    handle: Cancellation,
}

/// Static descriptor of `tasks.Cancellation` handles.
pub(crate) static CANCELLATION_DESC: HandleDesc<CancellationData> =
    HandleDesc::new(CANCELLATION_TYPE_ID);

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

/// Register a signal mask with one owned clone of a borrowed cancellation
/// handle. Returns a positive registration id or a negative errno.
///
/// # Safety
/// `handle` must be null or a live Cancellation handle held by the caller.
// KANI: proof_cancellation_c_abi_shims
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_signal_register(mask: i64, handle: *const ObjHeader) -> i64 {
    cancellation_of(handle).map_or(-i64::from(libc::EINVAL), |token| {
        super::signals::register(mask, token)
    })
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
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_tasks_with_cancellation_run(
    handle: *const ObjHeader,
    body_thunk: RtBodyThunk,
    ctx: *mut u8,
) -> u8 {
    let _inside = super::origins::inside_call();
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
