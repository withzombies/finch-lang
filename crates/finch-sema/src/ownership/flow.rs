//! Statement, block, loop, assignment, pattern, and expression ownership traversal.

use super::*;

impl<'a> Checker<'a> {
    pub(super) fn bind_pattern(&self, pattern: &HirPattern, roots: &Roots, state: &mut State) {
        let mut bound = Vec::new();
        pattern.for_each_binding(&mut |id, _| bound.push(id));
        for id in bound {
            let value = if self
                .local(id)
                .is_some_and(|l| self.references.carries(&l.ty))
            {
                roots.clone()
            } else {
                Roots::new()
            };
            state.bind(id, value);
        }
    }

    pub(super) fn block(&mut self, block: &HirBlock, state: &mut State) -> Roots {
        for stmt in &block.stmts {
            if state.ended {
                break;
            }
            self.stmt(stmt, state);
        }
        let result = if !state.ended
            && let Some(expr) = &block.tail_expr
        {
            self.expr(expr, state)
        } else {
            Roots::new()
        };
        // Implicit drain at the end of this lexical block releases outstanding loans.
        for stmt in &block.stmts {
            if let HirStmtKind::ParLet { local, .. } = stmt.kind {
                state.borrowed.remove(&local);
            }
        }
        result
    }

    pub(super) fn stmt(&mut self, stmt: &HirStmt, state: &mut State) {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                let roots = init
                    .as_ref()
                    .map(|e| self.expr(e, state))
                    .unwrap_or_default();
                if let Some(e) = init {
                    self.owned_storage(e, &roots, state, false);
                }
                self.bind_pattern(pattern, &roots, state);
                if let HirPatternKind::Binding(id) = pattern.kind
                    && let Some(value) = init
                    && single_use::contains_callback(&roots)
                {
                    self.note_callback_slots(id, value);
                }
                if let HirPatternKind::Binding(id) = pattern.kind
                    && let Some(HirExpr {
                        kind: HirExprKind::Local(from),
                        ..
                    }) = init
                    && state.turn_names.contains(from)
                {
                    state.turn_names.insert(id);
                }
            }
            HirStmtKind::ParLet { local, init, .. } => {
                let old = self.child.replace(*local);
                let turn = std::mem::replace(&mut self.turn, false);
                let roots = self.expr(init, state);
                self.turn = turn;
                self.child = old;
                self.owned_storage(init, &roots, state, false);
                self.check_destination(&init.ty, init.span, "child result");
                self.check_task_boundary(&roots, init.span);
                state.bind(*local, roots);
            }
            HirStmtKind::Assign { target, op, value } => {
                let owning_field = self.func.kind == FuncKind::Init
                    && matches!(target,
                    HirAssignTarget::Field { receiver, is_class_field: true, .. }
                    if matches!(receiver.kind, HirExprKind::Local(id) if self.local(id).is_some_and(|l| l.is_self)));
                let roots = if value.ty.is_noncopyable()
                    && owning_field
                    && let HirExprKind::Local(id) = value.kind
                    && self.local(id).is_some_and(|l| l.is_param)
                {
                    // The initializer takes ownership of the argument at its
                    // call site. First storage in its fixed field consumes it.
                    self.transfer(id, value.span, state)
                } else {
                    let roots = self.expr(value, state);
                    if !matches!(target, HirAssignTarget::Wildcard) {
                        self.owned_storage(value, &roots, state, false);
                    }
                    roots
                };
                let same_actor = matches!(value.kind, HirExprKind::Local(id)
                    if state.turn_names.contains(&id));
                self.assign(target, *op, &roots, stmt.span, state);
                if same_actor && let HirAssignTarget::Local(id) = target {
                    state.turn_names.insert(*id);
                }
            }
            HirStmtKind::Return(value) => {
                if let Some(e) = value {
                    let roots = self.expr(e, state);
                    self.owned_storage(e, &roots, state, true);
                    self.returned(&roots, state, e.span);
                }
                self.record_closure_exit(state);
                state.ended = true;
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let mut failure = self.conditions(conditions, state);
                self.block(else_body, &mut failure);
                *state = std::mem::take(state).join(failure);
            }
            HirStmtKind::While { conditions, body } => {
                // The conditions run again on each turn too.
                self.loop_body(body, conditions, None, stmt.span, state);
            }
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                let source = self.expr(iterable, state);
                self.loop_body(body, &[], Some((pattern, source)), body.span, state);
            }
            HirStmtKind::Break | HirStmtKind::Continue => {
                if let Some(active) = self.loops.last_mut() {
                    let exits = if matches!(stmt.kind, HirStmtKind::Break) {
                        &mut active.breaks
                    } else {
                        &mut active.continues
                    };
                    *exits = Some(match exits.take() {
                        Some(prev) => prev.join(state.clone()),
                        None => state.clone(),
                    });
                }
                state.ended = true;
            }
            HirStmtKind::Expr(e) => {
                self.expr(e, state);
            }
        }
    }

    pub(super) fn loop_body(
        &mut self,
        body: &HirBlock,
        conditions: &[HirCondition],
        element: Option<(&HirPattern, Roots)>,
        turn: Span,
        state: &mut State,
    ) {
        let mut entry = state.clone();
        loop {
            let mut iteration = entry.clone();
            let mut exit = self.conditions(conditions, &mut iteration);
            if let Some((pattern, source)) = &element {
                self.bind_pattern(pattern, source, &mut iteration);
                // The iterator still owns its elements on the next iteration.
                iteration.retain(source, pattern.span);
            }
            self.loops.push(LoopFlow {
                body: Some(body.span),
                ..LoopFlow::default()
            });
            self.block(body, &mut iteration);
            let flow = self.loops.pop().unwrap_or_default();
            if let Some(continues) = flow.continues {
                iteration = iteration.join(continues);
            }
            if let Some(breaks) = flow.breaks {
                exit = exit.join(breaks);
            }
            self.end_turn(turn, &mut iteration);
            let next = entry.clone().join(iteration);
            if next == entry {
                *state = exit;
                break;
            }
            entry = next;
        }
    }

    pub(super) fn assign(
        &mut self,
        target: &HirAssignTarget,
        op: AssignOp,
        roots: &Roots,
        span: Span,
        state: &mut State,
    ) {
        match target {
            HirAssignTarget::Local(id) => {
                if self.outer_captures.contains(id) {
                    self.check_borrow_escape(roots, span);
                }
                if self.local(*id).is_some_and(|l| l.ty.is_noncopyable()) {
                    self.check_loans(*id, span, state);
                    if state.cleanup.contains(id) || !state.roots(*id).is_disjoint(&state.arguments)
                    {
                        self.emit(
                            span,
                            "E0413",
                            Diagnostic::error("cannot replace borrowed storage")
                                .with_primary_label(
                                    span,
                                    "the previous value is still in use by this call or cleanup",
                                ),
                        );
                    }
                }
                let mut value = roots.clone();
                if op != AssignOp::Assign {
                    self.check_read(*id, span, state);
                    value.extend(state.roots(*id));
                }
                if state.moved.contains_key(id)
                    && let Pass::Diagnose(_, sites) = &mut self.pass
                {
                    let spans = sites.rebindings.entry(*id).or_default();
                    if !spans.contains(&span) {
                        spans.push(span);
                    }
                }
                self.assign_cell(*id, &value, span, state);
                state.bind(*id, value);
            }
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                let owners = self.expr(receiver, state);
                if self
                    .outer_captures
                    .iter()
                    .any(|id| !owners.is_disjoint(&state.roots(*id)))
                {
                    self.check_borrow_escape(roots, span);
                }
                if let HirAssignTarget::Index { index, .. } = target {
                    self.expr(index, state);
                } else {
                    self.check_scope_escape(roots, span);
                }
                self.check_actor_field(receiver, span);
                if let HirAssignTarget::Field { field_index, .. } = target
                    && single_use::contains_callback(&owners)
                {
                    self.replace_callback_field(receiver, *field_index, roots, state);
                }
                if self.func.kind == FuncKind::Init
                    && matches!(receiver.kind, HirExprKind::Local(id)
                    if self.local(id).is_some_and(|l| l.is_self))
                {
                    self.connect(&owners, roots, span, state);
                } else if self.ctx.is_actor(&receiver.ty) || owners.contains(&Origin::ActorState) {
                    self.publish(roots, span, state);
                } else {
                    let owners = self.owner_region(&receiver.ty, &owners);
                    self.store_field(&owners, roots, span, state);
                }
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.assign(part, op, roots, span, state);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }

    /// Evaluate each condition once. Failure can branch at any comma.
    pub(super) fn conditions(&mut self, conditions: &[HirCondition], state: &mut State) -> State {
        let mut failure: Option<State> = None;
        for cond in conditions {
            let expr = match cond {
                HirCondition::Expr(e)
                | HirCondition::Let { value: e, .. }
                | HirCondition::Case { value: e, .. } => e,
            };
            let roots = self.expr(expr, state);
            failure = Some(match failure {
                Some(previous) => previous.join(state.clone()),
                None => state.clone(),
            });
            match cond {
                HirCondition::Let { local, .. } => state.bind(*local, roots),
                HirCondition::Case { pattern, .. } => self.bind_pattern(pattern, &roots, state),
                HirCondition::Expr(_) => {}
            }
        }
        failure.unwrap_or_else(|| state.clone())
    }

    pub(super) fn expr(&mut self, expr: &HirExpr, state: &mut State) -> Roots {
        let callback = std::mem::take(&mut self.callback);
        let element_inputs = std::mem::take(&mut self.element_inputs);
        if let Some(payload) = crate::noncopyable::noncopyable_payload(&expr.ty)
            && !matches!(expr.kind, HirExprKind::Local(_) | HirExprKind::ModuleLet(_))
        {
            self.emit(
                expr.span,
                "E0440",
                crate::noncopyable::storage_error(
                    self.ctx,
                    payload,
                    expr.span,
                    "an aggregate value",
                ),
            );
        }
        let mut roots = match &expr.kind {
            HirExprKind::Move { local, marker, .. } => {
                if self.child.is_some() {
                    self.check_destination(&expr.ty, expr.span, "child argument");
                }
                self.transfer(*local, *marker, state)
            }
            HirExprKind::Local(local) => {
                self.check_read(*local, expr.span, state);
                let mut roots = state.roots(*local);
                let cell = Origin::MutableCell(*local);
                // An empty callback can have no allocation identity. Count
                // reads through its variable only when a wrapper captures it.
                if roots.is_empty()
                    && state.input_calls.contains_key(&cell)
                    && single_use::holds_callback(self.ctx, &expr.ty, &mut StoredFields::default())
                {
                    roots.insert(cell);
                }
                if let Some(child) = self.child {
                    self.check_task_boundary(&roots, expr.span);
                    state.borrowed.entry(child).or_default().extend(&roots);
                }
                roots
            }
            HirExprKind::ModuleLet(_) => self.references.roots(&expr.ty, Origin::Global),
            HirExprKind::FuncRef {
                def_id, receiver, ..
            } => {
                if receiver
                    .as_ref()
                    .is_some_and(|receiver| receiver.ty.is_noncopyable())
                    && callback != CallbackUse::Immediate
                {
                    self.emit(
                        expr.span,
                        "E0443",
                        Diagnostic::error("a stored method cannot retain a noncopyable receiver")
                            .with_primary_label(
                                expr.span,
                                "borrow the storage inside the call instead",
                            ),
                    );
                }
                if takes_response_body_callback(self.ctx, *def_id) {
                    self.emit(
                        expr.span,
                        "E0444",
                        Diagnostic::error("a method value cannot hide a borrowed HTTP body")
                            .with_primary_label(
                                expr.span,
                                "call the response method directly so the callback can be checked",
                            ),
                    );
                } else if callback != CallbackUse::EnumCase {
                    let body_loans = response_body_loan_params(self.ctx, &expr.ty);
                    if !body_loans.is_empty() {
                        let safe = self.summary(*def_id).is_some_and(|s| {
                            body_loans.iter().all(|&loan| {
                                s.params.get(loan).is_some_and(|p| {
                                    !p.returned && !p.may_retain() && p.required.is_none()
                                })
                            })
                        });
                        if !safe {
                            self.emit(
                                expr.span,
                                "E0444",
                                Diagnostic::error(
                                    "cannot prove this callback keeps the borrowed HTTP body inside the block",
                                )
                                .with_primary_label(
                                    expr.span,
                                    "the callback may return or retain its reader",
                                )
                                .with_help(
                                    "use an inline callback that reads without saving the body",
                                ),
                            );
                        }
                    }
                }
                let summary = self.summary(*def_id);
                if self.requires_ownership(*def_id, summary) {
                    self.emit(
                        expr.span,
                        "E0417",
                        Diagnostic::error(format!(
                            "function value `{}` would hide a required `move`",
                            self.ctx.def_name(*def_id)
                        ))
                        .with_primary_label(
                            expr.span,
                            "ordinary callback types accept borrowed arguments",
                        ),
                    );
                }
                let mut rec = receiver
                    .as_ref()
                    .map(|r| self.expr(r, state))
                    .unwrap_or_default();
                if summary.is_some_and(|s| s.retains_receiver || !s.receiver_stored_in.is_empty()) {
                    self.retain(&rec, expr.span, state);
                }
                // A bound method can run its receiver's callback more than
                // once in a single invocation. Ordinary calls through the
                // resulting function value still count individually.
                if receiver.is_some()
                    && single_use::receiver_limit(summary, Some(*def_id)) == MaxInvocations::Many
                {
                    self.pass_callback(&rec, expr.span, MaxInvocations::Many, state);
                    single_use::mark_repeated(&mut rec, expr.span);
                }
                rec
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => self.call(
                expr,
                callee.as_deref(),
                receiver.as_deref(),
                target,
                args,
                state,
            ),
            HirExprKind::Closure {
                id: closure_id,
                params,
                captures,
                body,
                escapes,
                crosses_task,
                ..
            } => {
                let mut roots = Roots::new();
                let saved_captures = self.borrowed_captures.clone();
                let saved_outer = self.outer_captures.clone();
                let is_loan =
                    |ty| callback != CallbackUse::EnumCase && carries_response_body(self.ctx, ty);
                let lends_body = params.iter().any(|p| is_loan(&p.ty));
                let lends = matches!(
                    callback,
                    CallbackUse::WithCursor | CallbackUse::WithResponseBody
                ) || lends_body
                    || params.iter().any(|p| p.ty.is_scope());
                if lends {
                    self.outer_captures.extend(captures.iter().map(|c| c.local));
                }
                for cap in captures {
                    self.check_read(cap.local, cap.span, state);
                    let captured = state.roots(cap.local);
                    if *crosses_task {
                        self.check_task_boundary(&captured, cap.span);
                    }
                    if cap.is_mutated
                        || self.local(cap.local).is_some_and(|l| l.is_var)
                        || self.concrete_private(&cap.ty)
                    {
                        roots.insert(Origin::LocalCapture(
                            cap.span.start.raw(),
                            cap.span.end.raw(),
                        ));
                    }
                    if cap.mode == CaptureMode::SharedMutableBox && self.references.carries(&cap.ty)
                    {
                        roots.insert(Origin::MutableCell(cap.local));
                    }
                    roots.extend(captured);
                    if cap.ty.is_noncopyable() {
                        if !cap.is_consumed {
                            self.borrowed_captures.insert(cap.local);
                        }
                        if matches!(callback, CallbackUse::Stored | CallbackUse::EnumCase)
                            || (callback != CallbackUse::Spawn && *escapes)
                        {
                            self.emit(
                                cap.span,
                                "E0443",
                                Diagnostic::error(format!(
                                    "a stored or escaping closure cannot capture noncopyable `{}`",
                                    cap.name
                                ))
                                .with_primary_label(cap.span, "this borrow could outlive its owner")
                                .with_help("capture a shareable owner reference or a snapshot"),
                            );
                        }
                    }
                    if *crosses_task && cap.is_consumed {
                        self.check_destination(&cap.ty, cap.span, "child capture");
                    }
                }
                let immediate = matches!(
                    callback,
                    CallbackUse::Immediate
                        | CallbackUse::WithCursor
                        | CallbackUse::WithResponseBody
                ) && !*escapes
                    && !*crosses_task;
                let outer_turn = self.turn;
                self.turn &= immediate;
                let outer_closure = std::mem::replace(&mut self.in_closure, true);
                let outer_returns = self.closure_returns.take();
                let outer_returned_roots = std::mem::take(&mut self.closure_returned_roots);
                let child = self.child.take();
                let mut inner = state.clone();
                if !immediate {
                    single_use::track_captured_calls(&roots, &mut inner);
                }
                // A later invocation can observe a different value in a
                // captured var, even in a nonescaping synchronous callback.
                for cap in captures {
                    if cap.is_mutated {
                        inner.turn_names.remove(&cap.local);
                        state.turn_names.remove(&cap.local);
                    }
                }
                for param in params {
                    let root = if callback == CallbackUse::WithCursor || is_loan(&param.ty) {
                        Origin::Borrow(BorrowKind::Traversal, param.local_id)
                    } else {
                        Origin::parameter(param.local_id, &param.ty)
                    };
                    let mut supplied = self.references.roots(&param.ty, root);
                    if !supplied.is_empty() {
                        supplied.extend(&element_inputs);
                    }
                    inner.bind(param.local_id, supplied);
                }
                let saved_factory = self.factory_scope.take();
                if callback == CallbackUse::CursorFactory {
                    self.factory_scope = params
                        .first()
                        .filter(|p| p.ty.is_scope())
                        .map(|p| p.local_id);
                }
                let output = self.block(body, &mut inner);
                self.factory_scope = saved_factory;
                if let Some(tail) = &body.tail_expr
                    && !inner.ended
                {
                    self.closure_returned_roots.extend(&output);
                    self.owned_storage(tail, &output, &inner, true);
                    self.check_callback_escape(&output, tail.span);
                    if lends || *escapes {
                        self.check_borrow_escape(&output, tail.span);
                    }
                }
                let returned_from_closure =
                    std::mem::replace(&mut self.closure_returned_roots, outer_returned_roots);
                self.borrowed_captures = saved_captures;
                self.outer_captures = saved_outer;
                self.child = child;
                self.in_closure = outer_closure;
                if let Some(early_exit) = self.closure_returns.take() {
                    inner = inner.join(early_exit);
                }
                self.closure_returns = outer_returns;
                self.turn = outer_turn;
                if !*escapes && !matches!(callback, CallbackUse::Stored | CallbackUse::EnumCase) {
                    roots.retain(|r| {
                        !matches!(r, Origin::Borrow(..)) || returned_from_closure.contains(r)
                    });
                }
                if !immediate && single_use::repeats_captured_call(&roots, &inner) {
                    single_use::mark_repeated(&mut roots, expr.span);
                }
                // A closure can mutate a field or collection through a
                // captured let. Its aliases need the new edges as well.
                for (id, value) in &mut state.values {
                    if let Some(after) = inner.values.get(id) {
                        value.extend(after);
                    }
                }
                // A move in a one-shot closure consumes its outer environment
                // when the closure is formed, even if no invocation occurs.
                for cap in captures {
                    if let Some(span) = inner
                        .moved
                        .get(&cap.local)
                        .copied()
                        .or_else(|| cap.is_consumed.then_some(cap.span))
                    {
                        if matches!(self.pass, Pass::Diagnose(..))
                            && roots.insert(Origin::OneShot(*closure_id))
                        {
                            self.begin_callback(*closure_id, state);
                        }
                        if self.identity(&cap.ty) {
                            let region = self.owner_region(&cap.ty, &state.roots(cap.local));
                            self.invalidate_aliases(
                                cap.local,
                                span,
                                &region,
                                Some(*closure_id),
                                state,
                            );
                        } else if !cap.is_consumed
                            && let Pass::Diagnose(_, sites) = &mut self.pass
                        {
                            // A shareable aggregate may itself hold a moved
                            // class. Evacuate just this invalidated capture.
                            sites.captures.entry((*closure_id, cap.local)).or_default();
                        }
                        state.moved.insert(cap.local, span);
                    }
                    if cap.is_mutated {
                        let written = inner.roots(cap.local);
                        self.assign_cell(cap.local, &written, cap.span, state);
                        state.values.entry(cap.local).or_default().extend(written);
                    }
                }
                state.retained.extend(inner.retained);
                state.published.extend(inner.published);
                state.held_by.extend(inner.held_by);
                merge_origins(&mut state.spawned, inner.spawned);
                if callback != CallbackUse::Spawn && *escapes {
                    self.retain(&roots, expr.span, state);
                }
                if let Some(child) = child {
                    state.borrowed.entry(child).or_default().extend(&roots);
                }
                roots
            }
            HirExprKind::FieldAccess { receiver, .. } => {
                let mut roots = self.expr(receiver, state);
                self.check_actor_field(receiver, expr.span);
                if self.ctx.is_actor(&receiver.ty) {
                    roots = self.references.roots(&expr.ty, Origin::ActorState);
                }
                roots
            }
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                let rec = self.expr(receiver, state);
                let mut result = self.references.roots(&expr.ty, fresh(expr.span));
                let summary = self.summary(*prop_def);
                self.pass_callback(
                    &rec,
                    expr.span,
                    single_use::receiver_limit(summary, Some(*prop_def)),
                    state,
                );
                if summary.is_some_and(|s| s.retains_receiver) {
                    self.retain(&rec, expr.span, state);
                }
                if summary.is_none_or(|e| e.returns_receiver) {
                    result.extend(rec);
                }
                if self.ctx.is_actor(&receiver.ty) || summary.is_some_and(|s| s.shared_result) {
                    state.retain(&result, expr.span);
                }
                result
            }
            HirExprKind::Propagate(inner) => {
                let roots = self.expr(inner, state);
                self.record_closure_exit(state);
                if let Ty::Result { err, .. } = &inner.ty
                    && self.references.carries(err)
                {
                    self.returned(&roots, state, expr.span);
                }
                roots
            }
            HirExprKind::TupleIndex { receiver, index } => {
                let mut roots = self.expr(receiver, state);
                self.project_callback(receiver, *index as usize, &mut roots, state);
                roots
            }
            HirExprKind::ConvertFunction(receiver) => {
                self.callback = callback;
                let roots = self.expr(receiver, state);
                if expr.ty.function_is_send() == Some(true) {
                    self.check_callback_escape(&roots, receiver.span);
                }
                roots
            }
            HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Check { expr: receiver, .. } => self.expr(receiver, state),
            HirExprKind::BoxExistential { inner, .. } => {
                if inner.ty.is_noncopyable() {
                    self.emit(
                        inner.span,
                        "E0440",
                        crate::noncopyable::storage_error(
                            self.ctx,
                            &inner.ty,
                            inner.span,
                            "a trait value",
                        ),
                    );
                }
                self.expr(inner, state)
            }
            HirExprKind::Binary { lhs, rhs, op } => {
                let mut roots = self.expr(lhs, state);
                if op.is_lazy() {
                    let mut taken = state.clone();
                    roots.extend(self.expr(rhs, &mut taken));
                    *state = std::mem::take(state).join(taken);
                } else {
                    roots.extend(self.expr(rhs, state));
                }
                roots
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let mut roots = self.expr(receiver, state);
                self.expr(index, state);
                if let HirExprKind::IntLit { value, .. } = index.kind
                    && let Ok(slot) = usize::try_from(value)
                {
                    self.project_callback(receiver, slot, &mut roots, state);
                }
                roots
            }
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                self.aggregate(elems.iter(), state)
            }
            HirExprKind::DictLit(pairs) => {
                self.aggregate(pairs.iter().flat_map(|(k, v)| [k, v]), state)
            }
            HirExprKind::InterpolatedString(parts) => {
                for p in parts {
                    for e in p.expressions() {
                        self.expr(e, state);
                    }
                }
                Roots::new()
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                let mut failure = self.conditions(conditions, state);
                // The other branch evaluates the same expression as it stands
                // in the program, and reports what is wrong with it.
                let is_repeated = matches!(
                    conditions.as_slice(),
                    [HirCondition::Expr(asks)] if matches!(asks.kind, HirExprKind::IsQuiet(_))
                );
                let silent = self.is_silent;
                self.is_silent |= is_repeated;
                let mut roots = self.block(then_branch, state);
                self.is_silent = silent;
                if let Some(eb) = else_branch {
                    roots.extend(self.expr(eb, &mut failure));
                }
                *state = std::mem::take(state).join(failure);
                roots
            }
            HirExprKind::Match { subject, arms } => {
                let subject = self.expr(subject, state);
                let mut roots = Roots::new();
                let mut joined: Option<State> = None;
                for arm in arms {
                    let mut arm_state = state.clone();
                    self.bind_pattern(&arm.pattern, &subject, &mut arm_state);
                    if let Some(guard) = &arm.guard {
                        self.expr(guard, &mut arm_state);
                        *state = std::mem::take(state).join(arm_state.clone());
                    }
                    roots.extend(self.expr(&arm.body, &mut arm_state));
                    joined = Some(match joined {
                        None => arm_state,
                        Some(prev) => prev.join(arm_state),
                    });
                }
                if let Some(joined) = joined {
                    *state = joined;
                }
                roots
            }
            HirExprKind::Block(block) => self.block(block, state),
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::IsQuiet(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::Constant(_)
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => Roots::new(),
        };
        if expr.ty.is_never() {
            state.ended = true;
        }
        // A projection or generic helper can return unrelated data from an
        // aggregate carrying a loan. Keep only loans its result can still hold.
        if !self.references.carries(&expr.ty) {
            return Roots::new();
        }
        if single_use::contains_callback(&roots)
            && !single_use::holds_callback(self.ctx, &expr.ty, &mut StoredFields::default())
        {
            roots.retain(|r| !matches!(r, Origin::OneShot(_)));
        }
        if roots.iter().any(|r| matches!(r, Origin::Borrow(..))) {
            roots.retain(|r| match r {
                Origin::Borrow(kind, _) => may_hold_borrow(
                    self.ctx,
                    self.references,
                    self.env,
                    *kind,
                    &expr.ty,
                    &mut StoredFields::default(),
                ),
                _ => true,
            });
        }
        if matches!(
            expr.kind,
            HirExprKind::Tuple(_) | HirExprKind::ArrayLit(_) | HirExprKind::DictLit(_)
        ) {
            roots.insert(fresh(expr.span));
        }
        roots
    }

    pub(super) fn check_actor_field(&mut self, receiver: &HirExpr, span: Span) {
        if !self.turn
            && self.ctx.is_actor(&receiver.ty)
            && matches!(receiver.kind, HirExprKind::Local(id) if self.local(id).is_some_and(|l| l.is_self))
        {
            self.emit(
                span,
                "E0415",
                Diagnostic::error("a child or callback cannot inherit an actor's current turn")
                    .with_primary_label(span, "stored field is isolated to the actor")
                    .with_help(
                        "read a snapshot in the method or call an actor method through its handle",
                    ),
            );
        }
    }

    pub(super) fn aggregate<'b>(
        &mut self,
        elems: impl Iterator<Item = &'b HirExpr>,
        state: &mut State,
    ) -> Roots {
        let mut roots = Roots::new();
        let saved = state.arguments.clone();
        for e in elems {
            let value = self.expr(e, state);
            state.arguments.extend(&value);
            roots.extend(value);
        }
        state.arguments = saved;
        roots
    }
}
