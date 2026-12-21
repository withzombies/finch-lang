//! Exercise the verifier's actual grant transitions. Bound each trace to
//! at most two call sites and two cleanup actions.

use super::{any_bool, any_range_usize};
use crate::ir::{BlockId, ExitActionId, LocalId, MirCallee, Operand, Place};
use crate::verify::grants::Pending;
use finch_abi::{builtins::BuiltinId, symbols};

const A: LocalId = LocalId::new(1);
const B: LocalId = LocalId::new(2);
const FIRST: BlockId = BlockId::ENTRY;
const SECOND: BlockId = BlockId::new(1);
const ACTION: ExitActionId = ExitActionId::new(0);
const OTHER: ExitActionId = ExitActionId::new(1);

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_grant_before_poll_or_call() {
    let result = any_bool().then_some(if any_bool() { A } else { B });
    let mut grants = Pending::default();
    grants.commit(FIRST, None, &[], result.map(Place::local).as_ref());
    let written = if any_bool() { A } else { B };
    grants.overwrite(written);
    let resource = match any_range_usize(0, 2) {
        0 => None,
        1 => Some(A),
        _ => Some(B),
    };
    let arm = any_bool();
    if arm {
        grants.arm(ACTION, resource, None);
    }
    let owed = !arm || result != resource || result == Some(written);
    assert!(
        grants.first() == owed.then_some(FIRST),
        "only the acquired resource covers a poll or exit"
    );

    let cancel = any_bool().then_some(SECOND);
    let wait = any_bool();
    let call = MirCallee::Builtin(if wait {
        BuiltinId::rt_process_wait
    } else {
        BuiltinId::rt_task_key
    });
    let rejected = grants.before_call(&call, cancel);
    assert!(
        rejected == (owed && (wait || cancel.is_some())).then_some(FIRST),
        "a possible wait or cancellation requires cleanup first"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            arm && result == Some(A) && resource == result && written == A && rejected.is_some()
        );
        kani::cover!(arm && result == Some(A) && resource == Some(B) && rejected.is_some());
        kani::cover!(!arm && wait && cancel.is_none() && rejected.is_some());
        kani::cover!(!arm && !wait && cancel.is_some() && rejected.is_some());
        kani::cover!(owed && !wait && cancel.is_none() && rejected.is_none());
        kani::cover!(!owed && result.is_none() && wait && rejected.is_none());
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_grant_join() {
    // Exclusive branches may share the same result slot. One arm then
    // adopts the value of whichever call ran.
    let same = any_bool();
    let mut left = Pending::default();
    let mut right = Pending::default();
    let (a, b) = if any_bool() {
        (FIRST, SECOND)
    } else {
        (SECOND, FIRST)
    };
    left.commit(a, None, &[], Some(&Place::local(A)));
    right.commit(b, None, &[], Some(&Place::local(if same { A } else { B })));
    assert!(
        left.join_from(&right),
        "a new grant must reschedule the merge"
    );
    assert!(
        !left.join_from(&right),
        "joining the same grant twice reaches a fixed point"
    );
    assert!(
        left.first() == Some(FIRST),
        "the first unarmed source is deterministic"
    );
    let arm_first = any_bool();
    left.arm(ACTION, Some(if arm_first { A } else { B }), None);
    let expected = match (arm_first, same) {
        (true, true) => None,
        (true, false) => Some(b),
        (false, true) => Some(FIRST),
        (false, false) => Some(a),
    };
    assert!(
        left.first() == expected,
        "adoption must cover each predecessor separately"
    );
    #[cfg(kani)]
    {
        kani::cover!(same && left.first().is_none());
        kani::cover!(!same && arm_first && left.first() == Some(SECOND));
        kani::cover!(!same && !arm_first && left.first() == Some(FIRST));
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
pub fn proof_grant_replacement() {
    // Sequential success is different from a merge, even for one shared slot.
    let same = any_bool();
    let discard = any_bool();
    let a = (!discard).then_some(A);
    let b = if same { a } else { Some(B) };
    let mut grants = Pending::default();
    grants.commit(FIRST, None, &[], a.map(Place::local).as_ref());
    if let Some(local) = b {
        grants.overwrite(local);
    }
    grants.commit(SECOND, None, &[], b.map(Place::local).as_ref());
    grants.arm(OTHER, b, None);
    assert!(
        grants.first() == Some(FIRST),
        "the second acquisition cannot erase the first"
    );
    grants.arm(ACTION, a, None);
    assert!(
        grants.first() == same.then_some(FIRST),
        "a replaced result can no longer be adopted"
    );
    #[cfg(kani)]
    {
        kani::cover!(same && discard && grants.first().is_some());
        kani::cover!(same && !discard && grants.first().is_some());
        kani::cover!(!same && grants.first().is_none());
    }
}

// Include the complete rt_actor_enter comparison.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(16))]
pub fn proof_actor_grant() {
    let mut grants = Pending::default();
    let entered = if any_bool() { A } else { B };
    grants.commit(
        FIRST,
        Some(symbols::RT_ACTOR_ENTER),
        &[Operand::copy_local(entered)],
        None,
    );
    let denial = any_bool();
    if denial {
        assert!(
            grants.join_from(&Pending::default()),
            "a denied path changes turn ownership"
        );
    }
    let guarded = any_bool();
    let released = if any_bool() { A } else { B };
    let allowed = grants.arm(
        if guarded { ACTION } else { OTHER },
        Some(released),
        Some(ACTION),
    );
    assert!(
        allowed == (!guarded || !denial),
        "a denied path cannot authorize actor cleanup"
    );
    assert!(
        grants.first().is_none() == (guarded && entered == released),
        "actor release needs both the turn guard and the entering receiver"
    );
    #[cfg(kani)]
    {
        kani::cover!(guarded && allowed && grants.first().is_none());
        kani::cover!(guarded && denial && entered == released && !allowed);
        kani::cover!(!guarded && entered == released && grants.first().is_some());
        kani::cover!(guarded && allowed && entered != released && grants.first().is_some());
    }
}
