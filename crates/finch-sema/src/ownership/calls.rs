//! Call-site argument, receiver, callback, and destination ownership checking.

use super::*;

pub(super) fn target_def(target: &CallTarget) -> Option<DefId> {
    match target {
        CallTarget::Direct { def_id, .. }
        | CallTarget::TraitConformance {
            method_def: def_id, ..
        }
        | CallTarget::GenericTrait {
            method_def: def_id, ..
        }
        | CallTarget::ExistentialWitness {
            method_def: def_id, ..
        } => Some(*def_id),
        _ => None,
    }
}

impl<'a> Checker<'a> {
    /// Whether every block that `callee` can hold was checked where it was made
    /// to keep its reader. An unpacked enum case can hold one that was not.
    fn is_checked_callback(&self, callee: &HirExpr) -> bool {
        match callee.kind {
            HirExprKind::Local(id) => self.local(id).is_some_and(|l| l.is_param && !l.is_var),
            _ => true,
        }
    }

    pub(super) fn requires_ownership(
        &self,
        def: DefId,
        summary: Option<&OwnershipSummary>,
    ) -> bool {
        summary.is_some_and(|s| OwnershipSummary::requires_move(&s.params))
            || self.ctx.funcs.get(&def).is_some_and(|sig| {
                sig.params.iter().any(|p| p.is_sending)
                    || (sig
                        .owner_ty
                        .as_ref()
                        .is_some_and(|ty| self.ctx.is_actor(ty))
                        && !sig.is_static
                        && sig
                            .params
                            .iter()
                            .any(|p| !self.send(&p.ty) || p.ty.is_noncopyable()))
            })
    }

    pub(super) fn call(
        &mut self,
        expr: &HirExpr,
        callee: Option<&HirExpr>,
        receiver: Option<&HirExpr>,
        target: &CallTarget,
        args: &[HirExpr],
        state: &mut State,
    ) -> Roots {
        // An immutable alias of a free function keeps its ownership
        // summary. A bound method also has a hidden receiver, and an
        // unknown callback may retain any argument.
        let def = target_def(target).or_else(|| {
            if !matches!(target, CallTarget::Indirect) {
                return None;
            }
            let body = self.func.body.as_ref()?;
            let targets = self.callback_targets.get_or_insert_with(|| {
                crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
            });
            let def = targets.resolve(self.ctx, target, callee, args).def?;
            let sig = self.ctx.funcs.get(&def)?;
            (sig.kind == FuncKind::Free
                && WellKnown::from_def_id(def).is_none()
                && sig.params.len() == args.len()
                && self.summaries.contains_key(&def))
            .then_some(def)
        });
        let sig = def.and_then(|d| self.ctx.funcs.get(&d));
        let summary = def.and_then(|d| self.summary(d));
        let imported = def.and_then(|d| self.ctx.callback_summaries.get(&d));
        let with_cursor = def == Some(WellKnown::IterableWithCursorMethod.def_id());
        let opens_cursor = matches!(target, CallTarget::GenericTrait { trait_def, .. }
                | CallTarget::TraitConformance { trait_def, .. } if *trait_def == WellKnown::Iterable.def_id())
            && !with_cursor;
        let cursor_next = def == Some(WellKnown::CursorNextMethod.def_id());
        let spawn = def == Some(WellKnown::ScopeSpawnMethod.def_id());
        let draining = match (def, args.first().map(|a| &a.kind)) {
            (Some(id), Some(HirExprKind::Closure { params, .. }))
                if id == WellKnown::WithScope.def_id() =>
            {
                params.first().map(|p| p.local_id)
            }
            _ => None,
        };
        if let Some(scope) = draining {
            state.spawned.entry(scope).or_default();
        }
        let saved_cleanup = state.cleanup.clone();
        let saved_arguments = state.arguments.clone();
        let scoped = def.is_some_and(|id| {
            id == WellKnown::Scoped.def_id() || id == WellKnown::ScopedAcquire.def_id()
        });
        if scoped && let Some(last) = args.last() {
            match &last.kind {
                HirExprKind::Closure { captures, .. } => {
                    state.cleanup.extend(captures.iter().map(|c| c.local))
                }
                HirExprKind::Local(id) => {
                    state.cleanup.insert(*id);
                }
                _ => {}
            }
        }
        self.note_shared_class(&expr.ty, fresh(expr.span));
        let mut result = self.references.roots(&expr.ty, fresh(expr.span));
        let captures = if let Some(c) = callee {
            self.callback = CallbackUse::Immediate;
            let captures = self.expr(c, state);
            let limit = self.bound_method_limit(&captures, c, target, args);
            self.pass_callback(&captures, expr.span, limit, state);
            state.arguments.extend(&captures);
            result.extend(&captures);
            captures
        } else {
            Roots::new()
        };
        let mut rust = rust_calls::RustCall::new(self.ctx, target);
        let rec = match (receiver, &mut rust) {
            (Some(r), Some(binding)) => binding.receiver(self, r, state),
            (Some(r), None) => self.expr(r, state),
            (None, _) => Roots::new(),
        };
        state.arguments.extend(&rec);
        let wk = def.and_then(WellKnown::from_def_id);
        let concurrent = wk
            .and_then(|w| self.ctx.exit_summaries.get(&w.def_id()))
            .is_some_and(|s| s.can_spawn);
        if concurrent || summary.is_some_and(|s| s.receiver_crosses_task) {
            self.check_task_boundary(&rec, expr.span);
        }
        if let Some(receiver) = receiver
            && summary.is_some_and(|s| s.receiver_crosses_task)
        {
            let owner = sig.and_then(|s| s.owner_ty.as_ref());
            self.check_generic_source(owner, &receiver.ty, receiver.span);
        }
        let missing_witness = summary.is_none()
            && wk.is_none()
            && matches!(
                target,
                CallTarget::GenericTrait { .. } | CallTarget::ExistentialWitness { .. }
            );
        if summary.is_some_and(|s| s.retains_receiver)
            || (missing_witness && args.iter().any(|arg| self.references.carries(&arg.ty)))
        {
            self.retain(&rec, expr.span, state);
        }
        let stream_result = expr.ty.nominal_def() == Some(WellKnown::Stream.def_id());
        let mut private_source = summary.is_some_and(|s| s.local_recipe)
            || (stream_result
                && rec
                    .iter()
                    .any(|r| matches!(r, Origin::LocalRecipe(..) | Origin::LocalCapture(..))));
        if summary.is_some_and(|s| s.private_capture) {
            result.insert(Origin::LocalCapture(
                expr.span.start.raw(),
                expr.span.end.raw(),
            ));
        }
        let aggregate = matches!(
            target,
            CallTarget::ClassInit { .. }
                | CallTarget::StructInit { .. }
                | CallTarget::StructCopy { .. }
                | CallTarget::EnumVariant { .. }
        ) || sig.is_some_and(|s| s.kind == FuncKind::Init);
        if receiver.is_some() && !aggregate {
            self.pass_callback(
                &rec,
                expr.span,
                single_use::receiver_limit(summary, def),
                state,
            );
        }
        let actor_init = aggregate && self.ctx.is_actor(&expr.ty);
        let actor_method = receiver.is_some_and(|r| match &r.ty {
            Ty::Optional(ty) => self.ctx.is_actor(ty),
            ty => self.ctx.is_actor(ty),
        });
        let same_turn = self.turn
            && actor_method
            && receiver.is_some_and(
                |r| matches!(r.kind, HirExprKind::Local(id) if state.turn_names.contains(&id)),
            );
        let actor = actor_init || (actor_method && !same_turn);
        if cursor_next || with_cursor {
            // An item may reach the source's elements, even when the cursor
            // itself is borrowed. Its traversal loan does not belong to the
            // item. The closure is checked separately for returning a loan.
            result.extend(
                rec.iter()
                    .filter(|r| !matches!(r, Origin::Borrow(BorrowKind::Traversal, _))),
            );
        } else if !actor
            && rust.is_none()
            && wk != Some(WellKnown::ScopeServeMethod)
            && summary.is_none_or(|s| s.returns_receiver)
        {
            result.extend(&rec);
        }
        let channel = def == Some(WellKnown::ChannelSendMethod.def_id());
        // A replacement returned by a lock body can keep a captured
        // reference in the protected state after this call returns.
        let protected_reference = |e: &HirExpr| {
            matches!(&e.ty, Ty::Opaque { def, args }
            if *def == WellKnown::Mutex.def_id() && args.first().is_some_and(|ty| self.references.carries(ty)))
        };
        let lock_write = match wk {
            Some(WellKnown::MutexUpdateMethod | WellKnown::MutexWithLockMethod) => {
                receiver.is_some_and(protected_reference)
            }
            Some(
                WellKnown::SyncWithLocks2
                | WellKnown::SyncWithLocks3
                | WellKnown::SyncWithLocks4
                | WellKnown::SyncWithLocks5
                | WellKnown::SyncWithLocks6
                | WellKnown::SyncWithLocks7
                | WellKnown::SyncWithLocks8
                | WellKnown::SyncWithLocks9
                | WellKnown::SyncWithLocks10,
            ) => args.iter().any(protected_reference),
            _ => false,
        };
        let mapping = sig.and_then(|s| {
            crate::closures::align_arg_param_indices(self.ctx, def, args, s.params.len())
        });
        // Intrinsic collection operations do not have a Finch body to
        // summarize. A callback can save an element (or the seed of a
        // reduction), even if the operation itself returns Void or Int.
        let elements = with_cursor
            || (wk.is_some()
                && receiver.is_some_and(|r| {
                    matches!(
                        &r.ty,
                        Ty::Array(_)
                            | Ty::Dict(..)
                            | Ty::Set(_)
                            | Ty::Result { .. }
                            | Ty::Optional(_)
                    ) || r.ty.nominal_def() == Some(WellKnown::Stream.def_id())
                }));
        let reduction = matches!(
            wk,
            Some(
                WellKnown::ArrayReduceMethod
                    | WellKnown::ArrayParReduceMethod
                    | WellKnown::StreamParReduceMethod
            )
        );
        let mut supplied = if elements { rec.clone() } else { Roots::new() };
        let mut consumed = Roots::new();
        let loans = summary
            .map(|s| &s.scope_loans)
            .filter(|loans| !loans.is_empty());
        let stores = summary.filter(|s| {
            !s.receiver_stored_in.is_empty()
                || !s.result_stored_in.is_empty()
                || s.params.iter().any(|p| !p.stored_in.is_empty())
        });
        let mut actuals = BTreeMap::new();
        for (index, arg) in args.iter().enumerate() {
            let i = mapping
                .as_ref()
                .and_then(|m| m.get(index))
                .copied()
                .unwrap_or(index);
            let effect = summary.and_then(|s| s.params.get(i));
            let param = sig.and_then(|s| s.params.get(i));
            let cb = imported.and_then(|s| s.get(i));
            let moved = matches!(arg.kind, HirExprKind::Move { .. });
            let in_case = matches!(target, CallTarget::EnumVariant { .. });
            let body_loans = response_body_loan_params(self.ctx, param.map_or(&arg.ty, |p| &p.ty));
            let with_body = !in_case
                && (!body_loans.is_empty()
                    || !response_body_loan_params(self.ctx, &arg.ty).is_empty());
            if in_case {
                self.callback = CallbackUse::EnumCase;
            } else if with_cursor || with_body {
                self.callback = if with_cursor {
                    CallbackUse::WithCursor
                } else {
                    CallbackUse::WithResponseBody
                };
                let mut unwrapped = arg;
                while let HirExprKind::ConvertFunction(inner) = &unwrapped.kind {
                    unwrapped = inner;
                }
                let safe = if with_cursor {
                    match unwrapped.kind {
                        HirExprKind::Closure { .. } => true,
                        HirExprKind::FuncRef { def_id, .. } => self
                            .summary(def_id)
                            .and_then(|s| s.params.first())
                            .is_some_and(|p| {
                                !p.returned && !p.may_retain() && p.required.is_none()
                            }),
                        _ => false,
                    }
                } else {
                    match unwrapped.kind {
                        // Closure and FuncRef arguments enforce non-escape directly at their expression.
                        HirExprKind::Closure { .. } | HirExprKind::FuncRef { .. } => true,
                        // Forwarding an immutable callback parameter is safe because every caller of
                        // the enclosing function is checked by the same parameter-type rule.
                        HirExprKind::Local(_) => self.is_checked_callback(unwrapped),
                        _ => false,
                    }
                };
                if !safe && with_body {
                    self.emit(arg.span, "E0444", Diagnostic::error("cannot prove this callback keeps the borrowed HTTP body inside the block")
                        .with_primary_label(arg.span, "the callback may return or retain its reader")
                        .with_help("use an inline callback that reads without saving the body"));
                } else if !safe {
                    self.emit(arg.span, "E0444", Diagnostic::error("cannot prove this callback keeps the borrowed cursor inside its traversal")
                        .with_primary_label(arg.span, "the callback may return or retain its argument")
                        .with_help("use an inline callback that reads an item without saving the cursor"));
                }
            } else if def == Some(WellKnown::StreamFromPull.def_id()) && i == 0 {
                self.callback = CallbackUse::CursorFactory;
            } else if spawn
                || (!aggregate
                    && matches!(arg.ty, Ty::Fn { .. })
                    && cb.is_some_and(|p| p.crosses_task)
                    && effect.is_some_and(|p| !p.may_retain() && !p.returned))
            {
                // A child callback can outlive the helper call without
                // escaping the scope. Infer retention separately from the
                // loan. A later pass can discover either relationship.
                self.callback = CallbackUse::Spawn;
            } else if cb.is_some_and(|p| !p.escapes) && !aggregate {
                self.callback = CallbackUse::Immediate;
            }
            if !supplied.is_empty()
                && let Ty::Fn { params, .. } = &arg.ty
                && params.iter().any(|ty| self.references.carries(ty))
            {
                match arg.kind {
                    HirExprKind::Closure { .. } => self.element_inputs.clone_from(&supplied),
                    HirExprKind::FuncRef { def_id, .. }
                        if self
                            .summary(def_id)
                            .is_some_and(|s| s.params.iter().all(|p| !p.may_retain())) => {}
                    // A stored callback or an opaque forwarding parameter
                    // may keep an element. Export that fact to its callers.
                    _ => self.retain(&supplied, arg.span, state),
                }
            }
            let roots = self.expr(arg, state);
            if !aggregate && single_use::tracks_callback(&roots, state) {
                let contract = if cb.is_none()
                    && matches!(target, CallTarget::Indirect)
                    && let Some(body) = &self.func.body
                {
                    let targets = self.callback_targets.get_or_insert_with(|| {
                        crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
                    });
                    Some(targets.resolve(self.ctx, target, callee, args))
                } else {
                    None
                };
                let usage = cb.or_else(|| contract.as_ref()?.argument(index, &arg.ty));
                let direct = single_use::limit(usage);
                // A bound method value can also invoke a callback through
                // a field of an explicit argument. Its receiver stays hidden
                // but its parameter use at this call remains known.
                let declaration = contract.and_then(|c| c.def);
                let through_fields = effect
                    .or_else(|| self.summary(declaration?)?.params.get(i))
                    .map(|p| p.invocations);
                let limit = single_use::argument_limit(direct, through_fields);
                self.pass_callback(&roots, arg.span, limit, state);
            } else if aggregate && let Some(effect) = effect {
                // Explicit initializers may use the input before storing it.
                self.pass_callback(&roots, arg.span, effect.invocations, state);
            }
            let position = index + usize::from(receiver.is_some());
            if let Some(binding) = &mut rust {
                binding.check_borrow(self, position, arg, &roots);
            }
            if reduction && !matches!(arg.ty, Ty::Fn { .. }) {
                supplied.extend(&roots);
            }
            if actor
                || channel
                || concurrent
                || effect.is_some_and(|e| e.crosses_task)
                || cb.is_some_and(|s| s.requires_shared_value())
            {
                self.check_task_boundary(&roots, arg.span);
            }
            if effect.is_some_and(|e| e.crosses_task && e.required.is_none()) {
                self.check_generic_source(param.map(|p| &p.ty), &arg.ty, arg.span);
            }
            if stream_result {
                private_source |= self.concrete_private(&arg.ty)
                    || roots
                        .iter()
                        .any(|r| matches!(r, Origin::LocalRecipe(..) | Origin::LocalCapture(..)));
            }
            let exclusive = moved && self.identity(&arg.ty);
            if !roots.is_disjoint(&consumed) {
                self.overlap(arg.span, exclusive);
            }
            if exclusive {
                consumed.extend(&roots);
            }
            // Calls evaluate arguments left-to-right.
            // Keep earlier argument identities live until the call is committed.
            if !moved {
                state.arguments.extend(&roots);
            }

            let noncopyable = arg.ty.is_noncopyable();
            let private = !self.send(&arg.ty) || noncopyable;
            let required = effect.and_then(|p| p.required);
            let needs_move = required.is_some()
                || rust
                    .as_ref()
                    .is_some_and(|binding| binding.consumes(position))
                || ((actor || channel) && private)
                || (noncopyable && matches!(target, CallTarget::ClassInit { .. }))
                || (!channel && !same_turn && param.is_some_and(|p| p.is_sending));
            if noncopyable && matches!(target, CallTarget::ExternalFfi { .. }) {
                self.emit(
                    arg.span,
                    "E0443",
                    Diagnostic::error("cannot send borrowed storage to a foreign function")
                        .with_primary_label(arg.span, "its lifetime cannot be verified"),
                );
            }
            if actor || channel {
                self.check_destination(&arg.ty, arg.span, "request argument");
            }
            if !moved && needs_move && !self.fresh_argument(arg, &roots, state) {
                let mut diag = Diagnostic::error(format!(
                    "passing `{}` here requires `move`",
                    self.ctx.display_ty(&arg.ty)
                ))
                .with_primary_label(arg.span, "pass ownership with `move` before the local name");
                if let Some(span) = required {
                    diag = diag.with_secondary_label(span, "the callee gives this input away here");
                } else if actor {
                    diag = diag
                        .with_note("private actor inputs must arrive under exclusive ownership");
                }
                self.emit(arg.span, "E0421", diag);
            }
            let unknown = summary.is_none()
                && rust.is_none()
                && !aggregate
                && def.is_none_or(|id| WellKnown::from_def_id(id).is_none());
            let returned = effect.map(|e| e.returned).unwrap_or_else(|| {
                cb.is_some_and(|c| c.returns_reference)
                    || unknown
                    || aggregate
                    || def.is_some_and(|id| WellKnown::from_def_id(id).is_some())
            });
            // Every callback parameter carrying a scoped `BodyReader` is verified
            // at creation not to retain or return that borrowed reader.
            let indirect_lends_body = matches!(target, CallTarget::Indirect)
                && callee.is_some_and(|c| self.is_checked_callback(c))
                && callee
                    .and_then(|c| match &c.ty {
                        Ty::Fn { params, .. } => params.get(index),
                        _ => None,
                    })
                    .is_some_and(|pty| carries_response_body(self.ctx, pty));
            let non_body_roots: Roots;
            let propagated_roots = if indirect_lends_body {
                non_body_roots = roots
                    .iter()
                    .copied()
                    .filter(|r| {
                        !matches!(
                            r,
                            Origin::Borrow(BorrowKind::Traversal, id)
                                if self.local(*id).is_some_and(|l| carries_response_body(self.ctx, &l.ty))
                        )
                    })
                    .collect();
                &non_body_roots
            } else {
                &roots
            };
            if opens_cursor
                && arg.ty.is_scope()
                && let HirExprKind::Local(id) = arg.kind
            {
                if self.factory_scope != Some(id) {
                    result.insert(Origin::Borrow(BorrowKind::Traversal, id));
                }
            } else if with_cursor || (!actor && (aggregate || returned)) {
                // withCursor can return a captured object independently of
                // the source. Only its cursor parameter is a fresh loan.
                result.extend(propagated_roots);
            }
            let retained = wk == Some(WellKnown::Mutex)
                || (lock_write && matches!(arg.ty, Ty::Fn { .. }))
                || effect.is_some_and(|e| e.retained)
                || (cb.is_some_and(|c| c.retains_reference)
                    && effect.is_none_or(|e| e.stored_in.is_empty()))
                || missing_witness
                || (unknown && cb.is_none());
            // Every Scope parameter is borrowed. Its implementation cannot
            // retain the supervisor, even when invoked through a function
            // value. An opened cursor has a separate traversal loan.
            let borrows_scope =
                arg.ty.is_scope() && (opens_cursor || matches!(target, CallTarget::Indirect));
            if arg.ty.is_scope() && matches!(target, CallTarget::Indirect) {
                // A bound method can start work on this scope even though
                // its receiver is hidden in the function value.
                self.borrow_for_scope(&roots, &captures, arg.span, state);
            }
            if spawn {
                self.borrow_for_scope(&rec, &roots, arg.span, state);
            } else if actor || channel || effect.is_some_and(|e| e.published) {
                self.publish(&roots, arg.span, state);
            } else if !borrows_scope
                && (retained
                    || (effect.is_none() && cb.is_some_and(|c| c.escapes && c.crosses_task)))
            {
                // With an ownership summary, a task crossing alone says
                // nothing about retention after the last join.
                self.retain(propagated_roots, arg.span, state);
            }
            // A field can outlive a traversal or response callback even
            // when its owner is a local in the surrounding function.
            if effect.is_some_and(|e| !e.stored_in.is_empty()) {
                self.check_borrow_escape(&roots, arg.span);
            }
            if loans.is_some() || stores.is_some() {
                actuals.entry(i).or_insert_with(Roots::new).extend(roots);
            }
        }
        if let Some(stores) = stores {
            self.forward_stores(stores, &rec, &mut actuals, &mut result, expr.span, state);
        }
        if let Some(loans) = loans {
            self.forward_scope_loans(loans, &actuals, &rec, expr.span, state);
        }
        if private_source {
            result.insert(Origin::LocalRecipe(
                expr.span.start.raw(),
                expr.span.end.raw(),
            ));
        }
        if summary.is_some_and(|s| s.shared_result || (aggregate && s.retains_receiver))
            || (actor_method && summary.is_none_or(|s| !s.returns_receiver))
        {
            state.retain(&result, expr.span);
        }
        if summary.is_some_and(|s| s.published_result) {
            // The individual input effects above describe exactly which
            // arguments were stored. Do not publish unrelated aliases in
            // the receiver or in another possible return path.
            state.published.insert(fresh(expr.span), expr.span);
        }
        if actor_method && summary.is_some_and(|s| s.returns_receiver) {
            result.extend(rec);
        }
        state.arguments = saved_arguments;
        state.cleanup = saved_cleanup;
        if let Some(scope) = draining {
            state.spawned.remove(&scope);
        }
        // A mutex owns its storage. The protected snapshot was passed by
        // value, so a borrow of the mutex cannot borrow that source binding.
        if expr.ty.is_noncopyable() {
            return Roots::from([fresh(expr.span)]);
        }
        result
    }

    pub(super) fn fresh_argument(&self, arg: &HirExpr, roots: &Roots, state: &State) -> bool {
        // Returning raw storage is only legal for a proven new owner. Each
        // invocation produces a distinct object, even at one site in a loop.
        if arg.ty.is_noncopyable() {
            return crate::noncopyable::fresh_storage(arg);
        }
        !matches!(arg.kind, HirExprKind::Local(_) | HirExprKind::ModuleLet(_))
            && roots
                .iter()
                .all(|r| matches!(r, Origin::Site(..)) && !state.retained.contains_key(r))
            && state.values.values().all(|other| roots.is_disjoint(other))
    }

    pub(super) fn check_destination(&mut self, ty: &Ty, span: Span, context: &str) {
        if !can_transfer(self.ctx, self.env, ty) {
            self.emit(
                span,
                "E0418",
                Diagnostic::error(format!(
                    "{context} `{}` cannot change tasks",
                    self.ctx.display_ty(ty)
                ))
                .with_primary_label(
                    span,
                    "cannot prove this value is safe to use and release on another task",
                )
                .with_help("send a snapshot or pass a shareable owner reference"),
            );
        }
    }
}
