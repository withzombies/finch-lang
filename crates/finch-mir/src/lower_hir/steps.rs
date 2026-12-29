//! Find the updates inside an expression before lowering any of it.
//!
//! [`super::rebuild`] evaluates the result in two phases. It has to know in
//! advance where each update starts, also inside calls that the caller
//! evaluates itself. Analyze the whole expression once and keep the result.

use finch_sema::hir::HirAssignTarget;
use finch_sema::updates::{
    KeepsOld, Rebuild, Update, UpdateKind, call_inputs, keeps_old, rebuild, source, update,
};
use finch_sema::{HirExpr, HirExprKind, LocalId as SemaLocalId};

use super::assignment::Target;
use super::fn_lower::FnLowerer;
use super::inline::Inlined;
use crate::ir::MirType;

/// Calls to look into for one expression. Their depth does not bound their
/// number, because each body can contain several more. Any further ones are
/// ordinary calls.
const MAX_CALLS: usize = 32;

/// How to evaluate an expression.
pub(super) struct Step<'e> {
    pub expr: &'e HirExpr,
    /// Where each update that can reuse storage starts.
    pub origins: Vec<Origin>,
    /// The result contains what a function of the program made of a collection.
    /// That function has no update here that the caller could apply itself.
    pub passes_on: bool,
    pub work: Work<'e>,
}

pub(super) enum Work<'e> {
    /// An ordinary expression without a pending update.
    Value,
    /// An update and the expression for the old value.
    Update(Update<'e>, Box<Step<'e>>),
    Parts {
        whole: Rebuild<'e>,
        base: Option<Box<Step<'e>>>,
        /// In the order of `whole.parts`.
        parts: Vec<Step<'e>>,
    },
    /// A call with an update in its body.
    Call(Inlined<'e>, Box<Step<'e>>),
}

/// Where the first update of a chain reads its collection.
#[derive(Clone, Copy)]
pub(super) struct Origin {
    pub local: Option<SemaLocalId>,
    /// The collection is only a part of the value in that variable.
    pub inner: bool,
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

/// The calls around an expression and how many more to look into.
struct Limits {
    /// Nothing that a key's own `==` or `hash` can reach holds the value.
    keys_are_apart: bool,
    depth: usize,
    calls: usize,
}

impl<'pkg> FnLowerer<'_, 'pkg> {
    pub(super) fn steps<'e>(&mut self, expr: &'e HirExpr) -> Step<'e>
    where
        'pkg: 'e,
    {
        self.steps_with(expr, false)
    }

    /// Only `x = x.inserting(...)` can use this exception. Applying a whole
    /// chain here could reorder key callbacks relative to later operands.
    pub(super) fn assignment_steps<'e>(
        &mut self,
        target: &HirAssignTarget,
        place: &Target,
        expr: &'e HirExpr,
    ) -> Step<'e>
    where
        'pkg: 'e,
    {
        if let (HirAssignTarget::Local(id), Target::Store(at)) = (target, place)
            && let Some(insert) = update(expr)
            && insert.kind == UpdateKind::DictInsert
            && matches!(insert.receiver.kind, HirExprKind::Local(old) if old == *id)
            && self.can_take_local_dictionary(at)
            && !insert.operands.assign_locals()
        {
            return self.steps_with(expr, true);
        }
        self.steps(expr)
    }

    /// A key callback cannot read storage behind the lock its task holds.
    /// Cancellation from outside waits for it.
    pub(super) fn steps_under_lock<'e>(&mut self, expr: &'e HirExpr) -> Step<'e>
    where
        'pkg: 'e,
    {
        self.steps_with(expr, true)
    }

    fn steps_with<'e>(&mut self, expr: &'e HirExpr, keys_are_apart: bool) -> Step<'e>
    where
        'pkg: 'e,
    {
        let mut limits = Limits {
            keys_are_apart,
            depth: 0,
            calls: MAX_CALLS,
        };
        self.step(expr, &mut limits)
    }

    fn step<'e>(&mut self, expr: &'e HirExpr, limits: &mut Limits) -> Step<'e>
    where
        'pkg: 'e,
    {
        let step = |origins, passes_on, work| Step {
            expr,
            origins,
            passes_on,
            work,
        };
        if let Some(update) = update(expr) {
            let collection = self.resolve_ty(&update.receiver.ty);
            match keeps_old(update.kind, &collection, &*self.ctx) {
                Some(KeepsOld::Key(_)) if limits.keys_are_apart => {}
                Some(_) => return step(Vec::new(), false, Work::Value),
                None => {}
            }
            let old = self.step(update.receiver, limits);
            let origins = if old.origins.is_empty() {
                vec![Origin::of(update.receiver)]
            } else {
                old.origins.clone()
            };
            return step(origins, old.passes_on, Work::Update(update, Box::new(old)));
        }
        if let Some(whole) = rebuild(expr) {
            let base = whole.base.map(|base| Box::new(self.step(base, limits)));
            let parts: Vec<_> = whole
                .parts
                .iter()
                .map(|(_, part)| self.step(part, limits))
                .collect();
            let all = || base.as_deref().into_iter().chain(&parts);
            let origins = all().flat_map(|part| &part.origins).copied().collect();
            let passes_on = all().any(|part| part.passes_on);
            return step(origins, passes_on, Work::Parts { whole, base, parts });
        }
        if let Some((inlined, body)) = self.step_into(expr, limits) {
            // Name the caller's variables instead of the parameters.
            let origin = |origin: &Origin| {
                let mut inputs = inlined.params.iter().zip(call_inputs(expr));
                let outer = inputs
                    .find(|(param, _)| Some(**param) == origin.local)
                    .map(|(_, input)| Origin::of(input));
                Origin {
                    local: outer.and_then(|outer| outer.local),
                    inner: origin.inner || outer.is_some_and(|outer| outer.inner),
                }
            };
            let origins = body.origins.iter().map(origin).collect();
            return step(origins, body.passes_on, Work::Call(inlined, Box::new(body)));
        }
        step(Vec::new(), self.passes_on(expr), Work::Value)
    }

    /// Whether this gives a collection from a variable to a function of the
    /// program, which returns one.
    fn passes_on(&mut self, call: &HirExpr) -> bool {
        let Some((inputs, true)) = self.operands(call) else {
            return false;
        };
        self.has_collection(call)
            && inputs
                .iter()
                .any(|input| source(input).is_some() && self.has_collection(input))
    }

    fn has_collection(&mut self, expr: &HirExpr) -> bool {
        let ty = self.lower_ty(&expr.ty);
        self.contains_collection(&ty)
    }

    /// Text is a value of its own, and usually short.
    fn contains_collection(&self, ty: &MirType) -> bool {
        match ty {
            MirType::Array(_) | MirType::Dict(..) | MirType::Set(_) => true,
            MirType::Struct(id) => {
                let fields = self.ctx.module.struct_def(*id).map(|def| &def.fields);
                let mut fields = fields.into_iter().flatten();
                fields.any(|field| self.contains_collection(&field.ty))
            }
            MirType::Tuple(items) => items.iter().any(|item| self.contains_collection(item)),
            MirType::Enum(_) => {
                let item = self.payload_of_optional(ty);
                item.is_some_and(|item| self.contains_collection(item))
            }
            _ => false,
        }
    }

    /// The body of a call, if it contains an update that can reuse storage.
    fn step_into<'e>(
        &mut self,
        call: &HirExpr,
        limits: &mut Limits,
    ) -> Option<(Inlined<'e>, Step<'e>)>
    where
        'pkg: 'e,
    {
        if limits.calls == 0 {
            return None;
        }
        let inlined = self.inlined(call, limits.depth)?;
        limits.calls -= 1;
        limits.depth += 1;
        let caller = self.enter_names(&inlined);
        let body = self.step(inlined.body, limits);
        self.exchange_names(caller);
        limits.depth -= 1;
        (!body.origins.is_empty()).then_some((inlined, body))
    }
}
