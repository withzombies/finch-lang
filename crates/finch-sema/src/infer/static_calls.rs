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
        // 1. Registered static methods on primitive/container types (`Set.from`, `Float64.fromBits`,
        //    `String.fromUtf8`, `String.fromUtf8Lossy`, `String.fromScalars`).
        let bucket = match type_name {
            "Dictionary" | "Map" => Some("Dict"),
            "String" | "Float64" | "Set" | "Array" => Some(type_name),
            _ if IntKind::from_name(type_name).is_some() => Some("Int"),
            _ => None,
        };
        if let Some(key) = bucket
            && let Some(methods) = self.ctx.builtin_methods.get(key).cloned()
        {
            let static_cands: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| {
                    self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == call.member.name
                })
                .collect();
            for &mdef in &static_cands {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_arguments(&sig, call.labels, call.args) {
                    let explicit = if call.type_args.is_empty() && !recv_targs.is_empty() {
                        recv_targs
                    } else {
                        call.type_args
                    };
                    return Some(self.check_call_with_sig(
                        sig,
                        None,
                        None,
                        CallTarget::direct(mdef, vec![]),
                        HashMap::new(),
                        explicit,
                        call.args,
                        &mapping,
                        CallContext::Direct(call.expected),
                        call.span,
                    ));
                }
            }
            if !static_cands.is_empty() {
                if let Some(owner) = self.builtin_type(type_name, recv_targs, call.expected)
                    && let Some(expr) = self.try_static_trait_call(&owner, call)
                {
                    return Some(expr);
                }
                emit_label_mismatch(
                    self.ctx,
                    &call.member.name,
                    call.labels,
                    call.span,
                    call.args,
                    &static_cands,
                    self.bag,
                );
                return Some(HirExpr::error(call.span));
            }
        }

        // 2. Built-in static trait methods (`zero`, `decode`, `visitFields`)
        let target_ty = self.builtin_type(type_name, recv_targs, call.expected)?;
        self.check_builtin_static_trait_call(target_ty, call)
    }

    /// The built-in type with this name. The place that uses the result can
    /// give the type arguments that the source leaves out.
    fn builtin_type(&self, name: &str, targs: &[Ty], expected: Option<&Ty>) -> Option<Ty> {
        let hint = self.concrete_hint(expected);
        let first = targs.first().cloned();
        Some(match name {
            "Bool" => Ty::Bool,
            "Float64" => Ty::Float64,
            "String" => Ty::String,
            "Array" => Ty::array(first.or_else(|| match hint {
                Some(Ty::Array(inner)) => Some((**inner).clone()),
                _ => None,
            })?),
            "Set" => Ty::set(first.or_else(|| match hint {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            })?),
            "Dictionary" | "Map" => match (targs, hint) {
                ([key, value, ..], _) => Ty::dict(key.clone(), value.clone()),
                (_, Some(Ty::Dict(key, value))) => Ty::dict((**key).clone(), (**value).clone()),
                _ => return None,
            },
            other => Ty::Int(IntKind::from_name(other)?),
        })
    }

    /// Static methods that a module of the standard library gives to a
    /// built-in type, such as `Int.parse(_:radix:)`. Its import makes them visible.
    fn own_static_forms(&self, owner: &Ty, name: &str) -> Vec<DefId> {
        let home = self.ctx.modules.get(&self.module_id);
        let visible = |module: ModuleId| {
            module == self.module_id || home.is_some_and(|home| home.imports.contains(&module))
        };
        (self.ctx.impls.values())
            .filter(|own| own.trait_def.is_none() && own.target_ty == *owner)
            .filter(|own| visible(own.module_id))
            .flat_map(|own| own.methods.iter().copied())
            .filter(|method| {
                let sig = &self.ctx.funcs[method];
                sig.is_static && sig.name == name
            })
            .collect()
    }

    fn try_own_static_call(&mut self, forms: &[DefId], call: MemberCall<'_>) -> Option<HirExpr> {
        let (sig, mapping) = forms.iter().find_map(|method| {
            let sig = &self.ctx.funcs[method];
            let mapping = match_call_arguments(sig, call.labels, call.args)?;
            Some((sig.clone(), mapping))
        })?;
        self.ctx
            .note_import(self.module_id, sig.module_id, call.member.span);
        let target = CallTarget::direct(sig.def_id, vec![]);
        Some(self.check_call_with_sig(
            sig,
            None,
            None,
            target,
            HashMap::new(),
            call.type_args,
            call.args,
            &mapping,
            CallContext::Direct(call.expected),
            call.span,
        ))
    }

    /// `Int.zero()` for a trait that the program implements for `Int`.
    pub(super) fn try_builtin_type_trait_call(
        &mut self,
        type_name: &str,
        targs: &[Ty],
        call: MemberCall<'_>,
    ) -> Option<HirExpr> {
        let owner = self.builtin_type(type_name, targs, call.expected)?;
        let own = self.own_static_forms(&owner, &call.member.name);
        if let Some(expr) = self.try_own_static_call(&own, call) {
            return Some(expr);
        }
        if let Some(expr) = self.try_static_trait_call(&owner, call) {
            return Some(expr);
        }
        self.report_other_static_forms(&owner, own, call)
            .then(|| HirExpr::error(call.span))
    }

    /// `T.decode(...)` for a type whose conformance the compiler supplies.
    fn check_builtin_static_trait_call(
        &mut self,
        target_ty: Ty,
        call: MemberCall<'_>,
    ) -> Option<HirExpr> {
        let found = match call.member.name.as_str() {
            "decode" => Some((WellKnown::Decode, WellKnown::DecodeMethod)),
            "visitFields" => Some((WellKnown::Decode, WellKnown::DecodeVisitFieldsMethod)),
            "zero" => Some((WellKnown::Zero, WellKnown::ZeroZeroMethod)),
            _ => None,
        };
        if let Some((required, method)) = found
            && satisfies_trait(self.ctx, &target_ty, required.def_id(), &self.where_env)
        {
            let sig = self.ctx.funcs[&method.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, call.labels, call.args) {
                return Some(self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    required.def_id(),
                    method.def_id(),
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
        if let Some(id) = sig.impl_id {
            let name = sig.callable_key.to_string();
            self.check_impl_bounds(id, ("method", &name), subst, self_ty, span);
        }
    }

    pub(super) fn check_impl_bounds(
        &mut self,
        id: DefId,
        (kind, name): (&str, &str),
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
        span: Span,
    ) {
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
                    "{kind} `{name}` requires `{}`, found `{}`",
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
            .check_type_arguments(name, bindings, &self.where_env, span, self.bag);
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
        if self.report_other_static_forms(&owner, vec![], call) {
            return HirExpr::error(call.span);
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
        if self
            .ctx
            .defs
            .get(&tdef)
            .is_some_and(|d| d.module_id != self.module_id && !d.vis.is_pub())
            && !self.ctx.is_trusted_stdlib_module(self.module_id)
        {
            let name = self.ctx.def_name(tdef);
            self.bag.emit(hints::private_stdlib_type(
                &name,
                tdef == WellKnown::Channel.def_id(),
                call.span,
            ));
            return HirExpr::error(call.span);
        }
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
            let mapping = self.match_enum_arguments(c, call.args, call.span);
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
            if let Some(known) = self.expected_arguments(tdef, call.expected) {
                for (param, ty) in einfo.generics.iter().zip(known) {
                    subst.entry(param.id).or_insert(ty);
                }
            }
            return self.check_enum_arguments(&einfo, c, subst, call.args, &mapping, call.span);
        }

        let mut other_forms = Vec::new();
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
            other_forms = static_cands;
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

        // 4. Static trait method on concrete type (`Port.decode(from: reader)`).
        // It can share its name with a method of the type. The labels differ.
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

        // 4b. Built-in static trait methods on concrete nominal types (e.g. `Optional<Int>.decode(from:)`)
        if !target_ty.is_error()
            && let Some(expr) = self.check_builtin_static_trait_call(target_ty.clone(), call)
        {
            return expr;
        }

        if self.report_other_static_forms(&target_ty, other_forms, call) {
            return HirExpr::error(call.span);
        }

        let help = self
            .constant_help(tdef, &call.member.name)
            .map(|help| format!("{help} without parentheses"));
        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no static method or case `{}`",
                self.ctx.def_name(tdef),
                call.member.name
            ))
            .with_code("E0358")
            .with_primary_label(call.member.span, "not found on type")
            .with_hint(help.as_deref()),
        );
        HirExpr::error(call.span)
    }

    /// Apply the same visibility, ambiguity and conformance rules to calls
    /// on a value, a named type, and a type parameter. An import never
    /// decides between two traits, or a new one could change a result.
    pub(super) fn select_trait_method(
        &mut self,
        receiver: &Ty,
        name: &str,
        labels: &[Option<String>],
        args: &[CallArg],
        is_static: bool,
        span: Span,
    ) -> Result<Option<TraitMethod>, ()> {
        let key = CallableKey::new(name, labels.to_vec());
        let accept = |sig: &FuncSig| match_call_arguments(sig, labels, args);
        self.select_trait_member(receiver, &key, accept, is_static, span)
    }

    /// The method or property `key` of one trait. `accept` picks the full
    /// names that fit and says which argument each parameter takes.
    pub(super) fn select_trait_member(
        &mut self,
        receiver: &Ty,
        key: &CallableKey,
        accept: impl Fn(&FuncSig) -> Option<Vec<usize>>,
        is_static: bool,
        span: Span,
    ) -> Result<Option<TraitMethod>, ()> {
        let mut candidates = lookup_trait_method_on_ty(
            self.ctx,
            receiver,
            &key.base_name,
            accept,
            &self.where_env,
            is_static,
        );
        // `<T: A>` and `any A` name the traits whose methods they offer. An
        // implementation for every `T` does not compete with those.
        if candidates.iter().any(|c| c.conformance.is_none()) {
            candidates.retain(|c| c.conformance.is_none());
        }
        // Nobody outside its module knows a private trait.
        let hidden = |candidate: &TraitMethod| {
            let known = self.ctx.defs.get(&candidate.trait_def);
            known.is_some_and(|t| {
                !t.vis.is_pub() && !self.ctx.shares_private(self.module_id, t.module_id)
            })
        };
        if candidates.iter().any(|c| !hidden(c)) {
            candidates.retain(|c| !hidden(c));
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
        let by_name = |c: &TraitMethod| self.ctx.def_name(c.trait_def);
        candidates.sort_by_cached_key(by_name);
        let names: Vec<_> = candidates.iter().map(by_name).collect();
        let mut error = Diagnostic::error(format!(
            "ambiguous {} `{key}` on `{}` (provided by traits: {})",
            if key.is_property {
                "read of trait property"
            } else {
                "call to trait method"
            },
            self.ctx.display_ty(receiver),
            names.join(", ")
        ))
        .with_code("E0278")
        .with_primary_label(
            span,
            if key.is_property {
                "ambiguous trait property"
            } else {
                "ambiguous trait method call"
            },
        );
        for (candidate, name) in candidates.iter().zip(&names) {
            if let Some(sig) = self.ctx.funcs.get(&candidate.method)
                && !sig.span.is_dummy()
            {
                error =
                    error.with_secondary_label(sig.span, format!("the one of `{name}` is here"));
            }
        }
        // A trait that inherits another candidate would be ambiguous again.
        let alone = candidates.iter().position(|c| {
            let inherited = crate::traits::erased_bounds(self.ctx, &[c.trait_def]);
            let mut others = candidates.iter().filter(|o| o.trait_def != c.trait_def);
            others.all(|other| !inherited.contains(&other.trait_def))
        });
        let first = &names[alone.unwrap_or(0)];
        self.bag.emit(error.with_help(if is_static {
            format!("choose one in a function with a bound, as in `<T: {first}>`")
        } else {
            format!(
                "choose one with `let value: any {first} = ...`, or in a function with `<T: {first}>`"
            )
        }));
        Err(())
    }

    /// No form of `method` takes these labels. Report the forms that do
    /// exist: `forms` of the type itself and those of its traits. Return
    /// whether there is one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn report_other_forms(
        &mut self,
        receiver: &Ty,
        mut forms: Vec<DefId>,
        is_static: bool,
        method: &ast::Ident,
        labels: &[Option<String>],
        args: &[CallArg],
        span: Span,
    ) -> bool {
        let inherited = lookup_trait_method_on_ty(
            self.ctx,
            receiver,
            &method.name,
            |sig| (!sig.callable_key.is_property).then(Vec::new),
            &self.where_env,
            is_static,
        );
        forms.extend(inherited.iter().map(|found| found.method));
        let mut names = BTreeSet::new();
        forms.retain(|def| names.insert(self.ctx.funcs[def].callable_key.selector_string()));
        if forms.is_empty() {
            return false;
        }
        emit_label_mismatch(self.ctx, &method.name, labels, span, args, &forms, self.bag);
        true
    }

    fn report_other_static_forms(
        &mut self,
        receiver: &Ty,
        forms: Vec<DefId>,
        call: MemberCall<'_>,
    ) -> bool {
        self.report_other_forms(
            receiver,
            forms,
            true,
            call.member,
            call.labels,
            call.args,
            call.span,
        )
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
        if self.report_other_static_forms(&self_ty, vec![], call) {
            return HirExpr::error(call.span);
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
