//! Tear down an unreachable graph after trial deletion. Both the local
//! collector and the idle-actor collector must run field destructors. A
//! strong-edge visitor alone misses weak slots and non-ARC resources.
//!
//! Keep every allocation alive until *all* field releases finish. An edge
//! into the group consumes its existing claim, an edge out of the group
//! runs ordinary ARC, and no release can re-buffer a member of this group.

use finch_abi::ObjHeader;
use std::sync::atomic::Ordering;

use super::actors::roots::{self, leave};
use super::header::{dealloc_raw_storage_only, rt_rc_dec};
use super::weak::invalidate_weak_for;
use crate::collections::array::release_unvisited;

type Object = *mut ObjHeader;

pub(crate) struct Retired {
    obj: Object,
    edges: Vec<Object>,
    /// It has left the table of roots, but counts there until it is freed.
    was_root: bool,
}

/// Reserve a teardown claim. A negative count keeps internal releases out
/// of the local suspect list. The magnitude includes the extra claim.
///
/// # Safety
/// The object is unreachable outside the group and has exactly `incoming`
/// internal references plus any claim of the collector. The caller owns
/// it exclusively and `incoming` is no larger than `MAX_STRONG_COUNT`.
// KANI: proof_retire_pin_contract
#[cfg_attr(kani, kani::requires(crate::kani_proofs::retire::owned(obj, incoming)))]
#[cfg_attr(kani, kani::modifies(crate::kani_proofs::retire::counter(obj)))]
#[cfg_attr(kani, kani::ensures(|_| crate::kani_proofs::retire::pinned(obj, incoming)))]
pub(crate) unsafe fn reserve_teardown(obj: Object, incoming: usize) {
    // SAFETY: The caller owns the live allocation and all of its claims.
    // KANI: proof_retire_pin_contract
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
// KANI: proof_retire_group_fields
#[cfg_attr(kani, kani::requires(crate::kani_proofs::retire::owned(obj, incoming)))]
pub(crate) unsafe fn retire(obj: Object, incoming: usize, edges: Vec<Object>) -> Retired {
    // SAFETY: The caller owns the unreachable group during retirement.
    // KANI: proof_retire_group_fields
    let was_root = unsafe {
        // The search made the decision itself, so it needs no report. The bit of
        // a local object has another meaning, and its collector looks after it.
        let was_root =
            (*obj).is_buffered() && (*obj).is_shared(Ordering::Relaxed) && leave(obj).is_some();
        reserve_teardown(obj, incoming);
        invalidate_weak_for(obj);
        was_root
    };
    if was_root {
        roots::still_in_memory(1);
    }
    Retired {
        obj,
        edges,
        was_root,
    }
}

/// # Safety
/// The entire group is retired. No collector lock or list borrow may span
/// field teardown, which can trigger user cleanup outside the group.
// KANI: proof_cycle_last_owner
pub(crate) unsafe fn release_group(retired: Vec<Retired>) {
    for node in &retired {
        // SAFETY: Every group member is still pinned through this pass.
        // KANI: proof_cycle_last_owner
        unsafe { release_fields(node) };
    }
    for node in retired {
        // SAFETY: All members released their fields before any raw free.
        // KANI: proof_cycle_last_owner
        unsafe { reclaim(node) };
    }
}

/// [`release_group`] in steps. The dead group does not change in between, so
/// they can be as far apart as the caller likes, and on different threads.
pub(crate) struct Teardown {
    group: Vec<Retired>,
    /// The next field to release.
    node: usize,
    field: usize,
}

// SAFETY: Only the owner of this can reach the group, and nothing in it
// belongs to a thread.
// KANI: proof_retire_in_steps
unsafe impl Send for Teardown {}

impl Teardown {
    /// # Safety
    /// As for [`release_group`]. Go on with [`Self::step`] to its end, or the
    /// group and what it refers to stay in memory.
    // KANI: proof_retire_in_steps
    pub(crate) unsafe fn new(group: Vec<Retired>) -> Self {
        Self {
            group,
            node: 0,
            field: 0,
        }
    }

    /// Releases this many fields or objects. Returns false at the end.
    pub(crate) fn step(&mut self, room: usize) -> bool {
        for _ in 0..room {
            if let Some(node) = self.group.get(self.node) {
                // SAFETY: Every member is still pinned, and each position
                // comes once.
                // KANI: proof_retire_in_steps
                if unsafe { release_field(node, self.field) } {
                    self.field += 1;
                } else {
                    self.node += 1;
                    self.field = 0;
                }
            } else if let Some(node) = self.group.pop() {
                // SAFETY: All members released their fields before.
                // KANI: proof_retire_in_steps
                unsafe { reclaim(node) };
            } else {
                return false;
            }
        }
        true
    }
}

/// # Safety
/// Every group member is pinned and unreachable. Its weak observers are
/// invalid. This is the unique call consuming this node's strong fields.
// KANI: proof_retire_group_fields
pub(crate) unsafe fn release_fields(node: &Retired) {
    let mut at = 0;
    // SAFETY: Each position is released once, in order, up to the end.
    // KANI: proof_retire_group_fields
    while unsafe { release_field(node, at) } {
        at += 1;
    }
}

/// Releases the field at this position, or all of them if the type can only do
/// that. Returns false after the last one.
///
/// # Safety
/// As for [`release_fields`]. The positions begin at 0 and go up by one until
/// this returns false.
// KANI: proof_retire_group_fields
unsafe fn release_field(node: &Retired, at: usize) -> bool {
    // SAFETY: The teardown claim keeps the static descriptor accessible.
    // KANI: proof_retire_group_fields
    let desc = unsafe { (*node.obj).desc() };
    if !desc.flags.is_variable_size()
        && let Some(destroy) = desc.destroy_fields
    {
        // SAFETY: This is the unique call consuming these fields.
        // KANI: proof_retire_group_fields
        destroy(unsafe { node.obj.cast::<u8>().add(desc.payload_offset) });
        return false;
    }
    // Variable-size destructors free their own backing storage. Use
    // the captured edges so release and raw deallocation stay separate.
    if let Some(&child) = node.edges.get(at) {
        // SAFETY: Each occurrence is one live strong claim.
        // KANI: proof_retire_variable_fields
        unsafe { rt_rc_dec(child) };
        return true;
    }
    // SAFETY: Only the collector can reach this live object.
    // KANI: proof_retire_in_steps, proof_array_release_unvisited
    unsafe { release_unvisited(node.obj) };
    false
}

/// # Safety
/// The entire group's fields are gone. The collector holds the only
/// remaining claim and transfers it to this final storage release.
// KANI: proof_cycle_last_owner
pub(crate) unsafe fn reclaim(node: Retired) {
    // SAFETY: No fields remain. The teardown claim must be the last one.
    // KANI: proof_cycle_last_owner
    let last = unsafe { (*node.obj).count.swap(0, Ordering::AcqRel) };
    if last != -1 {
        eprintln!("finch runtime trap: unbalanced cycle teardown");
        std::process::abort();
    }
    // SAFETY: All internal, external and weak edges are gone.
    // KANI: proof_cycle_last_owner
    unsafe { dealloc_raw_storage_only(node.obj) };
    if node.was_root {
        roots::still_in_memory(-1);
    }
}
