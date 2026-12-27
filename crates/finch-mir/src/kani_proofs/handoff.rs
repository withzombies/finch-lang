//! Inspect the actual operations sent to the publication block, independent
//! of the counters returned by the pass.
use super::any_bool;
use crate::ir::LocalId;
use crate::passes::handoff::{Barrier, Outgoing, Promotion, emit_barriers};

/// A copied payload and a transferred graph can share a single call site.
/// The second payload, its drain dependency, or a cyclic previous owner may
/// be the only reason to drain. The owner may have a conditional drop flag.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_handoff_barrier_order() {
    let (owner, cyclic, flagged) = (any_bool(), any_bool(), any_bool());
    let (payload_cycle, relies, leaves) = (any_bool(), any_bool(), any_bool());
    let alias = LocalId::new(1);
    let flag = LocalId::new(2);
    let shared = LocalId::new(3);
    let moved = LocalId::new(4);
    let claims = [
        Outgoing {
            local: shared,
            reaches_cycle: false,
            relies_on_drain: false,
            promotion: Some(Promotion::Whole),
        },
        Outgoing {
            local: moved,
            reaches_cycle: payload_cycle,
            relies_on_drain: relies,
            promotion: leaves.then_some(Promotion::Leaves),
        },
    ];
    let aliases = [(alias, cyclic)];
    let mut released = false;
    let mut dead = false;
    let mut cleared = false;
    let mut drained = false;
    let mut whole = false;
    let mut descendants = false;
    let mut ordered = true;
    let flags = [flag].into_iter().take(usize::from(flagged));
    emit_barriers(
        &aliases[..usize::from(owner)],
        flags,
        &claims,
        |barrier| match barrier {
            Barrier::Release(local, route) => {
                assert!(
                    !released && local == alias && route == cyclic,
                    "retired owner needs exactly one release on its own ARC route"
                );
                ordered &= !dead && !drained && !whole && !descendants;
                released = true;
            }
            Barrier::End(id) => {
                assert!(
                    !dead && id == alias,
                    "only the released alias should become dead"
                );
                ordered &= released && !drained && !whole && !descendants;
                dead = true;
            }
            Barrier::Disarm(id) => {
                assert!(
                    !cleared && id == flag,
                    "retired alias cleanup must clear its own drop flag"
                );
                ordered &= dead && !drained && !whole && !descendants;
                cleared = true;
            }
            Barrier::Drain => {
                assert!(
                    !drained,
                    "one drain suffices for the entire publication site"
                );
                ordered &= !whole && !descendants;
                drained = true;
            }
            Barrier::Promote(local, Promotion::Whole) => {
                assert!(
                    !whole && local == shared,
                    "only the shared copy may publish its whole root"
                );
                whole = true;
            }
            Barrier::Promote(local, Promotion::Leaves) => {
                assert!(
                    !descendants && local == moved,
                    "only the exclusive graph may publish its leaves"
                );
                descendants = true;
            }
        },
    );
    assert!(
        ordered,
        "release aliases and clear cleanup flags before draining and promoting"
    );
    assert!(
        released == owner && dead == owner,
        "retire every sender alias before handoff"
    );
    assert!(
        cleared == (owner && flagged),
        "clear drop flags only on the retiring path"
    );
    assert!(
        drained == (owner && cyclic || payload_cycle || relies),
        "drain on a cyclic alias, a cyclic payload or a prior drain obligation"
    );
    assert!(
        whole && descendants == leaves,
        "emit the required root and leaf promotions"
    );
    #[cfg(kani)]
    {
        kani::cover!(owner && cyclic && flagged && !payload_cycle && !relies && drained && cleared);
        kani::cover!(!owner && !payload_cycle && relies && drained);
        kani::cover!(!owner && payload_cycle && !relies && drained);
        kani::cover!(owner && !cyclic && !drained && whole && descendants);
        kani::cover!(!owner && !drained && whole && !descendants);
        kani::cover!(owner && cyclic && payload_cycle && relies && drained && descendants);
    }
}

/// Concrete runtime symbols and argument positions matter. Service startup
/// takes a scope *and* a client before its retained factory. A spawn takes
/// ownership of its private callback and can transfer a thunk's captures.
#[cfg_attr(kani, kani::proof)]
// Include the byte comparisons in the three runtime symbol names.
#[cfg_attr(kani, kani::unwind(20))]
pub(super) fn proof_handoff_promotion_modes() {
    use super::any_range_usize;
    use crate::ir::{
        HandoffArg,
        HandoffMode::{ShareCopy, Transfer},
        MirCallee,
    };
    use crate::passes::handoff::promotion_for;
    use Promotion::{Leaves, Whole};
    use finch_abi::symbols::{RT_SCOPE_SPAWN, RT_SERVICE_CALL, RT_SERVICE_SERVE};

    let scenario = any_range_usize(0, 7);
    let (symbol, index, mode, arc, children, expected) = match scenario {
        0 => (RT_SERVICE_SERVE, 2, Transfer, true, true, Some(Whole)),
        1 => (RT_SERVICE_CALL, 1, Transfer, true, true, Some(Whole)),
        2 => (RT_SCOPE_SPAWN, 1, Transfer, true, true, Some(Leaves)),
        3 => (RT_SCOPE_SPAWN, 1, ShareCopy, true, true, Some(Whole)),
        4 => (RT_SCOPE_SPAWN, 2, Transfer, true, true, Some(Leaves)),
        // A capture without shareable leaves, and one without a count.
        5 => (RT_SCOPE_SPAWN, 2, Transfer, true, false, None),
        6 => (RT_SCOPE_SPAWN, 2, ShareCopy, true, false, Some(Whole)),
        _ => (RT_SCOPE_SPAWN, 2, ShareCopy, false, false, None),
    };
    let arg = HandoffArg {
        arg_index: index,
        mode,
        aliases: Vec::new(),
        relies_on_drain: false,
    };
    let role = MirCallee::runtime(symbol).publication();
    assert!(
        role.is_some_and(|p| p.contains(index)),
        "payload position must match the runtime symbol"
    );
    let actual = promotion_for(role, &arg, || arc, || children);
    assert!(
        actual == expected,
        "the runtime must receive precisely the root or leaf publication it owns"
    );
    #[cfg(kani)]
    {
        kani::cover!(scenario == 0 && actual == Some(Whole));
        kani::cover!(scenario == 1 && actual == Some(Whole));
        kani::cover!(scenario == 2 && actual == Some(Leaves));
        kani::cover!(scenario == 3 && actual == Some(Whole));
        kani::cover!(scenario == 4 && actual == Some(Leaves));
        kani::cover!(scenario == 5 && actual.is_none());
        kani::cover!(scenario == 6 && actual == Some(Whole));
        kani::cover!(scenario == 7 && actual.is_none());
    }
}

/// Inspect the ARC state used for all three call exits. A path bypassing
/// the call can still need a cleanup flag after the paths meet.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
pub(super) fn proof_handoff_sender_state() {
    use crate::ir::{
        HandoffArg, HandoffMeta,
        HandoffMode::{ShareCopy, Transfer},
    };
    use crate::passes::arc_elaborate::{
        InitState::{Init, MaybeInit, Uninit},
        retire_handoff_aliases,
    };
    let (present, move_first, move_second) = (any_bool(), any_bool(), any_bool());
    let second = super::any_range_usize(1, 3);
    let site = HandoffMeta {
        args: vec![
            HandoffArg {
                arg_index: 2,
                mode: if move_first { Transfer } else { ShareCopy },
                aliases: vec![LocalId::new(1)],
                relies_on_drain: false,
            },
            HandoffArg {
                arg_index: 3,
                mode: if move_second { Transfer } else { ShareCopy },
                aliases: vec![LocalId::new(second as u32)],
                relies_on_drain: false,
            },
        ],
    };
    let mut state = [Init, Init, Init];
    retire_handoff_aliases(&mut state, present.then_some(&site));
    let a = present && (move_first || (move_second && second == 1));
    let b = present && move_second && second == 2;
    assert!(
        state[0] == Init
            && state[1] == if a { Uninit } else { Init }
            && state[2] == if b { Uninit } else { Init },
        "ARC must retire exactly the in-range aliases of transferred arguments"
    );
    let merged = state[1].join(Init);
    assert!(
        merged == if a { MaybeInit } else { Init },
        "a bypass path must keep conditional cleanup for the unsent claim"
    );
    #[cfg(kani)]
    {
        kani::cover!(!present && move_first && move_second && state[1] == Init);
        kani::cover!(present && move_first && move_second && second == 1 && merged == MaybeInit);
        kani::cover!(present && !move_first && move_second && second == 1 && merged == MaybeInit);
        kani::cover!(present && !move_first && move_second && second == 2 && state[2] == Uninit);
        kani::cover!(present && move_first && move_second && second == 2 && state[2] == Uninit);
        kani::cover!(present && !move_first && move_second && second == 3 && state[2] == Init);
    }
}

/// One payload has a stale promotion before the drain. Two receive the
/// correct operation in the final group. One incorrectly receives both.
#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(7))]
pub(super) fn proof_handoff_verifier_suffix() {
    use crate::Place;
    use crate::verify::valid_promotion;
    use Promotion::{Leaves, Whole};
    let a = Place::local(LocalId::new(1));
    let b = Place::local(LocalId::new(2)).field(0);
    let c = Place::local(LocalId::new(2)).field(1);
    let d = Place::local(LocalId::new(4));
    let ops = [
        Some((&a, Whole)),
        None,
        Some((&b, Leaves)),
        Some((&c, Whole)),
        Some((&d, Leaves)),
        Some((&d, Whole)),
    ];
    let case = super::any_range_usize(0, 9);
    let (target, mode, expected) = match case {
        0 => (&a, Some(Whole), false),
        1 => (&a, Some(Leaves), false),
        2 => (&b, Some(Leaves), true),
        3 => (&b, Some(Whole), false),
        4 => (&c, Some(Whole), true),
        5 => (&c, Some(Leaves), false),
        6 => (&d, Some(Whole), false),
        7 => (&d, Some(Leaves), false),
        8 => (&a, None, true),
        _ => (&b, None, false),
    };
    let accepted = valid_promotion(ops.into_iter().rev(), Some(target), mode);
    assert!(
        accepted == expected,
        "a handoff needs the correct promotion of its slot in the final group"
    );
    #[cfg(kani)]
    {
        kani::cover!(case == 0 && !accepted);
        kani::cover!(case == 1 && !accepted);
        kani::cover!(case == 2 && accepted);
        kani::cover!(case == 3 && !accepted);
        kani::cover!(case == 4 && accepted);
        kani::cover!(case == 5 && !accepted);
        kani::cover!(case == 6 && !accepted);
        kani::cover!(case == 7 && !accepted);
        kani::cover!(case == 8 && accepted);
        kani::cover!(case == 9 && !accepted);
    }
}
