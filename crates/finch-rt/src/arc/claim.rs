//! One owned strong reference, or Finch's null sentinel. Creation from a
//! raw pointer is the boundary. Ordinary Rust copies are explicit clones,
//! and returning the claim to Finch consumes the guard.
//!
//! This type deliberately cannot cross threads. Only a caller that also
//! establishes payload safety and promotion may construct an `OwnedHandle`.

use finch_abi::ObjHeader;

use super::header::{rt_make_shared, rt_rc_dec, rt_rc_dec_acyclic, rt_rc_inc};

/// `ACYCLIC` is fixed by the owner type, for example a String cursor.
#[must_use = "dropping the guard releases the claim"]
#[repr(transparent)]
pub(crate) struct Claim<const ACYCLIC: bool = false>(*mut ObjHeader);

// An empty slot owns no claim. Growth can now take the current claim
// before transferring it to the consuming array operation.
impl<const ACYCLIC: bool> Default for Claim<ACYCLIC> {
    fn default() -> Self {
        Self(core::ptr::null_mut())
    }
}

impl<const ACYCLIC: bool> Claim<ACYCLIC> {
    /// Adopt a transferred claim without incrementing the count.
    ///
    /// # Safety
    /// A non-null object carries one live claim given to the caller. That
    /// claim must not be consumed again. For `ACYCLIC` it cannot reach a cycle.
    // KANI: proof_arc_claim_handoffs
    #[inline]
    #[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::live_or_empty(obj)))]
    pub(crate) unsafe fn take(obj: *mut ObjHeader) -> Self {
        Self(obj)
    }

    /// Keep a borrowed object alive beyond the call.
    ///
    /// # Safety
    /// A non-null object must be held live for this call. Local objects must
    /// belong to this task. For `ACYCLIC` the object cannot reach a cycle.
    // KANI: proof_arc_claim_handoffs
    #[inline]
    pub(crate) unsafe fn retain(obj: *mut ObjHeader) -> Self {
        if !obj.is_null() {
            // SAFETY: The input claim remains live until we have our own.
            // KANI: proof_arc_claim_handoffs
            unsafe { rt_rc_inc(obj) };
        }
        Self(obj)
    }

    /// Lend a pointer. The owner still holds its claim.
    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut ObjHeader {
        self.0
    }

    /// Give the recipient sole responsibility for releasing this claim.
    #[inline]
    pub(crate) fn into_raw(self) -> *mut ObjHeader {
        let ptr = self.0;
        core::mem::forget(self);
        ptr
    }
}

impl Claim {
    /// Retain a borrowed object and promote its graph before publishing it.
    ///
    /// # Safety
    /// The object is null or borrowed live on the owning task. Its graph
    /// permits promotion and its descriptors faithfully enumerate its edges.
    // KANI: proof_stream_thunk_env_claims
    #[inline]
    pub(crate) unsafe fn capture(obj: *mut ObjHeader) -> Self {
        // SAFETY: The caller keeps the original claim until capture returns.
        // KANI: proof_stream_thunk_env_claims
        let held = unsafe { Self::retain(obj) };
        if !obj.is_null() {
            // SAFETY: We now hold a live claim and have exclusive access to
            // any local state which the traversal will promote.
            // KANI: proof_stream_thunk_env_claims
            unsafe { rt_make_shared(obj) };
        }
        held
    }
}

impl<const ACYCLIC: bool> Clone for Claim<ACYCLIC> {
    #[inline]
    fn clone(&self) -> Self {
        // SAFETY: The borrowed guard keeps the original claim alive.
        // KANI: proof_arc_claim_handoffs
        unsafe { Self::retain(self.0) }
    }
}

impl<const ACYCLIC: bool> Drop for Claim<ACYCLIC> {
    #[inline]
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        if ACYCLIC {
            // SAFETY: The constructor requires an acyclic object and this
            // guard owns exactly the claim consumed here.
            // KANI: proof_arc_claim_handoffs
            unsafe { rt_rc_dec_acyclic(self.0) };
        } else {
            // SAFETY: Each live guard supplies exactly one claim. Transfers
            // through into_raw suppress this drop.
            // KANI: proof_arc_claim_handoffs
            unsafe { rt_rc_dec(self.0) };
        }
    }
}
