//! One call can discover a new move obligation while another supplies an
//! alternate site for the same parameter. A fixed point needs both stable
//! diagnostic locations and an exact indication of when to revisit callers.
use super::{InputEffect, MaxInvocations, OwnershipSummary, Span, merge_requirement};
use finch_diagnostics::FileId;

pub(super) fn valid(
    before: Option<Span>,
    incoming: Option<Span>,
    after: Option<Span>,
    grew: bool,
) -> bool {
    let mandatory = before.is_some() || incoming.is_some();
    let witness = match before {
        Some(first) => after == Some(first),
        None => after == incoming,
    };
    witness && after.is_some() == mandatory && grew == (before != after)
}

fn check_requirement(before: Option<Span>, incoming: Option<Span>) {
    let mut after = before;
    let grew = merge_requirement(&mut after, incoming);
    assert!(
        valid(before, incoming, after, grew),
        "keep the first move site and report only a new requirement"
    );
    #[cfg(kani)]
    {
        kani::cover!(before.is_none() && after.is_none(), "ordinary borrow");
        kani::cover!(before.is_none() && grew, "first transfer");
        kani::cover!(
            before.is_some() && incoming.is_none(),
            "a borrow follows a transfer"
        );
        kani::cover!(
            before.is_some() && before == incoming,
            "repeat transfer site"
        );
        kani::cover!(
            matches!((before, incoming), (Some(a), Some(b)) if a.file == b.file && b.start < a.start),
            "later inference finds an earlier source location"
        );
    }
}

#[cfg(kani)]
fn site() -> Option<Span> {
    let (a, b): (u32, u32) = kani::any();
    let file = FileId::new(kani::any());
    kani::any::<bool>().then_some(Span::from_offsets(file, a.min(b), a.max(b)))
}

#[cfg_attr(kani, kani::proof_for_contract(crate::ownership::merge_requirement))]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(not(kani), test)]
fn proof_forwarded_move_contract() {
    #[cfg(kani)]
    check_requirement(site(), site());
    #[cfg(not(kani))]
    {
        let witnesses = [
            None,
            Some(Span::DUMMY),
            Some(Span::from_offsets(FileId::new(1), 40, 44)),
            Some(Span::from_offsets(FileId::new(1), 10, 14)),
            Some(Span::from_offsets(FileId::new(2), 10, 14)),
        ];
        for old in witnesses {
            for incoming in witnesses {
                check_requirement(old, incoming);
            }
        }
    }
}

fn input(required: Option<Span>) -> InputEffect {
    InputEffect {
        required,
        invocations: MaxInvocations::Zero,
        ..InputEffect::default()
    }
}

/// Two independent input positions, distinct sites and an unrelated return
/// effect. Pass stack arrays to the exact parameter join used by inference.
/// The solver avoids the unrelated maps and allocator. Native tests check
/// the whole summary too, including propagation of the worklist signal.
fn check_merge([a, b]: [bool; 2], [x, y]: [bool; 2], returns: bool) {
    let file = FileId::new(1);
    let first = Span::from_offsets(file, 90, 95);
    let second = Span::from_offsets(file, 80, 85);
    let next_first = Span::from_offsets(file, 10, 15);
    let next_second = Span::from_offsets(file, 20, 25);
    let mut current = [input(a.then_some(first)), input(b.then_some(second))];
    let mut more = [
        input(x.then_some(next_first)),
        input(y.then_some(next_second)),
    ];
    more[0].returned = returns;

    #[cfg(not(kani))]
    let mut full = OwnershipSummary {
        params: current.to_vec(),
        ..OwnershipSummary::default()
    };

    let changed = OwnershipSummary::merge_params(&mut current, &more);
    let required = OwnershipSummary::requires_move(&current);
    assert!(
        changed == ((!a && x) || (!b && y) || returns),
        "reschedule callers exactly when a new fact appears"
    );
    assert!(
        current[0].required
            == if a {
                Some(first)
            } else {
                x.then_some(next_first)
            }
            && current[1].required
                == if b {
                    Some(second)
                } else {
                    y.then_some(next_second)
                },
        "each input keeps its own first move witness"
    );
    assert!(
        current[0].returned == returns && !current[1].returned,
        "a forwarded move must preserve unrelated alias facts"
    );
    assert!(
        required == (a || b || x || y),
        "a function value cannot hide a move in either input"
    );
    #[cfg(not(kani))]
    {
        let incoming = OwnershipSummary {
            params: more.to_vec(),
            ..OwnershipSummary::default()
        };
        assert_eq!(full.merge(&incoming), changed);
        assert_eq!(full.params, current);
        assert!(!full.merge(&incoming));
    }
    assert!(
        !OwnershipSummary::merge_params(&mut current, &more),
        "the next inference pass stabilizes"
    );
    #[cfg(kani)]
    {
        kani::cover!(!changed && !required, "two borrowed inputs");
        kani::cover!(
            changed && !a && !b && !x && y && !returns,
            "second input alone grows"
        );
        kani::cover!(
            changed && !a && b && x && !y && !returns,
            "first input added to second"
        );
        kani::cover!(
            !changed && a && x && !b && !y,
            "same obligation with a different witness"
        );
        kani::cover!(
            changed && !required,
            "returning an alias alone schedules callers"
        );
        kani::cover!(
            !a && x && returns && changed,
            "alias and move discovered together"
        );
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(not(kani), test)]
fn proof_forwarded_moves() {
    #[cfg(kani)]
    check_merge(kani::any(), kani::any(), kani::any());
    #[cfg(not(kani))]
    {
        let inputs = [[false, false], [true, false], [false, true], [true, true]];
        for old in inputs {
            for incoming in inputs {
                check_merge(old, incoming, false);
                check_merge(old, incoming, true);
            }
        }
    }
}
