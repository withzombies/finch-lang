//! Generic ARC runtime handles (`*mut ObjHeader`) owning one boxed Rust value.
//!
//! Every TBB runtime handle (`Pool`, `Stream`, stream cursor, `Feeder`,
//! `Cancellation`) is an ordinary 8-byte ARC object: an [`ObjHeader`] followed by
//! one pointer-sized payload word holding `Box<T>`. The handle's static
//! [`TypeDesc`] carries a distinct `type_id`, `TypeFlags::SHAREABLE`, and a
//! `destroy_fields` hook ([`destroy_boxed`]) that drops the box exactly once on
//! final strong release, so `rt_rc_inc` / `rt_rc_dec` / `rt_make_shared` work
//! uniformly. Handles are allocated directly in `Shared(1)` mode because the
//! runtime state they own is always reachable from several tasks.

use std::sync::atomic::{AtomicPtr, Ordering};

use finch_abi::{OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::arc::header::{alloc_obj_shared, rt_rc_dec_acyclic, rt_rc_inc};

/// Total fixed allocation size of a boxed-payload runtime handle.
pub(crate) const HANDLE_OBJ_SIZE: usize = OBJ_HEADER_SIZE + core::mem::size_of::<usize>();

/// Builds the static descriptor for a boxed-payload runtime handle.
pub(crate) const fn handle_desc(
    type_id: u64,
    destroy: extern "C" fn(payload: *mut u8),
) -> TypeDesc {
    TypeDesc {
        type_id,
        size: HANDLE_OBJ_SIZE,
        align: OBJ_HEADER_ALIGN,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::SHAREABLE,
        drop_hook: None,
        destroy_fields: Some(destroy),
        visit_strong: None,
        promote_children: None,
    }
}

/// Reads the boxed payload pointer stored in a handle's payload word.
///
/// # Safety
/// `payload` must point to the readable, pointer-aligned payload word of a
/// live boxed-payload handle.
// KANI: proof_rt_handle_payload_roundtrip
pub(crate) unsafe fn read_payload_word<T>(payload: *const u8) -> *mut T {
    // SAFETY: Caller guarantees `payload` is a readable aligned payload word.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { core::ptr::read(payload.cast::<*mut T>()) }
}

/// Writes the boxed payload pointer into a handle's payload word.
///
/// # Safety
/// `payload` must point to the writable, pointer-aligned payload word of a
/// handle exclusively owned by the caller.
// KANI: proof_rt_handle_payload_roundtrip
pub(crate) unsafe fn write_payload_word<T>(payload: *mut u8, value: *mut T) {
    // SAFETY: Caller guarantees `payload` is a writable aligned payload word.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { core::ptr::write(payload.cast::<*mut T>(), value) }
}

/// `destroy_fields` hook dropping the `Box<T>` stored in a handle payload once.
pub(crate) extern "C" fn destroy_boxed<T>(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    // SAFETY: The runtime only invokes `destroy_fields` with the payload of a
    // dead handle created by `new_handle::<T>` (one aligned pointer word).
    // KANI: proof_rt_handle_payload_roundtrip
    let boxed = unsafe { read_payload_word::<T>(payload) };
    if boxed.is_null() {
        return;
    }
    // SAFETY: Clear the word first so a (forbidden) second call is a no-op.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { write_payload_word::<T>(payload, core::ptr::null_mut()) };
    // SAFETY: `boxed` came from `Box::into_raw` in `new_handle` and is dropped once.
    // KANI: proof_rt_handle_payload_roundtrip
    drop(unsafe { Box::from_raw(boxed) });
}

/// Allocates a `Shared(1)` handle owning `value` (`+1` returned to the caller).
pub(crate) fn new_handle<T>(desc: &'static TypeDesc, value: T) -> *mut ObjHeader {
    let raw = Box::into_raw(Box::new(value));
    // SAFETY: `desc` is a valid `'static` handle descriptor (8-byte aligned).
    // KANI: proof_rt_handle_payload_roundtrip
    let obj = unsafe { alloc_obj_shared(desc) };
    // SAFETY: `obj` is a fresh allocation of `HANDLE_OBJ_SIZE` bytes whose
    // payload word lives at `OBJ_HEADER_SIZE` and is exclusively ours.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { write_payload_word(obj.cast::<u8>().add(OBJ_HEADER_SIZE), raw) };
    obj
}

/// Publish the declaration's permanent claim and give each read its own pin.
///
/// # Safety
/// `slot` starts null and is exclusively managed here until all readers exit.
/// Every initializer for this slot must return one owned claim on a fresh
/// shared, acyclic handle of the same type.
// SAFETY: The compiler dedicates one zero-initialized slot to each declaration.
// KANI: proof_module_atomic_identity, proof_service_c_abi_null_and_lifecycle_guards
pub(crate) unsafe fn module_handle(
    slot: &AtomicPtr<ObjHeader>,
    init: impl FnOnce() -> *mut ObjHeader,
) -> *mut ObjHeader {
    let mut stored = slot.load(Ordering::Acquire);
    if stored.is_null() {
        let candidate = init();
        stored = match slot.compare_exchange(stored, candidate, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => candidate,
            Err(winner) => {
                // SAFETY: The failed exchange never published this sole claim.
                // KANI: proof_module_atomic_identity, proof_service_c_abi_null_and_lifecycle_guards
                unsafe { rt_rc_dec_acyclic(candidate) };
                winner
            }
        };
    }
    // SAFETY: The slot holds a permanent claim on the published object.
    // KANI: proof_module_atomic_identity, proof_service_c_abi_null_and_lifecycle_guards
    unsafe { rt_rc_inc(stored) };
    stored
}

/// Allocates a `Shared(1)` handle owning `value`, wrapped as an RAII claim.
pub(crate) fn new_owned_handle<T>(desc: &'static TypeDesc, value: T) -> OwnedHandle {
    OwnedHandle(new_handle(desc, value))
}

/// Borrows the boxed payload of `obj` if it is a live handle of `desc`'s type.
///
/// Returns `None` for null pointers or handles of a different type.
///
/// # Safety
/// `obj` must be null or a live ARC object pointer, and the returned reference
/// must not outlive the caller's (borrowed) claim on `obj`.
// KANI: proof_rt_handle_payload_roundtrip
pub(crate) unsafe fn handle_ref<'a, T>(
    obj: *const ObjHeader,
    desc: &'static TypeDesc,
) -> Option<&'a T> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: `obj` is a live ARC object carrying a valid `'static` TypeDesc.
    // KANI: proof_rt_handle_payload_roundtrip
    let actual = unsafe { (*obj).desc() };
    if actual.type_id != desc.type_id || actual.size != HANDLE_OBJ_SIZE {
        return None;
    }
    // SAFETY: Matching type ID implies `obj` was built by `new_handle::<T>`.
    // KANI: proof_rt_handle_payload_roundtrip
    let boxed = unsafe { read_payload_word::<T>(obj.cast::<u8>().add(OBJ_HEADER_SIZE)) };
    if boxed.is_null() {
        return None;
    }
    // SAFETY: The box stays alive while the caller holds its claim on `obj`.
    // KANI: proof_rt_handle_payload_roundtrip
    Some(unsafe { &*boxed })
}

/// Tie a borrowed opaque input to one stack argument, like `Input::from_slot`.
///
/// # Safety
/// The slot holds null or a live claim throughout the call. The descriptor
/// must identify exactly the boxed type `T`.
// SAFETY: Only ABI adapters holding the caller's claim may construct this borrow.
// KANI: proof_rt_handle_payload_roundtrip
pub(crate) unsafe fn borrow_from_slot<'a, T>(
    slot: &'a *const ObjHeader,
    desc: &'static TypeDesc,
) -> Option<&'a T> {
    // SAFETY: The caller holds the claim through the slot's lifetime.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { handle_ref(*slot, desc) }
}

/// RAII strong reference to a runtime handle (released with `rt_rc_dec`).
pub(crate) struct OwnedHandle(*mut ObjHeader);

// SAFETY: Runtime handles are created `Shared` (atomic counts) and their
// payloads are `Sync` runtime state, so claims may move across tasks.
// KANI: proof_rt_handle_payload_roundtrip
unsafe impl Send for OwnedHandle {}
// SAFETY: See `Send`; shared borrows only read the immutable handle pointer.
// KANI: proof_rt_handle_payload_roundtrip
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Retains `obj` (`+1`) and wraps the new claim. Returns `None` for null.
    ///
    /// # Safety
    /// `obj` must be null or a live ARC object.
    // KANI: proof_rt_handle_payload_roundtrip
    pub(crate) unsafe fn retain(obj: *mut ObjHeader) -> Option<Self> {
        if obj.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `obj` is live.
        // KANI: proof_rt_handle_payload_roundtrip
        unsafe { crate::arc::header::rt_rc_inc(obj) };
        Some(Self(obj))
    }

    /// Returns the raw handle pointer (borrowed; claim stays with `self`).
    pub(crate) fn as_ptr(&self) -> *mut ObjHeader {
        self.0
    }

    /// Returns a fresh `+1` claim for the caller (keeps `self`'s claim).
    pub(crate) fn clone_raw(&self) -> *mut ObjHeader {
        // SAFETY: `self` holds a live strong claim on `self.0`.
        // KANI: proof_rt_handle_payload_roundtrip
        unsafe { crate::arc::header::rt_rc_inc(self.0) };
        self.0
    }

    /// Transfers `self`'s claim to the caller as a raw `+1` pointer.
    pub(crate) fn into_raw(self) -> *mut ObjHeader {
        let ptr = self.0;
        core::mem::forget(self);
        ptr
    }
}

impl Clone for OwnedHandle {
    fn clone(&self) -> Self {
        Self(self.clone_raw())
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self` owns exactly one strong claim on the live `self.0`.
        // KANI: proof_rt_handle_payload_roundtrip
        unsafe { crate::arc::header::rt_rc_dec(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Probe(Arc<AtomicUsize>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    static PROBE_DESC: TypeDesc = handle_desc(0x7E57_0001, destroy_boxed::<Probe>);
    static OTHER_DESC: TypeDesc = handle_desc(0x7E57_0002, destroy_boxed::<u64>);

    #[test]
    fn handle_drops_payload_once_on_final_release() {
        let drops = Arc::new(AtomicUsize::new(0));
        let obj = new_handle(&PROBE_DESC, Probe(Arc::clone(&drops)));
        // SAFETY: `obj` is a live handle.
        let held = unsafe { OwnedHandle::retain(obj) }.unwrap();
        // SAFETY: `obj` is live; type check accepts PROBE_DESC and rejects OTHER_DESC.
        unsafe {
            assert!(handle_ref::<Probe>(obj, &PROBE_DESC).is_some());
            assert!(handle_ref::<u64>(obj, &OTHER_DESC).is_none());
            crate::arc::header::rt_rc_dec(obj);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(held);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
