//! Two bounded final releases. First the parent visitor gives up its
//! strong child edge while an external owner keeps the child alive. Then
//! a leaf with a weak observer loses its last strong claim. Kani uses
//! stack-backed objects and checks the handoff to fixed-size deallocation.
//! The queue proof also takes the real path through the leaf destructor. Native and
//! Miri smoke run the nested drain with real TLS, weak records and frees.
use core::{cell::Cell, ptr};
use finch_abi::{OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags, VisitCallbackFn};

#[cfg(not(kani))]
use crate::arc::rt_rc_dec;
#[cfg(not(kani))]
use crate::arc::worklist::is_destroying;
#[cfg(not(kani))]
use crate::arc::{alloc_obj_local, alloc_obj_shared};

#[cfg(kani)]
pub(crate) fn dead_header(obj: *const ObjHeader) -> bool {
    if !kani::mem::can_dereference(obj) {
        return false;
    }
    // SAFETY: Only the header is read here. The owning caller establishes
    // the descriptor, lifetime, payload layout and exclusive final claim.
    unsafe { (*obj).raw_count_word(core::sync::atomic::Ordering::Acquire) == 0 }
}

struct Events {
    order: Cell<u32>,
    #[cfg(not(kani))]
    active: Cell<bool>,
    weak_was_dead: Cell<bool>,
    #[cfg(kani)]
    weak: core::cell::RefCell<crate::arc::weak::WeakTargetState>,
    #[cfg(kani)]
    freed: Cell<bool>,
    #[cfg(not(kani))]
    weak: Cell<*mut crate::arc::WeakControlBlock>,
}

impl Events {
    fn record(&self, digit: u32) {
        self.order.set(10 * self.order.get() + digit);
        #[cfg(not(kani))]
        self.active.set(self.active.get() && is_destroying());
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Fields {
    events: *const Events,
    child: *mut ObjHeader,
}

static PARENT: TypeDesc = TypeDesc {
    type_id: 0x776f_726b_6c73_7401,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    align: align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::CAN_CYCLE.union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: Some(visit),
    promote_children: None,
};

static CHILD: TypeDesc = TypeDesc {
    type_id: 0x776f_726b_6c73_7402,
    flags: TypeFlags::SHAREABLE.union(TypeFlags::HAS_DROP),
    drop_hook: Some(child_drop),
    visit_strong: None,
    ..PARENT
};

extern "C" fn visit(payload: *mut u8, release: VisitCallbackFn, context: *mut u8) {
    // SAFETY: The parent holds one initialized Fields. Events outlives the drain.
    let fields = unsafe { payload.cast::<Fields>().read() };
    // SAFETY: The stack record is borrowed for both synchronous callbacks.
    let events = unsafe { &*fields.events };
    events.record(1);
    release(fields.child, context);
    events.record(2);
}

extern "C" fn child_drop(payload: *mut u8) {
    // SAFETY: The child payload is initialized. Both hooks execute before
    // the caller releases its stack record.
    let events = unsafe { &*payload.cast::<Fields>().read().events };
    events.record(3);
    #[cfg(kani)]
    let dead = events.weak.borrow().dead && events.weak.borrow().target.is_null();
    #[cfg(not(kani))]
    // SAFETY: The fixture owns this weak slot through the end of the drain.
    let dead = unsafe { crate::arc::rt_weak_load(events.weak.as_ptr()).is_null() };
    events.weak_was_dead.set(dead);
}

#[cfg(kani)]
mod boundary {
    use super::Fields;
    use crate::arc::worklist::DestroyWorklist;
    use core::{
        cell::RefCell,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use finch_abi::ObjHeader;

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static FLUSHES: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn with_queue<R>(operation: impl FnOnce(&RefCell<DestroyWorklist>) -> R) -> R {
        assert!(!ACTIVE.swap(true, Ordering::Relaxed));
        let queue = RefCell::new(DestroyWorklist::new());
        let result = operation(&queue);
        assert!(queue.borrow().queue.is_empty() && !queue.borrow().active);
        ACTIVE.store(false, Ordering::Relaxed);
        result
    }

    // SAFETY: One external owner outlives the parent visitor. This child
    // can never start a second drain. Exercise the real decrement kernel.
    pub(super) unsafe extern "C" fn release(obj: *mut ObjHeader) {
        use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
        // SAFETY: The visitor transfers one initialized strong pointer slot.
        assert!(unsafe { rc_dec_step_kernel(obj, true) } == RcDecStep::KeepAlive);
    }

    pub(super) fn flush(terminal: bool) {
        assert!(
            !terminal && !ACTIVE.load(Ordering::Relaxed),
            "flush cannot run during a destructor"
        );
        FLUSHES.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn check() {
        assert!(
            FLUSHES.load(Ordering::Relaxed) == 1,
            "flush once after draining the outer queue"
        );
    }

    // SAFETY: A fixture owns one stack slot with the descriptor's layout.
    // Check the allocator handoff without ever passing stack memory to it.
    pub(super) unsafe fn free(obj: *mut ObjHeader, desc: &finch_abi::TypeDesc) {
        assert!(super::dead_header(obj));
        // SAFETY: Both descriptors have identical initialized Fields.
        let events = unsafe {
            assert!(core::ptr::eq((*obj).desc(), desc));
            &*obj.add(1).cast::<Fields>().read().events
        };
        if desc.drop_hook.is_none() {
            assert!(events.weak.borrow().dead);
        }
        assert!(!events.freed.replace(true), "free a dead object only once");
    }

    // SAFETY: The only suspect in this fixture is a local parent. Its
    // registration is represented by the real header's buffered bit.
    pub(super) unsafe fn unlink(obj: *mut ObjHeader) {
        // SAFETY: The object's last release still owns its storage.
        unsafe {
            assert!((*obj).is_buffered());
            // The per-task registry is outside this proof. Its unlink
            // operation clears purple and buffered together before returning.
            assert!(core::ptr::eq((*obj).desc(), &super::PARENT));
            (*obj).tagged_desc.store(
                finch_abi::pack_tagged_desc(&super::PARENT, finch_abi::CycleColor::Black, false),
                Ordering::Relaxed,
            );
        }
    }

    // SAFETY: Every object in this fixture has a live, initialized payload.
    pub(super) unsafe fn invalidate(obj: *mut ObjHeader) {
        // SAFETY: The last release keeps Fields and its Events record alive.
        let events = unsafe {
            assert!(
                !(*obj).is_buffered(),
                "unlink a buffered parent before invalidation"
            );
            &*obj.add(1).cast::<Fields>().read().events
        };
        let mut weak = events.weak.borrow_mut();
        if weak.target == obj {
            crate::arc::weak::weak_state_invalidate(&mut weak);
        }
    }
}

#[cfg(kani)]
fn observed(target: *mut ObjHeader) -> Events {
    Events {
        order: Cell::new(0),
        freed: Cell::new(false),
        weak_was_dead: Cell::new(false),
        weak: core::cell::RefCell::new(crate::arc::weak::WeakTargetState {
            target,
            dead: false,
        }),
    }
}

#[repr(C)]
struct Slot {
    header: ObjHeader,
    fields: Fields,
}

impl Slot {
    fn new(desc: &'static TypeDesc, shared: bool) -> Self {
        assert!(
            desc.size == size_of::<Self>()
                && desc.payload_offset == core::mem::offset_of!(Self, fields)
        );
        let header = if shared {
            ObjHeader::new_shared(desc)
        } else {
            ObjHeader::new_local(desc)
        };
        Self {
            header,
            fields: Fields {
                events: ptr::null(),
                child: ptr::null_mut(),
            },
        }
    }

    fn retained_child(&mut self) -> *mut ObjHeader {
        // Initialize through the exclusive reference before deriving the
        // pointer the visitor will receive.
        self.header
            .count
            .store(-2, core::sync::atomic::Ordering::Relaxed);
        ptr::from_mut(self).cast()
    }
}

// SAFETY: The caller owns the only strong reference to this fixed slot.
// Its deallocation hook is replaced by a checked handoff in these proofs.
#[cfg(kani)]
unsafe fn finish(obj: *mut ObjHeader, events: &Events, child: *mut ObjHeader) {
    use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
    // SAFETY: The two fixture descriptors have exactly one Fields payload.
    unsafe {
        obj.add(1).cast::<Fields>().write(Fields { events, child });
        assert!(rc_dec_step_kernel(obj, true) == RcDecStep::DestroyNow);
        crate::arc::worklist::destroy_single_object(obj);
    }
    assert!(
        events.freed.get(),
        "complete the fixed-object storage handoff"
    );
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::with_worklist, boundary::with_queue)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::batteries_sys::dispose::flush, boundary::flush)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::dealloc_fixed_object, boundary::free)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, boundary::invalidate)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, boundary::unlink)
)]
#[cfg_attr(kani, kani::stub(crate::arc::header::rt_rc_dec, boundary::release))]
pub(super) fn proof_worklist_queue_drain() {
    #[cfg(kani)]
    {
        use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
        let shared = kani::any::<bool>();
        let mut leaf = Slot::new(&CHILD, shared);
        let obj = core::ptr::from_mut(&mut leaf).cast::<ObjHeader>();
        let events = observed(obj);
        // SAFETY: This slot has one claim. The deallocator checks the
        // handoff and keeps the stack-backed fixture alive.
        unsafe {
            obj.add(1).cast::<Fields>().write(Fields {
                events: &events,
                child: ptr::null_mut(),
            });
            assert!(rc_dec_step_kernel(obj, true) == RcDecStep::DestroyNow);
            crate::arc::worklist::destroy_object_iterative(obj);
        }
        assert!(events.freed.get(), "hand off the last claim exactly once");
        assert!(events.order.get() == 3 && events.weak_was_dead.get());
        boundary::check();
        kani::cover!(shared, "queue a final shared release");
        kani::cover!(!shared, "queue a final local release");
    }
    #[cfg(not(kani))]
    drain(true, true);
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::dealloc_fixed_object, boundary::free)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, boundary::invalidate)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, boundary::unlink)
)]
#[cfg_attr(kani, kani::stub(crate::arc::header::rt_rc_dec, boundary::release))]
pub(super) fn proof_worklist_visitor_release() {
    #[cfg(kani)]
    {
        use core::sync::atomic::Ordering;
        let buffered = kani::any::<bool>();
        let mut owner = Slot::new(&PARENT, false);
        let mut held = Slot::new(&PARENT, true);
        let parent = core::ptr::from_mut(&mut owner).cast::<ObjHeader>();
        let child = held.retained_child();
        let events = observed(parent);
        // SAFETY: Parent and child are distinct live slots. A second
        // owner keeps the child live past the visitor's decrement.
        unsafe {
            if buffered {
                (*parent).tagged_desc.store(
                    finch_abi::pack_tagged_desc(&PARENT, finch_abi::CycleColor::Purple, true),
                    Ordering::Relaxed,
                );

                assert!((*parent).is_buffered());
            }
            finish(parent, &events, child);
        }
        assert!(events.order.get() == 12);
        assert!(
            held.header.raw_count_word(Ordering::Acquire) == -1,
            "release exactly one visited child reference"
        );
        kani::cover!(buffered, "unlink buffered parent");
        kani::cover!(!buffered, "unbuffered parent");
    }
    #[cfg(not(kani))]
    {
        use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
        // Miri also checks the Kani slot itself, which never goes to the
        // allocator. A second owner keeps this child live after release.
        let mut held = Slot::new(&PARENT, true);
        let child = held.retained_child();
        // SAFETY: The slot owns two live claims through this call.
        assert!(unsafe { rc_dec_step_kernel(child, true) } == RcDecStep::KeepAlive);
        for buffered in [true, false] {
            drain(buffered, false);
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::dealloc_fixed_object, boundary::free)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, boundary::invalidate)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, boundary::unlink)
)]
#[cfg_attr(kani, kani::stub(crate::arc::header::rt_rc_dec, boundary::release))]
pub(super) fn proof_worklist_leaf_drop() {
    #[cfg(kani)]
    {
        let shared = kani::any::<bool>();
        let mut leaf = Slot::new(&CHILD, shared);
        let obj = core::ptr::from_mut(&mut leaf).cast::<ObjHeader>();
        let events = observed(obj);
        // SAFETY: The leaf has no children. Events outlives its Drop hook.
        unsafe {
            finish(obj, &events, ptr::null_mut());
        }
        assert!(events.order.get() == 3);
        assert!(
            events.weak_was_dead.get(),
            "invalidate the weak slot before the child drop"
        );
        kani::cover!(shared, "last shared release");
        kani::cover!(!shared, "last local release");
    }
    #[cfg(not(kani))]
    for buffered in [true, false] {
        drain(buffered, true);
    }
}

#[cfg(not(kani))]
fn drain(buffered: bool, shared: bool) {
    // SAFETY: Both descriptors describe one Fields after the header. No
    // references escape. The child claim transfers to its sole parent.
    unsafe {
        let parent = alloc_obj_local(&PARENT);
        let child = if shared {
            alloc_obj_shared(&CHILD)
        } else {
            alloc_obj_local(&CHILD)
        };
        let events = Events {
            order: Cell::new(0),
            active: Cell::new(true),
            weak_was_dead: Cell::new(false),
            weak: Cell::new(ptr::null_mut()),
        };
        crate::arc::rt_weak_store(events.weak.as_ptr(), child);
        parent.add(1).cast::<Fields>().write(Fields {
            events: &events,
            child,
        });
        child.add(1).cast::<Fields>().write(Fields {
            events: &events,
            child: ptr::null_mut(),
        });
        if buffered {
            crate::arc::cycles::record_suspect_current(parent);
            assert!((*parent).is_buffered());
        }
        rt_rc_dec(parent);
        assert!(
            events.order.get() == 123,
            "finish the parent visitor before the child drop"
        );
        assert!(
            events.active.get() && !is_destroying(),
            "destructor worklist active interval"
        );
        assert!(
            events.weak_was_dead.get(),
            "invalidate the weak slot before the child drop"
        );
        crate::arc::rt_weak_destroy(events.weak.as_ptr());
    }
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn smoke() {
    proof_worklist_queue_drain();
    proof_worklist_visitor_release();
    proof_worklist_leaf_drop();
}
