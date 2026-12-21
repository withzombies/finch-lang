//! These fixtures own only acyclic leaves, with no weak references, user
//! hooks or deferred native disposal. Kani 0.68 cannot compile the macOS
//! destructor registration used by the thread-local destruction queue.
//! The string proofs also call the raw allocation kernel, bypassing only
//! one-time registration of the cycle collector's storage cleanup hook.
#![allow(dead_code)]
use crate::arc::worklist::destroy_object_hooks_and_free_with_visitor;
use crate::collections::string::STRING_TYPE_DESC;
use core::sync::atomic::Ordering;
use finch_abi::ObjHeader;

pub(super) unsafe fn reject_suspect(_: *mut ObjHeader) {
    panic!("acyclic leaf entered the cycle collector")
}

extern "C" fn reject_child(_: *mut ObjHeader, _: *mut u8) {
    panic!("unexpected child on a leaf")
}

// A single leaf has no children to queue. Check the preconditions, then
// invoke the same finalization kernel as a popped worklist entry.
pub(super) unsafe fn destroy(obj: *mut ObjHeader) {
    assert!(!obj.is_null());
    // SAFETY: The decrement kernel transferred the final strong claim.
    unsafe {
        let desc = (*obj).desc();
        assert_eq!((*obj).count.load(Ordering::Acquire), 0);
        assert!(!(*obj).is_buffered() && !desc.flags.can_cycle());
        assert!(desc.drop_hook.is_none() && desc.promote_children.is_none());
        assert!(
            core::ptr::eq(desc, &STRING_TYPE_DESC)
                || core::ptr::eq(desc, &super::mega_arc_weak::MEGA_ARC_DESC)
        );
        assert!(desc.visit_strong.is_none());
        destroy_object_hooks_and_free_with_visitor(obj, reject_child);
    }
}
