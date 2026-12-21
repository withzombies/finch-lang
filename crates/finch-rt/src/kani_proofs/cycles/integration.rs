use super::{CycleColor, Ordering, Probe, TaskSuspectList, allocate, connect, ptr};
pub(super) fn check_root(owns_candidate: bool) {
    let mut list = TaskSuspectList::new();
    let mut first = Probe::new();
    let mut second = Probe::new();
    let first_probe = &raw mut first;
    let second_probe = &raw mut second;
    // SAFETY: Each node owns an edge to the other. The harness holds the
    // only external reference. Both probe addresses stay stable.
    unsafe {
        let a = allocate(first_probe, false);
        let b = allocate(second_probe, false);
        let a_claims = 1 + isize::from(owns_candidate);
        let b_claims = 1 + isize::from(!owns_candidate);
        connect(a, b, ptr::null_mut(), a_claims);
        connect(b, a, ptr::null_mut(), b_claims);
        list.record_suspect(a);
        assert!(
            list.collect_once() == 0,
            "a client still owns the entire ring"
        );
        assert!(
            list.is_empty() && !list.is_sweeping(),
            "a surviving graph must leave the candidate list"
        );
        assert!(
            !list.contains(a) && !(*a).is_buffered(),
            "forget the surviving root index and flag"
        );
        assert!(
            (*first_probe).visits == 1 && (*second_probe).visits == 1,
            "trace each member exactly once"
        );
        assert!(
            (*a).cycle_color() == CycleColor::Black && (*b).cycle_color() == CycleColor::Black,
            "propagate reachability from the residual owner"
        );
        assert!(
            (*a).raw_count_word(Ordering::Acquire) == a_claims
                && (*b).raw_count_word(Ordering::Acquire) == b_claims,
            "trial deletion must not consume real references"
        );
        {
            use crate::arc::header::{RcDecStep, rc_dec_step_kernel};
            let root = if owns_candidate { a } else { b };
            assert!(matches!(
                rc_dec_step_kernel(root, true),
                RcDecStep::CheckSuspect
            ));
            list.record_suspect(root);
            assert_eq!(list.flush_all(), 2);
            first.finish();
            second.finish();
        }
    }
}

pub(super) fn check_last(duplicate: bool) {
    let mut list = TaskSuspectList::new();
    let mut watch = Probe::new();
    // SAFETY: All incoming edges are represented by the node's one or two
    // occupied fields. The list has no collecting or mutating competitor.
    unsafe {
        let obj = allocate(&raw mut watch, false);
        let other = if duplicate { obj } else { ptr::null_mut() };
        connect(obj, obj, other, 1 + isize::from(duplicate));
        list.record_suspect(obj);
        let reclaimed = list.flush_all();
        assert!(reclaimed == 1, "each physical self edge cancels a claim");
        assert!(
            list.reclaimed_count() == reclaimed,
            "report the number of white nodes exactly once"
        );
        assert!(list.is_empty() && !list.is_sweeping());
        assert!(
            watch.visits == 1 && watch.destroyed == 1,
            "trace and tear down a dead member once"
        );
        watch.finish();
    }
}

/// Compare real trial deletion with independent reachability from external
/// owners. Enumerate all ways two objects can each contain two optional
/// fields, including duplicate aliases and an edge from dead to live storage.
#[test]
fn collection_agrees_with_external_reachability() {
    use crate::arc::{cycles::record_suspect_current, flush_suspects_current, rt_rc_dec};
    const NONE: usize = 2;

    fn verify(edges: [[usize; 2]; 2], owners: [bool; 2]) -> bool {
        let incoming = |target: usize, active: [bool; 2]| {
            usize::from(owners[target])
                + edges
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| active[*i])
                    .flat_map(|(_, fields)| fields)
                    .filter(|&&child| child == target)
                    .count()
        };
        let counts = [incoming(0, [true, true]), incoming(1, [true, true])];
        if counts.contains(&0) {
            return false; // A zero-count object cannot be an input to a sweep.
        }
        // A path between two different vertices cannot require a third.
        let live = [
            owners[0] || owners[1] && edges[1].contains(&0),
            owners[1] || owners[0] && edges[0].contains(&1),
        ];
        let mut observations = [Probe::new(), Probe::new()];
        let probes = observations.as_mut_ptr();
        // SAFETY: Every source and target has one probe in this frame.
        // Counts are the exact physical edges plus real external roots.
        // After a pass, inspect headers only for independently live nodes.
        unsafe {
            let nodes = [allocate(probes, false), allocate(probes.add(1), false)];
            let reference = |i: usize| if i == NONE { ptr::null_mut() } else { nodes[i] };
            for (i, &node) in nodes.iter().enumerate() {
                let [x, y] = edges[i];
                connect(node, reference(x), reference(y), counts[i] as isize);
                record_suspect_current(node);
            }
            let expected = live.iter().filter(|&&reachable| !reachable).count();
            assert_eq!(flush_suspects_current(), expected, "{edges:?} {owners:?}");
            for (i, &node) in nodes.iter().enumerate() {
                assert_eq!((*probes.add(i)).destroyed, usize::from(!live[i]));
                if live[i] {
                    assert_eq!((*node).strong_count(Ordering::Acquire), incoming(i, live));
                    assert!(!(*node).is_buffered());
                }
            }
            for (i, &node) in nodes.iter().enumerate() {
                if owners[i] {
                    rt_rc_dec(node);
                }
            }
            flush_suspects_current();
        }
        for probe in &mut observations {
            assert_eq!(probe.destroyed, 1);
            probe.finish();
        }
        true
    }

    if cfg!(miri) {
        assert!(verify([[0, 1], [1, 1]], [false, true]));
        assert!(verify([[1, NONE], [0, NONE]], [false, false]));
        assert!(verify([[NONE, NONE], [1, 0]], [true, false]));
        assert!(verify([[1, 1], [0, 0]], [true, false]));
    } else {
        let mut checked = 0;
        for graph in 0..3usize.pow(4) {
            let edges = [[graph % 3, graph / 3 % 3], [graph / 9 % 3, graph / 27]];
            for owners in [[false, false], [true, false], [false, true], [true, true]] {
                checked += usize::from(verify(edges, owners));
            }
        }
        assert_eq!(checked, 261);
    }
}
