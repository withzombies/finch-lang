//! Instance method, optional chaining, struct copy, and built-in method checking.

use super::properties::{BuiltinProperty, DropUse};
use super::*;

impl FnChecker<'_> {
    pub(super) fn check_optional_chain_call(
        &mut self,
        receiver: &Expr,
        call: MemberCall<'_>,
    ) -> HirExpr {
        let span = call.span;
        let hrec = self.check_expr(receiver, None);
        let Some(inner_ty) = self.optional_receiver(&hrec, &call.member.name, span) else {
            return HirExpr::error(span);
        };
        // Resolve the method in the present branch. The resulting call
        // can use the bound value as self, as the first argument to a free
        // function, or as the owner of a function-valued property.
        self.conditional_member(hrec, inner_ty, span, |this, inner| {
            this.check_instance_method_call(inner, call, CallContext::Chained(call.expected))
                .named(call.member, call.args)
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
        let binding = HirPattern {
            kind: HirPatternKind::Binding(local),
            ty: inner.clone(),
            span: Span::DUMMY,
        };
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
                conditions: vec![HirCondition::unwrapping(binding, receiver)],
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

    /// `expected` says whether the call is a link of an optional chain.
    pub(super) fn check_instance_method_call(
        &mut self,
        hrec: HirExpr,
        call: MemberCall<'_>,
        expected: CallContext<'_>,
    ) -> HirExpr {
        let MemberCall {
            member: method,
            type_args,
            args,
            labels: arg_labels,
            span,
            ..
        } = call;
        let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
        if rec_ty.is_error() {
            return HirExpr::error(span);
        }

        // 0. Forbid direct / generic / existential calls to `Drop.drop()` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`, `guide/src/traits-and-generics.md`)!
        if arg_labels.is_empty()
            && self.refuse_drop_member(&rec_ty, &method.name, DropUse::Call, span)
        {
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
                    .with_code(codes::E0366)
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
        if let Some(owner) = BuiltinOwner::of(&rec_ty)
            && let Some(methods) = self.ctx.builtin_methods.get(&owner).cloned()
        {
            let matching_base: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| self.ctx.funcs[&m].name == method.name)
                .collect();
            if let Some((mdef, mapping)) = self.first_form(&matching_base, arg_labels, args) {
                let call = call.resolved(Some(hrec), &mapping).within(expected);
                return self.check_builtin_method_call(&rec_ty, mdef, call);
            }
            wrong_labels = matching_base;
        }

        // 3. Inherent methods on nominal types (`Struct`, `Class`, `Enum`, `Opaque`)
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(methods) = self.ctx.inherent_methods.get(&nom)
        {
            // Inference has already hidden the names of tests from ordinary code.
            let ranges_in_scope = self
                .ctx
                .modules
                .get(&self.module_id)
                .is_some_and(|home| crate::ranges::in_scope(self.ctx, self.module_id, home));
            let matching_base: Vec<DefId> = methods
                .iter()
                .copied()
                .filter(|&m| {
                    let sig = &self.ctx.funcs[&m];
                    !sig.is_static
                        && sig.name == method.name
                        && (sig.module_id != ModuleId::STD_RANGES
                            || self.ctx.def_module(nom) == Some(ModuleId::STD_RANGES)
                            || ranges_in_scope)
                })
                .collect();
            if let Some((mdef, mapping)) = self.first_form(&matching_base, arg_labels, args) {
                let sig = &self.ctx.funcs[&mdef];
                if !self.ctx.can_see(sig.vis, sig.module_id, self.module_id) {
                    let owner = self.ctx.def_name(nom);
                    self.bag.emit(hints::private_method(sig, &owner, span));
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
                            .with_code(codes::E0371)
                            .with_primary_label(span, "expected `Stream<Result<T, E>>` receiver"),
                        );
                        return HirExpr::error(span);
                    }
                }
                let call = call.resolved(Some(hrec), &mapping).within(expected);
                return self.check_resolved_fn_call(mdef, call);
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
                let call = call.resolved(Some(hrec), &hit.mapping).within(expected);
                return self.check_trait_method_call(&rec_ty, &hit, is_existential, call);
            }
            Err(()) => {
                return HirExpr::error(span);
            }
            Ok(None) => {}
        }
        // A walk asked for in the wrong way gets its own advice, also when
        // the name exists with other labels. `ranges` may still supply it.
        let traversal = hints::traversal_member(
            self.ctx,
            &self.where_env,
            &rec_ty,
            &method.name,
            arg_labels,
            span,
        );
        if traversal.is_none() && !wrong_labels.is_empty() {
            self.report_other_forms(&rec_ty, wrong_labels, false, call);
            return HirExpr::error(span);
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
                let target = CallTarget::direct(def_id, vec![]);
                let call = call.resolved(None, &mapping).within(expected);
                let mut call = self.check_call_with_sig(sig, None, target, subst, call);
                if let HirExprKind::Call { args, .. } = &mut call.kind {
                    args.insert(0, hrec);
                }
                return call;
            }
        }

        if let Some(advice) = traversal {
            self.bag.emit(advice);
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
                    .with_code(codes::E0235)
                    .with_primary_label(span, "not in `[rust.<pkg>].exports`")
                    .with_help(hint.suggestion.clone()),
                );
                return HirExpr::error(span);
            }
        }

        // 7. Built-in trait methods on primitive / container types (`Debug`, `Display`, `Encode`, `Equatable`, `Hashable`, `Comparable`, `Iterable`)
        if let Some(hit) = self.intrinsic_method(&rec_ty, call, false) {
            let call = call.resolved(Some(hrec), &hit.mapping).within(expected);
            return self.check_trait_method_call(&rec_ty, &hit, false, call);
        }

        // A function-valued member is still a property read. In particular
        // visibility, actor isolation and generic substitution all apply.
        if let Some(property) = self.declared_property(&hrec, &rec_ty, method) {
            let field = property.read(hrec, method, method.span);
            return self.check_indirect_call(field, type_args.len(), args, arg_labels, span);
        }
        match self.trait_property(&rec_ty, method) {
            Ok(Some(hit)) => {
                let field =
                    self.read_trait_property(hrec, &rec_ty, &hit, method, None, method.span);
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
                        .with_code(codes::E0358)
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
        if self.report_other_forms(&rec_ty, vec![], false, call) {
            return HirExpr::error(span);
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no method `{}`",
                self.ctx.display_ty(&rec_ty),
                CallableKey::new(&method.name, arg_labels.to_vec())
            ))
            .with_code(codes::E0358)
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
        let Some(ops) = s.memberwise.clone() else {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` has no synthesized `copy` because it defines an explicit `init`",
                    s.name
                ))
                .with_code(codes::E0366)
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
                .with_code(codes::E0366)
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
                        .with_code(codes::E0236)
                        .with_primary_label(args[i].span, "missing field label"),
                );
                return HirExpr::error(span);
            };
            let Some(finfo) = s.fields.iter().find(|f| f.name == *lname) else {
                self.bag.emit(
                    Diagnostic::error(format!("struct `{}` has no stored field `{lname}`", s.name))
                        .with_code(codes::E0341)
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
                    .with_code(codes::E0365)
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
                            .with_code(codes::E0236)
                            .with_primary_label(args[i].span, "repeated field label"),
                    );
                    return HirExpr::error(span);
                }
                if finfo.index < prev {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "field label `{lname}:` in `copy` is out of declaration order"
                        ))
                        .with_code(codes::E0236)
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
                names: CallNames::default(),
            },
            ty: Ty::Struct {
                def: sdef,
                args: st_args,
            },
            span,
        }
    }

    /// `call` has the receiver, whose normalized type is `rec_ty`.
    pub(super) fn check_builtin_method_call(
        &mut self,
        rec_ty: &Ty,
        mdef: DefId,
        call: ResolvedCall<'_>,
    ) -> HirExpr {
        let span = call.span;
        let receiver_span = call.receiver.as_ref().map_or(span, |r| r.span);
        let sig = self.ctx.funcs[&mdef].clone();
        if matches!(rec_ty, Ty::Int(kind) if !kind.is_signed())
            && matches!(
                WellKnown::from_def_id(mdef),
                Some(WellKnown::IntSatNegMethod | WellKnown::IntSatAbsMethod)
            )
        {
            self.bag.emit(
                Diagnostic::error(format!("`{}` requires a signed integer receiver", sig.name))
                    .with_code(codes::E0354)
                    .with_primary_label(receiver_span, "this integer is unsigned"),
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
                .with_code(codes::E0371)
                .with_primary_label(receiver_span, lacks)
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
                .with_code(codes::E0371)
                .with_primary_label(receiver_span, "these elements cannot be compared for equality")
                .with_help("supply an Equatable conformance or use a predicate search such as `firstIndex(where:)`"),
            );
        }
        // Bind receiver container type parameters
        match rec_ty {
            Ty::Array(elem) | Ty::Set(elem) => {
                subst.insert(ELEMENT_PARAM, (**elem).clone());
            }
            Ty::Dict(k, v) => {
                subst.insert(ELEMENT_PARAM, (**k).clone());
                subst.insert(VALUE_PARAM, (**v).clone());
            }
            Ty::Result { .. } | Ty::Optional(_) => {
                if let Some(def) = rec_ty.nominal_def() {
                    let generics = self.ctx.nominal_generics(def);
                    subst.extend(bind_generics(generics, &rec_ty.nominal_args()));
                }
            }
            _ => {}
        }

        let target = CallTarget::direct(mdef, vec![]);
        self.check_call_with_sig(sig, Some(rec_ty), target, subst, call)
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
    let property = if is_some {
        BuiltinProperty::IsSome
    } else {
        BuiltinProperty::IsNone
    };
    property.read(Box::new(value), Ty::Bool, Span::DUMMY, span)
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
