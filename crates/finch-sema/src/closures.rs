//! Interprocedural fixed-point callback summary inference, closure capture analysis,
//! stored-closure value-level sharing proofs, consuming (`sending`) capture invocation
//! bounds, pending `par let` capture resolution, and `Scope` non-escape verification
//! (`guide/src/functions-and-closures.md#closures`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, CaptureMode, HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind,
    HirFunction, HirModule, HirPatternKind, HirStmt, HirStmtKind, MaxInvocations, ParamSummary,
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
    /// Opaque / unknown origin (e.g. return value of an unanalyzed call) -> usable locally, rejected for sharing!
    Unknown,
}

impl ValueShareProof {
    fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::ProvenShareable, Self::ProvenShareable) => Self::ProvenShareable,
            (u @ Self::UnsafeToShare { .. }, _) | (_, u @ Self::UnsafeToShare { .. }) => u.clone(),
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
    // Pass 1: Initialize `callback_summaries` for all user functions/methods.
    for hmod in hir_modules.values() {
        for f in &hmod.functions {
            ctx.callback_summaries
                .entry(f.def_id)
                .or_insert_with(|| init_param_summaries(f.params.len()));
        }
        for imp in &hmod.impls {
            for m in &imp.methods {
                ctx.callback_summaries
                    .entry(m.def_id)
                    .or_insert_with(|| init_param_summaries(m.params.len()));
            }
        }
        for tr in &hmod.traits {
            for m in &tr.methods {
                ctx.callback_summaries
                    .entry(m.def_id)
                    .or_insert_with(|| init_param_summaries(m.params.len()));
            }
        }
    }

    // Pass 2: Fixed-point iteration computing per-parameter `ParamSummary`
    // (`escapes`, `crosses_task`, `max_invocations`, `forwards_scoped_exit_arg`,
    //  `requires_shareable_arg`, `retains_env_in_return`).
    for _iter in 0..32 {
        let mut changed = false;
        let snapshot = ctx.callback_summaries.clone();
        for hmod in hir_modules.values() {
            for f in &hmod.functions {
                changed |= infer_fn_param_summaries(ctx, f, &snapshot);
            }
            for imp in &hmod.impls {
                for m in &imp.methods {
                    changed |= infer_fn_param_summaries(ctx, m, &snapshot);
                }
            }
            for tr in &hmod.traits {
                for m in &tr.methods {
                    changed |= infer_fn_param_summaries(ctx, m, &snapshot);
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Pass 3: Enforce closure capture rules, stored-closure value sharing proofs,
    // consuming-capture `<= 1` invocation checks, pending `par let` capture joins,
    // and `Scope` non-escape on every function body (also mutating HIR capture annotations!).
    let summaries = ctx.callback_summaries.clone();
    for hmod in hir_modules.values_mut() {
        for f in &mut hmod.functions {
            check_fn_closures(ctx, &summaries, f, bag);
        }
        for imp in &mut hmod.impls {
            for m in &mut imp.methods {
                check_fn_closures(ctx, &summaries, m, bag);
            }
        }
        for tr in &mut hmod.traits {
            for m in &mut tr.methods {
                check_fn_closures(ctx, &summaries, m, bag);
            }
        }
    }
}

/// Aligns call-site HIR arguments (which omit skipped default parameters) to
/// `callback_summaries` indexed by declared parameter position.
fn align_arg_param_indices(
    ctx: &SemaContext,
    callee_def: Option<DefId>,
    args: &[HirExpr],
    num_sums: usize,
) -> Vec<usize> {
    if args.len() == num_sums {
        return (0..args.len()).collect();
    }
    let Some(sig) = callee_def.and_then(|d| ctx.funcs.get(&d)) else {
        return (0..args.len()).collect();
    };
    if sig.params.len() != num_sums || args.len() > num_sums {
        return (0..args.len()).collect();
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
    if rec(&sig.params, &is_default, args, 0, 0, &mut out) {
        out
    } else {
        (0..args.len()).collect()
    }
}

fn init_param_summaries(n: usize) -> Vec<ParamSummary> {
    (0..n)
        .map(|_| ParamSummary {
            escapes: false,
            crosses_task: false,
            max_invocations: MaxInvocations::Zero,
            forwards_scoped_exit_arg: false,
            requires_shareable_arg: false,
            retains_env_in_return: false,
            trace: Vec::new(),
        })
        .collect()
}

/// Computes one iteration of parameter summaries for `func` from its HIR body.
fn infer_fn_param_summaries(
    ctx: &mut SemaContext,
    func: &HirFunction,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
) -> bool {
    let Some(body) = &func.body else {
        return false;
    };
    if func.params.is_empty() {
        return false;
    }

    let mut param_map: HashMap<LocalId, usize> = HashMap::new();
    for (idx, p) in func.params.iter().enumerate() {
        param_map.insert(p.local_id, idx);
    }

    let mut computed = init_param_summaries(func.params.len());
    // Track local aliases of parameters (`let alias = work`, `Job(run: work)`).
    let mut local_origins: HashMap<LocalId, HashSet<usize>> = HashMap::new();
    for (idx, p) in func.params.iter().enumerate() {
        let mut s = HashSet::new();
        s.insert(idx);
        local_origins.insert(p.local_id, s);
    }

    let mut inv_counts: Vec<MaxInvocations> = vec![MaxInvocations::Zero; func.params.len()];
    walk_block_summary(
        ctx,
        func,
        body,
        summaries,
        &mut local_origins,
        &mut computed,
        &mut inv_counts,
        false,
        false,
    );

    for (i, c) in computed.iter_mut().enumerate() {
        c.max_invocations = inv_counts[i];
    }

    let prev = ctx
        .callback_summaries
        .entry(func.def_id)
        .or_insert_with(|| init_param_summaries(func.params.len()));
    let mut changed = false;
    for (old, new) in prev.iter_mut().zip(computed) {
        if new.escapes && !old.escapes {
            old.escapes = true;
            changed = true;
        }
        if new.crosses_task && !old.crosses_task {
            old.crosses_task = true;
            changed = true;
        }
        if new.forwards_scoped_exit_arg && !old.forwards_scoped_exit_arg {
            old.forwards_scoped_exit_arg = true;
            changed = true;
        }
        if new.requires_shareable_arg && !old.requires_shareable_arg {
            old.requires_shareable_arg = true;
            changed = true;
        }
        if new.retains_env_in_return && !old.retains_env_in_return {
            old.retains_env_in_return = true;
            changed = true;
        }
        let merged_inv = match (old.max_invocations, new.max_invocations) {
            (MaxInvocations::Many, _) | (_, MaxInvocations::Many) => MaxInvocations::Many,
            (MaxInvocations::ZeroOrOne, _) | (_, MaxInvocations::ZeroOrOne) => {
                MaxInvocations::ZeroOrOne
            }
            (MaxInvocations::Zero, MaxInvocations::Zero) => MaxInvocations::Zero,
        };
        if merged_inv != old.max_invocations {
            old.max_invocations = merged_inv;
            changed = true;
        }
        for t in new.trace {
            if !old.trace.contains(&t) {
                old.trace.push(t);
                changed = true;
            }
        }
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn walk_block_summary(
    ctx: &SemaContext,
    func: &HirFunction,
    blk: &HirBlock,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
    origins: &mut HashMap<LocalId, HashSet<usize>>,
    computed: &mut [ParamSummary],
    inv_counts: &mut [MaxInvocations],
    in_loop: bool,
    in_cross_task: bool,
) {
    for stmt in &blk.stmts {
        walk_stmt_summary(
            ctx,
            func,
            stmt,
            summaries,
            origins,
            computed,
            inv_counts,
            in_loop,
            in_cross_task,
        );
    }
    if let Some(tail) = &blk.tail_expr {
        let ret_origins = walk_expr_summary(
            ctx,
            func,
            tail,
            summaries,
            origins,
            computed,
            inv_counts,
            in_loop,
            in_cross_task,
        );
        // Implicit return retains parameter environments!
        for p_idx in ret_origins {
            computed[p_idx].escapes = true;
            computed[p_idx].retains_env_in_return = true;
            computed[p_idx]
                .trace
                .push(format!("returned from `{}`", func.name));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_stmt_summary(
    ctx: &SemaContext,
    func: &HirFunction,
    stmt: &HirStmt,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
    origins: &mut HashMap<LocalId, HashSet<usize>>,
    computed: &mut [ParamSummary],
    inv_counts: &mut [MaxInvocations],
    in_loop: bool,
    in_cross_task: bool,
) {
    match &stmt.kind {
        HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
            let rhs = init
                .as_ref()
                .map(|e| {
                    walk_expr_summary(
                        ctx,
                        func,
                        e,
                        summaries,
                        origins,
                        computed,
                        inv_counts,
                        in_loop,
                        in_cross_task,
                    )
                })
                .unwrap_or_default();
            if let HirPatternKind::Binding(loc) = pattern.kind
                && !rhs.is_empty()
            {
                origins.entry(loc).or_default().extend(rhs);
            }
        }
        HirStmtKind::ParLet { init, .. } => {
            // Anything referenced in a `par let` initializer crosses a task boundary!
            let used = walk_expr_summary(
                ctx, func, init, summaries, origins, computed, inv_counts, in_loop, true,
            );
            for p_idx in used {
                computed[p_idx].crosses_task = true;
                computed[p_idx].requires_shareable_arg = true;
                computed[p_idx]
                    .trace
                    .push(format!("crossed `par let` boundary in `{}`", func.name));
            }
        }
        HirStmtKind::Assign { target, value, .. } => {
            let rhs = walk_expr_summary(
                ctx,
                func,
                value,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            match target {
                HirAssignTarget::Local(loc) => {
                    origins.entry(*loc).or_default().extend(rhs);
                }
                HirAssignTarget::Field { receiver, .. } => {
                    let _ = walk_expr_summary(
                        ctx,
                        func,
                        receiver,
                        summaries,
                        origins,
                        computed,
                        inv_counts,
                        in_loop,
                        in_cross_task,
                    );
                    // Storing a callback parameter into a class/struct field makes it escape!
                    for p_idx in rhs {
                        computed[p_idx].escapes = true;
                        computed[p_idx]
                            .trace
                            .push(format!("stored in field inside `{}`", func.name));
                    }
                }
                _ => {}
            }
        }
        HirStmtKind::Return(Some(e)) => {
            let ret_origins = walk_expr_summary(
                ctx,
                func,
                e,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            for p_idx in ret_origins {
                computed[p_idx].escapes = true;
                computed[p_idx].retains_env_in_return = true;
                computed[p_idx]
                    .trace
                    .push(format!("returned from `{}`", func.name));
            }
        }
        HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                walk_cond_summary(
                    ctx,
                    func,
                    c,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    in_loop,
                    in_cross_task,
                );
            }
            let mut else_inv = vec![MaxInvocations::Zero; inv_counts.len()];
            walk_block_summary(
                ctx,
                func,
                else_body,
                summaries,
                origins,
                computed,
                &mut else_inv,
                in_loop,
                in_cross_task,
            );
            for (i, ei) in else_inv.into_iter().enumerate() {
                inv_counts[i] = inv_counts[i].seq(ei);
            }
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                walk_cond_summary(
                    ctx,
                    func,
                    c,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    true,
                    in_cross_task,
                );
            }
            walk_block_summary(
                ctx,
                func,
                body,
                summaries,
                origins,
                computed,
                inv_counts,
                true,
                in_cross_task,
            );
        }
        HirStmtKind::For { iterable, body, .. } => {
            let _ = walk_expr_summary(
                ctx,
                func,
                iterable,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            walk_block_summary(
                ctx,
                func,
                body,
                summaries,
                origins,
                computed,
                inv_counts,
                true,
                in_cross_task,
            );
        }
        HirStmtKind::Expr(e) => {
            let _ = walk_expr_summary(
                ctx,
                func,
                e,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_cond_summary(
    ctx: &SemaContext,
    func: &HirFunction,
    cond: &HirCondition,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
    origins: &mut HashMap<LocalId, HashSet<usize>>,
    computed: &mut [ParamSummary],
    inv_counts: &mut [MaxInvocations],
    in_loop: bool,
    in_cross_task: bool,
) {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => {
            let _ = walk_expr_summary(
                ctx,
                func,
                e,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_expr_summary(
    ctx: &SemaContext,
    func: &HirFunction,
    expr: &HirExpr,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
    origins: &mut HashMap<LocalId, HashSet<usize>>,
    computed: &mut [ParamSummary],
    inv_counts: &mut [MaxInvocations],
    in_loop: bool,
    in_cross_task: bool,
) -> HashSet<usize> {
    match &expr.kind {
        HirExprKind::Local(loc) => {
            let set = origins.get(loc).cloned().unwrap_or_default();
            if in_cross_task {
                for &p_idx in &set {
                    computed[p_idx].crosses_task = true;
                    computed[p_idx].requires_shareable_arg = true;
                    computed[p_idx]
                        .trace
                        .push(format!("used across task boundary in `{}`", func.name));
                }
            }
            set
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            let mut result_origins = HashSet::new();

            // Indirect call `work(value)` or `job.run()`!
            if let Some(c) = callee {
                let c_origins = walk_expr_summary(
                    ctx,
                    func,
                    c,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    in_loop,
                    in_cross_task,
                );
                let step = if in_loop {
                    MaxInvocations::Many
                } else {
                    MaxInvocations::ZeroOrOne
                };
                for p_idx in c_origins {
                    inv_counts[p_idx] = inv_counts[p_idx].seq(step);
                    if in_cross_task {
                        computed[p_idx].crosses_task = true;
                        computed[p_idx].requires_shareable_arg = true;
                    }
                }
            }

            if let Some(r) = receiver {
                let r_origins = walk_expr_summary(
                    ctx,
                    func,
                    r,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    in_loop,
                    in_cross_task,
                );
                result_origins.extend(r_origins);
            }

            // Look up callee's inferred `ParamSummary` list if direct/trait call!
            let callee_def = match target {
                CallTarget::Direct { def_id, .. }
                | CallTarget::TraitConformance {
                    method_def: def_id, ..
                }
                | CallTarget::GenericTrait {
                    method_def: def_id, ..
                } => Some(*def_id),
                _ => None,
            };
            let callee_sums = callee_def.and_then(|d| summaries.get(&d));
            let callee_name = callee_def
                .map(|d| ctx.def_name(d))
                .unwrap_or_else(|| "<call>".to_string());

            // Check if this is `scoped(_:onExit:)` / `scoped(acquire:_:onExit:)` called directly!
            let is_direct_scoped = callee_def.is_some_and(|d| {
                d == WellKnown::Scoped.def_id() || d == WellKnown::ScopedAcquire.def_id()
            });

            let arg_to_param =
                callee_sums.map(|v| align_arg_param_indices(ctx, callee_def, args, v.len()));
            for (ai, a) in args.iter().enumerate() {
                let pi = arg_to_param
                    .as_ref()
                    .and_then(|m| m.get(ai).copied())
                    .unwrap_or(ai);
                let ps = callee_sums.and_then(|v| v.get(pi));
                let arg_cross = in_cross_task || ps.is_some_and(|s| s.crosses_task);
                let arg_loop =
                    in_loop || ps.is_some_and(|s| s.max_invocations == MaxInvocations::Many);
                let arg_origins = walk_expr_summary(
                    ctx, func, a, summaries, origins, computed, inv_counts, arg_loop, arg_cross,
                );

                // Propagate callee's summary back to caller's forwarded parameter!
                for &p_idx in &arg_origins {
                    if let Some(s) = ps {
                        if s.escapes {
                            computed[p_idx].escapes = true;
                            computed[p_idx].trace.push(format!(
                                "`{}` forwards to `{callee_name}` (escapes)",
                                func.name
                            ));
                        }
                        if s.crosses_task || in_cross_task {
                            computed[p_idx].crosses_task = true;
                            computed[p_idx].requires_shareable_arg = true;
                            computed[p_idx].trace.push(format!(
                                "`{}` forwards to `{callee_name}` (crosses task)",
                                func.name
                            ));
                        }
                        if s.requires_shareable_arg {
                            computed[p_idx].requires_shareable_arg = true;
                        }
                        if (s.forwards_scoped_exit_arg
                            || (is_direct_scoped && ai + 1 == args.len()))
                            && func
                                .params
                                .get(p_idx)
                                .is_some_and(|p| matches!(p.ty, Ty::Fn { .. }))
                        {
                            computed[p_idx].forwards_scoped_exit_arg = true;
                            computed[p_idx].trace.push(format!(
                                "`{}` forwards argument to `onExit:` of `{callee_name}`",
                                func.name
                            ));
                        }
                        if s.retains_env_in_return {
                            result_origins.insert(p_idx);
                        }
                        let step = if in_loop && s.max_invocations != MaxInvocations::Zero {
                            MaxInvocations::Many
                        } else {
                            s.max_invocations
                        };
                        inv_counts[p_idx] = inv_counts[p_idx].seq(step);
                    } else if matches!(
                        target,
                        CallTarget::StructInit { .. }
                            | CallTarget::ClassInit { .. }
                            | CallTarget::StructCopy { .. }
                            | CallTarget::EnumVariant { .. }
                    ) {
                        // Aggregate construction preserves parameter origins into result!
                        result_origins.insert(p_idx);
                    } else if callee_def.is_none() {
                        // Indirect/unknown target: conservatively assume escapes & Many invocations.
                        inv_counts[p_idx] = MaxInvocations::Many;
                    }
                }
            }

            result_origins
        }
        HirExprKind::Closure { captures, body, .. } => {
            // Any parameter captured by a nested closure inherits the nested closure's context!
            let mut cap_param_origins = HashSet::new();
            for cap in captures {
                if let Some(os) = origins.get(&cap.local) {
                    cap_param_origins.extend(os.iter().copied());
                }
            }
            walk_block_summary(
                ctx,
                func,
                body,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            cap_param_origins
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            let out = walk_expr_summary(
                ctx,
                func,
                receiver,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            let _ = walk_expr_summary(
                ctx,
                func,
                index,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            out
        }
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::OptionalChainField { receiver, .. }
        | HirExprKind::Unary {
            operand: receiver, ..
        }
        | HirExprKind::Propagate(receiver)
        | HirExprKind::ForceUnwrap(receiver)
        | HirExprKind::BoxExistential {
            inner: receiver, ..
        } => walk_expr_summary(
            ctx,
            func,
            receiver,
            summaries,
            origins,
            computed,
            inv_counts,
            in_loop,
            in_cross_task,
        ),
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            let mut out = HashSet::new();
            for e in elems {
                out.extend(walk_expr_summary(
                    ctx,
                    func,
                    e,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    in_loop,
                    in_cross_task,
                ));
            }
            out
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            let mut out = walk_expr_summary(
                ctx,
                func,
                lhs,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            out.extend(walk_expr_summary(
                ctx,
                func,
                rhs,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            ));
            out
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                walk_cond_summary(
                    ctx,
                    func,
                    c,
                    summaries,
                    origins,
                    computed,
                    inv_counts,
                    in_loop,
                    in_cross_task,
                );
            }
            // Mutually exclusive branches take branch_max of invocation counts!
            let mut then_inv = vec![MaxInvocations::Zero; inv_counts.len()];
            let mut else_inv = vec![MaxInvocations::Zero; inv_counts.len()];
            walk_block_summary(
                ctx,
                func,
                then_branch,
                summaries,
                origins,
                computed,
                &mut then_inv,
                in_loop,
                in_cross_task,
            );
            if let Some(eb) = else_branch {
                let _ = walk_expr_summary(
                    ctx,
                    func,
                    eb,
                    summaries,
                    origins,
                    computed,
                    &mut else_inv,
                    in_loop,
                    in_cross_task,
                );
            }
            for i in 0..inv_counts.len() {
                let bmax = then_inv[i].branch_max(else_inv[i]);
                inv_counts[i] = inv_counts[i].seq(bmax);
            }
            HashSet::new()
        }
        HirExprKind::Match { subject, arms } => {
            let _ = walk_expr_summary(
                ctx,
                func,
                subject,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            let mut combined = vec![MaxInvocations::Zero; inv_counts.len()];
            for arm in arms {
                let mut arm_inv = vec![MaxInvocations::Zero; inv_counts.len()];
                let _ = walk_expr_summary(
                    ctx,
                    func,
                    &arm.body,
                    summaries,
                    origins,
                    computed,
                    &mut arm_inv,
                    in_loop,
                    in_cross_task,
                );
                for i in 0..inv_counts.len() {
                    combined[i] = combined[i].branch_max(arm_inv[i]);
                }
            }
            for i in 0..inv_counts.len() {
                inv_counts[i] = inv_counts[i].seq(combined[i]);
            }
            HashSet::new()
        }
        HirExprKind::Block(b) => {
            walk_block_summary(
                ctx,
                func,
                b,
                summaries,
                origins,
                computed,
                inv_counts,
                in_loop,
                in_cross_task,
            );
            HashSet::new()
        }
        _ => HashSet::new(),
    }
}

// ============================================================================
// Pass 3: Enforcement & HIR Annotation
// ============================================================================

struct ClosureEnforcer<'a> {
    ctx: &'a SemaContext,
    summaries: &'a HashMap<DefId, Vec<ParamSummary>>,
    where_env: WhereEnv,
    locals: Vec<crate::hir::HirLocal>,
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
    bag: &'a mut DiagnosticBag,
}

fn check_fn_closures(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, Vec<ParamSummary>>,
    func: &mut HirFunction,
    bag: &mut DiagnosticBag,
) {
    let Some(mut body) = func.body.take() else {
        return;
    };
    let where_env = WhereEnv::build(
        ctx,
        &func.generics,
        &func.where_predicates,
        func.span,
        &mut DiagnosticBag::new(),
    );

    let mut value_share = HashMap::new();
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
                value_share.insert(loc.id, ValueShareProof::ProvenShareable);
            } else if matches!(loc.ty, Ty::Fn { .. } | Ty::Struct { .. }) {
                // Parameter whose caller is checked via `requires_shareable_arg` summary!
                value_share.insert(loc.id, ValueShareProof::ProvenShareable);
            }
        }
    }

    let mut enforcer = ClosureEnforcer {
        ctx,
        summaries,
        where_env,
        locals: func.locals.clone(),
        value_share,
        consuming_closure_group: HashMap::new(),
        consuming_group_invoked: HashMap::new(),
        consuming_group_desc: HashMap::new(),
        next_group: 1,
        scope_locals,
        par_let_locals,
        bag,
    };

    enforcer.check_block(&mut body, false, false);
    func.locals = enforcer.locals;
    func.body = Some(body);
}

impl<'a> ClosureEnforcer<'a> {
    fn check_block(&mut self, blk: &mut HirBlock, in_cross_task: bool, in_loop: bool) {
        for stmt in &mut blk.stmts {
            self.check_stmt(stmt, in_cross_task, in_loop);
        }
        if let Some(tail) = &mut blk.tail_expr {
            let (proof, _) =
                self.check_expr(tail, true, in_cross_task, MaxInvocations::Many, in_loop);
            self.check_escape_scope_val(tail);
            let _ = proof;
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
                        self.value_share.insert(loc, proof);
                        if let Some(g) = consuming_grp {
                            self.consuming_closure_group.insert(loc, g);
                        }
                    }
                }
            }
            HirStmtKind::ParLet { init, .. } => {
                // `par let` initializer runs on a child task!
                let _ = self.check_expr(init, true, true, MaxInvocations::ZeroOrOne, in_loop);
            }
            HirStmtKind::Assign { target, value, .. } => {
                let (proof, consuming_grp) = self.check_expr(
                    value,
                    false,
                    in_cross_task,
                    MaxInvocations::ZeroOrOne,
                    in_loop,
                );
                match target {
                    HirAssignTarget::Local(loc) => {
                        self.value_share.insert(*loc, proof);
                        if let Some(g) = consuming_grp {
                            self.consuming_closure_group.insert(*loc, g);
                        }
                    }
                    HirAssignTarget::Field { receiver, .. } => {
                        let _ = self.check_expr(
                            receiver,
                            false,
                            in_cross_task,
                            MaxInvocations::Many,
                            in_loop,
                        );
                        // Storing a `Scope` into a class/struct field is forbidden (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`)!
                        self.check_escape_scope_val(value);
                    }
                    HirAssignTarget::Index {
                        receiver, index, ..
                    } => {
                        let _ = self.check_expr(
                            receiver,
                            false,
                            in_cross_task,
                            MaxInvocations::Many,
                            in_loop,
                        );
                        let _ = self.check_expr(
                            index,
                            false,
                            in_cross_task,
                            MaxInvocations::Many,
                            in_loop,
                        );
                    }
                    _ => {}
                }
            }
            HirStmtKind::Return(Some(e)) => {
                let _ = self.check_expr(e, true, in_cross_task, MaxInvocations::Many, in_loop);
                self.check_escape_scope_val(e);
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
                let _ = self.check_expr(
                    iterable,
                    false,
                    in_cross_task,
                    MaxInvocations::Many,
                    in_loop,
                );
                self.check_block(body, in_cross_task, true);
            }
            HirStmtKind::Expr(e) => {
                let _ = self.check_expr(e, false, in_cross_task, MaxInvocations::Many, in_loop);
            }
        }
    }

    fn check_cond(&mut self, cond: &mut HirCondition, in_cross_task: bool, in_loop: bool) {
        match cond {
            HirCondition::Expr(e)
            | HirCondition::Let { value: e, .. }
            | HirCondition::Case { value: e, .. } => {
                let _ = self.check_expr(e, false, in_cross_task, MaxInvocations::Many, in_loop);
            }
        }
    }

    fn check_escape_scope_val(&mut self, expr: &HirExpr) {
        if expr.ty.is_scope() {
            self.bag.emit(
                Diagnostic::error(
                    "`Scope` cannot escape its enclosing `withScope` or be stored in a field",
                )
                .with_code("E0420")
                .with_primary_label(expr.span, "`Scope` must stay within its supervisor"),
            );
        }
        if let HirExprKind::Closure { captures, .. } = &expr.kind {
            for cap in captures {
                if cap.ty.is_scope() {
                    self.bag.emit(
                        Diagnostic::error("escaping closure cannot capture `Scope`")
                            .with_code("E0420")
                            .with_primary_label(
                                cap.span,
                                "`Scope` cannot outlive its `withScope` block",
                            ),
                    );
                }
            }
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
        match &mut expr.kind {
            HirExprKind::Local(loc) => {
                if ctx_crosses_task {
                    if self.scope_locals.contains(loc) {
                        self.bag.emit(
                            Diagnostic::error("child task cannot capture parent `Scope`")
                                .with_code("E0420")
                                .with_primary_label(
                                    span,
                                    "open a nested `withScope` inside the child instead",
                                ),
                        );
                    }
                    if let Some(proof) = self.value_share.get(loc).cloned() {
                        match proof {
                            ValueShareProof::ProvenShareable => {}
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
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "cannot share `{}` across tasks: closure environment is unknown and cannot be proven shareable",
                                            self.locals[loc.index()].name
                                        ))
                                        .with_code("E0421")
                                        .with_primary_label(span, "sharing requires a proven shareable environment"),
                                    );
                                }
                            }
                        }
                    }
                }
                let proof = self.value_share.get(loc).cloned().unwrap_or_else(|| {
                    if is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                        ValueShareProof::ProvenShareable
                    } else {
                        ValueShareProof::Unknown
                    }
                });
                let cgrp = self.consuming_closure_group.get(loc).copied();
                (proof, cgrp)
            }
            HirExprKind::Closure {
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

                // Track `Scope` param inside `withScope { scope in ... }`!
                for p in params.iter() {
                    if p.ty.is_scope() {
                        self.scope_locals.insert(p.local_id);
                    }
                }

                // Check inner body of closure on its own task (fresh allocations inside
                // the closure belong to that task; only captured outer locals cross the boundary!).
                self.check_block(body, false, in_loop);

                // Analyze every capture on this closure!
                let mut share_proof = ValueShareProof::ProvenShareable;
                let mut consumes_outer: Option<(String, Span)> = None;

                // Also detect if closure body passes a captured outer local to a `sending` parameter!
                let consumed_locals = collect_consumed_outer_locals(self.ctx, body, captures);

                for cap in captures.iter_mut() {
                    if consumed_locals.contains(&cap.local) {
                        cap.is_consumed = true;
                        consumes_outer = Some((cap.name.clone(), cap.span));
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

                    // 2. Scope capture cannot cross tasks or escape!
                    if cap.ty.is_scope() && (ctx_escapes || ctx_crosses_task) {
                        self.bag.emit(
                            Diagnostic::error(
                                "`Scope` cannot be captured by an escaping or child-task closure",
                            )
                            .with_code("E0420")
                            .with_primary_label(cap.span, "cannot capture parent `Scope` here"),
                        );
                    }

                    // 3. Mutable `var` capture!
                    let is_var_local = self.locals.get(cap.local.index()).is_some_and(|l| l.is_var);
                    if cap.is_mutated {
                        if ctx_crosses_task {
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
                        } else {
                            // Same-task mutable capture -> shared task-local box if escaping!
                            cap.mode = CaptureMode::SharedMutableBox;
                            if ctx_escapes {
                                self.locals[cap.local.index()].needs_mutable_box = true;
                            }
                        }
                        share_proof = ValueShareProof::UnsafeToShare {
                            reason: format!("captures mutable `var {}`", cap.name),
                            span: cap.span,
                        };
                    } else if is_var_local {
                        if ctx_crosses_task {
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
                        } else if ctx_escapes {
                            cap.mode = CaptureMode::SharedMutableBox;
                            self.locals[cap.local.index()].needs_mutable_box = true;
                        }
                    }

                    // 4. Capturing a pre-existing closure / stored-closure value across tasks!
                    if let Some(p) = self.value_share.get(&cap.local)
                        && !matches!(p, ValueShareProof::ProvenShareable)
                    {
                        if ctx_crosses_task {
                            let detail = match p {
                                ValueShareProof::UnsafeToShare { reason, .. } => reason.clone(),
                                _ => format!("`{}` has an unproven closure environment", cap.name),
                            };
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot share `{}` across tasks: {detail}",
                                    cap.name
                                ))
                                .with_code("E0421")
                                .with_primary_label(
                                    cap.span,
                                    "pre-existing non-shareable closure cannot cross tasks",
                                ),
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
                        share_proof = ValueShareProof::UnsafeToShare {
                            reason: format!(
                                "captures task-local `{}` (`{}`)",
                                cap.name,
                                self.ctx.display_ty(&cap.ty)
                            ),
                            span: cap.span,
                        };
                    }
                }

                // 5. Consuming (`sending`) capture invocation bound check (`guide/src/isolation-and-sending.md#exclusive-ownership-transfer-with-sending`)!
                let mut cgrp = None;
                if let Some((cname, cspan)) = consumes_outer {
                    if ctx_max_inv == MaxInvocations::Many || in_loop {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "closure gives away captured `{cname}` via `sending`, but may be invoked more than once"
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
                        if let Some(&prev_span) = self.consuming_group_invoked.get(&gid) {
                            let cname = self
                                .consuming_group_desc
                                .get(&gid)
                                .cloned()
                                .unwrap_or_else(|| "capture".to_string());
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot invoke closure again after it already consumed captured `{cname}`"
                                ))
                                .with_code("E0424")
                                .with_primary_label(span, "second invocation of single-use consuming closure")
                                .with_secondary_label(prev_span, "first invoked here"),
                            );
                        } else if in_loop {
                            let cname = self
                                .consuming_group_desc
                                .get(&gid)
                                .cloned()
                                .unwrap_or_else(|| "capture".to_string());
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot invoke single-use consuming closure (for `{cname}`) inside a loop"
                                ))
                                .with_code("E0424")
                                .with_primary_label(span, "loop may invoke closure more than once"),
                            );
                        } else {
                            self.consuming_group_invoked.insert(gid, span);
                        }
                    }
                }

                if let Some(r) = receiver {
                    let _ =
                        self.check_expr(r, false, ctx_crosses_task, MaxInvocations::Many, in_loop);
                }

                let callee_def = match target {
                    CallTarget::Direct { def_id, .. }
                    | CallTarget::TraitConformance {
                        method_def: def_id, ..
                    }
                    | CallTarget::GenericTrait {
                        method_def: def_id, ..
                    } => Some(*def_id),
                    _ => None,
                };
                let callee_sums = callee_def.and_then(|d| self.summaries.get(&d));

                let arg_to_param = callee_sums
                    .map(|v| align_arg_param_indices(self.ctx, callee_def, args, v.len()));
                let mut agg_proof = ValueShareProof::ProvenShareable;
                for (ai, a) in args.iter_mut().enumerate() {
                    let pi = arg_to_param
                        .as_ref()
                        .and_then(|m| m.get(ai).copied())
                        .unwrap_or(ai);
                    let ps = callee_sums.and_then(|v| v.get(pi));
                    let arg_esc = ps.is_some_and(|s| s.escapes);
                    let arg_cross = ctx_crosses_task
                        || ps.is_some_and(|s| s.crosses_task || s.requires_shareable_arg);
                    let arg_max = ps
                        .map(|s| s.max_invocations)
                        .unwrap_or(MaxInvocations::Many);
                    let (ap, acgrp) = self.check_expr(a, arg_esc, arg_cross, arg_max, in_loop);

                    if let Some(gid) = acgrp {
                        if arg_max == MaxInvocations::Many || in_loop {
                            let cname = self
                                .consuming_group_desc
                                .get(&gid)
                                .cloned()
                                .unwrap_or_else(|| "capture".to_string());
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot pass consuming closure (for `{cname}`) to a callee that may invoke it more than once"
                                ))
                                .with_code("E0424")
                                .with_primary_label(a.span, "callee may invoke this callback repeatedly"),
                            );
                        } else if let Some(&prev_span) = self.consuming_group_invoked.get(&gid) {
                            self.bag.emit(
                                Diagnostic::error("consuming closure was already invoked")
                                    .with_code("E0424")
                                    .with_primary_label(a.span, "already consumed")
                                    .with_secondary_label(prev_span, "first invoked here"),
                            );
                        } else {
                            self.consuming_group_invoked.insert(gid, a.span);
                        }
                    }

                    // If callee requires a shareable stored-closure argument (e.g. `pair(counter)`), verify proof!
                    if arg_cross && !matches!(a.kind, HirExprKind::Closure { .. }) {
                        match &ap {
                            ValueShareProof::ProvenShareable => {}
                            ValueShareProof::UnsafeToShare { reason, span: orig } => {
                                if !matches!(a.kind, HirExprKind::Local(_)) {
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "cannot pass non-shareable value across task boundary: {reason}"
                                        ))
                                        .with_code("E0421")
                                        .with_primary_label(a.span, "requires a shareable closure environment")
                                        .with_secondary_label(*orig, "unsafe capture originates here"),
                                    );
                                }
                            }
                            ValueShareProof::Unknown => {
                                if !is_ty_send(self.ctx, &a.ty, &self.where_env)
                                    && !matches!(a.kind, HirExprKind::Local(_))
                                {
                                    self.bag.emit(
                                        Diagnostic::error(
                                            "cannot share value with unknown closure environment across tasks",
                                        )
                                        .with_code("E0421")
                                        .with_primary_label(a.span, "environment cannot be proven shareable"),
                                    );
                                }
                            }
                        }
                    }

                    agg_proof = agg_proof.join(&ap);
                }

                // Determine the sharing proof of the call's return value!
                let ret_proof = match target {
                    CallTarget::StructInit { .. } | CallTarget::StructCopy { .. } => agg_proof,
                    CallTarget::Direct { def_id, .. }
                        if *def_id == WellKnown::ArrayAppendingMethod.def_id() =>
                    {
                        // `arr.appending(elem)` combines receiver's proof and element's proof!
                        let rec_proof = receiver
                            .as_ref()
                            .and_then(|r| match &r.kind {
                                HirExprKind::Local(l) => self.value_share.get(l).cloned(),
                                _ => None,
                            })
                            .unwrap_or(ValueShareProof::ProvenShareable);
                        rec_proof.join(&agg_proof)
                    }
                    _ => {
                        if is_ty_send(self.ctx, &expr.ty, &self.where_env) {
                            ValueShareProof::ProvenShareable
                        } else if let Some(d) = callee_def {
                            // If calling a known closure factory like `makeCounter()` that returns a closure
                            // with a mutable box or task-local capture, mark UnsafeToShare!
                            if callee_returns_unsafe_closure(self.ctx, d) {
                                ValueShareProof::UnsafeToShare {
                                    reason: format!(
                                        "closure returned by `{}` captures mutable or task-local state",
                                        self.ctx.def_name(d)
                                    ),
                                    span,
                                }
                            } else {
                                ValueShareProof::Unknown
                            }
                        } else {
                            ValueShareProof::Unknown
                        }
                    }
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
                let saved_share = self.value_share.clone();
                self.check_block(then_branch, ctx_crosses_task, in_loop);
                let after_then = self.value_share.clone();
                self.value_share = saved_share;
                if let Some(eb) = else_branch {
                    let _ =
                        self.check_expr(eb, ctx_escapes, ctx_crosses_task, ctx_max_inv, in_loop);
                }
                // Merge value-level sharing proofs across branches (`guide/src/functions-and-closures.md#capturing-values-in-closures`)!
                for (loc, p_then) in after_then {
                    let merged = match self.value_share.get(&loc) {
                        Some(p_else) => p_then.join(p_else),
                        None => p_then,
                    };
                    self.value_share.insert(loc, merged);
                }
                (ValueShareProof::Unknown, None)
            }
            HirExprKind::Match { subject, arms } => {
                let _ = self.check_expr(
                    subject,
                    false,
                    ctx_crosses_task,
                    MaxInvocations::Many,
                    in_loop,
                );
                for arm in arms {
                    let _ = self.check_expr(
                        &mut arm.body,
                        ctx_escapes,
                        ctx_crosses_task,
                        ctx_max_inv,
                        in_loop,
                    );
                }
                (ValueShareProof::Unknown, None)
            }
            HirExprKind::Block(b) => {
                self.check_block(b, ctx_crosses_task, in_loop);
                (ValueShareProof::Unknown, None)
            }
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::ComputedPropAccess { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::OptionalChainField { receiver, .. }
            | HirExprKind::Unary {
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
                let _ =
                    self.check_expr(lhs, false, ctx_crosses_task, MaxInvocations::Many, in_loop);
                let _ =
                    self.check_expr(rhs, false, ctx_crosses_task, MaxInvocations::Many, in_loop);
                (ValueShareProof::ProvenShareable, None)
            }
            HirExprKind::Index {
                receiver, index, ..
            } => {
                let (p, _) = self.check_expr(
                    receiver,
                    false,
                    ctx_crosses_task,
                    MaxInvocations::Many,
                    in_loop,
                );
                let _ = self.check_expr(
                    index,
                    false,
                    ctx_crosses_task,
                    MaxInvocations::Many,
                    in_loop,
                );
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
            _ => (ValueShareProof::ProvenShareable, None),
        }
    }
}

/// Checks if a callee function returns a closure (e.g. `makeCounter() -> () -> Int`)
/// whose body captures a `var` or task-local binding.
fn callee_returns_unsafe_closure(ctx: &SemaContext, def_id: DefId) -> bool {
    let Some(sig) = ctx.funcs.get(&def_id) else {
        return false;
    };
    if !matches!(sig.ret_ty, Ty::Fn { .. }) {
        return false;
    }
    let Some(body) = &sig.ast_body else {
        return false;
    };
    // Look for a `var` declaration inside the factory body (like `var count = 0` in `makeCounter`).
    body.stmts
        .iter()
        .any(|s| matches!(s.kind, finch_syntax::ast::StmtKind::Var { .. }))
}

/// Walks a closure's body to find which captured outer locals are passed to a `sending` parameter.
fn collect_consumed_outer_locals(
    ctx: &SemaContext,
    body: &HirBlock,
    captures: &[crate::hir::HirClosureCapture],
) -> HashSet<LocalId> {
    let cap_set: HashSet<LocalId> = captures.iter().map(|c| c.local).collect();
    let mut consumed = HashSet::new();

    fn walk_blk(
        ctx: &SemaContext,
        blk: &HirBlock,
        caps: &HashSet<LocalId>,
        out: &mut HashSet<LocalId>,
    ) {
        for s in &blk.stmts {
            match &s.kind {
                HirStmtKind::Let { init: Some(e), .. }
                | HirStmtKind::Var { init: Some(e), .. }
                | HirStmtKind::ParLet { init: e, .. }
                | HirStmtKind::Return(Some(e))
                | HirStmtKind::Expr(e) => walk_e(ctx, e, caps, out),
                HirStmtKind::Assign { value, .. } => walk_e(ctx, value, caps, out),
                HirStmtKind::Guard { else_body, .. } => walk_blk(ctx, else_body, caps, out),
                HirStmtKind::While { body, .. } | HirStmtKind::For { body, .. } => {
                    walk_blk(ctx, body, caps, out)
                }
                _ => {}
            }
        }
        if let Some(tail) = &blk.tail_expr {
            walk_e(ctx, tail, caps, out);
        }
    }

    fn walk_e(ctx: &SemaContext, e: &HirExpr, caps: &HashSet<LocalId>, out: &mut HashSet<LocalId>) {
        match &e.kind {
            HirExprKind::Call { target, args, .. } => {
                let sending: Vec<bool> = match target {
                    CallTarget::Direct { def_id, .. }
                    | CallTarget::TraitConformance {
                        method_def: def_id, ..
                    }
                    | CallTarget::GenericTrait {
                        method_def: def_id, ..
                    } => ctx
                        .funcs
                        .get(def_id)
                        .map(|f| f.params.iter().map(|p| p.is_sending).collect())
                        .unwrap_or_default(),
                    _ => vec![],
                };
                for (i, a) in args.iter().enumerate() {
                    if sending.get(i).copied().unwrap_or(false)
                        && let HirExprKind::Local(loc) = a.kind
                        && caps.contains(&loc)
                    {
                        out.insert(loc);
                    }
                    walk_e(ctx, a, caps, out);
                }
            }
            HirExprKind::If {
                then_branch,
                else_branch,
                ..
            } => {
                walk_blk(ctx, then_branch, caps, out);
                if let Some(eb) = else_branch {
                    walk_e(ctx, eb, caps, out);
                }
            }
            HirExprKind::Match { subject, arms } => {
                walk_e(ctx, subject, caps, out);
                for arm in arms {
                    walk_e(ctx, &arm.body, caps, out);
                }
            }
            HirExprKind::Block(b) => walk_blk(ctx, b, caps, out),
            _ => {}
        }
    }

    walk_blk(ctx, body, &cap_set, &mut consumed);
    consumed
}
