//! Foreign Function Interface (FFI) native stack trampoline, borrow pinning,
//! and blocking-pool dispatch (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`, `guide/src/green-threads.md`).
//!
//! Direct calls (`rt_ffi_call`):
//! 1. Enter the worker's `InForeign(g)` boundary (no scheduler queue locks held).
//! 2. Switch onto the worker's dedicated guarded native call stack with
//!    16-byte stack alignment (never overwriting a suspended scheduler frame).
//! 3. Execute the native thunk without allowing Rust unwinding across Finch frames.
//! 4. Capture status & thread-local `errno`.
//! 5. Retire the foreign boundary (`InForeign(g) -> Running` or `HandedOff(g) ->
//!    WaitingForPermit -> Running`) and observe pending cancellation after restoring
//!    invariants.
//!
//! Blocking calls (`rt_ffi_call_blocking`):
//! - Run directly on host threads. For a Finch task, offload owned jobs to
//!   the bounded `BlockingPool`. Keep every argument until execution ends,
//!   even if the waiting task cancels early.
//!
//! Joined calls (`rt_ffi_call_joined`) use the same bounded pool but cannot detach.
//! The call record can contain borrows, exclusive handles and output slots on
//! the suspended task's original stack segment. Cancellation stays pending until the join.

use core::ffi::c_void;
use std::sync::Arc;

use finch_abi::BufferHeader;

use crate::sched::blocking_pool::BlockingError;
use crate::sched::context::{NativeThunkFn, call_on_native_stack};
use crate::sched::worker::{
    active_runtime_inner, current_task, enter_worker_foreign, exit_worker_foreign,
    park_current_task, with_worker_native_stack,
};

/// Result of a direct native call executed through `call_direct`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FfiCallOutcome {
    /// Raw status returned by the native thunk.
    pub status: i32,
    /// Captured platform `errno` immediately after the thunk returned.
    pub errno: i32,
    /// Whether unmasked cancellation was observed on the calling green thread upon return.
    pub cancelled: bool,
}

/// Heap-owned FFI call record matching `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`.
#[repr(C)]
#[derive(Debug)]
pub struct FfiCallRecord {
    /// Native thunk entry point.
    pub thunk: Option<NativeThunkFn>,
    /// Heap-owned argument/result buffer pointer (never a Finch stack local).
    pub arg_ptr: *mut c_void,
    /// Return status written by the bridge.
    pub status: i32,
    /// Thread-local `errno` captured immediately after the native call.
    pub errno_value: i32,
    /// Non-zero if pending task cancellation was observed after restoring invariants.
    pub cancelled: u8,
}

/// RAII borrow-pinning guard that increments `BufferHeader::foreign_borrows` for the
/// lifetime of a native call and guarantees unpinning on every exit path.
pub struct FfiBorrowGuard {
    header: *const BufferHeader,
}

impl FfiBorrowGuard {
    /// Pins `header` against CoW mutation, relocation, or lazy demotion.
    ///
    /// Null pointers (empty CoW buffers) are accepted as a safe no-op.
    ///
    /// # Safety
    /// If `header` is non-null, it must point to a live `BufferHeader` that remains
    /// valid for the lifetime of this guard.
    // KANI: proof_ffi_borrow_guard_pin_and_release
    pub unsafe fn pin(header: *const BufferHeader) -> Self {
        if !header.is_null() {
            // SAFETY: Caller guarantees non-null `header` points to a live `BufferHeader`.
            // KANI: proof_ffi_borrow_guard_pin_and_release
            unsafe {
                (*header).acquire_foreign_borrow();
            }
        }
        Self { header }
    }
}

impl Drop for FfiBorrowGuard {
    fn drop(&mut self) {
        if !self.header.is_null() {
            // SAFETY: `FfiBorrowGuard::pin` guaranteed `self.header` remains live until drop
            // and incremented `foreign_borrows` once.
            // KANI: proof_ffi_borrow_guard_pin_and_release
            unsafe {
                (*self.header).release_foreign_borrow();
            }
        }
    }
}

/// Pure OS-independent FFI thunk validation and direct invocation kernel.
///
/// Returns `-EINVAL` when `thunk` is `None`; otherwise invokes `thunk(arg)`.
///
/// # Safety
/// When `thunk` is `Some`, caller guarantees `thunk` and `arg` uphold the `NativeThunkFn` ABI.
// KANI: proof_ffi_thunk_dispatch_and_null_guard
pub(crate) unsafe fn invoke_native_thunk_checked(
    thunk: Option<NativeThunkFn>,
    arg: *mut c_void,
) -> i32 {
    let Some(thunk_fn) = thunk else {
        return -libc::EINVAL;
    };
    // SAFETY: Caller guarantees `thunk_fn` and `arg` uphold the `NativeThunkFn` contract.
    // KANI: proof_ffi_thunk_dispatch_and_null_guard
    unsafe { thunk_fn(arg) }
}

/// Reads the current OS thread's `errno` immediately after a native call.
#[inline]
fn read_os_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Invokes a direct foreign `thunk(arg)` safely on the worker's dedicated native call stack
/// with full `sysmon` `InForeign(g)` / `HandedOff(g)` tracking and cancellation observation.
///
/// # Safety
/// - `thunk` must uphold the `extern "C"` ABI for `arg`.
/// - `arg` must remain valid and at a stable address for the duration of `thunk(arg)`.
///   A fixed frame is valid because this call never detaches from the caller.
// KANI: proof_ffi_thunk_dispatch_and_null_guard
pub unsafe fn call_direct(thunk: NativeThunkFn, arg: *mut c_void) -> FfiCallOutcome {
    // Enter worker foreign boundary BEFORE switching onto the native call stack so `sysmon`
    // can hand off the worker's execution permit if the foreign call blocks unexpectedly.
    let foreign_guard = enter_worker_foreign();

    let status = with_worker_native_stack(|maybe_stack| {
        let invoke = || {
            match maybe_stack {
                Some(native_stack) => {
                    // SAFETY: `native_stack` belongs exclusively to this worker thread, and
                    // `thunk`/`arg` satisfy caller's safety preconditions.
                    // KANI: proof_asm_call_on_stack_16b_alignment_and_frame_chain
                    unsafe { call_on_native_stack(native_stack, thunk, arg) }
                }
                None => {
                    // Already on the worker's native stack or an external OS thread.
                    // SAFETY: Caller guarantees `thunk` and `arg` are valid.
                    // KANI: proof_ffi_thunk_dispatch_and_null_guard
                    unsafe { invoke_native_thunk_checked(Some(thunk), arg) }
                }
            }
        };

        // Never unwind Rust frames across a Finch/C boundary (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(invoke)) {
            Ok(rc) => rc,
            Err(_) => std::process::abort(),
        }
    });

    let errno = read_os_errno();

    // Retire foreign entry (`InForeign(g) -> Running` or `HandedOff(g) -> WaitingForPermit`).
    if let Some((worker, foreign_gen)) = foreign_guard {
        exit_worker_foreign(&worker, foreign_gen);
    }

    // Observe pending cancellation ONLY after restoring worker & permit invariants.
    let cancelled = current_task().is_some_and(|t| t.park.is_cancel_active());

    FfiCallOutcome {
        status,
        errno,
        cancelled,
    }
}

/// Runs an owned blocking closure on the active runtime's bounded `BlockingPool`,
/// parking the current green thread cooperatively until completion or cancellation.
/// Outside a green thread, the calling OS thread runs the closure directly.
///
/// If the calling green thread is cancelled *before* the pool dispatches the job, the job
/// is skipped and dropped once; if cancelled *after* dispatch, the pool worker retains all
/// owned inputs until native execution finishes and drops them once (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).
pub fn call_blocking_owned<T, F>(job: F) -> Result<T, BlockingError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    // Only a Finch task can park. A host thread (including a pool worker
    // making a nested call) must not borrow a different runtime's pool.
    // That pool could be full, waiting on this very job, or shutting down.
    let Some(task) = current_task() else {
        return Ok(job());
    };
    let Some(rt) = active_runtime_inner() else {
        return Ok(job());
    };
    let deadline = crate::scope::deadline::current();
    if task.park.is_cancel_active() || crate::scope::deadline::expired_at(deadline) {
        return Err(BlockingError::Cancelled);
    }

    let handle = rt.blocking_pool.submit(move || {
        if crate::scope::deadline::expired_at(deadline) {
            Err(BlockingError::Cancelled)
        } else {
            Ok(job())
        }
    })?;
    let wait_gen = task.park.prepare_wait();
    let already_done =
        handle.register_task_waiter(Arc::clone(&task), wait_gen, rt.enqueue_callback());
    if already_done {
        let _ = task.park.abort_wait_before_switch(wait_gen);
        return handle
            .take_result()
            .unwrap_or(Err(BlockingError::Cancelled));
    }

    // Recheck cancellation after publishing waiter.
    if task.park.is_cancel_active() {
        handle.clear_task_waiter();
        let _ = handle.try_cancel_before_start();
        let _ = task.park.abort_wait_before_switch(wait_gen);
        return Err(BlockingError::Cancelled);
    }

    let outcome = park_current_task(wait_gen);
    handle.clear_task_waiter();
    if let Some(result) = handle.take_result() {
        // Preserve completed side effect even if cancellation raced at the end!
        return result;
    }
    if outcome.cancel_requested {
        let _ = handle.try_cancel_before_start();
        return Err(BlockingError::Cancelled);
    }
    handle
        .take_result()
        .unwrap_or(Err(BlockingError::Cancelled))
}

/// An opaque argument record transferred to one pool worker.
pub(crate) struct SendRawPtr(pub(crate) *mut c_void);

// SAFETY: Both callers require thread-safe records. The owned path transfers
// lifetime to the job. The joined path waits for completion before the
// sender may touch the record again, including on cancellation.
// KANI: proof_ffi_thunk_dispatch_and_null_guard
unsafe impl Send for SendRawPtr {}

/// Direct foreign-call C ABI entry point (`finch_abi::symbols::RT_FFI_CALL`).
///
/// Switches onto the worker's native call stack under `InForeign(g)` tracking and returns
/// the thunk's `i32` status (or `-EINVAL` if `thunk` is `None`).
///
/// # Safety
/// - `thunk` (when `Some`) and `arg` must satisfy the preconditions of `call_direct`.
// KANI: proof_ffi_thunk_dispatch_and_null_guard
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_ffi_call(thunk: Option<NativeThunkFn>, arg: *mut c_void) -> i32 {
    let Some(thunk_fn) = thunk else {
        return -libc::EINVAL;
    };
    // SAFETY: Caller guarantees valid `thunk_fn` and stable `arg` through return.
    // KANI: proof_ffi_thunk_dispatch_and_null_guard
    let outcome = unsafe { call_direct(thunk_fn, arg) };
    outcome.status
}

/// Blocking foreign-call C ABI entry point (`finch_abi::symbols::RT_FFI_CALL_BLOCKING`).
///
/// Offloads `thunk(arg)` to the runtime's bounded blocking pool and parks the calling
/// green thread until completion or cancellation. Native callers without a
/// Finch task run the thunk on the calling thread.
///
/// # Safety
/// - `thunk` (when `Some`) must be safe to invoke on a blocking-pool OS thread.
/// - `arg` must be a heap-owned record that remains valid until `thunk(arg)` returns
///   (even if the calling green thread cancels early).
// KANI: proof_ffi_thunk_dispatch_and_null_guard
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_ffi_call_blocking(
    thunk: Option<NativeThunkFn>,
    arg: *mut c_void,
) -> i32 {
    let Some(thunk_fn) = thunk else {
        return -libc::EINVAL;
    };
    let send_arg = SendRawPtr(arg);
    match call_blocking_owned(move || {
        let ptr = send_arg;
        // SAFETY: Caller guarantees `thunk_fn` and heap-owned `ptr.0` remain valid
        // until the native call completes on the blocking pool worker.
        // KANI: proof_ffi_thunk_dispatch_and_null_guard
        unsafe { invoke_native_thunk_checked(Some(thunk_fn), ptr.0) }
    }) {
        Ok(rc) => rc,
        Err(BlockingError::Cancelled) => -libc::ECANCELED,
        Err(BlockingError::QueueFull) => -libc::EAGAIN,
        Err(BlockingError::ShutDown) => -libc::ESHUTDOWN,
    }
}

/// Wait for capacity and completion without abandoning borrowed storage.
/// An interrupt can remain pending, but cannot complete either wait. The
/// same job is never submitted twice, including after spurious wakes.
fn run_to_completion<F>(job: F) -> i32
where
    F: FnOnce() -> i32 + Send + 'static,
{
    let (Some(rt), Some(task)) = (active_runtime_inner(), current_task()) else {
        // Standalone native entry points already have a full OS stack.
        return job();
    };
    let ticket = rt.blocking_pool.admission();
    while !ticket.ready() {
        let generation = task.park.prepare_wait_with_cancel_policy(false);
        if ticket.register_task_waiter(Arc::clone(&task), generation, rt.enqueue_callback()) {
            let _ = task.park.abort_wait_before_switch(generation);
        } else {
            park_current_task(generation);
            ticket.clear_task_waiter();
        }
    }
    let handle = match ticket.submit(job) {
        Ok(handle) => handle,
        Err(BlockingError::ShutDown) => return -libc::ESHUTDOWN,
        Err(BlockingError::QueueFull) => return -libc::EAGAIN,
        Err(BlockingError::Cancelled) => return -libc::ECANCELED,
    };
    loop {
        // The completion mutex publishes all the worker's out-parameter writes.
        if let Some(result) = handle.try_take_completion() {
            return result.unwrap_or(-libc::EIO);
        }
        let generation = task.park.prepare_wait_with_cancel_policy(false);
        if handle.register_task_waiter(Arc::clone(&task), generation, rt.enqueue_callback()) {
            let _ = task.park.abort_wait_before_switch(generation);
        } else {
            park_current_task(generation);
            handle.clear_task_waiter();
        }
    }
}

/// Dispatch one generated Rust binding with borrowed inputs or outputs.
/// The worker has released every borrow by the time this function returns.
/// A negative dispatch error leaves the result uninitialized.
///
/// # Safety
/// The thunk may run on a pool thread. All references reachable through
/// `arg` must be valid for that thread and stay fixed through the join.
/// The thunk may not retain them or re-enter the suspended Finch task.
// KANI: proof_ffi_joined_record
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_ffi_call_joined(thunk: Option<NativeThunkFn>, arg: *mut c_void) -> i32 {
    let Some(thunk) = thunk else {
        return -libc::EINVAL;
    };
    let record = SendRawPtr(arg);
    run_to_completion(move || {
        // SAFETY: The caller permits one invocation on a pool thread.
        // run_to_completion never returns while the worker owns this record.
        // KANI: proof_ffi_joined_record
        unsafe { invoke_joined(thunk, record) }
    })
}

/// # Safety
/// `record` and the pointed-to storage are lent exclusively to this call.
/// The thunk must honor the binder's lifetime and ownership contract.
// KANI: proof_ffi_joined_record
pub(crate) unsafe fn invoke_joined(thunk: NativeThunkFn, record: SendRawPtr) -> i32 {
    // SAFETY: The caller provided a live record for this exact thunk.
    // KANI: proof_ffi_joined_record
    unsafe { invoke_native_thunk_checked(Some(thunk), record.0) }
}
