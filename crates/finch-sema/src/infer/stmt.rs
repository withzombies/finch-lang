//! Block, statement, condition, loop, and assignment target type checking.

use super::*;

impl FnChecker<'_> {
    pub(super) fn check_discarded_block(&mut self, block: &Block) -> HirBlock {
        self.discards = true;
        self.check_block(block, None)
    }

    pub(super) fn check_block(&mut self, blk: &Block, expected: Option<&Ty>) -> HirBlock {
        let discards = std::mem::take(&mut self.discards);
        self.scopes.push(HashMap::new());
        let mut stmts = Vec::new();
        let mut tail_expr = None;
        // A value-producing block can perform work before its result. Do
        // not turn the last statement of a loop or Void body into a return.
        let takes_value = blk.stmts.len() == 1 || expected.is_some_and(|ty| *ty != Ty::Void);

        for (idx, stmt) in blk.stmts.iter().enumerate() {
            let is_last = idx + 1 == blk.stmts.len();
            if is_last
                && takes_value
                && let StmtKind::Expr {
                    expr,
                    has_semi: false,
                } = &stmt.kind
                && !matches!(
                    expr.kind,
                    ExprKind::If {
                        else_branch: None,
                        ..
                    }
                )
            {
                self.discards = discards;
                let e = self.check_value(expr, expected);
                tail_expr = Some(Box::new(e));
                break;
            }
            if let Some(hs) = self.check_stmt(stmt) {
                stmts.push(hs);
            }
        }

        self.scopes.pop();
        // Only paths reaching the end of a block supply a value at a join.
        let ty = match &tail_expr {
            Some(tail) => tail.ty.clone(),
            None if stmts.iter().any(statement_diverges) => Ty::Never,
            None => Ty::Void,
        };
        HirBlock {
            stmts,
            tail_expr,
            ty,
            span: blk.span,
        }
    }

    pub(super) fn check_stmt(&mut self, stmt: &Stmt) -> Option<HirStmt> {
        let kind = match &stmt.kind {
            StmtKind::Let { pattern, ty, init } => {
                let (pattern, init) = self.check_binding("let", pattern, ty, init, stmt.span);
                HirStmtKind::Let { pattern, init }
            }
            StmtKind::Var { pattern, ty, init } => {
                let (pattern, init) = self.check_binding("var", pattern, ty, init, stmt.span);
                HirStmtKind::Var { pattern, init }
            }
            StmtKind::ParLet {
                name,
                ty,
                init,
                propagates,
                propagate_span,
            } => {
                let ann_ty = ty.as_ref().map(|te| self.resolve_type(te));
                let expected_init = if *propagates {
                    let enclosing_err = self.propagation_error().unwrap_or(Ty::Error);
                    ann_ty
                        .as_ref()
                        .map(|ok| Ty::result(ok.clone(), enclosing_err.clone()))
                        .or_else(|| {
                            if !enclosing_err.is_error() {
                                Some(Ty::result(self.fresh_infer(), enclosing_err))
                            } else {
                                None
                            }
                        })
                } else {
                    ann_ty.clone()
                };

                let hir_init = self.check_value(init, expected_init.as_ref());
                let bind_ty = if *propagates {
                    self.check_propagate_result(&hir_init.ty, propagate_span.unwrap_or(stmt.span))
                } else {
                    hir_init.ty.clone()
                };

                if let Some(a) = &ann_ty {
                    self.check_assignable(a, &bind_ty, init.span, "`par let` binding");
                }
                let final_ty = ann_ty.unwrap_or(bind_ty);
                let local = self.declare(&name.name, final_ty, name.span);
                local.is_par_let = true;
                local.par_let_propagates = *propagates;
                let loc = local.id;
                HirStmtKind::ParLet {
                    local: loc,
                    init: hir_init,
                    propagates: *propagates,
                    propagate_span: *propagate_span,
                }
            }
            StmtKind::Assign { target, op, value } => {
                let before = self.bag.diagnostics().len();
                let (hir_target, target_ty) = self.check_assign_target(target);
                let expected_val = if matches!(target_ty, Ty::Error | Ty::Infer(_)) {
                    None
                } else {
                    Some(&target_ty)
                };
                let hir_val = self.check_value(value, expected_val);
                if !target_ty.is_error()
                    && !hir_val.ty.is_error()
                    && !self.invalid_array_operands(&target_ty, before)
                {
                    if let Some(binary) = op.binary()
                        && let Some(error) = self.compound_assignment_error(
                            binary,
                            &hir_target,
                            &target_ty,
                            &hir_val.ty,
                            stmt.span,
                        )
                    {
                        self.bag.emit(error);
                    } else {
                        self.check_fits(&target_ty, &hir_val, value.span, "assignment");
                    }
                }
                HirStmtKind::Assign {
                    target: hir_target,
                    op: *op,
                    value: hir_val,
                }
            }
            StmtKind::Return(opt_expr) => {
                let expected = if self.ret_ty == Ty::Void {
                    None
                } else {
                    Some(self.ret_ty.clone())
                };
                let hir_expr = opt_expr.as_ref().map(|e| {
                    let value = self.check_expr(e, expected.as_ref());
                    self.convert_function(value, expected.as_ref())
                });
                match (&hir_expr, &self.ret_ty) {
                    // A bare return constrains a fresh result exactly as
                    // `return ()` does. A known wrapper such as Result<T, E>
                    // still needs a value, even while its payload is unknown.
                    (None, Ty::Infer(_)) => self.ret_ty = Ty::Void,
                    (None, ty) if ty.contains_infer() => {
                        self.bag.emit(
                            Diagnostic::error("missing return value in closure")
                                .with_code("E0332")
                                .with_primary_label(
                                    stmt.span,
                                    "a bare return requires a `Void` result",
                                ),
                        );
                    }
                    (None, ty) if *ty != Ty::Void && !ty.is_error() && !ty.is_never() => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "missing return value of type `{}`",
                                self.ctx.display_ty(ty)
                            ))
                            .with_code("E0332")
                            .with_primary_label(
                                stmt.span,
                                format!("expected `{}`", self.ctx.display_ty(ty)),
                            ),
                        );
                    }
                    (Some(e), ty) if *ty == Ty::Void && e.ty != Ty::Void && !e.ty.is_error() => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "unexpected return value of type `{}` in `Void` function",
                                self.ctx.display_ty(&e.ty)
                            ))
                            .with_code("E0332")
                            .with_primary_label(e.span, "function returns `Void`"),
                        );
                    }
                    (Some(e), ty) if !ty.is_error() && !e.ty.is_error() && !e.ty.is_never() => {
                        let expected_ty = ty.clone();
                        self.check_fits(&expected_ty, e, e.span, "return value");
                        // In an inferred closure the first complete return also
                        // supplies the context for later returns on other paths.
                        if self.ret_ty.contains_infer() {
                            self.pending_returns |= e.ty.contains_infer();
                            results::refine(&mut self.ret_ty, &e.ty);
                        }
                    }
                    _ => {}
                }
                HirStmtKind::Return(hir_expr)
            }
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                // Each condition sees earlier bindings. The failure path sees
                // only the outer names, even if a later condition failed.
                self.scopes.push(HashMap::new());
                let hir_conds = self.check_conditions(conditions);
                let bindings = self.scopes.pop();

                let hir_else = self.check_discarded_block(else_body);
                if let (Some(outer), Some(bindings)) = (self.scopes.last_mut(), bindings) {
                    outer.extend(bindings);
                }

                HirStmtKind::Guard {
                    conditions: hir_conds,
                    else_body: hir_else,
                }
            }
            StmtKind::While { conditions, body } => {
                self.scopes.push(HashMap::new());
                let hir_conds = self.check_conditions(conditions);
                let prev_loop = self.in_loop;
                self.in_loop = true;
                let hir_body = self.check_discarded_block(body);
                self.in_loop = prev_loop;
                self.scopes.pop();
                HirStmtKind::While {
                    conditions: hir_conds,
                    body: hir_body,
                }
            }
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                let hir_iter = self.check_expr(iterable, None);
                // `for` is the ONLY construct that implicitly supplies a traversal `Scope`
                // to `Iterable.cursor(in:)` (`guide/src/stdlib/prelude.md#iterable-and-cursor`).
                let (conf_id, cursor_ty, item_ty) =
                    self.resolve_for_iterable(&hir_iter.ty, iterable.span);
                self.scopes.push(HashMap::new());
                let hir_pat = self.check_pattern(pattern, &item_ty, false);
                let prev_loop = self.in_loop;
                self.in_loop = true;
                let hir_body = self.check_discarded_block(body);
                self.in_loop = prev_loop;
                self.scopes.pop();
                HirStmtKind::For {
                    pattern: hir_pat,
                    iterable: Box::new(hir_iter),
                    iterable_conformance: conf_id,
                    cursor_ty,
                    item_ty,
                    body: hir_body,
                }
            }
            StmtKind::Break => {
                if !self.in_loop {
                    self.bag.emit(
                        Diagnostic::error("`break` is only allowed inside a loop")
                            .with_code("E0333")
                            .with_primary_label(stmt.span, "outside of any loop"),
                    );
                }
                HirStmtKind::Break
            }
            StmtKind::Continue => {
                if !self.in_loop {
                    self.bag.emit(
                        Diagnostic::error("`continue` is only allowed inside a loop")
                            .with_code("E0333")
                            .with_primary_label(stmt.span, "outside of any loop"),
                    );
                }
                HirStmtKind::Continue
            }
            StmtKind::Expr { expr, .. } => {
                self.discards = true;
                let he = self.check_expr(expr, None);
                HirStmtKind::Expr(he)
            }
            StmtKind::Decl(decl) => {
                // The parser has reported it. A use of the name is not a
                // second error, and it must not find another declaration.
                if let Some(name) = decl.kind.name() {
                    self.declare(&name.name, Ty::Error, name.span);
                }
                return None;
            }
            StmtKind::Error => return None,
        };

        Some(HirStmt {
            kind,
            span: stmt.span,
        })
    }

    /// A stored field that an assignment replaces. `receiver` is the source
    /// of the checked `owner`.
    pub(super) fn check_field_target(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        owner: HirExpr,
        def: DefId,
        args: &[Ty],
        span: Span,
    ) -> (HirAssignTarget, Ty) {
        let ty = self.where_env.normalize(self.ctx, &owner.ty);
        let is_class = matches!(ty, Ty::Class { .. });
        let name = self.ctx.def_name(def);
        let wildcard = (HirAssignTarget::Wildcard, Ty::Error);
        let is_named = |property: &ComputedPropInfo| property.name == field.name;
        if self.ctx.computed_properties(def).iter().any(is_named) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot assign to read-only computed property `{name}.{}`",
                    field.name
                ))
                .with_code("E0338")
                .with_primary_label(field.span, "computed properties have no setter"),
            );
            return wildcard;
        }
        let mut stored = self.ctx.stored_fields(def).iter();
        let Some(info) = stored.find(|f| f.name == field.name).cloned() else {
            let kind = if is_class { "class" } else { "type" };
            self.bag.emit(
                Diagnostic::error(format!(
                    "{kind} `{}` has no field `{}`",
                    self.ctx.display_ty(&ty),
                    field.name
                ))
                .with_code("E0341")
                .with_primary_label(field.span, "unknown field"),
            );
            return wildcard;
        };
        if self.ctx.is_actor(&ty) {
            self.check_actor_field(&owner, &info.name, field.span);
        }
        if self.ctx.def_module(def) != Some(self.module_id) && !info.vis.is_pub() {
            let kind = if is_class { "class " } else { "" };
            self.bag.emit(
                Diagnostic::error(format!(
                    "field `{}` of {kind}`{name}` is private",
                    info.name
                ))
                .with_code("E0339")
                .with_primary_label(field.span, "private field"),
            );
        }
        // `init` stores each field for the first time. A class `var` field
        // can change through a `let` binding. A struct is replaced instead.
        let is_self = matches!(receiver.kind, ExprKind::SelfVal);
        let refusal = if is_self && self.func_kind == FuncKind::Init {
            None
        } else if is_self && !is_class {
            Some((
                format!(
                    "cannot mutate `self.{}`: struct `self` is immutable",
                    field.name
                ),
                span,
                "return a replacement using `self.copy(...)` instead",
            ))
        } else if !info.is_var {
            let on = if is_class {
                format!(" on class `{name}`")
            } else {
                String::new()
            };
            Some((
                format!(
                    "cannot assign to immutable `let` field `{}`{on}",
                    field.name
                ),
                field.span,
                "field declared with `let`",
            ))
        } else if !is_class && !self.check_mutable_value_path(&owner) {
            Some((
                format!(
                    "cannot mutate field `{}` through an immutable value path",
                    field.name
                ),
                span,
                "binding or enclosing path is immutable (`let`)",
            ))
        } else {
            None
        };
        if let Some((message, span, label)) = refusal {
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code("E0340")
                    .with_primary_label(span, label),
            );
        }
        let subst = bind_generics(self.ctx.nominal_generics(def), args);
        let target = HirAssignTarget::Field {
            receiver: Box::new(owner),
            field_index: info.index,
            field_name: info.name,
            is_class_field: is_class,
            is_weak: is_class && info.is_weak,
        };
        (target, info.ty.substitute(&subst, None))
    }

    /// The pattern and value of a `let` or `var`.
    pub(super) fn check_binding(
        &mut self,
        keyword: &str,
        pattern: &ast::Pattern,
        ty: &Option<ast::TypeExpr>,
        init: &Option<Expr>,
        span: Span,
    ) -> (HirPattern, Option<HirExpr>) {
        let declared = ty.as_ref().map(|ty| self.resolve_type(ty));
        let init = init
            .as_ref()
            .map(|init| self.check_expr(init, declared.as_ref()))
            .map(|init| self.convert_function(init, declared.as_ref()));
        if let (Some(ty), Some(init)) = (&declared, &init) {
            self.check_fits(ty, init, init.span, "initializer");
        }
        let ty = declared.or_else(|| Some(init.as_ref()?.ty.clone()));
        let ty = ty.unwrap_or_else(|| {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{keyword}` declaration requires either a type annotation or an initializer"
                ))
                .with_code("E0330")
                .with_primary_label(span, "type cannot be inferred"),
            );
            Ty::Error
        });
        (self.check_pattern(pattern, &ty, keyword == "var"), init)
    }

    pub(super) fn check_conditions(&mut self, conditions: &[IfCondition]) -> Vec<HirCondition> {
        let mut out = Vec::with_capacity(conditions.len());
        for cond in conditions {
            match cond {
                IfCondition::Expr(e) => {
                    let he = self.check_expr(e, Some(&Ty::Bool));
                    self.check_assignable(&Ty::Bool, &he.ty, e.span, "condition");
                    out.push(HirCondition::Expr(he));
                }
                IfCondition::Let {
                    pattern,
                    ty,
                    value,
                    span,
                } => {
                    let hv = match (value, &pattern.kind) {
                        (Some(v), _) => self.check_expr(v, None),
                        (None, ast::PatternKind::Binding { name, .. }) => {
                            let ident_expr = Expr {
                                id: ast::NodeId::DUMMY,
                                kind: ExprKind::Ident(name.clone()),
                                span: name.span,
                            };
                            self.check_expr(&ident_expr, None)
                        }
                        // The parser has reported the missing value.
                        (None, _) => HirExpr::error(*span),
                    };
                    let unwrapped = self.unwrap_condition(&hv.ty, *span);
                    let final_ty = if let Some(te) = ty {
                        let a = self.resolve_type(te);
                        self.check_assignable(&a, &unwrapped, *span, "`if let` binding");
                        a
                    } else {
                        unwrapped
                    };
                    out.push(self.bind_condition(pattern, &final_ty, hv));
                }
                IfCondition::Case { pattern, value, .. } => {
                    let hv = self.check_expr(value, None);
                    let hp = self.check_pattern(pattern, &hv.ty, false);
                    out.push(HirCondition::Case {
                        pattern: hp,
                        value: hv,
                    });
                }
            }
        }
        out
    }

    pub(super) fn resolve_for_iterable(
        &mut self,
        iter_ty: &Ty,
        span: Span,
    ) -> (Option<crate::ids::ConformanceId>, Ty, Ty) {
        let norm = self.where_env.normalize(self.ctx, iter_ty);
        if norm.is_error() {
            return (None, Ty::Error, Ty::Error);
        }
        let iterable_def = WellKnown::Iterable.def_id();
        let sequence_def = WellKnown::Sequence.def_id();
        let cursor_def = WellKnown::Cursor.def_id();
        if let Some(item) = builtin_iterable_item(&norm) {
            return (None, crate::traits::iter_projection(norm), item);
        }
        if satisfies_trait(self.ctx, &norm, iterable_def, &self.where_env) {
            // A cursor borrows the current position. A Sequence opens one
            // fresh cursor, and a scoped Iterable supplies its own factory.
            let id = [iterable_def, sequence_def]
                .into_iter()
                .find_map(|trait_def| {
                    find_conformance(self.ctx, &norm, trait_def, &self.where_env).map(|(c, _)| c.id)
                });
            let cursor = if satisfies_trait(self.ctx, &norm, cursor_def, &self.where_env) {
                norm
            } else {
                self.where_env
                    .normalize(self.ctx, &crate::traits::iter_projection(norm))
            };
            let item = self.where_env.normalize(
                self.ctx,
                &Ty::AssocProj {
                    base: Box::new(cursor.clone()),
                    trait_def: cursor_def,
                    assoc_name: "Item".to_string(),
                },
            );
            return (id, cursor, item);
        }

        if crate::ranges::report_walk(self.ctx, &norm, iterable_def, span, self.bag) {
            return (None, Ty::Error, Ty::Error);
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` does not conform to `Iterable` and cannot be used in a `for` loop",
                self.ctx.display_ty(&norm)
            ))
            .with_code("E0334")
            .with_primary_label(span, "expected an `Iterable` type"),
        );
        (None, Ty::Error, Ty::Error)
    }

    pub(super) fn unwrap_optional_ty(&mut self, ty: &Ty, span: Span) -> Ty {
        self.unwrap_optional_or(ty, span, None)
    }

    /// `hint` explains what to write when the type is no optional.
    pub(super) fn unwrap_optional_or(&mut self, ty: &Ty, span: Span, hint: Option<&str>) -> Ty {
        let norm = self.where_env.normalize(self.ctx, ty);
        match norm {
            Ty::Optional(inner) => *inner,
            Ty::Error => Ty::Error,
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "optional unwrapping requires an optional `T?`, found `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0335")
                    .with_primary_label(span, "expected an optional type")
                    .with_hint(hint),
                );
                Ty::Error
            }
        }
    }

    /// Checks assignment destination mutability (`let` deep value-path immutability,
    /// struct `self` immutability outside `init`, computed properties read-only,
    /// dictionary subscript `V` vs `V?` write rule).
    // Contextual typing can leave the expected array type on an expression
    // after reporting an incompatible element. Appending it would also fail.
    pub(super) fn invalid_array_operands(&self, lhs: &Ty, before: usize) -> bool {
        matches!(lhs, Ty::Array(_))
            && self
                .bag
                .diagnostics()
                .iter()
                .skip(before)
                .any(Diagnostic::is_error)
    }

    pub(super) fn compound_assignment_error(
        &self,
        op: BinaryOp,
        target: &HirAssignTarget,
        lhs: &Ty,
        rhs: &Ty,
        span: Span,
    ) -> Option<Diagnostic> {
        let error = if matches!(target, HirAssignTarget::Index { is_dict: true, .. }) {
            Diagnostic::error("a dictionary subscript reads an optional value").with_primary_label(
                span,
                "unwrap the current value or supply a default with `??` before assigning",
            )
        } else if let Some(help) = array_addition_help(op, lhs, rhs) {
            Diagnostic::error("arrays do not support compound assignment with `+=`")
                .with_primary_label(span, "appending returns a new array")
                .with_help(format!("{help} and assign the result back to the variable"))
        } else if !supports_arithmetic(op, lhs) && !self.has_operator(op, lhs) {
            Diagnostic::error(format!(
                "compound assignment is not defined for `{}`",
                self.ctx.display_ty(lhs)
            ))
            .with_primary_label(span, "unsupported operation on this target")
        } else {
            return None;
        };
        Some(error.with_code("E0331"))
    }

    pub(super) fn check_assign_target(&mut self, target: &AssignTarget) -> (HirAssignTarget, Ty) {
        match target {
            AssignTarget::Wildcard(_) => (HirAssignTarget::Wildcard, self.fresh_infer()),
            AssignTarget::Tuple { elems, .. } => {
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut tys = Vec::with_capacity(elems.len());
                for e in elems {
                    let (ht, ty) = self.check_assign_target(e);
                    h_elems.push(ht);
                    tys.push(TupleFieldTy { label: None, ty });
                }
                (HirAssignTarget::Tuple(h_elems), Ty::Tuple(tys))
            }
            AssignTarget::Place(expr) => self.check_place_write(expr),
        }
    }

    pub(super) fn check_place_write(&mut self, expr: &Expr) -> (HirAssignTarget, Ty) {
        match &expr.kind {
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    self.record_capture(loc, true, false, ident.span);
                    let ty = self.locals[loc.index()].ty.clone();
                    return (HirAssignTarget::Local(loc), ty);
                }
                if let Some(&ml_id) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&ident.name))
                {
                    let ty = self.ctx.module_lets[&ml_id].ty.clone();
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot assign to immutable module binding `{}`",
                            ident.name
                        ))
                        .with_code("E0336")
                        .with_primary_label(ident.span, "module bindings are immutable"),
                    );
                    return (HirAssignTarget::Wildcard, ty);
                }
                self.bag.emit(
                    Diagnostic::error(format!("cannot find `{}` in this scope", ident.name))
                        .with_code("E0337")
                        .with_primary_label(ident.span, "undefined variable"),
                );
                (HirAssignTarget::Wildcard, Ty::Error)
            }
            ExprKind::FieldAccess { receiver, field } => {
                if let Some((kind, _)) = self.integer_limit(receiver, field) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot assign to read-only property `{kind}.{}`",
                            field.name
                        ))
                        .with_code("E0338")
                        .with_primary_label(field.span, "integer limits are constants"),
                    );
                    return (HirAssignTarget::Wildcard, Ty::Error);
                }
                let rec_hir = self.check_expr(receiver, None);
                let rec_ty = self.where_env.normalize(self.ctx, &rec_hir.ty);
                match &rec_ty {
                    Ty::Struct { def, args } | Ty::Class { def, args } => {
                        self.check_field_target(receiver, field, rec_hir, *def, args, expr.span)
                    }
                    Ty::Error => (HirAssignTarget::Wildcard, Ty::Error),
                    _ => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot assign to field `{}` on type `{}`",
                                field.name,
                                self.ctx.display_ty(&rec_ty)
                            ))
                            .with_code("E0341")
                            .with_primary_label(field.span, "invalid field assignment"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                }
            }
            ExprKind::Index { receiver, index } => {
                let rec_hir = self.check_expr(receiver, None);
                let rec_ty = self.where_env.normalize(self.ctx, &rec_hir.ty);
                if !self.check_mutable_value_path(&rec_hir) {
                    self.bag.emit(
                        Diagnostic::error("cannot assign through subscript on an immutable value")
                            .with_code("E0340")
                            .with_primary_label(expr.span, "binding is immutable (`let`)"),
                    );
                }
                match rec_ty {
                    Ty::Dict(k, v) => {
                        let idx_hir = self.check_expr(index, Some(&k));
                        self.check_assignable(&k, &idx_hir.ty, index.span, "dictionary key");
                        // Dictionary write takes `V` directly (NOT `V?`!), so `counts["Ada"] = nil`
                        // is rejected when `V` is non-optional (`guide/src/strings-and-collections.md#distinguishing-nil-values-from-absent-keys-k-v`)!
                        (
                            HirAssignTarget::Index {
                                receiver: Box::new(rec_hir),
                                index: Box::new(idx_hir),
                                is_dict: true,
                            },
                            *v,
                        )
                    }
                    Ty::Array(elem) => {
                        let idx_hir = self.check_expr(index, Some(&Ty::int()));
                        self.check_assignable(&Ty::int(), &idx_hir.ty, index.span, "array index");
                        (
                            HirAssignTarget::Index {
                                receiver: Box::new(rec_hir),
                                index: Box::new(idx_hir),
                                is_dict: false,
                            },
                            *elem,
                        )
                    }
                    Ty::String => {
                        self.bag.emit(
                            Diagnostic::error(
                                "strings cannot be indexed or mutated by integer subscript",
                            )
                            .with_code("E0342")
                            .with_primary_label(
                                expr.span,
                                "integer indexing on `String` is not allowed",
                            ),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                    Ty::Error => (HirAssignTarget::Wildcard, Ty::Error),
                    other => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` does not support subscript assignment",
                                self.ctx.display_ty(&other)
                            ))
                            .with_code("E0342")
                            .with_primary_label(expr.span, "cannot subscript-assign"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                }
            }
            _ => {
                self.bag.emit(
                    Diagnostic::error("invalid assignment target")
                        .with_code("E0336")
                        .with_primary_label(expr.span, "cannot assign to this expression"),
                );
                (HirAssignTarget::Wildcard, Ty::Error)
            }
        }
    }

    /// Every enclosing value field must be writable. A class field ends
    /// the walk because mutation changes the object, not its owning binding.
    pub(super) fn check_mutable_value_path(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Local(id) => {
                let local = &self.locals[id.index()];
                let writable = local.is_var || (local.is_self && self.func_kind == FuncKind::Init);
                if writable {
                    self.record_capture(*id, true, false, expr.span);
                }
                writable
            }
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                ..
            } => match self.where_env.normalize(self.ctx, &receiver.ty) {
                Ty::Class { def, .. } => self
                    .ctx
                    .classes
                    .get(&def)
                    .and_then(|class| class.fields.get(*field_index))
                    .is_some_and(|field| field.is_var),
                Ty::Struct { def, .. } => {
                    self.ctx
                        .structs
                        .get(&def)
                        .and_then(|record| record.fields.get(*field_index))
                        .is_some_and(|field| field.is_var)
                        && self.check_mutable_value_path(receiver)
                }
                _ => false,
            },
            HirExprKind::Index {
                receiver,
                is_dict: false,
                ..
            }
            | HirExprKind::TupleIndex { receiver, .. } => self.check_mutable_value_path(receiver),
            _ => false,
        }
    }
}
