//! Ownership state queries, loan/escape checks, alias invalidation, and `move` transfers.

use super::*;

impl<'a> Checker<'a> {
    /// Record absence as well as presence. A trait requirement may acquire
    /// its first implementation summary after checking the caller.
    pub(super) fn summary(&mut self, def: DefId) -> Option<&'a OwnershipSummary> {
        if let Pass::Infer { caller, readers } = &mut self.pass {
            readers.entry(def).or_default().insert(*caller);
        }
        self.summaries.get(&def)
    }

    pub(super) fn emit(&mut self, span: Span, code: DiagnosticCode, diagnostic: Diagnostic) {
        if let Pass::Diagnose(bag, _) = &mut self.pass
            && !self.is_silent
            && self.reported.insert((span, code))
        {
            bag.emit(diagnostic.with_code(code));
        }
    }

    pub(super) fn send(&self, ty: &Ty) -> bool {
        is_ty_send(self.ctx, ty, self.env)
    }

    pub(super) fn identity(&self, ty: &Ty) -> bool {
        matches!(
            ty,
            Ty::Class { .. } | Ty::Param { .. } | Ty::SelfTy | Ty::AssocProj { .. }
        ) || ty.is_noncopyable()
            || !self.send(ty)
    }

    pub(super) fn local(&self, id: LocalId) -> Option<&HirLocal> {
        self.func.locals.get(id.index())
    }
    pub(super) fn name(&self, id: LocalId) -> String {
        self.local(id)
            .map(|l| l.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// An owned result or fresh storage can initialize a binding. Returning
    /// a whole owned local is the sole implicit transfer out of a binding.
    pub(super) fn owned_storage(
        &mut self,
        value: &HirExpr,
        roots: &Roots,
        state: &State,
        returning: bool,
    ) {
        if !value.ty.is_noncopyable() {
            return;
        }
        if returning
            && let HirExprKind::Local(id) = value.kind
            && self.local(id).is_some_and(|l| !l.is_param)
            && !self.borrowed_captures.contains(&id)
        {
            self.check_loans(id, value.span, state);
            return;
        }
        if self.fresh_argument(value, roots, state)
            && !matches!(
                value.kind,
                HirExprKind::FieldAccess { .. }
                    | HirExprKind::ComputedPropAccess { .. }
                    | HirExprKind::FuncRef { .. }
            )
        {
            return;
        }
        let operation = if returning {
            "return borrowed storage"
        } else {
            "copy storage"
        };
        let mut diagnostic = Diagnostic::error(format!(
            "cannot {operation} of noncopyable type `{}`",
            self.ctx.display_ty(&value.ty)
        ))
        .with_primary_label(value.span, "this storage already has an owner")
        .with_help("borrow it in a call, read a snapshot or return a reference to its owner");
        if let HirExprKind::Local(id) = value.kind
            && let Some(l) = self.local(id)
        {
            diagnostic = diagnostic.with_secondary_label(l.span, "the binding was introduced here");
        }
        self.emit(value.span, codes::E0442, diagnostic);
    }

    pub(super) fn check_loans(&mut self, id: LocalId, span: Span, state: &State) {
        let all = state.roots(id);
        let roots = self
            .local(id)
            .map_or_else(|| all.clone(), |l| self.owner_region(&l.ty, &all));
        let name = self.name(id);
        if let Some((&scope, _)) = state.spawned.iter().find(|(_, r)| !roots.is_disjoint(r)) {
            self.emit(
                span,
                codes::E0412,
                Diagnostic::error(format!(
                    "cannot move or replace `{name}` while a scoped child may still be using it"
                ))
                .with_primary_label(
                    span,
                    format!("wait for scope `{}` to drain", self.name(scope)),
                ),
            );
        }
        if let Some((&borrower, _)) = state.borrowed.iter().find(|(_, r)| !r.is_disjoint(&roots)) {
            self.emit(
                span,
                codes::E0412,
                Diagnostic::error(format!(
                    "cannot move or replace `{name}` while child `{}` may still be using it",
                    self.name(borrower)
                ))
                .with_primary_label(span, "wait for the child before transferring ownership"),
            );
        }
    }

    pub(super) fn check_read(&mut self, local: LocalId, span: Span, state: &mut State) {
        if let Some(&moved_at) = state.moved.get(&local) {
            let name = self.name(local);
            self.emit(
                span,
                codes::E0410,
                Diagnostic::error(format!(
                    "cannot use `{name}` after its region was transferred"
                ))
                .with_primary_label(span, format!("use of `{name}` after exclusive transfer"))
                .with_secondary_label(moved_at, "ownership transferred here"),
            );
        }
        state.borrowed.remove(&local);
    }

    pub(super) fn slot_of(&self, local: LocalId) -> Option<Slot> {
        let param = self.func.params.iter().position(|p| p.local_id == local);
        param.map(Slot::Argument).or_else(|| {
            self.local(local)
                .is_some_and(|l| l.is_self)
                .then_some(Slot::Receiver)
        })
    }

    /// The summary entry of a parameter or of `self`.
    pub(super) fn effect_of(&mut self, local: LocalId) -> Option<&mut InputEffect> {
        match self.slot_of(local)? {
            Slot::Argument(index) => self.effects.params.get_mut(index),
            Slot::Receiver => Some(&mut self.effects.receiver),
        }
    }

    /// The entry of a parameter alone. Only a parameter can be demanded
    /// with `move` or published.
    pub(super) fn effect(&mut self, local: LocalId) -> Option<&mut InputEffect> {
        let index = self.func.params.iter().position(|p| p.local_id == local)?;
        self.effects.params.get_mut(index)
    }

    pub(super) fn check_task_boundary(&mut self, roots: &Roots, span: Span) {
        for &root in roots {
            match root {
                Origin::Input(id) => {
                    if let Some(effect) = self.effect_of(id) { effect.crosses_task = true; }
                }
                Origin::LocalRecipe(..) => self.emit(span, codes::E0445, Diagnostic::error(
                    "a stream with a task-local source or callback cannot be shared across tasks"
                ).with_primary_label(span, "this stage may run the captured cursor on another task")
                 .with_help("consume it in this task, or capture a shareable snapshot before starting concurrent work")),
                _ => {}
            }
        }
    }

    /// A generic function can make a stream from its argument, or from a field
    /// of it, and run that on another task. Its body cannot tell whether the
    /// source allows that, so check the actual source at the call.
    pub(super) fn check_generic_source(&mut self, declared: Option<&Ty>, actual: &Ty, span: Span) {
        let Some(chosen) =
            declared.and_then(|ty| crate::traits::match_conformance_head(ty, actual))
        else {
            return;
        };
        let iterable = WellKnown::Iterable.def_id();
        if chosen.values().any(|ty| {
            crate::traits::satisfies_trait(self.ctx, ty, iterable, self.env)
                && self.concrete_private(ty)
        }) {
            self.emit(
                span,
                codes::E0445,
                Diagnostic::error(
                    "a source that belongs to one task cannot be read on another task",
                )
                .with_primary_label(
                    span,
                    "the called function reads this source on another task",
                )
                .with_help("pass a source whose type is `Send`, such as an array of the items"),
            );
        }
    }

    pub(super) fn concrete_private(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Param { .. } | Ty::SelfTy | Ty::Fn { .. } => false,
            Ty::AssocProj { base, .. }
                if matches!(base.as_ref(), Ty::Param { .. } | Ty::SelfTy) =>
            {
                false
            }
            Ty::Opaque { def, .. } if *def == WellKnown::Stream.def_id() => false,
            _ => !self.send(ty),
        }
    }

    pub(super) fn check_scope_escape(&mut self, roots: &Roots, span: Span) {
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Supervisor, id) => self.local(*id).map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                codes::E0420,
                Diagnostic::error(
                    "`Scope` cannot escape its enclosing `withScope` or be stored in a field",
                )
                .with_primary_label(span, "this value keeps a reference to the supervisor")
                .with_secondary_label(origin, "scope borrowed here")
                .with_help("finish the work inside the scope and return its result"),
            );
        }
    }

    /// The call targets of this body, collected at the first indirect call.
    pub(super) fn call_targets(&mut self) -> Option<&mut crate::closures::CallTargets> {
        let body = self.func.body.as_ref()?;
        Some(self.callback_targets.get_or_insert_with(|| {
            crate::closures::CallTargets::collect(self.ctx, self.func, body, self.env)
        }))
    }

    /// A callback that is not written at the call must be known to keep a
    /// lent HTTP body or cursor to itself. Any other `lent` is a cursor.
    pub(super) fn loan_escape_unproven(&mut self, lent: CallbackUse, span: Span) {
        let (message, label, help) = if lent == CallbackUse::WithResponseBody {
            (
                "cannot prove this callback keeps the borrowed HTTP body inside the block",
                "the callback may return or retain its reader",
                "use an inline callback that reads without saving the body",
            )
        } else {
            (
                "cannot prove this callback keeps the borrowed cursor inside its traversal",
                "the callback may return or retain its argument",
                "use an inline callback that reads an item without saving the cursor",
            )
        };
        let diagnostic = Diagnostic::error(message)
            .with_primary_label(span, label)
            .with_help(help);
        self.emit(span, codes::E0444, diagnostic);
    }

    pub(super) fn check_borrow_escape(&mut self, roots: &Roots, span: Span) {
        self.check_scope_escape(roots, span);
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Traversal, id) => self
                .local(*id)
                .filter(|l| carries_response_body(&l.ty))
                .map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                codes::E0444,
                Diagnostic::error("a borrowed HTTP body cannot escape its callback")
                    .with_primary_label(span, "the body is closed when the callback ends")
                    .with_secondary_label(origin, "body reader borrowed here")
                    .with_help("read inside the block and return the bytes or a computed result"),
            );
            return;
        }
        if let Some(origin) = roots.iter().find_map(|root| match root {
            Origin::Borrow(BorrowKind::Traversal, id) => self.local(*id).map(|l| l.span),
            _ => None,
        }) {
            self.emit(
                span,
                codes::E0444,
                Diagnostic::error("a borrowed cursor cannot escape its traversal")
                    .with_primary_label(span, "the producer may stop when this traversal ends")
                    .with_secondary_label(origin, "cursor or traversal scope borrowed here")
                    .with_help(
                        "read and return an item, or use the cursor inside the owning scope",
                    ),
            );
        }
    }

    pub(super) fn record_closure_exit(&mut self, state: &State) {
        if self.in_closure && !state.ended {
            self.closure_returns = Some(match self.closure_returns.take() {
                Some(previous) => previous.join(state.clone()),
                None => state.clone(),
            });
        }
    }

    pub(super) fn returned(&mut self, roots: &Roots, state: &State, span: Span) {
        self.check_callback_escape(roots, span);
        let factory = !self.in_closure
            && self
                .ctx
                .implements(self.func, WellKnown::IterableCursorMethod);
        if factory {
            self.check_scope_escape(roots, span);
            // A factory transfers the open cursor to its caller. It must not
            // also save a reference in its source, e.g. in a cache field.
            if let Some(&at) = roots.iter().find_map(|r| state.published.get(r)) {
                self.emit(
                    span,
                    codes::E0444,
                    Diagnostic::error("an iterable cannot retain the cursor it opens")
                        .with_primary_label(span, "the cursor could outlive its traversal scope")
                        .with_secondary_label(at, "stored in independently reachable state here"),
                );
            }
        } else {
            self.check_borrow_escape(roots, span);
        }
        if self.in_closure {
            self.closure_returned_roots.extend(roots);
            return;
        }
        let owners = self.owner_region(&self.func.ret_ty, roots);
        if owners.iter().any(|r| state.published.contains_key(r)) {
            self.effects.published_result = true;
            self.record_result_stores(&owners, state);
        }
        self.effects.local_recipe |= roots.iter().any(|r| matches!(r, Origin::LocalRecipe(..)));
        self.effects.private_capture |= roots.iter().any(|r| matches!(r, Origin::LocalCapture(..)));
        for &r in roots {
            if let Origin::Input(local) = r
                && let Some(effect) = self.effect_of(local)
            {
                effect.returned = true;
            }
            if matches!(r, Origin::ActorState | Origin::Global)
                || (owners.contains(&r) && state.retained.contains_key(&r))
            {
                self.effects.shared_result = true;
            }
        }
    }

    pub(super) fn retain(&mut self, roots: &Roots, span: Span, state: &mut State) {
        self.check_borrow_escape(roots, span);
        state.retain(roots, span);
        for &r in roots {
            if let Origin::Input(local) = r
                && let Some(effect) = self.effect_of(local)
            {
                effect.retained = true;
            }
        }
    }

    pub(super) fn publish(&mut self, roots: &Roots, span: Span, state: &mut State) {
        // A helper that returns its callback may also install it in a
        // different owner. Only the returned alias stays visible here.
        self.check_callback_escape(roots, span);
        self.retain(roots, span, state);
        for &root in roots {
            state.published.entry(root).or_insert(span);
            if let Origin::Input(id) = root
                && let Some(effect) = self.effect(id)
            {
                effect.published = true;
            }
        }
    }

    pub(super) fn connect(
        &mut self,
        owners: &Roots,
        stored: &Roots,
        span: Span,
        state: &mut State,
    ) {
        // A previously escaped container can expose later field writes.
        if owners.iter().any(|r| state.published.contains_key(r)) {
            self.publish(stored, span, state);
        } else if owners.iter().any(|r| state.retained.contains_key(r)) {
            self.retain(stored, span, state);
        }
        state.connect(owners, stored);
    }

    pub(super) fn assign_cell(
        &mut self,
        id: LocalId,
        value: &Roots,
        span: Span,
        state: &mut State,
    ) {
        if !value.is_empty() && self.local(id).is_some_and(|l| l.is_var) {
            self.connect(&Roots::from([Origin::MutableCell(id)]), value, span, state);
        }
    }

    /// Record exactly the bindings rejected by the ownership checker. A
    /// loop can reach one transfer with different aliases on successive
    /// iterations. ARC will check which slots are still initialized.
    pub(super) fn invalidate_aliases(
        &mut self,
        id: LocalId,
        span: Span,
        roots: &Roots,
        capture: Option<ClosureId>,
        state: &mut State,
    ) {
        let mut aliases = match &mut self.pass {
            Pass::Infer { .. } => None,
            Pass::Diagnose(_, sites) => Some(match capture {
                Some(closure) => sites.captures.entry((closure, id)).or_default(),
                None => sites.moves.entry((span, id)).or_default(),
            }),
        };
        for (&alias, other) in &state.values {
            if !roots.is_disjoint(other) {
                state.moved.entry(alias).or_insert(span);
                if alias != id
                    && let Some(locals) = &mut aliases
                {
                    locals.insert(alias);
                }
            }
        }
    }

    pub(super) fn transfer(&mut self, id: LocalId, span: Span, state: &mut State) -> Roots {
        self.check_read(id, span, state);
        let all = state.roots(id);
        let Some(local) = self.local(id) else {
            return all;
        };
        let roots = self.owner_region(&local.ty, &all);
        let name = local.name.clone();
        let exclusive = self.identity(&local.ty);
        if local.ty.is_scope() {
            self.emit(
                span,
                codes::E0420,
                Diagnostic::error("a live `Scope` cannot be moved")
                    .with_primary_label(span, "the scope belongs to its supervising task"),
            );
        }
        if state.cleanup.contains(&id)
            || (exclusive
                && state
                    .cleanup
                    .iter()
                    .any(|cap| !state.roots(*cap).is_disjoint(&roots)))
        {
            self.emit(
                span,
                codes::E0413,
                Diagnostic::error(format!(
                    "cannot move `{name}` while an enclosing `onExit:` action still needs it"
                ))
                .with_primary_label(span, "still required for cleanup"),
            );
        }
        if exclusive {
            if !roots.is_disjoint(&state.arguments) {
                self.overlap(span, false);
            }
            for &root in &roots {
                let attached = match root {
                    Origin::Input(input) => {
                        if let Some(effect) = self.effect(input) {
                            merge_requirement(&mut effect.required, Some(span));
                            false
                        } else {
                            true
                        }
                    }
                    Origin::ActorState
                    | Origin::Global
                    | Origin::Borrow(..)
                    | Origin::MutableCell(_) => true,
                    Origin::Site(..)
                    | Origin::OneShot(_)
                    | Origin::RepeatCalls(..)
                    | Origin::LocalRecipe(..)
                    | Origin::LocalCapture(..) => false,
                };
                if attached {
                    self.emit(span, codes::E0412, Diagnostic::error(format!(
                        "cannot move `{name}`: its region is attached to a receiver, callback parameter or external owner"
                    )).with_primary_label(span, "exclusive ownership cannot be established"));
                }
                if let Some(&retained_at) = state.retained.get(&root) {
                    self.emit(
                        span,
                        codes::E0412,
                        Diagnostic::error(format!(
                            "cannot move `{name}` while another owner may retain an alias"
                        ))
                        .with_primary_label(span, "exclusive ownership is required")
                        .with_secondary_label(retained_at, "an alias may have escaped here"),
                    );
                }
            }
            if let Some((_, &at)) = state
                .held_by
                .iter()
                .find(|((child, owner), _)| roots.contains(child) && !roots.contains(owner))
            {
                self.emit(
                    span,
                    codes::E0412,
                    Diagnostic::error(format!(
                        "cannot move `{name}` while another owner holds an alias"
                    ))
                    .with_primary_label(span, "move the enclosing owner instead")
                    .with_secondary_label(at, "stored in another object here"),
                );
            }
            self.check_loans(id, span, state);
            self.invalidate_aliases(id, span, &roots, None, state);
        }
        state.moved.insert(id, span);
        if let Some(child) = self.child
            && all.len() != roots.len()
        {
            let shared = all.difference(&roots).copied().collect();
            self.check_task_boundary(&shared, span);
            state.borrowed.entry(child).or_default().extend(&shared);
        }
        all
    }

    pub(super) fn overlap(&mut self, span: Span, both: bool) {
        let msg = if both {
            "overlapping arguments cannot transfer the same region twice in one call"
        } else {
            "overlapping arguments cannot access an alias of a region being transferred in the same call"
        };
        self.emit(
            span,
            codes::E0411,
            Diagnostic::error(msg).with_primary_label(span, "aliases a moved argument or receiver"),
        );
    }
}
