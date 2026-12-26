//! Instance method, optional chaining, struct copy, and built-in method checking.

use super::*;

impl FnChecker<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_optional_chain_call(
        &mut self,
        receiver: &Expr,
        method: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let hrec = self.check_expr(receiver, None);
        let Some(inner_ty) = self.optional_receiver(&hrec, &method.name, span) else {
            return HirExpr::error(span);
        };
        // Resolve the method in the present branch. The resulting call
        // can use the bound value as self, as the first argument to a free
        // function, or as the owner of a function-valued property.
        self.conditional_member(hrec, inner_ty, span, |this, inner| {
            this.check_instance_method_call(
                inner,
                method,
                type_args,
                args,
                arg_labels,
                CallContext::Chained(expected),
                span,
            )
        })
    }

    /// `receiver?.method(arg)` has the same evaluation, moves and
    /// cancellation behavior as an `if let` with an ordinary call in its
    /// success arm. A hidden local keeps the receiver single-evaluation.
    pub(super) fn conditional_member(
        &mut self,
        receiver: HirExpr,
        inner: Ty,
        span: Span,
        check: impl FnOnce(&mut Self, HirExpr) -> HirExpr,
    ) -> HirExpr {
        let local = self.add_local("_receiver", inner.clone(), Span::DUMMY);
        self.locals[local.index()].is_temporary = true;
        let member = check(
            self,
            HirExpr {
                kind: HirExprKind::Local(local),
                ty: inner,
                span: Span::DUMMY,
            },
        );
        if member.ty.is_error() {
            return HirExpr::error(span);
        }
        // Lift only a non-optional result. Make this decision here, before
        // a generic T can specialize to an optional at an unrelated call.
        let present = if matches!(member.ty, Ty::Optional(_)) {
            member
        } else {
            HirExpr {
                ty: Ty::optional(member.ty.clone()),
                kind: HirExprKind::some(member),
                span,
            }
        };
        let ty = present.ty.clone();
        HirExpr {
            kind: HirExprKind::If {
                conditions: vec![HirCondition::Let {
                    local,
                    value: receiver,
                }],
                then_branch: HirBlock {
                    stmts: vec![],
                    tail_expr: Some(Box::new(present)),
                    ty: ty.clone(),
                    span,
                },
                else_branch: Some(Box::new(HirExpr {
                    kind: HirExprKind::NilLit,
                    ty: ty.clone(),
                    span: Span::DUMMY,
                })),
            },
            ty,
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_instance_method_call(
        &mut self,
        hrec: HirExpr,
        method: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
        if rec_ty.is_error() {
            return HirExpr::error(span);
        }

        // 0. Forbid direct / generic / existential calls to `Drop.drop()` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`, `guide/src/traits-and-generics.md`)!
        if method.name == "drop"
            && arg_labels.is_empty()
            && satisfies_trait(self.ctx, &rec_ty, WellKnown::Drop.def_id(), &self.where_env)
        {
            self.bag.emit(
                Diagnostic::error(
                    "`Drop.drop()` can only be invoked by the runtime on final release",
                )
                .with_code("E0276")
                .with_primary_label(span, "direct calls to `drop()` are forbidden"),
            );
            return HirExpr::error(span);
        }

        // 1. Special handling for synthesized struct `copy(...)` (`guide/src/structs-and-classes.md#memberwise-construction-and-synthesized-copy`)!
        if method.name == "copy" {
            if let Ty::Class { def, .. } = &rec_ty
                && !self
                    .ctx
                    .inherent_methods
                    .get(def)
                    .is_some_and(|ms| ms.iter().any(|m| self.ctx.funcs[m].name == "copy"))
            {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "class `{}` does not have a synthesized `copy` method",
                        self.ctx.def_name(*def)
                    ))
                    .with_code("E0366")
                    .with_primary_label(span, "only structs receive synthesized `copy`"),
                );
                return HirExpr::error(span);
            }
            if let Ty::Struct { def, args: st_args } = &rec_ty {
                // Only use synthesized copy if no inherent `copy` method matches!
                let has_inherent_copy = self
                    .ctx
                    .inherent_methods
                    .get(def)
                    .is_some_and(|ms| ms.iter().any(|m| self.ctx.funcs[m].name == "copy"));
                if !has_inherent_copy {
                    return self.check_struct_copy_call(
                        hrec,
                        *def,
                        st_args.clone(),
                        args,
                        arg_labels,
                        span,
                    );
                }
            }
        }

        let mut wrong_labels = Vec::new();
        // 2. Built-in methods on `Array`, `Result`, `Optional`, `String`, `Dict`, `Set`, `Int`, `Float64`
        let builtin_bucket: Option<&'static str> = match &rec_ty {
            Ty::Array(_) => Some("Array"),
            Ty::Result { .. } => Some("Result"),
            Ty::Optional(_) => Some("Optional"),
            Ty::String => Some("String"),
            Ty::Dict(_, _) => Some("Dict"),
            Ty::Set(_) => Some("Set"),
            Ty::Int(_) => Some("Int"),
            Ty::Float64 => Some("Float64"),
            _ => None,
        };
        if let Some(bucket) = builtin_bucket
            && let Some(methods) = self.ctx.builtin_methods.get(bucket).cloned()
        {
            let matching_base: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| self.ctx.funcs[&m].name == method.name)
                .collect();
            for &mdef in &matching_base {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                    return self.check_builtin_method_call(
                        hrec, &rec_ty, mdef, type_args, args, &mapping, expected, span,
                    );
                }
            }
            if !(method.name == "cursor" && arg_labels.is_empty()) {
                wrong_labels = matching_base;
            }
        }

        // 3. Inherent methods on nominal types (`Struct`, `Class`, `Enum`, `Opaque`)
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(methods) = self.ctx.inherent_methods.get(&nom)
        {
            let matching_base: Vec<DefId> =
                methods
                    .iter()
                    .copied()
                    .filter(|&m| {
                        let sig = &self.ctx.funcs[&m];
                        !sig.is_static
                            && sig.name == method.name
                            && (sig.module_id != ModuleId::STD_RANGES
                                || self.ctx.def_module(nom) == Some(ModuleId::STD_RANGES)
                                || self.module_id == ModuleId::STD_RANGES
                                || self.ctx.modules.get(&self.module_id).is_some_and(|home| {
                                    home.imports.contains(&ModuleId::STD_RANGES)
                                }))
                    })
                    .collect();
            for &mdef in &matching_base {
                let sig = &self.ctx.funcs[&mdef];
                if let Some(mapping) = match_call_arguments(sig, arg_labels, args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "method `{}` on `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(nom)
                            ))
                            .with_code("E0234")
                            .with_primary_label(span, "private method"),
                        );
                        return HirExpr::error(span);
                    }
                    if matches!(
                        WellKnown::from_def_id(mdef),
                        Some(
                            WellKnown::StreamTryMapMethod
                                | WellKnown::StreamTryParMapMethod
                                | WellKnown::StreamTryParMapOrderedMethod
                        )
                    ) {
                        let is_result_stream = matches!(
                            &rec_ty,
                            Ty::Opaque { def, args }
                                if *def == WellKnown::Stream.def_id()
                                    && matches!(args.first(), Some(Ty::Result { .. }))
                        );
                        if !is_result_stream {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "method `{}` requires a receiver of type `Stream<Result<T, E>>`, found `{}`",
                                    method.name,
                                    self.ctx.display_ty(&rec_ty)
                                ))
                                .with_code("E0371")
                                .with_primary_label(span, "expected `Stream<Result<T, E>>` receiver"),
                            );
                            return HirExpr::error(span);
                        }
                    }
                    return self.check_resolved_fn_call(
                        mdef,
                        Some(hrec),
                        type_args,
                        args,
                        &mapping,
                        expected,
                        span,
                    );
                }
            }
            wrong_labels.extend(matching_base);
        }

        // A trait can use the same name with different labels from an inherent
        // method. Try it before reporting an argument mismatch.
        match self.select_trait_method(&rec_ty, &method.name, arg_labels, args, false, span) {
            Ok(Some(hit)) => {
                let is_existential = properties::is_erased(&hit, &rec_ty);
                if is_existential
                    && let Some(sig) = self.ctx.funcs.get(&hit.method)
                    && !check_existential_object_safety(
                        sig,
                        &self.ctx.def_name(hit.trait_def),
                        span,
                        self.bag,
                    )
                {
                    return HirExpr::error(span);
                }
                return self.check_trait_method_call(
                    Some(hrec),
                    &rec_ty,
                    hit.conformance,
                    hit.trait_def,
                    hit.method,
                    type_args,
                    args,
                    &hit.mapping,
                    expected,
                    is_existential,
                    span,
                );
            }
            Err(()) => {
                return HirExpr::error(span);
            }
            Ok(None) if !wrong_labels.is_empty() => {
                self.report_other_forms(
                    &rec_ty,
                    wrong_labels,
                    false,
                    method,
                    arg_labels,
                    args,
                    span,
                );
                return HirExpr::error(span);
            }
            Ok(None) => {}
        }

        if let Some(def_id) = crate::ranges::extension(
            self.ctx,
            &self.where_env,
            self.module_id,
            &rec_ty,
            &method.name,
            expected.payload(),
        ) && let Some(mut sig) = self.ctx.funcs.get(&def_id).cloned()
            && !sig.params.is_empty()
        {
            // `ranges` enables extension syntax even for stream adapters
            // whose underlying free function lives in `iter`.
            self.ctx
                .note_import(self.module_id, ModuleId::STD_RANGES, method.span);
            // The checked receiver is the free function's first argument. Keep
            // it once, in source evaluation order, even if it creates a cursor.
            let source = sig.params.remove(0);
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                let mut subst = HashMap::new();
                self.unify_into_subst(&source.ty, &rec_ty, &mut subst);
                self.check_assignable(
                    &source.ty.substitute(&subst, None),
                    &rec_ty,
                    hrec.span,
                    "range source",
                );
                let mut call = self.check_call_with_sig(
                    sig,
                    None,
                    None,
                    CallTarget::direct(def_id, vec![]),
                    subst,
                    type_args,
                    args,
                    &mapping,
                    expected,
                    span,
                );
                if let HirExprKind::Call { args, .. } = &mut call.kind {
                    args.insert(0, hrec);
                }
                return call;
            }
        }

        if method.name == "reversed"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(Diagnostic::error(format!(
                "`{}` cannot start at the end", self.ctx.display_ty(&rec_ty)))
                .with_code("E0236")
                .with_primary_label(span, "reversal needs an indexable source or a reversible view")
                .with_help("collect the items explicitly with `source.view().toArray().reversed()` or `stream.toArray().reversed()`"));
            return HirExpr::error(span);
        }

        if matches!(method.name.as_str(), "iter" | "view")
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
            && !satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Sequence.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` needs a traversal scope and has no `{}()` method",
                    self.ctx.display_ty(&rec_ty),
                    method.name
                ))
                .with_code("E0236")
                .with_primary_label(span, "an Iterable may start producer tasks")
                .with_help(
                    "use a `for` loop, `source.withCursor { it in ... }` or require a `Sequence`",
                ),
            );
            return HirExpr::error(span);
        }

        // 5. Special helpful diagnostic for `source.cursor()` when `source: Iterable` declares `cursor(in:)` (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`)!
        if method.name == "cursor"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "missing required argument `in:` in call to `cursor(in:)` on `{}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code("E0236")
                .with_primary_label(span, "only `for` supplies a traversal `Scope` implicitly")
                .with_help(
                    if satisfies_trait(
                        self.ctx,
                        &rec_ty,
                        WellKnown::Sequence.def_id(),
                        &self.where_env,
                    ) {
                        "use `source.iter()` to open a cursor without a scope"
                    } else {
                        "pass the scope explicitly: `source.cursor(in: scope)`"
                    },
                ),
            );
            return HirExpr::error(span);
        }

        // 6. Check unselected Rust FFI method hints (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`)!
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(owner_mod) = self.ctx.def_module(nom)
            && let Some(scope) = self.ctx.modules.get(&owner_mod)
        {
            let owner_name = self.ctx.def_name(nom);
            if let Some(hint) = scope.unselected_hints.iter().find(|h| {
                h.owner_type.as_deref() == Some(owner_name.as_str()) && h.finch_name == method.name
            }) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "method `{owner_name}.{}` is not exported by Rust dependency `{}`",
                        method.name, scope.name
                    ))
                    .with_code("E0235")
                    .with_primary_label(span, "not in `[rust.<pkg>].exports`")
                    .with_help(hint.suggestion.clone()),
                );
                return HirExpr::error(span);
            }
        }

        // 7. Built-in trait methods on primitive / container types (`Debug`, `Display`, `Encode`, `Equatable`, `Hashable`, `Comparable`, `Iterable`)
        let builtin_trait_method: Option<(WellKnown, WellKnown)> = match method.name.as_str() {
            "debugDescription" => Some((WellKnown::Debug, WellKnown::DebugDescriptionMethod)),
            "description" => Some((WellKnown::Display, WellKnown::DisplayDescriptionMethod)),
            "encode" => Some((WellKnown::Encode, WellKnown::EncodeMethod)),
            "equals" => Some((WellKnown::Equatable, WellKnown::EquatableEqualsMethod)),
            "hash" => Some((WellKnown::Hashable, WellKnown::HashableHashMethod)),
            "compare" => Some((WellKnown::Comparable, WellKnown::ComparableCompareMethod)),
            "adding" => crate::operators::binary(BinaryOp::Add),
            "subtracting" => crate::operators::binary(BinaryOp::Sub),
            "multiplied" => crate::operators::binary(BinaryOp::Mul),
            "divided" => crate::operators::binary(BinaryOp::Div),
            "remainder" => crate::operators::binary(BinaryOp::Rem),
            "negated" => Some(crate::operators::NEGATION),
            "cursor" => Some((WellKnown::Iterable, WellKnown::IterableCursorMethod)),
            "iter" => Some((WellKnown::Sequence, WellKnown::SequenceIterMethod)),
            "withCursor" => Some((WellKnown::Iterable, WellKnown::IterableWithCursorMethod)),
            "next" => Some((WellKnown::Cursor, WellKnown::CursorNextMethod)),
            _ => None,
        };
        if let Some((trait_wk, method_wk)) = builtin_trait_method
            && satisfies_trait(self.ctx, &rec_ty, trait_wk.def_id(), &self.where_env)
        {
            let sig = self.ctx.funcs[&method_wk.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                return self.check_trait_method_call(
                    Some(hrec),
                    &rec_ty,
                    None,
                    trait_wk.def_id(),
                    method_wk.def_id(),
                    type_args,
                    args,
                    &mapping,
                    expected,
                    false,
                    span,
                );
            }
        }

        // A function-valued member is still a property read. In particular
        // visibility, actor isolation and generic substitution all apply.
        if let Some(property) = self.declared_property(&hrec, &rec_ty, method) {
            let field = property.read(hrec, method, method.span);
            return self.check_indirect_call(field, type_args.len(), args, arg_labels, span);
        }
        match self.trait_property(&rec_ty, method) {
            Ok(Some(hit)) => {
                let field = self.read_trait_property(hrec, &rec_ty, &hit, None, method.span);
                if matches!(field.ty, Ty::Fn { .. }) {
                    return self.check_indirect_call(
                        field,
                        type_args.len(),
                        args,
                        arg_labels,
                        span,
                    );
                }
                if !field.ty.is_error() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`{}` is a property of `{}`, not a method",
                            method.name,
                            self.ctx.display_ty(&rec_ty)
                        ))
                        .with_code("E0358")
                        .with_primary_label(method.span, "read it without parentheses"),
                    );
                }
                return HirExpr::error(span);
            }
            Ok(None) => {}
            Err(()) => return HirExpr::error(span),
        }

        // 9. Check if `receiver` is `any Trait` calling a non-object-safe method (like `any Cursor.next()` or `any Decode.decode`)!
        if let Ty::Existential { traits, .. } = &rec_ty {
            for &tdef in traits {
                if let Some(tinfo) = self.ctx.traits.get(&tdef).cloned() {
                    for mdef in tinfo.methods {
                        let sig = self.ctx.funcs[&mdef].clone();
                        if sig.name == method.name {
                            let tname = self.ctx.def_name(tdef);
                            check_existential_object_safety(&sig, &tname, span, self.bag);
                            return HirExpr::error(span);
                        }
                    }
                }
            }
        }

        if matches!(
            method.name.as_str(),
            "iter" | "cursor" | "withCursor" | "view" | "reversed"
        ) && crate::ranges::report_walk(
            self.ctx,
            &rec_ty,
            WellKnown::Iterable.def_id(),
            hrec.span,
            self.bag,
        ) {
            return HirExpr::error(span);
        }

        // A trait can have the method with other labels.
        if self.report_other_forms(&rec_ty, vec![], false, method, arg_labels, args, span) {
            return HirExpr::error(span);
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no method `{}`",
                self.ctx.display_ty(&rec_ty),
                CallableKey::new(&method.name, arg_labels.to_vec())
            ))
            .with_code("E0358")
            .with_primary_label(method.span, "method not found")
            .with_hint(hints::method(&rec_ty, &method.name)),
        );
        HirExpr::error(span)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_struct_copy_call(
        &mut self,
        hrec: HirExpr,
        sdef: DefId,
        st_args: Vec<Ty>,
        args: &[CallArg],
        arg_labels: &[Option<String>],
        span: Span,
    ) -> HirExpr {
        let s = self.ctx.structs[&sdef].clone();
        let Some(ops) = s.synthesized_ops.clone() else {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` has no synthesized `copy` because it defines an explicit `init`",
                    s.name
                ))
                .with_code("E0366")
                .with_primary_label(
                    span,
                    "synthesized `copy` suppressed by explicit initializer",
                ),
            );
            return HirExpr::error(span);
        };
        let is_external = s.module_id != self.module_id;
        if is_external && !ops.vis.is_pub() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "synthesized `copy` on `{}` is module-private",
                    s.name
                ))
                .with_code("E0366")
                .with_primary_label(span, "cannot call `copy` outside defining module"),
            );
            return HirExpr::error(span);
        }

        let subst = bind_generics(&s.generics, &st_args);

        let mut supplied_fields = Vec::with_capacity(args.len());
        let mut hargs = Vec::with_capacity(args.len());
        let mut last_idx: Option<usize> = None;

        for (i, (arg, lbl)) in args.iter().zip(arg_labels.iter()).enumerate() {
            let Some(lname) = lbl else {
                self.bag.emit(
                    Diagnostic::error("`copy` requires labeled field arguments")
                        .with_code("E0236")
                        .with_primary_label(args[i].span, "missing field label"),
                );
                return HirExpr::error(span);
            };
            let Some(finfo) = s.fields.iter().find(|f| f.name == *lname) else {
                self.bag.emit(
                    Diagnostic::error(format!("struct `{}` has no stored field `{lname}`", s.name))
                        .with_code("E0341")
                        .with_primary_label(args[i].span, "unknown field label in `copy`"),
                );
                return HirExpr::error(span);
            };
            if is_external && !finfo.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "field label `{lname}:` is private and omitted from `{}`'s public `copy`",
                        s.name
                    ))
                    .with_code("E0365")
                    .with_primary_label(
                        args[i].span,
                        "private field cannot be supplied by importers",
                    ),
                );
                return HirExpr::error(span);
            }
            if let Some(prev) = last_idx {
                if finfo.index == prev {
                    self.bag.emit(
                        Diagnostic::error(format!("duplicate field label `{lname}:` in `copy`"))
                            .with_code("E0236")
                            .with_primary_label(args[i].span, "repeated field label"),
                    );
                    return HirExpr::error(span);
                }
                if finfo.index < prev {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "field label `{lname}:` in `copy` is out of declaration order"
                        ))
                        .with_code("E0236")
                        .with_primary_label(
                            args[i].span,
                            "fields in `copy` must appear in declaration order",
                        ),
                    );
                    return HirExpr::error(span);
                }
            }
            last_idx = Some(finfo.index);
            supplied_fields.push(finfo.index);
            let fty = finfo.ty.substitute(&subst, None);
            let ha = self.check_call_arg(arg, Some(&fty));
            self.check_argument_fits(&fty, &ha, arg, "copy field argument");
            hargs.push(ha);
        }

        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: Some(Box::new(hrec)),
                target: CallTarget::StructCopy {
                    struct_def: sdef,
                    supplied_fields,
                },
                args: hargs,
            },
            ty: Ty::Struct {
                def: sdef,
                args: st_args,
            },
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_builtin_method_call(
        &mut self,
        hrec: HirExpr,
        rec_ty: &Ty,
        mdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        param_mapping: &[usize],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&mdef].clone();
        if matches!(rec_ty, Ty::Int(kind) if !kind.is_signed())
            && matches!(
                WellKnown::from_def_id(mdef),
                Some(WellKnown::IntSatNegMethod | WellKnown::IntSatAbsMethod)
            )
        {
            self.bag.emit(
                Diagnostic::error(format!("`{}` requires a signed integer receiver", sig.name))
                    .with_code("E0354")
                    .with_primary_label(hrec.span, "this integer is unsigned"),
            );
            return HirExpr::error(span);
        }
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();

        if let Ty::Array(elem) = rec_ty
            && let Some((required, lacks, help)) = element_requirement(mdef)
            && !satisfies_trait(self.ctx, elem, required.def_id(), &self.where_env)
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "{}() requires elements conforming to `{}`, found `{}`",
                    sig.name,
                    self.ctx.def_name(required.def_id()),
                    self.ctx.display_ty(elem)
                ))
                .with_code("E0371")
                .with_primary_label(hrec.span, lacks)
                .with_help(help),
            );
        }
        if let Ty::Array(elem) = rec_ty
            && matches!(
                WellKnown::from_def_id(mdef),
                Some(
                    WellKnown::ArrayContainsMethod
                        | WellKnown::ArrayFirstIndexOfMethod
                        | WellKnown::ArrayFirstIndexOfInMethod
                        | WellKnown::ArrayLastIndexOfMethod
                        | WellKnown::ArrayLastIndexOfInMethod
                        | WellKnown::ArrayHasPrefixMethod
                        | WellKnown::ArrayHasSuffixMethod
                        | WellKnown::ArraySplitOnceMethod
                        | WellKnown::ArraySplitLastMethod
                )
            )
            && !satisfies_trait(
                self.ctx,
                elem,
                WellKnown::Equatable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` requires elements conforming to `Equatable`, found `{}`",
                    sig.callable_key, self.ctx.display_ty(elem)
                ))
                .with_code("E0371")
                .with_primary_label(hrec.span, "these elements cannot be compared for equality")
                .with_help("supply an Equatable conformance or use a predicate search such as `firstIndex(where:)`"),
            );
        }
        // Bind receiver container type parameters
        match rec_ty {
            Ty::Array(elem) | Ty::Set(elem) => {
                subst.insert(TypeParamId::new(0), (**elem).clone());
            }
            Ty::Dict(k, v) => {
                subst.insert(TypeParamId::new(0), (**k).clone());
                subst.insert(TypeParamId::new(u32::MAX - 1), (**v).clone());
            }
            Ty::Result { ok, err } => {
                let res_info = &self.ctx.enums[&WellKnown::Result.def_id()];
                subst.insert(res_info.generics[0].id, (**ok).clone());
                subst.insert(res_info.generics[1].id, (**err).clone());
            }
            Ty::Optional(inner) => {
                let opt_info = &self.ctx.enums[&WellKnown::Optional.def_id()];
                subst.insert(opt_info.generics[0].id, (**inner).clone());
            }
            _ => {}
        }

        self.check_call_with_sig(
            sig,
            Some(hrec),
            Some(rec_ty),
            CallTarget::direct(mdef, vec![]),
            subst,
            type_args,
            args,
            param_mapping,
            expected,
            span,
        )
    }
}

/// What an array method without arguments needs of its elements: the trait,
/// what they lack without it, and what to write instead.
fn element_requirement(method: DefId) -> Option<(WellKnown, &'static str, &'static str)> {
    let order = |help| {
        Some((
            WellKnown::Comparable,
            "these elements have no default order",
            help,
        ))
    };
    match WellKnown::from_def_id(method)? {
        WellKnown::ArraySortedMethod => order(
            "implement Comparable, or pass a key to `sorted(byKey:)` or a predicate to `sorted(by:)`",
        ),
        WellKnown::ArrayMinMethod => {
            order("implement Comparable or compare a key with `collections.minByKey`")
        }
        WellKnown::ArrayMaxMethod => {
            order("implement Comparable or compare a key with `collections.maxByKey`")
        }
        WellKnown::ArraySumMethod => Some((
            WellKnown::Zero,
            "these elements have no zero to start from",
            "implement `Zero`, or start from a value with `reduce(first) { sum, item in sum + item }`",
        )),
        _ => None,
    }
}

pub(super) fn presence_test(value: HirExpr, is_some: bool, span: Span) -> HirExpr {
    let (field_index, name) = if is_some {
        (0, "isSome")
    } else {
        (1, "isNone")
    };
    HirExpr {
        kind: HirExprKind::FieldAccess {
            receiver: Box::new(value),
            field_index,
            field_name: name.to_string(),
            is_class_field: false,
            is_weak: false,
        },
        ty: Ty::Bool,
        span,
    }
}

/// `+` and `+=` with an array on the left and something else on the right. One
/// element needs brackets, which keep one row apart from several in an array
/// of arrays.
pub(super) fn array_operand_error(
    ctx: &SemaContext,
    op: BinaryOp,
    lhs: &Ty,
    rhs: &Ty,
    span: Span,
) -> Option<Diagnostic> {
    let (BinaryOp::Add, Ty::Array(element)) = (op, lhs) else {
        return None;
    };
    if lhs == rhs || rhs.is_never() {
        return None;
    }
    let hint = (element.as_ref() == rhs).then_some("write `[value]` to add one element");
    Some(
        Diagnostic::error(format!(
            "`+` joins two arrays of one type, and this is `{}`",
            ctx.display_ty(rhs)
        ))
        .with_primary_label(span, format!("expected `{}`", ctx.display_ty(lhs)))
        .with_hint(hint),
    )
}

/// Whether the language defines `op` for two values of `ty`.
pub(super) fn supports_operator(op: BinaryOp, ty: &Ty) -> bool {
    match ty {
        Ty::Float64 => matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
        ),
        Ty::String | Ty::Array(_) => op == BinaryOp::Add,
        _ => ty.is_int(),
    }
}
