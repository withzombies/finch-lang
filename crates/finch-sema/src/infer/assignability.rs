//! Whether a value fits where a type is expected, and what its bounds need.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, Span, TextEdit, codes};

use super::{FnChecker, mentions_unbound_param, ty_matches_with_infer, wrapping};
use crate::collect::FuncSig;
use crate::hints::{self, WithHint};
use crate::hir::{HirExpr, HirExprKind};
use crate::ids::{TypeParamId, WellKnown};
use crate::traits::satisfies_trait;
use crate::ty::Ty;
use crate::type_bounds::Unmet;

impl FnChecker<'_> {
    pub(super) fn check_static_bounds(
        &mut self,
        sig: &FuncSig,
        owner: &Ty,
        subst: &HashMap<TypeParamId, Ty>,
        span: Span,
    ) {
        for param in sig.outer_generics(self.ctx) {
            if !subst.contains_key(&param.id) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer generic type parameter `{}` for `{}`",
                        param.name, sig.callable_key
                    ))
                    .with_code(codes::E0367)
                    .with_primary_label(span, "supply the type arguments before the dot"),
                );
            }
        }
        if let Some((def, args)) = owner.nominal() {
            let params = self.ctx.nominal_generics(def).to_vec();
            self.check_generic_param_bounds(&self.ctx.def_name(def), &params, &args, span);
        }
    }

    /// Both calling a function and storing a reference to it require a
    /// concrete specialization satisfying its owner and method constraints.
    pub(super) fn validate_callable(
        &mut self,
        sig: &FuncSig,
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
        span: Span,
    ) -> Vec<Ty> {
        self.check_inherent_impl_bounds(sig, subst, self_ty, span);
        let mut resolved = Vec::with_capacity(sig.generics.len());
        for gp in &sig.generics {
            match subst.get(&gp.id) {
                Some(ty) if !ty.contains_infer() && !self.unbound_parameter(gp.id, ty) => {
                    resolved.push(ty.clone());
                }
                _ => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer generic type parameter `{}` in call to `{}`",
                            gp.name, sig.callable_key
                        ))
                        .with_code(codes::E0367)
                        .with_primary_label(
                            span,
                            format!(
                                "type parameter `{}` is ambiguous. Add a type annotation or pass a typed factory",
                                gp.name
                            ),
                        )
                        .with_hint(
                            mentions_unbound_param(&sig.ret_ty, std::slice::from_ref(gp)).then_some(
                                "name the result with its type before using it, as in `let value: Result<Item, JsonError> = json.decode(text)`",
                            ),
                        ),
                    );
                    resolved.push(Ty::Error);
                }
            }
        }
        if !resolved.is_empty() {
            self.check_generic_param_bounds(
                &sig.callable_key.to_string(),
                &sig.generics,
                &resolved,
                span,
            );
        }

        let owner_predicates = sig
            .impl_id
            .and_then(|id| self.ctx.impls.get(&id))
            .filter(|owner| owner.trait_def.is_none())
            .into_iter()
            .flat_map(|owner| &owner.where_predicates);
        for pred in owner_predicates.chain(&sig.where_predicates) {
            let env = &self.where_env;
            let Some(unmet) = self.ctx.unmet_condition(pred, subst, self_ty, env) else {
                continue;
            };
            let (part, wanted) = match &unmet {
                Unmet::Equal { found, .. } => (&found.0, WellKnown::Iterable.def_id()),
                Unmet::Bound {
                    found, trait_def, ..
                } => (found, *trait_def),
            };
            if crate::ranges::report_walk(self.ctx, part, wanted, span, self.bag) {
                continue;
            }
            let error = match &unmet {
                Unmet::Equal { written, found } => {
                    let [left, right] = [&found.0, &found.1].map(|ty| self.ctx.display_ty(ty));
                    Diagnostic::error(format!(
                        "`where` equality constraint not satisfied in call to `{}`: `{}` = `{left}` does not equal `{}` = `{right}`",
                        sig.callable_key,
                        self.ctx.display_ty(written.0),
                        self.ctx.display_ty(written.1),
                    ))
                    .with_code(codes::E0369)
                    .with_primary_label(span, format!("expected `{left}` == `{right}`"))
                }
                Unmet::Bound {
                    written,
                    found,
                    trait_def,
                } => {
                    let error = Diagnostic::error(format!(
                        "`where` bound not satisfied in call to `{}`: `{}` (`{}`) does not conform to `{}`",
                        sig.callable_key,
                        self.ctx.display_ty(written),
                        self.ctx.display_ty(found),
                        self.ctx.def_name(*trait_def),
                    ))
                    .with_code(codes::E0369);
                    self.ctx
                        .explain_missing(error, span, found, *trait_def, env)
                }
            };
            self.bag.emit(error);
        }

        resolved
    }

    /// A recursive call can forward the enclosing function's own T. A
    /// same-ID placeholder from the callee alone supplies no evidence.
    pub(super) fn unbound_parameter(&self, parameter: TypeParamId, actual: &Ty) -> bool {
        matches!(actual, Ty::Param { id, .. } if *id == parameter && !self.type_params.bounds.contains_key(id))
    }

    pub(super) fn unify_into_subst(
        &self,
        pat: &Ty,
        actual: &Ty,
        subst: &mut HashMap<TypeParamId, Ty>,
    ) {
        if actual.is_error() || matches!(actual, Ty::Infer(_)) {
            return;
        }
        match (pat, actual) {
            (Ty::Param { id, .. }, _) if self.unbound_parameter(*id, actual) => {}
            (Ty::Param { id, .. }, act) => {
                // A contextual result can be partial. For instance, `f { g() }?`
                // supplies `Result<_, E>` before the body establishes both
                // types. Use the actual result so propagation checks its error
                // against E. A complete binding stays fixed for later arguments.
                subst
                    .entry(*id)
                    .and_modify(|bound| {
                        if bound.contains_infer() && !act.contains_infer() {
                            *bound = act.clone();
                        }
                    })
                    .or_insert_with(|| act.clone());
            }
            _ => {
                pat.all_parts(actual, &mut |p, a| {
                    self.unify_into_subst(p, a, subst);
                    true
                });
            }
        }
    }

    /// Whether a value can stand where another type is expected without a
    /// conversion. Errors and diverging paths fit anywhere.
    pub(super) fn is_assignable(&self, expected: &Ty, actual: &Ty) -> bool {
        let expected = self.where_env.normalize(self.ctx, expected);
        let actual = self.where_env.normalize(self.ctx, actual);
        expected.is_error()
            || actual.is_error()
            || actual.is_never()
            || matches!(expected, Ty::Infer(_))
            || ((expected.contains_infer() || expected.contains_error() || actual.contains_error())
                && ty_matches_with_infer(&expected, &actual))
            || self.where_env.are_equal(self.ctx, &expected, &actual)
    }

    pub(super) fn check_assignable(
        &mut self,
        expected: &Ty,
        actual: &Ty,
        span: Span,
        context: &str,
    ) {
        self.check_assignable_or(expected, actual, span, context, Vec::new());
    }

    /// `edits` would repair a mismatch between `T?` and `T`.
    pub(super) fn check_assignable_or(
        &mut self,
        expected: &Ty,
        actual: &Ty,
        span: Span,
        context: &str,
        edits: Vec<TextEdit>,
    ) {
        let ne = self.where_env.normalize(self.ctx, expected);
        let na = self.where_env.normalize(self.ctx, actual);
        // Another diagnostic explains a type with an error.
        if self.is_assignable(&ne, &na) || ne.contains_error() || na.contains_error() {
            return;
        }
        // Existential boxing coercion: concrete `T` -> `any Trait [& Send]`!
        if let Ty::Existential { traits, is_send } = &ne {
            // Narrowing an existing box projects its witness table. It does
            // not require the erased type itself to implement Self methods.
            // For any other trait the box needs an implementation, as a value.
            let held = match &na {
                Ty::Existential { traits, .. } => crate::traits::erased_bounds(self.ctx, traits),
                _ => vec![],
            };
            let all_traits = traits
                .iter()
                .all(|&t| held.contains(&t) || satisfies_trait(self.ctx, &na, t, &self.where_env));
            let send_ok = !*is_send
                || satisfies_trait(self.ctx, &na, WellKnown::Send.def_id(), &self.where_env);
            if all_traits && send_ok {
                return;
            }
            if all_traits && !send_ok {
                let error = Diagnostic::error(format!(
                    "cannot erase `{}` to `{}`: type does not conform to `Send`",
                    self.ctx.display_ty(&na),
                    self.ctx.display_ty(&ne)
                ))
                .with_code(codes::E0370)
                .with_primary_label(span, "erased existential requires `Send`");
                self.bag
                    .emit(self.ctx.explain_missing_send(error, &na, &self.where_env));
                return;
            }
        }

        // Helpful message when returning plain `T` from a function expecting `Result<T, E>`!
        if let Ty::Result { ok, .. } = &ne
            && self.where_env.are_equal(self.ctx, ok, &na)
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "type mismatch in {context}: expected `{}`, found `{}` (Finch does not implicitly wrap values in `.ok(...)`)",
                    self.ctx.display_ty(&ne),
                    self.ctx.display_ty(&na)
                ))
                .with_code(codes::E0371)
                .with_primary_label(span, format!("wrap with `.ok(...)` to return `{}`", self.ctx.display_ty(&ne))),
            );
            return;
        }

        // During propagation only the error may be known. Name the
        // conflicting payload rather than printing a solver variable.
        let (part, expected, actual) = match (&ne, &na) {
            (Ty::Result { ok, err }, Ty::Result { err: found, .. })
                if matches!(ok.as_ref(), Ty::Infer(_)) && !err.contains_infer() =>
            {
                ("error type ", err.as_ref(), found.as_ref())
            }
            (Ty::Result { ok, err }, Ty::Result { ok: found, .. })
                if matches!(err.as_ref(), Ty::Infer(_)) && !ok.contains_infer() =>
            {
                ("success type ", ok.as_ref(), found.as_ref())
            }
            _ => ("", &ne, &na),
        };
        let payload =
            matches!(&ne, Ty::Optional(inner) if self.where_env.are_equal(self.ctx, inner, &na));
        let optional =
            matches!(&na, Ty::Optional(inner) if self.where_env.are_equal(self.ctx, inner, &ne));
        let (error, detail) = self.mismatch(expected, actual, part, context);
        let error = match &ne {
            Ty::Existential { traits, .. } => {
                let env = &self.where_env;
                let missing = traits
                    .iter()
                    .find(|t| !satisfies_trait(self.ctx, &na, **t, env));
                match missing {
                    Some(&bound) => self.ctx.explain_missing(error, span, &na, bound, env),
                    None => error.with_primary_label(span, detail),
                }
            }
            _ => error.with_primary_label(span, detail),
        };
        let error = error.with_hint(hints::duration(expected, actual));
        self.bag
            .emit(wrapping::explain(error, &ne, payload, optional, edits));
    }
}

impl FnChecker<'_> {
    /// The error without a label, and the text for it.
    pub(super) fn mismatch(
        &self,
        expected: &Ty,
        actual: &Ty,
        part: &str,
        context: &str,
    ) -> (Diagnostic, String) {
        let detail = format!(
            "expected {part}`{}`, found `{}`",
            self.ctx.display_ty(expected),
            self.ctx.display_ty(actual)
        );
        let error = Diagnostic::error(format!("type mismatch in {context}: {detail}"))
            .with_code(codes::E0371);
        (error, detail)
    }
}

pub(super) fn is_absent_literal(value: &HirExpr) -> bool {
    matches!(value.kind, HirExprKind::NilLit)
        || matches!(value.kind, HirExprKind::EnumUnit { enum_def, tag: 0, .. } if enum_def == WellKnown::Optional.def_id())
}
