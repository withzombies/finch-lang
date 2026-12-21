//! A class can own both an edge in a cycle and a weak slot. Visiting only
//! the strong edges misses part of the work in its generated field destructor.

use std::ptr;

use finch_abi::{OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};
use finch_rt::arc::{
    WeakControlBlock, flush_suspects_current, is_sweeping_current, live_weak_blocks, rt_alloc_obj,
    rt_rc_dec_cyclic, rt_rc_inc, rt_weak_destroy, rt_weak_load, rt_weak_store,
};

#[repr(C)]
struct Fields {
    next: *mut ObjHeader,
    observer: *mut WeakControlBlock,
}

extern "C" fn visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: NODE installs this visitor for a live Fields payload.
    callback(unsafe { (*payload.cast::<Fields>()).next }, ctx);
}

extern "C" fn destroy(payload: *mut u8) {
    // SAFETY: NODE owns each of these claims exactly once. The group holds
    // teardown references to the strong targets until every field is gone.
    unsafe {
        let fields = payload.cast::<Fields>();
        rt_weak_destroy(&raw mut (*fields).observer);
        rt_rc_dec_cyclic((*fields).next);
    }
}

static NODE: TypeDesc = TypeDesc {
    type_id: 0xCA_1101,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    align: 8,
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: Some(destroy),
    visit_strong: Some(visit),
    promote_children: None,
};

#[test]
fn retired_ring_releases_its_own_weak_slots_and_invalidates_outside_observers() {
    let baseline = live_weak_blocks();
    // SAFETY: Each node begins with one local claim. Each strong edge adds
    // one. Both observers in the ring and one outside own weak claims only.
    unsafe {
        let a = rt_alloc_obj(&NODE);
        let b = rt_alloc_obj(&NODE);
        for (from, to) in [(a, b), (b, a)] {
            let fields = from.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Fields>();
            rt_rc_inc(to);
            fields.write(Fields {
                next: to,
                observer: ptr::null_mut(),
            });
            rt_weak_store(&raw mut (*fields).observer, to);
        }
        let mut observer = ptr::null_mut();
        rt_weak_store(&raw mut observer, a);

        rt_rc_dec_cyclic(a);
        assert_eq!(flush_suspects_current(), 0, "b still owns the ring");
        let held = rt_weak_load(&raw mut observer);
        assert_eq!(held, a);
        rt_rc_dec_cyclic(held);
        rt_rc_dec_cyclic(b);
        assert_eq!(flush_suspects_current(), 2);
        assert!(rt_weak_load(&raw mut observer).is_null());
        assert!(!is_sweeping_current());
        rt_weak_destroy(&raw mut observer);
        assert_eq!(
            live_weak_blocks(),
            baseline,
            "the dead ring retained weak slots"
        );
    }
}
