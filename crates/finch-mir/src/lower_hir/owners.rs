//! Make a variable give up a value that is about to be replaced.
//!
//! In `rows[i] = rows[i].appending(x)` the row still belongs to `rows` when
//! the append runs, and a second claim would force a copy. The caller holds
//! its own claim on the row. Once all user code has finished, it clears the
//! row inside `rows`, applies the update and stores the result.

use finch_diagnostics::Span;

use super::assignment::Target;
use super::fn_lower::FnLowerer;
use super::types::OPT_SOME_TAG;
use crate::ir::{BlockId, LocalId, MirType, Operand, Place, Projection, Rvalue};

/// Storage that holds a value for the last time: an assignment target and
/// the way to the value inside it. For a target that is read and written as
/// a whole, the path starts from the result of the read.
#[derive(Clone)]
pub(super) struct Owner {
    /// The part of the new value that goes to this storage, outermost first.
    part: Vec<usize>,
    target: Target,
    path: Vec<Projection>,
}

/// Mutexes that are locked around the next closure to be created.
#[derive(Clone)]
pub(super) struct Held {
    pub mutexes: Vec<MirType>,
    /// The closure returns the new value and a reply, not just the new value.
    pub replies: bool,
}

impl Owner {
    pub(super) fn new(target: Target) -> Self {
        // A dictionary lookup returns an optional.
        let path = match target {
            Target::Dictionary { .. } => vec![Projection::VariantPayload {
                tag: OPT_SOME_TAG,
                field: 0,
            }],
            _ => Vec::new(),
        };
        Self {
            part: Vec::new(),
            target,
            path,
        }
    }

    /// Storage under a lock that `part` of the result of a closure replaces.
    pub(super) fn of_result(part: Vec<usize>, place: Place) -> Self {
        Self {
            part,
            ..Self::new(Target::Store(place))
        }
    }

    /// The storage for part `index` of the new value, reached by `step`.
    pub(super) fn part(&self, index: usize, step: Projection) -> Option<Self> {
        let mut part = self.clone();
        if part.part.is_empty() {
            part.path.push(step);
        } else if part.part.remove(0) != index {
            return None;
        }
        Some(part)
    }

    /// The place to clear, unless the target has to be read first.
    pub(super) fn place(&self) -> Option<Place> {
        match &self.target {
            Target::Store(place)
                if !place
                    .projections
                    .iter()
                    .any(|step| matches!(step, Projection::Index(_))) =>
            {
                Some(extend(place.clone(), &self.path))
            }
            _ => None,
        }
    }
}

pub(super) fn extend(mut place: Place, path: &[Projection]) -> Place {
    place.projections.extend_from_slice(path);
    place
}

impl FnLowerer<'_, '_> {
    /// Clear the part of `owner` that holds the same buffer as `held`.
    ///
    /// Evaluating the update may have stored another value there, so compare
    /// the buffers first. The claim in `held` keeps this one alive, and any
    /// other claim still forces an ordinary copy. Nothing between this and
    /// the final store can run user code or leave the function, so nobody
    /// sees the empty value.
    pub(super) fn give_up(&mut self, owner: &Owner, held: LocalId, span: Span) {
        let next = self.b.new_block();
        if let Some(place) = owner.place() {
            self.clear_if_held(&place, held, next, span);
            self.b.goto(next, span);
            self.b.switch_to_block(next);
            return;
        }
        let Some(found) = self.read_target(&owner.target, span) else {
            return;
        };
        let other = self.b.new_block();
        let part = extend(Place::local(found), &owner.path);
        self.clear_if_held(&part, held, other, span);
        let value = match owner.target {
            Target::Dictionary { .. } => {
                let whole = Place::local(found).variant_payload(OPT_SOME_TAG, 0);
                match self.ctx.module.place_ty(self.b.func(), &whole) {
                    Some(ty) => self.take_payload(found, OPT_SOME_TAG, ty, span),
                    None => {
                        self.emit_internal_error("missing type of dictionary value", span);
                        return;
                    }
                }
            }
            _ => Operand::move_local(found),
        };
        self.store_target(owner.target.clone(), value, span);
        self.b.goto(next, span);
        self.b.switch_to_block(other);
        self.b.storage_dead(found, span);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
    }

    /// Continue after clearing `place`, or at `other` if it holds anything
    /// but `held`. An enum case on the way may not be the active one.
    fn clear_if_held(&mut self, place: &Place, held: LocalId, other: BlockId, span: Span) {
        for (index, step) in place.projections.iter().enumerate() {
            if let Projection::VariantPayload { tag, .. } = *step {
                let whole = Place {
                    local: place.local,
                    projections: place.projections[..index].to_vec(),
                };
                let active = self.b.tag(whole, span);
                self.branch_or(active, tag.into(), other, span);
            }
        }
        let same = self.b.new_temp(MirType::Bool, None, span);
        let test = Rvalue::SameBuffer(place.clone(), Place::local(held));
        self.b.assign(same, test, span);
        self.branch_or(same, 1, other, span);
        self.clear_buffer(place, held, span);
    }

    fn branch_or(&mut self, value: LocalId, wanted: i128, other: BlockId, span: Span) {
        let matching = self.b.new_block();
        let value = Operand::move_local(value);
        self.b
            .switch_int(value, vec![(wanted, matching)], other, span);
        self.b.switch_to_block(matching);
    }

    /// Leave an empty value of the same type as `held` in `place`.
    pub(super) fn clear_buffer(&mut self, place: &Place, held: LocalId, span: Span) {
        let ty = self.b.func().locals[held.index()].ty.clone();
        self.b.set(place.clone(), Operand::empty(ty), span);
    }
}
