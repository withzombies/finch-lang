//! Generic ARC runtime handles (`*mut ObjHeader`) owning one boxed Rust value.
//!
//! Every TBB runtime handle (`Pool`, `Stream`, stream cursor, `Feeder`,
//! `Cancellation`) is an ordinary ARC object: an [`ObjHeader`] followed by
//! one pointer-sized payload word holding `Box<T>`. The handle's static
//! [`TypeDesc`] carries a distinct `type_id`, `TypeFlags::SHAREABLE`, and a
//! `destroy_fields` hook ([`destroy_boxed`]) that drops the box exactly once on
//! final strong release, so `rt_rc_inc` / `rt_rc_dec` / `rt_make_shared` work
//! uniformly. Handles are allocated directly in `Shared(1)` mode because the
//! runtime state they own is always reachable from several tasks.

use std::sync::atomic::{AtomicPtr, Ordering};

use finch_abi::{OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::arc::header::{alloc_obj_shared, rt_rc_dec_acyclic, rt_rc_inc};
use crate::arc::obj_claim::Claim;

/// Total fixed allocation size of a boxed-payload runtime handle.
pub(crate) const HANDLE_OBJ_SIZE: usize = OBJ_HEADER_SIZE + core::mem::size_of::<usize>();

/// The static descriptor identifies one handle kind. Its private fields
/// bind the exact payload type to both allocation and destruction. Keep
/// `T` invariant so a different type cannot borrow the same descriptor.
pub(crate) struct HandleDesc<T> {
    raw: TypeDesc,
    // This marker is always null. AtomicPtr is invariant in T and prevents
    // promotion of a const descriptor to a shared address. Distinct named
    // statics stay disjoint even when the compiler merges identical hooks.
    _payload: AtomicPtr<T>,
}

impl<T: Send + Sync + 'static> HandleDesc<T> {
    pub(crate) const fn new(type_id: u64) -> Self {
        Self {
            raw: TypeDesc {
                type_id,
                size: HANDLE_OBJ_SIZE,
                align: OBJ_HEADER_ALIGN,
                payload_offset: OBJ_HEADER_SIZE,
                flags: TypeFlags::SHAREABLE,
                drop_hook: None,
                destroy_fields: Some(destroy_boxed::<T>),
                visit_strong: None,
                promote_children: None,
            },
            _payload: AtomicPtr::new(core::ptr::null_mut()),
        }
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
extern "C" fn destroy_boxed<T>(payload: *mut u8) {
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
pub(crate) fn new_handle<T: Send + Sync + 'static>(
    desc: &'static HandleDesc<T>,
    value: T,
) -> *mut ObjHeader {
    let raw = Box::into_raw(Box::new(value));
    // SAFETY: `desc` is a valid `'static` handle descriptor (8-byte aligned).
    // KANI: proof_rt_handle_payload_roundtrip
    let obj = unsafe { alloc_obj_shared(&desc.raw) };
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
#[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::shared_or_empty(slot.load(Ordering::Acquire))))]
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
                // KANI: proof_module_handle_publication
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
pub(crate) fn new_owned_handle<T: Send + Sync + 'static>(
    desc: &'static HandleDesc<T>,
    value: T,
) -> OwnedHandle {
    let obj = new_handle(desc, value);
    // SAFETY: new_handle returns a fresh shared claim on this payload.
    // KANI: proof_rt_handle_payload_roundtrip
    OwnedHandle(unsafe { Claim::take(obj) })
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
    desc: &'static HandleDesc<T>,
) -> Option<&'a T> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: `obj` is a live ARC object carrying a valid `'static` TypeDesc.
    // KANI: proof_rt_handle_payload_roundtrip
    let actual = unsafe { (*obj).desc() };
    // Numeric IDs can collide. Only the original static descriptor ties
    // this allocation to the Rust payload type and its destruction hook.
    if !core::ptr::eq(actual, &desc.raw) {
        return None;
    }
    // SAFETY: Descriptor identity establishes a live handle of exactly `T`.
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
/// The slot holds null or a live claim throughout the call. A descriptor
/// mismatch returns `None` without borrowing the payload.
// SAFETY: Only ABI adapters holding the caller's claim may construct this borrow.
// KANI: proof_rt_handle_payload_roundtrip
pub(crate) unsafe fn borrow_from_slot<'a, T>(
    slot: &'a *const ObjHeader,
    desc: &'static HandleDesc<T>,
) -> Option<&'a T> {
    // SAFETY: The caller holds the claim through the slot's lifetime.
    // KANI: proof_rt_handle_payload_roundtrip
    unsafe { handle_ref(*slot, desc) }
}

/// A live claim whose graph has already been promoted. The payload and
/// every object accessible through it must support the intended task use.
#[derive(Clone)]
#[repr(transparent)]
pub(crate) struct OwnedHandle(Claim);

// SAFETY: Construction requires a shared graph with a thread-safe payload.
// The raw local claim cannot cross tasks until this boundary.
// KANI: proof_rt_handle_payload_roundtrip
unsafe impl Send for OwnedHandle {}
// SAFETY: Shared borrows read an immutable pointer and clone with atomic ARC.
// KANI: proof_rt_handle_payload_roundtrip
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Retain an object that can already be used on other tasks.
    ///
    /// # Safety
    /// A non-null object is live, promoted and safe to share.
    // KANI: proof_rt_handle_payload_roundtrip
    #[inline]
    #[cfg_attr(kani, kani::requires(crate::kani_proofs::arc::shared_or_empty(obj)))]
    pub(crate) unsafe fn retain(obj: *mut ObjHeader) -> Option<Self> {
        if obj.is_null() {
            return None;
        }
        // SAFETY: The caller guarantees the borrowed object stays alive.
        // KANI: proof_rt_handle_payload_roundtrip
        Some(Self(unsafe { Claim::retain(obj) }))
    }

    /// Capture a potentially task-local input for a stream.
    ///
    /// # Safety
    /// A non-null input must be held live, eligible for promotion on this
    /// task, and safe for concurrent use once promoted.
    // KANI: proof_stream_array_capture
    #[inline]
    pub(crate) unsafe fn capture(obj: *mut ObjHeader) -> Option<Self> {
        if obj.is_null() {
            return None;
        }
        // SAFETY: The caller holds the claim during graph promotion.
        // KANI: proof_stream_array_capture
        let held = unsafe { Claim::capture(obj) };
        #[cfg(kani)]
        assert!(crate::kani_proofs::arc::shared_or_empty(held.as_ptr()));
        Some(Self(held))
    }

    /// Borrow a matching boxed payload for at most the life of this claim.
    pub(crate) fn payload<T>(&self, desc: &'static HandleDesc<T>) -> Option<&T> {
        // SAFETY: The guard keeps the object live. Descriptor identity
        // establishes the exact boxed type before any payload access.
        // KANI: proof_rt_handle_payload_roundtrip
        unsafe { handle_ref(self.as_ptr(), desc) }
    }

    /// Borrow the handle while keeping the reference alive.
    #[inline]
    pub(crate) fn as_ptr(&self) -> *mut ObjHeader {
        self.0.as_ptr()
    }

    /// Transfer this claim to the caller.
    #[inline]
    pub(crate) fn into_raw(self) -> *mut ObjHeader {
        self.0.into_raw()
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

    static PROBE_DESC: HandleDesc<Probe> = HandleDesc::new(0x7E57_0001);
    static OTHER_DESC: HandleDesc<u64> = HandleDesc::new(0x7E57_0002);

    #[test]
    fn distinct_handles_with_the_same_id_are_not_interchangeable() {
        // Same size, alignment, and destruction code. Both projections are
        // safe Rust, so only the exact descriptor may expose the payload.
        static WORD: HandleDesc<u32> = HandleDesc::new(17);
        static SCALAR: HandleDesc<char> = HandleDesc::new(17);
        let handle = new_owned_handle(&WORD, u32::from('a'));
        assert_eq!(handle.payload(&WORD), Some(&u32::from('a')));
        assert!(handle.payload(&SCALAR).is_none());
    }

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
