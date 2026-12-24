//! Function contracts for decisions about where a child runs and how far
//! its stack may grow. Each contract sits on the production function.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use crate::sched::park::WaitPolicy;
use crate::sched::segments::{RESERVE, SEGMENT_BYTES, TASK_LIMIT, extend, segment_size};
use crate::sched::task::fill_once;
use crate::sched::worker::spread::{Owned, is_near, leaves_to, may_start};
use crate::scope::admission::{Launch, admit};
use crate::scope::claim::{Runner, take_child};
use crate::scope::nesting::{DEEP, step};
use crate::sync::actor::waits::verdict::{Found, Verdict, decide};
use crate::sync::bridge::{Interruption, ScopeId};
use crate::sync::hold::{Held, Hold, acts};
use crate::sync::interruptions::PendingInterruptions;
use finch_abi::tbb::SiblingAdmission;

fn check_extend(used: usize, size: usize) {
    let total = extend(used, size);
    if let Some(total) = total {
        assert!(
            total <= TASK_LIMIT,
            "stop before the stack passes its limit"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(total == Some(TASK_LIMIT) && size > 0, "land on the limit");
        kani::cover!(
            total.is_none() && used == TASK_LIMIT && size == 1,
            "one byte over"
        );
        kani::cover!(
            total.is_none() && used.checked_add(size).is_none(),
            "a wrapped sum"
        );
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::sched::segments::extend))]
pub(super) fn proof_stack_extension_contract() {
    #[cfg(kani)]
    check_extend(kani::any(), kani::any());
    #[cfg(not(kani))]
    for (used, size) in [
        (0, SEGMENT_BYTES),
        (TASK_LIMIT - 1, 1),
        (TASK_LIMIT, 1),
        (usize::MAX, 1),
    ] {
        check_extend(used, size);
    }
}

fn check_segment(needed: usize) {
    let size = segment_size(needed);
    if let Some(size) = size {
        assert!(size - RESERVE >= needed, "leave the reserve untouched");
    }
    #[cfg(kani)]
    {
        kani::cover!(
            size == Some(SEGMENT_BYTES) && needed > 0,
            "a reusable segment"
        );
        kani::cover!(size > Some(SEGMENT_BYTES), "a large frame");
        kani::cover!(size.is_none(), "no such allocation");
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::sched::segments::segment_size))]
pub(super) fn proof_segment_size_contract() {
    #[cfg(kani)]
    check_segment(kani::any());
    #[cfg(not(kani))]
    for needed in [0, SEGMENT_BYTES, isize::MAX as usize, usize::MAX] {
        check_segment(needed);
    }
}

fn check_admission(at: Launch) {
    let decision = admit(at);
    if decision == Some(SiblingAdmission::Inline) {
        assert!(
            at.parent_waits && !at.cancelled,
            "only a live waiting parent lends its stack"
        );
    }
    #[cfg(kani)]
    {
        kani::cover!(
            decision == Some(SiblingAdmission::Inline),
            "share the stack"
        );
        kani::cover!(
            at.parent_waits && at.masked && decision == Some(SiblingAdmission::Spawn),
            "cleanup keeps a separate child"
        );
        kani::cover!(
            at.parent_waits && decision.is_none(),
            "a pool still decides"
        );
        kani::cover!(
            at.bounded && decision == Some(SiblingAdmission::Cancelled),
            "stop first"
        );
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::scope::admission::admit))]
pub(super) fn proof_child_admission_contract() {
    let bit = kani::any::<bool>;
    #[cfg(kani)]
    check_admission(Launch {
        cancelled: bit(),
        masked: bit(),
        bounded: bit(),
        parent_waits: bit(),
    });
    #[cfg(not(kani))]
    for bits in 0..16_u8 {
        check_admission(Launch {
            cancelled: bits & 1 != 0 || bit(),
            masked: bits & 2 != 0,
            bounded: bits & 4 != 0,
            parent_waits: bits & 8 != 0,
        });
    }
}

/// Counting levels must not wrap, and one program gets one warning.
#[cfg_attr(kani, kani::proof_for_contract(crate::scope::nesting::step))]
pub(super) fn proof_task_nesting_contract() {
    let parent: u32 = kani::any();
    let warned: bool = kani::any();
    let (level, warn) = step(parent, warned);
    assert!(level > parent || parent == u32::MAX, "a child is deeper");
    #[cfg(kani)]
    {
        kani::cover!(warn && level == DEEP, "the first deep task");
        kani::cover!(!warn && level > DEEP, "already reported");
        kani::cover!(level == parent, "the count stays at its end");
    }
    #[cfg(not(kani))]
    {
        assert_eq!(step(DEEP - 2, false), (DEEP - 1, false));
        assert_eq!(step(DEEP - 1, false), (DEEP, true));
        assert_eq!(step(DEEP - 1, true), (DEEP, false));
        assert_eq!(step(u32::MAX, false), (u32::MAX, true));
        let _ = warn;
    }
}

/// A task passes through many dispatches. Only the first may map a stack.
#[cfg_attr(kani, kani::proof_for_contract(crate::sched::task::fill_once))]
pub(super) fn proof_first_dispatch_contract() {
    let before: Option<u32> = if kani::any() { Some(kani::any()) } else { None };
    let fresh: u32 = kani::any();
    let mut slot = before;
    let made = fill_once(&mut slot, || fresh);
    assert_eq!(slot, before.or(Some(fresh)), "keep the first stack");
    assert_eq!(made, before.is_none(), "report only the first dispatch");
    #[cfg(kani)]
    {
        kani::cover!(made, "first dispatch");
        kani::cover!(!made && slot != Some(fresh), "later dispatch");
    }
}

/// Every start of a task asks this question once for each other worker.
#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::sched::worker::spread::may_start)
)]
pub(super) fn proof_new_task_worker_contract() {
    let own: usize = kani::any();
    let other: usize = kani::any();
    let may = may_start(own, other);
    // So two workers never leave a task to each other, and some worker takes it.
    assert!(may || own > other, "the emptiest worker takes the task");
    #[cfg(kani)]
    {
        kani::cover!(may && own > other, "a little ahead");
        kani::cover!(!may, "left to the other worker");
        kani::cover!(may && own == usize::MAX, "no overflow");
    }
    #[cfg(not(kani))]
    {
        assert!(may_start(1, 0) && !may_start(2, 0));
        assert!(may_start(57, 50) && !may_start(58, 50));
    }
}

/// Asked of the worker that wants a new task, and then of every other one.
#[cfg_attr(kani, kani::proof_for_contract(crate::sched::worker::spread::is_near))]
pub(super) fn proof_live_task_limit_contract() {
    let own: usize = kani::any();
    let fewest: usize = kani::any();
    let near = is_near(own, fewest);
    assert!(near || own > fewest, "the emptiest worker is always near");
    #[cfg(kani)]
    {
        kani::cover!(near && own > fewest, "ahead");
        kani::cover!(!near, "too far ahead");
    }
    #[cfg(not(kani))]
    assert!(is_near(151, 100) && !is_near(152, 100));
}

fn any_owned() -> Owned {
    Owned {
        live: kani::any(),
        busy: kani::any(),
    }
}

#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::sched::worker::spread::leaves_to)
)]
pub(super) fn proof_leave_task_contract() {
    let (own, other) = (any_owned(), any_owned());
    let leaves = leaves_to(own, other);
    assert!(!leaves || own != other, "equal workers keep their tasks");
    #[cfg(kani)]
    {
        kani::cover!(leaves && own.live < other.live, "fewer live, but busier");
        kani::cover!(leaves && own.busy == other.busy, "the live tasks decide");
        kani::cover!(!leaves && own.busy > other.busy, "a little busier");
    }
}

/// Each worker asks all others and may leave a new task to one of them. If all
/// of them did, nobody would ever start it.
#[cfg_attr(kani, kani::proof)]
pub(super) fn proof_some_worker_starts_a_new_task() {
    let all = [any_owned(), any_owned(), any_owned()];
    let fewest = all[0].live.min(all[1].live).min(all[2].live);
    let near = all.map(|one| is_near(one.live, fewest));
    let may = |own: usize| {
        let leaves = |other: usize| near[other] && leaves_to(all[own], all[other]);
        near[own] && !leaves(0) && !leaves(1) && !leaves(2)
    };
    assert!(may(0) || may(1) || may(2), "some worker takes the task");
    #[cfg(kani)]
    {
        kani::cover!(may(0) && !may(1) && !may(2), "only one may");
        kani::cover!(
            !may(0) && all[0].live < fewest.saturating_add(1),
            "few, but busy"
        );
        kani::cover!(may(0) && may(1) && may(2), "all are close");
    }
}

/// The race proof composes this decision for two attempts in either order.
#[cfg_attr(kani, kani::proof_for_contract(crate::scope::claim::take_child))]
pub(super) fn proof_child_claim_contract() {
    let by = if kani::any() {
        Runner::Worker
    } else {
        Runner::Owner
    };
    let now = if kani::any() { Runner::Queue } else { by };
    let next = take_child(now, kani::any(), by);
    assert!(next.is_none() || now == Runner::Queue, "take a child once");
    #[cfg(kani)]
    {
        kani::cover!(next == Some(Runner::Owner), "the parent runs it");
        kani::cover!(next == Some(Runner::Worker), "a worker runs it");
        kani::cover!(next.is_none() && now == Runner::Queue, "cancelled first");
    }
}

fn any_cause() -> Interruption {
    if kani::any() {
        Interruption::Cancelled
    } else {
        Interruption::Targeted(ScopeId(kani::any()))
    }
}

/// Every wait and every poll asks this one question about a signal.
#[cfg_attr(kani, kani::proof_for_contract(crate::sync::hold::acts))]
pub(super) fn proof_held_signal_contract() {
    let held = Held {
        cleanup: kani::any(),
        callback: if kani::any() {
            Some(ScopeId(kani::any()))
        } else {
            None
        },
    };
    let policy = if kani::any() {
        WaitPolicy::FollowMask
    } else if kani::any() {
        WaitPolicy::ForwardToChildren
    } else {
        WaitPolicy::IgnoreCancellation
    };
    let cause = any_cause();
    let now = acts(cause, held, policy);
    assert!(
        !now || held.callback.is_none() || cause != Interruption::Cancelled,
        "a callback never sees the end of its own task"
    );
    #[cfg(kani)]
    {
        kani::cover!(now && held.callback.is_some(), "a limit inside acts");
        kani::cover!(
            !now && !held.cleanup && policy == WaitPolicy::FollowMask,
            "a limit outside waits"
        );
        kani::cover!(
            now && held.cleanup && policy == WaitPolicy::ForwardToChildren,
            "an ending scope still tells its children"
        );
    }
}

/// Two nested callbacks and one signal from anywhere. The end of the inner
/// callback brings back the outer mark, and the end of both brings the signal.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_key_callbacks_restore_the_outer_mark() {
    let outer: u64 = kani::any();
    let inner: u64 = kani::any();
    kani::assume(outer < inner);
    let id: u64 = kani::any();
    let cancelled: bool = kani::any();
    let mut signals = PendingInterruptions::default();
    signals.record(if cancelled {
        Interruption::Cancelled
    } else {
        Interruption::Targeted(ScopeId(id))
    });
    let mut hold = Hold::default();
    let acts = |hold: &Hold| {
        hold.pending(&signals, WaitPolicy::FollowMask, None)
            .is_some()
    };
    assert!(acts(&hold), "nothing holds a signal back");
    hold.begin_callback(ScopeId(outer), None);
    let in_outer = acts(&hold);
    assert!(
        in_outer == (!cancelled && id > outer),
        "only what began inside acts"
    );
    hold.begin_callback(ScopeId(inner), None);
    let in_inner = acts(&hold);
    assert!(
        in_inner == (!cancelled && id > inner),
        "only what began inside acts"
    );
    hold.end_callback();
    assert!(acts(&hold) == in_outer, "the outer mark applies again");
    hold.end_callback();
    assert!(acts(&hold), "the signal arrives after the callback");
    #[cfg(kani)]
    {
        kani::cover!(in_outer && !in_inner, "between the two marks");
        kani::cover!(in_inner, "inside both");
        kani::cover!(cancelled, "the task was cancelled");
    }
}

/// Only a cycle that nothing can end may stop the program.
#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::sync::actor::waits::verdict::decide)
)]
pub(super) fn proof_wait_cycle_verdict_contract() {
    let at = Found {
        changed: kani::any(),
        way_out: kani::any(),
        reported: kani::any(),
    };
    let verdict = decide(at);
    assert!(
        verdict != Verdict::Trap || !at.way_out,
        "a cycle with a way out never stops the program"
    );
    #[cfg(kani)]
    {
        kani::cover!(verdict == Verdict::SearchAgain, "a wait has changed");
        kani::cover!(verdict == Verdict::Trap && !at.reported, "a deadlock");
        kani::cover!(verdict == Verdict::Trap && at.reported, "after a warning");
        kani::cover!(verdict == Verdict::Warn, "the first report");
        kani::cover!(verdict == Verdict::Defer, "a known cycle");
    }
}

#[cfg(not(kani))]
pub(super) fn run_smoke_proofs() {
    proof_held_signal_contract();
    proof_key_callbacks_restore_the_outer_mark();
    proof_wait_cycle_verdict_contract();
    proof_task_nesting_contract();
    proof_child_claim_contract();
    proof_first_dispatch_contract();
    proof_new_task_worker_contract();
    proof_live_task_limit_contract();
    proof_leave_task_contract();
    proof_some_worker_starts_a_new_task();
    proof_stack_extension_contract();
    proof_segment_size_contract();
    proof_child_admission_contract();
}
