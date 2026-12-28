//! Construction of structs, classes and actors, and numeric conversions.

use std::collections::HashMap;

use finch_diagnostics::{Diagnostic, Span, codes};
use finch_syntax::ast::CallArg;

use super::literals::set_of;
use super::results::{self, CallContext};
use super::{FnChecker, ResolvedCall};
use crate::hints;
use crate::hir::{CallTarget, HirExpr, HirExprKind, NumericConversion};
use crate::ids::{CallableKey, DefId, WellKnown};
use crate::resolve::{
    LabelForm, LabelSlot, emit_label_form_mismatch, emit_label_mismatch, match_arguments,
};
use crate::ty::{BuiltinType, Ty};

fn uninferred_argument(parameter: &str, owner: &str, span: Span) -> Diagnostic {
    hints::cannot_infer(
        &format!("type argument `{parameter}` for `{owner}`"),
        span,
        "supply the type argument or annotate the result",
    )
}

impl FnChecker<'_> {
    /// Constructor and static lookups use the declared owner, but keep
    /// arguments fixed or rearranged by an alias. Check the alias's own
    /// bounds before its type parameters disappear in expansion.
    pub(super) fn call_alias_target(&mut self, id: DefId, args: &[Ty], span: Span) -> Option<Ty> {
        let alias = self.ctx.type_aliases.get(&id)?;
        let name = alias.name.clone();
        let params = alias.generics.clone();
        let is_constructed = alias.target.nominal_def().is_some()
            || BuiltinType::of_container(&alias.target).is_some();
        if args.is_empty() && !params.is_empty() && is_constructed {
            self.bag.emit(hints::cannot_infer(
                &format!("type arguments for alias `{name}`"),
                span,
                "supply the alias type arguments",
            ));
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

    /// Report a type of another module that only the standard library may
    /// construct or call.
    pub(super) fn reject_private_stdlib_type(&mut self, tdef: DefId, span: Span) -> bool {
        let def = self.ctx.defs.get(&tdef);
        let private = def.is_some_and(|d| !self.ctx.can_see(d.vis, d.module_id, self.module_id))
            && !self.ctx.is_trusted_stdlib_module(self.module_id);
        if private {
            let name = self.ctx.def_name(tdef);
            self.bag.emit(hints::private_stdlib_type(&name, span));
        }
        private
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
            if let Some((container, types)) = BuiltinType::of_container(&expanded) {
                let name = self.ctx.def_name(tdef);
                let input = (arg_labels, args);
                return self.construct_container(&name, container, &types, input, None, span);
            }
            if let Some(owner) = expanded.nominal() {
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

        if self.reject_private_stdlib_type(tdef, span) {
            return HirExpr::error(span);
        }

        // Built-in opaque runtime handle constructors.
        if let Some(wk) = WellKnown::from_def_id(tdef)
            && self.ctx.opaques.contains_key(&tdef)
        {
            return self.check_builtin_opaque_ctor(wk, &targs, args, span);
        }

        // 1. Check explicit `init` declarations first (`guide/src/structs-and-classes.md`)!
        if let Some(inits) = self.ctx.explicit_inits.get(&tdef).cloned()
            && !inits.is_empty()
        {
            if let Some((idef, mapping)) = self.first_form(&inits, arg_labels, args) {
                let sig = self.ctx.funcs[&idef].clone();
                if !self.ctx.can_see(sig.vis, sig.module_id, self.module_id) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "initializer `{}` of `{}` is private",
                            sig.callable_key,
                            self.ctx.def_name(tdef)
                        ))
                        .with_code(codes::E0364)
                        .with_primary_label(span, "initializer is private to its defining module")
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
                if !self.check_explicit_type_arg_arity(&name, generics.len(), targs.len(), span) {
                    return HirExpr::error(span);
                }
                let (receiver, subst) = self.bind_static_receiver(tdef, &sig, &targs, span);
                let target = CallTarget::direct(idef, vec![]);
                let call = ResolvedCall {
                    receiver: None,
                    type_args: &[],
                    args,
                    param_mapping: &mapping,
                    expected: CallContext::Direct(None),
                    span,
                };
                let call = self.check_call_with_sig(sig, receiver.as_ref(), target, subst, call);
                if let Ty::Class { args, .. } | Ty::Struct { args, .. } = &call.ty {
                    self.check_generic_param_bounds(&name, &generics, args, span);
                }
                return call;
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
            let Some(ops) = s.memberwise.clone() else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{}` has no accessible memberwise initializer",
                        s.name
                    ))
                    .with_code(codes::E0364)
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
                    .with_code(codes::E0364)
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
                            .with_code(codes::E0365)
                            .with_primary_label(args[i].span, "private field label not accepted by importers"),
                        );
                        return HirExpr::error(span);
                    }
                }
            }

            let Some((final_targs, hargs, supplied_fields)) = self.check_memberwise_init(
                (&s.name, &s.generics, s.span),
                &targs,
                &visible_fields,
                (arg_labels, args),
                span,
            ) else {
                return HirExpr::error(span);
            };
            return HirExpr::call(
                CallTarget::StructInit {
                    struct_def: tdef,
                    type_args: final_targs.clone(),
                    supplied_fields,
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
                    .with_code(codes::E0364)
                    .with_primary_label(span, "classes do not export generated initializers"),
                );
                return HirExpr::error(span);
            }
            if c.memberwise.is_none() {
                return HirExpr::error(span);
            }
            let fields: Vec<_> = c.fields.iter().collect();
            let Some((final_targs, hargs, supplied_fields)) = self.check_memberwise_init(
                (&c.name, &c.generics, c.span),
                &targs,
                &fields,
                (arg_labels, args),
                span,
            ) else {
                return HirExpr::error(span);
            };
            return HirExpr::call(
                CallTarget::ClassInit {
                    class_def: tdef,
                    type_args: final_targs.clone(),
                    supplied_fields,
                },
                hargs,
                Ty::Class {
                    def: tdef,
                    args: final_targs,
                },
                span,
            );
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "`{}` cannot be constructed directly",
                self.ctx.def_name(tdef)
            ))
            .with_code(codes::E0364)
            .with_primary_label(span, "not constructible"),
        );
        HirExpr::error(span)
    }

    /// `Set<Int>()` and `Set()`, and the same for an array and a dictionary. The
    /// rule is that of a struct with these parameters and without fields.
    /// `name` can be that of an alias.
    pub(super) fn construct_container(
        &mut self,
        name: &str,
        container: BuiltinType,
        type_args: &[Ty],
        (arg_labels, args): (&[Option<String>], &[CallArg]),
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if !args.is_empty() {
            let form = LabelForm {
                key: CallableKey::new("init", vec![]),
                slots: vec![],
                span: Span::DUMMY,
            };
            let hint = Some(hints::filled_container(container));
            emit_label_form_mismatch(name, arg_labels, span, args, &[form], hint, self.bag);
            return HirExpr::error(span);
        }
        let mut types = type_args.to_vec();
        if types.is_empty()
            && let Some(hint) = self.concrete_hint(expected)
            && let Some((wanted, known)) = BuiltinType::of_container(hint)
            && wanted == container
            && !known.iter().any(Ty::contains_infer)
        {
            types = known;
        }
        let params = container.params();
        if !self.check_explicit_type_arg_arity(name, params.len(), types.len(), span) {
            return HirExpr::error(span);
        }
        if types.is_empty() {
            self.bag.emit(uninferred_argument(params[0], name, span));
            return HirExpr::error(span);
        }
        let ty = container.instantiate(types, None);
        let kind = match container {
            BuiltinType::Dictionary => HirExprKind::DictLit(vec![]),
            _ => HirExprKind::ArrayLit(vec![]),
        };
        if let Ty::Set(item) = ty {
            let ty = Ty::Array(item);
            return set_of(HirExpr { kind, ty, span });
        }
        HirExpr { kind, ty, span }
    }

    /// Match a call of a generated initializer against the fields that its
    /// caller can see, in order, and check the values. Returns the type
    /// arguments, the values and the index of the field that each one sets.
    /// The first closure after the parentheses can omit the label of a
    /// function field, as in a call of a function.
    fn check_memberwise_init(
        &mut self,
        (name, generics, declared): (&str, &[crate::hir::HirGenericParam], Span),
        type_args: &[Ty],
        fields: &[&crate::collect::FieldInfo],
        (arg_labels, args): (&[Option<String>], &[CallArg]),
        span: Span,
    ) -> Option<(Vec<Ty>, Vec<HirExpr>, Vec<usize>)> {
        let slot = |i: usize| {
            let field = fields[i];
            LabelSlot {
                label: Some(field.name.as_str()),
                optional: field.has_default(),
                variadic: false,
            }
        };
        let Some(mapping) = match_arguments(
            fields.len(),
            slot,
            |i| matches!(fields[i].ty, Ty::Fn { .. }),
            arg_labels,
            args,
        ) else {
            let labels = fields.iter().map(|f| Some(f.name.clone())).collect();
            let form = LabelForm {
                key: CallableKey::new("init", labels),
                slots: (0..fields.len()).map(slot).collect(),
                span: declared,
            };
            emit_label_form_mismatch(name, arg_labels, span, args, &[form], None, self.bag);
            return None;
        };
        let (final_targs, values) = self.check_memberwise_arguments(
            name,
            generics,
            type_args,
            mapping
                .iter()
                .enumerate()
                .map(|(i, &fi)| (&args[i], &fields[fi].ty)),
            span,
        )?;
        let supplied = mapping.iter().map(|&fi| fields[fi].index).collect();
        Some((final_targs, values, supplied))
    }

    /// Check the values of fields that the caller has already matched to
    /// arguments. Structs and classes infer their field types by these rules.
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
                self.bag.emit(uninferred_argument(&param.name, name, span));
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
                    .with_code(codes::E0236)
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
                .with_code(codes::E0236)
                .with_primary_label(span, help),
        );
        HirExpr::error(span)
    }
}
