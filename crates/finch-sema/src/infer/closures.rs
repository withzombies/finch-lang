//! Closure literal and function/method reference type checking.

use super::*;

impl FnChecker<'_> {
    pub(super) fn check_closure(
        &mut self,
        params: &[ast::ClosureParam],
        ret_ty_ast: Option<&ast::TypeExpr>,
        body: &Block,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let (exp_params, exp_ret) = match expected {
            Some(Ty::Fn {
                params: ep, ret, ..
            }) => (Some(ep.as_slice()), Some(ret.as_ref())),
            _ => (None, None),
        };

        let saved_in_loop = self.in_loop;
        self.in_loop = false;
        let is_default = std::mem::replace(&mut self.is_default, false);

        let capture_start = self.locals.len();
        self.closure_capture_frames
            .push((capture_start, Vec::new()));
        self.scopes.push(HashMap::new());

        let mut hir_params = Vec::with_capacity(params.len());
        let mut param_tys = Vec::with_capacity(params.len());
        for (i, cp) in params.iter().enumerate() {
            let pty = if let Some(te) = &cp.ty {
                self.resolve_type(te)
            } else if let Some(eps) = exp_params
                && let Some(t) = self.concrete_hint(eps.get(i))
            {
                t.clone()
            } else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer the type of closure parameter `{}`",
                        cp.name.name
                    ))
                    .with_code("E0367")
                    .with_primary_label(
                        cp.span,
                        "add a parameter type or give the closure a function type",
                    ),
                );
                Ty::Error
            };
            let local = self.declare(&cp.name.name, pty.clone(), cp.span);
            local.is_param = true;
            let loc = local.id;
            param_tys.push(pty.clone());
            hir_params.push(HirParam {
                local_id: loc,
                ext_label: None,
                int_name: cp.name.name.clone(),
                ty: pty,
                is_sending: false,
                move_origin: None,
                is_variadic: false,
                has_default: false,
                default_const: None,
                span: cp.span,
            });
        }

        // Also handle implicit omitted `Void` parameter in `scoped(acquire: self.acquire) { ... }` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`)!
        if params.is_empty()
            && let Some(eps) = exp_params
            && eps.len() == 1
            && eps[0] == Ty::Void
        {
            param_tys.push(Ty::Void);
        }

        let explicit_ret = ret_ty_ast.map(|te| self.resolve_type(te));
        let header = self.closure_header(params, &param_tys);
        let outer_params = std::mem::replace(&mut self.closure_params, header);
        let (hbody, inferred_ret) = self.check_closure_body(body, explicit_ret, exp_ret);
        self.closure_params = outer_params;
        self.is_default = is_default;

        self.scopes.pop();
        let (_, captures) = self
            .closure_capture_frames
            .pop()
            .unwrap_or((capture_start, Vec::new()));
        let closure_locals: Vec<HirLocal> = self.locals[capture_start..].to_vec();

        self.in_loop = saved_in_loop;

        let cid = ClosureId::new(self.next_closure);
        self.next_closure += 1;
        let fn_ty = Ty::func(param_tys, inferred_ret.clone());

        HirExpr {
            kind: HirExprKind::Closure {
                id: cid,
                params: hir_params,
                ret_ty: inferred_ret,
                locals: closure_locals,
                captures,
                body: hbody,
                escapes: false,
                crosses_task: false,
                forced_par_joins: Vec::new(),
            },
            ty: fn_ty,
            span,
        }
    }

    /// Names alone, or names and types in parentheses.
    pub(super) fn closure_header(&self, params: &[ast::ClosureParam], types: &[Ty]) -> String {
        let typed = params.iter().any(|p| p.ty.is_some());
        let names: Vec<String> = params
            .iter()
            .zip(types)
            .map(|(p, ty)| match p.ty {
                Some(_) => format!("{}: {}", p.name.name, self.ctx.display_ty(ty)),
                None => p.name.name.clone(),
            })
            .collect();
        let names = names.join(", ");
        if typed || params.is_empty() {
            format!("({names})")
        } else {
            names
        }
    }

    /// A reference and a labeled selector produce the same callable once
    /// overload resolution has identified a declaration. Bind the receiver
    /// before inferring any method-level parameters from the expected type.
    pub(super) fn function_reference(
        &mut self,
        def_id: DefId,
        receiver: Option<(HirExpr, Ty, Span)>,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&def_id].clone();
        if receiver.is_none() && sig.module_id != self.module_id {
            self.ctx.note_import(self.module_id, sig.module_id, span);
        }
        let mut subst = HashMap::new();
        let self_ty = receiver.as_ref().map(|(_, ty, _)| ty);
        if let Some((_, ty, name_span)) = &receiver {
            if sig.module_id != self.module_id && !sig.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "method `{}` on `{}` is private",
                        sig.callable_key,
                        self.ctx.display_ty(ty),
                    ))
                    .with_code("E0234")
                    .with_primary_label(*name_span, "private method"),
                );
                return HirExpr::error(span);
            }
            if let Some(owner) = &sig.owner_ty {
                self.unify_into_subst(owner, ty, &mut subst);
            }
        }
        let signature = Ty::Fn {
            params: sig.params.iter().map(|p| p.ty.clone()).collect(),
            ret: Box::new(sig.ret_ty.clone()),
            is_send: false,
        };
        if !sig.generics.is_empty()
            && let Some(expected) = expected
        {
            self.unify_into_subst(&signature, expected, &mut subst);
        }
        let type_args = self.validate_callable(&sig, &subst, self_ty, span);
        let ty = self
            .where_env
            .normalize(self.ctx, &signature.substitute(&subst, self_ty));
        HirExpr {
            kind: HirExprKind::FuncRef {
                def_id,
                receiver: receiver.map(|(value, _, _)| Box::new(value)),
                type_args,
            },
            ty,
            span,
        }
    }

    pub(super) fn check_method_selector(
        &mut self,
        receiver: Option<&Expr>,
        name: &ast::Ident,
        labels: &[SelectorLabel],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let label_opts: Vec<Option<String>> = labels
            .iter()
            .map(|l| match l {
                SelectorLabel::Unnamed(_) => None,
                SelectorLabel::Named(id) => Some(id.name.clone()),
            })
            .collect();

        if let Some(rec_expr) = receiver {
            if let Some(error) =
                self.unusable_member(rec_expr, name, Some(&label_opts), expected, span)
            {
                return error;
            }
            let hrec = self.check_expr(rec_expr, None);
            let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
            if name.name == "drop"
                && satisfies_trait(self.ctx, &rec_ty, WellKnown::Drop.def_id(), &self.where_env)
            {
                self.bag.emit(
                    Diagnostic::error("cannot take `Drop.drop` as a bound method")
                        .with_code("E0276")
                        .with_primary_label(span, "only the runtime may call `Drop.drop()`"),
                );
                return HirExpr::error(span);
            }
            if let Some(nom) = rec_ty.nominal_def()
                && let Some(methods) = self.ctx.inherent_methods.get(&nom)
            {
                let matching_base: Vec<DefId> = methods
                    .iter()
                    .copied()
                    .filter(|&m| {
                        !self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == name.name
                    })
                    .collect();
                if let Some(mdef) = resolve_selector_in_list(self.ctx, &matching_base, &label_opts)
                {
                    return self.function_reference(
                        mdef,
                        Some((hrec, rec_ty, name.span)),
                        expected,
                        span,
                    );
                }
            }
        } else {
            // Unqualified function selector such as `scoped(_:onExit:)`!
            let cands = self.functions_named(&name.name);
            if let Some(fdef) = resolve_selector_in_list(self.ctx, &cands, &label_opts) {
                return self.function_reference(fdef, None, expected, span);
            }
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "cannot resolve selector `{}`",
                CallableKey::new(&name.name, label_opts)
            ))
            .with_code("E0357")
            .with_primary_label(span, "no matching function or method"),
        );
        HirExpr::error(span)
    }
}
