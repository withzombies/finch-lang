//! Transitive `onExit` (`scoped`, including indirect `scoped(_:onExit:)` function values)
//! and `Drop.drop` verifier (`guide/src/actors-locks-and-cleanup.md#static-checks-on-onexit`, `guide/src/structs-and-classes.md#classes-identity-and-mutable-state`).
//!
//! Rejects parking, blocking FFI, spawning, error propagation `?`, unbounded loops,
//! recursion, open trait calls, unknown callbacks, unverified FFI, implicit drops of
//! dynamically sized collections holding `Drop` elements, reading pending `par let`
//! bindings, and `self` resurrection inside `Drop.drop()`.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};

use crate::collect::SemaContext;
use crate::graph::Dependencies;
use crate::hir::{ExitEffectSummary, ExitViolationKind, ExitViolationReason, HirModule};
use crate::ids::{DefId, ModuleId};
use effects::{compute_local_exit_effects, propagate_exit_effects};
use sites::verify_exit_sites;

mod drop_hook;
mod effects;
mod locals;
mod sites;

/// Runs fixed-point exit-effect inference across all functions/methods and verifies
/// every `scoped` `onExit:` action (direct, forwarded, and indirect) and every `Drop.drop` hook!
pub fn verify_exit_actions_and_drops(
    ctx: &mut SemaContext,
    hir_modules: &BTreeMap<ModuleId, HirModule>,
    bag: &mut DiagnosticBag,
) {
    // Compute each local effect once and record its direct callees.
    let mut call_graph: HashMap<DefId, HashSet<DefId>> = HashMap::new();

    for f in hir_modules.values().flat_map(HirModule::callables) {
        let (local_sum, callees) = compute_local_exit_effects(ctx, f);
        ctx.exit_summaries.insert(f.def_id, local_sum);
        call_graph.insert(f.def_id, callees);
    }

    let graph = Dependencies::build(call_graph.keys().copied(), |id| {
        call_graph.get(&id).into_iter().flatten().copied()
    });
    for &rdef in graph.cycles.iter().flatten() {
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

    propagate_exit_effects(ctx, &graph);

    verify_exit_sites(ctx, hir_modules, bag);
}

// ============================================================================
// Verification of `scoped` `onExit` sites (direct, forwarded, and indirect!)
// ============================================================================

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
        .with_code(codes::E0432)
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
