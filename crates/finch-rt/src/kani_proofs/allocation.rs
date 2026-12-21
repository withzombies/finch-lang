//! One allocation per proof. Exercise the exported entry points and
//! actual allocator and deallocators. Kani replaces the registry and queue
//! boundaries in `boundary`. Native smoke uses the task list, weak slots,
//! storage hook registration and iterative queue with descriptor hooks.
#[cfg(kani)]
mod boundary;

use core::{cell::Cell, ptr, sync::atomic::Ordering::Relaxed};
use finch_abi::{CycleColor, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

use crate::arc::header::{
    RcDecStep, alloc_obj_shared, dealloc_raw_storage_only, rc_dec_step_kernel, rt_alloc_obj,
    rt_dealloc_obj, rt_rc_dec, rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc,
};
use crate::collections::array::{ElemOps, array_elem_ops_copy, rt_array_data_ptr, rt_array_new};

// A descriptor must be readable and specify a valid fixed allocation.
// The caller still guarantees the static lifetime and matching field hooks.
#[cfg(kani)]
pub(crate) fn fixed_descriptor(desc: *const TypeDesc) -> bool {
    if desc.is_null() || !desc.is_aligned() || !kani::mem::is_inbounds(desc) {
        return false;
    }
    // SAFETY: The descriptor is in bounds. Only initialized layout fields
    // are read here, without invoking or following its callbacks.
    let desc = unsafe { &*desc };
    !desc.flags.is_variable_size()
        && desc.size >= OBJ_HEADER_SIZE
        && desc.payload_offset <= desc.size
        && desc.align.is_power_of_two()
        && core::alloc::Layout::from_size_align(desc.size, desc.align.max(align_of::<ObjHeader>()))
            .is_ok()
}

// The constructor must be the only owner. The count alone cannot establish
// absence of a concurrent weak upgrade or that fields were already retired.
#[cfg(kani)]
pub(crate) fn rollback_or_empty(obj: *const ObjHeader) -> bool {
    if obj.is_null() {
        return true;
    }
    if !kani::mem::can_dereference(obj) {
        return false;
    }
    // SAFETY: The full header is readable and the descriptor is checked
    // separately before any layout fields can be accessed.
    unsafe { (*obj).strong_count(Relaxed) == 1 && fixed_descriptor((*obj).desc_ptr()) }
}

type Events = Cell<u32>;

static CLASS: TypeDesc = TypeDesc {
    type_id: 0x414c_4c4f_4301,
    size: OBJ_HEADER_SIZE + size_of::<*const Events>(),
    align: align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::HAS_DROP)
        .union(TypeFlags::SHAREABLE),
    drop_hook: Some(on_drop),
    destroy_fields: Some(fields),
    visit_strong: None,
    promote_children: None,
};

static ACTOR: TypeDesc = TypeDesc {
    type_id: 0x414c_4c4f_4302,
    flags: TypeFlags::IS_ACTOR.union(TypeFlags::SHAREABLE),
    drop_hook: None,
    ..CLASS
};

static CYCLIC: TypeDesc = TypeDesc {
    type_id: 0x414c_4c4f_4303,
    flags: TypeFlags::IS_CLASS
        .union(TypeFlags::CAN_CYCLE)
        .union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    ..CLASS
};

// SAFETY: The payload stores a pointer to a live, task-private event record.
unsafe fn record(payload: *mut u8, digit: u32) {
    // SAFETY: Each fixture stores exactly one initialized Events pointer
    // and retains its stack record through the synchronous callbacks.
    let events = unsafe { &*payload.cast::<*const Events>().read() };
    events.set(10 * events.get() + digit);
}

extern "C" fn on_drop(payload: *mut u8) {
    // SAFETY: CLASS stores its event pointer until the fields are released.
    unsafe { record(payload, 1) };
}

extern "C" fn fields(payload: *mut u8) {
    // SAFETY: Each descriptor uses the same initialized event pointer.
    unsafe { record(payload, 2) };
}

// SAFETY: The allocation contains one writable pointer after its header.
// Events must outlive the last release, including its callbacks.
unsafe fn initialize(obj: *mut ObjHeader, desc: &'static TypeDesc, events: &Events) {
    assert!(!obj.is_null() && obj.is_aligned());
    // SAFETY: The caller owns the whole allocation before publication.
    unsafe {
        assert!(
            ptr::eq((*obj).desc_ptr(), desc)
                && !(*obj).is_buffered()
                && (*obj).cycle_color() == CycleColor::Black,
            "a fresh object starts with its own clean descriptor"
        );
        let payload = obj.add(1).cast::<*const Events>();
        assert!(
            payload.read().is_null(),
            "constructor storage starts zeroed"
        );
        payload.write(events);
    }
}

// SAFETY: The caller owns the only live claim and has no fields left to
// destroy. The weak slot does not acquire a strong claim.
unsafe fn rollback(obj: *mut ObjHeader, events: &Events) {
    #[cfg(not(kani))]
    let mut weak = ptr::null_mut();
    // SAFETY: This class remains private. The slot is exclusively owned
    // here, and is observed only after the constructor has rolled back.
    #[cfg(not(kani))]
    unsafe {
        if (*obj).desc().flags.is_class() {
            crate::arc::rt_weak_store(&raw mut weak, obj);
            assert!(!weak.is_null());
        }
    }
    // SAFETY: The constructor relinquishes its sole claim.
    unsafe { rt_dealloc_obj(obj) };
    assert!(
        events.get() == 0,
        "rollback must skip Drop and field destruction"
    );
    #[cfg(kani)]
    boundary::finished(true);
    #[cfg(not(kani))]
    // SAFETY: Only the observer remains. Its slot stays valid until destroy.
    unsafe {
        assert!(crate::arc::rt_weak_load(&raw mut weak).is_null());
        crate::arc::rt_weak_destroy(&raw mut weak);
    }
}

fn constructor(actor: bool) {
    let events = Events::new(0);
    let desc = if actor { &ACTOR } else { &CLASS };
    // SAFETY: These fixed descriptors have one pointer-sized field.
    // The entire allocation stays unpublished and exclusive.
    unsafe {
        rt_dealloc_obj(ptr::null_mut());
        let obj = rt_alloc_obj(desc);
        initialize(obj, desc, &events);
        let count = (*obj).raw_count_word(Relaxed);
        assert!(
            count == if actor { -1 } else { 1 },
            "only actor constructors start with a shared claim"
        );
        rollback(obj, &events);
        #[cfg(kani)]
        {
            kani::cover!(actor && count == -1, "unpublished actor rollback");
            kani::cover!(!actor && count == 1, "local class rollback");
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, boundary::unlink)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, boundary::invalidate)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::variable_storage_hook, boundary::storage_hook)
)]
pub(super) fn proof_arc_object_rollback() {
    #[cfg(kani)]
    constructor(kani::any());
    #[cfg(not(kani))]
    for actor in [false, true] {
        constructor(actor);
    }
}

fn partial(generic: bool) {
    let events = Events::new(0);
    #[cfg(not(kani))]
    let before = crate::arc::suspect_count_current();
    // SAFETY: A temporary second claim goes away before rollback. The
    // private object and its record stay alive until rollback returns.
    unsafe {
        let obj = rt_alloc_obj(&CYCLIC);
        initialize(obj, &CYCLIC, &events);
        rt_rc_inc(obj);
        if generic {
            rt_rc_dec(obj);
        } else {
            rt_rc_dec_cyclic(obj);
        }
        assert!(
            (*obj).raw_count_word(Relaxed) == 1
                && (*obj).is_buffered()
                && (*obj).cycle_color() == CycleColor::Purple,
            "a nonfinal cyclic release queues the still-live object"
        );
        #[cfg(not(kani))]
        assert!(crate::arc::with_current_suspects(|list| list.contains(obj)));
        rollback(obj, &events);
    }
    #[cfg(not(kani))]
    assert!(
        crate::arc::suspect_count_current() == before,
        "rollback removes the suspect"
    );
    #[cfg(kani)]
    {
        kani::cover!(generic, "generic release then unlink");
        kani::cover!(!generic, "cyclic release then unlink");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::record_suspect_current, boundary::record_suspect)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::unlink_suspect_current, boundary::unlink)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, boundary::invalidate)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::variable_storage_hook, boundary::storage_hook)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::worklist::destroy_object_iterative,
        boundary::unexpected_final
    )
)]
pub(super) fn proof_arc_partial_unlink() {
    #[cfg(kani)]
    partial(kani::any());
    #[cfg(not(kani))]
    for generic in [false, true] {
        partial(generic);
    }
}

fn release(shared: bool, generic: bool) {
    let events = Events::new(0);
    // SAFETY: This acyclic object owns no other objects. Its descriptor
    // reads the stack record only during the synchronous final release.
    unsafe {
        rt_rc_dec(ptr::null_mut());
        rt_rc_dec_acyclic(ptr::null_mut());
        let obj = if shared {
            alloc_obj_shared(&CLASS)
        } else {
            rt_alloc_obj(&CLASS)
        };
        initialize(obj, &CLASS, &events);
        rt_rc_inc(obj);
        #[cfg(kani)]
        assert!(
            !rollback_or_empty(obj),
            "two owners must prevent constructor rollback"
        );
        if generic {
            rt_rc_dec(obj);
        } else {
            rt_rc_dec_acyclic(obj);
        }
        assert!(
            (*obj).raw_count_word(Relaxed) == if shared { -1 } else { 1 }
                && !(*obj).is_buffered()
                && events.get() == 0,
            "a nonfinal release preserves the other owner and its fields"
        );
        if generic {
            rt_rc_dec(obj);
        } else {
            rt_rc_dec_acyclic(obj);
        }
    }
    #[cfg(not(kani))]
    assert!(
        events.get() == 12,
        "only the last release runs Drop then fields exactly once"
    );
    #[cfg(kani)]
    {
        boundary::finished(false);
        kani::cover!(generic && shared, "last general shared claim");
        kani::cover!(generic && !shared, "last general local claim");
        kani::cover!(!generic && shared, "last acyclic shared claim");
        kani::cover!(!generic && !shared, "last acyclic local claim");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        super::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::worklist::destroy_object_iterative, boundary::destroy_leaf)
)]
pub(super) fn proof_arc_release_dispatch() {
    #[cfg(kani)]
    release(kani::any(), kani::any());
    #[cfg(not(kani))]
    for shared in [false, true] {
        for generic in [false, true] {
            release(shared, generic);
        }
    }
}

// SAFETY: The single element is a pointer to the live event record.
unsafe extern "C" fn release_item(item: *mut u8) {
    // SAFETY: The array contains a single initialized event pointer.
    unsafe { record(item, 3) };
}

fn storage(spare: bool) {
    let events = Events::new(0);
    let mut ops = ElemOps {
        release: Some(release_item),
        ..array_elem_ops_copy::<*const Events>()
    };
    ops.ownership.reaches_cycle = true;
    // SAFETY: Install one initialized slot and retire its claim first,
    // as in the field pass of a cycle sweep. No slot remains owned when
    // the final storage-only free runs.
    unsafe {
        let array = rt_array_new(if spare { 2 } else { 1 }, &ops);
        let slot = rt_array_data_ptr(array).cast_mut();
        slot.cast::<*const Events>().write(&events);
        (*array).len = 1;
        release_item(slot);
        let obj = array.cast::<ObjHeader>();
        assert!(rc_dec_step_kernel(obj, false) == RcDecStep::DestroyNow);
        dealloc_raw_storage_only(obj);
    }
    assert!(
        events.get() == 3,
        "raw storage release must not revisit array elements"
    );
    #[cfg(kani)]
    {
        boundary::finished(false);
        kani::cover!(spare, "free a variable array with spare capacity");
        kani::cover!(!spare, "free a full variable array");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::alloc_array_buffer,
        crate::collections::array::alloc_array_buffer_raw
    )
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::header::variable_storage_hook, boundary::storage_hook)
)]
pub(super) fn proof_arc_variable_storage() {
    #[cfg(kani)]
    storage(kani::any());
    #[cfg(not(kani))]
    for spare in [false, true] {
        storage(spare);
    }
}

#[cfg(not(kani))]
pub(super) fn smoke() {
    proof_arc_object_rollback();
    proof_arc_partial_unlink();
    proof_arc_release_dispatch();
    proof_arc_variable_storage();
}

#[test]
fn allocation_rollback_and_release() {
    smoke();
}
