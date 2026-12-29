//! Exercise the local collector itself. Only the symbolic map backing is
//! bounded to two keys. Native smoke and Miri run with std's HashMap.

use crate::arc::TaskSuspectList;
use finch_abi::{CycleColor, OBJ_HEADER_SIZE, ObjHeader, TypeDesc, TypeFlags};

static EMPTY: TypeDesc = TypeDesc {
    type_id: 0x4B41_4E49_4359_4301,
    size: OBJ_HEADER_SIZE,
    align: align_of::<ObjHeader>(),
    payload_offset: OBJ_HEADER_SIZE,
    flags: TypeFlags::CAN_CYCLE.union(TypeFlags::REACHES_CYCLE),
    drop_hook: None,
    destroy_fields: None,
    visit_strong: None,
    promote_children: None,
};

#[cfg(not(kani))]
fn membership(remove_first: bool, due: bool) {
    let mut list = TaskSuspectList::with_threshold(if due { 2 } else { 3 });
    let mut left = ObjHeader::new_local(&EMPTY);
    let mut right = ObjHeader::new_local(&EMPTY);
    let a = &raw mut left;
    let b = &raw mut right;
    // SAFETY: Both stack headers remain live and exclusive. The list only
    // links and unlinks them. No sweep or deallocation can happen here.
    unsafe {
        list.record_suspect(a);
        list.record_suspect(a);
        assert!(
            list.len() == 1 && !list.should_collect(),
            "a duplicate suspect cannot fill the list"
        );
        list.record_suspect(b);
        assert!(
            list.len() == 2 && list.should_collect() == due,
            "distinct suspects reach the threshold"
        );
        let (first, last) = if remove_first { (a, b) } else { (b, a) };
        list.unlink(first);
        assert!(
            list.len() == 1 && !list.contains(first) && list.contains(last),
            "keep exactly the surviving suspect"
        );
        assert!(!(*first).is_buffered() && (*first).cycle_color() == CycleColor::Black);
        assert!((*last).is_buffered() && (*last).cycle_color() == CycleColor::Purple);
        list.unlink(last);
        assert!(
            list.is_empty() && !list.contains(last),
            "the moved suspect must still be removable"
        );
        assert!(!(*last).is_buffered() && (*last).cycle_color() == CycleColor::Black);
    }
}
fn one_candidate(due: bool) {
    let mut list = TaskSuspectList::with_threshold(if due { 1 } else { 2 });
    let mut obj = ObjHeader::new_local(&EMPTY);
    let ptr = &raw mut obj;
    // SAFETY: This task owns the stack header and detaches it before return.
    unsafe {
        list.record_suspect(ptr);
        assert!(
            list.len() == 1 && list.contains(ptr) && (*ptr).is_buffered(),
            "record one live suspect"
        );
        assert_eq!(list.should_collect(), due);
        list.unlink(ptr);
    }
    assert!(
        list.is_empty() && !list.contains(ptr) && !obj.is_buffered(),
        "unlink the candidate and clear its flag"
    );
    #[cfg(kani)]
    {
        kani::cover!(due && list.is_empty(), "unlink a full batch");
        kani::cover!(!due && list.is_empty(), "unlink below threshold");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_suspect_membership() {
    #[cfg(kani)]
    one_candidate(kani::any());
    #[cfg(not(kani))]
    {
        one_candidate(true);
        one_candidate(false);
        membership(true, true);
        membership(true, false);
        membership(false, true);
    }
}

fn swap(remove_first: bool) {
    #[cfg(kani)]
    use super::bounded::Map as HashMap;
    #[cfg(not(kani))]
    use std::collections::HashMap;
    // Address tokens only. Operations on actual header storage are checked
    // separately by proof_cycle_suspect_membership.
    let mut entries = vec![
        ptr::without_provenance_mut(8),
        ptr::without_provenance_mut(16),
    ];
    let mut index = HashMap::new();
    index.insert(8, 0);
    index.insert(16, 1);
    let (first, last) = if remove_first { (8, 16) } else { (16, 8) };
    crate::arc::cycles::remove_suspect(&mut entries, &mut index, first);
    assert!(
        index.len() == 1 && index.get(&last) == Some(&0),
        "keep exactly the surviving suspect"
    );
    assert!(
        entries.len() == 1 && entries[0].addr() == last,
        "the reverse index must identify the moved entry"
    );
    crate::arc::cycles::remove_suspect(&mut entries, &mut index, first);
    assert!(
        entries.len() == 1
            && entries[0].addr() == last
            && index.len() == 1
            && index.get(&last) == Some(&0),
        "removing an absent suspect preserves the survivor"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            remove_first && entries[0].addr() == 16,
            "repair the moved entry"
        );
        kani::cover!(
            !remove_first && entries[0].addr() == 8,
            "remove from the end"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_suspect_swap() {
    #[cfg(kani)]
    swap(kani::any());
    #[cfg(not(kani))]
    {
        swap(true);
        swap(false);
    }
}

#[cfg(not(kani))]
pub(super) fn run_smoke_proofs() {
    proof_cycle_suspect_membership();
    proof_cycle_suspect_swap();
    proof_cycle_flush_survivor();
    proof_cycle_purple_pass();
    proof_cycle_trace_root();
    proof_cycle_trace();
    proof_cycle_root_survives();
    proof_cycle_reachable_child();
    proof_cycle_last_owner();
    proof_cycle_dispatch();
    proof_cycle_task_unlink();
    proof_cycle_task_unlink_at_rest();
    proof_cycle_task_barriers();
}

#[test]
fn bounded_cycle_lifetimes() {
    run_smoke_proofs();
    super::retire::run_smoke_proofs();
}

#[cfg(not(kani))]
use super::retire::{Probe, allocate, connect};
use crate::arc::{rt_collect_cycles, rt_flush_suspects};
use core::{ptr, sync::atomic::Ordering};

#[cfg(kani)]
unsafe fn survivors_only(group: Vec<crate::arc::retire::Retired>) {
    assert!(group.is_empty(), "a client still owns the entire ring");
}

mod graph;
#[cfg(not(kani))]
mod integration;

/// A retain cancels a pending trial, leaving a Black object in the buffer.
/// The ensuing flush must still detach it and forget its stale index.
fn check_flush(due: bool) {
    let mut list = TaskSuspectList::with_threshold(if due { 1 } else { 2 });
    let mut header = ObjHeader::new_local(&EMPTY);
    let obj = &raw mut header;
    // SAFETY: The task owns the only claim. The visitor has no outgoing edges.
    unsafe {
        list.record_suspect(obj);
        crate::arc::rt_rc_inc(obj);
        assert!((*obj).is_buffered() && (*obj).cycle_color() == CycleColor::Black);
        assert_eq!(list.should_collect(), due);
        assert!(list.flush_all() == 0, "a client still owns the candidate");
    }
    assert!(list.is_empty() && !list.is_sweeping());
    assert!(
        !list.contains(obj) && !header.is_buffered(),
        "forget the surviving root index and flag"
    );
    assert!(
        header.cycle_color() == CycleColor::Black && header.raw_count_word(Ordering::Acquire) == 2
    );
    #[cfg(kani)]
    {
        kani::cover!(due && list.is_empty(), "drain a full batch");
        kani::cover!(!due && list.is_empty(), "drain below the poll threshold");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::arc::cycles::Trial::trace, reject_walk))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, reject_retirement)
)]
#[cfg_attr(kani, kani::stub(crate::arc::retire::release_group, survivors_only))]
pub(super) fn proof_cycle_flush_survivor() {
    #[cfg(kani)]
    check_flush(kani::any());
    #[cfg(not(kani))]
    {
        check_flush(false);
        check_flush(true);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_trace() {
    #[cfg(kani)]
    graph::trace(kani::any());
    #[cfg(not(kani))]
    {
        graph::trace(false);
        graph::trace(true);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_root_survives() {
    #[cfg(kani)]
    graph::reachable(kani::any());
    #[cfg(not(kani))]
    {
        graph::reachable(true);
        graph::reachable(false);
        integration::check_root(true);
        integration::check_root(false);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::weak::invalidate_weak_for,
        crate::kani_proofs::retire::invalidate
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::header::dealloc_raw_storage_only,
        crate::kani_proofs::retire::free
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::destroy::destroy_object_iterative,
        crate::kani_proofs::retire::unexpected_final
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::cycles::record_suspect_current,
        crate::kani_proofs::leaf::reject_suspect
    )
)]
#[cfg_attr(
    kani,
    kani::stub(
        crate::collections::array::release_unvisited,
        crate::kani_proofs::retire::no_array
    )
)]
pub(super) fn proof_cycle_last_owner() {
    graph::last_owner();
    #[cfg(not(kani))]
    {
        integration::check_last(false);
        integration::check_last(true);
    }
}

// Verify the ABI's routing and returned totals. The scheduler's TLS registry
// and actor lock are separate systems. Give them distinct observations so
// calling the wrong operation cannot accidentally produce the right total.
#[cfg(kani)]
unsafe fn task_pass() -> usize {
    2
}
#[cfg(kani)]
unsafe fn task_drain() -> usize {
    3
}
#[cfg(kani)]
fn actors() -> usize {
    5
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::collect_cycles_current, task_pass)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::cycles::flush_suspects_current, task_drain)
)]
#[cfg_attr(kani, kani::stub(crate::arc::actors::collect, actors))]
#[cfg_attr(kani, kani::stub(crate::arc::actors::collect_sometimes, actors))]
#[cfg_attr(
    kani,
    kani::stub(
        crate::arc::weak::invalidate_weak_for,
        crate::kani_proofs::retire::invalidate
    )
)]
#[cfg_attr(kani, kani::stub(crate::arc::retire::release_group, survivors_only))]
pub(super) fn proof_cycle_dispatch() {
    let mut list = TaskSuspectList::new();
    // SAFETY: The explicit list is empty and exclusive. Null requests the
    // active task's list, for which the caller has the same exclusivity.
    unsafe {
        assert!(
            rt_collect_cycles(&raw mut list) == 0 && rt_flush_suspects(&raw mut list) == 0,
            "an explicit list must not collect unrelated tasks or actors"
        );
        #[cfg(kani)]
        {
            let flush: bool = kani::any();
            let total = if flush {
                rt_flush_suspects(ptr::null_mut())
            } else {
                rt_collect_cycles(ptr::null_mut())
            };
            assert!(
                total == if flush { 8 } else { 7 },
                "include the actor pass and the requested task operation"
            );
            kani::cover!(flush && total == 8, "drain and collect actors");
            kani::cover!(!flush && total == 7, "one pass and collect actors");
        }
        #[cfg(not(kani))]
        for flush in [true, false] {
            let mut watch = Probe::new();
            let obj = allocate(&raw mut watch, false);
            connect(obj, obj, ptr::null_mut(), 1);
            crate::arc::cycles::record_suspect_current(obj);
            let total = if flush {
                rt_flush_suspects(ptr::null_mut())
            } else {
                rt_collect_cycles(ptr::null_mut())
            };
            assert!(total >= 1 && watch.destroyed == 1);
            watch.finish();
        }
    }
}

// Outside a green task the runtime uses an independent list under None.
// Model an ordinary poll and one delayed by an active object destructor.
#[cfg(kani)]
fn owner() -> Option<crate::sched::task::TaskId> {
    MODEL
        .neighbor
        .load(Ordering::Relaxed)
        .then_some(crate::sched::task::TaskId(1))
}

#[cfg(kani)]
struct Model {
    neighbor: core::sync::atomic::AtomicBool,
    busy: core::sync::atomic::AtomicBool,
}

#[cfg(kani)]
static MODEL: Model = Model {
    neighbor: core::sync::atomic::AtomicBool::new(false),
    busy: core::sync::atomic::AtomicBool::new(false),
};

#[cfg(kani)]
fn destroying() -> bool {
    MODEL.busy.load(Ordering::Relaxed)
}

#[cfg(kani)]
unsafe fn reject_retirement(_: *mut ObjHeader) {
    panic!("a retained task-local candidate must never be retired")
}

#[cfg(kani)]
unsafe fn reject_walk(_: Vec<*mut ObjHeader>) -> crate::arc::cycles::Trial {
    panic!("a retain cancels trial deletion")
}

#[cfg(kani)]
fn expect_empty() {
    assert!(crate::arc::cycles::suspect_count_current() == 0);
}

fn task_barriers(due: bool, busy: bool) {
    use crate::arc::cycles::{
        collect_if_due, finish_task, is_sweeping_current, record_suspect_current,
        suspect_count_current, with_current_suspects,
    };
    let mut header = ObjHeader::new_local(&EMPTY);
    let obj = &raw mut header;
    let threshold = if due { 1 } else { 2 };
    with_current_suspects(|list| {
        assert!(list.is_empty());
        *list = TaskSuspectList::with_threshold(threshold);
    });
    // SAFETY: The external owner retains this stack header throughout the poll.
    unsafe {
        record_suspect_current(obj);
        // A retain clears Purple. The sweep must still forget the entry
        // even when it has no work to do on the object's descendants.
        crate::arc::rt_rc_inc(obj);
    }
    #[cfg(kani)]
    MODEL.busy.store(busy, Ordering::Relaxed);
    #[cfg(kani)]
    collect_if_due();
    #[cfg(not(kani))]
    if busy {
        // Exercise the real worklist guard from inside a final-release hook.
        extern "C" fn poll(_: *mut u8) {
            assert!(crate::arc::destroy::is_destroying());
            collect_if_due();
        }
        static RESOURCE: TypeDesc = TypeDesc {
            type_id: 0x4B41_4E49_4359_4302,
            flags: TypeFlags::IS_CLASS.union(TypeFlags::HAS_DROP),
            drop_hook: Some(poll),
            ..EMPTY
        };
        // SAFETY: Releasing the only claim runs poll exactly once.
        unsafe { crate::arc::rt_rc_dec(crate::arc::alloc_obj_local(&RESOURCE)) };
    } else {
        collect_if_due();
    }
    assert!(
        suspect_count_current() == usize::from(!due || busy),
        "only a due poll outside destruction may collect"
    );
    assert!(!is_sweeping_current());
    #[cfg(kani)]
    MODEL.busy.store(false, Ordering::Relaxed);
    finish_task();
    assert!(
        !header.is_buffered() && suspect_count_current() == 0,
        "drain before discarding the task's list"
    );
    assert_eq!(header.raw_count_word(Ordering::Acquire), 2);
    #[cfg(kani)]
    {
        kani::cover!(due && !busy, "poll drains a ready list");
        kani::cover!(due && busy, "defer while an outer destructor runs");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::sched::worker::current_task_id, owner))]
#[cfg_attr(kani, kani::stub(crate::arc::destroy::is_destroying, destroying))]
// Only the canceled (Black) header remains in the list. Entering graph
// traversal or releasing a nonempty group violates this scenario.
#[cfg_attr(kani, kani::stub(crate::arc::cycles::Trial::trace, reject_walk))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, reject_retirement)
)]
#[cfg_attr(kani, kani::stub(crate::arc::retire::release_group, survivors_only))]
pub(super) fn proof_cycle_task_barriers() {
    #[cfg(kani)]
    task_barriers(true, kani::any());
    #[cfg(not(kani))]
    {
        task_barriers(true, false);
        task_barriers(false, false);
        task_barriers(true, true);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::sched::worker::current_task_id, owner))]
// An unlinked object must not need a second removal at the join.
#[cfg_attr(kani, kani::stub(crate::arc::cycles::before_join, expect_empty))]
pub(super) fn proof_cycle_task_unlink() {
    use crate::arc::cycles::{finish_task, record_suspect_current, suspect_count_current};
    let mut header = ObjHeader::new_local(&EMPTY);
    let obj = &raw mut header;
    // SAFETY: The object stays exclusively owned by its original task.
    // The neighboring task only inspects its own registry.
    unsafe {
        record_suspect_current(obj);
        assert_eq!(suspect_count_current(), 1);
        #[cfg(kani)]
        {
            MODEL.neighbor.store(true, Ordering::Relaxed);
            assert!(
                suspect_count_current() == 0,
                "a different task has no access to our candidate"
            );
            kani::cover!(
                suspect_count_current() == 0,
                "the neighbor owns no candidate"
            );
            MODEL.neighbor.store(false, Ordering::Relaxed);
        }
        crate::arc::header::flip_local_header_to_shared(obj);
    }
    assert!(
        suspect_count_current() == 0 && !header.is_buffered(),
        "promotion can unlink a task suspect"
    );
    assert!(
        header.raw_count_word(core::sync::atomic::Ordering::Acquire) == -1
            && header.cycle_color() == CycleColor::Black,
        "detach the suspect before sharing its only claim"
    );
    #[cfg(kani)]
    kani::cover!(!header.is_buffered(), "detached from the original owner");
    finish_task();
}

/// An edit takes its own buffer off the list of the task, and only that.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(kani, kani::stub(crate::sched::worker::current_task_id, owner))]
#[cfg_attr(kani, kani::stub(crate::arc::cycles::before_join, expect_empty))]
pub(super) fn proof_cycle_task_unlink_at_rest() {
    use crate::arc::cycles::{
        finish_task, record_suspect_current, suspect_count_current, try_unlink_suspect_current,
    };
    let mut header = ObjHeader::new_local(&EMPTY);
    let obj = &raw mut header;
    let mut stranger = ObjHeader::new_local(&EMPTY);
    let other = &raw mut stranger;
    // SAFETY: Both headers stay on this frame and belong to this task.
    unsafe {
        assert!(
            !try_unlink_suspect_current(obj),
            "a task without a list holds nothing"
        );
        record_suspect_current(obj);
        assert!(
            !try_unlink_suspect_current(other),
            "a header that the list does not hold stays as it is"
        );
        assert_eq!(suspect_count_current(), 1);
        assert!(
            try_unlink_suspect_current(obj),
            "an edit takes its buffer off the list"
        );
        assert!(
            !try_unlink_suspect_current(obj),
            "a buffer leaves the list once"
        );
    }
    assert!(
        suspect_count_current() == 0
            && !header.is_buffered()
            && header.cycle_color() == CycleColor::Black,
        "an edited buffer is no candidate"
    );
    assert!(!stranger.is_buffered());
    #[cfg(kani)]
    kani::cover!(!header.is_buffered(), "the buffer left the list");
    finish_task();
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_reachable_child() {
    #[cfg(kani)]
    graph::child(kani::any());
    #[cfg(not(kani))]
    {
        graph::child(false);
        graph::child(true);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
pub(super) fn proof_cycle_trace_root() {
    #[cfg(kani)]
    graph::trace_root(kani::any());
    #[cfg(not(kani))]
    {
        graph::trace_root(false);
        graph::trace_root(true);
    }
}

/// One live, still-Purple root enters all three phases. There are no
/// children and no other candidates. Its owner must survive the pass.
fn purple_pass(extra: bool) {
    let mut list = TaskSuspectList::new();
    let mut root = ObjHeader::new_local(&EMPTY);
    let count = 1 + usize::from(extra);
    root.count.store(count as isize, Ordering::Relaxed);
    let obj = &raw mut root;
    // SAFETY: The task owns every physical claim on this fieldless root.
    unsafe {
        list.record_suspect(obj);
        assert!((*obj).is_buffered() && (*obj).cycle_color() == CycleColor::Purple);
        assert!(list.collect_once() == 0);
    }
    assert!(
        root.cycle_color() == CycleColor::Black,
        "recheck a still-purple candidate with an outside owner"
    );
    assert!(!root.is_buffered() && list.is_empty() && !list.contains(obj));
    let claims = root.raw_count_word(Ordering::Acquire);
    assert!(
        claims == count as isize,
        "a live trial preserves every client claim"
    );
    #[cfg(kani)]
    {
        kani::cover!(!extra && claims == 1, "one owner protects the candidate");
        kani::cover!(extra && claims == 2, "two owners protect the candidate");
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(2))]
#[cfg_attr(
    kani,
    kani::stub(crate::arc::weak::invalidate_weak_for, reject_retirement)
)]
#[cfg_attr(kani, kani::stub(crate::arc::retire::release_group, survivors_only))]
pub(super) fn proof_cycle_purple_pass() {
    #[cfg(kani)]
    purple_pass(kani::any());
    #[cfg(not(kani))]
    {
        purple_pass(true);
        purple_pass(false);
    }
}
