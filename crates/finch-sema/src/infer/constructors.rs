//! Nominal struct/class/enum/opaque construction and numeric conversions.

use super::*;

impl FnChecker<'_> {
    /// A bare case (`None`) must be a unit variant. Parenthesized payloads
    /// have the same arity and label rules with or without a type qualifier.
    pub(super) fn check_enum_unit(&mut self, case: &HirEnumCase, span: Span) {
        let count = case.payload.len();
        if count == 0 {
            return;
        }
        let mut error = Diagnostic::error(format!(
            "enum case `.{}` requires {count} payload argument(s)",
            case.name
        ))
        .with_code("E0351")
        .with_primary_label(span, "missing payload arguments");
        if (0..count).all(|i| case.default_at(i).is_some()) {
            error = error.with_help(format!(
                "write `.{}()` to use the defaults of its values",
                case.name
            ));
        }
        self.bag.emit(error);
    }

    /// The value that each argument gives. After an error, the arguments
    /// keep their places, so that their types can still be checked.
    pub(super) fn match_enum_arguments(
        &mut self,
        case: &HirEnumCase,
        args: &[CallArg],
        span: Span,
    ) -> Vec<usize> {
        let labels: Vec<_> = args
            .iter()
            .map(|a| a.label.as_ref().map(|l| l.name.clone()))
            .collect();
        let count = case.payload.len();
        let matched = match_arguments(
            count,
            |i| LabelSlot {
                label: case.labels.get(i).and_then(Option::as_deref),
                optional: case.default_at(i).is_some(),
                variadic: false,
            },
            |i| matches!(case.payload[i], Ty::Fn { .. }),
            &labels,
            args,
        );
        if let Some(mapping) = matched {
            return mapping;
        }
        let required = (0..count).filter(|&i| case.default_at(i).is_none()).count();
        if !(required..=count).contains(&args.len()) {
            let expected = if required == count {
                count.to_string()
            } else {
                format!("{required} to {count}")
            };
            self.bag.emit(
                Diagnostic::error(format!(
                    "enum case `.{}` expects {expected} argument(s), found {}",
                    case.name,
                    args.len()
                ))
                .with_code("E0351")
                .with_primary_label(span, "wrong number of payload arguments"),
            );
        }
        if required == count {
            self.check_enum_labels(&case.labels, args);
        } else if (required..=count).contains(&args.len()) {
            let shown: Vec<String> = (0..count)
                .map(|i| {
                    let label = case.labels.get(i).and_then(Option::as_deref);
                    let label = label.map_or_else(String::new, |l| format!("{l}: "));
                    let ty = self.ctx.display_ty(&case.payload[i]);
                    let default = case.default_at(i).map_or("", |_| " = ...");
                    format!("{label}{ty}{default}")
                })
                .collect();
            self.bag.emit(
                Diagnostic::error(format!(
                    "these arguments do not fit enum case `.{}`",
                    case.name
                ))
                .with_code("E0236")
                .with_primary_label(
                    span,
                    format!("expected `.{}({})`", case.name, shown.join(", ")),
                ),
            );
        }
        (0..args.len()).collect()
    }

    pub(super) fn check_enum_labels(&mut self, labels: &[Option<String>], args: &[CallArg]) {
        for (i, arg) in args.iter().enumerate() {
            let expected = labels.get(i).and_then(Option::as_deref);
            let actual = arg.label.as_ref().map(|l| l.name.as_str());
            if expected == actual {
                continue;
            }
            let message = match expected {
                Some(name) => format!("expected argument label `{name}:` on enum case payload"),
                None => format!(
                    "unexpected argument label `{}:` on enum case payload",
                    actual.unwrap_or_default()
                ),
            };
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code("E0236")
                    .with_primary_label(
                        arg.label.as_ref().map_or(arg.span, |l| l.span),
                        format!("incorrect label for argument {}", i + 1),
                    ),
            );
        }
    }

    /// Put the given values in their places and add the defaults. `types`
    /// are those of this use of the enum.
    pub(super) fn complete_payload(
        &self,
        case: &HirEnumCase,
        types: &[Ty],
        mapping: &[usize],
        given: Vec<HirExpr>,
        span: Span,
    ) -> Vec<HirExpr> {
        if given.len() >= types.len() {
            return given;
        }
        let mut given = mapping.iter().copied().zip(given).peekable();
        types
            .iter()
            .enumerate()
            .map(|(i, ty)| match given.next_if(|(at, _)| *at == i) {
                Some((_, value)) => value,
                None => match case.default_at(i).and_then(|d| d.value.as_ref()) {
                    Some(value) => HirExpr::from_const(value, ty.clone(), span),
                    // Constants are checked before any default has a value.
                    // Their evaluation replaces this.
                    None => constants::missing_payload(ty.clone(), span),
                },
            })
            .collect()
    }

    pub(super) fn check_contextual_enum_call(
        &mut self,
        member: &ast::Ident,
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
            if self.ret_ty.is_error() && expected.is_some() {
                return HirExpr::error(span);
            }
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot infer enum type for `.{}(...)` without a contextual type",
                    member.name
                ))
                .with_code("E0350")
                .with_primary_label(
                    span,
                    format!(
                        "type context required to resolve `.{}` (e.g. `let x: Result<Int, Never> = .ok(42)`)",
                        member.name
                    ),
                ),
            );
            return HirExpr::error(span);
        };
        if exp.is_error() {
            return HirExpr::error(span);
        }

        // The enum's payload declaration preserves the link between a
        // nested literal such as `.item(nil)` and the type argument of Wrap<T>.
        if let Ty::Enum { def, args: types } = exp
            && self.has_optional_hint(exp)
            && let Some(info) = self.ctx.enums.get(def).cloned()
            && let Some(case) = info.cases.iter().find(|c| c.name == member.name)
        {
            let mapping = self.match_enum_arguments(case, args, span);
            let subst = bind_generics(&info.generics, types);
            return self.check_enum_arguments(&info, case, subst, args, &mapping, span);
        }

        // If `exp` is `Result<Infer, E>` or `Result<T, Infer>`, refine it from payload args!
        let mut resolved_exp = exp.clone();
        if let Some((enum_def, tag, payload_tys)) =
            self.resolve_enum_case(&resolved_exp, &member.name)
        {
            let Some(case) = self.enum_case(enum_def, tag) else {
                return HirExpr::error(span);
            };
            let mapping = self.match_enum_arguments(&case, args, span);
            let mut hargs = Vec::with_capacity(args.len());
            for (a, &i) in args.iter().zip(&mapping) {
                let p_exp = payload_tys.get(i).filter(|t| self.has_hint(t));
                let ha = self.check_call_arg(a, p_exp);
                if let Some(pt) = payload_tys.get(i) {
                    self.check_argument_fits(pt, &ha, a, "enum payload");
                    if let Some(slot) = results::payload(&mut resolved_exp, tag) {
                        results::refine(slot, &ha.ty);
                    }
                }
                hargs.push(ha);
            }
            let hargs = self.complete_payload(&case, &payload_tys, &mapping, hargs, span);
            return HirExpr::call(
                CallTarget::EnumVariant { enum_def, tag },
                hargs,
                resolved_exp,
                span,
            );
        }

        let shown = self.ctx.display_ty(exp);
        let mut error = Diagnostic::error(format!("type `{shown}` has no case `.{}`", member.name))
            .with_code("E0352")
            .with_primary_label(span, "unknown enum case");
        if let Some(fix) = self.wrap_case(exp, member, span) {
            error = error.with_suggestion(fix);
        }
        // A leading dot selects only cases, so name the type instead.
        if let Some(methods) = exp
            .nominal_def()
            .and_then(|def| self.ctx.inherent_methods.get(&def))
            && methods.iter().any(|method| {
                let sig = &self.ctx.funcs[method];
                sig.is_static && sig.name == member.name
            })
        {
            error = error.with_help(format!(
                "`{0}` is a static function; write `{shown}.{0}(...)`",
                member.name
            ));
        }
        self.bag.emit(error);
        HirExpr::error(span)
    }

    /// Constructor and static lookups use the declared owner, but keep
    /// arguments fixed or rearranged by an alias. Check the alias's own
    /// bounds before its type parameters disappear in expansion.
    pub(super) fn call_alias_target(&mut self, id: DefId, args: &[Ty], span: Span) -> Option<Ty> {
        let alias = self.ctx.type_aliases.get(&id)?;
        let name = alias.name.clone();
        let params = alias.generics.clone();
        if args.is_empty() && !params.is_empty() && alias.target.nominal_def().is_some() {
            self.bag.emit(
                Diagnostic::error(format!("cannot infer type arguments for alias `{}`", name))
                    .with_code("E0367")
                    .with_primary_label(span, "supply the alias type arguments"),
            );
            return Some(Ty::Error);
        }
        if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
            return Some(Ty::Error);
        }
        self.check_generic_param_bounds(&name, &params, args, span);
        Some(crate::collect::instantiate_nominal(
            self.ctx,
            id,
            args.to_vec(),
            span,
            self.bag,
        ))
    }

    pub(super) fn enum_case(&self, enum_def: DefId, tag: u32) -> Option<HirEnumCase> {
        let info = self.ctx.enums.get(&enum_def)?;
        info.cases.iter().find(|c| c.tag == tag).cloned()
    }

    pub(super) fn nominal_parts(ty: Ty) -> Option<(DefId, Vec<Ty>)> {
        let def = ty.nominal_def()?;
        let args = match ty {
            Ty::Struct { args, .. }
            | Ty::Class { args, .. }
            | Ty::Enum { args, .. }
            | Ty::Opaque { args, .. } => args,
            Ty::Optional(value) => vec![*value],
            Ty::Result { ok, err } => vec![*ok, *err],
            _ => Vec::new(),
        };
        Some((def, args))
    }

    pub(super) fn check_type_construction(
        &mut self,
        mut tdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let mut targs = type_args.to_vec();
        if let Some(expanded) = self.call_alias_target(tdef, type_args, span) {
            if expanded.is_error() {
                return HirExpr::error(span);
            }
            if matches!(expanded, Ty::Dict(_, _)) && args.is_empty() {
                return HirExpr {
                    kind: HirExprKind::DictLit(vec![]),
                    ty: expanded,
                    span,
                };
            }
            if let Some(owner) = Self::nominal_parts(expanded) {
                (tdef, targs) = owner;
            }
        }

        if targs.is_empty()
            && let Some(
                Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Opaque { def, args },
            ) = self.concrete_hint(expected)
            && *def == tdef
            && !args.iter().any(Ty::contains_infer)
        {
            targs.clone_from(args);
        }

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
                span,
            ));
            return HirExpr::error(span);
        }

        // Built-in opaque runtime handle constructors. `Duration` is an ordinary struct.
        if let Some(wk) = WellKnown::from_def_id(tdef)
            && wk != WellKnown::Duration
        {
            return self.check_builtin_opaque_ctor(wk, &targs, args, span);
        }

        // 1. Check explicit `init` declarations first (`guide/src/structs-and-classes.md`)!
        if let Some(inits) = self.ctx.explicit_inits.get(&tdef).cloned()
            && !inits.is_empty()
        {
            for idef in &inits {
                let sig = self.ctx.funcs[idef].clone();
                if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "initializer `{}` of `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(tdef)
                            ))
                            .with_code("E0364")
                            .with_primary_label(
                                span,
                                "initializer is private to its defining module",
                            )
                            .with_secondary_label(sig.span, "declared private here"),
                        );
                        return HirExpr::error(span);
                    }
                    // An explicit initializer owns no method generics. Its
                    // arguments belong to the nominal type and the enclosing
                    // impl. Seed those before checking nil and enum literals,
                    // then validate both explicit and inferred arguments.
                    let name = self.ctx.def_name(tdef);
                    let generics = self.ctx.nominal_generics(tdef).to_vec();
                    if !self.check_explicit_type_arg_arity(&name, generics.len(), targs.len(), span)
                    {
                        return HirExpr::error(span);
                    }
                    let (receiver, subst) = self.bind_static_receiver(tdef, &sig, &targs, span);
                    let target = CallTarget::direct(*idef, vec![]);
                    let call = self.check_call_with_sig(
                        sig,
                        None,
                        receiver.as_ref(),
                        target,
                        subst,
                        &[],
                        args,
                        &mapping,
                        CallContext::Direct(None),
                        span,
                    );
                    if let Ty::Class { args, .. } | Ty::Struct { args, .. } = &call.ty {
                        self.check_generic_param_bounds(&name, &generics, args, span);
                    }
                    return call;
                }
            }
            emit_label_mismatch(
                self.ctx,
                &self.ctx.def_name(tdef),
                arg_labels,
                span,
                args,
                &inits,
                self.bag,
            );
            return HirExpr::error(span);
        }

        // 2. Synthesized struct memberwise `init` (`guide/src/structs-and-classes.md`)!
        if let Some(s) = self.ctx.structs.get(&tdef).cloned() {
            let Some(ops) = s.synthesized_ops.clone() else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{}` has no accessible memberwise initializer",
                        s.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(span, "cannot construct directly"),
                );
                return HirExpr::error(span);
            };
            let is_external = s.module_id != self.module_id;
            if is_external && !ops.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "synthesized initializer of `{}` is module-private",
                        s.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(
                        span,
                        "cannot construct directly outside its defining module (private fields lack defaults)",
                    ),
                );
                return HirExpr::error(span);
            }

            // Visible fields for this caller: external callers only see `pub` fields (`guide/src/structs-and-classes.md`)!
            let visible_fields: Vec<&crate::collect::FieldInfo> = if is_external {
                s.fields.iter().filter(|f| f.vis.is_pub()).collect()
            } else {
                s.fields.iter().collect()
            };

            // Check if external caller tried to supply a private field label!
            if is_external {
                for (i, lbl) in arg_labels.iter().enumerate() {
                    if let Some(l) = lbl
                        && s.fields.iter().any(|f| !f.vis.is_pub() && f.name == *l)
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "argument label `{l}:` is private and omitted from `{}`'s public initializer",
                                s.name
                            ))
                            .with_code("E0365")
                            .with_primary_label(args[i].span, "private field label not accepted by importers"),
                        );
                        return HirExpr::error(span);
                    }
                }
            }

            // Match ordered labels against `visible_fields` (allowing omission of defaulted fields).
            let mut matched_fields = Vec::new();
            let mut fi = 0usize;
            for (ai, albl) in arg_labels.iter().enumerate() {
                let mut found = None;
                while fi < visible_fields.len() {
                    let f = visible_fields[fi];
                    if albl.as_deref() == Some(f.name.as_str()) {
                        found = Some(f);
                        fi += 1;
                        break;
                    } else if f.default_expr.is_some() || f.default_const.is_some() {
                        fi += 1;
                    } else {
                        break;
                    }
                }
                if let Some(f) = found {
                    matched_fields.push((ai, f));
                } else {
                    let expected_lbls: Vec<String> = visible_fields
                        .iter()
                        .map(|f| format!("{}:", f.name))
                        .collect();
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "incorrect arguments for `{}` initializer: expected `{}({})`",
                            s.name,
                            s.name,
                            expected_lbls.join("")
                        ))
                        .with_code("E0236")
                        .with_primary_label(
                            args[ai].span,
                            "unexpected or out-of-order argument label",
                        ),
                    );
                    return HirExpr::error(span);
                }
            }
            // Remaining visible fields must have defaults!
            while fi < visible_fields.len() {
                let f = visible_fields[fi];
                if f.default_expr.is_none() && f.default_const.is_none() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "missing required argument `{}:` in call to `{}`",
                            f.name, s.name
                        ))
                        .with_code("E0236")
                        .with_primary_label(span, format!("missing `{}:`", f.name)),
                    );
                    return HirExpr::error(span);
                }
                fi += 1;
            }

            let Some((final_targs, hargs)) = self.check_memberwise_arguments(
                &s.name,
                &s.generics,
                &targs,
                matched_fields.iter().map(|(i, f)| (&args[*i], &f.ty)),
                span,
            ) else {
                return HirExpr::error(span);
            };
            return HirExpr::call(
                CallTarget::StructInit {
                    struct_def: tdef,
                    type_args: final_targs.clone(),
                    supplied_fields: matched_fields.iter().map(|(_, f)| f.index).collect(),
                },
                hargs,
                Ty::Struct {
                    def: tdef,
                    args: final_targs,
                },
                span,
            );
        }

        // 3. Synthesized class memberwise `init` (ALWAYS module-private, `guide/src/structs-and-classes.md`)!
        if let Some(c) = self.ctx.classes.get(&tdef).cloned() {
            if c.module_id != self.module_id {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "generated initializer for class `{}` is module-private",
                        c.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(span, "classes do not export generated initializers"),
                );
                return HirExpr::error(span);
            }
            let Some(init_def) = c.synthesized_init else {
                return HirExpr::error(span);
            };
            let sig = self.ctx.funcs[&init_def].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                let Some((final_targs, hargs)) = self.check_memberwise_arguments(
                    &c.name,
                    &c.generics,
                    &targs,
                    mapping
                        .iter()
                        .enumerate()
                        .map(|(i, &pi)| (&args[i], &sig.params[pi].ty)),
                    span,
                ) else {
                    return HirExpr::error(span);
                };
                return HirExpr::call(
                    CallTarget::ClassInit {
                        class_def: tdef,
                        type_args: final_targs.clone(),
                        supplied_fields: mapping,
                    },
                    hargs,
                    Ty::Class {
                        def: tdef,
                        args: final_targs,
                    },
                    span,
                );
            }
            emit_label_mismatch(
                self.ctx,
                &c.name,
                arg_labels,
                span,
                args,
                &[init_def],
                self.bag,
            );
            return HirExpr::error(span);
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "`{}` cannot be constructed directly",
                self.ctx.def_name(tdef)
            ))
            .with_code("E0364")
            .with_primary_label(span, "not constructible"),
        );
        HirExpr::error(span)
    }

    /// Match labels and visibility separately for structs and classes. Both
    /// generated initializers infer their field types from the same rules.
    pub(super) fn check_memberwise_arguments<'b>(
        &mut self,
        name: &str,
        generics: &[crate::hir::HirGenericParam],
        type_args: &[Ty],
        fields: impl ExactSizeIterator<Item = (&'b CallArg, &'b Ty)> + Clone,
        span: Span,
    ) -> Option<(Vec<Ty>, Vec<HirExpr>)> {
        if !self.check_explicit_type_arg_arity(name, generics.len(), type_args.len(), span) {
            return None;
        }
        if generics.is_empty() {
            // Ordinary records need neither a substitution nor deferred slots.
            let arguments = fields
                .map(|(arg, field)| {
                    let value = self.check_call_arg(arg, Some(field));
                    self.check_argument_fits(field, &value, arg, "field value");
                    value
                })
                .collect();
            return Some((Vec::new(), arguments));
        }
        // Preserve the known parts of each field. For example [UInt8: T]
        // constrains the key literal even before the value tells us T.
        let mut subst = HashMap::with_capacity(generics.len());
        for (index, param) in generics.iter().enumerate() {
            let ty = type_args
                .get(index)
                .cloned()
                .unwrap_or_else(|| self.fresh_infer());
            subst.insert(param.id, ty);
        }
        let checked = self.infer_arguments(fields.clone(), generics, &mut subst, None);
        let mut types = Vec::with_capacity(generics.len());
        for param in generics {
            let Some(ty) = subst.get(&param.id).filter(|ty| !ty.contains_infer()) else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer type argument `{}` for `{name}`",
                        param.name
                    ))
                    .with_code("E0359")
                    .with_primary_label(span, "supply the type argument or annotate the result"),
                );
                return None;
            };
            types.push(ty.clone());
        }
        self.check_generic_param_bounds(name, generics, &types, span);

        // Earlier empty collections and missing payloads need their final
        // element layouts before the constructor crosses into MIR.
        let mut arguments = Vec::with_capacity(fields.len());
        for ((arg, field), value) in fields.zip(checked) {
            let mut value = value?;
            let expected = field.substitute(&subst, None);
            results::complete_argument(self.ctx, &mut value, &expected);
            self.check_argument_fits(&expected, &value, arg, "field value");
            arguments.push(value);
        }
        Some((types, arguments))
    }

    pub(super) fn check_numeric_conversion(
        &mut self,
        target: Ty,
        args: &[CallArg],
        span: Span,
    ) -> HirExpr {
        let bad_args = |this: &mut Self| {
            let name = this.ctx.display_ty(&target);
            let example = if target == Ty::Float64 {
                format!("expected `{name}(value)`")
            } else {
                format!(
                    "use `{name}(value)`, `{name}(exactly: value)` or `{name}(truncatingIfNeeded: value)`"
                )
            };
            this.invalid_constructor(
                span,
                format!("`{name}` requires one numeric argument"),
                example,
            )
        };
        let [input] = args else { return bad_args(self) };
        let mode = match input.label.as_ref().map(|s| s.name.as_str()) {
            None => NumericConversion::Checked,
            Some("exactly") if matches!(target, Ty::Int(_)) => NumericConversion::Exact,
            Some("truncatingIfNeeded") if matches!(target, Ty::Int(_)) => {
                NumericConversion::Truncating
            }
            _ => return bad_args(self),
        };
        let integers_only = mode != NumericConversion::Checked;
        let arg = self.check_call_arg(input, None);
        let valid = matches!(arg.ty, Ty::Int(_) | Ty::Error)
            || !integers_only
                && (arg.ty == Ty::Float64 || arg.ty == Ty::Bool && matches!(target, Ty::Int(_)));
        if !valid {
            let actual = self.ctx.display_ty(&arg.ty);
            let expected = if integers_only {
                "an integer"
            } else {
                "a number"
            };
            self.bag.emit(
                Diagnostic::error(format!("invalid conversion from `{actual}`"))
                    .with_code("E0236")
                    .with_primary_label(arg.span, format!("expected {expected}")),
            );
        }
        HirExpr::call(
            CallTarget::NumericConversion(mode),
            vec![arg],
            if mode == NumericConversion::Exact {
                Ty::optional(target)
            } else {
                target
            },
            span,
        )
    }

    pub(super) fn invalid_constructor(
        &mut self,
        span: Span,
        message: impl Into<String>,
        help: impl Into<String>,
    ) -> HirExpr {
        self.bag.emit(
            Diagnostic::error(message)
                .with_code("E0236")
                .with_primary_label(span, help),
        );
        HirExpr::error(span)
    }

    pub(super) fn check_builtin_opaque_ctor(
        &mut self,
        wk: WellKnown,
        type_args: &[Ty],
        args: &[CallArg],
        span: Span,
    ) -> HirExpr {
        // Most handles infer their payload from the initial value. A
        // service has no such argument and needs a type or an outer hint.
        if let Some(handle) = self.ctx.opaques.get(&wk.def_id())
            && (!type_args.is_empty() || wk == WellKnown::Service)
            && !crate::collect::check_type_arity(
                &handle.name,
                handle.generics.len(),
                type_args.len(),
                span,
                self.bag,
            )
        {
            return HirExpr::error(span);
        }
        if !crate::collect::check_atomic_argument(wk.def_id(), type_args, span, self.bag) {
            return HirExpr::error(span);
        }

        // Type-check the argument at the boundary. Lowering must never guess an
        // initial value or silently discard extra arguments and their effects.
        let mut inputs = Vec::new();
        let mut constructor = wk;
        let generics = match wk {
            WellKnown::Atomic | WellKnown::Semaphore | WellKnown::Pool => {
                let label = if wk == WellKnown::Pool {
                    Some("limit")
                } else {
                    None
                };
                let [arg] = args else {
                    return self.invalid_int_handle(wk, span);
                };
                if arg.label.as_ref().map(|l| l.name.as_str()) != label {
                    return self.invalid_int_handle(wk, span);
                }
                let value = self.check_call_arg(arg, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &value.ty, arg.span, "initial value");
                inputs.push(value);
                if wk == WellKnown::Pool {
                    constructor = WellKnown::PoolCtor;
                }
                if wk == WellKnown::Atomic {
                    vec![Ty::int()]
                } else {
                    vec![]
                }
            }
            WellKnown::Mutex => {
                let [CallArg { label: None, .. }] = args else {
                    return self.invalid_constructor(
                        span,
                        "`Mutex` requires one initial value",
                        "expected `Mutex(value)`",
                    );
                };
                let value = self.check_call_arg(&args[0], type_args.first());
                let ty = value.ty.clone();
                if let Some(expected) = type_args.first() {
                    self.check_assignable(expected, &ty, value.span, "Mutex initial value");
                }
                if !ty.is_error()
                    && !satisfies_trait(self.ctx, &ty, WellKnown::Send.def_id(), &self.where_env)
                {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`Mutex` payload type `{}` must conform to `Send`",
                            self.ctx.display_ty(&ty)
                        ))
                        .with_code("E0370")
                        .with_primary_label(value.span, "not `Send`"),
                    );
                }
                inputs.push(value);
                vec![ty]
            }
            WellKnown::Service | WellKnown::Cancellation | WellKnown::Hasher => {
                if !args.is_empty() {
                    return self.invalid_constructor(
                        span,
                        format!("`{wk:?}()` takes no arguments"),
                        "expected 0 arguments",
                    );
                }
                if wk == WellKnown::Service {
                    vec![type_args.first().cloned().unwrap_or(Ty::Error)]
                } else {
                    vec![]
                }
            }
            _ => {
                return self.invalid_constructor(
                    span,
                    "this type cannot be constructed directly",
                    "use a factory function",
                );
            }
        };
        let ty = Ty::well_known_opaque(wk, generics.clone());
        HirExpr::call(
            CallTarget::direct(constructor.def_id(), generics),
            inputs,
            ty,
            span,
        )
    }

    pub(super) fn invalid_int_handle(&mut self, wk: WellKnown, span: Span) -> HirExpr {
        match wk {
            WellKnown::Pool => self.invalid_constructor(
                span,
                "`tasks.Pool` requires a single `limit: Int` argument",
                "expected `tasks.Pool(limit: 64)`",
            ),
            WellKnown::Atomic => self.invalid_constructor(
                span,
                "`Atomic` requires 1 initial `Int` argument",
                "expected `Atomic(0)`",
            ),
            _ => self.invalid_constructor(
                span,
                "`Semaphore` requires one permit count",
                "expected `Semaphore(permits)`",
            ),
        }
    }

    pub(super) fn check_set_ctor(
        &mut self,
        type_args: &[Ty],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if !args.is_empty() {
            self.bag.emit(
                Diagnostic::error(
                    "`Set()` takes no arguments; use `Set.from([...])` to build from an array",
                )
                .with_code("E0236")
                .with_primary_label(span, "expected 0 arguments"),
            );
        }
        let elem_ty = type_args
            .first()
            .cloned()
            .or_else(|| match self.concrete_hint(expected) {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                self.bag.emit(
                    Diagnostic::error("cannot infer element type of empty `Set()`")
                        .with_code("E0367")
                        .with_primary_label(
                            span,
                            "add a type annotation such as `Set<Int>` or write `Set<Int>()`",
                        ),
                );
                Ty::Error
            });
        HirExpr::call(
            CallTarget::direct(WellKnown::SetCtor.def_id(), vec![elem_ty.clone()]),
            vec![],
            Ty::set(elem_ty),
            span,
        )
    }
}
