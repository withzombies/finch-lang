//! Resolve assignment targets before evaluating the right-hand side. A class
//! receiver and each index are values to save. A path through a struct or
//! array is storage to revisit, since the RHS can update a sibling field.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{AssignOp, HirAssignTarget};
use finch_sema::{CallTarget, HirExpr, HirExprKind, WellKnown};

use super::fn_lower::{FnLowerer, LocalBinding};
use super::keys::uses_runtime_key_ops;
use crate::ir::{LocalId, MirConst, MirType, Operand, Place, Projection, Rvalue, StatementKind};

enum Target {
    FreshCell(finch_sema::LocalId),
    Store(Place),
    Weak(Place),
    Dictionary { container: Place, key: LocalId },
    Tuple(Vec<Target>),
    Discard,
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
        let Some(target) = self.prepare_target(target, span, &mut receivers) else {
            return;
        };
        let rhs = if let Some(binary) = op.binary() {
            let Target::Store(path) = &target else {
                self.emit_internal_error("invalid compound assignment target", span);
                return;
            };
            let Some(read) = self.access(path.clone(), span) else {
                return;
            };
            let ty = self.lower_ty(&value.ty);
            let old = self.read_projected_place(read.place, ty, None, span);
            // The store revisits the current rows. These read snapshots
            // must not pin old elements if the RHS replaces a row.
            for (_, row) in read.parents.into_iter().rev() {
                self.release_assignment_snapshot(row, span);
            }
            let rhs = self.lower_expr(value);
            if !self.is_live() {
                return;
            }
            self.lower_eager_binary(
                binary,
                (Operand::move_local(old), span),
                (rhs, value.span),
                &value.ty,
                &value.ty,
                span,
            )
        } else if let Target::Store(place) = &target
            && let HirExprKind::Call {
                receiver: Some(receiver),
                target: CallTarget::Direct { def_id, .. },
                args,
                ..
            } = &value.kind
            && let Some(method) = WellKnown::from_def_id(*def_id)
            && self.updates_in_place(method, place, receiver)
        {
            let Some(updated) =
                self.update_field(method, place, receiver, args, value, &mut receivers, span)
            else {
                return;
            };
            updated
        } else {
            self.lower_expr(value)
        };
        if self.is_live() {
            self.store_target(target, rhs, span);
            // Keep every destination alive through tuple stores and
            // writeback, even if the RHS replaced the original reference.
            for receiver in receivers.into_iter().rev() {
                self.release_assignment_snapshot(receiver, span);
            }
        }
    }

    fn release_assignment_snapshot(&mut self, local: LocalId, span: Span) {
        let ty = self.b.func().locals[local.index()].ty.clone();
        self.release_snapshot(local, &ty, span);
    }

    /// Updates that never run user code between reading the old collection
    /// and storing the new one. Only then can its slot be empty meanwhile.
    fn updates_in_place(&mut self, method: WellKnown, place: &Place, receiver: &HirExpr) -> bool {
        match method {
            WellKnown::ArrayAppendingMethod
            | WellKnown::ArrayAppendingContentsOfMethod
            | WellKnown::ArrayReplacingAtWithMethod
            | WellKnown::ArrayInsertingAtMethod
            | WellKnown::ArrayRemovingAtMethod
            | WellKnown::ArrayRemovingFirstMethod
            | WellKnown::ArrayRemovingLastMethod => self.needs_snapshot(place, receiver),
            WellKnown::DictInsertingForKeyMethod
            | WellKnown::DictRemovingMethod
            | WellKnown::SetInsertingMethod
            | WellKnown::SetRemovingMethod => {
                let ty = self.lower_ty(&receiver.ty);
                self.edits_quietly(&ty) && self.needs_snapshot(place, receiver)
            }
            _ => false,
        }
    }

    /// Hashing, equality or dropping a key could run a user method that
    /// observes the field. A displaced value is kept until after the store.
    fn edits_quietly(&self, ty: &MirType) -> bool {
        matches!(ty, MirType::Dict(key, _) | MirType::Set(key)
            if uses_runtime_key_ops(key) || self.ctx.derived_keys.contains(&**key))
    }

    /// Take a claim on the value an update is about to displace, if dropping
    /// it could run a user method. The caller releases it after the store.
    fn save_displaced(
        &mut self,
        method: WellKnown,
        collection: LocalId,
        args: &[LocalId],
        span: Span,
    ) -> Option<LocalId> {
        let ty = self.b.func().locals[collection.index()].ty.clone();
        if !ty.release_is_observable(&self.ctx.module) {
            return None;
        }
        match (method, args) {
            (WellKnown::ArrayReplacingAtWithMethod, [at, _])
            | (WellKnown::ArrayRemovingAtMethod, [at]) => {
                Some(self.array_element(collection, *at, span))
            }
            (WellKnown::ArrayRemovingFirstMethod, []) => {
                let first = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(first, Rvalue::Use(Operand::const_i64(0)), span);
                Some(self.array_element(collection, first, span))
            }
            (WellKnown::ArrayRemovingLastMethod, []) => {
                let last = self.array_last_index(collection, span);
                Some(self.array_element(collection, last, span))
            }
            (WellKnown::DictInsertingForKeyMethod, [_, key])
            | (WellKnown::DictRemovingMethod, [key]) => {
                Some(self.dict_value(collection, *key, span))
            }
            _ => None,
        }
    }

    /// The value stored for `key`, as an optional with its own claim.
    fn dict_value(&mut self, dict: LocalId, key: LocalId, span: Span) -> LocalId {
        let value = match &self.b.func().locals[dict.index()].ty {
            MirType::Dict(_, value) => (**value).clone(),
            other => other.clone(),
        };
        let optional = MirType::Enum(self.ctx.ensure_optional_mir(&value));
        let found = self.b.new_temp(optional, None, span);
        self.emit_runtime_call(
            symbols::RT_DICT_GET,
            vec![Operand::copy_local(dict), Operand::copy_local(key)],
            Some(Place::local(found)),
            span,
        );
        found
    }

    /// Named collections with observable elements, mutable captures and stored
    /// fields must stay owned until every argument succeeds.
    #[allow(clippy::too_many_arguments)]
    fn update_field(
        &mut self,
        method: WellKnown,
        place: &Place,
        receiver: &HirExpr,
        args: &[HirExpr],
        call: &HirExpr,
        receivers: &mut Vec<LocalId>,
        span: Span,
    ) -> Option<Operand> {
        let snapshot = self.save_expr(receiver)?;
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            values.push(self.save_expr(arg)?);
        }
        receivers.extend(self.save_displaced(method, snapshot, &values, call.span));
        self.release_matching_buffer(place, snapshot, span);
        let old = Operand::move_local(snapshot);
        let none = Operand::Const(MirConst::NullPtr);
        let (function, args) = match (method, values.as_slice()) {
            (WellKnown::ArrayAppendingMethod, [element]) => {
                let element = Operand::move_local(*element);
                return Some(self.array_append(old, element, &call.ty, call.span));
            }
            (WellKnown::ArrayAppendingContentsOfMethod, [more]) => {
                return Some(self.array_append_all(old, *more, &call.ty, call.span));
            }
            (WellKnown::ArrayReplacingAtWithMethod, [at, element]) => {
                return Some(self.array_replace(old, *at, *element, &call.ty, call.span));
            }
            (WellKnown::ArrayInsertingAtMethod, [element, at]) => {
                let element = Operand::move_local(*element);
                let at = Operand::move_local(*at);
                return Some(self.array_insert(old, element, at, &call.ty, call.span));
            }
            (WellKnown::ArrayRemovingAtMethod, [at]) => {
                let at = Operand::move_local(*at);
                return Some(self.array_remove(old, at, &call.ty, call.span));
            }
            (WellKnown::ArrayRemovingFirstMethod, []) => {
                return Some(self.array_remove(old, Operand::const_i64(0), &call.ty, call.span));
            }
            (WellKnown::ArrayRemovingLastMethod, []) => {
                let last = Operand::move_local(self.array_last_index(snapshot, call.span));
                return Some(self.array_remove(old, last, &call.ty, call.span));
            }
            (WellKnown::DictInsertingForKeyMethod, [value, key]) => (
                symbols::RT_DICT_INSERT,
                vec![
                    old,
                    Operand::move_local(*key),
                    Operand::move_local(*value),
                    none,
                ],
            ),
            (WellKnown::DictRemovingMethod, [key]) => (
                symbols::RT_DICT_REMOVE,
                vec![old, Operand::move_local(*key)],
            ),
            (WellKnown::SetInsertingMethod, [element]) => (
                symbols::RT_SET_INSERT,
                vec![old, Operand::move_local(*element), none],
            ),
            (WellKnown::SetRemovingMethod, [element]) => (
                symbols::RT_SET_REMOVE,
                vec![old, Operand::move_local(*element)],
            ),
            _ => {
                self.emit_internal_error("unexpected collection update", call.span);
                return None;
            }
        };
        let ty = self.lower_ty(&call.ty);
        let updated = self.b.new_temp(ty, None, call.span);
        self.emit_runtime_call(function, args, Some(Place::local(updated)), call.span);
        Some(Operand::move_local(updated))
    }

    fn needs_snapshot(&self, place: &Place, receiver: &HirExpr) -> bool {
        // Updating through an array index would copy the array holding it.
        if !place.is_local() {
            return !place
                .projections
                .iter()
                .any(|step| matches!(step, Projection::Index(_)));
        }
        // Unlike a class field, an unrelated local can be uninitialized.
        // Inspect it only for a self-update. Resolving an unrelated source
        // with local_place would also emit a capture load or a par let join.
        if place.is_local()
            && let HirExprKind::Local(id) = receiver.kind
            && let Some(LocalBinding::Direct(source)) = self.locals.get(&id)
            && *source == place.local
        {
            return self.b.func().locals[place.local.index()]
                .ty
                .release_is_observable(&self.ctx.module);
        }
        false
    }

    /// The slot's own reference otherwise forces a full copy on every push.
    /// Only relinquish it if the original collection is still there. In particular,
    /// evaluating the element may have replaced the field or left by `?`.
    /// The saved receiver keeps that buffer alive. No user code or cancellation
    /// can observe the empty slot before the non-suspending update and store.
    /// Any other snapshots or pins still force ordinary copy-on-write.
    fn release_matching_buffer(&mut self, place: &Place, snapshot: LocalId, span: Span) {
        let same = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            same,
            Rvalue::SameBuffer(place.clone(), Place::local(snapshot)),
            span,
        );
        let release = self.b.new_block();
        let push = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(same), vec![(1, release)], push, span);
        self.b.switch_to_block(release);
        self.clear_buffer(place, snapshot, span);
        self.b.goto(push, span);
        self.b.switch_to_block(push);
    }

    fn clear_buffer(&mut self, place: &Place, snapshot: LocalId, span: Span) {
        let ty = self.b.func().locals[snapshot.index()].ty.clone();
        self.b.assign(
            place.clone(),
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(ty))),
            span,
        );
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
                    .and_then(|local| local.cell_rebindings.as_ref())
                    .is_some_and(|sites| sites.contains(&span))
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
                // A weak field has ordinary strong storage in an initializer
                // until the class instance is actually allocated.
                if *is_weak && !place.is_local() {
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

    fn store_target(&mut self, target: Target, value: Operand, span: Span) {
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
                let tuple = self.b.new_temp(ty, Some("swap_rhs".into()), span);
                self.b.assign(tuple, Rvalue::Use(value), span);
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
            let quiet = self.edits_quietly(&ty);
            let current = self.read_projected_place(place.clone(), ty.clone(), None, span);
            // Unlike appending, a subscript write reads its container *after*
            // the RHS. The saved handle therefore still matches. Retain the
            // field whenever hashing or equality could run a user method that
            // observes the dictionary. A plain local needs this only if its
            // values are observable. Otherwise the last use moves it.
            let ty_is_observable = ty.release_is_observable(&self.ctx.module);
            if quiet && (!place.is_local() || ty_is_observable) {
                displaced =
                    self.save_displaced(WellKnown::DictRemovingMethod, current, &[key], span);
                if let Some((slot, row)) = parents.last() {
                    self.clear_buffer(slot, *row, span);
                }
                self.clear_buffer(&place, current, span);
            }
            let updated = self.b.new_temp(ty, Some("cow_updated".into()), span);
            self.emit_runtime_call(
                symbols::RT_DICT_INSERT,
                vec![
                    Operand::move_local(current),
                    Operand::move_local(key),
                    value,
                    Operand::Const(MirConst::NullPtr),
                ],
                Some(Place::local(updated)),
                span,
            );
            Operand::move_local(updated)
        } else {
            // For rows[i][j], access just retained the current row after
            // evaluating the RHS. Release the slot's claim before the inner
            // write so a unique row stays unique. Real snapshots still force
            // CoW. Keep the slot intact for deferred reads, and any element
            // whose release could run user code until we reinstall the row.
            if let Some((slot, row)) = parents.last()
                && matches!(place.projections.as_slice(), [Projection::Index(_)])
                && value.place().is_none_or(Place::is_local)
            {
                if let [Projection::Index(at)] = place.projections.as_slice() {
                    displaced =
                        self.save_displaced(WellKnown::ArrayRemovingAtMethod, *row, &[*at], span);
                }
                self.clear_buffer(slot, *row, span);
            }
            value
        };
        self.b.assign(place, Rvalue::Use(replacement), span);
        for (parent, element) in parents.into_iter().rev() {
            self.b
                .assign(parent, Rvalue::Use(Operand::move_local(element)), span);
        }
        if let Some(displaced) = displaced {
            self.release_assignment_snapshot(displaced, span);
        }
    }
}
