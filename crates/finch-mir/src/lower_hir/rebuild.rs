//! Rebuild a value from an old one that is about to be replaced.
//!
//! In `order = order.copy(items: order.items.appending(x))` the old order
//! still holds the array when the append needs it, so an ordinary evaluation
//! copies the array every time. Work in two phases instead. First evaluate
//! every receiver and operand, in source order. User code, `?` and
//! cancellation can only happen here, while the old value is intact. Then
//! apply the updates and store the result. No user code runs in that phase,
//! so each variable that holds the old value can give it up first.
//!
//! The same applies to a chain of updates, to nested values and to a call of
//! a function that only returns such an expression.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::hir::HirAssignTarget;
use finch_sema::updates::{
    Rebuild, Shape, Update, UpdateKind, always_reads, assigns_locals, rebuild, source, update,
};
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty};

use super::assignment::Target;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::inline::{Inlined, call_inputs};
use super::owners::{Owner, extend};
use crate::ir::{AggregateKind, LocalId, MirType, Operand, Place, Projection, Rvalue};

/// A value whose operands are evaluated but whose updates are still pending.
pub(super) enum Pending {
    Ready(LocalId),
    Update {
        kind: UpdateKind,
        source: Box<Pending>,
        /// Private places that hold the same value as a ready source.
        held: Vec<Place>,
        args: Vec<LocalId>,
        span: Span,
    },
    Parts {
        kind: AggregateKind,
        ty: MirType,
        /// Supplies every field that `parts` leaves out.
        base: Option<LocalId>,
        parts: Vec<(usize, Pending)>,
        span: Span,
    },
}

impl Pending {
    pub(super) fn update(kind: UpdateKind, old: LocalId, args: Vec<LocalId>, span: Span) -> Self {
        Self::Update {
            kind,
            source: Box::new(Self::Ready(old)),
            held: Vec::new(),
            args,
            span,
        }
    }
}

/// Claims to release once the new value is stored. Releasing one can run a
/// user method, which must see the finished value.
#[derive(Default)]
pub(super) struct Retired {
    /// Values that an update removed or replaced, in that order.
    displaced: Vec<LocalId>,
    /// Snapshots that the updates read from.
    snapshots: Vec<LocalId>,
}

#[derive(Default)]
struct Plan {
    /// Snapshots bound to a name while the operands are evaluated, each with
    /// the parts of other snapshots that hold the same value. Nothing reads
    /// them after the first phase.
    private: HashMap<LocalId, Vec<Place>>,
    /// The plain local being assigned. It gives up its value by itself.
    target: Option<LocalId>,
    retired: Retired,
}

/// Where the first update of a chain reads its collection.
struct Origin {
    local: Option<SemaLocalId>,
    /// The collection is only a part of the value in that variable.
    inner: bool,
}

impl Origin {
    fn of(expr: &HirExpr) -> Self {
        let found = source(expr);
        Self {
            inner: found.as_ref().is_some_and(|found| !found.path.is_empty()),
            local: found.map(|found| found.local),
        }
    }
}

impl<'pkg> FnLowerer<'_, 'pkg> {
    /// Evaluate the new value of an assignment target, reusing the storage
    /// of the old one where possible. `None` means that it diverged.
    pub(super) fn lower_replacement(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        value: &HirExpr,
        retired: &mut Retired,
    ) -> Option<Operand> {
        let owner = self.owner_to_clear(target, place, value);
        if owner.is_none() && !self.reads_by_snapshot(value) {
            let new = self.lower_expr(value);
            return self.is_live().then_some(new);
        }
        let mut plan = Plan {
            target: match place {
                Target::Store(place) if place.is_local() && owner.is_some() => Some(place.local),
                _ => None,
            },
            ..Plan::default()
        };
        let pending = self.prepare(value, &mut plan, true, 0)?;
        *retired = plan.retired;
        let new = self.finish_rebuild(pending, owner.as_slice(), retired);
        Some(Operand::move_local(new))
    }

    /// A tuple, constructor call or `copy` in any other position. A snapshot
    /// is the last owner of a collection if the variable it comes from is
    /// not used again.
    pub(super) fn lower_rebuild(&mut self, expr: &HirExpr) -> Option<Operand> {
        let whole = rebuild(expr)?;
        if !self.reads_by_snapshot(expr) {
            return None;
        }
        let mut plan = Plan::default();
        let Some(pending) = self.prepare_parts(expr, &whole, &mut plan, true, 0) else {
            return Some(Operand::const_void());
        };
        let out = self.finish_rebuild(pending, &[], &mut plan.retired);
        self.release_retired(plan.retired, expr.span);
        Some(Operand::move_local(out))
    }

    /// Whether `expr` rebuilds a value from the parts of a snapshot.
    fn reads_by_snapshot(&mut self, expr: &HirExpr) -> bool {
        rebuild(expr).is_some_and(|whole| {
            whole.base.is_some() || self.origins(expr, 0).iter().any(|origin| origin.inner)
        })
    }

    pub(super) fn release_retired(&mut self, retired: Retired, span: Span) {
        let snapshots = retired.snapshots.into_iter().rev();
        for local in retired.displaced.into_iter().chain(snapshots) {
            self.b.storage_dead(local, span);
        }
    }

    /// The target, if clearing it can save a copy and is safe. It then holds
    /// an initialized value, and storing into it runs no user code.
    fn owner_to_clear(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        value: &HirExpr,
    ) -> Option<Owner> {
        let origins = self.origins(value, 0);
        if origins.is_empty() {
            return None;
        }
        let safe = match place {
            Target::Store(place) if place.is_local() => {
                // The slot of a field in an initializer can still be empty.
                let HirAssignTarget::Local(id) = *target else {
                    return None;
                };
                let ty = &self.b.func().locals[place.local.index()].ty;
                // The last use of a plain local moves its value, unless a
                // user method can tell when it is released.
                let moves = !ty.release_is_observable(&self.ctx.module)
                    && origins.iter().all(|origin| origin.local == Some(id))
                    && !assigns_locals(value);
                !moves && self.is_initialized(id, value)
            }
            Target::Store(_) => true,
            Target::Dictionary { container, .. } => self
                .ctx
                .module
                .place_ty(self.b.func(), container)
                .is_some_and(|ty| self.edits_quietly(UpdateKind::DictInsert, &ty)),
            Target::FreshCell(_) | Target::Weak(_) | Target::Tuple(_) | Target::Discard => false,
        };
        safe.then(|| Owner::new(place.clone()))
    }

    /// Whether a plain local still has a value after evaluating `value`. It
    /// might not if it was declared without one or moved away.
    fn is_initialized(&self, id: SemaLocalId, value: &HirExpr) -> bool {
        let can_be_empty = self.declared_empty.contains(&id)
            || self
                .hir_locals_meta
                .get(&id)
                .is_none_or(|local| local.cell_rebindings.is_some());
        !can_be_empty || (always_reads(value, id) && !assigns_locals(value))
    }

    /// Where each update that can reuse storage starts. It is empty if
    /// evaluating `expr` includes no such update.
    fn origins(&mut self, expr: &HirExpr, depth: usize) -> Vec<Origin> {
        if let Some(update) = update(expr) {
            let ty = self.lower_ty(&update.receiver.ty);
            if !self.edits_quietly(update.kind, &ty) {
                return Vec::new();
            }
            let mut origins = self.origins(update.receiver, depth);
            if origins.is_empty() {
                origins.push(Origin::of(update.receiver));
            }
            return origins;
        }
        if let Some(whole) = rebuild(expr) {
            return whole
                .parts
                .iter()
                .flat_map(|(_, part)| self.origins(part, depth))
                .collect();
        }
        let Some(inlined) = self.inlined(expr, depth) else {
            return Vec::new();
        };
        let caller = self.enter_names(&inlined);
        let mut origins = self.origins(inlined.body, depth + 1);
        self.exchange_names(caller);
        // Name the caller's variables instead of the parameters.
        for origin in &mut origins {
            let input = inlined
                .params
                .iter()
                .position(|param| Some(*param) == origin.local)
                .and_then(|index| call_inputs(expr).nth(index));
            let outer = input.map(Origin::of);
            origin.inner |= outer.as_ref().is_some_and(|outer| outer.inner);
            origin.local = outer.and_then(|outer| outer.local);
        }
        origins
    }

    /// Evaluate all operands in source order. `last` means that nothing else
    /// remains to be evaluated, so an update that can trap may still wait.
    fn prepare(
        &mut self,
        expr: &HirExpr,
        plan: &mut Plan,
        last: bool,
        depth: usize,
    ) -> Option<Pending> {
        let whole = rebuild(expr);
        // The snapshot behind a `copy` can hold the last claim on the value
        // being replaced, so its release always has to wait for the store.
        let copies = whole.as_ref().is_some_and(|whole| whole.base.is_some());
        if !copies && self.origins(expr, depth).is_empty() {
            return self.save_expr(expr).map(Pending::Ready);
        }
        if let Some(whole) = whole {
            return self.prepare_parts(expr, &whole, plan, last, depth);
        }
        if let Some(update) = update(expr) {
            return self.prepare_update(&update, plan, last, depth, expr.span);
        }
        match self.inlined(expr, depth) {
            Some(inlined) => self.prepare_inlined(expr, &inlined, plan, last, depth),
            None => self.save_expr(expr).map(Pending::Ready),
        }
    }

    fn prepare_update(
        &mut self,
        update: &Update<'_>,
        plan: &mut Plan,
        last: bool,
        depth: usize,
        span: Span,
    ) -> Option<Pending> {
        let Update {
            kind,
            receiver,
            operands,
        } = update;
        let (mut source, held, args) = if self.origins(receiver, depth).is_empty() {
            let held = self.private_places(receiver, plan);
            let value = self.lower_expr(receiver);
            if !self.is_live() {
                return None;
            }
            let ty = self.lower_ty(&receiver.ty);
            let (old, args) = self.save_update_inputs(value, ty, operands, span)?;
            (Pending::Ready(old), held, args)
        } else {
            let last = last && operands.is_empty();
            let source = self.prepare(receiver, plan, last, depth)?;
            (source, Vec::new(), self.save_operands(operands, span)?)
        };
        // A bad index has to trap before anything else is evaluated.
        if *kind == UpdateKind::ArrayReplace
            && !last
            && let Some(&at) = args.first()
        {
            let old = self.finish_rebuild(source, &[], &mut plan.retired);
            self.check_index(old, at, span);
            source = Pending::Ready(old);
        }
        Some(Pending::Update {
            kind: *kind,
            source: Box::new(source),
            held,
            args,
            span,
        })
    }

    fn prepare_parts(
        &mut self,
        expr: &HirExpr,
        whole: &Rebuild<'_>,
        plan: &mut Plan,
        last: bool,
        depth: usize,
    ) -> Option<Pending> {
        let ty = self.lower_ty(&expr.ty);
        let kind = match (whole.shape, &ty) {
            (Shape::Struct, MirType::Struct(id)) => AggregateKind::Struct(*id),
            (Shape::Tuple, MirType::Tuple(_)) => AggregateKind::Tuple,
            (Shape::Case(tag), MirType::Enum(enum_id)) => AggregateKind::Enum {
                enum_id: *enum_id,
                tag,
            },
            _ => {
                self.emit_internal_error("wrong type for a rebuilt value", expr.span);
                return None;
            }
        };
        // Read variables through their snapshots, which can then take over
        // the claims of the ones that are not used later. An operand that
        // assigns a variable has to see it change instead.
        let mut names = Vec::new();
        let by_snapshot = !whole.parts.iter().any(|(_, part)| assigns_locals(part));
        let base = match whole.base {
            Some(receiver) => {
                let held = self.private_places(receiver, plan);
                let pending = self.prepare(receiver, plan, false, depth)?;
                let snapshot = self.finish_rebuild(pending, &[], &mut plan.retired);
                plan.retired.snapshots.push(snapshot);
                if by_snapshot && let HirExprKind::Local(id) = receiver.kind {
                    names.extend(self.rename(id, snapshot, held, plan));
                }
                Some(snapshot)
            }
            None => None,
        };
        if by_snapshot {
            for origin in self.origins(expr, depth) {
                if let Some(id) = origin.local
                    && origin.inner
                {
                    names.extend(self.snapshot_variable(id, plan, expr.span));
                }
            }
        }
        let parts = self.prepare_each(expr, &ty, whole, plan, last, depth);
        for (id, binding) in names.into_iter().rev() {
            self.locals.insert(id, binding);
        }
        Some(Pending::Parts {
            kind,
            ty,
            base,
            parts: parts?,
            span: expr.span,
        })
    }

    fn prepare_each(
        &mut self,
        expr: &HirExpr,
        ty: &MirType,
        whole: &Rebuild<'_>,
        plan: &mut Plan,
        last: bool,
        depth: usize,
    ) -> Option<Vec<(usize, Pending)>> {
        // A constructor call evaluates the defaults of omitted fields last.
        let owner = self.resolve_ty(&expr.ty);
        let mut omitted = Vec::new();
        if whole.shape == Shape::Struct
            && whole.base.is_none()
            && let Ty::Struct { def, .. } = &owner
            && let Some(declared) = self.ctx.structs.get(def).copied()
        {
            omitted.extend(declared.fields.iter().enumerate());
            omitted.retain(|(index, _)| !whole.parts.iter().any(|(part, _)| part == index));
        }
        let mut parts = Vec::with_capacity(whole.parts.len() + omitted.len());
        for (position, &(index, part)) in whole.parts.iter().enumerate() {
            let last = last && omitted.is_empty() && position + 1 == whole.parts.len();
            parts.push((index, self.prepare(part, plan, last, depth)?));
        }
        let fields = self.struct_fields(ty);
        for (index, field) in omitted {
            let value = self.lower_default(&owner, field, expr.span)?;
            if !self.is_live() {
                return None;
            }
            let ty = fields.get(index)?.clone();
            let value = self.save_operand(value, ty, expr.span);
            parts.push((index, Pending::Ready(value)));
        }
        Some(parts)
    }

    fn prepare_inlined(
        &mut self,
        expr: &HirExpr,
        inlined: &Inlined<'pkg>,
        plan: &mut Plan,
        last: bool,
        depth: usize,
    ) -> Option<Pending> {
        let mut inputs = Vec::with_capacity(inlined.params.len());
        for input in call_inputs(expr) {
            let held = self.private_places(input, plan);
            let slot = self.save_expr(input)?;
            plan.retired.snapshots.push(slot);
            plan.private.insert(slot, held);
            inputs.push(slot);
        }
        let caller = self.enter_names(inlined);
        for (param, slot) in inlined.params.iter().zip(inputs) {
            self.locals.insert(*param, LocalBinding::Direct(slot));
        }
        let pending = self.prepare(inlined.body, plan, last, depth + 1);
        self.exchange_names(caller);
        pending
    }

    /// Bind a name to a snapshot of its value and return the old binding.
    fn rename(
        &mut self,
        id: SemaLocalId,
        snapshot: LocalId,
        held: Vec<Place>,
        plan: &mut Plan,
    ) -> Option<(SemaLocalId, LocalBinding)> {
        if !matches!(self.locals.get(&id), Some(LocalBinding::Direct(_))) {
            return None;
        }
        plan.private.insert(snapshot, held);
        let old = self.locals.insert(id, LocalBinding::Direct(snapshot))?;
        Some((id, old))
    }

    fn snapshot_variable(
        &mut self,
        id: SemaLocalId,
        plan: &mut Plan,
        span: Span,
    ) -> Option<(SemaLocalId, LocalBinding)> {
        let Some(&LocalBinding::Direct(slot)) = self.locals.get(&id) else {
            return None;
        };
        if plan.target == Some(slot) || plan.private.contains_key(&slot) {
            return None;
        }
        let ty = self.b.func().locals[slot.index()].ty.clone();
        let snapshot = self.save_operand(Operand::copy_local(slot), ty, span);
        plan.retired.snapshots.push(snapshot);
        self.rename(id, snapshot, Vec::new(), plan)
    }

    /// The parts of private snapshots that hold the value of `expr`. A whole
    /// snapshot is not one of them, because its last use moves the value.
    fn private_places(&self, expr: &HirExpr, plan: &Plan) -> Vec<Place> {
        let Some(found) = source(expr) else {
            return Vec::new();
        };
        let Some(LocalBinding::Direct(slot)) = self.locals.get(&found.local) else {
            return Vec::new();
        };
        let Some(others) = plan.private.get(slot) else {
            return Vec::new();
        };
        let path: Vec<_> = found.path.into_iter().map(Projection::Field).collect();
        std::iter::once(&Place::local(*slot))
            .chain(others)
            .map(|place| extend(place.clone(), &path))
            .filter(|place| !place.is_local())
            .collect()
    }

    /// Apply the pending updates. `owners` hold the value this one replaces.
    /// Nothing reads them again before they are overwritten or released.
    pub(super) fn finish_rebuild(
        &mut self,
        pending: Pending,
        owners: &[Owner],
        retired: &mut Retired,
    ) -> LocalId {
        match pending {
            Pending::Ready(value) => value,
            Pending::Update {
                kind,
                source,
                mut held,
                args,
                span,
            } => {
                held.retain(|place| !owners.iter().any(|o| o.place().as_ref() == Some(place)));
                let private = held
                    .into_iter()
                    .map(|place| Owner::new(Target::Store(place)));
                let owners: Vec<_> = owners.iter().cloned().chain(private).collect();
                let first = matches!(*source, Pending::Ready(_));
                let old = self.finish_rebuild(*source, &owners, retired);
                if !owners.is_empty() {
                    let displaced = self.save_displaced(kind, old, &args, span);
                    retired.displaced.extend(displaced);
                }
                // Only the first update of a chain reads a stored value.
                if first {
                    for owner in &owners {
                        self.give_up(owner, old, span);
                    }
                }
                self.apply_update(kind, old, &args, span)
            }
            Pending::Parts {
                kind,
                ty,
                base,
                parts,
                span,
            } => {
                // Read the other fields first. An update can take its
                // collection from any field of the old value.
                let mut operands = match base {
                    Some(base) => self.kept_fields(base, &parts, span),
                    None => vec![Operand::const_void(); parts.len()],
                };
                for (index, part) in parts {
                    let step = match kind {
                        AggregateKind::Enum { tag, .. } => {
                            Projection::VariantPayload { tag, field: index }
                        }
                        _ => Projection::Field(index),
                    };
                    let base = base.map(|base| Owner::new(Target::Store(Place::local(base))));
                    let inner: Vec<_> = owners
                        .iter()
                        .chain(&base)
                        .map(|owner| owner.part(step))
                        .collect();
                    let value = self.finish_rebuild(part, &inner, retired);
                    if let Some(slot) = operands.get_mut(index) {
                        *slot = Operand::move_local(value);
                    }
                }
                let out = self.b.new_temp(ty, None, span);
                self.b
                    .assign(out, Rvalue::Aggregate { kind, operands }, span);
                out
            }
        }
    }

    fn struct_fields(&self, ty: &MirType) -> Vec<MirType> {
        let declared = match ty {
            MirType::Struct(id) => self.ctx.module.struct_def(*id),
            _ => None,
        };
        let fields = declared.map_or(&[][..], |declared| &declared.fields);
        fields.iter().map(|field| field.ty.clone()).collect()
    }

    /// One operand for each field of `base`. The caller fills in `parts`.
    fn kept_fields(
        &mut self,
        base: LocalId,
        parts: &[(usize, Pending)],
        span: Span,
    ) -> Vec<Operand> {
        let fields = self.struct_fields(&self.b.func().locals[base.index()].ty);
        let mut operands = Vec::with_capacity(fields.len());
        for (index, ty) in fields.into_iter().enumerate() {
            let place = Place::local(base).field(index);
            operands.push(if parts.iter().any(|(part, _)| *part == index) {
                Operand::const_void()
            } else if ty.needs_arc(&self.ctx.module) {
                Operand::move_local(self.read_projected_place(place, ty, None, span))
            } else {
                Operand::Copy(place)
            });
        }
        operands
    }

    /// Trap unless `array` has an element `at`.
    fn check_index(&mut self, array: LocalId, at: LocalId, span: Span) {
        let element = Place::local(array).index(at);
        if let Some(ty) = self.ctx.module.place_ty(self.b.func(), &element) {
            let found = self.save_operand(Operand::Copy(element), ty, span);
            self.b.storage_dead(found, span);
        }
    }
}
