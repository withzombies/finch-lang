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

    /// The place to clear, or the storage around an element or an entry.
    pub(super) fn storage(&self) -> Option<Place> {
        self.place().or_else(|| match &self.target {
            Target::Store(around)
            | Target::Dictionary {
                container: around, ..
            } => Some(around.before_element()),
            _ => None,
        })
    }
}

pub(super) fn extend(mut place: Place, path: &[Projection]) -> Place {
    place.projections.extend_from_slice(path);
    place
}

/// A collection inside a value, and a local or a part of one that holds it too.
pub(super) struct Shared {
    /// The way to it from the value.
    pub inside: Vec<Projection>,
    pub held: Place,
}

impl FnLowerer<'_, '_> {
    /// Clear the value of `owner` if `held` has the same buffer.
    pub(super) fn give_up(&mut self, owner: &Owner, held: LocalId, span: Span) {
        let whole = Shared {
            inside: Vec::new(),
            held: Place::local(held),
        };
        self.give_up_parts(owner, &[whole], span);
    }

    /// Clear each part of `owner` that holds the same buffer as somebody else.
    ///
    /// Evaluating the update may have stored another value there, so compare
    /// the buffers first. The other claim keeps this one alive, and any
    /// third claim still forces an ordinary copy. Until the final store nobody
    /// may read the empty value. A native update can run a key callback
    /// only if it cannot see that value. For other calls see [`super::handed`].
    pub(super) fn give_up_parts(&mut self, owner: &Owner, parts: &[Shared], span: Span) {
        if let Some(place) = owner.place() {
            self.clear_shared(&place, parts, span);
            return;
        }
        let Some(found) = self.read_target(&owner.target, span) else {
            return;
        };
        let part = extend(Place::local(found), &owner.path);
        let mut absent = None;
        let value = match owner.target {
            // Evaluating the update may have removed the entry.
            Target::Dictionary { .. } => {
                let whole = Place::local(found).variant_payload(OPT_SOME_TAG, 0);
                let Some(ty) = self.ctx.module.place_ty(self.b.func(), &whole) else {
                    self.emit_internal_error("missing type of dictionary value", span);
                    return;
                };
                let (gone, next) = (self.b.new_block(), self.b.new_block());
                absent = Some(next);
                let tag = self.b.tag(Place::local(found), span);
                self.branch_or(tag, OPT_SOME_TAG.into(), gone, span);
                let present = self.b.current_block();
                self.b.switch_to_block(gone);
                self.b.storage_dead(found, span);
                self.b.goto(next, span);
                self.b.switch_to_block(present);
                self.clear_shared(&part, parts, span);
                self.take_payload(found, OPT_SOME_TAG, ty, span)
            }
            _ => {
                self.clear_shared(&part, parts, span);
                Operand::move_local(found)
            }
        };
        self.store_target(owner.target.clone(), value, span);
        if let Some(next) = absent {
            self.b.goto(next, span);
            self.b.switch_to_block(next);
        }
    }

    fn clear_shared(&mut self, whole: &Place, parts: &[Shared], span: Span) {
        for part in parts {
            let other = self.b.new_block();
            let place = extend(whole.clone(), &part.inside);
            self.clear_if_held(&place, &part.held, other, span);
            self.b.goto(other, span);
            self.b.switch_to_block(other);
        }
    }

    /// Continue after clearing `place`, or at `other` if it holds anything
    /// but `held`. An enum case on the way may not be the active one.
    fn clear_if_held(&mut self, place: &Place, held: &Place, other: BlockId, span: Span) {
        for (whole, index) in [place, held]
            .into_iter()
            .flat_map(|place| (0..place.projections.len()).map(move |index| (place, index)))
        {
            if let Projection::VariantPayload { tag, .. } = whole.projections[index] {
                let around = Place {
                    local: whole.local,
                    projections: whole.projections[..index].to_vec(),
                };
                let active = self.b.tag(around, span);
                self.branch_or(active, tag.into(), other, span);
            }
        }
        let same = self.b.new_temp(MirType::Bool, None, span);
        let test = Rvalue::SameBuffer(place.clone(), held.clone());
        self.b.assign(same, test, span);
        self.branch_or(same, 1, other, span);
        if let Some(ty) = self.ctx.module.place_ty(self.b.func(), held) {
            self.b.set(place.clone(), Operand::empty(ty), span);
        }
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
