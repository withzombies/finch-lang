//! A reference in a field points from the owner to the stored object.
//! Sharing a fixed counter does not make its two private owners aliases.

use super::{Checker, LocalId, Origin, OwnershipSummary, Roots, State, Ty};
use finch_diagnostics::Span;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Parameter slots survive serialization. A method has a distinct receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum Owner {
    Argument(usize),
    Receiver,
}

impl State {
    fn record_field_owners(&mut self, owners: &Roots, stored: &Roots, at: Span) {
        for &owner in owners {
            // A temporary wrapper such as [node] has no remaining
            // binding after the call. Its elements can still have one.
            if matches!(owner, Origin::Site(..))
                && !self.values.values().any(|roots| roots.contains(&owner))
            {
                continue;
            }
            for &child in stored {
                if child != owner
                    && !matches!(owner, Origin::OneShot(_) | Origin::RepeatCalls(..))
                    && !matches!(child, Origin::OneShot(_) | Origin::RepeatCalls(..))
                {
                    self.held_by.entry((child, owner)).or_insert(at);
                }
            }
        }
    }
}

impl Checker<'_> {
    fn field_owner(&self, id: LocalId) -> Option<Owner> {
        let local = self.local(id)?;
        // The field can belong to a projected element of an aggregate
        // or to the concrete receiver behind a generic parameter.
        if matches!(local.ty, Ty::Fn { .. } | Ty::Opaque { .. })
            || !self.references.carries(&local.ty)
            || self.send(&local.ty)
        {
            return None;
        }
        if local.is_self {
            return Some(Owner::Receiver);
        }
        self.func
            .params
            .iter()
            .position(|p| p.local_id == id)
            .map(Owner::Argument)
    }

    /// A helper can create a fresh object, install it in a caller's
    /// field and return it. Transfer of the owner consumes this alias too.
    pub(super) fn record_result_stores(&mut self, result: &Roots, state: &State) {
        for (&id, roots) in &state.values {
            if roots
                .intersection(result)
                .any(|r| state.published.contains_key(r) && *r != Origin::Input(id))
                && let Some(owner) = self.field_owner(id)
            {
                self.effects.result_stored_in.insert(owner);
            }
        }
    }

    pub(super) fn note_shared_class(&mut self, ty: &Ty, origin: Origin) {
        if matches!(ty, Ty::Class { .. }) && !self.ctx.is_actor(ty) && self.send(ty) {
            self.shared_classes.insert(origin);
        }
    }

    /// Keep all origins for ordinary reads, publication and explicit moves
    /// of shared identities. A private root transfers only its private part.
    pub(super) fn owner_region(&self, ty: &Ty, all: &Roots) -> Roots {
        if matches!(ty, Ty::Class { .. }) && !self.send(ty) {
            let owners: Roots = all.difference(&self.shared_classes).copied().collect();
            if !owners.is_empty() {
                return owners;
            }
        }
        all.clone()
    }

    /// Preserve stores through a private class parameter as a relation.
    /// Inside this body the caller owns that parameter, so the stored
    /// identities still escape here. At a call we can resolve the owner.
    pub(super) fn store_field(
        &mut self,
        owners: &Roots,
        stored: &Roots,
        span: Span,
        state: &mut State,
    ) {
        let mut destinations = Vec::new();
        let mut independent = false;
        for &root in owners {
            match root {
                Origin::Input(id) => {
                    if let Some(owner) = self.field_owner(id) {
                        destinations.push(owner);
                    } else {
                        independent = true;
                    }
                }
                // An invocation limit and a capture describe the contents
                // of a local owner. They do not publish a replacement.
                // Escaped owners still propagate publication via connect.
                Origin::Site(..)
                | Origin::OneShot(_)
                | Origin::RepeatCalls(..)
                | Origin::LocalCapture(..)
                | Origin::LocalRecipe(..) => {}
                Origin::ActorState
                | Origin::Global
                | Origin::Borrow(..)
                | Origin::MutableCell(_) => independent = true,
            }
        }
        if !destinations.is_empty() {
            self.check_callback_escape(stored, span);
            self.check_borrow_escape(stored, span);
            state.record_field_owners(owners, stored, span);
            for &root in stored {
                state.published.entry(root).or_insert(span);
                if let Origin::Input(id) = root {
                    // An explicitly moved Send identity still requires
                    // exclusive access even when stored in a local owner.
                    let private_class = self
                        .local(id)
                        .is_some_and(|l| matches!(l.ty, Ty::Class { .. }) && !self.send(&l.ty));
                    if let Some(effect) = self.effect(id) {
                        effect.stored_in.extend(&destinations);
                        if !private_class {
                            effect.published = true;
                            effect.retained = true;
                        }
                    } else if self.local(id).is_some_and(|l| l.is_self) {
                        independent |= !private_class;
                        self.effects.receiver_stored_in.extend(&destinations);
                    } else {
                        independent = true;
                    }
                }
            }
        }
        if independent {
            self.publish(stored, span, state);
        }
        if destinations.is_empty() {
            self.connect(owners, stored, span, state);
        } else {
            state.connect(owners, stored);
        }
    }

    /// The destination can precede or follow the stored value in the
    /// argument list. Close the writes before applying a -> b -> c.
    pub(super) fn forward_stores(
        &mut self,
        summary: &OwnershipSummary,
        receiver: &Roots,
        actuals: &mut BTreeMap<usize, Roots>,
        result: &mut Roots,
        span: Span,
        state: &mut State,
    ) {
        let mut writes = Vec::new();
        let inputs = summary
            .params
            .iter()
            .enumerate()
            .filter_map(|(i, effect)| actuals.get(&i).map(|value| (value, &effect.stored_in)));
        for (stored, destinations) in inputs.chain([
            (receiver, &summary.receiver_stored_in),
            (&*result, &summary.result_stored_in),
        ]) {
            for destination in destinations {
                let target = match destination {
                    Owner::Argument(i) => actuals.get(i),
                    Owner::Receiver => Some(receiver),
                };
                let owners: Roots = target
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|r| !self.shared_classes.contains(r))
                    .collect();
                if owners.is_empty() {
                    self.publish(stored, span, state);
                } else {
                    writes.push((owners, stored.clone()));
                }
            }
        }
        loop {
            let mut changed = false;
            for i in 0..writes.len() {
                let (owners, stored) = writes[i].clone();
                for (_, roots) in &mut writes {
                    if !owners.is_disjoint(roots) {
                        let before = roots.len();
                        roots.extend(&stored);
                        changed |= roots.len() != before;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for (owners, stored) in &writes {
            for roots in actuals.values_mut().chain([&mut *result]) {
                if !owners.is_disjoint(roots) {
                    roots.extend(stored);
                }
            }
            // The callee kept any shared descendants too. Do not allow
            // a subsequent explicit move of such an identity.
            let shared: Roots = stored.intersection(&self.shared_classes).copied().collect();
            if !shared.is_empty() {
                self.publish(&shared, span, state);
            }
            state.record_field_owners(owners, stored, span);
            self.store_field(owners, stored, span, state);
        }
    }
}
