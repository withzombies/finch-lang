//! Function contracts for decisions about where a child runs and how far
//! its stack may grow. Each contract sits on the production function.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
use crate::sched::segments::{RESERVE, SEGMENT_BYTES, TASK_LIMIT, extend, segment_size};
use crate::sched::task::fill_once;
use crate::scope::admission::{Launch, admit};
use crate::scope::claim::{Runner, take_child};
use crate::scope::nesting::{DEEP, step};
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

#[cfg(not(kani))]
pub(super) fn run_smoke_proofs() {
    proof_task_nesting_contract();
    proof_child_claim_contract();
    proof_first_dispatch_contract();
    proof_stack_extension_contract();
    proof_segment_size_contract();
    proof_child_admission_contract();
}
