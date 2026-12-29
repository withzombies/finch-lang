//! Teardown owns every member until the last outgoing field has run. Tests
//! use ordinary fixed-size objects and a variable-size descriptor for which
//! the saved edges, rather than the descriptor's destructor, consume claims.
use crate::arc::retire::reserve_teardown;
use core::sync::atomic::Ordering;
use finch_abi::{CycleColor, MAX_STRONG_COUNT, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

type Object = *mut ObjHeader;

/// Only the counts are mechanically checkable. Exclusivity, absence of
/// upgrades, and the origin of each claim still belong to the collector.
#[cfg(kani)]
pub(crate) fn owned(obj: Object, incoming: usize) -> bool {
    if incoming > MAX_STRONG_COUNT || !kani::mem::can_dereference(obj) {
        return false;
    }
    // SAFETY: The full header is readable, including the atomic count.
    let count = unsafe { (*obj).strong_count(Ordering::Relaxed) };
    count != 0 && count <= MAX_STRONG_COUNT && (count == incoming || count == incoming + 1)
}

#[cfg(kani)]
pub(crate) fn counter(obj: Object) -> *mut isize {
    // SAFETY: The contract requires an accessible, exclusively held header.
    unsafe { (*obj).count.as_ptr() }
}

#[cfg(kani)]
pub(crate) fn pinned(obj: Object, incoming: usize) -> bool {
    // SAFETY: The write set only permits changing the live header's count.
    let word = unsafe { (*obj).raw_count_word(Ordering::Relaxed) };
    word < 0 && word.unsigned_abs().checked_sub(1) == Some(incoming)
}

static HEADER: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_5245_5401,
    size: OBJ_HEADER_SIZE,
    align: align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::CAN_CYCLE.union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

fn check_pin(incoming: usize, has_pin: bool, shared: bool) {
    let old = incoming + usize::from(has_pin);
    let mut obj = ObjHeader::new_local(&HEADER);
    obj.set_cycle_color(CycleColor::White);
    obj.count.store(
        if shared {
            -(old as isize)
        } else {
            old as isize
        },
        Ordering::Relaxed,
    );
    // SAFETY: All claims on this live header are internal or the collector's
    // own pin. No weak or external user can observe it during the transition.
    unsafe { reserve_teardown(&raw mut obj, incoming) };
    let word = obj.raw_count_word(Ordering::Acquire);
    assert!(
        word < 0 && word + incoming as isize == -1,
        "leave exactly one pin after every internal release"
    );
    assert_eq!(obj.cycle_color(), CycleColor::White);
    assert_eq!(obj.desc_ptr(), &raw const HEADER);
    if incoming > 0 {
        // SAFETY: Release one of the incoming internal claims. The extra
        // collector pin keeps the object alive even at the count ceiling.
        let step = unsafe { crate::arc::header::rc_dec_step_kernel(&raw mut obj, true) };
        assert!(
            matches!(step, crate::arc::header::RcDecStep::KeepAlive)
                && obj.raw_count_word(Ordering::Acquire) == -(incoming as isize),
            "the first release restores an ordinary shared count"
        );
        #[cfg(kani)]
        kani::cover!(
            incoming == MAX_STRONG_COUNT && obj.strong_count(Ordering::Relaxed) == MAX_STRONG_COUNT,
            "first internal release after the largest pin"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(
            incoming == 0 && has_pin && word == -1,
            "isolated collector pin"
        );
        kani::cover!(
            incoming == MAX_STRONG_COUNT && !has_pin,
            "largest local cycle"
        );
        kani::cover!(
            incoming == 2 && !has_pin && !shared,
            "two local field claims"
        );
        kani::cover!(
            incoming == 1 && has_pin && shared && word == -2,
            "reuse an actor collector pin"
        );
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::arc::retire::reserve_teardown))]
pub(super) fn proof_retire_pin_contract() {
    #[cfg(kani)]
    {
        let incoming: usize = kani::any();
        let has_pin: bool = kani::any();
        kani::assume(incoming <= MAX_STRONG_COUNT);
        kani::assume((1..=MAX_STRONG_COUNT).contains(&(incoming + usize::from(has_pin))));
        check_pin(incoming, has_pin, kani::any());
    }
    #[cfg(not(kani))]
    for incoming in [0, 1, 2, MAX_STRONG_COUNT - 1, MAX_STRONG_COUNT] {
        for has_pin in [true, false] {
            if (1..=MAX_STRONG_COUNT).contains(&(incoming + usize::from(has_pin))) {
                check_pin(incoming, has_pin, false);
                check_pin(incoming, has_pin, true);
            }
        }
    }
}

#[cfg(not(kani))]
pub(super) fn run_smoke_proofs() {
    proof_retire_pin_contract();
    proof_retire_group_fields();
    proof_retire_variable_fields();
    proof_retire_in_steps();
    proof_release_dead_group();
    proof_release_in_slices();
}

use crate::arc::header::{alloc_obj_local, dealloc_fixed_object, rt_rc_dec};
use crate::arc::retire::{Teardown, release_fields, retire};
#[cfg(not(kani))]
use crate::arc::retire::{reclaim, release_group};
use core::ptr;
use finch_abi::VisitCallbackFn;

#[cfg(kani)]
use crate::arc::weak::{WeakTargetState, weak_state_invalidate};
#[cfg(not(kani))]
use crate::arc::{WeakControlBlock, rt_weak_destroy, rt_weak_load, rt_weak_store};

/// The probe lives outside the object. Even after reclamation a weak
/// observer can ask whether the object became inaccessible before cleanup.
pub(super) struct Probe {
    #[cfg(kani)]
    weak: WeakTargetState,
    #[cfg(not(kani))]
    weak: *mut WeakControlBlock,
    pub(super) visits: usize,
    pub(super) destroyed: usize,
    #[cfg(kani)]
    freed: usize,
}

impl Probe {
    pub(super) fn new() -> Self {
        Self {
            #[cfg(kani)]
            weak: WeakTargetState {
                target: ptr::null_mut(),
                dead: false,
            },
            #[cfg(not(kani))]
            weak: ptr::null_mut(),
            visits: 0,
            destroyed: 0,
            #[cfg(kani)]
            freed: 0,
        }
    }

    fn invalid(&mut self) -> bool {
        #[cfg(kani)]
        {
            self.weak.dead && self.weak.target.is_null()
        }
        #[cfg(not(kani))]
        {
            // SAFETY: This slot owns its weak reference until finish.
            unsafe { rt_weak_load(&raw mut self.weak).is_null() }
        }
    }

    pub(super) fn finish(&mut self) {
        assert!(
            self.invalid(),
            "retirement must clear the external weak target"
        );
        #[cfg(kani)]
        assert!(self.freed == 1, "reclaim each member exactly once");
        #[cfg(not(kani))]
        // SAFETY: This probe still owns its one weak control-block claim.
        unsafe {
            rt_weak_destroy(&raw mut self.weak)
        };
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Fields {
    first: Object,
    second: Object,
    probe: *mut Probe,
}

/// SAFETY: Every object in these tests has a Fields payload at this offset.
unsafe fn fields(obj: Object) -> *mut Fields {
    // SAFETY: The static descriptor reserves a complete, aligned payload.
    unsafe { obj.cast::<u8>().add(OBJ_HEADER_SIZE).cast::<Fields>() }
}

extern "C" fn visit(payload: *mut u8, callback: VisitCallbackFn, ctx: *mut u8) {
    // SAFETY: Only NODE and VARIABLE install this visitor. Both weak probes
    // outlive the collection. Reading a field does not consume its claim.
    let fields = unsafe { *payload.cast::<Fields>() };
    // SAFETY: The probe is exclusive to the visiting task.
    unsafe { (*fields.probe).visits += 1 };
    callback(fields.first, ctx);
    callback(fields.second, ctx);
}

extern "C" fn destroy(payload: *mut u8) {
    // SAFETY: The collector has pinned every member. Its field destructor
    // must consume both physical slots even when they point to one object.
    unsafe {
        let fields = *payload.cast::<Fields>();
        let probe = &mut *fields.probe;
        assert!(
            probe.invalid(),
            "invalidate weak targets before field teardown"
        );
        probe.destroyed += 1;
        rt_rc_dec(fields.first);
        rt_rc_dec(fields.second);
    }
}

static NODE: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_5245_5402,
    size: OBJ_HEADER_SIZE + size_of::<Fields>(),
    flags: HEADER.flags.union(TypeFlags::IS_CLASS),
    destroy_fields: Some(destroy),
    visit_strong: Some(visit),
    ..HEADER
};

pub(crate) const PROBE_STORAGE_ID: u64 = 0x4B41_4E49_5245_5403;

static VARIABLE: TypeDesc = TypeDesc {
    type_id: PROBE_STORAGE_ID,
    flags: NODE.flags.union(TypeFlags::VARIABLE_SIZE),
    ..NODE
};

/// All fixture objects have one complete Fields payload, including the
/// variable-size test instance. In native runs only VARIABLE uses this hook.
/// In Kani the fixture replaces only the raw storage release and frees the real object.
pub(crate) unsafe fn free(obj: Object) {
    // SAFETY: The production collector calls the hook while storage is live.
    unsafe {
        assert!(
            (*obj).raw_count_word(Ordering::Acquire) == 0,
            "clear the final pin before freeing storage"
        );
        #[cfg(kani)]
        {
            (*(*fields(obj)).probe).freed += 1;
        }
        dealloc_fixed_object(obj, &NODE);
    }
}

/// This hook stands in for lookup and locking in the global weak table.
/// It checks the target identity and performs the real state transition.
#[cfg(kani)]
pub(super) unsafe fn invalidate(obj: Object) {
    // SAFETY: The collector pins this object and the test owns its observer.
    unsafe {
        let state = &mut (*(*fields(obj)).probe).weak;
        assert!(
            state.target == obj && !state.dead,
            "invalidate the registered target once"
        );
        assert!(
            (*obj).is_shared(Ordering::Acquire),
            "reserve a teardown claim before invalidation"
        );
        weak_state_invalidate(state);
    }
}

#[cfg(kani)]
pub(super) unsafe fn unexpected_final(_: Object) {
    panic!("a field release must not outlive its teardown pin");
}

/// The probes are not arrays, so the real function returns at once.
/// `proof_array_release_unvisited` checks it.
#[cfg(kani)]
pub(super) unsafe fn no_array(_: Object) {}

/// SAFETY: Keep the provided probe alive and at a stable address until the
/// group is gone. All incoming counts and fields are installed before use.
pub(super) unsafe fn allocate(probe: *mut Probe, variable: bool) -> Object {
    // SAFETY: The static descriptors both have the same fixture layout.
    unsafe {
        let obj = alloc_obj_local(&NODE);
        if variable {
            // This variable-size instance needs exactly the NODE layout.
            // Install its descriptor before publishing any pointer.
            obj.write(ObjHeader::new_local(&VARIABLE));
        }
        fields(obj).write(Fields {
            first: ptr::null_mut(),
            second: ptr::null_mut(),
            probe,
        });
        #[cfg(kani)]
        {
            (*probe).weak.target = obj;
        }
        #[cfg(not(kani))]
        rt_weak_store(&raw mut (*probe).weak, obj);
        obj
    }
}

/// SAFETY: Install a consistent graph while tests own all the nodes.
pub(super) unsafe fn connect(obj: Object, first: Object, second: Object, incoming: isize) {
    // SAFETY: Each object still has its complete Fields payload and header.
    unsafe {
        let payload = fields(obj);
        (*payload).first = first;
        (*payload).second = second;
        (*obj).count.store(incoming, Ordering::Relaxed);
    }
}

#[cfg(not(kani))]
fn check_group(duplicate: bool, reverse: bool, pinned: bool) {
    let mut fixed = Probe::new();
    let mut variable = Probe::new();
    // SAFETY: The two live nodes own only each other. Each visitor record
    // corresponds to a physical field. Neither probe is a strong owner.
    unsafe {
        let fixed_ptr = &raw mut fixed;
        let variable_ptr = &raw mut variable;
        let a = allocate(fixed_ptr, false);
        let b = allocate(variable_ptr, true);
        let n = 1 + usize::from(duplicate);
        let claims = if pinned {
            -(n as isize) - 1
        } else {
            n as isize
        };
        connect(a, b, ptr::null_mut(), claims);
        connect(b, a, if duplicate { a } else { ptr::null_mut() }, 1);
        let fixed_node = retire(a, n, vec![b]);
        let variable_node = retire(b, 1, if duplicate { vec![a, a] } else { vec![a] });
        assert!(
            (*a).raw_count_word(Ordering::Acquire) == -(n as isize) - 1,
            "reuse the collector pin instead of stacking another"
        );
        assert!(
            (*fixed_ptr).invalid() && (*variable_ptr).invalid(),
            "invalidate the entire group before releasing a field"
        );
        release_group(if reverse {
            vec![variable_node, fixed_node]
        } else {
            vec![fixed_node, variable_node]
        });
    }
    assert!(
        fixed.destroyed == 1,
        "run the fixed-size destructor exactly once"
    );
    assert!(
        variable.destroyed == 0,
        "the variable-size path consumes captured edges only"
    );
    fixed.finish();
    variable.finish();
}

// The symbolic field checks need no allocator or deallocation hook.
// proof_cycle_last_owner covers acquisition and final storage release.
// Native and Miri run the complete lifetime for both layouts.
#[cfg(kani)]
#[repr(C)]
struct Frame {
    header: ObjHeader,
    payload: Fields,
}

fn one_member(variable: bool, pinned: bool) {
    let mut probe = Probe::new();
    let watch = &raw mut probe;
    // SAFETY: The only edge points back to this member. A prior collector
    // pin, when present, is the only additional claim. No upgrade can race.
    unsafe {
        #[cfg(not(kani))]
        let obj = allocate(watch, variable);
        #[cfg(kani)]
        let mut frame = Frame {
            header: ObjHeader::new_local(if variable { &VARIABLE } else { &NODE }),
            payload: Fields {
                first: ptr::null_mut(),
                second: ptr::null_mut(),
                probe: watch,
            },
        };
        #[cfg(kani)]
        let obj = (&raw mut frame).cast::<ObjHeader>();
        #[cfg(kani)]
        {
            (*watch).weak.target = obj;
        }
        connect(obj, obj, ptr::null_mut(), if pinned { -2 } else { 1 });
        let member = retire(obj, 1, vec![obj]);
        assert!(
            (*watch).invalid(),
            "invalidate the entire group before releasing a field"
        );
        assert!(
            (*obj).raw_count_word(Ordering::Acquire) == -2,
            "reuse the collector pin instead of stacking another"
        );
        release_fields(&member);
        let pin = (*obj).raw_count_word(Ordering::Acquire);
        assert!(pin == -1, "field release leaves only the pin");
        #[cfg(kani)]
        {
            kani::cover!(pinned && pin == -1, "one shared collector pin");
            kani::cover!(!pinned && pin == -1, "reserve a fresh local pin");
        }
        #[cfg(not(kani))]
        reclaim(member);
    }
    if variable {
        assert!(
            probe.destroyed == 0,
            "the variable-size path consumes captured edges only"
        );
    } else {
        assert!(
            probe.destroyed == 1,
            "run the fixed-size destructor exactly once"
        );
    }
    #[cfg(not(kani))]
    probe.finish();
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, invalidate))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::release_unvisited, no_array)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_retire_group_fields() {
    #[cfg(kani)]
    one_member(false, kani::any());
    #[cfg(not(kani))]
    for duplicate in [false, true] {
        for pinned in [true, false] {
            one_member(false, pinned);
            check_group(duplicate, false, pinned);
            check_group(duplicate, true, pinned);
        }
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, invalidate))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::release_unvisited, no_array)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_retire_variable_fields() {
    #[cfg(kani)]
    one_member(true, kani::any());
    #[cfg(not(kani))]
    {
        one_member(true, true);
        one_member(true, false);
    }
}

/// One member with two claims on itself. The caller may stop after each step:
/// two fields, the end of the fields and the storage.
fn check_steps(pinned: bool) {
    let mut probe = Probe::new();
    let watch = &raw mut probe;
    // SAFETY: Both claims come from this member, and only the teardown can
    // reach it. The header is read while its storage is still there.
    unsafe {
        let obj = allocate(watch, true);
        connect(obj, obj, obj, if pinned { -3 } else { 2 });
        let member = retire(obj, 2, vec![obj, obj]);
        let mut teardown = Teardown::new(vec![member]);
        for left in [-2, -1, -1] {
            assert!(teardown.step(1), "the storage is still there");
            assert!(
                (*obj).raw_count_word(Ordering::Acquire) == left,
                "each step releases the next field once"
            );
        }
        #[cfg(kani)]
        assert!((*watch).freed == 0, "the storage goes last");
        assert!(teardown.step(1), "the end is a step of its own");
        assert!(!teardown.step(1), "nothing is left");
    }
    probe.finish();
    #[cfg(kani)]
    {
        kani::cover!(pinned, "a group of actors");
        kani::cover!(!pinned, "a group of one task");
    }
}

#[cfg_attr(kani, kani::proof)]
// 6 GB of memory, and 17 with the usual solver.
#[cfg_attr(kani, kani::solver(minisat))]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, invalidate))]
#[cfg_attr(kani, kani::stub(crate::arc::header::dealloc_raw_storage_only, free))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::release_unvisited, no_array)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_retire_in_steps() {
    #[cfg(kani)]
    check_steps(kani::any());
    #[cfg(not(kani))]
    for pinned in [false, true] {
        check_steps(pinned);
    }
}

/// A dead group of one member with two claims on itself.
fn dead_group(probe: &mut Probe) -> Vec<crate::arc::retire::Retired> {
    let watch = ptr::from_mut(probe);
    // SAFETY: Both claims come from this member, and the caller releases it
    // while the probe is still there.
    unsafe {
        let obj = allocate(watch, true);
        connect(obj, obj, obj, -2);
        vec![retire(obj, 2, vec![obj, obj])]
    }
}

/// A thread that is no worker frees the whole group at once.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, invalidate))]
#[cfg_attr(kani, kani::stub(crate::arc::header::dealloc_raw_storage_only, free))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::release_unvisited, no_array)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
pub(super) fn proof_release_dead_group() {
    let mut probe = Probe::new();
    let group = dead_group(&mut probe);
    let reclaimed = crate::arc::actors::release(group);
    assert!(reclaimed == 1, "count what was freed");
    probe.finish();
    #[cfg(kani)]
    kani::cover!(reclaimed == 1, "a whole group");
}

#[cfg(kani)]
fn no_time() -> u64 {
    0
}

// Every lookup in this one-member group must recover VARIABLE. Check the
// real tag decoder before giving the solver a fixed address to dereference.
// finch-abi's proof_obj_header_3bit_tag_roundtrip checks desc_ptr itself.
#[cfg(kani)]
fn variable_only(header: &ObjHeader) -> *const TypeDesc {
    let desc = finch_abi::unpack_desc_ptr(header.tagged_desc.load(Ordering::Relaxed));
    assert!(
        desc == &raw const VARIABLE,
        "this member has the variable descriptor"
    );
    &raw const VARIABLE
}

/// A slice without any time still gets on, and the last one frees the group.
/// Under Kani each piece has two steps plus the loop exit check.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(finch_abi::ObjHeader::desc_ptr, variable_only))]
#[cfg_attr(kani, kani::stub(crate::arc::weak::invalidate_weak_for, invalidate))]
#[cfg_attr(kani, kani::stub(crate::arc::header::dealloc_raw_storage_only, free))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::destroy::destroy_object_iterative, unexpected_final)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::collections::array::release_unvisited, no_array)
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(kani, kani::stub(crate::arc::actors::now_ns, no_time))]
pub(super) fn proof_release_in_slices() {
    let mut probe = Probe::new();
    let mut slice = crate::arc::actors::slices(dead_group(&mut probe));
    #[cfg(kani)]
    {
        let fields = slice(0);
        assert!(fields && probe.freed == 0, "the storage goes last");
        let storage = slice(0);
        assert!(storage && probe.freed == 1, "the next slice goes on");
        let more = slice(0);
        assert!(!more, "nothing is left");
        kani::cover!(fields && storage && !more, "two slices and the end");
    }
    #[cfg(not(kani))]
    while slice(0) {}
    drop(slice);
    probe.finish();
}
