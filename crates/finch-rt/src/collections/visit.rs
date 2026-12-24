//! Visits the strong fields of an object in pieces. The search for unreachable
//! actors must not stop for as long as a large array takes.

use core::ops::Range;

use finch_abi::{BufferHeader, TypeDesc, VisitCallbackFn};

use super::storage::{Storage, for_descriptor};
use super::{array, dict, set, table};

/// Visits the elements of an array or the buckets of a table in `range`.
/// Returns where to go on, or `None` at the end. Any other object is visited
/// at once, because the program text bounds the number of its fields.
///
/// # Safety
/// `payload` belongs to a live object with the descriptor `desc`. Nobody
/// changes its fields during the call. `visit` accepts `ctx`.
// KANI: proof_visit_in_pieces, proof_dict_visit_in_pieces
pub(crate) unsafe fn visit_some(
    desc: &TypeDesc,
    payload: *mut u8,
    range: Range<usize>,
    visit: VisitCallbackFn,
    ctx: *mut u8,
) -> Option<usize> {
    let end = range.end;
    let buffer = payload.cast::<BufferHeader>();
    // SAFETY: The descriptor names the layout of this live object. A
    // collection has no payload offset, so its payload is the buffer.
    // KANI: proof_visit_in_pieces, proof_dict_visit_in_pieces
    let len = unsafe {
        match for_descriptor(desc) {
            Some(Storage::Array) => array::visit_range(buffer, range, visit, ctx),
            Some(Storage::Dictionary) => {
                table::visit_range::<dict::DictOps>(buffer, range, visit, ctx)
            }
            Some(Storage::Set) => table::visit_range::<set::SetOps>(buffer, range, visit, ctx),
            _ => {
                visit_whole(desc, payload, visit, ctx);
                0
            }
        }
    };
    (end < len).then_some(end)
}

/// Its own function, so that a proof about collections does not reach every
/// visitor of the program.
///
/// # Safety
/// As for [`visit_some`].
// KANI: proof_actor_edges_alias_accounting
pub(crate) unsafe fn visit_whole(
    desc: &TypeDesc,
    payload: *mut u8,
    visit: VisitCallbackFn,
    ctx: *mut u8,
) {
    if let Some(all) = desc.visit_strong {
        all(payload, visit, ctx);
    }
}
