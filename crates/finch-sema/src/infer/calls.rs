//! Finds the callee of a call among functions, methods, types and values.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::{self, CallArg, Expr, ExprKind, OptionalMember};

use super::results::CallContext;
use super::{FnChecker, MemberCall, ResolvedCall};
use crate::collect::{Reported, TypeLookup};
use crate::hir::{CallNames, CallTarget, HirExpr, HirExprKind, bind_generics};
use crate::ids::{DefId, ModuleId, TypeParamId, WellKnown};
use crate::resolve::{
    FreeCallResolution, match_call_arguments, resolve_qualified_call, resolve_unqualified_call,
};
use crate::traits::TraitMethod;
use crate::ty::{BuiltinType, Ty};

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
