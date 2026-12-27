//! Expression, operator, literal, field, index, and propagation type checking.

use super::*;
use crate::language_forms::Form;
use finch_syntax::lexer::float_literal_value;

impl FnChecker<'_> {
    pub(super) fn check_value(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let value = self.check_expr(expr, expected);
        self.convert(value, expected)
    }

    pub(super) fn convert(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let value = self.convert_function(value, expected);
        self.box_existential(value, expected)
    }

    /// A sendable function can stand for a plain one. The other direction
    /// needs a proof for the captures, which the closure checks supply later.
    pub(super) fn convert_function(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let Some(wanted) = expected
            .map(|ty| self.where_env.normalize(self.ctx, ty))
            .and_then(|ty| ty.function_is_send())
        else {
            return value;
        };
        let ty = self.where_env.normalize(self.ctx, &value.ty);
        if ty.function_is_send().is_none_or(|held| held == wanted) {
            return value;
        }
        let span = value.span;
        HirExpr {
            ty: ty.with_function_send(wanted),
            kind: HirExprKind::ConvertFunction(Box::new(value)),
            span,
        }
    }

    pub(super) fn box_existential(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let Some(expected @ Ty::Existential { traits, .. }) = expected else {
            return value;
        };
        if value.ty == *expected || matches!(value.ty, Ty::Error | Ty::Never) {
            return value;
        }
        // Validate conformance and the Send bound before erasing the type.
        let span = value.span;
        self.check_assignable(expected, &value.ty, span, "existential conversion");
        let conformance = traits.first().and_then(|&bound| {
            find_conformance(self.ctx, &value.ty, bound, &self.where_env).map(|(c, _)| c.id)
        });
        HirExpr {
            kind: HirExprKind::BoxExistential {
                inner: Box::new(value),
                conformance,
            },
            ty: expected.clone(),
            span,
        }
    }

    /// Array elements, dictionary keys, and dictionary values each share
    /// one type. In [nil, .some(2)] the second item completes the first.
    pub(super) fn check_literal_item<'b>(
        &mut self,
        expr: &Expr,
        ty: &mut Option<Ty>,
        previous: impl Iterator<Item = &'b mut HirExpr>,
        context: &str,
    ) -> HirExpr {
        let hint = ty.as_ref().filter(|t| self.has_hint(t));
        let item = self.check_expr(expr, hint);
        let item = self.convert_function(item, ty.as_ref());
        if let Some(expected) = ty {
            self.check_fits(expected, &item, expr.span, context);
            if results::refine(expected, &item.ty) {
                for earlier in previous {
                    results::complete_argument(self.ctx, earlier, expected);
                }
            }
        } else if !item.ty.is_error() {
            *ty = Some(item.ty.clone());
        }
        item
    }

    pub(super) fn check_expr(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        if let Some(call) = self.drawn_call(expr, expected) {
            return call;
        }
        let result = self.infer_expression(expr, expected);
        if !result.ty.fits_expansion(None, None) {
            self.bag.emit(crate::ty::expansion_error(expr.span));
            return HirExpr::error(expr.span);
        }
        result
    }

    pub(super) fn check_integer_literal(
        &mut self,
        magnitude: u128,
        negative: bool,
        expected: Option<&Ty>,
        span: Span,
    ) -> (IntKind, Option<i128>) {
        let kind = match expected {
            Some(Ty::Int(kind)) => *kind,
            _ => IntKind::Int,
        };
        match kind.literal_value(magnitude, negative) {
            Some(value) => (kind, Some(value)),
            None => {
                let sign = if negative { "-" } else { "" };
                self.bag.emit(
                    Diagnostic::error(format!(
                        "integer literal `{sign}{magnitude}` overflows `{kind}`"
                    ))
                    .with_code(codes::E0347)
                    .with_primary_label(span, format!("does not fit in `{kind}`")),
                );
                (kind, None)
            }
        }
    }

    pub(super) fn integer_expression(
        &mut self,
        magnitude: u128,
        negative: bool,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        // Keep the known type for users of a failed binding. There is no
        // representable value to put in the HIR or pass on to codegen.
        let (kind, value) = self.check_integer_literal(magnitude, negative, expected, span);
        HirExpr {
            kind: match value {
                Some(value) => HirExprKind::IntLit { value, kind },
                None => HirExprKind::Error,
            },
            ty: Ty::Int(kind),
            span,
        }
    }

    pub(super) fn infer_expression(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let discards = std::mem::take(&mut self.discards);
        let span = expr.span;
        let literal = self.literal_hint(expr, expected);
        let expected = literal.as_ref().or(expected);
        // A guard with `if let` would read better, but the Miri that CI pins
        // does not compile one.
        if matches!(expr.kind, ExprKind::ArrayLit(_) | ExprKind::DictLit(_))
            && let Some(value) = self.library_literal(expr, expected)
        {
            return value;
        }
        match &expr.kind {
            ExprKind::Grouped(inner) => self.check_expr(inner, expected),
            ExprKind::IntLit { value, .. } => {
                self.integer_expression(*value, false, expected, span)
            }
            ExprKind::FloatLit { raw } => {
                // The lexer reported a literal that has no value.
                let val = float_literal_value(raw).unwrap_or(0.0);
                HirExpr {
                    kind: HirExprKind::FloatLit(val),
                    ty: Ty::Float64,
                    span,
                }
            }
            ExprKind::BoolLit(b) => HirExpr {
                kind: HirExprKind::BoolLit(*b),
                ty: Ty::Bool,
                span,
            },
            ExprKind::NilLit => {
                // A fresh closure result alone gives no context for a
                // literal. The diagnostic should ask for an annotation.
                let ty = match expected.filter(|ty| self.has_hint(ty)) {
                    Some(t @ Ty::Optional(_)) => t.clone(),
                    Some(Ty::Error) => Ty::Error,
                    Some(other) => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "`nil` requires an optional type, expected `{}`",
                                self.ctx.display_ty(other)
                            ))
                            .with_code(codes::E0348)
                            .with_primary_label(span, "expected non-optional value"),
                        );
                        Ty::Error
                    }
                    None => {
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot infer optional type for `nil` without context",
                            )
                            .with_code(codes::E0348)
                            .with_primary_label(span, "add a type annotation such as `Int?`"),
                        );
                        Ty::Error
                    }
                };
                HirExpr {
                    kind: HirExprKind::NilLit,
                    ty,
                    span,
                }
            }
            ExprKind::StringLit(s) => HirExpr {
                kind: HirExprKind::StringLit(s.clone()),
                ty: Ty::String,
                span,
            },
            ExprKind::InterpolatedString(parts) => {
                let mut hparts = Vec::with_capacity(parts.len());
                for p in parts {
                    match p {
                        StringPart::Literal(lit) => {
                            hparts.push(HirStringPart::Literal(lit.clone()))
                        }
                        StringPart::Formatted(field) => {
                            let value = Box::new(self.check_expr(&field.value, None));
                            let width = field
                                .width
                                .as_ref()
                                .map(|e| Box::new(self.check_expr(e, Some(&Ty::int()))));
                            let precision = field
                                .precision
                                .as_ref()
                                .map(|e| Box::new(self.check_expr(e, Some(&Ty::int()))));
                            let checked = crate::hir::HirFormatField {
                                span: field.span,
                                value,
                                width,
                                precision,
                                label: field.label.clone(),
                                conversion: field.conversion,
                                spec: field.spec.clone(),
                            };
                            crate::formatting::check_field(
                                self.ctx,
                                &self.where_env,
                                &checked,
                                self.bag,
                            );
                            hparts.push(HirStringPart::Formatted(Box::new(checked)));
                        }
                    }
                }
                HirExpr {
                    kind: HirExprKind::InterpolatedString(hparts),
                    ty: Ty::String,
                    span,
                }
            }
            ExprKind::SelfVal => {
                if let Some(loc) = self.lookup_local("self") {
                    self.record_capture(loc, false, false, span);
                    let ty = self.locals[loc.index()].ty.clone();
                    HirExpr {
                        kind: HirExprKind::Local(loc),
                        ty,
                        span,
                    }
                } else {
                    self.bag.emit(
                        Diagnostic::error("`self` is not available in this context")
                            .with_code(codes::E0349)
                            .with_primary_label(span, "no `self` receiver in scope"),
                    );
                    HirExpr::error(span)
                }
            }
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    self.record_capture(loc, false, false, ident.span);
                    let ty = self.locals[loc.index()].ty.clone();
                    return HirExpr {
                        kind: HirExprKind::Local(loc),
                        ty,
                        span,
                    };
                }
                if let Some(&ml_id) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&ident.name))
                {
                    let ty = self.ctx.module_lets[&ml_id].ty.clone();
                    return HirExpr {
                        kind: HirExprKind::ModuleLet(ml_id),
                        ty,
                        span,
                    };
                }
                // Check if this is a bare function value reference (`makeCache`, `tracedScope`, etc.)!
                if let Some(defs) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.funcs_by_base.get(&ident.name))
                    && defs.len() == 1
                {
                    let fdef = defs[0];
                    return self.function_reference(fdef, None, expected, span);
                }
                // Fall back to a unique public function from an imported standard library module.
                if let [fdef] = self.imported_std_functions(&ident.name)[..] {
                    return self.function_reference(fdef, None, expected, span);
                }
                let error = self
                    .ctx
                    .test_file_item_error(self.module_id, &ident.name, ident.span)
                    .or_else(|| {
                        self.ctx
                            .test_import_error(self.module_id, &ident.name, ident.span)
                    })
                    .or_else(|| {
                        self.ctx
                            .test_std_item_error(self.module_id, &ident.name, ident.span, false)
                    })
                    .or_else(|| self.unusable_name(ident, expected))
                    .unwrap_or_else(|| {
                        Diagnostic::error(format!(
                            "cannot find value `{}` in this scope",
                            ident.name
                        ))
                        .with_code(codes::E0337)
                        .with_primary_label(ident.span, "not found in scope")
                        .with_hint(hints::value(&ident.name))
                    });
                self.bag.emit(error);
                HirExpr::error(span)
            }
            ExprKind::ImplicitMember(member) => {
                // Contextual unit enum case (e.g. `.none`, `.absent`, `.nfc`, `.granted`)!
                let found =
                    self.contextual_case(expected, member, span, constructors::CaseForm::Unit);
                let (Ok((enum_def, tag, _)), Some(exp)) = (found, expected) else {
                    return HirExpr::error(span);
                };
                if let Some(case) = self.enum_case(enum_def, tag) {
                    self.check_enum_unit(&case, span);
                }
                HirExpr {
                    kind: HirExprKind::EnumUnit {
                        enum_def,
                        tag,
                        name_span: member.span,
                    },
                    ty: exp.clone(),
                    span,
                }
            }
            ExprKind::Tuple(elems) => {
                if elems.is_empty() {
                    return HirExpr {
                        kind: HirExprKind::Tuple(vec![]),
                        ty: Ty::Void,
                        span,
                    };
                }
                let exp_fields: Option<&[TupleFieldTy]> = match expected {
                    Some(Ty::Tuple(fs)) if fs.len() == elems.len() => Some(fs.as_slice()),
                    _ => None,
                };
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut field_tys = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let exp_i = exp_fields.map(|fs| &fs[i].ty);
                    let he = self.check_value(&e.value, exp_i);
                    field_tys.push(TupleFieldTy {
                        label: e.label.as_ref().map(|l| l.name.clone()),
                        ty: he.ty.clone(),
                    });
                    h_elems.push(he);
                }
                HirExpr {
                    kind: HirExprKind::Tuple(h_elems),
                    ty: Ty::Tuple(field_tys),
                    span,
                }
            }
            ExprKind::ArrayLit(elems) => {
                let exp_elem = match expected {
                    Some(Ty::Array(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                if elems.is_empty() {
                    let Some(item) = exp_elem else {
                        return self.empty_literal(Form::List, expected, span);
                    };
                    return HirExpr {
                        kind: HirExprKind::ArrayLit(vec![]),
                        ty: Ty::array(item.clone()),
                        span,
                    };
                }
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut elem_ty = exp_elem.cloned();
                for e in elems {
                    let he = self.check_literal_item(
                        e,
                        &mut elem_ty,
                        h_elems.iter_mut(),
                        "array element",
                    );
                    h_elems.push(he);
                }
                HirExpr {
                    kind: HirExprKind::ArrayLit(h_elems),
                    ty: Ty::array(elem_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
            ExprKind::DictLit(pairs) => {
                let (exp_k, exp_v) = match expected {
                    Some(Ty::Dict(k, v)) => (Some(k.as_ref()), Some(v.as_ref())),
                    _ => (None, None),
                };
                if pairs.is_empty() {
                    if let (Some(k), Some(v)) = (exp_k, exp_v) {
                        return HirExpr {
                            kind: HirExprKind::DictLit(vec![]),
                            ty: Ty::dict(k.clone(), v.clone()),
                            span,
                        };
                    }
                    return self.empty_literal(Form::Entries, expected, span);
                }
                let mut h_pairs = Vec::with_capacity(pairs.len());
                let mut k_ty = exp_k.cloned();
                let mut v_ty = exp_v.cloned();
                for (k, v) in pairs {
                    let hk = self.check_literal_item(
                        k,
                        &mut k_ty,
                        h_pairs.iter_mut().map(|(k, _)| k),
                        "dictionary key",
                    );
                    let hv = self.check_literal_item(
                        v,
                        &mut v_ty,
                        h_pairs.iter_mut().map(|(_, v)| v),
                        "dictionary value",
                    );
                    h_pairs.push((hk, hv));
                }
                HirExpr {
                    kind: HirExprKind::DictLit(h_pairs),
                    ty: Ty::dict(k_ty.unwrap_or(Ty::Error), v_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
            ExprKind::Unary { op, operand } => {
                // Check a negative literal as a single signed value. Its
                // magnitude can be one larger than the positive maximum.
                if *op == UnaryOp::Neg
                    && let ExprKind::IntLit { value, .. } = operand.kind
                {
                    return self.integer_expression(value, true, expected, span);
                }
                let exp_op = match op {
                    UnaryOp::Not => Some(&Ty::Bool),
                    _ => expected,
                };
                let hop = self.check_expr(operand, exp_op);
                let ty = match op {
                    UnaryOp::Not => {
                        self.check_assignable(&Ty::Bool, &hop.ty, operand.span, "operand of `!`");
                        Ty::Bool
                    }
                    UnaryOp::Neg => {
                        if let Some(target) = self.sign_target(crate::operators::NEGATION, &hop.ty)
                        {
                            return crate::updates::operator_call(target, hop, vec![], span);
                        }
                        // An unsigned integer has no `Signed`, and `-` of one
                        // other than zero stops the program.
                        let signed = crate::operators::NEGATION.0.def_id();
                        if !hop.ty.is_error()
                            && !hop.ty.is_int()
                            && !satisfies_trait(self.ctx, &hop.ty, signed, &self.where_env)
                        {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot negate value of type `{}`",
                                    self.ctx.display_ty(&hop.ty)
                                ))
                                .with_code(codes::E0354)
                                .with_primary_label(span, "expected numeric type")
                                .with_help(self.sign_help(crate::operators::NEGATION.0, &hop.ty)),
                            );
                        }
                        hop.ty.clone()
                    }
                    UnaryOp::BitNot => {
                        if !hop.ty.is_error() && !hop.ty.is_int() {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "bitwise not `~` requires an integer, found `{}`",
                                    self.ctx.display_ty(&hop.ty)
                                ))
                                .with_code(codes::E0354)
                                .with_primary_label(span, "expected integer type"),
                            );
                        }
                        hop.ty.clone()
                    }
                };
                HirExpr {
                    kind: HirExprKind::Unary {
                        op: *op,
                        operand: Box::new(hop),
                    },
                    ty,
                    span,
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expected, span),
            ExprKind::FieldAccess { receiver, field } => {
                self.check_field_access(receiver, field, expected, span)
            }
            ExprKind::TupleIndex {
                receiver,
                index,
                index_span,
            } => {
                let rec = self.check_expr(receiver, None);
                self.tuple_member(rec, *index, *index_span, span)
            }
            ExprKind::OptionalChain { receiver, member } => {
                self.check_optional_chain(receiver, member, expected, span)
            }
            ExprKind::Call {
                callee,
                type_args,
                args,
            } => self.check_call(callee, type_args, args, expected, span),
            ExprKind::MethodSelector {
                receiver,
                name,
                labels,
            } => self.check_method_selector(receiver.as_deref(), name, labels, expected, span),
            ExprKind::Index { receiver, index } => self.check_index(receiver, index, span),
            ExprKind::Propagate(inner) => {
                // Propagate `?` supplies the enclosing function's error type `E` as expected context!
                // (`guide/src/actors-locks-and-cleanup.md#actors-with-servicestate`)!
                let enclosing_err = self.propagation_error();
                let exp_inner = match (expected, enclosing_err) {
                    (Some(ok), Some(e)) => Some(Ty::result(ok.clone(), e)),
                    (None, Some(e)) => Some(Ty::result(self.fresh_infer(), e)),
                    _ => None,
                };
                let hinner = self.check_expr(inner, exp_inner.as_ref());
                let ok_ty = self.check_propagate_result(&hinner.ty, span);
                HirExpr {
                    kind: HirExprKind::Propagate(Box::new(hinner)),
                    ty: ok_ty,
                    span,
                }
            }
            ExprKind::ForceUnwrap(inner) => {
                let hinner = self.check_expr(inner, None);
                let ty = self.unwrap_optional_ty(&hinner.ty, span);
                HirExpr {
                    kind: HirExprKind::ForceUnwrap(Box::new(hinner)),
                    ty,
                    span,
                }
            }
            ExprKind::Closure {
                params,
                ret_ty,
                body,
            } => self.check_closure(params, ret_ty.as_deref(), body, expected, span),
            ExprKind::Block(blk) => {
                self.discards = discards;
                let hb = self.check_block(blk, expected);
                let ty = hb.ty.clone();
                HirExpr {
                    kind: HirExprKind::Block(hb),
                    ty,
                    span,
                }
            }
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                self.scopes.push(HashMap::new());
                let hconds = self.check_conditions(conditions);
                self.discards = discards || else_branch.is_none();
                let mut hthen = self.check_block(then_branch, expected);
                self.scopes.pop();
                let mut helse = else_branch.as_ref().map(|eb| {
                    let hint = expected
                        .or_else(|| (!hthen.ty.is_never()).then_some(&hthen.ty))
                        .filter(|_| !discards || needs_context(eb));
                    self.discards = discards;
                    Box::new(self.check_value(eb, hint))
                });
                let ty = match &mut helse {
                    Some(eb) => {
                        if !hthen.ty.is_error()
                            && !eb.ty.is_error()
                            && !hthen.ty.is_never()
                            && !eb.ty.is_never()
                        {
                            results::complete_block(self.ctx, &mut hthen, &eb.ty);
                            results::complete_expr(self.ctx, eb, &hthen.ty);
                            if discards && !self.is_assignable(&hthen.ty, &eb.ty) {
                                ignore_block(&mut hthen);
                                ignore_value(eb);
                            }
                            self.check_fits(&hthen.ty, eb, eb.span, "`else` branch");
                        }
                        if hthen.ty.is_never() {
                            eb.ty.clone()
                        } else {
                            hthen.ty.clone()
                        }
                    }
                    None => Ty::Void,
                };
                HirExpr {
                    kind: HirExprKind::If {
                        conditions: hconds,
                        then_branch: hthen,
                        else_branch: helse,
                    },
                    ty,
                    span,
                }
            }
            ExprKind::Match { subject, arms } => {
                let hsubj = self.check_expr(subject, None);
                let mut harms: Vec<HirMatchArm> = Vec::with_capacity(arms.len());
                let mut arm_ty = expected.cloned();
                let mut differ = false;
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    let hpat = self.check_pattern(&arm.pattern, &hsubj.ty, false);
                    let hguard = arm.guard.as_ref().map(|g| {
                        let hg = self.check_expr(g, Some(&Ty::Bool));
                        self.check_assignable(&Ty::Bool, &hg.ty, g.span, "match guard");
                        hg
                    });
                    let hint = arm_ty
                        .as_ref()
                        .filter(|_| !discards || needs_context(&arm.body));
                    self.discards = discards;
                    let hbody = if let ExprKind::Closure {
                        params,
                        ret_ty: None,
                        body,
                    } = &arm.body.kind
                        && params.is_empty()
                        && !matches!(hint, Some(Ty::Fn { .. }))
                    {
                        let hb = self.check_block(body, hint);
                        let ty = hb.ty.clone();
                        HirExpr {
                            kind: HirExprKind::Block(hb),
                            ty,
                            span: arm.body.span,
                        }
                    } else {
                        self.check_value(&arm.body, hint)
                    };
                    self.scopes.pop();
                    if discards
                        && let Some(at) = &arm_ty
                        && !self.is_assignable(at, &hbody.ty)
                    {
                        differ = true;
                    } else if let Some(at) = &mut arm_ty {
                        self.check_fits(at, &hbody, arm.body.span, "match arm");
                        if results::refine(at, &hbody.ty) {
                            for previous in &mut harms {
                                results::complete_expr(self.ctx, &mut previous.body, at);
                            }
                        }
                    } else if !hbody.ty.is_error() && !hbody.ty.is_never() {
                        arm_ty = Some(hbody.ty.clone());
                    }
                    harms.push(HirMatchArm {
                        pattern: hpat,
                        guard: hguard,
                        body: hbody,
                        span: arm.span,
                    });
                }

                if differ {
                    harms.iter_mut().for_each(|arm| ignore_value(&mut arm.body));
                    arm_ty = None;
                }

                // The check reads the subject and every payload as
                // check_subpattern does. A where clause can identify an
                // associated type with a payload enum.
                let env = &self.where_env;
                check_match_exhaustiveness(self.ctx, env, &hsubj.ty, &harms, span, self.bag);

                let final_ty = if hsubj.ty.is_never()
                    || (!harms.is_empty() && harms.iter().all(|arm| arm.body.ty.is_never()))
                {
                    Ty::Never
                } else {
                    arm_ty.unwrap_or(Ty::Void)
                };
                HirExpr {
                    kind: HirExprKind::Match {
                        subject: Box::new(hsubj),
                        arms: harms,
                    },
                    ty: final_ty,
                    span,
                }
            }
            ExprKind::Check {
                kind,
                expr,
                source_text,
            } => self.test_check(*kind, expr, source_text, span),
            ExprKind::Wildcard => {
                self.bag.emit(
                    Diagnostic::error("`_` discards a value and cannot be read")
                        .with_code(codes::E0107)
                        .with_primary_label(span, "supply a value here"),
                );
                HirExpr::error(span)
            }
            ExprKind::SelfType | ExprKind::TypeApply { .. } => {
                self.bag.emit(hints::value_expected(span));
                HirExpr::error(span)
            }
            ExprKind::Error => HirExpr::error(span),
        }
    }

    pub(super) fn check_comparison(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> HirExpr {
        let equality = matches!(op, BinaryOp::Eq | BinaryOp::Ne);
        let (left, right) = if equality && matches!(lhs.kind, ExprKind::NilLit) {
            let right = self.check_expr(rhs, None);
            (self.check_expr(lhs, Some(&right.ty)), right)
        } else {
            let left = self.check_expr(lhs, None);
            let right = if equality && self.refuse_optional_case(op, (lhs, &left.ty), rhs) {
                HirExpr::error(rhs.span)
            } else {
                self.check_expr(rhs, Some(&left.ty))
            };
            (left, right)
        };
        if !left.ty.is_error() && !right.ty.is_error() {
            let refused =
                equality && self.refuse_optional_operand(op, (lhs, &left.ty), (rhs, &right.ty));
            if !refused {
                self.check_assignable(&left.ty, &right.ty, rhs.span, "comparison operand");
            }
            // Testing for absence never calls equality on the wrapped value.
            // The same HIR as .isNone/.isSome also preserves short lifetimes.
            if equality && matches!(left.ty, Ty::Optional(_)) {
                let is_some = op == BinaryOp::Ne;
                if is_absent_literal(&right) {
                    return presence_test(left, is_some, span);
                }
                if is_absent_literal(&left) {
                    return presence_test(right, is_some, span);
                }
            }
            let required = if equality {
                WellKnown::Equatable
            } else {
                WellKnown::Comparable
            };
            if !satisfies_trait(self.ctx, &left.ty, required.def_id(), &self.where_env) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "comparison requires `{}` to conform to `{}`",
                        self.ctx.display_ty(&left.ty),
                        self.ctx.def_name(required.def_id())
                    ))
                    .with_code(codes::E0356)
                    .with_primary_label(
                        span,
                        if matches!(left.ty, Ty::Existential { .. }) {
                            "erased values can have different concrete types. Compare before erasure or use one named type parameter"
                        } else if equality {
                            "provide an Equatable implementation or compare individual values"
                        } else {
                            "implement Comparable or compare a property that has an order"
                        },
                    ),
                );
            }
        }
        HirExpr {
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(left),
                rhs: Box::new(right),
            },
            ty: Ty::Bool,
            span,
        }
    }

    pub(super) fn check_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        match op {
            BinaryOp::Coalesce => {
                // `opt ?? fallback`: lhs is `T?`, rhs is `T`, result is `T`.
                let exp_lhs = expected.map(|t| Ty::optional(t.clone()));
                let hl = self.check_expr(lhs, exp_lhs.as_ref());
                let inner = self.unwrap_optional_ty(&hl.ty, lhs.span);
                let hr = self.check_value(rhs, Some(&inner));
                self.check_assignable(&inner, &hr.ty, rhs.span, "nil-coalescing fallback");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: inner,
                    span,
                };
            }
            BinaryOp::And | BinaryOp::Or => {
                let hl = self.check_expr(lhs, Some(&Ty::Bool));
                let hr = self.check_expr(rhs, Some(&Ty::Bool));
                self.check_assignable(&Ty::Bool, &hl.ty, lhs.span, "logical operand");
                self.check_assignable(&Ty::Bool, &hr.ty, rhs.span, "logical operand");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            BinaryOp::RangeHalfOpen | BinaryOp::RangeClosed => {
                let hl = self.check_expr(lhs, Some(&Ty::int()));
                let hr = self.check_expr(rhs, Some(&hl.ty));
                self.check_assignable(&hl.ty, &hr.ty, rhs.span, "range upper bound");
                let wk = if op == BinaryOp::RangeHalfOpen {
                    WellKnown::Range
                } else {
                    WellKnown::ClosedRange
                };
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl.clone()),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::well_known_opaque(wk, vec![hl.ty]),
                    span,
                };
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                return self.check_comparison(op, lhs, rhs, span);
            }
            _ => {}
        }

        // Arithmetic, and `+` for strings and arrays
        let before = self.bag.diagnostics().len();
        let (hl, hr) = if op == BinaryOp::Add
            && matches!(&lhs.kind, ExprKind::ArrayLit(items) if items.is_empty())
            && !matches!(expected, Some(Ty::Array(_)))
        {
            // `[]` says nothing about its elements, and evaluating it does nothing.
            let hr = self.check_expr(rhs, None);
            (self.check_expr(lhs, Some(&hr.ty)), hr)
        } else {
            let hl = self.check_expr(lhs, expected);
            let hr = self.check_expr(rhs, Some(&hl.ty));
            (hl, hr)
        };
        let ty = if hl.ty.is_error()
            || hr.ty.is_error()
            || self.invalid_array_operands(&hl.ty, before)
        {
            Ty::Error
        } else if hl.ty == hr.ty && (supports_operator(op, &hl.ty) || self.has_operator(op, &hl.ty))
        {
            hl.ty.clone()
        } else if let Some(error) = array_operand_error(self.ctx, op, &hl.ty, &hr.ty, rhs.span) {
            self.bag.emit(error.with_code(codes::E0356));
            Ty::Error
        } else if hl.ty == Ty::Float64 && hr.ty == Ty::Float64 {
            self.bag.emit(
                Diagnostic::error("this operator requires integer operands")
                    .with_code(codes::E0356)
                    .with_primary_label(
                        span,
                        "`Float64` supports arithmetic with `+`, `-`, `*` and `/`",
                    ),
            );
            Ty::Error
        } else if hl.ty == hr.ty {
            let mut error = Diagnostic::error(format!(
                "this operator is not defined for `{}`",
                self.ctx.display_ty(&hl.ty)
            ))
            .with_code(codes::E0356)
            .with_primary_label(span, "unsupported operation on this type");
            if let Some((required, _)) = crate::operators::binary(op)
                && (hl.ty.nominal_def().is_some() || matches!(hl.ty, Ty::Param { .. }))
            {
                error = error.with_help(self.sign_help(required, &hl.ty));
            }
            self.bag.emit(error);
            Ty::Error
        } else {
            let mut error = Diagnostic::error(format!(
                "mismatched operand types `{}` and `{}` for binary operator",
                self.ctx.display_ty(&hl.ty),
                self.ctx.display_ty(&hr.ty)
            ))
            .with_code(codes::E0356)
            .with_primary_label(
                span,
                "operand types must match exactly (no implicit numeric conversions)",
            );
            if self.has_operator(op, &hl.ty) && !supports_operator(op, &hl.ty) {
                error = error.with_help(format!(
                    "both sides of this operator are `{}`. Use a method for another type",
                    self.ctx.display_ty(&hl.ty)
                ));
            }
            self.bag.emit(error);
            Ty::Error
        };

        self.operation(op, hl, hr, ty, span)
    }

    /// `lhs op rhs` for an arithmetic operator with a result of type `ty`.
    /// Where a method does the work, this is a call of it, so that every later
    /// check treats both spellings the same: `appending` for an array, and
    /// otherwise the method of the standard trait. `Binary` remains for the
    /// numbers and texts of the language and for a reported error.
    pub(super) fn operation(
        &self,
        op: BinaryOp,
        lhs: HirExpr,
        rhs: HirExpr,
        ty: Ty,
        span: Span,
    ) -> HirExpr {
        if op == BinaryOp::Add && matches!(ty, Ty::Array(_)) {
            return crate::updates::join_arrays(lhs, &rhs, span);
        }
        let sign = crate::operators::binary(op);
        if let Some(target) = sign.and_then(|sign| self.sign_target(sign, &ty)) {
            return crate::updates::operator_call(target, lhs, vec![rhs], span);
        }
        HirExpr {
            ty,
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        }
    }

    /// The method that a sign calls on `ty`, unless the compiler emits the
    /// operation itself.
    fn sign_target(
        &self,
        (required, method): (WellKnown, WellKnown),
        ty: &Ty,
    ) -> Option<CallTarget> {
        let ty = self.where_env.normalize(self.ctx, ty);
        if crate::operators::builtin(required, &ty) {
            return None;
        }
        let key = &self.ctx.funcs.get(&method.def_id())?.callable_key;
        let is_trait = |of| of == required.def_id();
        let (_, target) = self.trait_method_target(&ty, key, false, is_trait)?;
        Some(target)
    }

    /// How `ty` gets the operator that `required` stands for.
    fn sign_help(&self, required: WellKnown, ty: &Ty) -> String {
        let required = self.ctx.def_name(required.def_id());
        match ty {
            Ty::Param { name, .. } => format!("add `{required}` to the bounds of `{name}`"),
            _ => format!("`{required}` gives this operator to a struct that implements it"),
        }
    }

    /// Whether a standard trait gives `ty` this operator, as `Comparable`
    /// gives `<`. A number of the language answers through the same traits.
    pub(super) fn has_operator(&self, op: BinaryOp, ty: &Ty) -> bool {
        crate::operators::binary(op).is_some_and(|(required, _)| {
            satisfies_trait(self.ctx, ty, required.def_id(), &self.where_env)
        })
    }

    /// A type before the dot, local or from a module, including `Self`, an
    /// explicit type application or a specialized alias.
    pub(super) fn type_receiver<'e>(&mut self, receiver: &'e Expr) -> Option<TypeReceiver<'e>> {
        let (base, type_args) = match &receiver.kind {
            ExprKind::TypeApply { target, type_args } => (target.as_ref(), type_args.as_slice()),
            _ => (receiver, &[][..]),
        };
        let (requested, visible) = match &base.kind {
            ExprKind::SelfType => (self.self_ty.as_ref()?.nominal_def()?, true),
            ExprKind::Ident(name) if self.lookup_local(&name.name).is_none() => {
                (self.lookup_type_def_unqualified(name)?, true)
            }
            ExprKind::FieldAccess { .. } => {
                let (_, _, id, visible) = self.module_type(base)?;
                (id, visible)
            }
            _ => return None,
        };
        let def = self.resolve_alias_def(requested)?;
        Some(TypeReceiver {
            base,
            type_args,
            requested,
            def,
            visible,
        })
    }

    pub(super) fn reject_private_receiver(&mut self, receiver: &TypeReceiver<'_>) -> bool {
        if !receiver.visible {
            let name = self.ctx.def_name(receiver.requested);
            self.report_private_type(&name, receiver.base.span);
        }
        !receiver.visible
    }

    /// `Type.case` without parentheses.
    pub(super) fn enum_unit_reference(
        &mut self,
        receiver: &TypeReceiver<'_>,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let &TypeReceiver {
            base,
            type_args,
            requested,
            def,
            ..
        } = receiver;
        let case = self
            .ctx
            .enums
            .get(&def)?
            .cases
            .iter()
            .find(|c| c.name == field.name)?;
        let case = case.clone();
        let tag = case.tag;
        if self.reject_private_receiver(receiver) {
            return Some(HirExpr::error(span));
        }
        self.check_enum_unit(&case, span);
        let mut args = self.resolve_types(type_args);
        if let Some(target) = self.call_alias_target(requested, &args, span) {
            let Some((_, fixed)) = target.nominal() else {
                return Some(HirExpr::error(span));
            };
            args = fixed;
        }
        if matches!(base.kind, ExprKind::SelfType) {
            // `Self` has the arguments of the `impl`.
            args = self
                .self_ty
                .as_ref()
                .map(Ty::nominal_args)
                .unwrap_or_default();
        }
        let name = self.ctx.def_name(def);
        let params = self.ctx.nominal_generics(def).to_vec();
        if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
            return Some(HirExpr::error(span));
        }
        if args.is_empty() && !params.is_empty() {
            let Some(known) = self.expected_arguments(def, expected) else {
                self.uninferred_case(&name, &params, &HashMap::new(), &field.name, span);
                return Some(HirExpr::error(span));
            };
            args = known;
        }
        self.check_generic_param_bounds(&name, &params, &args, span);
        let ty = results::enum_type(def, args);
        Some(HirExpr {
            kind: HirExprKind::EnumUnit {
                enum_def: def,
                tag,
                name_span: field.span,
            },
            ty,
            span,
        })
    }

    pub(super) fn integer_limit(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
    ) -> Option<(IntKind, i128)> {
        let base = match &receiver.kind {
            ExprKind::FieldAccess { receiver, .. } => receiver,
            _ => receiver,
        };
        let ExprKind::Ident(name) = &base.kind else {
            return None;
        };
        if self.lookup_local(&name.name).is_some() || self.type_params.ids.contains_key(&name.name)
        {
            return None;
        }
        if !matches!(field.name.as_str(), "min" | "max") {
            return None;
        }
        let kind = match self.module_type(receiver) {
            Some((_, _, id, visible)) => self.ctx.integer_alias(id).filter(|_| visible)?,
            None => bare_integer_type(self.ctx, self.module_id, receiver)?,
        };
        let mut limits = kind.limits().into_iter();
        let (_, value) = limits.find(|(name, _)| *name == field.name)?;
        Some((kind, value))
    }

    pub(super) fn check_field_access(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if let Some((kind, value)) = self.integer_limit(receiver, field) {
            return HirExpr {
                kind: HirExprKind::IntLit { value, kind },
                ty: Ty::Int(kind),
                span,
            };
        }
        // Check if receiver is a module qualifier (`scores.value`, `math.gcd`) or enum qualifier (`Lookup.absent`)!
        if let ExprKind::Ident(ident) = &receiver.kind
            && self.lookup_local(&ident.name).is_none()
            && let Some(tmid) = self.imported_module(ident)
        {
            // Module-qualified module `let`
            if let Some(&ml_id) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.values.get(&field.name))
            {
                let info = &self.ctx.module_lets[&ml_id];
                if !self.ctx.can_see(info.vis, tmid, self.module_id) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "binding `{}.{}` is private",
                            ident.name, field.name
                        ))
                        .with_code(codes::E0339)
                        .with_primary_label(field.span, "private module binding"),
                    );
                }
                return HirExpr {
                    kind: HirExprKind::ModuleLet(ml_id),
                    ty: info.ty.clone(),
                    span,
                };
            }
            // Module-qualified bare function value reference (`math.gcd`, `strings.isAscii`)
            if let Some(defs) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.funcs_by_base.get(&field.name))
                && defs.len() == 1
            {
                let fdef = defs[0];
                let sig = &self.ctx.funcs[&fdef];
                if !self.ctx.can_see(sig.vis, tmid, self.module_id) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "function `{}.{}` is private to module `{}`",
                            ident.name, field.name, ident.name
                        ))
                        .with_code(codes::E0234)
                        .with_primary_label(field.span, "private function"),
                    );
                    return HirExpr::error(span);
                }
                return self.function_reference(fdef, None, expected, span);
            }
        }
        if let Some(owner) = self.type_receiver(receiver) {
            let found = self
                .enum_unit_reference(&owner, field, expected, span)
                .or_else(|| self.static_let_reference(&owner, field, span));
            if let Some(found) = found {
                return found;
            }
        }
        if let Some(error) = self.unusable_member(receiver, field, None, expected, span) {
            return error;
        }

        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);

        self.check_property(rec, rec_ty, field, expected, span)
    }

    pub(super) fn check_index(&mut self, receiver: &Expr, index: &Expr, span: Span) -> HirExpr {
        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);
        match rec_ty {
            Ty::Array(elem) => {
                let idx = self.check_expr(index, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &idx.ty, index.span, "array index");
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: false,
                    },
                    ty: *elem,
                    span,
                }
            }
            Ty::Dict(k, v) => {
                let idx = self.check_expr(index, Some(&k));
                self.check_assignable(&k, &idx.ty, index.span, "dictionary key");
                // Dictionary lookup ALWAYS returns `V?` (`guide/src/basics.md`)!
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: true,
                    },
                    ty: Ty::optional(*v),
                    span,
                }
            }
            Ty::Opaque { def, .. } if def == WellKnown::Utf8View.def_id() => {
                let idx = self.check_expr(index, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &idx.ty, index.span, "byte index");
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: false,
                    },
                    ty: Ty::u8(),
                    span,
                }
            }
            Ty::String => {
                self.bag.emit(
                    Diagnostic::error("cannot index `String` with an integer or range subscript")
                        .with_code(codes::E0342)
                        .with_primary_label(span, "integer indexing on `String` is forbidden")
                        .with_help("use `text.utf8.firstIndex(of:)` to locate a byte, `text.slice(utf8: range)` to extract text, or `text.first(where:)` to find a character"),
                );
                HirExpr::error(span)
            }
            Ty::Error => HirExpr::error(span),
            other => self.check_library_index(rec, &other, index, span),
        }
    }

    pub(super) fn check_propagate_result(&mut self, operand_ty: &Ty, span: Span) -> Ty {
        let norm = self.where_env.normalize(self.ctx, operand_ty);
        match &norm {
            Ty::Result { ok, err } => {
                match &self.ret_ty {
                    Ty::Result {
                        err: expected_err, ..
                    } => {
                        let exp_e = (**expected_err).clone();
                        self.check_assignable(&exp_e, err, span, "propagated error");
                    }
                    Ty::Error => {}
                    Ty::Infer(_) => {
                        let result = self.ctx.display_ty(&norm);
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot use `?` in a closure whose result type is not known",
                            )
                            .with_code(codes::E0361)
                            .with_primary_label(span, "this returns early from the closure")
                            .with_help(format!(
                                "write the result type before `in`, as in `{{ {} -> {result} in ... }}`",
                                self.closure_params
                            )),
                        );
                        // The other returns of this closure have no context either.
                        self.ret_ty = Ty::Error;
                    }
                    other => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot use `?` in a function returning `{}` (expected `Result<_, _>`)",
                                self.ctx.display_ty(other)
                            ))
                            .with_code(codes::E0361)
                            .with_primary_label(span, "enclosing function does not return a `Result`"),
                        );
                    }
                }
                (**ok).clone()
            }
            Ty::Optional(_) => {
                self.bag.emit(
                    Diagnostic::error(
                        "postfix `?` only propagates `Result<T, E>`, not optional `T?`",
                    )
                    .with_code(codes::E0362)
                    .with_primary_label(span, "cannot apply `?` to an optional")
                    .with_help("use `guard let`, `if let`, `??`, or `?.` for optionals"),
                );
                Ty::Error
            }
            Ty::Error => Ty::Error,
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "postfix `?` requires a `Result<T, E>`, found `{}`",
                        self.ctx.display_ty(other)
                    ))
                    .with_code(codes::E0362)
                    .with_primary_label(span, "expected `Result`")
                    .with_help("`?` returns an error early. To choose between two values, write `if ok { a } else { b }`"),
                );
                Ty::Error
            }
        }
    }
}
