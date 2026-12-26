//! Hand the value that an assignment replaces to a call that makes the new one.
//!
//! In `page = page.adding(item)` the variable still holds the page while
//! `adding` runs, so a collection inside has two owners and is copied. After
//! the last read of the variable, its value is only needed by the call. So
//! the variable gives up each collection that an argument holds too.
//!
//! Nobody else can read a plain local, and every way out of the function that
//! does not store a new value leaves the variable unread. The storage of a
//! mutex is different: after a cancellation other tasks go on with it. There
//! the function has to come back, which [`crate::passes`] finds out for the
//! finished module, and a cancellation from outside waits until it has.
//!
//! [`StatementKind::Vacated`] tells the verifier what gave up its value. It
//! checks on all paths that nobody reads it.

use finch_diagnostics::Span;
use finch_sema::hir::{CallTarget, HirAssignTarget};
use finch_sema::updates::assigns_locals;
use finch_sema::visit::visit_expr;
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, WellKnown};

use super::assignment::Target;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::owners::{Owner, Shared, extend};
use super::types::OPT_SOME_TAG;
use crate::ir::{LocalId, MirCallee, MirConst, MirType, Operand, Place, Projection, StatementKind};

/// Each collection costs a comparison before the call. A value that holds more
/// of them directly is copied. The guide promises this number.
const MAX_COLLECTIONS: usize = 16;

/// What gives up its value right before a call.
pub(super) struct Hand {
    /// The type in the expression of the call. Its address tells which one.
    call: *const Ty,
    owners: Vec<Owner>,
    /// The type of the value.
    ty: MirType,
    /// The way to each collection inside it.
    collections: Vec<Vec<Projection>>,
}

impl Hand {
    /// Whether other tasks go on with the storage if this one ends.
    fn is_locked(&self) -> bool {
        let mut places = self.owners.iter().filter_map(Owner::place);
        places.any(|place| in_object(&place))
    }
}

impl FnLowerer<'_, '_> {
    /// The call in `value` that can take over what `target` holds.
    pub(super) fn hand_for(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        value: &HirExpr,
    ) -> Option<Hand> {
        let (Target::Store(storage)
        | Target::Dictionary {
            container: storage, ..
        }) = place
        else {
            return None;
        };
        let root = root(target)?;
        let direct = matches!(self.locals.get(&root), Some(LocalBinding::Direct(slot)) if *slot == storage.local);
        if !direct || in_object(storage) || assigns_locals(value) {
            return None;
        }
        let mut ty = self.ctx.module.place_ty(self.b.func(), storage)?;
        let whole = storage.is_local() && matches!(place, Target::Store(_));
        if whole
            && (!self.is_initialized(root, value)
                // The last use of the variable moves its value anyway.
                || (mentions(value, root) == 1 && !ty.release_is_observable(&self.ctx.module)))
        {
            return None;
        }
        if let Target::Dictionary { .. } = place {
            let MirType::Dict(_, value) = ty else {
                return None;
            };
            ty = *value;
        }
        let call = self.last_reader(value, root, &ty)?;
        self.hand(call, vec![Owner::new(place.clone())], ty)
    }

    /// The call in the result of a closure that can take over what a mutex
    /// holds. Whatever is evaluated after the call must not be able to leave.
    pub(super) fn hand_under_lock(&mut self, result: &HirExpr) -> Option<Hand> {
        let mut owners = self.result_owners.clone();
        let mut call = result;
        while let HirExprKind::Tuple(parts) = &call.kind {
            let last = parts.iter().rposition(|part| !self.is_settled(part))?;
            owners = owners
                .iter()
                .filter_map(|owner| owner.part(last, Projection::Field(last)))
                .collect();
            call = &parts[last];
        }
        let (args, _) = operands(call)?;
        let ty = self.lower_ty(&call.ty);
        if !args.iter().any(|arg| self.carries(arg, &ty)) {
            return None;
        }
        owners.retain(|owner| {
            let place = owner.place();
            let held = place.and_then(|place| self.ctx.module.place_ty(self.b.func(), &place));
            held.as_ref() == Some(&ty)
        });
        self.hand(call, owners, ty).filter(Hand::is_locked)
    }

    /// Whether evaluating this runs no code of the program, always succeeds
    /// and reads no value that a call before it can have taken.
    fn is_settled(&self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::StringLit(_)
            | HirExprKind::NilLit => true,
            HirExprKind::Local(id) => match self.locals.get(id) {
                Some(LocalBinding::Direct(slot)) => !self.held_values.contains(slot),
                Some(LocalBinding::CapturedField { .. }) => true,
                _ => false,
            },
            HirExprKind::TupleIndex { receiver, .. } => self.is_settled(receiver),
            HirExprKind::Tuple(parts) => parts.iter().all(|part| self.is_settled(part)),
            _ => false,
        }
    }

    fn hand(&self, call: &HirExpr, owners: Vec<Owner>, ty: MirType) -> Option<Hand> {
        let mut collections = Vec::new();
        self.collections(&ty, &mut Vec::new(), &mut collections);
        (1..=MAX_COLLECTIONS)
            .contains(&collections.len())
            .then_some(Hand {
                call: &raw const call.ty,
                owners,
                ty,
                collections,
            })
    }

    /// The call that gets the value of `root` when nothing reads `root` later.
    fn last_reader<'e>(
        &mut self,
        value: &'e HirExpr,
        root: SemaLocalId,
        ty: &MirType,
    ) -> Option<&'e HirExpr> {
        if let HirExprKind::Propagate(inner) | HirExprKind::ForceUnwrap(inner) = &value.kind {
            return self.last_reader(inner, root, ty);
        }
        let (args, takes) = operands(value)?;
        let mut readers = args.iter().filter(|arg| mentions(arg, root) > 0);
        let first = readers.next()?;
        // In `x.first().second(1)` only the first call reads `x`.
        if readers.next().is_none()
            && let Some(inner) = self.last_reader(first, root, ty)
        {
            return Some(inner);
        }
        let mut readers = args.iter().filter(|arg| mentions(arg, root) > 0);
        (takes && readers.any(|arg| self.carries(arg, ty))).then_some(value)
    }

    /// Whether an argument has the type of the value, or is an optional one.
    fn carries(&mut self, arg: &HirExpr, ty: &MirType) -> bool {
        let found = self.lower_ty(&arg.ty);
        found == *ty || self.payload_of_optional(&found) == Some(ty)
    }

    /// Evaluate `value`. The storage of `hand` is empty from the call on.
    pub(super) fn lower_handing(&mut self, hand: Hand, value: &HirExpr) -> Operand {
        // Writing an element or an entry reads the collection around it.
        let targets = hand.owners.iter().filter(|owner| owner.place().is_none());
        let around: Vec<_> = targets.filter_map(Owner::storage).collect();
        let outer = self.hand.replace(hand);
        let new = self.lower_expr(value);
        // The call is not reached if an argument leaves the function.
        self.hand = outer;
        if self.is_live() {
            for place in around {
                self.b.emit(StatementKind::Filled(place), value.span);
            }
        }
        new
    }

    /// Call `callee`, which returns a `ret_ty`. First empty what this call
    /// takes over.
    pub(super) fn call_handing(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let hand = self.hand.take_if(|hand| std::ptr::eq(hand.call, ret_ty));
        let Some(hand) = hand else {
            return self.call_with_cleanup(callee, args, dest, span);
        };
        let mut saved = Vec::with_capacity(args.len());
        for arg in args {
            let Some(ty) = self.ctx.module.operand_ty(self.b.func(), &arg) else {
                self.emit_internal_error("missing type of an argument", span);
                return Operand::const_void();
            };
            saved.push(self.save_operand(arg, ty, span));
        }
        let args = |saved: &[LocalId]| saved.iter().copied().map(Operand::move_local).collect();
        if !hand.is_locked() {
            self.vacate(&hand, &saved, span);
            return self.call_with_cleanup(callee, args(&saved), dest, span);
        }
        let MirCallee::Direct(function) = callee else {
            return self.call_with_cleanup(callee, args(&saved), dest, span);
        };
        let (returns, leaves, done) = (self.b.new_block(), self.b.new_block(), self.b.new_block());
        let test = Operand::Const(MirConst::Returns(function));
        self.b.switch_int(test, vec![(1, returns)], leaves, span);
        self.b.switch_to_block(leaves);
        self.call_with_cleanup(callee.clone(), args(&saved), dest, span);
        self.b.goto(done, span);
        self.b.switch_to_block(returns);
        self.b.set_key_callback(true, span);
        self.vacate(&hand, &saved, span);
        self.call_into(callee, args(&saved), dest, |_, _| None, span);
        self.b.set_key_callback(false, span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        Operand::result(dest)
    }

    fn call_with_cleanup(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        span: Span,
    ) -> Operand {
        match callee {
            MirCallee::Closure(place) => self.call_closure_into(place.local, args, dest, span),
            callee => self.call_into(callee, args, dest, Self::cancel_edge, span),
        }
    }

    /// Empty each collection in the storage of `hand` that an argument holds too.
    fn vacate(&mut self, hand: &Hand, args: &[LocalId], span: Span) {
        let mut shared = Vec::new();
        for &arg in args {
            let ty = self.b.func().locals[arg.index()].ty.clone();
            let mut whole = Place::local(arg);
            if self.payload_of_optional(&ty) == Some(&hand.ty) {
                whole = whole.variant_payload(OPT_SOME_TAG, 0);
            } else if ty != hand.ty {
                continue;
            }
            shared.extend(hand.collections.iter().map(|inside| Shared {
                inside: inside.clone(),
                held: extend(whole.clone(), inside),
            }));
        }
        for owner in &hand.owners {
            self.give_up_parts(owner, &shared, span);
        }
        for place in hand.owners.iter().filter_map(Owner::storage) {
            self.b.emit(StatementKind::Vacated(place), span);
        }
    }

    fn payload_of_optional(&self, ty: &MirType) -> Option<&MirType> {
        let MirType::Enum(id) = ty else { return None };
        match self.ctx.module.enum_def(*id)?.variants.as_slice() {
            [none, some] if none.fields.is_empty() && some.tag == OPT_SOME_TAG => {
                some.fields.first()
            }
            _ => None,
        }
    }

    /// The way to every collection and text inside a value, without objects.
    fn collections(
        &self,
        ty: &MirType,
        path: &mut Vec<Projection>,
        out: &mut Vec<Vec<Projection>>,
    ) {
        // One more than the limit is enough to know.
        if out.len() > MAX_COLLECTIONS {
            return;
        }
        let mut visit = |step, ty: &MirType| {
            path.push(step);
            self.collections(ty, path, out);
            path.pop();
        };
        match ty {
            MirType::String | MirType::Array(_) | MirType::Dict(..) | MirType::Set(_) => {
                out.push(path.clone());
            }
            MirType::Struct(id) => {
                let fields = self.ctx.module.struct_def(*id).map(|def| &def.fields);
                for (index, field) in fields.into_iter().flatten().enumerate() {
                    visit(Projection::Field(index), &field.ty);
                }
            }
            MirType::Tuple(items) => {
                for (index, item) in items.iter().enumerate() {
                    visit(Projection::Field(index), item);
                }
            }
            MirType::Enum(_) => {
                if let Some(item) = self.payload_of_optional(ty) {
                    let step = Projection::VariantPayload {
                        tag: OPT_SOME_TAG,
                        field: 0,
                    };
                    visit(step, item);
                }
            }
            _ => {}
        }
    }
}

fn in_object(place: &Place) -> bool {
    let crosses = |step: &Projection| matches!(step, Projection::ClassField(_));
    place.projections.iter().any(crosses)
}

/// The variable that an assignment changes, wholly or in part.
fn root(target: &HirAssignTarget) -> Option<SemaLocalId> {
    let mut at = match target {
        HirAssignTarget::Local(id) => return Some(*id),
        HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
            receiver.as_ref()
        }
        HirAssignTarget::Tuple(_) | HirAssignTarget::Wildcard => return None,
    };
    loop {
        at = match &at.kind {
            HirExprKind::Local(id) => return Some(*id),
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::Index { receiver, .. } => receiver,
            _ => return None,
        };
    }
}

/// How often the text of `expr` names a variable.
fn mentions(expr: &HirExpr, local: SemaLocalId) -> usize {
    let mut count = 0;
    visit_expr(expr, &mut |expr: &HirExpr| {
        count += usize::from(matches!(expr.kind, HirExprKind::Local(id) if id == local));
        true
    });
    count
}

/// What a call evaluates before it runs, in order, and whether it calls a
/// function of the program that can take over a value.
fn operands(expr: &HirExpr) -> Option<(Vec<&HirExpr>, bool)> {
    let HirExprKind::Call {
        callee,
        receiver,
        target,
        args,
    } = &expr.kind
    else {
        return None;
    };
    let takes = match target {
        CallTarget::Direct { def_id, .. } => WellKnown::from_def_id(*def_id).is_none(),
        CallTarget::TraitConformance { .. }
        | CallTarget::GenericTrait { .. }
        | CallTarget::Indirect => true,
        // Each part of a new value has its own storage.
        CallTarget::StructInit { .. }
        | CallTarget::StructCopy { .. }
        | CallTarget::EnumVariant { .. }
        | CallTarget::ClassInit { .. } => return None,
        _ => false,
    };
    let first = callee.as_deref().into_iter().chain(receiver.as_deref());
    Some((first.chain(args).collect(), takes))
}
