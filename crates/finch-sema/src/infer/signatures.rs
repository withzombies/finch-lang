//! Checks the arguments of a call against the chosen signature.

use std::collections::HashMap;

use finch_syntax::ast::{CallArg, ExprKind};

use super::{FnChecker, ResolvedCall, mentions_unbound_param, results};
use crate::collect::FuncSig;
use crate::hints;
use crate::hir::{CallNames, CallTarget, HirExpr, HirExprKind, bind_generics};
use crate::ids::TypeParamId;
use crate::ty::Ty;

impl FnChecker<'_> {
    /// Both regular calls and generated initializers can learn a closure's
    /// input type from a later argument. Check each expression once. Slots
    /// stay in source order so evaluation and ownership transfer do too.
    pub(super) fn infer_arguments<'b>(
        &mut self,
        arguments: impl ExactSizeIterator<Item = (&'b CallArg, &'b Ty)> + Clone,
        generics: &[crate::hir::HirGenericParam],
        subst: &mut HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) -> Vec<Option<HirExpr>> {
        let mut checked = Vec::with_capacity(arguments.len());
        for (arg, pattern) in arguments.clone() {
            if matches!(arg.value.kind, ExprKind::Closure { .. }) {
                checked.push(None);
                continue;
            }
            let expected = pattern.substitute(subst, self_ty);
            // `Self.Value` of a known type is a type that a literal can take.
            let expected = self.where_env.normalize(self.ctx, &expected);
            let hint = (self.has_hint(&expected) && !mentions_unbound_param(&expected, generics))
                .then_some(&expected);
            // `f([1])` says what `T` is for a parameter `Ring<T>` too.
            if hint.is_none_or(Ty::contains_infer)
                && let Some((form, native)) = self.literal_pattern(&arg.value, pattern)
            {
                let known = native.substitute(subst, self_ty);
                let known = hint.is_some().then_some(&known);
                let literal = self.check_call_arg(arg, known);
                self.unify_into_subst(&native, &literal.ty, subst);
                let wanted = pattern.substitute(subst, self_ty);
                let is_known =
                    !wanted.contains_infer() && !mentions_unbound_param(&wanted, generics);
                checked.push(Some(if is_known || literal.ty.contains_error() {
                    self.make_from_literal(form, &wanted, literal)
                } else {
                    literal
                }));
                continue;
            }
            let value = self.check_call_arg(arg, hint);
            self.unify_into_subst(pattern, &value.ty, subst);
            checked.push(Some(value));
        }

        for ((arg, pattern), slot) in arguments.zip(&mut checked) {
            if slot.is_some() {
                continue;
            }
            let mut closure_subst = subst.clone();
            for gp in generics {
                closure_subst
                    .entry(gp.id)
                    .or_insert_with(|| self.fresh_infer());
            }
            let expected = self
                .where_env
                .normalize(self.ctx, &pattern.substitute(&closure_subst, self_ty));
            let value = self.check_call_arg(arg, Some(&expected));
            self.unify_into_subst(pattern, &value.ty, subst);
            *slot = Some(value);
        }
        checked
    }

    pub(super) fn check_call_with_sig(
        &mut self,
        sig: FuncSig,
        self_ty: Option<&Ty>,
        mut target: CallTarget,
        mut subst: HashMap<TypeParamId, Ty>,
        call: ResolvedCall<'_>,
    ) -> HirExpr {
        let ResolvedCall {
            receiver: hrec,
            type_args: explicit_type_args,
            args,
            param_mapping,
            expected,
            span,
        } = call;
        crate::process_text::check_interpolation(&sig, args, param_mapping, self.bag);

        // 1. Seed explicit generic arguments.
        if !self.check_explicit_type_arg_arity(
            &sig.name,
            sig.generics.len(),
            explicit_type_args.len(),
            span,
        ) {
            return HirExpr::error(span);
        }
        subst.extend(bind_generics(&sig.generics, explicit_type_args));

        let optional_result = self.seed_call_result(expected, &sig.ret_ty, &mut subst);

        let inputs = args.iter().zip(param_mapping).map(|(arg, &pi)| {
            let param = &sig.params[pi];
            let pattern = match &param.ty {
                Ty::Array(element) if param.is_variadic => element.as_ref(),
                other => other,
            };
            (arg, pattern)
        });
        self.type_literal_sources(&sig, inputs.clone(), &mut subst, self_ty);
        let mut checked_args = self.infer_arguments(inputs, &sig.generics, &mut subst, self_ty);
        self.learn_from_conditions(&sig, &mut subst, self_ty);
        self.finish_call_result(optional_result, &mut subst);
        for (slot, &pi) in checked_args.iter_mut().zip(param_mapping) {
            *slot = slot.take().map(|value| {
                self.native_argument(&sig, &sig.params[pi].ty, value, &mut subst, self_ty)
            });
        }

        // Validate all arguments against the final substituted parameter types.
        let mut hargs = Vec::with_capacity(args.len());
        for (ai, &pi) in param_mapping.iter().enumerate() {
            let mut ha = checked_args[ai]
                .take()
                .unwrap_or_else(|| HirExpr::error(args.get(ai).map_or(span, |a| a.span)));
            let raw_pty = &sig.params[pi].ty;
            // Inference has seen all arguments. A failed argument (possibly
            // diagnosed at a local's initializer) can only explain gaps in
            // its own parameter. Preserve evidence from other arguments and
            // still report an ambiguous result type in `build<T, E>(_: [T])`.
            if !sig.generics.is_empty()
                && ha.ty.contains_error()
                && (matches!(ha.kind, HirExprKind::Local(_) | HirExprKind::Error)
                    || matches!(ha.kind, HirExprKind::ModuleLet(id)
                    if self.ctx.module_lets.get(&id).is_some_and(|ml| ml.failed_dependency()))
                    || self.bag.diagnostics().iter().any(|d| {
                        d.is_error() && d.primary_span().is_some_and(|s| ha.span.contains_span(s))
                    }))
            {
                for gp in &sig.generics {
                    if subst.get(&gp.id).is_none_or(Ty::contains_infer)
                        && mentions_unbound_param(raw_pty, std::slice::from_ref(gp))
                    {
                        subst.insert(gp.id, Ty::Error);
                    }
                }
            }
            let final_pty = self
                .where_env
                .normalize(self.ctx, &raw_pty.substitute(&subst, self_ty));
            let expected_elem = if sig.params[pi].is_variadic {
                match final_pty {
                    Ty::Array(inner) => *inner,
                    other => other,
                }
            } else {
                final_pty
            };
            if !expected_elem.contains_infer() {
                // Inference may have read this argument without its context.
                ha = self.convert_function(ha, Some(&expected_elem));
                results::complete_argument(self.ctx, &mut ha, &expected_elem);
                if !mentions_unbound_param(&expected_elem, &sig.generics) {
                    if !self.is_assignable(&expected_elem, &ha.ty)
                        && let Some(diag) = hints::argument_mismatch(
                            self.ctx,
                            &self.where_env,
                            self.module_id,
                            &sig,
                            self_ty,
                            pi,
                            &expected_elem,
                            &ha.ty,
                            args,
                            ai,
                        )
                    {
                        self.bag.emit(diag);
                    } else {
                        self.check_argument_fits(&expected_elem, &ha, &args[ai], "argument");
                    }
                } else if !matches!(ha.ty, Ty::Error | Ty::Never) {
                    // A generic parameter cannot be unified with a value of
                    // another shape, so say which shape the parameter has.
                    let label = match (&expected_elem, &ha.ty) {
                        (Ty::Fn { .. }, Ty::Fn { .. }) | (Ty::Array(_), Ty::Array(_)) => None,
                        (Ty::Fn { .. }, _) => Some("expected a function value"),
                        (Ty::Array(_), _) => Some("expected an array"),
                        _ => None,
                    };
                    if let Some(label) = label {
                        self.bag.emit(hints::argument_mismatch_plain(
                            self.ctx,
                            &expected_elem,
                            &ha.ty,
                            args[ai].span,
                            label,
                        ));
                        if let Ty::Array(elem) = &expected_elem
                            && let Ty::Param { id, .. } = elem.as_ref()
                        {
                            subst.insert(*id, Ty::Error);
                        }
                    }
                }
            }
            hargs.push(ha);
        }

        // 5b. Normalize source arguments to the callee's parameter slots.
        // A variadic tail occupies exactly one array slot in the ABI, even
        // when empty. Pack once here so direct, method and parallel calls use
        // identical argument ordering and ordinary array ownership rules.
        // A call through a requirement has the same complete argument
        // vector as a direct call. Otherwise a missing default shifts the
        // native parameters of every implementation, including witnesses.
        let needs_argument_slots = matches!(
            &target,
            CallTarget::Direct { .. }
                | CallTarget::GenericTrait { .. }
                | CallTarget::TraitConformance { .. }
                | CallTarget::ExistentialWitness { .. }
        );
        let variadic = sig.params.last().is_some_and(|p| p.is_variadic);
        if variadic || (needs_argument_slots && hargs.len() < sig.params.len()) {
            let mut full_hargs: Vec<Option<HirExpr>> = vec![None; sig.params.len()];
            let mut tail = Vec::new();
            for (ha, &pi) in hargs.into_iter().zip(param_mapping.iter()) {
                if variadic && pi + 1 == sig.params.len() {
                    tail.push(ha);
                } else if let Some(slot) = full_hargs.get_mut(pi) {
                    *slot = Some(ha);
                }
            }
            if let (Some(p), Some(slot)) = (sig.params.last(), full_hargs.last_mut())
                && p.is_variadic
            {
                let ty = self
                    .where_env
                    .normalize(self.ctx, &p.ty.substitute(&subst, self_ty));
                *slot = Some(HirExpr {
                    kind: HirExprKind::ArrayLit(tail),
                    ty,
                    span,
                });
            }
            let mut ordered = Vec::with_capacity(sig.params.len());
            for (pi, slot) in full_hargs.into_iter().enumerate() {
                if let Some(ha) = slot {
                    ordered.push(ha);
                } else {
                    let p = &sig.params[pi];
                    let pty = self
                        .where_env
                        .normalize(self.ctx, &p.ty.substitute(&subst, self_ty));
                    let default_hir = if let Some(cv) = &p.default_const {
                        HirExpr::from_const(cv, pty, span)
                    } else {
                        // Its declaration has the error, or this call stands
                        // in a constant, which cannot call the function.
                        HirExpr {
                            kind: HirExprKind::Error,
                            ty: pty,
                            span,
                        }
                    };
                    ordered.push(default_hir);
                }
            }
            hargs = ordered;
        }

        // The checker knows the owner even when it cannot be recovered
        // from the result or argument types (e.g. Factory<Int>.name()).
        if let CallTarget::Direct {
            static_receiver, ..
        } = &mut target
            && hrec.is_none()
            && let Some(owner) = &sig.owner_ty
        {
            let resolved = self
                .where_env
                .normalize(self.ctx, &owner.substitute(&subst, self_ty));
            *static_receiver = Some(Box::new(resolved));
        }
        let resolved_targs = self.validate_callable(&sig, &subst, self_ty, span);
        if resolved_targs.iter().any(Ty::is_error) {
            return HirExpr::error(span);
        }

        match &mut target {
            CallTarget::Direct {
                type_args,
                static_receiver,
                ..
            } => {
                *type_args = resolved_targs;
                if sig.is_static
                    && let Some(owner) = static_receiver.as_deref()
                {
                    self.check_static_bounds(&sig, owner, &subst, span);
                }
            }
            CallTarget::TraitConformance { type_args, .. }
            | CallTarget::GenericTrait { type_args, .. } => {
                *type_args = resolved_targs;
            }
            _ => {}
        }

        let ret_ty = self
            .where_env
            .normalize(self.ctx, &sig.ret_ty.substitute(&subst, self_ty));

        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: hrec.map(Box::new),
                target,
                args: hargs,
                names: CallNames::default(),
            },
            ty: ret_ty,
            span,
        }
    }
}
