//! Closure thunk invocation for the TBB-inspired engine.
//!
//! See `finch_abi::tbb` for the thunk calling convention: argument slots hold
//! `+1` owned values that move into the callee, the callee consumes one claim
//! on `env` (so the runtime retains `env` before every call), and results are
//! written `+1` at `outcome + OUTCOME_HEADER_SIZE`.

use finch_abi::{CallStatus, OUTCOME_HEADER_SIZE, RtBinaryThunk, RtNullaryThunk, RtUnaryThunk};

use crate::arc::obj_claim::Claim;
use crate::collections::array::ElemOps;
use crate::stream::elem_box::{BOOL_OPS, ElemBox};

/// Marker error: the thunk reported cancellation (or an unsupported status).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cancelled;

/// Stack outcome buffer large enough for results up to 112 bytes.
#[repr(C, align(16))]
struct StackOutcome([u8; 128]);

/// Runs `f(outcome_ptr)` with a zeroed, 16-byte-aligned outcome buffer sized
/// for a result of `out_size` bytes.
fn with_outcome<R>(out_size: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    let total = OUTCOME_HEADER_SIZE + out_size.max(16);
    if total <= 128 {
        let mut buf = StackOutcome([0u8; 128]);
        f(buf.0.as_mut_ptr())
    } else {
        // Heap fallback for large aggregates; `u128` storage is 16-byte aligned.
        let words = total.div_ceil(16);
        let mut v: Vec<u128> = vec![0; words];
        f(v.as_mut_ptr().cast::<u8>())
    }
}

/// Retained closure (`fn_ptr`, `env`) owned by a runtime stage.
pub(crate) struct Closure {
    fn_ptr: *const (),
    env: Claim,
}

// SAFETY: `env` is promoted to `Shared` (atomic counts) when the closure is
// captured, and compiled closure code is reentrant, so the closure may be
// invoked and released from any task.
// KANI: proof_stream_thunk_env_claims
unsafe impl Send for Closure {}
// SAFETY: See `Send`; invocation only reads `fn_ptr`/`env` and retains `env`.
// KANI: proof_stream_thunk_env_claims
unsafe impl Sync for Closure {}

impl Closure {
    /// Captures a borrowed (`+0`) closure: retains `env` and promotes it to
    /// `Shared` for cross-task use. Returns `None` if `fn_ptr` is null.
    ///
    /// # Safety
    /// `fn_ptr` must match the arity and slot types used at invocation or be null;
    /// `env` must be null or a live ARC closure environment owned by the
    /// calling task.
    // KANI: proof_stream_thunk_env_claims
    pub(crate) unsafe fn capture(fn_ptr: *const (), env: *mut u8) -> Option<Self> {
        if fn_ptr.is_null() {
            return None;
        }
        // SAFETY: The caller lends a live environment that permits sharing.
        // KANI: proof_stream_thunk_env_claims
        let env = unsafe { Claim::capture(env.cast()) };
        #[cfg(kani)]
        assert!(crate::kani_proofs::arc::shared_or_empty(env.as_ptr()));
        Some(Self { fn_ptr, env })
    }

    /// Adopts a transferred closure claim. Dropping a queued callback that
    /// never runs releases the same claim as dropping an invoked callback.
    ///
    /// # Safety
    /// The thunk must be valid for the arity and slot types used at invocation.
    /// The caller transfers one shared environment claim or a null environment.
    // SAFETY: Only called for a valid typed thunk and an owned shared capture.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    #[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::shared_or_empty(env.cast())))]
    pub(crate) unsafe fn from_owned(fn_ptr: *const (), env: *mut u8) -> Self {
        // SAFETY: The caller transfers a shared claim to this closure.
        // KANI: proof_service_raw_state_and_owned_env_lifecycle
        let env = unsafe { Claim::take(env.cast()) };
        Self { fn_ptr, env }
    }

    /// One fresh claim moves into each invocation, including a cancelled one.
    #[inline]
    fn env_for_call(&self) -> *mut u8 {
        self.env.clone().into_raw().cast()
    }

    /// Adopts a `+1` result written at `outcome + OUTCOME_HEADER_SIZE`.
    ///
    /// # Safety
    /// `outcome` must hold an initialized owned result of `out_ops` on `Ok`.
    // KANI: proof_stream_thunk_env_claims
    unsafe fn finish(status: u8, outcome: *mut u8, out_ops: ElemOps) -> Result<ElemBox, Cancelled> {
        if status == CallStatus::Ok.as_u8() {
            // SAFETY: On `Ok` the thunk wrote one owned result at the payload offset.
            // KANI: proof_stream_thunk_env_claims
            Ok(unsafe { ElemBox::from_owned(outcome.add(OUTCOME_HEADER_SIZE), out_ops) })
        } else {
            Err(Cancelled)
        }
    }

    /// Invokes a zero-argument thunk producing one `out_ops` value.
    pub(crate) fn call0(&self, out_ops: ElemOps) -> Result<ElemBox, Cancelled> {
        // SAFETY: `fn_ptr` is a valid `RtNullaryThunk` per `capture` contract.
        // KANI: proof_stream_thunk_env_claims
        let f: RtNullaryThunk =
            unsafe { core::mem::transmute::<*const (), RtNullaryThunk>(self.fn_ptr) };
        with_outcome(out_ops.elem_size, |outcome| {
            // SAFETY: Valid outcome buffer; env claim retained for the callee.
            // KANI: proof_stream_thunk_env_claims
            let status = unsafe { f(outcome, self.env_for_call()) };
            // SAFETY: Result layout is `out_ops` by the stage's type contract.
            // KANI: proof_stream_thunk_env_claims
            unsafe { Self::finish(status, outcome, out_ops) }
        })
    }

    /// Invokes a one-argument thunk, moving `arg`'s claim into the callee.
    pub(crate) fn call1(&self, mut arg: ElemBox, out_ops: ElemOps) -> Result<ElemBox, Cancelled> {
        // SAFETY: `fn_ptr` is a valid `RtUnaryThunk` per `capture` contract.
        // KANI: proof_stream_thunk_env_claims
        let f: RtUnaryThunk =
            unsafe { core::mem::transmute::<*const (), RtUnaryThunk>(self.fn_ptr) };
        // Finish mutating the box before borrowing its inline slot. A
        // subsequent &mut ElemBox would invalidate the pointer handed to f.
        arg.forget_value();
        let arg_ptr = arg.as_mut_ptr();
        let r = with_outcome(out_ops.elem_size, |outcome| {
            // SAFETY: `arg_ptr` holds an owned value that moves into the callee.
            // KANI: proof_stream_thunk_env_claims
            let status = unsafe { f(outcome, self.env_for_call(), arg_ptr) };
            // SAFETY: Result layout is `out_ops` by the stage's type contract.
            // KANI: proof_stream_thunk_env_claims
            unsafe { Self::finish(status, outcome, out_ops) }
        });
        drop(arg);
        r
    }

    /// A successful filter predicate returns exactly one Finch Bool byte.
    pub(crate) fn call_predicate(&self, arg: ElemBox) -> Result<bool, Cancelled> {
        let result = self.call1(arg, BOOL_OPS)?;
        // SAFETY: The filter ABI requires an initialized byte on success.
        // KANI: proof_stream_predicate_result
        let flag = unsafe { result.read_prefix::<u8>() };
        Ok(flag.unwrap_or(0) != 0)
    }

    /// Invokes a two-argument thunk, moving both claims into the callee.
    pub(crate) fn call2(
        &self,
        mut a: ElemBox,
        mut b: ElemBox,
        out_ops: ElemOps,
    ) -> Result<ElemBox, Cancelled> {
        // SAFETY: `fn_ptr` is a valid `RtBinaryThunk` per `capture` contract.
        // KANI: proof_stream_thunk_env_claims
        let f: RtBinaryThunk =
            unsafe { core::mem::transmute::<*const (), RtBinaryThunk>(self.fn_ptr) };
        a.forget_value();
        b.forget_value();
        let a_ptr = a.as_mut_ptr();
        let b_ptr = b.as_mut_ptr();
        let r = with_outcome(out_ops.elem_size, |outcome| {
            // SAFETY: Both slots hold owned values that move into the callee.
            // KANI: proof_stream_thunk_env_claims
            let status = unsafe { f(outcome, self.env_for_call(), a_ptr, b_ptr) };
            // SAFETY: Result layout is `out_ops` by the stage's type contract.
            // KANI: proof_stream_thunk_env_claims
            unsafe { Self::finish(status, outcome, out_ops) }
        });
        drop(a);
        drop(b);
        r
    }
}
