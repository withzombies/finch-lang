//! Interprocedural fixed-point callback summary inference, closure capture analysis,
//! stored-closure value-level sharing proofs, consuming (`sending`) capture invocation
//! bounds, pending `par let` capture resolution, and `Scope` non-escape verification
//! (`guide/src/functions-and-closures.md#closures`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).

mod calls;
mod dispatchers;
mod factories;
mod summaries;
mod trait_methods;

pub(crate) use calls::CallTargets;

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hints::{self, WithHint};
use crate::hir::{
    CallTarget, CaptureMode, HirAssignTarget, HirBlock, HirClosureCapture, HirCondition, HirExpr,
    HirExprKind, HirFunction, HirModule, HirParam, HirPatternKind, HirStmt, HirStmtKind,
    MaxInvocations, ParamSummary, ShareRequirement,
};
use crate::ids::{DefId, LocalId, ModuleId, WellKnown};
use crate::traits::is_ty_send;
use crate::ty::Ty;

/// Value-level sharing status for a local holding a closure or struct containing closures
/// (`guide/src/functions-and-closures.md#capturing-values-in-closures`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ValueShareProof {
    /// Proven safe to share across tasks (e.g. `Job(run: { answer })`, capture-free closure).
    ProvenShareable,
    /// Proven NOT safe to share (e.g. `makeCounter()`, `Job(run: makeCounter())`, mutable slot or task-local capture).
    UnsafeToShare { reason: String, span: Span },
    /// A trait method's parameter. Its callers were never told that it crosses.
    HiddenByTrait(trait_methods::Parameter),
    /// Opaque / unknown origin (e.g. return value of an unanalyzed call) -> usable locally, rejected for sharing!
    Unknown,
}

fn child_scope_error(span: Span) -> Diagnostic {
    Diagnostic::error("child task cannot capture parent `Scope`")
        .with_code("E0420")
        .with_primary_label(span, "this scope belongs to the parent task")
        .with_help("open a nested `withScope` inside the child to start more tasks")
}

fn sharing_failure(ctx: &SemaContext, ty: &Ty) -> String {
    if matches!(ty, Ty::Fn { .. }) {
        return "closure environment is unknown and cannot be proven shareable".into();
    }
    if let Some(def) = ty.nominal_def()
        && let Some(reason) = ctx
            .type_facts
            .get(&def)
            .or_else(|| ctx.opaques.get(&def).map(|o| &o.facts))
            .and_then(|facts| facts.non_send_reason.as_ref())
    {
        return reason.clone();
    }
    format!(
        "`{}` cannot be proven shareable (requires `Send`)",
        ctx.display_ty(ty)
    )
}

impl ValueShareProof {
    fn consumed_capture(cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!("consumes captured `{}`", cap.name),
            span: cap.span,
        }
    }

    fn mutable_capture(cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!("captures mutable `var {}`", cap.name),
            span: cap.span,
        }
    }

    fn task_local_capture(ctx: &SemaContext, cap: &HirClosureCapture) -> Self {
        Self::UnsafeToShare {
            reason: format!(
                "captures task-local `{}` (`{}`)",
                cap.name,
                ctx.display_ty(&cap.ty)
            ),
            span: cap.span,
        }
    }

    fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::ProvenShareable, Self::ProvenShareable) => Self::ProvenShareable,
            (u @ (Self::UnsafeToShare { .. } | Self::HiddenByTrait(_)), _)
            | (_, u @ (Self::UnsafeToShare { .. } | Self::HiddenByTrait(_))) => u.clone(),
            _ => Self::Unknown,
        }
    }
}

/// Runs fixed-point callback summary inference and enforces all closure, stored-closure,
/// `par let`, consuming-capture, and `Scope`-escape rules across `hir_modules`.
pub fn analyze_closures_and_callbacks(
    ctx: &mut SemaContext,
    hir_modules: &mut BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    let imported = ctx.callback_summaries.clone();
    let start = bag.len();
    loop {
        summaries::infer(ctx, hir_modules.values().flat_map(HirModule::callables));
        let factories = factories::infer(ctx, hir_modules);
        let mut confined = Vec::new();
        for f in hir_modules.values_mut().flat_map(HirModule::callables_mut) {
            let found = check_fn_closures(ctx, &factories, f, bag);
            if !found.is_empty() {
                confined.push((f.def_id, found));
            }
        }
        if confined.is_empty() {
            return;
        }
        // A helper calls these parameters with a value that it cannot prove
        // shareable. That is safe if every caller passes a function that
        // keeps the value on its task. Check them again under that rule.
        for (function, found) in confined {
            let known = ctx.confined_callbacks.entry(function).or_default();
            known.extend(found);
        }
        ctx.callback_summaries.clone_from(&imported);
        bag.split_off(start);
    }
}

/// The same resolved identity drives dependency tracking, inference,
/// and the use-site checks for callback arguments.
fn callback_def(target: &CallTarget) -> Option<DefId> {
    match target {
        CallTarget::Direct { def_id, .. }
        | CallTarget::TraitConformance {
            method_def: def_id, ..
        }
        | CallTarget::GenericTrait {
            method_def: def_id, ..
        } => Some(*def_id),
        _ => None,
    }
}

/// Inference has already put ordinary arguments into parameter order. Only
/// intrinsic signatures that omit defaulted slots need an explicit mapping.
/// `None` keeps the original indices, including during error recovery.
pub(crate) fn align_arg_param_indices(
    ctx: &SemaContext,
    callee_def: Option<DefId>,
    args: &[HirExpr],
    num_sums: usize,
) -> Option<Vec<usize>> {
    if args.len() >= num_sums {
        return None;
    }
    let sig = ctx.funcs.get(&callee_def?)?;
    if sig.params.len() != num_sums {
        return None;
    }
    let is_default: Vec<bool> = sig
        .params
        .iter()
        .map(|p| p.default_expr.is_some() || p.default_const.is_some())
        .collect();
    fn rec(
        params: &[crate::collect::ParamSig],
        is_default: &[bool],
        args: &[HirExpr],
        pi: usize,
        ai: usize,
        out: &mut Vec<usize>,
    ) -> bool {
        if ai == args.len() {
            return is_default[pi..].iter().all(|&d| d);
        }
        if pi == params.len() || params.len() - pi < args.len() - ai {
            return false;
        }
        let arg_is_fn = matches!(args[ai].ty, Ty::Fn { .. });
        let param_is_fn = matches!(params[pi].ty, Ty::Fn { .. });
        let param_is_generic = matches!(params[pi].ty, Ty::Param { .. });
        let compat = arg_is_fn == param_is_fn
            || param_is_generic
            || matches!(args[ai].ty, Ty::Error | Ty::Never)
            || matches!(params[pi].ty, Ty::Error);
        if compat {
            out.push(pi);
            if rec(params, is_default, args, pi + 1, ai + 1, out) {
                return true;
            }
            out.pop();
        }
        if is_default[pi] && rec(params, is_default, args, pi + 1, ai, out) {
            return true;
        }
        false
    }
    let mut out = Vec::with_capacity(args.len());
    rec(&sig.params, &is_default, args, 0, 0, &mut out).then_some(out)
}

/// An update to a projected value changes the origin of its containing
/// local. Inspect all intermediate containers, including nested subscripts.
pub(super) fn assigned_local(mut expr: &HirExpr) -> Option<LocalId> {
    loop {
        match &expr.kind {
            HirExprKind::Local(id) => return Some(*id),
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::Index { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::ForceUnwrap(receiver) => expr = receiver,
            _ => return None,
        }
    }
}

/// In `post(box.x)` the caller reads `box.x` before `post` can spawn.
/// A callee that shares this result needs no access to `box`. The same holds
/// for a method result in `post(box.read())` or `post(box.read()?)`. A
/// surrounding `par let` still moves evaluation of the entire call into the child.
fn is_send_projection(ctx: &SemaContext, env: &WhereEnv, arg: &HirExpr) -> bool {
    let mut source = arg;
    while let HirExprKind::Propagate(inner) | HirExprKind::ForceUnwrap(inner) = &source.kind {
        source = inner;
    }
    matches!(
        source.kind,
        HirExprKind::FieldAccess { .. }
            | HirExprKind::ComputedPropAccess { .. }
            | HirExprKind::TupleIndex { .. }
            | HirExprKind::Call {
                receiver: Some(_),
                ..
            }
    ) && is_ty_send(ctx, &arg.ty, env)
}

struct ClosureEnforcer<'a> {
    calls: &'a calls::CallTargets,
    /// Incoming reducers whose call sites must validate the next iteration.
    reducer_params: HashSet<LocalId>,
    /// Where the errors about the captures of the last closure begin.
    capture_errors: usize,
    /// A generic value in this body has no caller to prove it shareable.
    checks_open_types: bool,
    ctx: &'a SemaContext,
    factories: &'a BTreeMap<DefId, ValueShareProof>,
    where_env: WhereEnv,
    locals: &'a mut [crate::hir::HirLocal],
    /// Value-level sharing proofs for locals holding closures or structs/arrays of closures.
    value_share: HashMap<LocalId, ValueShareProof>,
    /// Tracks whether a local holds a single-shot consuming closure (captures & transfers a `sending` value),
    /// along with alias group -> already invoked span!
    consuming_closure_group: HashMap<LocalId, usize>,
    consuming_group_invoked: HashMap<usize, Span>,
    consuming_group_desc: HashMap<usize, String>,
    next_group: usize,
    /// Locals that are `Scope` parameters from `withScope` (must not escape!).
    scope_locals: HashSet<LocalId>,
    /// Locals that are `par let` pending join slots.
    par_let_locals: HashSet<LocalId>,
    /// The function's own parameters.
    params: &'a [HirParam],
    /// Those called with an argument that failed its sharing check.
    confined: HashSet<LocalId>,
    bag: &'a mut DiagnosticBag,
}

/// An intrinsic that hands elements to a callback can give its enclosing
/// function (or closure) a sharing obligation for the whole container.
/// Trust this at entry only when its callers check the actual argument,
/// preserving stronger evidence about writes inside the body.
fn admit_checked_parameters(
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
        {
            values
                .entry(param.local_id)
                .or_insert(ValueShareProof::ProvenShareable);
        }
    }
}

/// Returns the callbacks that another round has to confine to one task.
fn check_fn_closures(
    ctx: &SemaContext,
    factories: &BTreeMap<DefId, ValueShareProof>,
    func: &mut HirFunction,
    bag: &mut DiagnosticBag,
) -> HashSet<LocalId> {
    let Some(mut body) = func.body.take() else {
        return HashSet::new();
    };
    let where_env = WhereEnv::for_function(ctx, func);

    let mut value_share = factories::possible_writes(ctx, func, &where_env, &body, factories);
    let mut reducer_params = HashSet::new();
    if let Some(summaries) = ctx.callback_summaries.get(&func.def_id) {
        admit_checked_parameters(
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
        if loc.is_param {
            if is_ty_send(ctx, &loc.ty, &where_env) {
                value_share
                    .entry(loc.id)
                    .or_insert(ValueShareProof::ProvenShareable);
            } else if matches!(loc.ty, Ty::Fn { .. } | Ty::Struct { .. }) {
                // Parameter whose caller is checked via `required_sharing` summary!
                value_share
                    .entry(loc.id)
                    .or_insert(ValueShareProof::ProvenShareable);
            }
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
        consuming_closure_group: HashMap::new(),
        consuming_group_invoked: HashMap::new(),
        consuming_group_desc: HashMap::new(),
        next_group: 1,
        scope_locals,
        par_let_locals,
        params: &func.params,
        confined: HashSet::new(),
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
        enforcer.bag.emit(param.error(param.span()));
    }
    let confined = enforcer.confined;
    func.body = Some(body);
    confined
}

impl<'a> ClosureEnforcer<'a> {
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
        let errors = self.bag.len();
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
            let (proof, group) = self.check_expr(
                arg,
                summary.is_none_or(|s| s.escapes),
                arg_crosses,
                limit,
                in_loop,
            );
            if let Some(id) = group {
                self.check_consuming_argument(id, arg, limit, in_loop);
            }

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
            && self.bag.has_code_since(errors, "E0421")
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
            self.bag.emit(
                Diagnostic::error("cannot prove the reduction result is shareable on the next iteration")
                    .with_code("E0421")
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
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot pass non-shareable value across task boundary: {reason}"
                        ))
                        .with_code("E0421")
                        .with_primary_label(arg.span, "requires a shareable closure environment")
                        .with_secondary_label(*span, "unsafe capture originates here"),
                    );
                }
                ValueShareProof::Unknown if !is_ty_send(self.ctx, &arg.ty, &self.where_env) => {
                    self.bag.emit(
                        Diagnostic::error(
                            "cannot share value with unknown closure environment across tasks",
                        )
                        .with_code("E0421")
                        .with_primary_label(arg.span, "environment cannot be proven shareable"),
                    );
                }
                // The parameter's own use has already been reported.
                ValueShareProof::Unknown
                | ValueShareProof::HiddenByTrait(_)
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
        let (proof, _) = self.check_operand(receiver, ctx_crosses_task || shares, in_loop);
        if shares {
            self.check_shared_argument(receiver, &proof);
        }
        proof
    }

    fn check_consuming_argument(
        &mut self,
        group: usize,
        arg: &HirExpr,
        limit: MaxInvocations,
        in_loop: bool,
    ) {
        if limit == MaxInvocations::Many
            || (in_loop && !matches!(arg.kind, HirExprKind::Closure { .. }))
        {
            let name = self
                .consuming_group_desc
                .get(&group)
                .map_or("capture", String::as_str);
            let message = format!(
                "cannot pass consuming closure (for `{name}`) to a callee that may invoke it more than once"
            );
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code("E0424")
                    .with_primary_label(arg.span, "callee may invoke this callback repeatedly"),
            );
        } else if let Some(&first) = self.consuming_group_invoked.get(&group) {
            self.bag.emit(
                Diagnostic::error("consuming closure was already invoked")
                    .with_code("E0424")
                    .with_primary_label(arg.span, "already consumed")
                    .with_secondary_label(first, "first invoked here"),
            );
        } else {
            self.consuming_group_invoked.insert(group, arg.span);
        }
    }

    fn check_block(
        &mut self,
        blk: &mut HirBlock,
        in_cross_task: bool,
        in_loop: bool,
    ) -> ValueShareProof {
        for stmt in &mut blk.stmts {
            self.check_stmt(stmt, in_cross_task, in_loop);
        }
        if let Some(tail) = &mut blk.tail_expr {
            let (proof, _) =
                self.check_expr(tail, true, in_cross_task, MaxInvocations::Many, in_loop);
            if matches!(proof, ValueShareProof::ProvenShareable) {
                return proof;
            }
        }
        self.result_share_proof(&blk.ty)
    }

    fn bind_value(
        &mut self,
        local: LocalId,
        proof: ValueShareProof,
        consuming_group: Option<usize>,
    ) {
        self.value_share
            .entry(local)
            .and_modify(|writes| *writes = proof.join(writes))
            .or_insert(proof);
        if let Some(group) = consuming_group {
            self.consuming_closure_group.insert(local, group);
        }
    }

    fn check_stmt(&mut self, stmt: &mut HirStmt, in_cross_task: bool, in_loop: bool) {
        match &mut stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(e) = init {
                    let (proof, consuming_grp) = self.check_expr(
                        e,
                        false,
                        in_cross_task,
                        MaxInvocations::ZeroOrOne,
                        in_loop,
                    );
                    if let HirPatternKind::Binding(loc) = pattern.kind {
                        self.bind_value(loc, proof, consuming_grp);
                    }
                }
            }
            HirStmtKind::ParLet { init, .. } => {
                // `par let` initializer runs on a child task!
                let _ = self.check_expr(init, true, true, MaxInvocations::ZeroOrOne, in_loop);
            }
            HirStmtKind::Assign { target, value, .. } => {
                let (_, consuming_grp) = self.check_expr(
                    value,
                    false,
                    in_cross_task,
                    MaxInvocations::ZeroOrOne,
                    in_loop,
                );
                match target {
                    HirAssignTarget::Local(loc) => {
                        if let Some(g) = consuming_grp {
                            self.consuming_closure_group.insert(*loc, g);
                        }
                    }
                    HirAssignTarget::Field { receiver, .. } => {
                        let _ = self.check_operand(receiver, in_cross_task, in_loop);
                    }
                    HirAssignTarget::Index {
                        receiver, index, ..
                    } => {
                        let _ = self.check_operand(receiver, in_cross_task, in_loop);
                        let _ = self.check_operand(index, in_cross_task, in_loop);
                    }
                    _ => {}
                }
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

    /// A value that stays in this frame. It can be read or called repeatedly.
    fn check_operand(
        &mut self,
        expr: &mut HirExpr,
        crosses_task: bool,
        in_loop: bool,
    ) -> (ValueShareProof, Option<usize>) {
        self.check_expr(expr, false, crosses_task, MaxInvocations::Many, in_loop)
    }

    fn check_cond(&mut self, cond: &mut HirCondition, in_cross_task: bool, in_loop: bool) {
        match cond {
            HirCondition::Let { local, value } => {
                // Unwrapping preserves the payload's environment. This also
                // covers the implicit binding in an optional member access.
                let (proof, group) = self.check_operand(value, in_cross_task, in_loop);
                self.bind_value(*local, proof, group);
            }
            HirCondition::Expr(e) | HirCondition::Case { value: e, .. } => {
                let _ = self.check_operand(e, in_cross_task, in_loop);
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
        let (proof, group) = self.check_expr(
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
        if let Some(group) = group {
            self.check_consuming_argument(group, inner, MaxInvocations::Many, in_loop);
        }
        if let HirExprKind::Move { .. } = inner.kind {
            // A transfer to one task says nothing about calls from several.
            self.bag.emit(
                Diagnostic::error("cannot make a transferred closure sendable")
                    .with_code("E0421")
                    .with_primary_label(inner.span, "its captures may be usable on one task only")
                    .with_help("write the closure where the `& Send` type is expected"),
            );
        } else {
            self.check_shared_argument(inner, &proof);
        }
    }

    /// Checks `expr` under the expected context `(escapes, crosses_task, max_invocations)`
    /// and returns `(ValueShareProof, Option<consuming_group_id>)`.
    fn check_expr(
        &mut self,
        expr: &mut HirExpr,
        ctx_escapes: bool,
        ctx_crosses_task: bool,
        ctx_max_inv: MaxInvocations,
        in_loop: bool,
    ) -> (ValueShareProof, Option<usize>) {
        let span = expr.span;
        let sendable = expr.ty.function_is_send() == Some(true);
        match &mut expr.kind {
            HirExprKind::ConvertFunction(inner) => {
                self.check_conversion(inner, sendable, ctx_crosses_task, in_loop);
                (ValueShareProof::ProvenShareable, None)
            }
            HirExprKind::Move { local, .. } => {
                // The ownership pass verifies exclusive control and destination
                // safety. A transfer does not establish a sharing proof.
                (
                    ValueShareProof::Unknown,
                    self.consuming_closure_group.get(local).copied(),
                )
            }
            HirExprKind::Local(loc) => {
                if ctx_crosses_task {
                    if self.scope_locals.contains(loc) {
                        self.bag.emit(child_scope_error(span));
                    } else if let Some(proof) = self.value_share.get(loc).cloned() {
                        match proof {
                            ValueShareProof::ProvenShareable => {}
                            ValueShareProof::HiddenByTrait(param) => {
                                self.bag.emit(param.error(span));
                            }
                            ValueShareProof::UnsafeToShare { reason, span: orig } => {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "cannot share `{}` across tasks: {reason}",
                                        self.locals[loc.index()].name
                                    ))
                                    .with_code("E0421")
                                    .with_primary_label(span, "shared across task boundary here")
                                    .with_secondary_label(orig, "unsafe capture originates here"),
                                );
                            }
                            ValueShareProof::Unknown => {
                                if !is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                                    let name = &self.locals[loc.index()].name;
                                    let reason = sharing_failure(self.ctx, &expr.ty);
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "cannot share `{name}` across tasks: {reason}"
                                        ))
                                        .with_code("E0421")
                                        .with_primary_label(
                                            span,
                                            "shared across a task boundary here",
                                        )
                                        .with_hint(hints::sharing(&reason)),
                                    );
                                }
                            }
                        }
                    } else if !is_ty_send(self.ctx, &expr.ty, &self.where_env)
                        && !expr.ty.is_scope()
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot share task-local `{}` (`{}`) across tasks",
                                self.locals[loc.index()].name,
                                self.ctx.display_ty(&expr.ty)
                            ))
                            .with_code("E0421")
                            .with_primary_label(span, "the parent still has access to this value")
                            .with_help(
                                "use `move` on the whole local name to hand it to one child",
                            ),
                        );
                    }
                }
                let proof = self
                    .value_share
                    .get(loc)
                    .cloned()
                    .unwrap_or_else(|| self.result_share_proof(&expr.ty));
                let cgrp = self.consuming_closure_group.get(loc).copied();
                (proof, cgrp)
            }
            HirExprKind::Closure {
                id,
                params,
                captures,
                body,
                escapes,
                crosses_task,
                forced_par_joins,
                ..
            } => {
                *escapes = ctx_escapes;
                *crosses_task = ctx_crosses_task;
                forced_par_joins.clear();
                if let Some(summaries) = self.calls.literal(*id) {
                    admit_checked_parameters(
                        &mut self.value_share,
                        &mut self.reducer_params,
                        params,
                        summaries,
                    );
                }

                // Track `Scope` param inside `withScope { scope in ... }`!
                for p in params.iter() {
                    if p.ty.is_scope() {
                        self.scope_locals.insert(p.local_id);
                    }
                }

                // Check inner body of closure on its own task (fresh allocations inside
                // the closure belong to that task; only captured outer locals cross the boundary!).
                self.check_block(body, false, in_loop);
                self.capture_errors = self.bag.len();

                // Analyze every capture on this closure!
                let mut share_proof = ValueShareProof::ProvenShareable;
                let mut consumes_outer: Option<(String, Span)> = None;

                // Inference records moves on every enclosing capture frame,
                // including moves inside condition guards and nested calls.
                for cap in captures.iter_mut() {
                    if cap.is_consumed {
                        consumes_outer = Some((cap.name.clone(), cap.span));
                        if ctx_max_inv == MaxInvocations::ZeroOrOne
                            && !cap.is_mutated
                            && !cap.ty.is_scope()
                        {
                            cap.mode = CaptureMode::ConsumingSend;
                            share_proof = ValueShareProof::consumed_capture(cap);
                            continue;
                        }
                    }

                    // 1. Pending `par let` capture: force join before scope escape or cross-task handoff!
                    if self.par_let_locals.contains(&cap.local) {
                        cap.mode = CaptureMode::LazyParLetJoin {
                            par_local: cap.local,
                        };
                        if ctx_escapes || ctx_crosses_task {
                            forced_par_joins.push(cap.local);
                        }
                    }

                    // Report the scope rule once, before generic Send checks.
                    if cap.ty.is_scope() && ctx_crosses_task {
                        self.bag.emit(child_scope_error(cap.span));
                        share_proof =
                            share_proof.join(&ValueShareProof::task_local_capture(self.ctx, cap));
                        continue;
                    }
                    if cap.ty.is_scope() && ctx_escapes {
                        self.bag.emit(
                            Diagnostic::error("`Scope` cannot be captured by an escaping closure")
                                .with_code("E0420")
                                .with_primary_label(cap.span, "cannot capture parent `Scope` here"),
                        );
                    }

                    let is_var_local = self.locals.get(cap.local.index()).is_some_and(|l| l.is_var);
                    if ctx_crosses_task {
                        if cap.is_mutated {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot write to captured `var {}` from a closure that runs on another task",
                                    cap.name
                                ))
                                .with_code("E0422")
                                .with_primary_label(
                                    cap.span,
                                    format!("mutation of `{}` is forbidden across task boundaries", cap.name),
                                )
                                .with_help("return values from parallel work or use an `Atomic` / `Mutex` / `Service`"),
                            );
                        } else if is_var_local {
                            // Direct read of shareable `var` snapshots at admission (`guide/src/functions-and-closures.md#closures`)!
                            cap.mode = CaptureMode::ByValueSnapshot;
                            if !is_ty_send(self.ctx, &cap.ty, &self.where_env) {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "cannot capture non-`Send` variable `{}` (`{}`) across tasks",
                                        cap.name,
                                        self.ctx.display_ty(&cap.ty)
                                    ))
                                    .with_code("E0423")
                                    .with_primary_label(cap.span, "not safe to share across tasks"),
                                );
                            }
                        }
                    } else if cap.is_mutated || is_var_local {
                        // A same-task reader observes writes by its creator
                        // and by sibling closures, even when it never writes.
                        cap.mode = CaptureMode::SharedMutableBox;
                        if ctx_escapes {
                            self.locals[cap.local.index()].needs_mutable_box = true;
                        }
                    }
                    if cap.is_mutated || (is_var_local && !ctx_crosses_task) {
                        share_proof = ValueShareProof::mutable_capture(cap);
                    }

                    // An immutable callback carries its environment proof into
                    // a wrapper just as it does when passed to spawn directly.
                    // The function type alone can never establish this.
                    let captured = self.value_share.get(&cap.local);
                    if !is_var_local
                        && matches!(cap.ty, Ty::Fn { .. })
                        && matches!(captured, Some(ValueShareProof::ProvenShareable))
                    {
                        continue;
                    }
                    if let Some(p) = captured
                        && !matches!(p, ValueShareProof::ProvenShareable)
                    {
                        if ctx_crosses_task && let ValueShareProof::HiddenByTrait(param) = p {
                            self.bag.emit(param.error(cap.span));
                        } else if ctx_crosses_task {
                            let (detail, label) = match (&cap.ty, p) {
                                (Ty::Class { .. }, _)
                                    if !is_ty_send(self.ctx, &cap.ty, &self.where_env) =>
                                {
                                    (
                                        format!(
                                            "task-local class `{}` does not conform to `Send`",
                                            self.ctx.display_ty(&cap.ty)
                                        ),
                                        "capture a shareable value instead of this class instance",
                                    )
                                }
                                (_, ValueShareProof::UnsafeToShare { reason, .. }) => (
                                    reason.clone(),
                                    "pre-existing non-shareable closure cannot cross tasks",
                                ),
                                _ => (
                                    format!("`{}` has an unproven closure environment", cap.name),
                                    "pre-existing non-shareable closure cannot cross tasks",
                                ),
                            };
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot share `{}` across tasks: {detail}",
                                    cap.name
                                ))
                                .with_code("E0421")
                                .with_primary_label(cap.span, label),
                            );
                        }
                        share_proof = share_proof.join(p);
                    } else if !is_ty_send(self.ctx, &cap.ty, &self.where_env) {
                        if cap.is_consumed && ctx_max_inv == MaxInvocations::ZeroOrOne && !in_loop {
                            cap.mode = CaptureMode::ConsumingSend;
                        } else if ctx_crosses_task {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot share task-local `{}` (`{}`) across tasks",
                                    cap.name,
                                    self.ctx.display_ty(&cap.ty)
                                ))
                                .with_code("E0423")
                                .with_primary_label(
                                    cap.span,
                                    "task-local class/value cannot be shared across tasks",
                                ),
                            );
                        }
                        share_proof = ValueShareProof::task_local_capture(self.ctx, cap);
                    }
                }

                // A closure that consumes a capture can only be called once.
                let mut cgrp = None;
                if let Some((cname, cspan)) = consumes_outer {
                    if ctx_max_inv == MaxInvocations::Many {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "closure moves captured `{cname}`, but may be invoked more than once"
                            ))
                            .with_code("E0424")
                            .with_primary_label(span, "closure may run multiple times")
                            .with_secondary_label(cspan, format!("consumes captured `{cname}` here"))
                            .with_help("allocate a fresh value inside the closure or pass to a helper proven to invoke it at most once"),
                        );
                    }
                    let gid = self.next_group;
                    self.next_group += 1;
                    self.consuming_group_desc.insert(gid, cname);
                    cgrp = Some(gid);
                }

                (share_proof, cgrp)
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
            } => {
                // Indirect call on a consuming closure variable (`run(); again();` -> REJECT second call!)
                if let Some(c) = callee {
                    let (_, cgrp) = self.check_expr(
                        c,
                        false,
                        ctx_crosses_task,
                        MaxInvocations::ZeroOrOne,
                        in_loop,
                    );
                    if let Some(gid) = cgrp {
                        let name = self
                            .consuming_group_desc
                            .get(&gid)
                            .map_or("capture", String::as_str);
                        if let Some(&first) = self.consuming_group_invoked.get(&gid) {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot invoke closure again after it already consumed captured `{name}`"
                                ))
                                .with_code("E0424")
                                .with_primary_label(span, "second invocation of single-use consuming closure")
                                .with_secondary_label(first, "first invoked here"),
                            );
                        } else if in_loop {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot invoke single-use consuming closure (for `{name}`) inside a loop"
                                ))
                                .with_code("E0424")
                                .with_primary_label(span, "loop may invoke closure more than once"),
                            );
                        } else {
                            self.consuming_group_invoked.insert(gid, span);
                        }
                    }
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

                let ret_proof = match target {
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
                };
                (ret_proof, None)
            }
            HirExprKind::ArrayLit(elems) | HirExprKind::Tuple(elems) => {
                let mut proof = ValueShareProof::ProvenShareable;
                for e in elems {
                    let (p, _) = self.check_expr(
                        e,
                        ctx_escapes,
                        ctx_crosses_task,
                        MaxInvocations::Many,
                        in_loop,
                    );
                    proof = proof.join(&p);
                }
                (proof, None)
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
                    let (other, _) =
                        self.check_expr(eb, ctx_escapes, ctx_crosses_task, ctx_max_inv, in_loop);
                    // Only an unconditional proof survives a branch. In a
                    // chain the absent branch is nil and carries no captures.
                    if matches!(present.join(&other), ValueShareProof::ProvenShareable) {
                        return (ValueShareProof::ProvenShareable, None);
                    }
                }
                (self.result_share_proof(&expr.ty), None)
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
                (self.result_share_proof(&expr.ty), None)
            }
            HirExprKind::Block(b) => (self.check_block(b, ctx_crosses_task, in_loop), None),
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                self.check_operand(receiver, ctx_crosses_task, in_loop);
                let proof = self
                    .factories
                    .get(prop_def)
                    .filter(|_| !sendable)
                    .cloned()
                    .unwrap_or_else(|| self.result_share_proof(&expr.ty));
                (proof, None)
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
                    (ValueShareProof::ProvenShareable, None)
                } else {
                    source
                }
            }
            HirExprKind::Unary {
                operand: receiver, ..
            }
            | HirExprKind::Propagate(receiver)
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Expect { expr: receiver, .. }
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
                let (left, _) = self.check_operand(lhs, ctx_crosses_task, in_loop);
                let (right, _) = self.check_operand(rhs, ctx_crosses_task, in_loop);
                // Coalescing and concatenation can return data from either
                // operand. Scalar comparisons have no captured environment.
                let proof = if is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                    ValueShareProof::ProvenShareable
                } else {
                    left.join(&right)
                };
                (proof, None)
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let (p, _) = self.check_operand(receiver, ctx_crosses_task, in_loop);
                let _ = self.check_operand(index, ctx_crosses_task, in_loop);
                (p, None)
            }
            HirExprKind::FuncRef { receiver, .. } => {
                if let Some(r) = receiver {
                    let (p, _) = self.check_expr(
                        r,
                        ctx_escapes,
                        ctx_crosses_task,
                        MaxInvocations::Many,
                        in_loop,
                    );
                    (p, None)
                } else {
                    (ValueShareProof::ProvenShareable, None)
                }
            }
            HirExprKind::DictLit(pairs) => {
                let mut proof = ValueShareProof::ProvenShareable;
                for (key, value) in pairs {
                    for item in [key, value] {
                        proof = proof.join(
                            &self
                                .check_expr(
                                    item,
                                    true,
                                    ctx_crosses_task,
                                    MaxInvocations::Many,
                                    in_loop,
                                )
                                .0,
                        );
                    }
                }
                (proof, None)
            }
            HirExprKind::InterpolatedString(parts) => {
                for part in parts {
                    for e in part.expressions_mut() {
                        self.check_operand(e, ctx_crosses_task, in_loop);
                    }
                }
                (ValueShareProof::ProvenShareable, None)
            }
            _ => (ValueShareProof::ProvenShareable, None),
        }
    }
}
