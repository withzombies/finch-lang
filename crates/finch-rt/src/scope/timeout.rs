//! Nested same-task `withTimeout` boundary (`tasks.withTimeout`) and
//! `rt_scope_with_timeout` C ABI export.
//!
//! Follows `guide/src/stdlib/tasks.md`, `guide/src/actors-locks-and-cleanup.md`, and historical design archive: `book/plan.md`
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
use crate::sync::bridge::{Clock, Interruption, RuntimeClock};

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
    let boundary = Scope::begin(parent_scope);

    // If an ancestor is already cancelled or interrupted by an outer timeout,
    // propagate immediately without starting the body or timer.
    if let Some(outer) = boundary.has_outer_interruption() {
        boundary.end();
        return WithTimeoutOutcome::AncestorInterrupted(outer);
    }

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
                scope_for_timer.notify_owner_targeted();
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

    // Cancel any leftover children inside the timed boundary and drain with
    // cancellation masked before returning either outcome.
    boundary.cancel();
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

/// Maps a C ABI `CallStatus` byte and payload word into a [`BodyOutcome`].
pub(crate) fn map_timeout_body_status(
    status: u8,
    payload: usize,
    scope_id: crate::sync::bridge::ScopeId,
) -> BodyOutcome<usize, usize> {
    match CallStatus::from_u8(status) {
        Some(CallStatus::Ok) => BodyOutcome::Result(Ok(payload)),
        Some(CallStatus::Err) => BodyOutcome::Result(Err(payload)),
        Some(CallStatus::Cancel) | None => {
            BodyOutcome::Interrupted(Interruption::Targeted(scope_id))
        }
    }
}

/// Writes optional C ABI timeout outputs (`*out_payload`, `*out_expired`) with null guards.
///
/// # Safety
/// Any non-null pointer must point to writable aligned storage.
// KANI: proof_timeout_c_abi_outputs_and_status_mapping
pub(crate) unsafe fn write_timeout_outputs(
    out_payload: *mut usize,
    out_expired: *mut u8,
    payload: Option<usize>,
    expired: u8,
) {
    if let Some(val) = payload
        && !out_payload.is_null()
    {
        // SAFETY: Caller guarantees `out_payload` is writable when non-null.
        // KANI: proof_timeout_c_abi_outputs_and_status_mapping
        unsafe { *out_payload = val };
    }
    if !out_expired.is_null() {
        // SAFETY: Caller guarantees `out_expired` is writable when non-null.
        // KANI: proof_timeout_c_abi_outputs_and_status_mapping
        unsafe { *out_expired = expired };
    }
}

/// C ABI body signature for `rt_scope_with_timeout`:
/// `(ctx, timeout_scope, out_payload) -> CallStatus (0=Ok, 1=Err, 2=Cancel)`.
// KANI: proof_timeout_c_abi_outputs_and_status_mapping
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
// KANI: proof_timeout_c_abi_outputs_and_status_mapping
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
        // KANI: proof_timeout_c_abi_outputs_and_status_mapping
        Some(Arc::clone(unsafe { &(*parent_scope).scope }))
    };

    let outcome = with_timeout(duration_ms, parent_arc, |boundary| {
        let raw_scope = Box::into_raw(Box::new(RtScope::from_arc(Arc::clone(boundary))));
        let mut payload: usize = 0;
        // SAFETY: Caller guarantees `body` and `ctx` follow the C ABI contract.
        // KANI: proof_timeout_c_abi_outputs_and_status_mapping
        let status = unsafe { body(ctx, raw_scope, &mut payload) };
        // SAFETY: `raw_scope` was allocated by `Box::into_raw` above.
        // KANI: proof_timeout_c_abi_outputs_and_status_mapping
        unsafe { drop(Box::from_raw(raw_scope)) };

        map_timeout_body_status(status, payload, boundary.id())
    });

    match outcome {
        WithTimeoutOutcome::Result(Ok(val)) => {
            // SAFETY: Caller guarantees `out_payload`/`out_expired` are writable when non-null.
            // KANI: proof_timeout_c_abi_outputs_and_status_mapping
            unsafe { write_timeout_outputs(out_payload, out_expired, Some(val), 0) };
            CallStatus::Ok.as_u8()
        }
        WithTimeoutOutcome::Result(Err(TimeoutError::Operation(err_word))) => {
            // SAFETY: Caller guarantees `out_payload`/`out_expired` are writable when non-null.
            // KANI: proof_timeout_c_abi_outputs_and_status_mapping
            unsafe { write_timeout_outputs(out_payload, out_expired, Some(err_word), 0) };
            CallStatus::Err.as_u8()
        }
        WithTimeoutOutcome::Result(Err(TimeoutError::Expired)) => {
            // SAFETY: Caller guarantees `out_expired` is writable when non-null.
            // KANI: proof_timeout_c_abi_outputs_and_status_mapping
            unsafe { write_timeout_outputs(out_payload, out_expired, None, 1) };
            CallStatus::Err.as_u8()
        }
        WithTimeoutOutcome::AncestorInterrupted(_) => {
            // SAFETY: Caller guarantees `out_expired` is writable when non-null.
            // KANI: proof_timeout_c_abi_outputs_and_status_mapping
            unsafe { write_timeout_outputs(out_payload, out_expired, None, 2) };
            CallStatus::Cancel.as_u8()
        }
    }
}

/// Returns `true` iff `rt_timeout_call_three_exit` must release caller's transferred
/// `env_ptr` strong reference because the closure trampoline never ran.
pub(crate) const fn should_release_uninvoked_env(ran: bool, env_ptr: *mut u8) -> bool {
    !ran && !env_ptr.is_null()
}

/// Executes a zero-arg `ThreeExit` Finch closure inside a real `rt_scope_with_timeout`
/// boundary, writing its full outcome record into `outcome_ptr` and setting `*out_expired`
/// (`0 = completed`, `1 = expired`, `2 = ancestor cancelled`).
///
/// # Safety
/// - `fn_ptr` must be a valid `ThreeExit` closure `(outcome_ptr, env_ptr) -> u8`.
/// - `outcome_ptr` must point to writable 16-byte-aligned outcome storage.
/// - `out_expired` must point to a writable `u8`.
/// - Caller transfers one strong reference to `env_ptr` (or passes null).
// KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_timeout_call_three_exit(
    duration_ms: u64,
    fn_ptr: unsafe extern "C" fn(*mut u8, *mut u8) -> u8,
    env_ptr: *mut u8,
    outcome_ptr: *mut u8,
    out_expired: *mut u8,
) -> u8 {
    struct TimeoutClosureCtx {
        fn_ptr: unsafe extern "C" fn(*mut u8, *mut u8) -> u8,
        env_ptr: *mut u8,
        outcome_ptr: *mut u8,
        ran: bool,
    }

    // KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
    unsafe extern "C" fn trampoline(
        ctx: *mut u8,
        _scope: *mut RtScope,
        _out_payload: *mut usize,
    ) -> u8 {
        // SAFETY: `ctx` points to the stack-allocated `TimeoutClosureCtx` below,
        // invoked synchronously on the calling thread inside `rt_scope_with_timeout`.
        // KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
        let c = unsafe { &mut *ctx.cast::<TimeoutClosureCtx>() };
        c.ran = true;
        // SAFETY: `fn_ptr` expects `(outcome_ptr, env_ptr)` and consumes `env_ptr`.
        // KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
        unsafe { (c.fn_ptr)(c.outcome_ptr, c.env_ptr) }
    }

    let mut ctx = TimeoutClosureCtx {
        fn_ptr,
        env_ptr,
        outcome_ptr,
        ran: false,
    };
    let mut payload: usize = 0;
    // SAFETY: `ctx`, `payload`, and `out_expired` are valid writable pointers for the
    // synchronous duration of `rt_scope_with_timeout`.
    // KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
    let status = unsafe {
        rt_scope_with_timeout(
            std::ptr::null_mut(),
            duration_ms,
            trampoline,
            (&mut ctx as *mut TimeoutClosureCtx).cast::<u8>(),
            &mut payload,
            out_expired,
        )
    };
    if should_release_uninvoked_env(ctx.ran, env_ptr) {
        // Ancestor cancellation prevented `trampoline` from running; release caller's
        // transferred `env_ptr` claim once.
        // SAFETY: Caller transferred one live ARC strong reference to `env_ptr`.
        // KANI: proof_timeout_three_exit_env_cleanup_and_trampoline
        unsafe { crate::arc::header::rt_rc_dec(env_ptr.cast()) };
    }
    status
}
