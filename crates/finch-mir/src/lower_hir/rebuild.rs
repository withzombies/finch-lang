//! Rebuild a value from an old one that is about to be replaced.
//!
//! In `order = order.copy(items: order.items.appending(x))` the old order
//! still holds the array when the append needs it, so an ordinary evaluation
//! copies the array every time. Work in two phases instead. First evaluate
//! every receiver and operand, in source order. Propagation and cancellation
//! can only happen here, while the old value is intact. Then
//! apply the updates and store the result. No user code can read the
//! vacated storage in that phase, even when a key callback runs.
//!
//! The same applies to a chain of updates, to nested values and to a call of
//! a function that only returns such an expression. Every tuple, struct and
//! enum value is built here, even if nothing in it can be reused.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_sema::hir::HirAssignTarget;
use finch_sema::updates::{
    Rebuild, Shape, Update, UpdateKind, always_reads, assigns_locals, call_inputs, rebuild, source,
};
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty};
use finch_syntax::places::Point;

use super::assignment::Target;
use super::branches::Use;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::handed::Root;
use super::inline::Inlined;
use super::owners::{Owner, extend};
use super::steps::{Origin, Step, Work};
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
        base: Option<Box<Pending>>,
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

    /// Several updates of one collection, each with one operand.
    pub(super) fn updates(
        old: LocalId,
        steps: impl IntoIterator<Item = (UpdateKind, LocalId)>,
        span: Span,
    ) -> Self {
        steps
            .into_iter()
            .fold(Self::Ready(old), |source, (kind, more)| Self::Update {
                kind,
                source: Box::new(source),
                held: Vec::new(),
                args: vec![more],
                span,
            })
    }

    /// Let private places keep the collection, so that a chain of updates
    /// can be applied while later operands still read it. This costs a copy.
    fn keep_private(&mut self) {
        let mut next = self;
        while let Self::Update { source, held, .. } = next {
            held.clear();
            next = source;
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
    /// the parts of other snapshots that hold the same value. Any operand can
    /// read them, so only the second phase may clear one.
    private: HashMap<LocalId, Vec<Place>>,
    /// The plain local being assigned, or the parameters that hold the values
    /// under a lock. Each gives up its value by itself.
    targets: Vec<LocalId>,
    retired: Retired,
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
        let step = self.assignment_steps(target, place, value);
        // An update that starts at a variable is applied after everything else.
        // Any other value comes from a call, which can take the old one over.
        // Storage in an object gives it up only if the call is quiet. If all
        // updates are known here, they need no call.
        let in_object = matches!(place, Target::Store(at) | Target::Dictionary { container: at, .. } if at.is_in_object());
        let is_known = in_object && !step.origins.is_empty() && !step.passes_on;
        if !is_known
            && step.origins.iter().all(|origin| origin.local.is_none())
            && let Some(hand) = self.hand_for(target, place, value)
        {
            let new = self.lower_handing(hand, value);
            return self.is_live().then_some(new);
        }
        let owner = self.owner_to_clear(target, place, &step);
        if owner.is_none() && !matches!(step.work, Work::Parts { .. }) {
            let new = self.lower_expr(value);
            return self.is_live().then_some(new);
        }
        let mut plan = Plan {
            targets: match place {
                Target::Store(place) if place.is_local() && owner.is_some() => vec![place.local],
                _ => Vec::new(),
            },
            ..Plan::default()
        };
        let pending = self.prepare(&step, &mut plan, true)?;
        *retired = plan.retired;
        let new = self.finish_rebuild(pending, owner.as_slice(), retired);
        Some(Operand::move_local(new))
    }

    /// A tuple, constructor call, enum case or `copy` in any other position.
    /// A snapshot is the last owner of a collection if the variable it comes
    /// from is not used again.
    pub(super) fn lower_rebuild(&mut self, expr: &HirExpr) -> Option<Operand> {
        rebuild(expr)?;
        let step = self.steps(expr);
        Some(self.lower_steps(&step, &[], Vec::new()))
    }

    /// The value that the function returns. It can replace storage of the
    /// caller, which nothing else can read until the caller has stored it. A
    /// cleanup before the return could still fail and need the old value.
    pub(super) fn lower_result(&mut self, expr: &HirExpr) -> Operand {
        if self.ret_ty == Ty::Void && self.lower_discarded_update(expr) {
            return Operand::const_void();
        }
        if !self.result_owners.is_empty() && self.cleanup_stack.is_empty() {
            match &expr.kind {
                HirExprKind::If { .. } | HirExprKind::Match { .. } => {
                    return self.lower_branches(expr, Use::Result);
                }
                HirExprKind::Block(block) => {
                    let value = self.lower_block_result(block);
                    return value.unwrap_or_else(Operand::const_void);
                }
                _ => {}
            }
            let step = self.steps_under_lock(expr);
            if !step.origins.is_empty() {
                let owners = self.result_owners.clone();
                return self.lower_steps(&step, &owners, self.held_values.clone());
            }
            if let Some(hand) = self.hand_under_lock(expr) {
                let before = self.open_questions();
                let result = self.lower_handing(hand, expr);
                self.end_quiet(before, expr.span);
                return result;
            }
        }
        self.lower_expr(expr)
    }

    fn lower_steps(&mut self, step: &Step<'_>, owners: &[Owner], targets: Vec<LocalId>) -> Operand {
        let mut plan = Plan {
            targets,
            ..Plan::default()
        };
        let Some(pending) = self.prepare(step, &mut plan, true) else {
            return Operand::const_void();
        };
        let out = self.finish_rebuild(pending, owners, &mut plan.retired);
        self.release_retired(plan.retired, step.expr.span);
        Operand::move_local(out)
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
        step: &Step<'_>,
    ) -> Option<Owner> {
        let (value, origins) = (step.expr, &step.origins);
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
                // user method can tell when it is released. In a chain such as
                // `x.first().second()` that use is inside the first call.
                let moves = !ty.release_is_observable(&self.ctx.module)
                    && (origins.iter().all(|origin| origin.local == Some(id))
                        || (origins.iter().all(|origin| origin.local.is_none())
                            && Root::Local(id).mentions(value) == 1))
                    && !assigns_locals(value);
                !moves && self.is_initialized(id, value)
            }
            Target::Store(_) => true,
            Target::Dictionary { container, .. } => self
                .ctx
                .module
                .place_ty(self.b.func(), container)
                .is_some_and(|ty| self.ctx.has_quiet_keys(&ty)),
            Target::FreshCell(_) | Target::Weak(_) | Target::Tuple(_) | Target::Discard => false,
        };
        safe.then(|| Owner::new(place.clone()))
    }

    /// Whether a plain local still has a value after evaluating `value`. It
    /// might not if it was declared without one or moved away.
    pub(super) fn is_initialized(&self, id: SemaLocalId, value: &HirExpr) -> bool {
        let can_be_empty = self.declared_empty.contains(&id)
            || self
                .hir_locals_meta
                .get(&id)
                .is_none_or(|local| local.cell_rebindings.is_some());
        !can_be_empty || (always_reads(value, id) && !assigns_locals(value))
    }

    /// Evaluate all operands in source order. `last` means that nothing else
    /// remains to be evaluated, so an update that can trap may still wait.
    fn prepare(&mut self, step: &Step<'_>, plan: &mut Plan, last: bool) -> Option<Pending> {
        match &step.work {
            Work::Value => self.save_expr(step.expr).map(Pending::Ready),
            Work::Update(update, old) => {
                self.prepare_update(update, old, plan, last, step.expr.span)
            }
            Work::Parts { whole, base, parts } => {
                self.prepare_parts(step.expr, whole, base.as_deref(), parts, plan, last)
            }
            Work::Call(inlined, body) => self.prepare_call(step.expr, inlined, body, plan, last),
        }
    }

    fn prepare_update(
        &mut self,
        update: &Update<'_>,
        old: &Step<'_>,
        plan: &mut Plan,
        last: bool,
        span: Span,
    ) -> Option<Pending> {
        let Update {
            kind,
            receiver,
            operands,
        } = update;
        let (mut source, held, args) = if matches!(old.work, Work::Value) {
            let held = self.private_places(receiver, plan);
            let value = self.lower_expr(receiver);
            if !self.is_live() {
                return None;
            }
            let ty = self.lower_ty(&receiver.ty);
            let (old, args) = self.save_update_inputs(value, ty, operands, span)?;
            (Pending::Ready(old), held, args)
        } else {
            let source = self.prepare(old, plan, last && operands.is_empty())?;
            (source, Vec::new(), self.save_operands(operands, span)?)
        };
        let (mut kind, mut args) = (*kind, args);
        if kind == UpdateKind::DictCombine {
            source.keep_private();
            let old = self.finish_rebuild(source, &[], &mut plan.retired);
            (kind, args) = self.run_callbacks(kind, old, args, span);
            source = Pending::Ready(old);
        }
        // A bad index has to trap before anything else is evaluated.
        if kind == UpdateKind::ArrayReplace
            && !last
            && let Some(&at) = args.first()
        {
            source.keep_private();
            let old = self.finish_rebuild(source, &[], &mut plan.retired);
            self.check_index(old, at, span);
            source = Pending::Ready(old);
        }
        Some(Pending::Update {
            kind,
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
        base: Option<&Step<'_>>,
        parts: &[Step<'_>],
        plan: &mut Plan,
        last: bool,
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
        let by_snapshot = !parts.iter().any(|part| assigns_locals(part.expr));
        let base = match base {
            Some(step) => {
                let held = self.private_places(step.expr, plan);
                let base = self.prepare(step, plan, false)?;
                if let (Pending::Ready(snapshot), HirExprKind::Local(id)) = (&base, &step.expr.kind)
                    && by_snapshot
                {
                    names.extend(self.rename(*id, *snapshot, held, plan));
                }
                Some(Box::new(base))
            }
            None => None,
        };
        if by_snapshot {
            for origin in parts.iter().flat_map(|part| &part.origins) {
                if let Origin {
                    local: Some(id),
                    inner: true,
                } = *origin
                {
                    names.extend(self.snapshot_variable(id, plan, expr.span));
                }
            }
        }
        let parts = self.prepare_each(expr, &ty, whole, parts, plan, last);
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
        steps: &[Step<'_>],
        plan: &mut Plan,
        last: bool,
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
        let mut parts = Vec::with_capacity(steps.len() + omitted.len());
        for (position, (&(index, _), step)) in whole.parts.iter().zip(steps).enumerate() {
            let last = last && omitted.is_empty() && position + 1 == steps.len();
            parts.push((index, self.prepare(step, plan, last)?));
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

    fn prepare_call(
        &mut self,
        expr: &HirExpr,
        inlined: &Inlined<'_>,
        body: &Step<'_>,
        plan: &mut Plan,
        last: bool,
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
        self.mark(Point::Body, inlined.span);
        let pending = self.prepare(body, plan, last);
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
        if plan.targets.contains(&slot) || plan.private.contains_key(&slot) {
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
                let base = base.map(|base| self.finish_rebuild(*base, owners, retired));
                retired.snapshots.extend(base);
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
                        .filter_map(|owner| owner.part(index, step))
                        .collect();
                    let value = self.finish_rebuild(part, &inner, retired);
                    if let Some(slot) = operands.get_mut(index) {
                        *slot = Operand::move_local(value);
                    }
                }

                self.b
                    .compute(ty, Rvalue::Aggregate { kind, operands }, span)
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
