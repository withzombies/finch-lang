//! The closure checker knows the invocation limit at a parameter. Region
//! analysis also knows which callbacks survive projection, assignment and
//! forwarding. Check their shared single-use obligations at the actual call.

use super::{
    Checker, ClosureId, DefId, Origin, OwnershipSummary, Pass, Roots, SemaContext, State,
    StoredFields, Ty, WellKnown,
};
use crate::hir::{CallTarget, HirExpr, HirExprKind, MaxInvocations, ParamSummary};
use crate::ids::LocalId;
use finch_diagnostics::{Diagnostic, Span};

#[cfg(any(kani, test))]
mod contracts;

pub(super) fn holds_callback(ctx: &SemaContext, ty: &Ty, path: &mut StoredFields) -> bool {
    ty.find_component(|part| match part {
        Ty::Fn { .. }
        | Ty::Param { .. }
        | Ty::SelfTy
        | Ty::AssocProj { .. }
        | Ty::Existential { .. } => true,
        Ty::Struct { .. } | Ty::Class { .. } | Ty::Enum { .. } => {
            path.any(ctx, part, |field, path| holds_callback(ctx, field, path))
        }
        _ => false,
    })
    .is_some()
}

pub(super) fn contains_callback(roots: &Roots) -> bool {
    roots.iter().any(|r| matches!(r, Origin::OneShot(_)))
}

/// Returning a parameter preserves its identity in the caller. Storing it
/// in another owner's state exposes it to arbitrarily many future calls.
/// A structured child can outlive the spawn call but still run just once.
#[cfg_attr(kani, kani::ensures(|bound| contracts::valid(usage, *bound)))]
pub(super) fn limit(usage: Option<&ParamSummary>) -> MaxInvocations {
    usage
        .filter(|s| !s.escapes || s.crosses_task || s.retains_env_in_return)
        .map_or(MaxInvocations::Many, |s| s.max_invocations)
}

/// A direct callback summary and a field-use summary describe the same
/// argument. Either can reveal a repeated call, and agreement on one
/// invocation does not mean that the callback runs twice.
pub(super) fn argument_limit(
    direct: MaxInvocations,
    through_fields: Option<MaxInvocations>,
) -> MaxInvocations {
    through_fields.map_or(direct, |calls| direct.branch_max(calls))
}

pub(super) fn receiver_limit(
    summary: Option<&OwnershipSummary>,
    def: Option<DefId>,
) -> MaxInvocations {
    match summary {
        Some(s) if !s.retains_receiver => s.receiver_invocations,
        None if def.and_then(WellKnown::from_def_id).is_some() => MaxInvocations::Zero,
        _ => MaxInvocations::Many,
    }
}

pub(super) fn tracks_callback(roots: &Roots, state: &State) -> bool {
    roots.iter().any(|r| {
        matches!(r, Origin::Input(_) | Origin::OneShot(_)) || state.input_calls.contains_key(r)
    })
}

/// The captured receiver does not have to contain a consuming callback yet.
/// Count calls on its identities in the wrapper so future writes cannot hide
/// two inner uses behind a single invocation of the wrapper.
pub(super) fn track_captured_calls(roots: &Roots, inner: &mut State) {
    for &root in roots {
        if matches!(root, Origin::Site(..) | Origin::MutableCell(_)) {
            inner.input_calls.insert(root, MaxInvocations::Zero);
        }
    }
}

pub(super) fn repeats_captured_call(roots: &Roots, inner: &State) -> bool {
    roots.iter().any(|root| {
        matches!(root, Origin::Site(..) | Origin::MutableCell(_))
            && inner.input_calls.get(root) == Some(&MaxInvocations::Many)
    })
}

pub(super) fn mark_repeated(roots: &mut Roots, span: Span) {
    if !roots.is_empty() {
        roots.insert(Origin::RepeatCalls(span.start.raw(), span.end.raw()));
    }
}

impl Checker<'_> {
    pub(super) fn bound_method_limit(
        &mut self,
        roots: &Roots,
        callee: &HirExpr,
        target: &CallTarget,
        args: &[HirExpr],
    ) -> MaxInvocations {
        if contains_callback(roots)
            && let Some(body) = &self.func.body
        {
            let targets = self.callback_targets.get_or_insert_with(|| {
                crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
            });
            if let Some(id) = targets.resolve(self.ctx, target, Some(callee), args).def
                && self
                    .ctx
                    .funcs
                    .get(&id)
                    .is_some_and(|sig| sig.owner_ty.is_some() && !sig.is_static)
            {
                return receiver_limit(self.summary(id), Some(id));
            }
        }
        MaxInvocations::ZeroOrOne
    }

    /// Merge calls across alternatives, add them in execution order. Record
    /// the path maximum at each call so early returns cannot drop its effect.
    /// The same ownership fixed point propagates it through forwarding helpers.
    fn count_input_calls(&mut self, roots: &Roots, step: MaxInvocations, state: &mut State) {
        for &origin in roots {
            let Origin::Input(id) = origin else {
                if let Some(count) = state.input_calls.get_mut(&origin) {
                    *count = count.seq(step);
                }
                continue;
            };
            let count = state
                .input_calls
                .entry(origin)
                .or_insert(MaxInvocations::Zero);
            *count = count.seq(step);
            if let Some(effect) = self.effect(id) {
                effect.invocations = effect.invocations.branch_max(*count);
            } else if self.local(id).is_some_and(|l| l.is_self) {
                let calls = &mut self.effects.receiver_invocations;
                *calls = calls.branch_max(*count);
            }
        }
    }

    /// A literal with immutable callback bindings preserves its order. A
    /// dynamic index or a mutable source keeps the conservative union.
    pub(super) fn note_callback_slots(&mut self, id: LocalId, value: &HirExpr) {
        if self.local(id).is_none_or(|l| l.is_var) {
            return;
        }
        let slots = match &value.kind {
            HirExprKind::Tuple(parts) | HirExprKind::ArrayLit(parts) => parts
                .iter()
                .map(|part| {
                    if let HirExprKind::Local(slot) = part.kind
                        && matches!(part.ty, Ty::Fn { .. })
                        && self.local(slot).is_some_and(|l| !l.is_var)
                    {
                        Some(slot)
                    } else {
                        None
                    }
                })
                .collect(),
            HirExprKind::Local(from) => self.callback_slots.get(from).cloned(),
            _ => None,
        };
        if let Some(slots) = slots {
            self.callback_slots.insert(id, slots);
        }
    }

    pub(super) fn project_callback(
        &self,
        owner: &HirExpr,
        index: usize,
        roots: &mut Roots,
        state: &State,
    ) {
        if let HirExprKind::Local(id) = owner.kind
            && let Some(slots) = self.callback_slots.get(&id)
            && let Some(slot) = slots.get(index)
            && let Some(selected) = state.values.get(slot)
        {
            roots.retain(|r| !matches!(r, Origin::OneShot(_)) || selected.contains(r));
        }
    }

    /// When this field is the only possible path to a callback, replacing
    /// it also replaces that obligation on this binding. Other references
    /// (including a copy of the old callback) keep their original history.
    pub(super) fn replace_callback_field(
        &self,
        receiver: &HirExpr,
        index: usize,
        value: &Roots,
        state: &mut State,
    ) {
        let (HirExprKind::Local(id), Ty::Class { def, .. }) = (&receiver.kind, &receiver.ty) else {
            return;
        };
        let Some(class) = self.ctx.classes.get(def) else {
            return;
        };
        if class
            .fields
            .get(index)
            .is_some_and(|field| matches!(field.ty, Ty::Fn { .. }))
            && !class.fields.iter().enumerate().any(|(other, field)| {
                index != other && holds_callback(self.ctx, &field.ty, &mut StoredFields::default())
            })
            && let Some(current) = state.values.get_mut(id)
        {
            current.retain(|r| !matches!(r, Origin::OneShot(_)));
            current.extend(value.iter().filter(|r| matches!(r, Origin::OneShot(_))));
        }
    }

    /// A literal inside a loop normally creates an independent environment
    /// each time. A binding outside the loop can still hold an older one from
    /// this site. In that case do not forget the previous invocation.
    pub(super) fn begin_callback(&self, id: ClosureId, state: &mut State) {
        if state.invoked.contains_key(&id)
            && let Some(body) = self.loops.last().and_then(|flow| flow.body)
            && !state.values.iter().any(|(local, roots)| {
                roots.contains(&Origin::OneShot(id))
                    && self
                        .local(*local)
                        .is_none_or(|binding| !body.contains_span(binding.span))
            })
        {
            state.invoked.remove(&id);
        }
    }

    fn callback_error(&mut self, at: Span, error: Diagnostic) {
        // A direct call can already have a more specific diagnostic from
        // the closure checker. Keep that diagnostic and its source labels.
        if let Pass::Diagnose(bag, _) = &self.pass
            && bag.diagnostics().iter().any(|d| {
                d.code.is_some_and(|c| c.as_str() == "E0424") && d.primary_span() == Some(at)
            })
        {
            return;
        }
        self.emit(at, "E0424", error);
    }
    pub(super) fn invoke_callback(&mut self, roots: &Roots, at: Span, state: &mut State) {
        self.count_input_calls(roots, MaxInvocations::ZeroOrOne, state);
        for root in roots {
            let Origin::OneShot(id) = root else { continue };
            if let Some(&first) = state.invoked.get(id) {
                let error = Diagnostic::error("this consuming closure may already have run")
                    .with_help(
                        "save the first result, or create a fresh object inside the callback",
                    );
                let error = if first == at {
                    error.with_primary_label(at, "another iteration can invoke the same closure")
                } else {
                    error
                        .with_primary_label(
                            at,
                            "this call could transfer the same captured value twice",
                        )
                        .with_secondary_label(first, "first possible invocation here")
                };
                self.callback_error(at, error);
            } else {
                state.invoked.insert(*id, at);
            }
        }
    }

    pub(super) fn check_callback_escape(&mut self, roots: &Roots, at: Span) {
        if contains_callback(roots) {
            self.callback_error(
                at,
                Diagnostic::error("cannot prove this consuming closure will run at most once")
                    .with_primary_label(at, "the callback can be stored or called repeatedly here")
                    .with_help(
                        "call it once locally, or create a fresh object inside the callback",
                    ),
            );
        }
    }

    pub(super) fn pass_callback(
        &mut self,
        roots: &Roots,
        at: Span,
        limit: MaxInvocations,
        state: &mut State,
    ) {
        let limit = if limit != MaxInvocations::Zero
            && roots.iter().any(|r| matches!(r, Origin::RepeatCalls(..)))
        {
            MaxInvocations::Many
        } else {
            limit
        };
        match limit {
            MaxInvocations::Many => {
                self.count_input_calls(roots, limit, state);
                self.check_callback_escape(roots, at);
            }
            MaxInvocations::ZeroOrOne => self.invoke_callback(roots, at, state),
            MaxInvocations::Zero => {}
        }
    }
}
