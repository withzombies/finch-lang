//! Compiler-generated child packs have a destructor before entry, and
//! their completed payloads have a separate destructor until delivery.
//! The enclosing scope owns all lazy join handles. Reading a handle
//! transfers the value, while scope exit drops unclaimed values.
use std::sync::{Arc, Mutex};

use super::scope::{
    ChildHandle, ChildOutcome, JoinOutcome, Payload, RawPayload, RtChildEntryFn, RtScope, Scope,
};
use finch_abi::CallStatus;

type Discard = extern "C" fn(usize);
type Abandon = unsafe extern "C" fn(*mut u8);

/// Own an argument pack until its child entry takes responsibility for it.
pub(crate) struct Pack {
    ptr: *mut u8,
    abandon: Option<Abandon>,
}

// SAFETY: The compiler has promoted every shared argument and exclusively
// transferred the remaining handles. The pack has a single consuming owner.
// KANI: proof_par_result_ownership
unsafe impl Send for Pack {}

impl Pack {
    /// # Safety
    /// The pointer must be owned, transferable and valid for one invocation
    /// of either its matching entry or its matching abandonment callback.
    // SAFETY: Construction is limited to an admitted compiler-generated pack.
    // KANI: proof_par_result_ownership
    pub(crate) unsafe fn new(ptr: *mut u8, abandon: Abandon) -> Self {
        Self {
            ptr,
            abandon: Some(abandon),
        }
    }

    pub(crate) fn take(mut self) -> *mut u8 {
        self.abandon = None;
        self.ptr
    }
}

impl Drop for Pack {
    fn drop(&mut self) {
        if let Some(free) = self.abandon.take() {
            // SAFETY: This is the one unconsumed pack from Pack::new.
            // KANI: proof_par_result_ownership
            unsafe { free(self.ptr) };
        }
    }
}

/// A null destination leaves the destructor armed. On successful delivery
/// the generated caller copies out the payload and frees its record.
pub(crate) fn deliver(value: Payload, dest: Option<&mut usize>) -> u8 {
    if let Some(out) = dest {
        *out = value.into_raw_word();
    }
    CallStatus::Ok.as_u8()
}

enum Pending {
    Child(Arc<Scope>, ChildHandle),
    Inline(Mutex<Option<RawPayload>>),
}

/// An opaque reference borrowed from the enclosing scope until it ends.
pub struct RtOwnedParTask(Pending);

fn track(scope: &RtScope, slot: Pending) -> *const RtOwnedParTask {
    let handle = Arc::new(RtOwnedParTask(slot));
    let ptr = Arc::as_ptr(&handle);
    scope
        .par_slots
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(handle);
    ptr
}

fn outcome(word: usize, discard: Discard) -> RawPayload {
    RawPayload {
        word,
        drop_fn: Some(discard),
    }
}

/// The result record and the error slot have separate owners. A child
/// that published an error may also observe cancellation while unwinding.
/// Its error still wins, and no ordinary return record escapes that path.
pub(crate) fn finish_outcome(
    status: u8,
    word: usize,
    discard: Discard,
    error: Option<Payload>,
) -> ChildOutcome {
    let payload = outcome(word, discard);
    if let Some(error) = error {
        ChildOutcome::PropagatedErr(error)
    } else if status == CallStatus::Ok.as_u8() {
        ChildOutcome::Value(Payload::Raw(payload))
    } else {
        ChildOutcome::Cancelled
    }
}

/// Owns a scheduled child until delivery or scope teardown. A failing
/// propagating child publishes a separate error box before this entry
/// returns, so only a successful status carries an initialized result.
///
/// # Safety
/// The caller supplies a live scope, matching entry, pack and cleanup
/// functions. Entry consumes the pack and writes one owned outcome word.
// SAFETY: Generated calls use the declared signatures and the same layout
// for creation, invocation, abandonment and result cleanup.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_spawn_owned(
    scope: *mut RtScope,
    entry: RtChildEntryFn,
    ctx: *mut u8,
    abandon: Abandon,
    discard: Discard,
    propagates_err: u8,
) -> *const RtOwnedParTask {
    // SAFETY: The caller transfers the one typed argument pack.
    // KANI: proof_par_result_ownership
    let pack = unsafe { Pack::new(ctx, abandon) };
    // SAFETY: A non-null pointer is borrowed from the parent for admission.
    // KANI: proof_par_result_ownership
    let Some(scope) = (unsafe { scope.as_ref() }) else {
        return std::ptr::null();
    };
    let owner = Arc::clone(&scope.scope);
    let task = scope
        .scope
        .spawn_internal(propagates_err != 0, move |child| {
            let mut raw_scope = RtScope::from_arc(owner);
            if propagates_err != 0 {
                raw_scope.child_error = Some((child.child_id(), Mutex::new(None)));
            }
            let mut word = 0;
            // SAFETY: This is the unique consuming call. The stack scope and
            // output word stay live throughout the synchronous child entry.
            // KANI: proof_par_result_ownership
            let status = unsafe { entry(pack.take(), &mut raw_scope, child.child_id(), &mut word) };
            let error = raw_scope.child_error.take().and_then(|(_, slot)| {
                slot.into_inner()
                    .unwrap_or_else(|poison| poison.into_inner())
            });
            finish_outcome(status, word, discard, error)
        });
    task.map_or(std::ptr::null(), |h| {
        track(scope, Pending::Child(Arc::clone(&scope.scope), h))
    })
}

/// # Safety
/// A non-null scope is live. The word belongs to the matching generated
/// destructor and was initialized by the inline child entry.
// SAFETY: Ownership of the result is transferred exactly once.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_inline_owned(
    scope: *mut RtScope,
    status: u8,
    word: usize,
    discard: Discard,
) -> *const RtOwnedParTask {
    let payload = outcome(word, discard);
    // A pool may run a child on its parent's stack. Keep the result rooted
    // while draining candidates at the same point as a scheduled child.
    crate::arc::cycles::before_join();
    // SAFETY: The parent owns this live scope until drain completes.
    // KANI: proof_par_result_ownership
    let Some(scope) = (unsafe { scope.as_ref() }) else {
        return std::ptr::null();
    };
    if status != CallStatus::Ok.as_u8() {
        return std::ptr::null();
    }
    track(scope, Pending::Inline(Mutex::new(Some(payload))))
}

/// # Safety
/// A non-null handle must belong to a live enclosing scope, and a non-null
/// output must be exclusively writable for one machine word.
// SAFETY: The scope owns each stable slot through its last permitted read.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_join_owned(task: *const RtOwnedParTask, out: *mut usize) -> u8 {
    // SAFETY: The parent cannot end its scope until this call returns.
    // KANI: proof_par_result_ownership
    let Some(task) = (unsafe { task.as_ref() }) else {
        return CallStatus::Cancel.as_u8();
    };
    let payload = match &task.0 {
        Pending::Child(scope, handle) => match scope.join(*handle) {
            JoinOutcome::Value(value) => value,
            _ => return CallStatus::Cancel.as_u8(),
        },
        Pending::Inline(slot) => {
            let Some(raw) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() else {
                return CallStatus::Cancel.as_u8();
            };
            Payload::Raw(raw)
        }
    };
    // SAFETY: A non-null output is an exclusive writable word.
    // KANI: proof_par_result_ownership
    deliver(payload, unsafe { out.as_mut() })
}

/// # Safety
/// The error box has exactly the layout expected by its destructor and
/// by the enclosing scope. A non-null scope must be live.
// SAFETY: The generated call transfers the error, including on rejection.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_signal_owned_err(
    scope: *mut RtScope,
    word: usize,
    discard: Discard,
) {
    let error = Payload::Raw(outcome(word, discard));
    // SAFETY: The scope is borrowed for this call only.
    // KANI: proof_par_result_ownership
    if let Some(scope) = unsafe { scope.as_ref() } {
        if let Some((child, slot)) = &scope.child_error {
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
            scope.scope.signal_child_err_only(*child);
        } else if scope.scope.signal_parent_err(error) {
            // An inline child runs on the owner stack, so there is no
            // scheduled sibling ID. Stop the owner at its next poll.
            scope.scope.notify_owner_targeted();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn scope_spawn_drains_captureless_work_without_allocating_a_join_handle() {
        use crate::scope::scope::rt_scope_spawn_closure_void;
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        // SAFETY: The generated entry receives writable, aligned header
        // storage. The captureless environment is never dereferenced.
        unsafe extern "C" fn work(out: *mut u8, _: *mut u8) -> u8 {
            if out.addr().is_multiple_of(16) {
                STARTED.fetch_add(1, Ordering::Relaxed);
            }
            CallStatus::Ok.as_u8()
        }
        let mut scope = RtScope::from_arc(Scope::begin(None));
        for _ in 0..4 {
            // SAFETY: This live parent supervises the captureless closure.
            // No result handle exists for the caller to free.
            let status =
                unsafe { rt_scope_spawn_closure_void(&raw mut scope, work, std::ptr::null_mut()) };
            assert_eq!(status, CallStatus::Ok.as_u8());
        }
        let _ = scope.scope.drain();
        // SAFETY: Closed admission must reject this last call.
        let status =
            unsafe { rt_scope_spawn_closure_void(&raw mut scope, work, std::ptr::null_mut()) };
        assert_eq!(status, CallStatus::Cancel.as_u8());
        scope.scope.end();
        assert_eq!(STARTED.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn inline_payloads_use_stable_single_use_handles_until_scope_exit() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn discard(word: usize) {
            RELEASES.fetch_add(word, Ordering::Relaxed);
        }
        let mut scope = RtScope::from_arc(Scope::begin(None));
        let ok = CallStatus::Ok.as_u8();
        let cancel = CallStatus::Cancel.as_u8();
        let mut output = 0;
        // SAFETY: Every handle belongs to this still-live scope. The words
        // are scalar test values. No payload callback dereferences them.
        unsafe {
            let first = rt_par_inline_owned(&raw mut scope, ok, 1, discard);
            let ignored = rt_par_inline_owned(&raw mut scope, ok, 2, discard);
            let unread = rt_par_inline_owned(&raw mut scope, ok, 4, discard);
            assert!(!unread.is_null());
            assert!(rt_par_inline_owned(&raw mut scope, cancel, 8, discard).is_null());
            assert_eq!(rt_par_join_owned(first, &mut output), ok);
            assert_eq!(output, 1);
            assert_eq!(rt_par_join_owned(first, &mut output), cancel);
            assert_eq!(rt_par_join_owned(ignored, std::ptr::null_mut()), ok);
            assert_eq!(rt_par_join_owned(std::ptr::null(), &mut output), cancel);
        }
        assert_eq!(RELEASES.load(Ordering::Relaxed), 10);
        let _ = scope.scope.drain();
        scope.scope.end();
        drop(scope);
        assert_eq!(RELEASES.load(Ordering::Relaxed), 14);
    }

    #[test]
    fn rejected_and_unstarted_children_release_packs_without_invoking_entry() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        // SAFETY: The pack contains a pointer to one live byte.
        unsafe extern "C" fn abandon(ctx: *mut u8) {
            // SAFETY: This generated-pack stand-in is uniquely borrowed.
            unsafe {
                *ctx += 1;
            }
        }
        extern "C" fn discard(word: usize) {
            RELEASES.fetch_add(word, Ordering::Relaxed);
        }
        // SAFETY: No pointers are accessed in the unexpected entry case.
        unsafe extern "C" fn entry(_: *mut u8, _: *mut RtScope, _: u64, _: *mut usize) -> u8 {
            CallStatus::Cancel.as_u8()
        }
        let mut byte = 0_u8;
        let mut scope = RtScope::from_arc(Scope::begin(None));
        scope.scope.cancel();
        // SAFETY: Each call receives fresh access to the live local, and
        // the scope refuses all work before its admission check returns.
        unsafe {
            let pack = Pack::new(&mut byte, abandon);
            let moved = pack.take();
            assert_eq!(*moved, 0);
            assert!(
                rt_par_spawn_owned(&raw mut scope, entry, &mut byte, abandon, discard, 0).is_null()
            );
            assert_eq!(byte, 1);
            assert!(
                rt_par_spawn_owned(std::ptr::null_mut(), entry, &mut byte, abandon, discard, 0)
                    .is_null()
            );
            assert_eq!(byte, 2);
            rt_scope_signal_owned_err(std::ptr::null_mut(), 77, discard);
        }
        assert_eq!(RELEASES.load(Ordering::Relaxed), 77);
        let _ = scope.scope.drain();
        scope.scope.end();
    }
}
