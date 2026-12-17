//! Nested same-task `withTimeout` boundary (`tasks.withTimeout`) and
//! `rt_scope_with_timeout` C ABI export.
//!
//! Follows `book/tasks.md`, `book/patterns-reliability.md`, and `book/plan.md`
//! lines 975–998:
//! - Runs the body on the **calling task** (preserving `current_task_id()`).
//! - First outcome publication wins: a result published before the timer
//!   callback runs beats a delayed timer even past the nominal deadline; a
//!   timer callback firing first immediately cancels the timed subtree and
//!   returns [`TimeoutError::Expired`] even if the body later computes a value.
//! - Always drains the timed subtree with cancellation masked before returning.
//! - Ancestor cancellation or an outer timeout overrides inner recovery.

use std::sync::{Arc, Mutex};

use finch_abi::CallStatus;

use crate::scope::cancellation::BodyOutcome;
use crate::scope::scope::{RtScope, Scope, ScopeExitOutcome};
use crate::sync::bridge::{Clock, Interruption, RuntimeClock, scheduler_hooks};

/// Error returned by [`with_timeout`] (`tasks.TimeoutError<E>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeoutError<E> {
    /// The local timeout expired before the operation published a result.
    Expired,
    /// The operation itself returned a domain error `E`.
    Operation(E),
}

/// Complete outcome of running [`with_timeout`], distinguishing ancestor
/// cancellation / outer timeout from local expiry or operation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WithTimeoutOutcome<T, E> {
    /// Body completed or local timeout won.
    Result(Result<T, TimeoutError<E>>),
    /// An ancestor cancellation or outer timeout overrode this boundary.
    AncestorInterrupted(Interruption),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeoutWinner {
    Pending,
    Published,
    Expired,
}

/// Runs `body` on the **calling task** with a timeout of `duration_ms`
/// milliseconds using the active runtime monotonic clock.
pub fn with_timeout<T, E, F>(
    duration_ms: u64,
    parent_scope: Option<Arc<Scope>>,
    body: F,
) -> WithTimeoutOutcome<T, E>
where
    F: FnOnce(&Arc<Scope>) -> BodyOutcome<T, E>,
{
    with_timeout_on_clock(duration_ms, &RuntimeClock, parent_scope, body)
}

/// Runs `body` on the **calling task** with a timeout of `duration_ms`
/// milliseconds driven by `clock` (supports [`crate::sync::bridge::FakeClock`]
/// for deterministic timer-race testing).
pub fn with_timeout_on_clock<T, E, C, F>(
    duration_ms: u64,
    clock: &C,
    parent_scope: Option<Arc<Scope>>,
    body: F,
) -> WithTimeoutOutcome<T, E>
where
    C: Clock + ?Sized,
    F: FnOnce(&Arc<Scope>) -> BodyOutcome<T, E>,
{
    let hooks = scheduler_hooks();
    let boundary = Scope::begin(parent_scope);

    // If an ancestor is already cancelled or interrupted by an outer timeout,
    // propagate immediately without starting the body or timer.
    if let Some(outer) = boundary.has_outer_interruption() {
        boundary.end();
        return WithTimeoutOutcome::AncestorInterrupted(outer);
    }

    let task_id = hooks.current_task_id();
    let winner = Arc::new(Mutex::new(TimeoutWinner::Pending));

    let deadline_ns = clock
        .now_ns()
        .saturating_add(duration_ms.saturating_mul(1_000_000));

    let winner_for_timer = Arc::clone(&winner);
    let scope_for_timer = Arc::clone(&boundary);
    let timer_handle = clock.schedule_timer(
        deadline_ns,
        Box::new(move || {
            let won = {
                let mut st = winner_for_timer.lock().unwrap_or_else(|e| e.into_inner());
                if *st == TimeoutWinner::Pending {
                    *st = TimeoutWinner::Expired;
                    true
                } else {
                    false
                }
            };
            if won {
                scope_for_timer.cancel();
                scheduler_hooks()
                    .notify_task_interrupted(task_id, Interruption::Targeted(scope_for_timer.id()));
            }
        }),
    );

    // Execute `body` directly on the calling task (same TaskId!).
    let body_outcome = body(&boundary);

    // Race result publication against timer expiry under one lock.
    let published_result: Option<Result<T, E>> = {
        let mut st = winner.lock().unwrap_or_else(|e| e.into_inner());
        match (*st, body_outcome) {
            (TimeoutWinner::Pending, BodyOutcome::Result(res)) => {
                *st = TimeoutWinner::Published;
                Some(res)
            }
            (TimeoutWinner::Expired, _) => None,
            (TimeoutWinner::Pending, BodyOutcome::Interrupted(_)) => None,
            (TimeoutWinner::Published, BodyOutcome::Result(res)) => Some(res),
            (TimeoutWinner::Published, BodyOutcome::Interrupted(_)) => None,
        }
    };

    // Always cancel/retire the timer so no live timers remain after exit.
    clock.cancel_timer(timer_handle);

    // Always drain children spawned inside the timed scope with cancellation
    // masked before returning either outcome.
    let drain_exit = boundary.drain();
    boundary.end();

    // Ancestor cancellation or an outer timeout overrides inner recovery,
    // including if it arrived during drain.
    if let Some(outer) = boundary.has_outer_interruption() {
        return WithTimeoutOutcome::AncestorInterrupted(outer);
    }
    if let ScopeExitOutcome::Interrupted(outer) = drain_exit {
        return WithTimeoutOutcome::AncestorInterrupted(outer);
    }

    match published_result {
        Some(Ok(val)) => WithTimeoutOutcome::Result(Ok(val)),
        Some(Err(err)) => WithTimeoutOutcome::Result(Err(TimeoutError::Operation(err))),
        None => WithTimeoutOutcome::Result(Err(TimeoutError::Expired)),
    }
}

// ---------------------------------------------------------------------------
// C ABI export matching `finch_abi::symbols::RT_SCOPE_WITH_TIMEOUT`
// ---------------------------------------------------------------------------

/// C ABI body signature for `rt_scope_with_timeout`:
/// `(ctx, timeout_scope, out_payload) -> CallStatus (0=Ok, 1=Err, 2=Cancel)`.
pub type RtTimeoutBodyFn =
    unsafe extern "C" fn(ctx: *mut u8, scope: *mut RtScope, out_payload: *mut usize) -> u8;

/// Outcome tag written to `*out_expired` by `rt_scope_with_timeout`:
/// - `0`: body succeeded (`CallStatus::Ok`) or returned domain error (`CallStatus::Err`)
/// - `1`: local timeout expired
/// - `2`: ancestor cancellation / outer timeout interrupted
///
/// # Safety
/// - `parent_scope` must be null or a valid live pointer from `rt_scope_begin`.
/// - `body` must be a valid function pointer following [`RtTimeoutBodyFn`].
/// - `out_payload` and `out_expired`, if non-null, must point to valid writable
///   storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_with_timeout(
    parent_scope: *mut RtScope,
    duration_ms: u64,
    body: RtTimeoutBodyFn,
    ctx: *mut u8,
    out_payload: *mut usize,
    out_expired: *mut u8,
) -> u8 {
    let parent_arc = if parent_scope.is_null() {
        None
    } else {
        // SAFETY: Caller guarantees `parent_scope` is a valid live `RtScope`.
        Some(Arc::clone(unsafe { &(*parent_scope).scope }))
    };

    let outcome = with_timeout(duration_ms, parent_arc, |boundary| {
        let raw_scope = Box::into_raw(Box::new(RtScope::from_arc(Arc::clone(boundary))));
        let mut payload: usize = 0;
        // SAFETY: Caller guarantees `body` and `ctx` follow the C ABI contract.
        let status = unsafe { body(ctx, raw_scope, &mut payload) };
        // SAFETY: `raw_scope` was allocated by `Box::into_raw` above.
        unsafe { drop(Box::from_raw(raw_scope)) };

        match CallStatus::from_u8(status) {
            Some(CallStatus::Ok) => BodyOutcome::Result(Ok(payload)),
            Some(CallStatus::Err) => BodyOutcome::Result(Err(payload)),
            Some(CallStatus::Cancel) | None => {
                BodyOutcome::Interrupted(Interruption::Targeted(boundary.id()))
            }
        }
    });

    match outcome {
        WithTimeoutOutcome::Result(Ok(val)) => {
            if !out_payload.is_null() {
                // SAFETY: Caller guarantees `out_payload` is writable.
                unsafe { *out_payload = val };
            }
            if !out_expired.is_null() {
                // SAFETY: Caller guarantees `out_expired` is writable.
                unsafe { *out_expired = 0 };
            }
            CallStatus::Ok.as_u8()
        }
        WithTimeoutOutcome::Result(Err(TimeoutError::Operation(err_word))) => {
            if !out_payload.is_null() {
                // SAFETY: Caller guarantees `out_payload` is writable.
                unsafe { *out_payload = err_word };
            }
            if !out_expired.is_null() {
                // SAFETY: Caller guarantees `out_expired` is writable.
                unsafe { *out_expired = 0 };
            }
            CallStatus::Err.as_u8()
        }
        WithTimeoutOutcome::Result(Err(TimeoutError::Expired)) => {
            if !out_expired.is_null() {
                // SAFETY: Caller guarantees `out_expired` is writable.
                unsafe { *out_expired = 1 };
            }
            CallStatus::Err.as_u8()
        }
        WithTimeoutOutcome::AncestorInterrupted(_) => {
            if !out_expired.is_null() {
                // SAFETY: Caller guarantees `out_expired` is writable.
                unsafe { *out_expired = 2 };
            }
            CallStatus::Cancel.as_u8()
        }
    }
}
