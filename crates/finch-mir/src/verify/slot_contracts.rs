//! A predecessor merge has two different clients. Reading a local needs
//! certainty, while losing even a possible final release leaks a claim.
use super::{SlotState, join_slots};
use SlotState::{Init, MaybeInit, Moved, Uninit};

#[cfg(not(kani))]
const STATES: [SlotState; 4] = [Uninit, Moved, Init, MaybeInit];

/// Together the three facts identify exactly one of the four states.
/// Derive them from possible executions instead of the join table.
pub(super) fn valid(a: SlotState, b: SlotState, result: SlotState) -> bool {
    let may_own = |s| matches!(s, Init | MaybeInit);
    may_own(result) == (may_own(a) || may_own(b))
        && (result == Init) == (a == Init && b == Init)
        && (result == Uninit) == (a == Uninit && b == Uninit)
}

fn check_join(a: SlotState, b: SlotState) {
    let result = a.join(b);
    assert!(
        valid(a, b, result),
        "preserve read permission and outstanding claims"
    );
    assert_eq!(
        result.is_live(),
        matches!(a, Init | MaybeInit) || matches!(b, Init | MaybeInit),
        "a single incoming owner still requires cleanup"
    );
    #[cfg(kani)]
    {
        kani::cover!(
            a == Init && b == Uninit && result == MaybeInit,
            "conditional initialization"
        );
        kani::cover!(
            a == Moved && b == Init && result == MaybeInit,
            "move on one path"
        );
        kani::cover!(
            a == Uninit && b == Moved && result == Moved,
            "retain the move diagnostic"
        );
        kani::cover!(result == Init, "all paths allow a read");
        kani::cover!(result == Uninit, "no path initialized the slot");
    }
}

#[cfg_attr(kani, kani::proof_for_contract(crate::verify::SlotState::join))]
#[cfg_attr(not(kani), test)]
fn proof_mir_slot_join_contract() {
    #[cfg(kani)]
    check_join(kani::any(), kani::any());
    #[cfg(not(kani))]
    for a in STATES {
        for b in STATES {
            check_join(a, b);
        }
    }
}

fn check_block(before: [SlotState; 2], incoming: [SlotState; 2]) {
    let mut slots = before;
    let changed = join_slots(&mut slots, &incoming);
    assert!(
        valid(before[0], incoming[0], slots[0]),
        "merge the first local"
    );
    assert!(
        valid(before[1], incoming[1], slots[1]),
        "a change in the first local must not skip the second"
    );
    let first = slots[0] != before[0];
    let second = slots[1] != before[1];
    assert_eq!(
        changed,
        first || second,
        "requeue exactly the blocks whose locals changed"
    );
    let after = slots;
    assert!(
        !join_slots(&mut slots, &incoming),
        "a repeated predecessor reaches a fixed point"
    );
    assert_eq!(after, slots, "the fixed point preserves each local");
    #[cfg(kani)]
    {
        kani::cover!(first && second && changed, "both locals change");
        kani::cover!(!first && second && changed, "only the second changes");
        kani::cover!(first && !second && changed, "only the first changes");
        kani::cover!(
            !changed && slots[0] == MaybeInit,
            "an existing conditional obligation survives"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::stub_verified(crate::verify::SlotState::join))]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(not(kani), test)]
fn proof_mir_predecessor_slot_update() {
    #[cfg(kani)]
    check_block(kani::any(), kani::any());
    #[cfg(not(kani))]
    for a in STATES {
        for b in STATES {
            for c in STATES {
                for d in STATES {
                    check_block([a, b], [c, d]);
                }
            }
        }
    }
}
