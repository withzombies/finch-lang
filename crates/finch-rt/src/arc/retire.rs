//! Tear down an unreachable graph after trial deletion. Both the local
//! collector and the idle-actor collector must run field destructors. A
//! strong-edge visitor alone misses weak slots and non-ARC resources.
//!
//! Keep every allocation alive until *all* field releases finish. An edge
//! into the group consumes its existing claim, an edge out of the group
//! runs ordinary ARC, and no release can re-buffer a member of this group.

use finch_abi::ObjHeader;
use std::sync::atomic::Ordering;

use super::header::{dealloc_raw_storage_only, rt_rc_dec};
use super::weak::invalidate_weak_for;

type Object = *mut ObjHeader;

pub(crate) struct Retired {
    obj: Object,
    edges: Vec<Object>,
}

/// Reserve a teardown claim. A negative count keeps internal releases out
/// of the local suspect list. The magnitude includes the extra claim.
///
/// # Safety
/// The object is unreachable outside the group and has exactly `incoming`
/// internal references plus any temporary collector pin. The caller owns
/// it exclusively and `incoming` is no larger than `MAX_STRONG_COUNT`.
// KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn reserve_teardown(obj: Object, incoming: usize) {
    // SAFETY: The caller owns the live allocation and all of its claims.
    // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
    unsafe {
        (*obj)
            .count
            .store(-((incoming + 1) as isize), Ordering::Release);
    }
}

/// # Safety
/// As for `reserve_teardown`. The collector has excluded weak upgrades and
/// holds every node until all weak targets have been invalidated. The edge
/// list contains one entry per strong field, including duplicate aliases.
// KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn retire(obj: Object, incoming: usize, edges: Vec<Object>) -> Retired {
    // SAFETY: The caller owns the unreachable group during retirement.
    // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
    unsafe {
        reserve_teardown(obj, incoming);
        invalidate_weak_for(obj);
    }
    Retired { obj, edges }
}

/// # Safety
/// The entire group is retired. No collector lock or list borrow may span
/// field teardown, which can trigger user cleanup outside the group.
// KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
pub(crate) unsafe fn release_group(retired: Vec<Retired>) {
    for node in &retired {
        // SAFETY: The teardown claim keeps the static descriptor accessible.
        // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
        let desc = unsafe { (*node.obj).desc() };
        if !desc.flags.is_variable_size()
            && let Some(destroy) = desc.destroy_fields
        {
            // SAFETY: This is the unique call consuming these fields.
            // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
            destroy(unsafe { node.obj.cast::<u8>().add(desc.payload_offset) });
        } else {
            // Variable-size destructors free their own backing storage. Use
            // the captured edges so release and raw deallocation stay separate.
            for &child in &node.edges {
                // SAFETY: Each occurrence is one live strong claim.
                // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
                unsafe { rt_rc_dec(child) };
            }
        }
    }
    for node in retired {
        // SAFETY: No fields remain. The teardown claim must be the last one.
        // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
        let last = unsafe { (*node.obj).count.swap(0, Ordering::AcqRel) };
        if last != -1 {
            eprintln!("finch runtime trap: unbalanced cycle teardown");
            std::process::abort();
        }
        // SAFETY: All internal, external and weak edges are gone.
        // KANI: proof_actor_graph_lifetime proof_arc_cycle_collector_transitions_and_traversability
        unsafe { dealloc_raw_storage_only(node.obj) };
    }
}
