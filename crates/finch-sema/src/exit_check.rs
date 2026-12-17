//! Transitive `onExit` (`scoped`, including indirect `scoped(_:onExit:)` function values)
//! and `Drop.drop` verifier (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`, `guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
//!
//! Rejects parking, blocking FFI, spawning, error propagation `?`, unbounded loops,
//! recursion, open trait calls, unknown callbacks, unverified FFI, implicit drops of
//! dynamically sized collections holding `Drop` elements, reading pending `par let`
//! bindings, and `self` resurrection inside `Drop.drop()`.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::SemaContext;
use crate::hir::{
    CallTarget, ExitEffectSummary, ExitViolationKind, ExitViolationReason, HirAssignTarget,
    HirBlock, HirCondition, HirExpr, HirExprKind, HirFunction, HirModule, HirPatternKind,
    HirStmtKind,
};
use crate::ids::{DefId, LocalId, ModuleId, WellKnown};
use crate::ty::Ty;

/// Runs fixed-point exit-effect inference across all functions/methods and verifies
/// every `scoped` `onExit:` action (direct, forwarded, and indirect) and every `Drop.drop` hook!
pub fn verify_exit_actions_and_drops(
    ctx: &mut SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // Pass 1: Collect direct call graph and compute local (intra-procedural) exit effects for all user functions.
    let mut call_graph: HashMap<DefId, HashSet<DefId>> = HashMap::new();
    let mut all_user_fns: Vec<DefId> = Vec::new();

    for hmod in hir_modules.values() {
        for f in &hmod.functions {
            all_user_fns.push(f.def_id);
            let (local_sum, callees) = compute_local_exit_effects(ctx, f);
            ctx.exit_summaries.insert(f.def_id, local_sum);
            call_graph.insert(f.def_id, callees);
        }
        for imp in &hmod.impls {
            for m in &imp.methods {
                all_user_fns.push(m.def_id);
                let (local_sum, callees) = compute_local_exit_effects(ctx, m);
                ctx.exit_summaries.insert(m.def_id, local_sum);
                call_graph.insert(m.def_id, callees);
            }
        }
        for tr in &hmod.traits {
            for m in &tr.methods {
                all_user_fns.push(m.def_id);
                let (local_sum, callees) = compute_local_exit_effects(ctx, m);
                ctx.exit_summaries.insert(m.def_id, local_sum);
                call_graph.insert(m.def_id, callees);
            }
        }
    }

    // Pass 2: Mark recursive functions (direct or mutual recursion SCCs) as unbounded_work!
    let recursive = find_recursive_fns(&all_user_fns, &call_graph);
    for rdef in recursive {
        let rname = ctx.def_name(rdef);
        if let Some(sum) = ctx.exit_summaries.get_mut(&rdef) {
            sum.unbounded_work = true;
            sum.reasons.push(ExitViolationReason {
                kind: ExitViolationKind::Recursion,
                detail: format!("function `{rname}` is recursive without a proven bound"),
                call_chain: vec![rname],
            });
        }
    }

    // Pass 3: Fixed-point propagation of exit effects across the call graph!
    for _iter in 0..64 {
        let mut changed = false;
        let snapshot = ctx.exit_summaries.clone();
        for (&caller, callees) in &call_graph {
            let caller_name = ctx.def_name(caller);
            let Some(caller_sum) = ctx.exit_summaries.get_mut(&caller) else {
                continue;
            };
            for &callee in callees {
                if let Some(callee_sum) = snapshot.get(&callee) {
                    changed |= caller_sum.merge_from(callee_sum, &caller_name);
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Pass 4: Verify all `scoped` `onExit` blocks (direct, forwarded, and indirect function values)
    // and all `Drop.drop()` implementations!
    let summaries = ctx.exit_summaries.clone();
    for hmod in hir_modules.values() {
        for f in &hmod.functions {
            verify_fn_exit_sites(ctx, &summaries, f, bag);
        }
        for imp in &hmod.impls {
            let is_drop_impl = imp.trait_def == Some(WellKnown::Drop.def_id());
            for m in &imp.methods {
                verify_fn_exit_sites(ctx, &summaries, m, bag);
                if is_drop_impl && m.name == "drop" {
                    verify_drop_hook(ctx, &summaries, m, bag);
                }
            }
        }
        for tr in &hmod.traits {
            for m in &tr.methods {
                verify_fn_exit_sites(ctx, &summaries, m, bag);
            }
        }
    }
}

fn compute_local_exit_effects(
    ctx: &SemaContext,
    func: &HirFunction,
) -> (ExitEffectSummary, HashSet<DefId>) {
    let mut sum = ExitEffectSummary::default();
    let mut callees = HashSet::new();
    if let Some(body) = &func.body {
        let par_locals: HashSet<LocalId> = func
            .locals
            .iter()
            .filter(|l| l.is_par_let)
            .map(|l| l.id)
            .collect();
        analyze_block_effects(
            ctx,
            &func.name,
            body,
            &par_locals,
            &mut sum,
            &mut callees,
            false,
        );
    }
    (sum, callees)
}

fn analyze_block_effects(
    ctx: &SemaContext,
    owner_name: &str,
    blk: &HirBlock,
    par_locals: &HashSet<LocalId>,
    sum: &mut ExitEffectSummary,
    callees: &mut HashSet<DefId>,
    in_exit_action: bool,
) {
    for stmt in &blk.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => {
                analyze_expr_effects(ctx, owner_name, e, par_locals, sum, callees, in_exit_action);
            }
            HirStmtKind::ParLet { init, .. } => {
                sum.can_spawn = true;
                sum.reasons.push(ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`par let` starts a child task".to_string(),
                    call_chain: vec![owner_name.to_string()],
                });
                analyze_expr_effects(
                    ctx,
                    owner_name,
                    init,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
            HirStmtKind::Assign { target, value, .. } => {
                // Check implicit drop of dynamically sized collection holding `Drop` elements
                // (`subscriptions = []` in `onExit`, `guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`)!
                if let HirAssignTarget::Local(loc) = target {
                    if ty_is_unbounded_drop_collection(ctx, &value.ty) {
                        sum.unbounded_drop = true;
                        sum.reasons.push(ExitViolationReason {
                            kind: ExitViolationKind::UnboundedCollectionDrop,
                            detail: format!(
                                "overwriting `{}` can release an unbounded number of `Drop` elements",
                                ctx.display_ty(&value.ty)
                            ),
                            call_chain: vec![owner_name.to_string()],
                        });
                    }
                    let _ = loc;
                } else if let HirAssignTarget::Field { receiver, .. } = target {
                    if ty_is_unbounded_drop_collection(ctx, &value.ty) {
                        sum.unbounded_drop = true;
                        sum.reasons.push(ExitViolationReason {
                            kind: ExitViolationKind::UnboundedCollectionDrop,
                            detail: format!(
                                "replacing field of type `{}` can release an unbounded number of `Drop` elements",
                                ctx.display_ty(&value.ty)
                            ),
                            call_chain: vec![owner_name.to_string()],
                        });
                    }
                    analyze_expr_effects(
                        ctx,
                        owner_name,
                        receiver,
                        par_locals,
                        sum,
                        callees,
                        in_exit_action,
                    );
                }
                analyze_expr_effects(
                    ctx,
                    owner_name,
                    value,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    analyze_cond_effects(
                        ctx,
                        owner_name,
                        c,
                        par_locals,
                        sum,
                        callees,
                        in_exit_action,
                    );
                }
                analyze_block_effects(
                    ctx,
                    owner_name,
                    else_body,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
            HirStmtKind::While { conditions, body } => {
                sum.unbounded_work = true;
                sum.reasons.push(ExitViolationReason {
                    kind: ExitViolationKind::UnboundedLoop,
                    detail: "`while` loop has no proven iteration bound".to_string(),
                    call_chain: vec![owner_name.to_string()],
                });
                for c in conditions {
                    analyze_cond_effects(
                        ctx,
                        owner_name,
                        c,
                        par_locals,
                        sum,
                        callees,
                        in_exit_action,
                    );
                }
                analyze_block_effects(
                    ctx,
                    owner_name,
                    body,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
            HirStmtKind::For { iterable, body, .. } => {
                sum.unbounded_work = true;
                sum.reasons.push(ExitViolationReason {
                    kind: ExitViolationKind::UnboundedLoop,
                    detail: "`for` loop has no proven constant iteration bound".to_string(),
                    call_chain: vec![owner_name.to_string()],
                });
                analyze_expr_effects(
                    ctx,
                    owner_name,
                    iterable,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
                analyze_block_effects(
                    ctx,
                    owner_name,
                    body,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
            _ => {}
        }
    }
    if let Some(tail) = &blk.tail_expr {
        analyze_expr_effects(
            ctx,
            owner_name,
            tail,
            par_locals,
            sum,
            callees,
            in_exit_action,
        );
    }
}

fn analyze_cond_effects(
    ctx: &SemaContext,
    owner_name: &str,
    cond: &HirCondition,
    par_locals: &HashSet<LocalId>,
    sum: &mut ExitEffectSummary,
    callees: &mut HashSet<DefId>,
    in_exit_action: bool,
) {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => {
            analyze_expr_effects(ctx, owner_name, e, par_locals, sum, callees, in_exit_action);
        }
    }
}

fn analyze_expr_effects(
    ctx: &SemaContext,
    owner_name: &str,
    expr: &HirExpr,
    par_locals: &HashSet<LocalId>,
    sum: &mut ExitEffectSummary,
    callees: &mut HashSet<DefId>,
    in_exit_action: bool,
) {
    match &expr.kind {
        HirExprKind::Local(loc) if in_exit_action && par_locals.contains(loc) => {
            sum.can_park = true;
            sum.reasons.push(ExitViolationReason {
                kind: ExitViolationKind::PendingParLetJoin,
                detail:
                    "reading a pending `par let` binding can park waiting for the child to join"
                        .to_string(),
                call_chain: vec![owner_name.to_string()],
            });
        }
        HirExprKind::Propagate(inner) => {
            sum.can_propagate_error = true;
            sum.reasons.push(ExitViolationReason {
                kind: ExitViolationKind::PropagatesError,
                detail: "exit action cannot propagate errors with `?`".to_string(),
                call_chain: vec![owner_name.to_string()],
            });
            analyze_expr_effects(
                ctx,
                owner_name,
                inner,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
        }
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            if let Some(r) = receiver {
                analyze_expr_effects(ctx, owner_name, r, par_locals, sum, callees, in_exit_action);
            }
            for a in args {
                analyze_expr_effects(ctx, owner_name, a, par_locals, sum, callees, in_exit_action);
            }
            match target {
                CallTarget::Direct { def_id, .. }
                | CallTarget::TraitConformance {
                    method_def: def_id, ..
                } => {
                    if let Some(wk) = WellKnown::from_def_id(*def_id)
                        && wk.is_audited_exit_safe()
                    {
                        return;
                    }
                    callees.insert(*def_id);
                }
                CallTarget::GenericTrait {
                    trait_def,
                    method_def,
                    ..
                }
                | CallTarget::ExistentialWitness {
                    trait_def,
                    method_def,
                    ..
                } => {
                    // Open trait calls (`T: Finishable`, `any Finishable`) are rejected in exit actions
                    // (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`)!
                    sum.unknown_call = true;
                    sum.reasons.push(ExitViolationReason {
                        kind: ExitViolationKind::OpenTraitCall,
                        detail: format!(
                            "call to open trait method `{}.{}` cannot be verified for exit safety",
                            ctx.def_name(*trait_def),
                            ctx.def_name(*method_def)
                        ),
                        call_chain: vec![owner_name.to_string()],
                    });
                }
                CallTarget::Indirect => {
                    if let Some(c) = callee {
                        analyze_expr_effects(
                            ctx,
                            owner_name,
                            c,
                            par_locals,
                            sum,
                            callees,
                            in_exit_action,
                        );
                    }
                    sum.unknown_call = true;
                    sum.reasons.push(ExitViolationReason {
                        kind: ExitViolationKind::UnknownCallback,
                        detail:
                            "indirect call to unknown callback cannot be verified for exit safety"
                                .to_string(),
                        call_chain: vec![owner_name.to_string()],
                    });
                }
                CallTarget::ExternalFfi {
                    c_symbol,
                    is_blocking,
                    ..
                } => {
                    if *is_blocking {
                        sum.can_block = true;
                        sum.reasons.push(ExitViolationReason {
                            kind: ExitViolationKind::BlocksWorker,
                            detail: format!(
                                "blocking foreign call `{c_symbol}` is forbidden in exit actions"
                            ),
                            call_chain: vec![owner_name.to_string()],
                        });
                    } else {
                        sum.unknown_call = true;
                        sum.reasons.push(ExitViolationReason {
                            kind: ExitViolationKind::UnverifiedFfi,
                            detail: format!(
                                "foreign call `{c_symbol}` lacks an audited exit-safe contract"
                            ),
                            call_chain: vec![owner_name.to_string()],
                        });
                    }
                }
                CallTarget::StructInit { .. }
                | CallTarget::ClassInit { .. }
                | CallTarget::StructCopy { .. }
                | CallTarget::EnumVariant { .. }
                | CallTarget::Error => {}
            }
        }
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::ComputedPropAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::OptionalChainField { receiver, .. }
        | HirExprKind::Unary {
            operand: receiver, ..
        }
        | HirExprKind::ForceUnwrap(receiver)
        | HirExprKind::Expect { expr: receiver, .. }
        | HirExprKind::BoxExistential {
            inner: receiver, ..
        } => {
            analyze_expr_effects(
                ctx,
                owner_name,
                receiver,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            analyze_expr_effects(
                ctx,
                owner_name,
                lhs,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
            analyze_expr_effects(
                ctx,
                owner_name,
                rhs,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            analyze_expr_effects(
                ctx,
                owner_name,
                receiver,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
            analyze_expr_effects(
                ctx,
                owner_name,
                index,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                analyze_expr_effects(ctx, owner_name, e, par_locals, sum, callees, in_exit_action);
            }
        }
        HirExprKind::DictLit(pairs) => {
            for (k, v) in pairs {
                analyze_expr_effects(ctx, owner_name, k, par_locals, sum, callees, in_exit_action);
                analyze_expr_effects(ctx, owner_name, v, par_locals, sum, callees, in_exit_action);
            }
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                analyze_cond_effects(ctx, owner_name, c, par_locals, sum, callees, in_exit_action);
            }
            analyze_block_effects(
                ctx,
                owner_name,
                then_branch,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
            if let Some(eb) = else_branch {
                analyze_expr_effects(
                    ctx,
                    owner_name,
                    eb,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
        }
        HirExprKind::Match { subject, arms } => {
            analyze_expr_effects(
                ctx,
                owner_name,
                subject,
                par_locals,
                sum,
                callees,
                in_exit_action,
            );
            for arm in arms {
                if let Some(g) = &arm.guard {
                    analyze_expr_effects(
                        ctx,
                        owner_name,
                        g,
                        par_locals,
                        sum,
                        callees,
                        in_exit_action,
                    );
                }
                analyze_expr_effects(
                    ctx,
                    owner_name,
                    &arm.body,
                    par_locals,
                    sum,
                    callees,
                    in_exit_action,
                );
            }
        }
        HirExprKind::Block(b) => {
            analyze_block_effects(ctx, owner_name, b, par_locals, sum, callees, in_exit_action);
        }
        _ => {}
    }
}

/// Returns `true` if `ty` is a dynamically sized collection (`[T]`, `[K: V]`, `Set<T>`)
/// whose element type contains a type with `Drop` (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`).
fn ty_is_unbounded_drop_collection(ctx: &SemaContext, ty: &Ty) -> bool {
    match ty {
        Ty::Array(elem) | Ty::Set(elem) => ty_has_drop(ctx, elem),
        Ty::Dict(k, v) => ty_has_drop(ctx, k) || ty_has_drop(ctx, v),
        _ => false,
    }
}

fn ty_has_drop(ctx: &SemaContext, ty: &Ty) -> bool {
    let mut visited = HashSet::new();
    ty_has_drop_guarded(ctx, ty, &mut visited)
}

/// Cycle-guarded worker for [`ty_has_drop`].
///
/// Recursive nominal types (`enum Value { case list([Value]) }`, or structs that
/// reach themselves through a collection) are visited at most once: a nominal
/// definition already on the walk contributes `false`, because any `Drop` type
/// reachable through it is found on the first visit.
fn ty_has_drop_guarded(ctx: &SemaContext, ty: &Ty, visited: &mut HashSet<DefId>) -> bool {
    match ty {
        Ty::Class { def, .. } | Ty::Opaque { def, .. } => {
            ctx.type_facts.get(def).is_some_and(|f| f.has_drop)
        }
        Ty::Struct { def, .. } => {
            if !visited.insert(*def) {
                return false;
            }
            ctx.structs.get(def).is_some_and(|s| {
                s.fields
                    .iter()
                    .any(|f| ty_has_drop_guarded(ctx, &f.ty, visited))
            })
        }
        Ty::Enum { def, .. } => {
            if !visited.insert(*def) {
                return false;
            }
            ctx.enums.get(def).is_some_and(|e| {
                e.cases.iter().any(|c| {
                    c.payload
                        .iter()
                        .any(|p| ty_has_drop_guarded(ctx, p, visited))
                })
            })
        }
        Ty::Optional(inner) | Ty::Array(inner) | Ty::Set(inner) => {
            ty_has_drop_guarded(ctx, inner, visited)
        }
        Ty::Dict(k, v) => {
            ty_has_drop_guarded(ctx, k, visited) || ty_has_drop_guarded(ctx, v, visited)
        }
        Ty::Result { ok, err } => {
            ty_has_drop_guarded(ctx, ok, visited) || ty_has_drop_guarded(ctx, err, visited)
        }
        Ty::Tuple(fields) => fields
            .iter()
            .any(|f| ty_has_drop_guarded(ctx, &f.ty, visited)),
        _ => false,
    }
}

fn find_recursive_fns(nodes: &[DefId], graph: &HashMap<DefId, HashSet<DefId>>) -> HashSet<DefId> {
    let mut rec = HashSet::new();
    for &start in nodes {
        let mut visited = HashSet::new();
        let mut stack: Vec<DefId> = graph
            .get(&start)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        while let Some(curr) = stack.pop() {
            if curr == start {
                rec.insert(start);
                break;
            }
            if visited.insert(curr)
                && let Some(nexts) = graph.get(&curr)
            {
                stack.extend(nexts.iter().copied());
            }
        }
    }
    rec
}

// ============================================================================
// Verification of `scoped` `onExit` sites (direct, forwarded, and indirect!)
// ============================================================================

/// Tracks which locals hold a function reference to prelude `scoped` (or a wrapper forwarding to it).
fn verify_fn_exit_sites(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    func: &HirFunction,
    bag: &mut DiagnosticBag,
) {
    let Some(body) = &func.body else {
        return;
    };
    let par_locals: HashSet<LocalId> = func
        .locals
        .iter()
        .filter(|l| l.is_par_let)
        .map(|l| l.id)
        .collect();
    // Map local -> exit_arg_index if the local aliases `scoped(_:onExit:)` or `scoped(acquire:_:onExit:)`.
    let mut scoped_aliases: HashMap<LocalId, usize> = HashMap::new();

    verify_block_exit_sites(
        ctx,
        summaries,
        func,
        body,
        &par_locals,
        &mut scoped_aliases,
        bag,
    );
}

fn verify_block_exit_sites(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    func: &HirFunction,
    blk: &HirBlock,
    par_locals: &HashSet<LocalId>,
    scoped_aliases: &mut HashMap<LocalId, usize>,
    bag: &mut DiagnosticBag,
) {
    for stmt in &blk.stmts {
        match &stmt.kind {
            HirStmtKind::Let {
                pattern,
                init: Some(e),
            }
            | HirStmtKind::Var {
                pattern,
                init: Some(e),
            } => {
                if let HirPatternKind::Binding(loc) = pattern.kind
                    && let Some(exit_pos) = expr_is_scoped_fn_val(e, scoped_aliases)
                {
                    scoped_aliases.insert(loc, exit_pos);
                }
                verify_expr_exit_sites(ctx, summaries, func, e, par_locals, scoped_aliases, bag);
            }
            HirStmtKind::Assign { target, value, .. } => {
                // Reject storing `scoped(_:onExit:)` into fields / storage that would lose the cleanup obligation!
                if expr_is_scoped_fn_val(value, scoped_aliases).is_some()
                    && !matches!(target, HirAssignTarget::Local(_))
                {
                    bag.emit(
                        Diagnostic::error(
                            "cannot store prelude `scoped` into untracked storage where its `onExit:` obligation would be lost",
                        )
                        .with_code("E0430")
                        .with_primary_label(value.span, "loses `onExit:` verification obligation"),
                    );
                }
                verify_expr_exit_sites(
                    ctx,
                    summaries,
                    func,
                    value,
                    par_locals,
                    scoped_aliases,
                    bag,
                );
            }
            HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => {
                verify_expr_exit_sites(ctx, summaries, func, e, par_locals, scoped_aliases, bag);
            }
            HirStmtKind::Guard { else_body, .. } => {
                verify_block_exit_sites(
                    ctx,
                    summaries,
                    func,
                    else_body,
                    par_locals,
                    scoped_aliases,
                    bag,
                );
            }
            HirStmtKind::While { body, .. } | HirStmtKind::For { body, .. } => {
                verify_block_exit_sites(
                    ctx,
                    summaries,
                    func,
                    body,
                    par_locals,
                    scoped_aliases,
                    bag,
                );
            }
            _ => {}
        }
    }
    if let Some(tail) = &blk.tail_expr {
        verify_expr_exit_sites(ctx, summaries, func, tail, par_locals, scoped_aliases, bag);
    }
}

fn expr_is_scoped_fn_val(expr: &HirExpr, aliases: &HashMap<LocalId, usize>) -> Option<usize> {
    match &expr.kind {
        HirExprKind::FuncRef { def_id, .. } => {
            if *def_id == WellKnown::Scoped.def_id() {
                Some(1)
            } else if *def_id == WellKnown::ScopedAcquire.def_id() {
                Some(2)
            } else {
                None
            }
        }
        HirExprKind::Local(loc) => aliases.get(loc).copied(),
        _ => None,
    }
}

fn verify_expr_exit_sites(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    func: &HirFunction,
    expr: &HirExpr,
    par_locals: &HashSet<LocalId>,
    scoped_aliases: &mut HashMap<LocalId, usize>,
    bag: &mut DiagnosticBag,
) {
    match &expr.kind {
        HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } => {
            if let Some(r) = receiver {
                verify_expr_exit_sites(ctx, summaries, func, r, par_locals, scoped_aliases, bag);
            }

            // Case 1: Direct call to prelude `scoped` or any forwarding helper with `forwards_scoped_exit_arg`!
            if let CallTarget::Direct { def_id, .. } = target {
                if *def_id == WellKnown::Scoped.def_id() && args.len() == 2 {
                    check_exit_callback_expr(ctx, summaries, &args[1], par_locals, "onExit", bag);
                } else if *def_id == WellKnown::ScopedAcquire.def_id() && args.len() == 3 {
                    check_exit_callback_expr(ctx, summaries, &args[2], par_locals, "onExit", bag);
                } else if let Some(psums) = ctx.callback_summaries.get(def_id) {
                    for (ai, ps) in psums.iter().enumerate() {
                        if ps.forwards_scoped_exit_arg && ai < args.len() {
                            check_exit_callback_expr(
                                ctx, summaries, &args[ai], par_locals, "onExit", bag,
                            );
                        }
                    }
                }

                // Case 2: Passing `scoped(_:onExit:)` (or an alias like `plain`) as a function value
                // to a higher-order helper like `exercise(plain)` (`guide/src/stdlib/prelude.md#scoped`)!
                for (ai, a) in args.iter().enumerate() {
                    if let Some(exit_pos) = expr_is_scoped_fn_val(a, scoped_aliases) {
                        verify_higher_order_scoped_callee(
                            ctx, summaries, *def_id, ai, exit_pos, a.span, bag,
                        );
                    }
                }
            }

            // Case 3: Direct invocation through a local alias `plain({ ... }, { ... })`!
            if let Some(c) = callee
                && let Some(exit_pos) = expr_is_scoped_fn_val(c, scoped_aliases)
                && exit_pos < args.len()
            {
                check_exit_callback_expr(
                    ctx,
                    summaries,
                    &args[exit_pos],
                    par_locals,
                    "onExit",
                    bag,
                );
            }

            for a in args {
                verify_expr_exit_sites(ctx, summaries, func, a, par_locals, scoped_aliases, bag);
            }
        }
        HirExprKind::Closure { body, .. } => {
            verify_block_exit_sites(ctx, summaries, func, body, par_locals, scoped_aliases, bag);
        }
        HirExprKind::Block(b) => {
            verify_block_exit_sites(ctx, summaries, func, b, par_locals, scoped_aliases, bag);
        }
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            verify_block_exit_sites(
                ctx,
                summaries,
                func,
                then_branch,
                par_locals,
                scoped_aliases,
                bag,
            );
            if let Some(eb) = else_branch {
                verify_expr_exit_sites(ctx, summaries, func, eb, par_locals, scoped_aliases, bag);
            }
        }
        HirExprKind::Match { subject, arms } => {
            verify_expr_exit_sites(
                ctx,
                summaries,
                func,
                subject,
                par_locals,
                scoped_aliases,
                bag,
            );
            for arm in arms {
                verify_expr_exit_sites(
                    ctx,
                    summaries,
                    func,
                    &arm.body,
                    par_locals,
                    scoped_aliases,
                    bag,
                );
            }
        }
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::Unary {
            operand: receiver, ..
        }
        | HirExprKind::Propagate(receiver)
        | HirExprKind::ForceUnwrap(receiver) => {
            verify_expr_exit_sites(
                ctx,
                summaries,
                func,
                receiver,
                par_locals,
                scoped_aliases,
                bag,
            );
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            verify_expr_exit_sites(ctx, summaries, func, lhs, par_locals, scoped_aliases, bag);
            verify_expr_exit_sites(ctx, summaries, func, rhs, par_locals, scoped_aliases, bag);
        }
        _ => {}
    }
}

/// Checks a helper like `func exercise(_ run: (() -> Void, () -> Void) -> Void)` when called with
/// `scoped(_:onExit:)` at parameter `param_idx`: verifies every call to `run(...)` inside `exercise`
/// passes a verified exit-safe callback at `exit_pos` (`guide/src/stdlib/prelude.md#scoped`)!
fn verify_higher_order_scoped_callee(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    callee_def: DefId,
    param_idx: usize,
    exit_pos: usize,
    call_arg_span: Span,
    bag: &mut DiagnosticBag,
) {
    let Some(sig) = ctx.funcs.get(&callee_def) else {
        return;
    };
    let Some(ast_body) = &sig.ast_body else {
        bag.emit(
            Diagnostic::error(format!(
                "cannot pass prelude `scoped` to `{}` because its body cannot be verified for exit safety",
                sig.name
            ))
            .with_code("E0430")
            .with_primary_label(call_arg_span, "loses `onExit:` obligation"),
        );
        return;
    };
    let Some(p) = sig.params.get(param_idx) else {
        return;
    };
    let param_name = p.int_name.as_str();

    // Walk `ast_body` for calls `param_name(args...)` and verify `args[exit_pos]`!
    check_ast_calls_to_scoped_param(
        ctx,
        summaries,
        ast_body,
        param_name,
        exit_pos,
        sig.module_id,
        call_arg_span,
        bag,
    );
}

#[allow(clippy::too_many_arguments)]
fn check_ast_calls_to_scoped_param(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    blk: &finch_syntax::ast::Block,
    param_name: &str,
    exit_pos: usize,
    mid: ModuleId,
    call_site_span: Span,
    bag: &mut DiagnosticBag,
) {
    use finch_syntax::ast::{ExprKind, StmtKind};

    fn walk_expr(
        ctx: &SemaContext,
        summaries: &HashMap<DefId, ExitEffectSummary>,
        e: &finch_syntax::ast::Expr,
        param_name: &str,
        exit_pos: usize,
        mid: ModuleId,
        call_site_span: Span,
        bag: &mut DiagnosticBag,
    ) {
        match &e.kind {
            ExprKind::Call { callee, args, .. } => {
                if let ExprKind::Ident(id) = &callee.kind
                    && id.name == param_name
                    && let Some(exit_arg) = args.get(exit_pos)
                {
                    // Check every call inside `exit_arg` for exit-safety!
                    check_ast_exit_expr(ctx, summaries, &exit_arg.value, mid, call_site_span, bag);
                }
                for a in args {
                    walk_expr(
                        ctx,
                        summaries,
                        &a.value,
                        param_name,
                        exit_pos,
                        mid,
                        call_site_span,
                        bag,
                    );
                }
            }
            ExprKind::Closure { body, .. } | ExprKind::Block(body) => {
                check_ast_calls_to_scoped_param(
                    ctx,
                    summaries,
                    body,
                    param_name,
                    exit_pos,
                    mid,
                    call_site_span,
                    bag,
                );
            }
            _ => {}
        }
    }

    for stmt in &blk.stmts {
        match &stmt.kind {
            StmtKind::Expr { expr, .. }
            | StmtKind::Return(Some(expr))
            | StmtKind::Let {
                init: Some(expr), ..
            }
            | StmtKind::Var {
                init: Some(expr), ..
            } => {
                walk_expr(
                    ctx,
                    summaries,
                    expr,
                    param_name,
                    exit_pos,
                    mid,
                    call_site_span,
                    bag,
                );
            }
            _ => {}
        }
    }
}

fn check_ast_exit_expr(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    expr: &finch_syntax::ast::Expr,
    mid: ModuleId,
    _call_site_span: Span,
    bag: &mut DiagnosticBag,
) {
    use finch_syntax::ast::{ExprKind, StmtKind};
    match &expr.kind {
        ExprKind::Closure { body, .. } | ExprKind::Block(body) => {
            for s in &body.stmts {
                match &s.kind {
                    StmtKind::Expr { expr, .. } | StmtKind::Return(Some(expr)) => {
                        check_ast_exit_expr(ctx, summaries, expr, mid, _call_site_span, bag);
                    }
                    _ => {}
                }
            }
        }
        ExprKind::Call { callee, args, .. } => {
            if let ExprKind::Ident(id) = &callee.kind {
                // Look up called function in `mid`, prelude, or imported stdlib modules and check its `ExitEffectSummary`!
                let fdef = ctx
                    .modules
                    .get(&mid)
                    .and_then(|m| m.funcs_by_base.get(&id.name))
                    .and_then(|v| v.first().copied())
                    .or_else(|| {
                        ctx.modules
                            .get(&ModuleId::PRELUDE)
                            .and_then(|m| m.funcs_by_base.get(&id.name))
                            .and_then(|v| v.first().copied())
                    })
                    .or_else(|| {
                        let imports = ctx.modules.get(&mid).map(|m| m.imports.as_slice())?;
                        for &imp_mid in imports {
                            if imp_mid == mid {
                                continue;
                            }
                            if let Some(imp_scope) = ctx.modules.get(&imp_mid)
                                && imp_scope.package_id == crate::ids::PackageId::STD
                                && let Some(defs) = imp_scope.funcs_by_base.get(&id.name)
                                && let Some(&d) = defs
                                    .iter()
                                    .find(|&&d| ctx.funcs.get(&d).is_some_and(|f| f.vis.is_pub()))
                            {
                                return Some(d);
                            }
                        }
                        None
                    });
                if let Some(d) = fdef
                    && let Some(sum) = summaries.get(&d)
                    && !sum.is_exit_safe()
                {
                    emit_exit_violation_diag("onExit", expr.span, sum, bag);
                }
            }
            for a in args {
                check_ast_exit_expr(ctx, summaries, &a.value, mid, _call_site_span, bag);
            }
        }
        _ => {}
    }
}

fn check_exit_callback_expr(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    cb: &HirExpr,
    par_locals: &HashSet<LocalId>,
    label: &str,
    bag: &mut DiagnosticBag,
) {
    let mut sum = ExitEffectSummary::default();
    let mut callees = HashSet::new();

    match &cb.kind {
        HirExprKind::Closure { body, .. } => {
            analyze_block_effects(ctx, label, body, par_locals, &mut sum, &mut callees, true);
        }
        HirExprKind::FuncRef { def_id, .. } => {
            callees.insert(*def_id);
        }
        _ => {
            sum.unknown_call = true;
            sum.reasons.push(ExitViolationReason {
                kind: ExitViolationKind::UnknownCallback,
                detail: "exit action callback target is unknown at compile time".to_string(),
                call_chain: vec![label.to_string()],
            });
        }
    }

    for callee in callees {
        if let Some(csum) = summaries.get(&callee) {
            sum.merge_from(csum, label);
        }
    }

    if !sum.is_exit_safe() {
        emit_exit_violation_diag(label, cb.span, &sum, bag);
    }
}

/// Verifies `impl Drop for Class` `drop()` hook:
/// 1. Full `onExit` exit-safety checks (`summaries[m.def_id].is_exit_safe()`).
/// 2. Prevents `self` resurrection (`guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`):
///    allows `self.field` reads/calls, rejects passing/storing/returning/capturing bare `self`!
fn verify_drop_hook(
    ctx: &SemaContext,
    summaries: &HashMap<DefId, ExitEffectSummary>,
    m: &HirFunction,
    bag: &mut DiagnosticBag,
) {
    if let Some(sum) = summaries.get(&m.def_id)
        && !sum.is_exit_safe()
    {
        emit_exit_violation_diag("Drop.drop", m.span, sum, bag);
    }

    let Some(body) = &m.body else {
        return;
    };
    let Some(self_loc) = m.locals.iter().find(|l| l.is_self).map(|l| l.id) else {
        return;
    };
    check_no_self_resurrection_block(body, self_loc, bag);
    let _ = ctx;
}

fn check_no_self_resurrection_block(blk: &HirBlock, self_loc: LocalId, bag: &mut DiagnosticBag) {
    for stmt in &blk.stmts {
        match &stmt.kind {
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::Var { init: Some(e), .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => check_no_self_resurrection_expr(e, self_loc, false, bag),
            HirStmtKind::Assign { target, value, .. } => {
                check_no_self_resurrection_expr(value, self_loc, false, bag);
                if let HirAssignTarget::Field { receiver, .. } = target {
                    // `self.field = ...` is allowed (receiver is direct field access)
                    if !matches!(receiver.kind, HirExprKind::Local(l) if l == self_loc) {
                        check_no_self_resurrection_expr(receiver, self_loc, false, bag);
                    }
                }
            }
            HirStmtKind::Guard { else_body, .. } => {
                check_no_self_resurrection_block(else_body, self_loc, bag);
            }
            HirStmtKind::While { body, .. } | HirStmtKind::For { body, .. } => {
                check_no_self_resurrection_block(body, self_loc, bag);
            }
            _ => {}
        }
    }
    if let Some(tail) = &blk.tail_expr {
        check_no_self_resurrection_expr(tail, self_loc, false, bag);
    }
}

fn check_no_self_resurrection_expr(
    expr: &HirExpr,
    self_loc: LocalId,
    allow_field_receiver: bool,
    bag: &mut DiagnosticBag,
) {
    match &expr.kind {
        HirExprKind::Local(loc) if *loc == self_loc && !allow_field_receiver => {
            bag.emit(
                Diagnostic::error("cannot retain, return, pass, or capture `self` inside `Drop.drop()`")
                    .with_code("E0431")
                    .with_primary_label(expr.span, "resurrection of dying `self` is forbidden")
                    .with_help("access initialized fields directly (e.g. `self.slot.disable()`) instead of passing `self`"),
            );
        }
        HirExprKind::FieldAccess { receiver, .. } => {
            // `self.field` is legal!
            check_no_self_resurrection_expr(receiver, self_loc, true, bag);
        }
        HirExprKind::Closure { captures, body, .. } => {
            for cap in captures {
                if cap.local == self_loc {
                    bag.emit(
                        Diagnostic::error(
                            "cannot capture `self` in a closure inside `Drop.drop()`",
                        )
                        .with_code("E0431")
                        .with_primary_label(
                            cap.span,
                            "capturing `self` could resurrect the dying instance",
                        ),
                    );
                }
            }
            check_no_self_resurrection_block(body, self_loc, bag);
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                check_no_self_resurrection_expr(c, self_loc, false, bag);
            }
            if let Some(r) = receiver {
                // Calling a method directly on `self` passes `self` to a helper -> forbidden in v1!
                check_no_self_resurrection_expr(r, self_loc, false, bag);
            }
            for a in args {
                check_no_self_resurrection_expr(a, self_loc, false, bag);
            }
        }
        HirExprKind::Unary { operand, .. }
        | HirExprKind::Propagate(operand)
        | HirExprKind::ForceUnwrap(operand)
        | HirExprKind::BoxExistential { inner: operand, .. } => {
            check_no_self_resurrection_expr(operand, self_loc, false, bag);
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            check_no_self_resurrection_expr(lhs, self_loc, false, bag);
            check_no_self_resurrection_expr(rhs, self_loc, false, bag);
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                check_no_self_resurrection_expr(e, self_loc, false, bag);
            }
        }
        HirExprKind::If {
            then_branch,
            else_branch,
            ..
        } => {
            check_no_self_resurrection_block(then_branch, self_loc, bag);
            if let Some(eb) = else_branch {
                check_no_self_resurrection_expr(eb, self_loc, false, bag);
            }
        }
        HirExprKind::Match { subject, arms } => {
            check_no_self_resurrection_expr(subject, self_loc, false, bag);
            for arm in arms {
                check_no_self_resurrection_expr(&arm.body, self_loc, false, bag);
            }
        }
        HirExprKind::Block(b) => check_no_self_resurrection_block(b, self_loc, bag),
        _ => {}
    }
}

fn emit_exit_violation_diag(
    context_label: &str,
    span: Span,
    sum: &ExitEffectSummary,
    bag: &mut DiagnosticBag,
) {
    let headline = if sum.can_park {
        format!("{context_label} action can suspend/park")
    } else if sum.can_block {
        format!("{context_label} action can block a worker thread")
    } else if sum.can_spawn {
        format!("{context_label} action cannot spawn child tasks")
    } else if sum.can_propagate_error {
        format!("{context_label} action cannot propagate errors with `?`")
    } else if sum.unbounded_drop {
        format!("{context_label} action can trigger unbounded `Drop` teardown")
    } else if sum.unbounded_work {
        format!("{context_label} action performs work without a proven bound")
    } else {
        format!("{context_label} action calls an unverified target")
    };

    let mut diag = Diagnostic::error(headline)
        .with_code("E0432")
        .with_primary_label(
            span,
            "exit actions must be bounded, infallible, non-suspending, and non-spawning",
        );

    for reason in &sum.reasons {
        let trace = if reason.call_chain.len() > 1 {
            format!("{} ({})", reason.detail, reason.call_chain.join(" -> "))
        } else {
            reason.detail.clone()
        };
        diag = diag.with_note(trace);
    }

    bag.emit(diag);
}
