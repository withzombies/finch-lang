//! Function call, argument unification, overload resolution, and assignability checking.

use super::*;
use crate::ty::BuiltinType;

impl FnChecker<'_> {
    pub(super) fn check_call_arg(&mut self, arg: &CallArg, expected: Option<&Ty>) -> HirExpr {
        let mut value = self.check_expr(&arg.value, expected);
        if let Some(marker) = arg.move_span {
            if let HirExprKind::Local(local) = value.kind
                && self.locals.get(local.index()).is_some_and(|l| !l.is_self)
            {
                self.record_capture(local, false, true, marker);
                value.kind = HirExprKind::Move {
                    local,
                    marker,
                    aliases: Vec::new(),
                };
            } else if !value.ty.is_error() {
                self.bag.emit(
                    Diagnostic::error("`move` requires a whole local binding or parameter")
                        .with_code(codes::E0414)
                        .with_primary_label(
                            arg.value.span,
                            "this value cannot be moved independently",
                        )
                        .with_secondary_label(marker, "ownership transfer requested here"),
                );
            }
        }
        self.convert(value, expected)
    }

    pub(super) fn check_call(
        &mut self,
        callee: &Expr,
        type_args: &[ast::TypeExpr],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let mut call = self.check_unnamed_call(callee, type_args, args, expected, span);
        if let Some(name) = called_name(callee) {
            call = call.named(name, args);
        }
        if let HirExprKind::Call {
            target: CallTarget::EnumVariant { .. },
            names,
            ..
        } = &mut call.kind
            && let ExprKind::FieldAccess { receiver, .. } = &callee.kind
            && let Some(owner) = called_name(receiver)
        {
            names.case_owner = owner.span;
        }
        call
    }

    /// The call without the positions of its names.
    fn check_unnamed_call(
        &mut self,
        callee: &Expr,
        type_args_ast: &[ast::TypeExpr],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let arg_labels: Vec<Option<String>> = args
            .iter()
            .map(|a| a.label.as_ref().map(|l| l.name.clone()))
            .collect();
        let explicit_type_args: Vec<Ty> = self.resolve_types(type_args_ast);

        // Case A: Contextual leading-dot enum constructor `.ok(42)`, `.err(.invalidRange)`, `.some(x)`!
        if let ExprKind::ImplicitMember(member) = &callee.kind {
            return self.check_contextual_enum_call(member, args, expected, span);
        }

        // Case B: Optional chained method call `child.parent?.refresh()`!
        if let ExprKind::OptionalChain {
            receiver,
            member: OptionalMember::Field(method_ident),
        } = &callee.kind
        {
            let call = MemberCall {
                member: method_ident,
                type_args: &explicit_type_args,
                args,
                labels: &arg_labels,
                expected,
                span,
            };
            return self.check_optional_chain_call(receiver, call);
        }

        // Case C: Member / qualified / static call `lhs.name(args)`!
        if let ExprKind::FieldAccess { receiver, field } = &callee.kind {
            let call = MemberCall {
                member: field,
                type_args: &explicit_type_args,
                args,
                labels: &arg_labels,
                expected,
                span,
            };
            // C1. Module-qualified call: `scores.readScore(for: 7)`, `geometry.Point(x: 3, y: 4)`, `json.encode(p)`!
            // Check if `mod.Type(...)` constructor call!
            if let Some(found) = self.qualified_type(callee) {
                let Ok(tdef) = found else {
                    return HirExpr::error(span);
                };
                return self.check_type_construction(
                    tdef,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    expected,
                    span,
                );
            }
            if let ExprKind::Ident(mod_ident) = &receiver.kind
                && self.lookup_local(&mod_ident.name).is_none()
                && let Some(target_mid) = self.imported_module(mod_ident)
            {
                // Otherwise module-qualified free function call!
                return match resolve_qualified_call(
                    self.ctx,
                    self.module_id,
                    target_mid,
                    &mod_ident.name,
                    &field.name,
                    &arg_labels,
                    span,
                    args,
                    self.bag,
                ) {
                    FreeCallResolution::Resolved {
                        def_id,
                        param_mapping,
                    } => self.check_resolved_fn_call(def_id, call.resolved(None, &param_mapping)),
                    FreeCallResolution::Error => HirExpr::error(span),
                };
            }

            // C2. Static method or enum constructor on a module-qualified type `geometry.Interval.create(...)`
            // or generic module-qualified type `collections.Either<Int, String>.left(1)`!
            let (base, base_args) = match &receiver.kind {
                ExprKind::TypeApply { target, type_args } => (&**target, Some(type_args)),
                _ => (&**receiver, None),
            };
            if let Some(found) = self.qualified_type(base) {
                let Ok(tdef) = found else {
                    return HirExpr::error(span);
                };
                let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                return self.check_static_or_enum_call(tdef, &recv_targs, call);
            }

            // `Self.make(...)` names the implementing type.
            if matches!(receiver.kind, ExprKind::SelfType) {
                return self.check_self_call(call);
            }

            // C3. Static method on generic type parameter `T.decode(from: reader)` (`guide/src/traits-and-generics.md#static-trait-methods`)!
            if let ExprKind::Ident(tp_ident) = &receiver.kind
                && self.lookup_local(&tp_ident.name).is_none()
                && let Some(&tp_id) = self.type_params.ids.get(&tp_ident.name)
            {
                return self.check_generic_static_trait_call(tp_id, &tp_ident.name, call);
            }

            // C4a. Built-in static calls on primitive/container types (`Set.from(...)`, `String.decode(from:)`, etc.)
            if let ExprKind::Ident(ty_ident) = &base.kind
                && self.lookup_local(&ty_ident.name).is_none()
            {
                // The name of a built-in type wins over a declaration.
                // Only a container takes type arguments before the dot.
                let builtin = BuiltinType::from_name(&ty_ident.name)
                    .filter(|builtin| base_args.is_none() || builtin.is_container());
                if let Some(builtin) = builtin {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    if let Some(res) = self.try_builtin_type_static_call(builtin, &recv_targs, call)
                    {
                        return res;
                    }
                }
                // C4b. Static method or enum constructor on a nominal type `Port.parse(443)`, `Job.pending(buf)`, `File.open(p)`!
                if let Some(tdef) = self.lookup_type_def_unqualified(ty_ident) {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    return self.check_static_or_enum_call(tdef, &recv_targs, call);
                }
                if let Some(builtin) = builtin {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    if let Some(found) =
                        self.try_builtin_type_trait_call(builtin, &recv_targs, call)
                    {
                        return found;
                    }
                }
            }

            // C5. Unimported stdlib module call (`streams.merge(...)`, `time.Duration.seconds(5)`,
            // or `sync.ConcurrentSet<String>.new()` without `import`)!
            let unimported_rec = match &receiver.kind {
                ExprKind::TypeApply { target, .. } => target.as_ref(),
                _ => receiver,
            };
            let unimported_std_mod = match &unimported_rec.kind {
                ExprKind::Ident(mod_ident) => Some(mod_ident),
                ExprKind::FieldAccess {
                    receiver: mod_rec, ..
                } => match &mod_rec.kind {
                    ExprKind::Ident(mod_ident) => Some(mod_ident),
                    _ => None,
                },
                _ => None,
            };
            if let Some(mod_ident) = unimported_std_mod
                && self.lookup_local(&mod_ident.name).is_none()
                && self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&mod_ident.name))
                    .is_none()
                && !self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .is_some_and(|m| m.imported_names.contains_key(&mod_ident.name))
            {
                if let Some(diag) =
                    self.ctx
                        .test_import_error(self.module_id, &mod_ident.name, mod_ident.span)
                {
                    self.bag.emit(diag);
                    return HirExpr::error(span);
                }
                if crate::module_loader::stdlib_module_id(&mod_ident.name).is_some() {
                    self.bag.emit(
                        Diagnostic::error(format!("module `{}` is not imported", mod_ident.name))
                            .with_code(codes::E0214)
                            .with_primary_label(
                                span,
                                format!("`{}` must be imported before use", mod_ident.name),
                            )
                            .with_help(format!(
                                "add `import {}` at the top of this file",
                                mod_ident.name
                            )),
                    );
                    return HirExpr::error(span);
                }
            }

            // C6. Instance method call `receiver.method(args)`!
            let hrec = self.check_expr(receiver, None);
            return self.check_instance_method_call(hrec, call, CallContext::Direct(expected));
        }

        // Case D: Unqualified identifier call `foo(args)` — could be:
        // 1. Local closure / function variable (`work(value)`, `run()`)
        // 2. Numeric conversion (`Int(x)`, `UInt8(x)`)
        // 3. Type constructor (`Point(x: 3, y: 4)`, `Atomic(0)`, `Service<ProfileCache>()`, `Never()`)
        // 4. Local or prelude free function (`add(19, 23)`, `print(42)`, `scoped { ... } onExit: { ... }`)
        if let ExprKind::Ident(ident) = &callee.kind {
            if self.lookup_local(&ident.name).is_some() {
                let fn_expr = self.check_expr(callee, None);
                return self.check_indirect_call(
                    fn_expr,
                    explicit_type_args.len(),
                    args,
                    &arg_labels,
                    span,
                );
            }
            if let Some(built) = self.builtin_construction(
                &ident.name,
                false,
                &explicit_type_args,
                args,
                expected,
                span,
            ) {
                return built;
            }
            if let Some(tdef) = self.lookup_type_def_unqualified(ident) {
                return self.check_type_construction(
                    tdef,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    expected,
                    span,
                );
            }
            return match resolve_unqualified_call(
                self.ctx,
                self.module_id,
                &ident.name,
                &arg_labels,
                span,
                args,
                self.bag,
            ) {
                FreeCallResolution::Resolved {
                    def_id,
                    param_mapping,
                } => self.check_resolved_fn_call(
                    def_id,
                    ResolvedCall {
                        receiver: None,
                        type_args: &explicit_type_args,
                        args,
                        param_mapping: &param_mapping,
                        expected: CallContext::Direct(expected),
                        span,
                    },
                ),
                FreeCallResolution::Error => HirExpr::error(span),
            };
        }

        // Case E: `Service<ProfileCache>()`, `Set<Int>()`, `Map<String, Int>()`, `pkg.Box<Int>(...)`
        // parsed as `Call { callee: TypeApply { ... }, ... }`.
        if let ExprKind::TypeApply { target, type_args } = &callee.kind {
            let targs: Vec<Ty> = self.resolve_types(type_args);
            if let Some(found) = self.qualified_type(target) {
                let Ok(tdef) = found else {
                    return HirExpr::error(span);
                };
                return self.check_type_construction(
                    tdef,
                    &targs,
                    args,
                    &arg_labels,
                    expected,
                    span,
                );
            }
            if let ExprKind::Ident(ident) = &target.kind {
                if let Some(built) =
                    self.builtin_construction(&ident.name, true, &targs, args, expected, span)
                {
                    return built;
                }
                if let Some(tdef) = self.lookup_type_def_unqualified(ident) {
                    return self.check_type_construction(
                        tdef,
                        &targs,
                        args,
                        &arg_labels,
                        expected,
                        span,
                    );
                }
            }
        }

        // Case F: General indirect call `(getClosure())(args)`
        let fn_expr = self.check_expr(callee, None);
        self.check_indirect_call(fn_expr, explicit_type_args.len(), args, &arg_labels, span)
    }

    /// A call of the name of a built-in type: `Int(x)`, `Set(items)`.
    /// `applied` is set for a callee that is itself `Name<...>`, which is no
    /// conversion. No result means the name is tried as a declared type.
    fn builtin_construction(
        &mut self,
        name: &str,
        applied: bool,
        targs: &[Ty],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let builtin = BuiltinType::from_name(name)?;
        Some(match builtin {
            BuiltinType::Set => self.check_set_ctor(targs, args, expected, span),
            BuiltinType::Int(_) | BuiltinType::Float64 if !applied => {
                self.check_numeric_conversion(builtin.instantiate([], None), args, span)
            }
            BuiltinType::Never if !applied => {
                self.bag.emit(
                    Diagnostic::error("`Never` has no cases and cannot be constructed")
                        .with_code(codes::E0363)
                        .with_primary_label(span, "`Never()` is invalid"),
                );
                HirExpr::error(span)
            }
            // Only an applied callee builds the empty literal. The parser
            // gives `Array<Int>()` to the caller as a plain name with type
            // arguments, and there the name is looked up as a declared type:
            // `Map` finds the prelude alias. No module can declare `Array` or
            // `Dictionary`, so those are reported with E0233.
            BuiltinType::Array | BuiltinType::Dictionary
                if applied && args.is_empty() && !targs.is_empty() =>
            {
                let expected = builtin.params().len();
                if !crate::collect::check_type_arity(name, expected, targs.len(), span, self.bag) {
                    return Some(HirExpr::error(span));
                }
                let kind = match builtin {
                    BuiltinType::Array => HirExprKind::ArrayLit(vec![]),
                    _ => HirExprKind::DictLit(vec![]),
                };
                let ty = builtin.instantiate(targs.iter().cloned(), None);
                HirExpr { kind, ty, span }
            }
            _ => return None,
        })
    }

    /// The type that `module.Type` names, or an error after reporting that it
    /// is private. Other expressions have no result.
    pub(super) fn qualified_type(&mut self, expr: &Expr) -> Option<Result<DefId, Reported>> {
        let (module, field, def, visible) = self.module_type(expr)?;
        if !visible {
            self.report_private_type(&format!("{}.{}", module.name, field.name), field.span);
            return Some(Err(Reported));
        }
        Some(Ok(def))
    }

    /// The type that `module.Type` names, with both names and whether this
    /// module may name it. A local before the dot is a value.
    pub(super) fn module_type<'e>(
        &mut self,
        expr: &'e Expr,
    ) -> Option<(&'e ast::Ident, &'e ast::Ident, DefId, bool)> {
        let ExprKind::FieldAccess { receiver, field } = &expr.kind else {
            return None;
        };
        let ExprKind::Ident(module) = &receiver.kind else {
            return None;
        };
        if self.lookup_local(&module.name).is_some() {
            return None;
        }
        let id = self.imported_module(module)?;
        let def = *self.ctx.modules.get(&id)?.types.get(&field.name)?;
        let visible = self
            .ctx
            .can_see(self.ctx.defs[&def].vis, id, self.module_id);
        Some((module, field, def, visible))
    }

    /// The first of `forms` that takes these labels, with the parameter of
    /// each argument.
    pub(super) fn first_form(
        &self,
        forms: &[DefId],
        labels: &[Option<String>],
        args: &[CallArg],
    ) -> Option<(DefId, Vec<usize>)> {
        forms.iter().find_map(|&form| {
            let mapping = match_call_arguments(&self.ctx.funcs[&form], labels, args)?;
            Some((form, mapping))
        })
    }

    /// A call names the type as `module.Type`, a member access as `Type`.
    pub(super) fn report_private_type(&mut self, shown: &str, span: Span) {
        self.bag.emit(
            Diagnostic::error(format!("type `{shown}` is private"))
                .with_code(codes::E0216)
                .with_primary_label(span, "private type"),
        );
    }

    /// The nominal type behind `def`, which can be an alias of one.
    pub(super) fn resolve_alias_def(&self, def: DefId) -> Option<DefId> {
        let alias = self.ctx.type_aliases.get(&def);
        alias.map_or(Some(def), |alias| alias.target.nominal_def())
    }

    /// Callers have already ruled out a shadowing local binding.
    pub(super) fn imported_module(&mut self, ident: &ast::Ident) -> Option<ModuleId> {
        let target = *self
            .ctx
            .modules
            .get(&self.module_id)?
            .imported_names
            .get(&ident.name)?;
        self.ctx.note_import(self.module_id, target, ident.span);
        Some(target)
    }

    pub(super) fn lookup_type_def_unqualified(&mut self, ident: &ast::Ident) -> Option<DefId> {
        let name = ident.name.as_str();
        match self.ctx.lookup_unqualified_type(self.module_id, name) {
            TypeLookup::Module(id) => Some(id),
            TypeLookup::Prelude(id) => {
                if let Some(m) = self.ctx.modules.get_mut(&self.module_id) {
                    m.consulted_prelude.insert(name.to_string());
                }
                Some(id)
            }
            TypeLookup::StdImport(id) => {
                self.ctx.note_imported_type(self.module_id, id, ident.span);
                Some(id)
            }
            TypeLookup::Ambiguous(_) | TypeLookup::None => None,
        }
    }

    pub(super) fn check_resolved_fn_call(
        &mut self,
        fdef: DefId,
        call: ResolvedCall<'_>,
    ) -> HirExpr {
        let (hrec, span) = (call.receiver.as_ref(), call.span);
        let sig = self.ctx.funcs[&fdef].clone();
        // An inherent extension may come from an import even when the
        // receiver itself is always available (for example Socket.use).
        let receiver_module = hrec
            .and_then(|r| r.ty.nominal_def())
            .and_then(|def| self.ctx.def_module(def));
        if sig.module_id != self.module_id && receiver_module != Some(sig.module_id) {
            self.ctx.note_import(self.module_id, sig.module_id, span);
        }
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();
        let rec_ty = hrec.map(|r| self.where_env.normalize(self.ctx, &r.ty));

        // Seed owner type generic params from receiver!
        if let Some(rty) = &rec_ty {
            if let Some((def, args)) = rty.nominal() {
                subst.extend(bind_generics(self.ctx.nominal_generics(def), &args));
            }
            if let Some(ot) = &sig.owner_ty {
                self.unify_into_subst(ot, rty, &mut subst);
            }
        }

        let target = CallTarget::for_sig(&sig, fdef);
        self.check_call_with_sig(sig, rec_ty.as_ref(), target, subst, call)
    }

    /// A call of the method `hit` that a trait gives to `rec_ty`. Without a
    /// receiver the call is static.
    pub(super) fn check_trait_method_call(
        &mut self,
        rec_ty: &Ty,
        hit: &TraitMethod,
        is_existential: bool,
        call: ResolvedCall<'_>,
    ) -> HirExpr {
        let (conf_id, trait_def, mdef) = (hit.conformance, hit.trait_def, hit.method);
        let sig = self.ctx.funcs[&mdef].clone();
        // A trait implementation can introduce its own type parameter IDs.
        // Bind them from the concrete receiver before checking the method's
        // result (e.g. PullSource<String>.next() must return String?).
        let mut subst = HashMap::new();
        if let Some(owner) = &sig.owner_ty {
            self.unify_into_subst(owner, rec_ty, &mut subst);
        }
        let conf_id = conf_id.filter(|_| mdef != WellKnown::IterableWithCursorMethod.def_id());
        let static_receiver = (call.receiver.is_none()).then(|| Box::new(rec_ty.clone()));
        let target = if is_existential {
            CallTarget::ExistentialWitness {
                trait_def,
                method_def: mdef,
            }
        } else if let Some(cid) = conf_id {
            CallTarget::TraitConformance {
                conformance: cid,
                trait_def,
                method_def: mdef,
                static_receiver,
                type_args: vec![],
            }
        } else {
            CallTarget::GenericTrait {
                trait_def,
                method_def: mdef,
                static_receiver,
                type_args: vec![],
            }
        };
        self.check_call_with_sig(sig, Some(rec_ty), target, subst, call)
    }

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

    pub(super) fn check_indirect_call(
        &mut self,
        fn_expr: HirExpr,
        type_arg_count: usize,
        args: &[CallArg],
        arg_labels: &[Option<String>],
        span: Span,
    ) -> HirExpr {
        let fn_ty = self.where_env.normalize(self.ctx, &fn_expr.ty);
        match fn_ty {
            Ty::Fn { params, ret, .. } => {
                self.check_explicit_type_arg_arity("function value", 0, type_arg_count, span);
                if params.len() != args.len() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "function value expects {} argument(s), found {}",
                            params.len(),
                            args.len()
                        ))
                        .with_code(codes::E0236)
                        .with_primary_label(span, "wrong number of arguments"),
                    );
                }
                let mut hargs = Vec::with_capacity(args.len());
                for (i, a) in args.iter().enumerate() {
                    if let Some(lbl) = &arg_labels[i] {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "unexpected argument label `{lbl}:` when calling a function value"
                            ))
                            .with_code(codes::E0236)
                            .with_primary_label(
                                a.span,
                                "function values take unlabeled positional arguments",
                            ),
                        );
                    }
                    let exp = params.get(i);
                    let ha = self.check_call_arg(a, exp);
                    if let Some(pt) = exp {
                        self.check_argument_fits(pt, &ha, a, "argument");
                    }
                    hargs.push(ha);
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: Some(Box::new(fn_expr)),
                        receiver: None,
                        target: CallTarget::Indirect,
                        args: hargs,
                        names: CallNames::default(),
                    },
                    ty: *ret,
                    span,
                }
            }
            other if other.contains_error() => HirExpr::error(span),
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot call value of non-function type `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code(codes::E0359)
                    .with_primary_label(span, "not callable"),
                );
                HirExpr::error(span)
            }
        }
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

/// The last name of a callee: `f`, `module.f`, `Type<Int>`, `value.method`,
/// `.case`. The call in `a?.b()` is a part of the result and is named there.
fn called_name(callee: &Expr) -> Option<&ast::Ident> {
    match &callee.kind {
        ExprKind::Ident(name) | ExprKind::ImplicitMember(name) => Some(name),
        ExprKind::FieldAccess { field, .. } => Some(field),
        ExprKind::TypeApply { target, .. } => called_name(target),
        _ => None,
    }
}

pub(super) fn is_absent_literal(value: &HirExpr) -> bool {
    matches!(value.kind, HirExprKind::NilLit)
        || matches!(value.kind, HirExprKind::EnumUnit { enum_def, tag: 0, .. } if enum_def == WellKnown::Optional.def_id())
}
