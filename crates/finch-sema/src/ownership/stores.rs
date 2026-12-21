//! A reference in a field points from the owner to the stored object.
//! Sharing a fixed counter does not make its two private owners aliases.

use super::{Checker, Origin, OwnershipSummary, Roots, State, Ty};
use finch_diagnostics::Span;
use std::collections::BTreeMap;

impl Checker<'_> {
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
                    if let Some(i) = self.func.params.iter().position(|p| p.local_id == id)
                        && let Some(local) = self.local(id)
                        && matches!(local.ty, Ty::Class { .. })
                        && !self.send(&local.ty)
                    {
                        destinations.push(i);
                    } else {
                        independent = true;
                    }
                }
                // An invocation limit and a capture describe the contents
                // of a local owner. They do not publish a replacement.
                // Escaped owners still propagate publication via connect.
                Origin::Site(..)
                | Origin::OneShot(_)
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
            state.retain(stored, span);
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

    /// Arguments can arrive in any label order. Close the possible writes
    /// before applying them so a -> b -> c survives a reversed parameter list.
    pub(super) fn forward_stores(
        &mut self,
        summary: &OwnershipSummary,
        actuals: &mut BTreeMap<usize, Roots>,
        result: &mut Roots,
        span: Span,
        state: &mut State,
    ) {
        let mut writes = Vec::new();
        for (i, effect) in summary.params.iter().enumerate() {
            if effect.stored_in.is_empty() || !actuals.contains_key(&i) {
                continue;
            }
            for destination in &effect.stored_in {
                let Some(target) = actuals.get(destination) else {
                    self.publish(&actuals[&i], span, state);
                    continue;
                };
                let owners: Roots = target.difference(&self.shared_classes).copied().collect();
                if owners.is_empty() {
                    self.publish(&actuals[&i], span, state);
                    continue;
                }
                writes.push((owners, i));
            }
        }
        loop {
            let mut changed = false;
            for (owners, i) in &writes {
                let stored = actuals[i].clone();
                for roots in actuals.values_mut() {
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
        for (owners, i) in writes {
            let stored = &actuals[&i];
            if !owners.is_disjoint(result) {
                result.extend(stored);
            }
            // The callee kept any shared descendants too. Do not allow
            // a subsequent explicit move of such an identity.
            let shared: Roots = stored.intersection(&self.shared_classes).copied().collect();
            if !shared.is_empty() {
                self.publish(&shared, span, state);
            }
            self.store_field(&owners, stored, span, state);
        }
    }
}
