//! Heap-backed iterative destruction worklist (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
//!
//! Dropping deeply nested object graphs (such as a 100,000-node linked list)
//! must never grow the native call stack in proportion to their depth.
//! When an object's final strong release occurs while this thread is already
//! draining the worklist, the newly dead object is pushed onto the heap queue
//! instead of recursing.
//!
//! For each dead object popped from the worklist, destruction follows the exact
//! book order (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`):
//! 1. Leave the list that the `buffered` bit stands for: the suspects of this
//!    task, or the roots of the search for unreachable groups.
//! 2. Invalidate weak references (`invalidate_weak_for`) **before** `Drop.drop`.
//! 3. Run `TypeDesc.drop_hook` once (if present).
//! 4. Release strong child fields (via `destroy_fields`, or `visit_strong` when
//!    `destroy_fields` is absent) — any child reaching count `0` is queued
//!    iteratively rather than destroyed recursively.
//! 5. Free the object's allocation (for fixed-size objects; `VARIABLE_SIZE`
//!    buffers free their own variable-length storage inside `destroy_fields`).

use std::cell::RefCell;

use finch_abi::ObjHeader;

use crate::arc::header::{dealloc_fixed_object, record_drop_hook, rt_rc_dec, unlink_buffered};
use crate::arc::weak::invalidate_weak_for;

pub(crate) struct DestroyWorklist {
    pub(crate) active: bool,
    pub(crate) queue: Vec<*mut ObjHeader>,
}

impl DestroyWorklist {
    pub(crate) const fn new() -> Self {
        Self {
            active: false,
            queue: Vec::new(),
        }
    }

    /// Enqueues `obj` and returns `true` iff this caller transitioned the
    /// worklist from inactive to active and must drain it iteratively.
    pub(crate) fn push_and_enter(&mut self, obj: *mut ObjHeader) -> bool {
        self.queue.push(obj);
        if self.active {
            false
        } else {
            self.active = true;
            true
        }
    }

    /// Pops the next queued dead object to destroy.
    pub(crate) fn pop_next(&mut self) -> Option<*mut ObjHeader> {
        self.queue.pop()
    }
}

thread_local! {
    static WORKLIST: RefCell<DestroyWorklist> = const { RefCell::new(DestroyWorklist::new()) };
}

#[inline]
fn with_worklist<R>(operation: impl FnOnce(&RefCell<DestroyWorklist>) -> R) -> R {
    WORKLIST.with(operation)
}

/// Release the drain flag even if a test hook panics. Only the outermost
/// call holds this guard. No RefCell borrow may span a destructor callback.
struct ActiveGuard<'a>(&'a RefCell<DestroyWorklist>);

pub(crate) fn is_destroying() -> bool {
    with_worklist(|cell| cell.borrow().active)
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut list = self.0.borrow_mut();
        list.active = false;
        list.queue.clear();
    }
}

/// Callback used when a `TypeDesc` provides `visit_strong` without a custom
/// `destroy_fields` routine: releases each visited strong child through
/// `rt_rc_dec`, which enqueues dead children onto the active worklist.
extern "C" fn release_visited_child(child: *mut ObjHeader, _ctx: *mut u8) {
    if child.is_null() {
        return;
    }
    // SAFETY: `visit_strong` yields each owned strong child pointer once during
    // teardown; decrementing it transfers/releases the parent's claim.
    // KANI: proof_worklist_visitor_release
    unsafe {
        rt_rc_dec(child);
    }
}

/// Schedules `obj` for destruction on the thread-local iterative worklist.
///
/// If a destruction loop is already active on this thread, `obj` is pushed onto
/// the heap queue and this function returns immediately in O(1) stack space.
/// Otherwise, this function drains the entire worklist iteratively before
/// returning.
///
/// # Safety
/// `obj` must be a valid, non-null `ObjHeader` whose strong count has just
/// transitioned to `0` (with `Acquire` synchronization already established for
/// shared objects), giving the caller exclusive ownership to destroy and free
/// `obj`.
// KANI: proof_worklist_queue_drain
pub(crate) unsafe fn destroy_object_iterative(obj: *mut ObjHeader) {
    if obj.is_null() {
        return;
    }

    let drained = with_worklist(|cell| {
        if !cell.borrow_mut().push_and_enter(obj) {
            return false;
        }
        let _active = ActiveGuard(cell);
        loop {
            let next = cell.borrow_mut().pop_next();
            let Some(cur) = next else {
                break;
            };
            // SAFETY: The last release transferred exclusive ownership of
            // each queued object. Its count remains zero until reclamation.
            // KANI: proof_worklist_queue_drain
            unsafe {
                destroy_single_object(cur);
            }
        }
        true
    });
    if drained {
        crate::batteries_sys::dispose::flush(false);
    }
}

/// Pure TLS/lock-free destruction kernel parameterized by the `visit_strong`
/// child-release callback so Kani can verify the exact `drop_hook -> destroy_fields
/// -> dealloc_fixed_object` pipeline without pulling in global registries.
///
/// # Safety
/// `obj` must be a valid, non-null `ObjHeader` with strong count `0`, already
/// unlinked from any suspect list and weak table, owned exclusively here.
// KANI: proof_worklist_visitor_release
#[cfg_attr(kani, kani::requires(crate::kani_proofs::worklist::dead_header(obj)))]
pub(crate) unsafe fn destroy_object_hooks_and_free_with_visitor(
    obj: *mut ObjHeader,
    visit_cb: finch_abi::VisitCallbackFn,
) {
    // 3. Read static `TypeDesc` metadata before invoking hooks or freeing.
    // SAFETY: `obj` carries a valid `'static` `TypeDesc` pointer.
    // KANI: proof_worklist_visitor_release
    let desc = unsafe { (*obj).desc() };
    // SAFETY: `desc.payload_offset` is within the allocation of `obj`.
    // KANI: proof_worklist_visitor_release
    let payload = unsafe { obj.cast::<u8>().add(desc.payload_offset) };

    // 4. Invoke user-defined `Drop.drop` once (if present).
    if let Some(drop_hook) = desc.drop_hook {
        record_drop_hook();
        drop_hook(payload);
    }

    // 5. Release owned fields (enqueuing any newly dead children iteratively).
    if let Some(destroy_fields) = desc.destroy_fields {
        destroy_fields(payload);
    } else if let Some(visit_strong) = desc.visit_strong {
        visit_strong(payload, visit_cb, core::ptr::null_mut());
    }

    // 6. Deallocate fixed-size object storage (`VARIABLE_SIZE` buffers free
    // their own variable-length storage inside `destroy_fields`).
    if !desc.flags.is_variable_size() {
        // SAFETY: `obj` was allocated with `(desc.size, desc.align)` and is no
        // longer referenced by any strong claim, weak control block, or suspect list.
        // KANI: proof_worklist_visitor_release
        unsafe {
            dealloc_fixed_object(obj, desc);
        }
    }
}

/// Run the descriptor with the normal child-release callback. Final child
/// releases join the worklist already active on this thread.
///
/// # Safety
/// Same exclusive ownership preconditions as [`destroy_object_hooks_and_free_with_visitor`].
// KANI: proof_worklist_visitor_release
#[cfg_attr(kani, kani::requires(crate::kani_proofs::worklist::dead_header(obj)))]
pub(crate) unsafe fn destroy_object_hooks_and_free(obj: *mut ObjHeader) {
    // SAFETY: Forwarded from caller contract.
    // KANI: proof_worklist_visitor_release
    unsafe {
        destroy_object_hooks_and_free_with_visitor(obj, release_visited_child);
    }
}

/// Destroys a single object whose strong count is `0`. Any child releases that
/// hit count `0` are enqueued onto `WORKLIST` rather than recursing.
///
/// # Safety
/// `obj` must be a valid, non-null `ObjHeader` with strong count `0` and
/// exclusive ownership held by this destruction step.
// KANI: proof_worklist_visitor_release
#[cfg_attr(kani, kani::requires(crate::kani_proofs::worklist::dead_header(obj)))]
pub(crate) unsafe fn destroy_single_object(obj: *mut ObjHeader) {
    // 1. Leave the list of suspects or the table of roots. That search must
    // hear of the death before a field is released.
    // SAFETY: `obj` is live header memory not yet deallocated.
    // KANI: proof_worklist_visitor_release
    let is_buffered = unsafe { (*obj).is_buffered() };
    if is_buffered {
        // SAFETY: `obj` keeps its header and its fields until this returns.
        // KANI: proof_worklist_visitor_release
        unsafe {
            unlink_buffered(obj);
        }
    }

    // 2. Invalidate all weak references to `obj` BEFORE running `Drop.drop`.
    // SAFETY: `obj` has strong count `0` and is about to be destroyed.
    // KANI: proof_worklist_leaf_drop
    unsafe {
        invalidate_weak_for(obj);
    }

    // SAFETY: `obj` is unlinked and weak-invalidated; run hooks and free.
    // KANI: proof_worklist_leaf_drop
    unsafe {
        destroy_object_hooks_and_free(obj);
    }
}
