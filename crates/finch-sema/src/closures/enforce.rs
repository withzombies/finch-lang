//! Checks every closure of one function once the summaries are known.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, codes};

use super::{
    ValueShareProof, calls, child_scope_error, dispatchers, factories, is_send_projection,
    trait_methods,
};
use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirFunction,
    HirParam, HirPatternKind, HirStmt, HirStmtKind, MaxInvocations, ParamSummary, ShareRequirement,
};
use crate::ids::{DefId, LocalId, WellKnown};
use crate::isolation::StoredFields;
use crate::ownership::holds_callback;
use crate::traits::is_ty_send;
use crate::ty::Ty;

fn sharing_failure(ctx: &SemaContext, ty: &Ty) -> String {
    if matches!(ty, Ty::Fn { .. }) {
        return "closure environment is unknown and cannot be proven shareable".into();
    }
    if let Some(reason) = ctx.stated_task_local_reason(ty) {
        return reason.clone();
    }
    format!(
        "`{}` cannot be proven shareable (requires `Send`)",
        ctx.display_ty(ty)
    )
}

pub(super) struct ClosureEnforcer<'a> {
    pub(super) calls: &'a calls::CallTargets,
    /// Incoming reducers whose call sites must validate the next iteration.
    pub(super) reducer_params: HashSet<LocalId>,
    /// Where the errors about the captures of the last closure begin.
    pub(super) capture_errors: usize,
    /// A generic value in this body has no caller to prove it shareable.
    pub(super) checks_open_types: bool,
    pub(super) ctx: &'a SemaContext,
    pub(super) factories: &'a BTreeMap<DefId, ValueShareProof>,
    pub(super) where_env: std::borrow::Cow<'a, WhereEnv>,
    pub(super) locals: &'a mut [crate::hir::HirLocal],
    /// Value-level sharing proofs for locals holding closures or structs/arrays of closures.
    pub(super) value_share: HashMap<LocalId, ValueShareProof>,
    /// Locals that are `Scope` parameters from `withScope` (must not escape!).
    pub(super) scope_locals: HashSet<LocalId>,
    /// Locals that are `par let` pending join slots.
    pub(super) par_let_locals: HashSet<LocalId>,
    /// The function's own parameters.
    pub(super) params: &'a [HirParam],
    /// Those called with an argument that failed its sharing check.
    pub(super) confined: HashSet<LocalId>,
    /// How many values without a sharing proof were reported so far, by
    /// [`Self::report_unshareable`] or as a capture.
    pub(super) unshareable_reports: usize,
    pub(super) bag: &'a mut DiagnosticBag,
}

/// An intrinsic that hands elements to a callback can give its enclosing
/// function (or closure) a sharing obligation for the whole container.
/// Trust this at entry only when its callers check the actual argument,
/// preserving stronger evidence about writes inside the body.
/// A `Send` type is a proof of its own.
pub(super) fn admit_checked_parameters(
    ctx: &SemaContext,
    env: &WhereEnv,
    values: &mut HashMap<LocalId, ValueShareProof>,
    reducer_params: &mut HashSet<LocalId>,
    params: &[HirParam],
    summaries: &[ParamSummary],
) {
    for (param, summary) in params.iter().zip(summaries) {
        if summary.feeds_result_back {
            reducer_params.insert(param.local_id);
        }
        if summary.required_sharing != ShareRequirement::Local
            && !summary.crosses_task
            && calls::checked_at_call(&param.ty)
            && !is_ty_send(ctx, &param.ty, env)
        {
            values
                .entry(param.local_id)
                .or_insert(ValueShareProof::ProvenByCallers);
        }
    }
}

/// Returns the callbacks that another round has to confine to one task.
pub(super) fn check_fn_closures(
    ctx: &SemaContext,
    factories: &BTreeMap<DefId, ValueShareProof>,
    func: &mut HirFunction,
    bag: &mut DiagnosticBag,
) -> HashSet<LocalId> {
    let Some(mut body) = func.body.take() else {
        return HashSet::new();
    };
    let where_env = ctx.where_env_for(func);

    let mut value_share = factories::possible_writes(ctx, func, &where_env, &body, factories);
    let mut reducer_params = HashSet::new();
    if let Some(summaries) = ctx.callback_summaries.get(&func.def_id) {
        admit_checked_parameters(
            ctx,
            &where_env,
            &mut value_share,
            &mut reducer_params,
            &func.params,
            summaries,
        );
    }
    let mut par_let_locals = HashSet::new();
    let mut scope_locals = HashSet::new();
    for loc in &func.locals {
        if loc.is_par_let {
            par_let_locals.insert(loc.id);
        }
        if loc.ty.is_scope() {
            scope_locals.insert(loc.id);
        }
        // The `required_sharing` summary checks the callers that pass a function
        // or a struct.
        if loc.is_param {
            let proof = if is_ty_send(ctx, &loc.ty, &where_env) {
                ValueShareProof::ProvenShareable
            } else if matches!(loc.ty, Ty::Fn { .. } | Ty::Struct { .. }) {
                ValueShareProof::ProvenByCallers
            } else {
                continue;
            };
            value_share.entry(loc.id).or_insert(proof);
        }
    }

    let unchecked = trait_methods::unchecked(ctx, &where_env, func, &body);
    let calls = calls::CallTargets::collect(ctx, func, &body, &where_env);
    let mut enforcer = ClosureEnforcer {
        calls: &calls,
        reducer_params,
        capture_errors: 0,
        checks_open_types: false,
        ctx,
        factories,
        where_env,
        locals: &mut func.locals,
        value_share,
        scope_locals,
        par_let_locals,
        params: &func.params,
        confined: HashSet::new(),
        unshareable_reports: 0,
        bag,
    };

    dispatchers::check(ctx, &enforcer.where_env, &calls, &body, enforcer.bag);
    let errors = enforcer.bag.error_count();
    enforcer.refuse_unchecked(&unchecked);
    enforcer.check_block(&mut body, false, false);
    // The inferred use decides, even where no single expression shows it.
    if let Some((_, param)) = unchecked.first()
        && enforcer.bag.error_count() == errors
    {
        enforcer.report_unshareable(param.error(param.span()));
    }
    let confined = enforcer.confined;
    func.body = Some(body);
    confined
}

impl ClosureEnforcer<'_> {
    /// A value that is not shareable crosses a task boundary. The count lets
    /// a call see whether one of its arguments did.
    pub(super) fn report_unshareable(&mut self, error: Diagnostic) {
        self.unshareable_reports += 1;
        self.bag.emit(error.with_code(codes::E0421));
    }

    /// When a result has no more precise value-level proof, its type may
    /// still guarantee sharing. A function or a container with an unchecked
    /// callback fails this test, even when only one branch can produce it.
    fn result_share_proof(&self, ty: &Ty) -> ValueShareProof {
        if is_ty_send(self.ctx, ty, &self.where_env) {
            ValueShareProof::ProvenShareable
        } else {
            ValueShareProof::Unknown
        }
    }

    /// Optional calls and ordinary calls have identical obligations once
    /// invoked, including indirect arguments and single-use captures.
    fn check_call_arguments(
        &mut self,
        target: &CallTarget,
        callee: Option<&HirExpr>,
        args: &mut [HirExpr],
        ctx_crosses_task: bool,
        in_loop: bool,
    ) -> ValueShareProof {
        let contract = self.calls.resolve(self.ctx, target, callee, args);
        let reports = self.unshareable_reports;
        let mut needs_proof = false;
        let mut aggregate = ValueShareProof::ProvenShareable;
        for (index, arg) in args.iter_mut().enumerate() {
            let summary = contract.argument(index, &arg.ty);
            if summary.is_some_and(|s| s.feeds_result_back) {
                self.check_reducer_result(arg);
            }
            let requires_share = summary.is_some_and(|s| {
                s.crosses_task || self.checks_environment(&arg.ty, s.required_sharing)
            });
            let limit = summary.map_or(MaxInvocations::Many, |s| s.max_invocations);
            let arg_crosses = ctx_crosses_task
                || (requires_share && !is_send_projection(self.ctx, &self.where_env, arg));
            let proof = self.check_expr(
                arg,
                summary.is_none_or(|s| s.escapes),
                arg_crosses,
                limit,
                in_loop,
            );

            if requires_share {
                self.check_shared_argument(arg, &proof);
            }
            needs_proof |= requires_share;
            aggregate = aggregate.join(&proof);
        }
        if let Some(HirExprKind::Local(id)) = callee.map(|c| &c.kind)
            && needs_proof
            && !ctx_crosses_task
            && !self.calls.is_confined(*id)
            && self.params.iter().any(|p| p.local_id == *id)
            && self.unshareable_reports > reports
        {
            self.confined.insert(*id);
        }
        aggregate
    }

    fn checks_environment(&self, ty: &Ty, need: ShareRequirement) -> bool {
        if need == ShareRequirement::Local {
            return false;
        }
        let item = if need == ShareRequirement::Elements
            && matches!(ty, Ty::Struct { .. } | Ty::Class { .. } | Ty::Enum { .. })
        {
            calls::item_type(self.ctx, ty)
        } else {
            None
        };
        let supplied = item.as_ref().unwrap_or(ty);
        calls::needs_contract(supplied, self.checks_open_types)
            && !is_ty_send(self.ctx, supplied, &self.where_env)
    }

    fn check_reducer_result(&mut self, combine: &HirExpr) {
        if let Ty::Fn { params, ret, .. } = &combine.ty
            && params.first() == Some(ret.as_ref())
            && calls::checked_at_call(ret)
            && !is_ty_send(self.ctx, ret, &self.where_env)
            && !matches!(combine.kind, HirExprKind::Local(id) if self.reducer_params.contains(&id))
            && self.calls.dispatches(self.ctx, combine, 0)
            && !self.calls.safe_accumulator_result(combine, self.factories)
        {
            self.report_unshareable(
                Diagnostic::error("cannot prove the reduction result is shareable on the next iteration")
                    .with_primary_label(combine.span, "this reducer may send its accumulator to another task")
                    .with_help("return the unchanged accumulator or a callback with a known shareable environment"),
            );
        }
    }

    fn check_shared_argument(&mut self, arg: &HirExpr, proof: &ValueShareProof) {
        // Locals, moves and closure literals have their own diagnostics.
        // A call returning a closure must satisfy this contract even when
        // the enclosing expression already runs on another task.
        if !matches!(
            arg.kind,
            HirExprKind::Local(_) | HirExprKind::Closure { .. } | HirExprKind::Move { .. }
        ) {
            match proof {
                ValueShareProof::UnsafeToShare { reason, span } => {
                    self.report_unshareable(
                        Diagnostic::error(format!(
                            "cannot pass non-shareable value across task boundary: {reason}"
                        ))
                        .with_primary_label(arg.span, "requires a shareable closure environment")
                        .with_secondary_label(*span, "unsafe capture originates here"),
                    );
                }
                ValueShareProof::Unknown if !is_ty_send(self.ctx, &arg.ty, &self.where_env) => {
                    self.report_unshareable(
                        Diagnostic::error(
                            "cannot share value with unknown closure environment across tasks",
                        )
                        .with_primary_label(arg.span, "environment cannot be proven shareable"),
                    );
                }
                // The parameter's own use has already been reported.
                ValueShareProof::Unknown
                | ValueShareProof::HiddenByTrait(_)
                | ValueShareProof::ProvenByCallers
                | ValueShareProof::ProvenShareable => {}
            }
        }
    }

    fn check_receiver(
        &mut self,
        receiver: &mut HirExpr,
        target: &CallTarget,
        args: &[HirExpr],
        ctx_crosses_task: bool,
        in_loop: bool,
    ) -> ValueShareProof {
        let shares = self.calls.shares_elements(self.ctx, target, receiver, args)
            && self.checks_environment(&receiver.ty, ShareRequirement::Elements);
        let proof = self.check_operand(receiver, ctx_crosses_task || shares, in_loop);
        if shares {
            self.check_shared_argument(receiver, &proof);
        }
        proof
    }

    pub(super) fn check_block(
        &mut self,
        blk: &mut HirBlock,
        in_cross_task: bool,
        in_loop: bool,
    ) -> ValueShareProof {
        for stmt in &mut blk.stmts {
            self.check_stmt(stmt, in_cross_task, in_loop);
        }
        if let Some(tail) = &mut blk.tail_expr {
            let proof = self.check_expr(tail, true, in_cross_task, MaxInvocations::Many, in_loop);
            if proof.is_proven() {
                return proof;
            }
        }
        self.result_share_proof(&blk.ty)
    }

    fn bind_value(&mut self, local: LocalId, proof: ValueShareProof) {
        self.value_share
            .entry(local)
            .and_modify(|writes| *writes = proof.join(writes))
            .or_insert(proof);
    }

    fn check_stmt(&mut self, stmt: &mut HirStmt, in_cross_task: bool, in_loop: bool) {
        match &mut stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(e) = init {
                    let proof = self.check_expr(
                        e,
                        false,
                        in_cross_task,
                        MaxInvocations::ZeroOrOne,
                        in_loop,
                    );
                    if let HirPatternKind::Binding(loc) = pattern.kind {
                        self.bind_value(loc, proof);
                    }
                }
            }
            HirStmtKind::ParLet { init, .. } => {
                // `par let` initializer runs on a child task!
                let _ = self.check_expr(init, true, true, MaxInvocations::ZeroOrOne, in_loop);
            }
            HirStmtKind::Assign { target, value, .. } => {
                let _ = self.check_expr(
                    value,
                    false,
                    in_cross_task,
                    MaxInvocations::ZeroOrOne,
                    in_loop,
                );
                self.check_assign_target(target, in_cross_task, in_loop);
            }
            HirStmtKind::Return(Some(e)) => {
                let _ = self.check_expr(e, true, in_cross_task, MaxInvocations::Many, in_loop);
            }
            HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.check_cond(c, in_cross_task, in_loop);
                }
                self.check_block(else_body, in_cross_task, in_loop);
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    self.check_cond(c, in_cross_task, true);
                }
                self.check_block(body, in_cross_task, true);
            }
            HirStmtKind::For { iterable, body, .. } => {
                let _ = self.check_operand(iterable, in_cross_task, in_loop);
                self.check_block(body, in_cross_task, true);
            }
            HirStmtKind::Expr(e) => {
                let _ = self.check_operand(e, in_cross_task, in_loop);
            }
        }
    }

    fn check_assign_target(
        &mut self,
        target: &mut HirAssignTarget,
        in_cross_task: bool,
        in_loop: bool,
    ) {
        match target {
            HirAssignTarget::Field { receiver, .. } => {
                let _ = self.check_operand(receiver, in_cross_task, in_loop);
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                let _ = self.check_operand(receiver, in_cross_task, in_loop);
                let _ = self.check_operand(index, in_cross_task, in_loop);
            }
            HirAssignTarget::Tuple(parts) => {
                for part in parts {
                    self.check_assign_target(part, in_cross_task, in_loop);
                }
            }
            HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => {}
        }
    }

    /// A value that stays in this frame. It can be read or called repeatedly.
    fn check_operand(
        &mut self,
        expr: &mut HirExpr,
        crosses_task: bool,
        in_loop: bool,
    ) -> ValueShareProof {
        self.check_expr(expr, false, crosses_task, MaxInvocations::Many, in_loop)
    }

    fn check_cond(&mut self, cond: &mut HirCondition, in_cross_task: bool, in_loop: bool) {
        match cond {
            HirCondition::Expr(e) => {
                let _ = self.check_operand(e, in_cross_task, in_loop);
            }
            HirCondition::Case { pattern, value } => {
                // Taking a value apart preserves the environment of each part.
                // This also covers the implicit binding in an optional member
                // access. A sendable part needs no proof, whatever is next to it.
                // For a part that holds no function only a proof counts. Its
                // type says why it is refused, as in a `match` arm.
                let proof = self.check_operand(value, in_cross_task, in_loop);
                pattern.for_each_binding(&mut |local, ty| {
                    if !is_ty_send(self.ctx, ty, &self.where_env)
                        && (proof.is_proven()
                            || holds_callback(self.ctx, ty, &mut StoredFields::default()))
                    {
                        self.bind_value(local, proof.clone());
                    }
                });
            }
        }
    }

    /// `((A) -> B) & Send` can be stored anywhere and called by several
    /// tasks. Check the source exactly like an argument which a callee
    /// gives to parallel tasks. Dropping the promise needs no proof.
    fn check_conversion(
        &mut self,
        inner: &mut HirExpr,
        adds_send: bool,
        ctx_crosses_task: bool,
        in_loop: bool,
    ) {
        let before = self.bag.len();
        let proof = self.check_expr(
            inner,
            true,
            adds_send || ctx_crosses_task,
            MaxInvocations::Many,
            in_loop,
        );
        if !adds_send {
            return;
        }
        // Errors about work inside the closure's body need no explanation.
        let from = match inner.kind {
            HirExprKind::Closure { .. } => self.capture_errors,
            _ => before,
        };
        for error in self.bag.split_off(from) {
            self.bag.emit(error.with_secondary_label(
                inner.span,
                "several tasks can call this closure, because its type is `& Send`",
            ));
        }
        if matches!(inner.kind, HirExprKind::Move { .. }) && !proof.is_proven() {
            // A transfer to one task says nothing about calls from several.
            self.report_unshareable(
                Diagnostic::error("cannot make a transferred closure sendable")
                    .with_primary_label(inner.span, "its captures may be usable on one task only")
                    .with_help("write the closure where the `& Send` type is expected"),
            );
        } else {
            self.check_shared_argument(inner, &proof);
        }
    }

    /// Checks `expr` under the expected context `(escapes, crosses_task, max_invocations)`
    /// and returns its [`ValueShareProof`].
    fn check_expr(
        &mut self,
        expr: &mut HirExpr,
        ctx_escapes: bool,
        ctx_crosses_task: bool,
        ctx_max_inv: MaxInvocations,
        in_loop: bool,
    ) -> ValueShareProof {
        let span = expr.span;
        let sendable = expr.ty.function_is_send() == Some(true);
        match &mut expr.kind {
            HirExprKind::ConvertFunction(inner) => {
                self.check_conversion(inner, sendable, ctx_crosses_task, in_loop);
                ValueShareProof::ProvenShareable
            }
            HirExprKind::Move { local, .. } => {
                // The ownership pass verifies exclusive control and destination
                // safety. A transfer does not establish a sharing proof. It
                // keeps the one of the type or of the closure that was moved.
                match self.result_share_proof(&expr.ty) {
                    ValueShareProof::Unknown => self
                        .value_share
                        .get(local)
                        .map_or(ValueShareProof::Unknown, ValueShareProof::after_move),
                    proof => proof,
                }
            }
            HirExprKind::Local(loc) => {
                if ctx_crosses_task {
                    if self.scope_locals.contains(loc) {
                        self.bag.emit(child_scope_error(span));
                    } else if let Some(proof) = self.value_share.get(loc).cloned() {
                        match proof {
                            ValueShareProof::ProvenShareable | ValueShareProof::ProvenByCallers => {
                            }
                            ValueShareProof::HiddenByTrait(param) => {
                                self.report_unshareable(param.error(span));
                            }
                            ValueShareProof::UnsafeToShare { reason, span: orig } => {
                                self.report_unshareable(
                                    Diagnostic::error(format!(
                                        "cannot share `{}` across tasks: {reason}",
                                        self.locals[loc.index()].name
                                    ))
                                    .with_primary_label(span, "shared across task boundary here")
                                    .with_secondary_label(orig, "unsafe capture originates here"),
                                );
                            }
                            ValueShareProof::Unknown => {
                                if !is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                                    let name = &self.locals[loc.index()].name;
                                    let reason = sharing_failure(self.ctx, &expr.ty);
                                    let error = Diagnostic::error(format!(
                                        "cannot share `{name}` across tasks: {reason}"
                                    ))
                                    .with_primary_label(span, "shared across a task boundary here");
                                    self.report_unshareable(self.ctx.explain_missing_send(
                                        error,
                                        &expr.ty,
                                        &self.where_env,
                                    ));
                                }
                            }
                        }
                    } else if !is_ty_send(self.ctx, &expr.ty, &self.where_env)
                        && !expr.ty.is_scope()
                    {
                        let error = Diagnostic::error(format!(
                            "cannot share task-local `{}` (`{}`) across tasks",
                            self.locals[loc.index()].name,
                            self.ctx.display_ty(&expr.ty)
                        ))
                        .with_primary_label(span, "the parent still has access to this value")
                        .with_help("use `move` on the whole local name to hand it to one child");
                        self.report_unshareable(self.ctx.explain_missing_send(
                            error,
                            &expr.ty,
                            &self.where_env,
                        ));
                    }
                }
                self.value_share
                    .get(loc)
                    .cloned()
                    .unwrap_or_else(|| self.result_share_proof(&expr.ty))
            }
            HirExprKind::Closure { .. } => self.check_closure(
                &mut expr.kind,
                ctx_escapes,
                ctx_crosses_task,
                ctx_max_inv,
                in_loop,
            ),
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
                ..
            } => {
                if let Some(c) = callee {
                    let _ = self.check_expr(
                        c,
                        false,
                        ctx_crosses_task,
                        MaxInvocations::ZeroOrOne,
                        in_loop,
                    );
                }

                let receiver_proof = receiver.as_mut().map(|receiver| {
                    self.check_receiver(receiver, target, args, ctx_crosses_task, in_loop)
                });

                let agg_proof = self.check_call_arguments(
                    target,
                    callee.as_deref(),
                    args,
                    ctx_crosses_task,
                    in_loop,
                );

                match target {
                    CallTarget::StructInit { .. } | CallTarget::EnumVariant { .. } => agg_proof,
                    // A copy preserves omitted fields. Appending preserves all
                    // prior elements, including on a temporary receiver.
                    CallTarget::StructCopy { .. } => receiver_proof
                        .unwrap_or(ValueShareProof::Unknown)
                        .join(&agg_proof),
                    CallTarget::Direct { def_id, .. }
                        if *def_id == WellKnown::ArrayAppendingMethod.def_id() =>
                    {
                        receiver_proof
                            .unwrap_or(ValueShareProof::Unknown)
                            .join(&agg_proof)
                    }
                    CallTarget::Direct { def_id, .. }
                        if matches!(expr.ty, Ty::Fn { is_send: false, .. }) =>
                    {
                        self.factories
                            .get(def_id)
                            .cloned()
                            .unwrap_or(ValueShareProof::Unknown)
                    }
                    _ => self.result_share_proof(&expr.ty),
                }
            }
            HirExprKind::ArrayLit(elems) | HirExprKind::Tuple(elems) => {
                let mut proof = ValueShareProof::ProvenShareable;
                for e in elems {
                    let p = self.check_expr(
                        e,
                        ctx_escapes,
                        ctx_crosses_task,
                        MaxInvocations::Many,
                        in_loop,
                    );
                    proof = proof.join(&p);
                }
                proof
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                for c in conditions {
                    self.check_cond(c, ctx_crosses_task, in_loop);
                }
                let present = self.check_block(then_branch, ctx_crosses_task, in_loop);
                if let Some(eb) = else_branch {
                    let other =
                        self.check_expr(eb, ctx_escapes, ctx_crosses_task, ctx_max_inv, in_loop);
                    // Only an unconditional proof survives a branch. In a
                    // chain the absent branch is nil and carries no captures.
                    let either = present.join(&other);
                    if either.is_proven() {
                        return either;
                    }
                }
                self.result_share_proof(&expr.ty)
            }
            HirExprKind::Match { subject, arms } => {
                let _ = self.check_operand(subject, ctx_crosses_task, in_loop);
                for arm in arms {
                    if let Some(guard) = &mut arm.guard {
                        self.check_operand(guard, ctx_crosses_task, in_loop);
                    }
                    let _ = self.check_expr(
                        &mut arm.body,
                        ctx_escapes,
                        ctx_crosses_task,
                        ctx_max_inv,
                        in_loop,
                    );
                }
                self.result_share_proof(&expr.ty)
            }
            HirExprKind::Block(b) => self.check_block(b, ctx_crosses_task, in_loop),
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                self.check_operand(receiver, ctx_crosses_task, in_loop);
                self.factories
                    .get(prop_def)
                    .filter(|_| !sendable)
                    .cloned()
                    .unwrap_or_else(|| self.result_share_proof(&expr.ty))
            }
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. } => {
                // A child that performs the read still needs its receiver.
                // After the read, only the selected value can reach a later
                // capture. A function field still needs its environment proof.
                let source = self.check_expr(
                    receiver,
                    ctx_escapes,
                    ctx_crosses_task,
                    ctx_max_inv,
                    in_loop,
                );
                if is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                    ValueShareProof::ProvenShareable
                } else {
                    source
                }
            }
            HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::Propagate(receiver)
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Check { expr: receiver, .. }
            | HirExprKind::BoxExistential {
                inner: receiver, ..
            } => self.check_expr(
                receiver,
                ctx_escapes,
                ctx_crosses_task,
                ctx_max_inv,
                in_loop,
            ),
            HirExprKind::Binary { lhs, rhs, .. } => {
                let left = self.check_operand(lhs, ctx_crosses_task, in_loop);
                let right = self.check_operand(rhs, ctx_crosses_task, in_loop);
                // Coalescing and concatenation can return data from either
                // operand. Scalar comparisons have no captured environment.
                if is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                    ValueShareProof::ProvenShareable
                } else {
                    left.join(&right)
                }
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let p = self.check_operand(receiver, ctx_crosses_task, in_loop);
                let _ = self.check_operand(index, ctx_crosses_task, in_loop);
                p
            }
            HirExprKind::FuncRef { receiver, .. } => {
                if let Some(r) = receiver {
                    self.check_expr(
                        r,
                        ctx_escapes,
                        ctx_crosses_task,
                        MaxInvocations::Many,
                        in_loop,
                    )
                } else {
                    ValueShareProof::ProvenShareable
                }
            }
            HirExprKind::DictLit(pairs) => {
                let mut proof = ValueShareProof::ProvenShareable;
                for (key, value) in pairs {
                    for item in [key, value] {
                        proof = proof.join(&self.check_expr(
                            item,
                            true,
                            ctx_crosses_task,
                            MaxInvocations::Many,
                            in_loop,
                        ));
                    }
                }
                proof
            }
            HirExprKind::InterpolatedString(parts) => {
                for part in parts {
                    for e in part.expressions_mut() {
                        self.check_operand(e, ctx_crosses_task, in_loop);
                    }
                }
                ValueShareProof::ProvenShareable
            }
            _ => ValueShareProof::ProvenShareable,
        }
    }
}
