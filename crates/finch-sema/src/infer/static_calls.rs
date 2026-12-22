//! Calls through a type or a trait: `Type.method(...)`, `Self.method(...)`,
//! `T.method(...)`, enum cases and the constructors of built-in types.

use super::*;

impl FnChecker<'_> {
    pub(super) fn try_builtin_type_static_call(
        &mut self,
        type_name: &str,
        recv_targs: &[Ty],
        call: MemberCall<'_>,
    ) -> Option<HirExpr> {
        let builtin_hint = self.concrete_hint(call.expected);
        // 1. `Set.from(_:)` / `Set<T>.from(_:)`
        if type_name == "Set" && call.member.name == "from" {
            if call.args.len() != 1 || call.labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error("`Set.from(_:)` expects one unlabeled array argument")
                        .with_code("E0236")
                        .with_primary_label(call.span, "expected `Set.from(items)`"),
                );
                return Some(HirExpr::error(call.span));
            }
            let expected_elem = recv_targs.first().cloned().or_else(|| match builtin_hint {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            });
            let exp_arr = expected_elem.as_ref().map(|e| Ty::array(e.clone()));
            let ha = self.check_call_arg(&call.args[0], exp_arr.as_ref());
            let elem_ty = match &ha.ty {
                Ty::Array(inner) => (**inner).clone(),
                Ty::Error => expected_elem.unwrap_or(Ty::Error),
                other => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`Set.from(_:)` expects an array `[T]`, found `{}`",
                            self.ctx.display_ty(other)
                        ))
                        .with_code("E0371")
                        .with_primary_label(call.args[0].span, "expected an array"),
                    );
                    Ty::Error
                }
            };
            let target =
                CallTarget::direct(WellKnown::SetFromMethod.def_id(), vec![elem_ty.clone()]);
            return Some(HirExpr::call(target, vec![ha], Ty::set(elem_ty), call.span));
        }

        // 1b. Checked conversions from exactly one unlabeled argument.
        let conversion = match (type_name, call.member.name.as_str()) {
            ("Float64", "fromBits") => Some((
                WellKnown::Float64FromBitsMethod,
                Ty::Int(IntKind::UInt64),
                Ty::Float64,
                "expected `Float64.fromBits(bits)`",
            )),
            ("String", name) => {
                let (wk, element, ret_ty) = match name {
                    "fromScalars" => (
                        WellKnown::StringFromScalarsMethod,
                        Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]),
                        Ty::String,
                    ),
                    "fromUtf8Lossy" => (WellKnown::StringFromUtf8LossyMethod, Ty::u8(), Ty::String),
                    "fromUtf8" => (
                        WellKnown::StringFromUtf8Method,
                        Ty::u8(),
                        Ty::optional(Ty::String),
                    ),
                    _ => return self.check_builtin_static_trait_call(Ty::String, call),
                };
                let help = "provide an array without an argument label";
                Some((wk, Ty::array(element), ret_ty, help))
            }
            _ => None,
        };
        if let Some((wk, param, ret_ty, help)) = conversion {
            let label_sig = format!("{type_name}.{}(_:)", call.member.name);
            let expected = self.ctx.display_ty(&param);
            if call.args.len() != 1 || call.labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects one unlabeled `{expected}` argument"
                    ))
                    .with_code("E0236")
                    .with_primary_label(call.span, help),
                );
                return Some(HirExpr::error(call.span));
            }
            let ha = self.check_call_arg(&call.args[0], Some(&param));
            if ha.ty != Ty::Error && ha.ty != param {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects `{expected}`, found `{}`",
                        self.ctx.display_ty(&ha.ty)
                    ))
                    .with_code("E0371")
                    .with_primary_label(call.args[0].span, format!("expected `{expected}`")),
                );
            }
            let target = CallTarget::direct(wk.def_id(), vec![]);
            return Some(HirExpr::call(target, vec![ha], ret_ty, call.span));
        }

        // 2. Resolve primitive / container type for built-in static trait methods (`defaultValue`, `decode`)
        let target_ty = match type_name {
            "Bool" => Ty::Bool,
            "Float64" => Ty::Float64,
            "Array" => {
                let e = recv_targs.first().cloned().or_else(|| match builtin_hint {
                    Some(Ty::Array(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::array(e)
            }
            "Set" => {
                let e = recv_targs.first().cloned().or_else(|| match builtin_hint {
                    Some(Ty::Set(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::set(e)
            }
            "Dictionary" | "Map" => {
                let (k, v) = if recv_targs.len() >= 2 {
                    (recv_targs[0].clone(), recv_targs[1].clone())
                } else if let Some(Ty::Dict(k, v)) = builtin_hint {
                    ((**k).clone(), (**v).clone())
                } else {
                    return None;
                };
                Ty::dict(k, v)
            }
            other => Ty::Int(IntKind::from_name(other)?),
        };

        self.check_builtin_static_trait_call(target_ty, call)
    }

    /// `T.defaultValue()` or `T.decode(...)` for a type whose conformance
    /// the compiler supplies.
    fn check_builtin_static_trait_call(
        &mut self,
        target_ty: Ty,
        call: MemberCall<'_>,
    ) -> Option<HirExpr> {
        if call.member.name == "defaultValue"
            && call.labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::DefaultTrait.def_id(),
                &self.where_env,
            )
        {
            return Some(HirExpr::call(
                CallTarget::direct(
                    WellKnown::DefaultValueMethod.def_id(),
                    vec![target_ty.clone()],
                ),
                vec![],
                target_ty,
                call.span,
            ));
        }

        if call.member.name == "decode"
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::Decode.def_id(),
                &self.where_env,
            )
        {
            let sig = self.ctx.funcs[&WellKnown::DecodeMethod.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, call.labels, call.args) {
                return Some(self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    call.type_args,
                    call.args,
                    &mapping,
                    CallContext::Direct(call.expected),
                    false,
                    call.span,
                ));
            }
        }

        None
    }

    /// The type arguments to the left of the dot instantiate the nominal
    /// type. An impl may bind them in a different order, nest a parameter,
    /// or require repeated arguments to agree.
    pub(super) fn bind_static_receiver(
        &mut self,
        def: DefId,
        sig: &FuncSig,
        args: &[Ty],
        span: Span,
    ) -> (Option<Ty>, HashMap<TypeParamId, Ty>) {
        if args.is_empty() {
            return (None, HashMap::new());
        }
        let receiver =
            crate::collect::instantiate_nominal(self.ctx, def, args.to_vec(), span, self.bag);
        // Inside impl<T> Holder<T>, Holder<T>.make(...) explicitly binds
        // T to itself. A general inference pass would skip that binding.
        let subst = sig
            .owner_ty
            .as_ref()
            .and_then(|pattern| crate::traits::match_conformance_head(pattern, &receiver))
            .unwrap_or_default();
        (Some(receiver), subst)
    }

    pub(super) fn check_explicit_type_arg_arity(
        &mut self,
        type_name: &str,
        expected: usize,
        found: usize,
        span: Span,
    ) -> bool {
        found == 0 || crate::collect::check_type_arity(type_name, expected, found, span, self.bag)
    }

    /// The receiver can determine type arguments introduced by an
    /// inherent impl. Its bounds need checking even when the method
    /// introduces no type parameters of its own.
    pub(super) fn check_inherent_impl_bounds(
        &mut self,
        sig: &FuncSig,
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
        span: Span,
    ) {
        let Some(id) = sig.impl_id else { return };
        let Some(owner) = self.ctx.impls.get(&id).filter(|i| i.trait_def.is_none()) else {
            return;
        };
        if let Some(actual) = self_ty
            && !actual.is_error()
            && !actual.contains_infer()
            && crate::traits::match_conformance_head(&owner.target_ty, actual).is_none()
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "method `{}` requires `{}`, found `{}`",
                    sig.callable_key,
                    self.ctx.display_ty(&owner.target_ty),
                    self.ctx.display_ty(actual)
                ))
                .with_code("E0368")
                .with_primary_label(span, "receiver does not match the impl type"),
            );
            return;
        }
        let bindings = owner
            .generics
            .iter()
            .filter(|gp| !gp.bounds.is_empty())
            .filter_map(|gp| subst.get(&gp.id).map(|ty| (gp, ty)));
        self.ctx
            .check_type_arguments(&sig.name, bindings, &self.where_env, span, self.bag);
    }

    pub(super) fn check_generic_param_bounds(
        &mut self,
        owner_name: &str,
        generics: &[crate::hir::HirGenericParam],
        targs: &[Ty],
        span: Span,
    ) {
        self.ctx.check_type_arguments(
            owner_name,
            generics.iter().zip(targs),
            &self.where_env,
            span,
            self.bag,
        );
    }

    /// In a trait, only its requirements are known. An impl also sees the
    /// cases and static methods of its own type.
    pub(super) fn check_self_call(&mut self, call: MemberCall<'_>) -> HirExpr {
        let Some(owner) = self.self_ty.clone() else {
            self.bag.emit(
                Diagnostic::error("`Self` is only available in a method")
                    .with_code("E0359")
                    .with_primary_label(call.span, "name the type here"),
            );
            return HirExpr::error(call.span);
        };
        if let Some((def, targs)) = Self::nominal_parts(owner.clone()) {
            return self.check_static_or_enum_call(def, &targs, call);
        }
        if let Some(call) = self.try_static_trait_call(&owner, call) {
            return call;
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "`Self` has no static method `{}`",
                call.member.name
            ))
            .with_code("E0358")
            .with_primary_label(call.member.span, "not found on the implementing type"),
        );
        HirExpr::error(call.span)
    }

    pub(super) fn check_static_or_enum_call(
        &mut self,
        tdef: DefId,
        recv_targs: &[Ty],
        call: MemberCall<'_>,
    ) -> HirExpr {
        let expanded = self.call_alias_target(tdef, recv_targs, call.span);
        if expanded.as_ref().is_some_and(Ty::is_error) {
            return HirExpr::error(call.span);
        }
        let owner = expanded.and_then(Self::nominal_parts);
        let (tdef, recv_targs) = owner
            .as_ref()
            .map_or((tdef, recv_targs), |(def, args)| (*def, args.as_slice()));
        // 1. Enum variant constructor (`Job.pending(buf)`, `ConfigError.input(e)`, `Result<Int, Never>.ok(42)`)
        if let Some(einfo) = self.ctx.enums.get(&tdef).cloned()
            && let Some(c) = einfo.cases.iter().find(|c| c.name == call.member.name)
        {
            self.check_enum_payload_arguments(
                call.member,
                c.payload.len(),
                &c.labels,
                Some(call.args),
                call.span,
            );
            if !self.check_explicit_type_arg_arity(
                &einfo.name,
                einfo.generics.len(),
                recv_targs.len(),
                call.span,
            ) || !self.check_explicit_type_arg_arity(
                &c.name,
                0,
                call.type_args.len(),
                call.member.span,
            ) {
                return HirExpr::error(call.span);
            }
            let mut subst = bind_generics(&einfo.generics, recv_targs);
            // Also seed from expected type if available!
            if let Some(exp) = self.concrete_hint(call.expected) {
                match exp {
                    Ty::Result { ok, err } if tdef == WellKnown::Result.def_id() => {
                        if let Some(g0) = einfo.generics.first() {
                            subst.entry(g0.id).or_insert_with(|| (**ok).clone());
                        }
                        if let Some(g1) = einfo.generics.get(1) {
                            subst.entry(g1.id).or_insert_with(|| (**err).clone());
                        }
                    }
                    Ty::Optional(inner) if tdef == WellKnown::Optional.def_id() => {
                        if let Some(g0) = einfo.generics.first() {
                            subst.entry(g0.id).or_insert_with(|| (**inner).clone());
                        }
                    }
                    Ty::Enum { def, args: eargs } if *def == tdef => {
                        for (gp, a) in einfo.generics.iter().zip(eargs.iter()) {
                            subst.entry(gp.id).or_insert_with(|| a.clone());
                        }
                    }
                    _ => {}
                }
            }
            return self.check_enum_arguments(&einfo, c, subst, call.args, call.span);
        }

        // 2. Static inherent method (`Port.parse(443)`, `Interval.create(low: 9, high: 2)`)
        if let Some(methods) = self.ctx.inherent_methods.get(&tdef).cloned() {
            let static_cands: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| {
                    self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == call.member.name
                })
                .collect();
            for &mdef in &static_cands {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_arguments(&sig, call.labels, call.args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "static method `{}.{}` is private",
                                self.ctx.def_name(tdef),
                                sig.callable_key
                            ))
                            .with_code("E0234")
                            .with_primary_label(call.span, "private static method"),
                        );
                        return HirExpr::error(call.span);
                    }
                    let nominal = self.ctx.nominal_generics(tdef);
                    if !self.check_explicit_type_arg_arity(
                        &self.ctx.def_name(tdef),
                        nominal.len(),
                        recv_targs.len(),
                        call.span,
                    ) {
                        return HirExpr::error(call.span);
                    }
                    let (receiver, subst) =
                        self.bind_static_receiver(tdef, &sig, recv_targs, call.span);
                    let target = if sig.is_external_ffi {
                        CallTarget::ExternalFfi {
                            module_id: sig.module_id,
                            c_symbol: sig.ffi_c_symbol.clone().unwrap_or_default(),
                            is_blocking: sig.ffi_is_blocking,
                        }
                    } else {
                        CallTarget::direct(mdef, vec![])
                    };
                    return self.check_call_with_sig(
                        sig,
                        None,
                        receiver.as_ref(),
                        target,
                        subst,
                        call.type_args,
                        call.args,
                        &mapping,
                        CallContext::Direct(call.expected),
                        call.span,
                    );
                }
            }
            if !static_cands.is_empty() {
                emit_label_mismatch(
                    self.ctx,
                    &call.member.name,
                    call.labels,
                    call.span,
                    call.args,
                    &static_cands,
                    self.bag,
                );
                return HirExpr::error(call.span);
            }
        }

        // 3. Reject static call on a trait name directly (e.g. `Decode.decode(from:)` without `T: Decode`)
        if self.ctx.traits.contains_key(&tdef) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot call static trait method `{}` directly on trait `{}`",
                    call.member.name,
                    self.ctx.def_name(tdef)
                ))
                .with_code("E0277")
                .with_primary_label(call.span, "call static trait methods through a concrete type or generic parameter `<T: Trait>`"),
            );
            return HirExpr::error(call.span);
        }

        // 4. Static trait method on concrete type (`Port.decode(from: reader)`)
        let target_ty = crate::collect::instantiate_nominal(
            self.ctx,
            tdef,
            recv_targs.to_vec(),
            call.span,
            self.bag,
        );
        if let Some(expr) = self.try_static_trait_call(&target_ty, call) {
            return expr;
        }

        // 4b. Built-in static trait methods on concrete nominal types (e.g. `Optional<Int>.defaultValue()`, `Optional<Int>.decode(from:)`)
        if !target_ty.is_error()
            && let Some(expr) = self.check_builtin_static_trait_call(target_ty, call)
        {
            return expr;
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no static method or case `{}`",
                self.ctx.def_name(tdef),
                call.member.name
            ))
            .with_code("E0358")
            .with_primary_label(call.member.span, "not found on type"),
        );
        HirExpr::error(call.span)
    }

    /// Apply the same visibility, ambiguity and conformance rules to calls
    /// on a value, a named type, and a type parameter.
    pub(super) fn select_trait_method(
        &mut self,
        receiver: &Ty,
        name: &str,
        labels: &[Option<String>],
        args: &[CallArg],
        is_static: bool,
        span: Span,
    ) -> Result<Option<TraitMethod>, ()> {
        let mut candidates = lookup_trait_method_on_ty(
            self.ctx,
            receiver,
            name,
            labels,
            args,
            &self.where_env,
            is_static,
        );
        if candidates.len() > 1 {
            let visible = |candidate: &TraitMethod| {
                self.ctx
                    .def_module(candidate.trait_def)
                    .is_some_and(|module| {
                        module == self.module_id
                            || self
                                .ctx
                                .modules
                                .get(&self.module_id)
                                .is_some_and(|m| m.imports.contains(&module))
                    })
            };
            if candidates.iter().any(visible) {
                candidates.retain(visible);
            }
        }
        // The import can supply the only matching trait on a prelude
        // receiver. Removing it would make the previously valid call fail.
        if let [selected] = candidates.as_slice() {
            self.ctx
                .note_imported_type(self.module_id, selected.trait_def, span);
        }
        if candidates.len() <= 1 {
            return Ok(candidates.pop());
        }
        let names: Vec<_> = candidates
            .iter()
            .map(|c| self.ctx.def_name(c.trait_def))
            .collect();
        self.bag.emit(
            Diagnostic::error(format!(
                "ambiguous call to trait method `{}` on `{}` (provided by traits: {})",
                CallableKey::new(name, labels.to_vec()),
                self.ctx.display_ty(receiver),
                names.join(", ")
            ))
            .with_code("E0278")
            .with_primary_label(span, "ambiguous trait method call"),
        );
        Err(())
    }

    fn try_static_trait_call(&mut self, receiver: &Ty, call: MemberCall<'_>) -> Option<HirExpr> {
        match self.select_trait_method(
            receiver,
            &call.member.name,
            call.labels,
            call.args,
            true,
            call.span,
        ) {
            Ok(Some(hit)) => Some(self.check_trait_method_call(
                None,
                receiver,
                hit.conformance,
                hit.trait_def,
                hit.method,
                call.type_args,
                call.args,
                &hit.mapping,
                CallContext::Direct(call.expected),
                false,
                call.span,
            )),
            Ok(None) => None,
            Err(()) => Some(HirExpr::error(call.span)),
        }
    }

    pub(super) fn check_generic_static_trait_call(
        &mut self,
        tp_id: TypeParamId,
        tp_name: &str,
        call: MemberCall<'_>,
    ) -> HirExpr {
        let self_ty = Ty::Param {
            id: tp_id,
            name: tp_name.to_string(),
        };
        if let Some(expr) = self.try_static_trait_call(&self_ty, call) {
            return expr;
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "type parameter `{tp_name}` has no static trait method `{}`",
                call.member.name
            ))
            .with_code("E0358")
            .with_primary_label(
                call.member.span,
                "missing trait bound providing this static method",
            ),
        );
        HirExpr::error(call.span)
    }
}
