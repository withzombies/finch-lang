//! ABI contracts for the TBB-inspired runtime engine: built-in handle type IDs
//! (`tasks.Pool`, `Stream<T>`, stream cursors, `streams.Feeder<T>`,
//! `tasks.Cancellation`) and the closure **thunk** calling conventions used by
//! every `rt_pool_*`, `rt_stream_*`, `rt_feeder_*`, `rt_array_par_*`,
//! `rt_tasks_*`, and `rt_cancellation_*` runtime entry point.
//!
//! # Handles
//!
//! Every handle is a standard 8-byte ARC `*mut ObjHeader` allocated by the
//! runtime with a `'static` [`crate::TypeDesc`] whose `type_id` is one of the
//! constants below, `TypeFlags::SHAREABLE`, and a `destroy_fields` hook that
//! releases the runtime state. Handles are created directly in `Shared(1)`
//! mode, so `rt_rc_inc` / `rt_rc_dec` / `rt_make_shared` work uniformly and the
//! handle may cross tasks.
//!
//! # Ownership convention (`+0` in, `+1` out)
//!
//! All TBB runtime entry points **borrow** (`+0`) every ARC handle, element, and
//! closure environment pointer they receive. When the runtime keeps a reference
//! (for example a lazy stream retaining its upstream stream or a closure env),
//! it calls `rt_rc_inc` internally and releases it when the owning runtime
//! object is destroyed. Returned handles and out-parameter elements are `+1`
//! owned by the caller. This matches `arc_elaborate`'s default borrowed
//! runtime-argument rule with no special cases.
//!
//! # Closure thunks
//!
//! The runtime cannot marshal arbitrary Finch parameter layouts (integer vs.
//! float registers, indirect aggregates), so codegen passes a small per-closure
//! **thunk** whose parameters are always *pointers to element slots*. Thunks use
//! the `ThreeExit` outcome convention:
//!
//! - `outcome` points to a 16-byte-aligned buffer of
//!   `OUTCOME_HEADER_SIZE + max(result_size, 16)` bytes. On `CallStatus::Ok`
//!   (`0`) the `+1` owned result value is written at
//!   `outcome + OUTCOME_HEADER_SIZE`. Result element alignment must be `<= 16`.
//! - `env` is the closure environment. Exactly like a compiled closure call,
//!   the callee **consumes** one strong reference to `env`; the runtime calls
//!   `rt_rc_inc(env)` before every invocation (null for captureless closures).
//! - Every argument pointer refers to a slot holding a `+1` owned value whose
//!   ownership moves into the thunk (the runtime never touches the slot again).
//! - The return value is `CallStatus::Ok` (`0`) or `CallStatus::Cancel` (`2`).
//!   Runtime closures are infallible; any other status is treated as `Cancel`.
//!
//! A captureless or zero-parameter compiled `ThreeExit` closure
//! (`(outcome, env) -> u8`) is already a valid [`RtNullaryThunk`].

/// Whether a `par let` initializer may start. An interrupted waiter never
/// owns a slot and must discard its captures without invoking the child.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiblingAdmission {
    /// Transfer the captures and any new pool slot to a scheduled child.
    Spawn,
    /// Run on the slot the parent already owns.
    Inline,
    /// Take the enclosing scope's cancellation edge.
    Cancelled,
}

/// `type_id` of the `tasks.Pool` runtime handle (`"FINCH_PO"`).
pub const POOL_TYPE_ID: u64 = 0x4649_4E43_485F_504F;
/// `type_id` of the `Stream<T>` runtime handle (`"FINCH_SM"`).
pub const STREAM_TYPE_ID: u64 = 0x4649_4E43_485F_534D;
/// `type_id` of the task-local stream cursor runtime handle (`"FINCH_SC"`).
pub const STREAM_CURSOR_TYPE_ID: u64 = 0x4649_4E43_485F_5343;
/// `type_id` of the `streams.Feeder<T>` runtime handle (`"FINCH_FE"`).
pub const FEEDER_TYPE_ID: u64 = 0x4649_4E43_485F_4645;
/// `type_id` of the `tasks.Cancellation` runtime handle (`"FINCH_CA"`).
pub const CANCELLATION_TYPE_ID: u64 = 0x4649_4E43_485F_4341;

/// All TBB runtime handle type IDs (distinct from every other built-in ID).
pub const TBB_HANDLE_TYPE_IDS: [u64; 5] = [
    POOL_TYPE_ID,
    STREAM_TYPE_ID,
    STREAM_CURSOR_TYPE_ID,
    FEEDER_TYPE_ID,
    CANCELLATION_TYPE_ID,
];

/// Zero-argument closure thunk `() -> R` (`identity:` factories, `parRace`
/// branches). Identical to a compiled zero-parameter `ThreeExit` closure.
pub type RtNullaryThunk = unsafe extern "C" fn(outcome: *mut u8, env: *mut u8) -> u8;

/// One-argument closure thunk `(T) -> R` (`map`, `filter`, `parMap`,
/// `parEach`, `dedupBy:` keys). `arg` points to a `+1` owned `T` slot.
pub type RtUnaryThunk = unsafe extern "C" fn(outcome: *mut u8, env: *mut u8, arg: *mut u8) -> u8;

/// Two-argument closure thunk `(A, B) -> R` (`fold:`, `merge:`, worklist
/// `(T, Feeder<T>) -> U` workers). Both argument slots hold `+1` owned values.
pub type RtBinaryThunk =
    unsafe extern "C" fn(outcome: *mut u8, env: *mut u8, a: *mut u8, b: *mut u8) -> u8;

/// Body thunk for `rt_tasks_with_cancellation_run`: `(ctx) -> CallStatus`.
pub type RtBodyThunk = unsafe extern "C" fn(ctx: *mut u8) -> u8;

/// Listener accept thunk used by `rt_listener_connections_stream`:
/// `(listener, out_conn) -> CallStatus`, writing one `+1` owned connection
/// element to `out_conn` on `Ok`. `Err` (`1`) ends the stream.
pub type RtAcceptThunk = unsafe extern "C" fn(listener: *mut crate::ObjHeader, out: *mut u8) -> u8;

/// Return codes of `rt_tasks_with_cancellation_run`.
pub mod with_cancellation_status {
    /// The body ran to completion and its result was published.
    pub const COMPLETED: u8 = 0;
    /// This boundary's `Cancellation` handle cancelled the body.
    pub const CANCELLED_BY_HANDLE: u8 = 1;
    /// An ancestor scope interrupted the boundary (propagate `CallStatus::Cancel`).
    pub const ANCESTOR_INTERRUPTED: u8 = 2;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tbb_type_ids_are_distinct_and_ascii_tagged() {
        for (i, a) in TBB_HANDLE_TYPE_IDS.iter().enumerate() {
            assert_eq!(a >> 24, 0x0046_494E_4348, "FINCH prefix");
            for b in &TBB_HANDLE_TYPE_IDS[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}
