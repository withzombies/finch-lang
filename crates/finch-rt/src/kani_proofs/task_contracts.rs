//! Function contracts for decisions about where a child runs and how far
//! its stack may grow. Each contract sits on the production function.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use crate::sched::park::WaitPolicy;
use crate::sched::segments::{RESERVE, SEGMENT_BYTES, TASK_LIMIT, extend, segment_size};
use crate::sched::task::fill_once;
use crate::sched::worker::spread::{Owned, leaves_to, may_start};
use crate::scope::admission::{Launch, admit};
use crate::scope::claim::{Runner, take_child};
use crate::scope::nesting::{DEEP, step};
use crate::sync::actor::waits::verdict::{Found, Verdict, decide};
use crate::sync::bridge::{Interruption, ScopeId};
use crate::sync::hold::{Held, Hold, acts, reaches};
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

/// Each worker asks all others and may leave a new task to one of them. It does
/// so only for one that comes first in a strict order. So the first of all keeps
/// it, however many workers there are, and somebody always starts the task.
#[cfg_attr(
    kani,
    kani::proof_for_contract(crate::sched::worker::spread::leaves_to)
)]
pub(super) fn proof_leave_task_contract() {
    let any = || Owned {
        weight: kani::any(),
        live: kani::any(),
    };
    let (own, other) = (any(), any());
    let leaves = leaves_to(own, other);
    assert!(!leaves || other < own, "some worker takes the task");
    #[cfg(kani)]
    {
        kani::cover!(leaves && own.live < other.live, "fewer live, but heavier");
        kani::cover!(
            leaves && own.weight == other.weight,
            "the live tasks decide"
        );
        kani::cover!(!leaves && other < own, "a little ahead");
    }
    #[cfg(not(kani))]
    {
        let busy = Owned::new(33, 7);
        assert!(leaves_to(busy, Owned::new(118, 0)), "busy tasks count");
        assert!(
            !leaves_to(busy, Owned::new(10_000, 0)),
            "so do 10,000 quiet ones"
        );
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

/// A limit, a parent and a child of the search for deadlocks ask this.
#[cfg_attr(kani, kani::proof_for_contract(crate::sync::hold::reaches))]
pub(super) fn proof_hold_reach_contract() {
    let scope = ScopeId(kani::any());
    let hold = if kani::any() {
        Some(ScopeId(kani::any()))
    } else {
        None
    };
    let found = reaches(scope, hold);
    assert!(
        found || hold.is_some(),
        "everything reaches a task without a hold"
    );
    #[cfg(kani)]
    {
        kani::cover!(found && hold.is_some(), "it began inside");
        kani::cover!(!found, "it began outside");
    }
}

/// One signal from anywhere arrives for a task that waits, perhaps in a
/// callback. The wait goes on exactly if the signal is held back.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub(super) fn proof_held_wait_goes_on() {
    let mark = ScopeId(kani::any());
    let held: bool = kani::any();
    let cause = any_cause();
    let mut hold = Hold::default();
    let mut signals = PendingInterruptions::default();
    if held {
        hold.begin_callback(mark, None);
    }
    let hold_of_wait = held.then_some(mark);
    assert!(
        hold.pending_wait(&signals).map(|wait| wait.hold) == Some(hold_of_wait),
        "a wait without a signal has the hold of its task"
    );
    signals.record(cause);
    let ends = match cause {
        Interruption::Cancelled => !held,
        Interruption::Targeted(scope) => !held || scope.0 > mark.0,
    };
    let after = hold.pending_wait(&signals);
    if let Interruption::Targeted(scope) = cause {
        assert!(
            ends == reaches(scope, hold_of_wait),
            "a source reaches a task exactly if its signal ends the wait"
        );
    }
    assert!(
        after.map(|wait| wait.hold) == (!ends).then_some(hold_of_wait),
        "only a signal that is held back leaves the wait in force"
    );
    #[cfg(kani)]
    {
        kani::cover!(held && !ends, "held back");
        kani::cover!(held && ends, "from inside");
        kani::cover!(!held, "without a hold");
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
    proof_hold_reach_contract();
    proof_held_wait_goes_on();
    proof_wait_cycle_verdict_contract();
    proof_task_nesting_contract();
    proof_child_claim_contract();
    proof_first_dispatch_contract();
    proof_new_task_worker_contract();
    proof_leave_task_contract();
    proof_stack_extension_contract();
    proof_segment_size_contract();
    proof_child_admission_contract();
}
