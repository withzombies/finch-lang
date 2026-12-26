//! Resolve assignment targets before evaluating the right-hand side. A class
//! receiver and each index are values to save. A path through a struct or
//! array is storage to revisit, since the RHS can update a sibling field.

use finch_diagnostics::Span;
use finch_sema::hir::{AssignOp, BinaryOp, HirAssignTarget};
use finch_sema::updates::{Operands, UpdateKind, additions};
use finch_sema::{HirExpr, HirExprKind, Ty};

use super::branches::Use;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::owners::{Owner, extend};
use super::rebuild::{Pending, Retired};
use super::types::OPT_SOME_TAG;
use crate::ir::{LocalId, MirType, Operand, Place, Projection, Rvalue, StatementKind};

#[derive(Clone)]
pub(super) enum Target {
    FreshCell(finch_sema::LocalId),
    Store(Place),
    Weak(Place),
    Dictionary { container: Place, key: LocalId },
    Tuple(Vec<Target>),
    Discard,
}

/// Where an assignment puts its value.
#[derive(Clone, Copy)]
pub(super) struct Store<'t> {
    pub target: &'t HirAssignTarget,
    pub place: &'t Target,
    pub span: Span,
}

/// MIR array operations read or replace a whole element. For `a[i][j]`
/// the inner store changes a temporary row. Install the updated row in
/// `a[i]` afterwards, proceeding from the innermost array to the root.
struct Access {
    place: Place,
    parents: Vec<(Place, LocalId)>,
}

impl FnLowerer<'_, '_> {
    pub(super) fn lower_assign_stmt(
        &mut self,
        target: &HirAssignTarget,
        op: AssignOp,
        value: &HirExpr,
        span: Span,
    ) {
        // A class-field projection may also refer to a capture box. Track
        // only the receiver snapshots this assignment actually owns.
        let mut receivers = Vec::new();
        let Some(place) = self.prepare_target(target, span, &mut receivers) else {
            return;
        };
        let store = Store {
            target,
            place: &place,
            span,
        };
        if let Some(binary) = op.binary().filter(|binary| binary.is_lazy()) {
            self.replace_if_needed(binary, store, value);
        } else if let Some(binary) = op.binary() {
            let mut retired = Retired::default();
            let Some(new) = self.lower_compound(binary, &place, value, &mut retired, span) else {
                return;
            };
            self.store_target(place.clone(), new, span);
            self.release_retired(retired, span);
        } else {
            self.replace(store, value);
        }
        if !self.is_live() {
            return;
        }
        // Keep every destination alive through tuple stores and
        // writeback, even if the RHS replaced the original reference.
        for receiver in receivers.into_iter().rev() {
            self.b.storage_dead(receiver, span);
        }
    }

    /// `??=`, `&&=` and `||=`. The old value decides whether `value` is
    /// evaluated and stored at all. It ends before that, so an update in
    /// `value` finds a single owner.
    fn replace_if_needed(&mut self, op: BinaryOp, store: Store<'_>, value: &HirExpr) {
        let span = store.span;
        let Some(old) = self.read_target(store.place, span) else {
            return;
        };
        let (needed, done) = if op == BinaryOp::Coalesce {
            let tag = self.b.tag(old, span);
            self.release_assignment_snapshot(old, span);
            let needed = self.b.new_block();
            let done = self.b.new_block();
            let some = vec![(i128::from(OPT_SOME_TAG), done)];
            self.b
                .switch_int(Operand::move_local(tag), some, needed, span);
            (needed, done)
        } else {
            let (yes, no) = self.b.fork(old, span);
            if op == BinaryOp::And {
                (yes, no)
            } else {
                (no, yes)
            }
        };
        let built = self.self_is_built();
        self.b.switch_to_block(needed);
        self.replace(store, value);
        if self.is_live() {
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        self.set_self_built(built);
    }

    /// Evaluate a new value and store it.
    pub(super) fn replace(&mut self, store: Store<'_>, value: &HirExpr) {
        if self.stores_in_branches(store.place, value) {
            self.lower_branches(value, Use::Store(store));
            return;
        }
        let mut retired = Retired::default();
        let new = self.lower_replacement(store.target, store.place, value, &mut retired);
        if let Some(new) = new {
            self.store_target(store.place.clone(), new, store.span);
            self.release_retired(retired, store.span);
        }
    }

    fn lower_compound(
        &mut self,
        op: BinaryOp,
        target: &Target,
        value: &HirExpr,
        retired: &mut Retired,
        span: Span,
    ) -> Option<Operand> {
        let Target::Store(place) = target else {
            self.emit_internal_error("invalid compound assignment target", span);
            return None;
        };
        let owned = !place.is_local();
        let old = if owned {
            Operand::move_local(self.read_target(target, span)?)
        } else {
            Operand::Copy(place.clone())
        };
        if op == BinaryOp::Add && self.resolve_ty(&value.ty) == Ty::String {
            let more = Operands::Values(std::slice::from_ref(value));
            let (old, args) = self.save_update_inputs(old, MirType::String, &more, span)?;
            // The last use of a plain local already moves its value.
            let owners = owned.then(|| Owner::new(target.clone()));
            let join = Pending::update(UpdateKind::StringJoin, old, args, span);
            let joined = self.finish_rebuild(join, owners.as_slice(), retired);
            return Some(Operand::move_local(joined));
        }
        let ty = self.lower_ty(&value.ty);
        if op == BinaryOp::Add && matches!(self.resolve_ty(&value.ty), Ty::Array(_)) {
            // Every operand can still read the old array, so evaluate all of
            // them before the first update.
            let old = self.save_operand(old, ty, span);
            let mut steps = Vec::new();
            for (kind, more) in additions(value) {
                steps.push((kind, self.save_expr(more)?));
            }
            let join = Pending::updates(old, steps, span);
            // A local with class instances keeps its value until its scope
            // ends, so it gives up the storage like any other place.
            let owners = [Owner::new(target.clone())];
            let joined = self.finish_rebuild(join, &owners, retired);
            return Some(Operand::move_local(joined));
        }
        let old = self.save_operand(old, ty, span);
        let new = self.lower_expr(value);
        self.is_live().then(|| {
            self.lower_eager_binary(
                op,
                (Operand::move_local(old), span),
                (new, value.span),
                &value.ty,
                &value.ty,
                span,
            )
        })
    }

    pub(super) fn release_assignment_snapshot(&mut self, local: LocalId, span: Span) {
        let ty = self.b.func().locals[local.index()].ty.clone();
        self.release_snapshot(local, &ty, span);
    }

    fn prepare_target(
        &mut self,
        target: &HirAssignTarget,
        span: Span,
        receivers: &mut Vec<LocalId>,
    ) -> Option<Target> {
        Some(match target {
            HirAssignTarget::Wildcard => Target::Discard,
            HirAssignTarget::Tuple(parts) => Target::Tuple(
                parts
                    .iter()
                    .map(|part| self.prepare_target(part, span, receivers))
                    .collect::<Option<_>>()?,
            ),
            HirAssignTarget::Local(id)
                if self
                    .hir_locals_meta
                    .get(id)
                    .is_some_and(|local| local.needs_new_cell(span))
                    && matches!(self.locals.get(id), Some(LocalBinding::MutableBox { .. })) =>
            {
                Target::FreshCell(*id)
            }
            HirAssignTarget::Local(id) => Target::Store(self.local_place(*id, span)),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                is_weak,
                ..
            } => {
                let place = self.field_path(receiver, *field_index, *is_class_field, receivers)?;
                // This also holds for the slot of a weak field in an
                // initializer, before the object exists.
                if *is_weak {
                    Target::Weak(place)
                } else {
                    Target::Store(place)
                }
            }
            HirAssignTarget::Index {
                receiver,
                index,
                is_dict,
            } => {
                let container = self.value_path(receiver, receivers)?;
                let key = self.save_expr(index)?;
                if *is_dict {
                    receivers.push(key);
                    Target::Dictionary { container, key }
                } else {
                    Target::Store(container.index(key))
                }
            }
        })
    }

    fn field_path(
        &mut self,
        receiver: &HirExpr,
        field: usize,
        class: bool,
        receivers: &mut Vec<LocalId>,
    ) -> Option<Place> {
        if let Some(slot) = self.init_field_slot(receiver, field) {
            return Some(Place::local(slot));
        }
        if class {
            // A reference boundary ends the value path. An alias can rebind
            // the original field without changing the selected object.
            let saved = self.save_expr(receiver)?;
            receivers.push(saved);
            Some(Place::local(saved).class_field(field))
        } else {
            Some(self.value_path(receiver, receivers)?.field(field))
        }
    }

    fn value_path(&mut self, expr: &HirExpr, receivers: &mut Vec<LocalId>) -> Option<Place> {
        match &expr.kind {
            HirExprKind::Local(id) => Some(self.local_place(*id, expr.span)),
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                is_class_field,
                ..
            } => self.field_path(receiver, *field_index, *is_class_field, receivers),
            HirExprKind::TupleIndex { receiver, index } => {
                Some(self.value_path(receiver, receivers)?.field(*index as usize))
            }
            HirExprKind::Index {
                receiver,
                index,
                is_dict: false,
            } => Some(
                self.value_path(receiver, receivers)?
                    .index(self.save_expr(index)?),
            ),
            _ => {
                self.emit_internal_error("expected writable storage for assignment", expr.span);
                None
            }
        }
    }

    /// Resolve only intermediate indices. A terminal subscript is itself
    /// a valid MIR load or store, including the array's copy-on-write step.
    fn access(&mut self, path: Place, span: Span) -> Option<Access> {
        let mut parents = Vec::new();
        let prefix = path.projections.len().saturating_sub(1);
        if !path.projections[..prefix]
            .iter()
            .any(|p| matches!(p, Projection::Index(_)))
        {
            return Some(Access {
                place: path,
                parents,
            });
        }
        let mut place = Place::local(path.local);
        let mut remaining = path.projections.into_iter();
        while let Some(step) = remaining.next() {
            place.projections.push(step);
            if place.is_array_element() && remaining.len() != 0 {
                let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
                    self.emit_internal_error("missing type for array element", span);
                    return None;
                };
                let element = self.read_projected_place(place.clone(), ty, None, span);
                parents.push((place, element));
                place = Place::local(element);
            }
        }
        Some(Access { place, parents })
    }

    /// Read the current value of a target with its own claim. The result
    /// for a dictionary is an optional.
    pub(super) fn read_target(&mut self, target: &Target, span: Span) -> Option<LocalId> {
        let (Target::Store(path)
        | Target::Weak(path)
        | Target::Dictionary {
            container: path, ..
        }) = target
        else {
            self.emit_internal_error("cannot read this assignment target", span);
            return None;
        };
        let Access { place, parents } = self.access(path.clone(), span)?;
        let value = if let Target::Dictionary { key, .. } = target {
            self.dict_value(&place, *key, span)
        } else {
            let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
                self.emit_internal_error("missing type of assignment target", span);
                return None;
            };
            if matches!(target, Target::Weak(_)) {
                self.b.compute(ty, Rvalue::WeakLoad(place), span)
            } else {
                self.read_projected_place(place, ty, None, span)
            }
        };
        // A store revisits the current rows. These snapshots must not pin
        // the old elements until then.
        for (_, row) in parents.into_iter().rev() {
            self.release_assignment_snapshot(row, span);
        }
        Some(value)
    }

    pub(super) fn store_target(&mut self, target: Target, value: Operand, span: Span) {
        let (path, dict_key) = match target {
            Target::Discard => return self.discard_result(value, span),
            Target::Tuple(parts) => {
                let Some(ty @ MirType::Tuple(_)) =
                    self.ctx.module.operand_ty(self.b.func(), &value)
                else {
                    self.emit_internal_error("tuple assignment requires a tuple", span);
                    return;
                };
                // Freeze every source before the first store, even for a swap
                // between two elements of the same row.
                let tuple = self.b.save_as("swap_rhs", value, ty, span);
                for (i, part) in parts.into_iter().enumerate() {
                    if matches!(part, Target::Discard) {
                        continue;
                    }
                    let src = Place::local(tuple).field(i);
                    let Some(ty) = self.ctx.module.place_ty(self.b.func(), &src) else {
                        self.emit_internal_error("missing tuple element for assignment", span);
                        return;
                    };
                    let element = self.read_projected_place(src, ty, None, span);
                    self.store_target(part, Operand::move_local(element), span);
                }
                self.release_assignment_snapshot(tuple, span);
                return;
            }
            Target::FreshCell(id) => {
                self.init_local(id, value, span);
                return;
            }
            Target::Weak(dest) => {
                self.b.emit(StatementKind::WeakStore { dest, value }, span);
                return;
            }
            Target::Dictionary { container, key } => (container, Some(key)),
            Target::Store(path) => (path, None),
        };
        let Some(Access { place, parents }) = self.access(path, span) else {
            return;
        };
        let mut displaced = None;
        let replacement = if let Some(key) = dict_key {
            let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
                self.emit_internal_error("missing dictionary storage", span);
                return;
            };
            let kind = UpdateKind::DictInsert;
            let quiet = self.ctx.has_quiet_keys(&ty);
            let ty_is_observable = ty.release_is_observable(&self.ctx.module);
            let value_ty = match &ty {
                MirType::Dict(_, value) => (**value).clone(),
                _ => MirType::Void,
            };
            let current = self.read_projected_place(place.clone(), ty, None, span);
            // An assignment can store twice, so leave the key in its slot.
            let key_ty = self.b.func().locals[key.index()].ty.clone();
            let args = [
                self.save_operand(value, value_ty, span),
                self.save_operand(Operand::copy_local(key), key_ty, span),
            ];
            // Unlike appending, a subscript write reads its container *after*
            // the RHS. The saved handle therefore still matches. Retain the
            // field whenever hashing or equality could run a user method that
            // observes the dictionary. A plain local needs this only if its
            // values are observable. Otherwise the last use moves it.
            if quiet && (!place.is_local() || ty_is_observable) {
                displaced = self.save_displaced(kind, current, &args, span);
                self.detach_rows(&parents, &place, span);
                self.clear_buffer(&place, current, span);
            }
            Operand::move_local(self.apply_update(kind, current, &args, span))
        } else {
            if !parents.is_empty() && place.is_array_element() {
                let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
                    self.emit_internal_error("missing type for array element", span);
                    return;
                };
                let value = self.save_operand(value, ty.clone(), span);
                // Releasing the old element can run a user method. Wait until
                // every row is back in its place.
                if ty.release_is_observable(&self.ctx.module) {
                    displaced = Some(self.read_projected_place(place.clone(), ty, None, span));
                }
                self.detach_rows(&parents, &place, span);
                Operand::move_local(value)
            } else {
                value
            }
        };
        self.b.set(place, replacement, span);
        for (parent, element) in parents.into_iter().rev() {
            self.b.set(parent, Operand::move_local(element), span);
        }
        if let Some(displaced) = displaced {
            self.release_assignment_snapshot(displaced, span);
        }
    }

    /// `access` took a claim on each row on the way to `place`, but the outer
    /// array still holds the row as well. Make it give up the collection that
    /// the write goes through, so that a unique one stays unique. Proceed
    /// from the root, since an outer copy would share all inner rows again.
    fn detach_rows(&mut self, parents: &[(Place, LocalId)], place: &Place, span: Span) {
        let inner = parents.iter().skip(1).map(|(slot, _)| slot).chain([place]);
        for ((slot, row), next) in parents.iter().zip(inner) {
            let steps = next.projections.iter();
            let path: Vec<_> = steps
                .take_while(|step| !matches!(step, Projection::Index(_)))
                .copied()
                .collect();
            if path.is_empty() {
                self.clear_buffer(slot, *row, span);
                continue;
            }
            // A struct keeps its other fields in the outer array.
            let collection = extend(Place::local(*row), &path);
            let Some(ty) = self.ctx.module.place_ty(self.b.func(), &collection) else {
                self.emit_internal_error("missing type for a nested collection", span);
                return;
            };
            let held = self.read_projected_place(collection.clone(), ty, None, span);
            self.clear_buffer(&collection, held, span);
            let rest = Rvalue::Use(Operand::copy_local(*row));
            self.b.assign(slot.clone(), rest, span);
            self.b.set(collection, Operand::move_local(held), span);
        }
    }
}
