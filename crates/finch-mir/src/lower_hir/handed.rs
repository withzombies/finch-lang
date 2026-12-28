//! Hand the value that an assignment replaces to a call that makes the new one.
//!
//! In `page = page.adding(item)` the variable still holds the page while
//! `adding` runs, so a collection inside has two owners and is copied. After
//! the last read of the variable, its value is only needed by the call. So
//! the variable gives up each collection that an argument holds too.
//!
//! Nobody else can read a plain local, and every way out of the function that
//! does not store a new value leaves the variable unread. Storage in an object
//! is different. Others can look at a field of a class or an actor, at a
//! variable that a closure changes, and after a cancellation at what a mutex
//! holds. Such storage gives up its value only if everything that runs until
//! the new one is stored is quiet: it comes back and does not look there. Only
//! the finished module can tell. So the code asks with [`MirConst::IsQuiet`],
//! and [`crate::passes`] answers. A cancellation from outside waits meanwhile.
//!
//! [`StatementKind::Vacated`] tells the verifier what gave up its value. It
//! checks on all paths that nobody reads it.

use std::collections::BTreeSet;

use finch_diagnostics::Span;
use finch_sema::hir::{CallTarget, HirAssignTarget};
use finch_sema::updates::assigns_locals;
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId, Ty};

use super::assignment::Target;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::owners::{Owner, Shared, extend};
use super::types::OPT_SOME_TAG;
use crate::ir::{
    BlockId, LocalId, MirCallee, MirConst, MirType, Operand, Place, Projection, StatementKind,
};

mod parts;

pub(super) use parts::Root;
use parts::maps_optional;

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
    /// The number of the question whether everything until the new value is
    /// stored is quiet. Storage that nobody else can reach needs no answer.
    question: Option<u32>,
}

/// The questions of a function whose storage has no new value yet.
#[derive(Default)]
pub(super) struct Questions {
    asked: u32,
    open: Vec<u32>,
    /// The next question, asked before the assignment with this span.
    given: Option<(Span, u32)>,
}

impl FnLowerer<'_, '_> {
    /// The call in `value` that can take over what `target` holds.
    pub(super) fn hand_for(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        value: &HirExpr,
    ) -> Option<Hand> {
        let (root, ty) = self.last_owner(target, place, value, 0)?;
        let call = self.last_reader(value, &root, &ty)?;
        let once = root.mentions(value) == 1 && !maps_optional(call);
        if once && self.last_use_moves(place, &ty) {
            return None;
        }
        self.hand((&call.ty, value.span), vec![Owner::new(place.clone())], ty)
    }

    /// The operator in `target += value`, if it is a call that can take over
    /// what `target` holds. The type of `value` tells which call it is. A call
    /// inside `value` can have the same one, so evaluate `value` first.
    pub(super) fn hand_for_compound(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        value: &HirExpr,
    ) -> Option<Hand> {
        let (root, ty) = self.last_owner(target, place, value, 1)?;
        if root.mentions(value) == 0 && self.last_use_moves(place, &ty) {
            return None;
        }
        self.hand((&value.ty, value.span), vec![Owner::new(place.clone())], ty)
    }

    /// Whether a variable that is read once gives its value away without this,
    /// if no branch comes between the read and the call.
    fn last_use_moves(&self, place: &Target, ty: &MirType) -> bool {
        matches!(place, Target::Store(storage) if storage.is_local())
            && !ty.release_is_observable(&self.ctx.module)
    }

    /// The variable or the field around `target` and the type of what it holds
    /// there, if it can give that up. The assignment reads it `more` times
    /// beside `value`.
    fn last_owner<'e>(
        &mut self,
        target: &'e HirAssignTarget,
        place: &Target,
        value: &HirExpr,
        more: usize,
    ) -> Option<(Root<'e>, MirType)> {
        let (Target::Store(storage)
        | Target::Dictionary {
            container: storage, ..
        }) = place
        else {
            return None;
        };
        let root = Root::of(target)?;
        if !storage.is_in_object() {
            // A field in an initializer has its own slot, which can be empty.
            let Root::Local(id) = root else { return None };
            let direct = matches!(self.locals.get(&id), Some(LocalBinding::Direct(slot)) if *slot == storage.local);
            let whole = storage.is_local() && matches!(place, Target::Store(_));
            if !direct
                || assigns_locals(value)
                || whole && more == 0 && !self.is_initialized(id, value)
            {
                return None;
            }
        }
        let mut ty = self.ctx.module.place_ty(self.b.func(), storage)?;
        if let Target::Dictionary { .. } = place {
            let MirType::Dict(_, value) = ty else {
                return None;
            };
            ty = *value;
        }
        Some((root, ty))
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
        let ty = self.lower_ty(&call.ty);
        let held = |id: &&SemaLocalId| {
            let binding = self.locals.get(id);
            matches!(binding, Some(LocalBinding::Direct(slot)) if self.held_values.contains(slot))
        };
        let held: BTreeSet<_> = self.locals.keys().filter(held).copied().collect();
        // In a chain, the first call gets the value.
        let mut readers = held.into_iter().map(Root::Local);
        call = readers.find_map(|root| self.last_reader(call, &root, &ty))?;
        owners.retain(|owner| {
            let place = owner.place();
            let held = place.and_then(|place| self.ctx.module.place_ty(self.b.func(), &place));
            held.as_ref() == Some(&ty)
        });
        self.hand((&call.ty, call.span), owners, ty)
            .filter(|hand| hand.question.is_some())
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
            HirExprKind::If { .. } => {
                let values = expr.changed_literal();
                values.is_some_and(|values| values.into_iter().all(|value| self.is_settled(value)))
            }
            _ => false,
        }
    }

    fn hand(&mut self, (call, span): (&Ty, Span), owners: Vec<Owner>, ty: MirType) -> Option<Hand> {
        let mut collections = Vec::new();
        self.collections(&ty, &mut Vec::new(), &mut collections);
        if !(1..=MAX_COLLECTIONS).contains(&collections.len()) {
            return None;
        }
        let mut storage = owners.iter().filter_map(Owner::storage);
        let question = storage.any(|place| place.is_in_object()).then(|| {
            let given = self.questions.given.take_if(|given| given.0 == span);
            given.map_or_else(|| self.new_question(), |given| given.1)
        });
        Some(Hand {
            call: std::ptr::from_ref(call),
            owners,
            ty,
            collections,
            question,
        })
    }

    /// The call that gets the value of `root` when nothing reads `root` later.
    fn last_reader<'e>(
        &mut self,
        value: &'e HirExpr,
        root: &Root<'_>,
        ty: &MirType,
    ) -> Option<&'e HirExpr> {
        if let HirExprKind::Propagate(inner) | HirExprKind::ForceUnwrap(inner) = &value.kind {
            return self.last_reader(inner, root, ty);
        }
        // `.some(call)` makes the new value after the call and reads nothing.
        if let HirExprKind::Call {
            target: CallTarget::EnumVariant { .. },
            args,
            ..
        } = &value.kind
            && let [inner] = args.as_slice()
        {
            return self.last_reader(inner, root, ty);
        }
        let (args, takes) = self.operands(value)?;
        let mut readers = args.iter().filter(|arg| root.mentions(arg) > 0);
        let first = readers.next()?;
        // In `x.first().second(1)` only the first call reads `x`.
        if readers.next().is_none()
            && let Some(inner) = self.last_reader(first, root, ty)
        {
            return Some(inner);
        }
        let mut readers = args.iter().filter(|arg| root.mentions(arg) > 0);
        (takes && readers.any(|arg| self.carries(arg, ty))).then_some(value)
    }

    /// Whether an argument has the type of the value, or is an optional one.
    fn carries(&mut self, arg: &HirExpr, ty: &MirType) -> bool {
        let found = self.lower_ty(&arg.ty);
        found == *ty || self.payload_of_optional(&found) == Some(ty)
    }

    /// Evaluate `value`. The storage of `hand` is empty from the call on.
    pub(super) fn lower_handing(&mut self, hand: Hand, value: &HirExpr) -> Operand {
        self.while_handing(hand, value.span, |this| this.lower_expr(value))
    }

    /// Run `make`, which emits the call that takes over the storage of `hand`.
    pub(super) fn while_handing(
        &mut self,
        hand: Hand,
        span: Span,
        make: impl FnOnce(&mut Self) -> Operand,
    ) -> Operand {
        // Writing an element or an entry reads the collection around it.
        let targets = hand.owners.iter().filter(|owner| owner.place().is_none());
        let around: Vec<_> = targets.filter_map(Owner::storage).collect();
        let outer = self.hand.replace(hand);
        let questions = self.open_questions();
        let new = make(self);
        // The call is not reached if an argument leaves the function.
        self.hand = outer;
        if self.is_live() {
            for place in around {
                self.b.emit(StatementKind::Filled(place), span);
            }
        } else {
            self.questions.open.truncate(questions);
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
        match hand.question {
            None => self.vacate(&hand, &saved, span),
            Some(question) => {
                self.questions.open.push(question);
                self.if_quiet(question, span, |this| {
                    this.b.set_key_callback(true, span);
                    this.vacate(&hand, &saved, span);
                });
            }
        }
        let args = saved.into_iter().map(Operand::move_local).collect();
        self.call_with_cleanup(callee, args, dest, span)
    }

    /// The same for `map` and `andThen` of an optional, which call the closure
    /// themselves. Ask before they look at the optional, since the storage
    /// gets a new value in either case.
    pub(super) fn hand_for_closure(&mut self, ret_ty: &Ty, span: Span) -> Option<Hand> {
        let hand = self.hand.take_if(|hand| std::ptr::eq(hand.call, ret_ty))?;
        if let Some(question) = hand.question {
            self.questions.open.push(question);
            self.if_quiet(question, span, |this| this.b.set_key_callback(true, span));
        }
        Some(hand)
    }

    /// Right before the closure gets what is inside the optional in `held`.
    pub(super) fn hand_to_closure(&mut self, hand: &Hand, held: LocalId, span: Span) {
        match hand.question {
            None => self.vacate(hand, &[held], span),
            Some(question) => {
                self.if_quiet(question, span, |this| this.vacate(hand, &[held], span));
            }
        }
    }

    fn new_question(&mut self) -> u32 {
        self.questions.asked += 1;
        self.questions.asked
    }

    /// Go on at `quiet` if the assignment with this span, which follows there,
    /// can give up its storage. The answer is no if it does not ask itself.
    pub(super) fn ask_ahead(&mut self, assignment: Span, quiet: BlockId, other: BlockId) {
        let question = self.new_question();
        self.questions.given = Some((assignment, question));
        let asks = Operand::Const(MirConst::IsQuiet(question));
        self.b.switch_int(asks, vec![(1, quiet)], other, assignment);
    }

    /// How many questions are open. Pass it to [`Self::end_quiet`].
    pub(super) fn open_questions(&self) -> usize {
        self.questions.open.len()
    }

    /// The storage of all hands since there were `before` has its new value.
    pub(super) fn end_quiet(&mut self, before: usize, span: Span) {
        for question in self.questions.open.split_off(before).into_iter().rev() {
            if self.is_live() {
                self.if_quiet(question, span, |this| {
                    this.b.set_key_callback(false, span);
                });
            }
        }
    }

    /// Emit code that only runs if the answer to `question` is yes.
    fn if_quiet(&mut self, question: u32, span: Span, emit: impl FnOnce(&mut Self)) {
        let (quiet, next) = (self.b.new_block(), self.b.new_block());
        let asks = Operand::Const(MirConst::IsQuiet(question));
        self.b.switch_int(asks, vec![(1, quiet)], next, span);
        self.b.switch_to_block(quiet);
        emit(self);
        self.b.goto(next, span);
        self.b.switch_to_block(next);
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
}
