//! Each proof owns one allocation. No other task, weak observer or queue
//! entry exists. Keep the header operations and real deallocators.
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use finch_abi::ObjHeader;

use crate::arc::{cycles, header, weak};

struct Registry {
    buffered: AtomicBool,
    invalidations: AtomicUsize,
}

static REGISTRY: Registry = Registry {
    buffered: AtomicBool::new(false),
    invalidations: AtomicUsize::new(0),
};

// SAFETY: The release retained a second local owner of this private class.
pub(super) unsafe fn record_suspect(obj: *mut ObjHeader) {
    // SAFETY: This is the only object the task can register.
    unsafe {
        assert!(core::ptr::eq((*obj).desc_ptr(), &super::CYCLIC));
        assert!(cycles::suspect_mark_purple_if_local(obj));
    }
    assert!(!REGISTRY.buffered.swap(true, Relaxed));
}

// SAFETY: Only the constructor's live object can be linked here.
pub(super) unsafe fn unlink(obj: *mut ObjHeader) {
    assert!(REGISTRY.buffered.swap(false, Relaxed));
    // SAFETY: The owning task still holds the object's only claim.
    unsafe {
        assert!((*obj).is_buffered() && (*obj).raw_count_word(Relaxed) == 1);
        cycles::suspect_clear_unlinked_header(obj);
    }
}

// SAFETY: At the invalidation boundary the header has to be dead but
// still allocated. Check what an upgrade would observe before clearing
// its target. The real weak registry has independent slot proofs.
pub(super) unsafe fn invalidate(obj: *mut ObjHeader) {
    assert!(header::live_allocations() == 1 && !obj.is_null());
    let mut slot = weak::WeakTargetState {
        target: obj,
        dead: false,
    };
    // SAFETY: This slot is private and storage remains live until return.
    unsafe {
        assert!(
            !REGISTRY.buffered.load(Relaxed) && !(*obj).is_buffered(),
            "unlink the constructor before weak invalidation"
        );
        assert!(
            weak::weak_state_try_upgrade(&mut slot).is_null() && slot.dead && slot.target.is_null(),
            "a rolled-back constructor cannot regain a strong claim"
        );
    }
    REGISTRY.invalidations.fetch_add(1, Relaxed);
}

// SAFETY: The constructor still has one independent live claim.
pub(super) unsafe fn unexpected_final(_: *mut ObjHeader) {
    panic!("released the constructor's claim");
}

// The rollback fixtures use fixed class and actor descriptors. An indirect
// call through either descriptor must never dispatch to a collection. Fail
// at that boundary instead of recursively expanding unrelated element drops.
pub(super) extern "C" fn unexpected_collection(_: *mut u8) {
    panic!("a fixed allocation cannot run a collection destructor");
}

// The same boundary for the generic table destructor.
pub(super) extern "C" fn unexpected_table<O>(payload: *mut u8) {
    unexpected_collection(payload);
}

// SAFETY: The queue receives exactly one dead acyclic leaf. Hook dispatch
// is checked in proof_worklist_leaf_drop. Here the payload is a borrowed
// event pointer with no owned fields, so raw deallocation suffices.
pub(super) unsafe fn destroy_leaf(obj: *mut ObjHeader) {
    // SAFETY: The sole finalized object matches the fixed class layout.
    unsafe {
        assert!((*obj).raw_count_word(Relaxed) == 0 && !(*obj).is_buffered());
        assert!(core::ptr::eq((*obj).desc_ptr(), &super::CLASS));
        header::dealloc_fixed_object(obj, &super::CLASS);
    }
}

pub(super) fn finished(rollback: bool) {
    assert!(
        REGISTRY.invalidations.load(Relaxed) == usize::from(rollback),
        "rollback invalidates observers exactly once"
    );
    assert!(
        header::total_allocations() == 1
            && header::total_deallocations() == 1
            && header::live_allocations() == 0,
        "release the allocation exactly once"
    );
}
