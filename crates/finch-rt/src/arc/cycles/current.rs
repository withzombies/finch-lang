//! A started task stays on its worker, but it can park while the worker
//! runs a neighbour. Their private heaps must never share a root list.
//! Native callers outside a green task get a separate list keyed by None.

#[cfg(kani)]
use crate::kani_proofs::bounded::Map as BTreeMap;
use std::cell::RefCell;
#[cfg(not(kani))]
use std::collections::BTreeMap;

use finch_abi::ObjHeader;

use super::{TaskSuspectList, release_group};
use crate::sched::requests::Requests;
use crate::sched::task::TaskId;
use crate::sched::worker::{current_task_id, read_current_task};

#[cfg(kani)]
thread_local! {
    // The harness explicitly drains the registry. Avoid host TLS teardown
    // registration, which would otherwise require platform routines in Kani.
    static LISTS: core::mem::ManuallyDrop<RefCell<BTreeMap<Option<TaskId>, TaskSuspectList>>> =
        const { core::mem::ManuallyDrop::new(RefCell::new(BTreeMap::new())) };
}

#[cfg(not(kani))]
thread_local! {
    static LISTS: RefCell<BTreeMap<Option<TaskId>, TaskSuspectList>> =
        const { RefCell::new(BTreeMap::new()) };
}

/// Access this task's candidates. The callback must not yield or run
/// arbitrary destructors while borrowing the map.
pub fn with_current_suspects<R>(f: impl FnOnce(&mut TaskSuspectList) -> R) -> R {
    LISTS.with(|lists| f(lists.borrow_mut().entry(current_task_id()).or_default()))
}

/// Avoid creating a list at each poll or on the many tasks that never
/// release a potentially cyclic object. A visitor runs under a mutable
/// borrow and must not reenter collection.
fn inspect<R>(busy: R, f: impl FnOnce(Option<&TaskSuspectList>) -> R) -> R {
    LISTS.with(|lists| {
        let Ok(lists) = lists.try_borrow() else {
            return busy;
        };
        if lists.is_empty() {
            return f(None);
        }
        f(lists.get(&current_task_id()))
    })
}

pub fn suspect_count_current() -> usize {
    inspect(0, |list| list.map_or(0, TaskSuspectList::len))
}

pub fn is_sweeping_current() -> bool {
    inspect(true, |list| list.is_some_and(TaskSuspectList::is_sweeping))
}

/// # Safety
/// `obj` is a live, local, potentially cyclic object owned by this task.
// KANI: proof_cycle_task_barriers
pub(crate) unsafe fn record_suspect_current(obj: *mut ObjHeader) {
    // SAFETY: The owner records a live local object before any task switch.
    // KANI: proof_cycle_task_barriers
    let due = with_current_suspects(|list| unsafe {
        list.record_suspect(obj);
        list.should_collect()
    });
    if due {
        // Only here can a list become due. The next poll of a loop looks.
        read_current_task(|task| task.park.requests.raise(Requests::COLLECT));
    }
}

/// # Safety
/// `obj` still has a valid header and is local to this task.
// KANI: proof_cycle_task_unlink
pub(crate) unsafe fn unlink_suspect_current(obj: *mut ObjHeader) {
    // SAFETY: The owner unlinks before deallocation or promotion.
    // KANI: proof_cycle_task_unlink
    with_current_suspects(|list| unsafe { list.unlink(obj) });
}

/// Takes `obj` off this task's list, if it is there and the list is at rest.
/// `false` if another list holds it, or if a pass is at work: a hook that
/// runs after a sweep may edit a buffer while the map is still in use.
///
/// # Safety
/// `obj` has a valid header and is local to this task.
// KANI: proof_cycle_task_unlink_at_rest
pub(crate) unsafe fn try_unlink_suspect_current(obj: *mut ObjHeader) -> bool {
    LISTS.with(|lists| {
        let Ok(mut lists) = lists.try_borrow_mut() else {
            return false;
        };
        let Some(list) = lists.get_mut(&current_task_id()) else {
            return false;
        };
        if list.sweeping || !list.contains(obj) {
            return false;
        }
        // SAFETY: The list holds this live header, and nothing reads the
        // list while this borrow lasts.
        // KANI: proof_cycle_task_unlink_at_rest
        unsafe { list.unlink(obj) };
        true
    })
}

/// Run one pass. The tracing phase never yields or runs user code.
///
/// # Safety
/// Every buffered pointer is live and owned exclusively by this task.
// KANI: proof_cycle_task_barriers
pub unsafe fn collect_cycles_current() -> usize {
    let retired = LISTS.with(|lists| {
        let mut lists = lists.try_borrow_mut().ok()?;
        let list = lists.get_mut(&current_task_id())?;
        if list.sweeping || list.is_empty() {
            return None;
        }
        // SAFETY: Only this task's live roots are traced.
        // KANI: proof_cycle_task_barriers
        Some(unsafe { list.sweep() })
    });
    let Some(retired) = retired else {
        return 0;
    };
    let reclaimed = retired.len();
    // SAFETY: All nodes are retired. The map borrow has ended so field
    // teardown can enqueue additional candidates or run outside cleanup.
    // KANI: proof_cycle_task_barriers
    unsafe { release_group(retired) };
    reclaimed
}

/// Drain candidates, including any created by post-sweep field teardown.
///
/// # Safety
/// Same exclusive task-local preconditions as [`collect_cycles_current`].
// KANI: proof_cycle_task_barriers
pub unsafe fn flush_suspects_current() -> usize {
    let mut total = 0;
    while suspect_count_current() != 0 {
        // SAFETY: No task switch or publication occurs between passes.
        // KANI: proof_cycle_task_barriers
        total += unsafe { collect_cycles_current() };
    }
    total
}

/// Only generated Finch polls guarantee initialized fields and live
/// strong roots. A poll while destroying a resource can still have dead
/// objects queued for teardown. Let the outer pass finish first.
pub(crate) fn collect_if_due() {
    if inspect(false, |list| {
        list.is_some_and(TaskSuspectList::should_collect)
    }) && !crate::arc::destroy::is_destroying()
    {
        // SAFETY: The active task owns these candidates at a Finch poll.
        // KANI: proof_cycle_task_barriers
        unsafe { collect_cycles_current() };
    }
}

/// Flush while the outcome still roots anything being returned to the
/// parent. A join is allowed to transfer ownership as soon as it is visible.
pub(crate) fn before_join() {
    // SAFETY: The child has completed and still owns its unpublished graph.
    // KANI: proof_cycle_task_barriers
    unsafe { flush_suspects_current() };
}

/// Root tasks have no enclosing scope. Release their last small batch too,
/// and discard this task's empty index before publishing completion.
pub(crate) fn finish_task() {
    before_join();
    LISTS.with(|lists| {
        lists.borrow_mut().remove(&current_task_id());
    });
}
