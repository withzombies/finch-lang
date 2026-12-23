//! MIR optimization, ownership elaboration, and publication barrier passes.
//!
//! Check borrowed storage and publish actor fields before the ownership passes.
//! First, [`tail_loop`] turns calls into loops and [`recursion`] prepares the
//! functions that still call themselves to stop at their start.
//! 1. [`cursor_sroa::run_cursor_sroa`] — scalar replacement of non-escaping
//!    `Range` and `Array` cursors (before ARC expansion).
//! 2. [`arc_elaborate::run_arc_elaboration`] — last-use `Copy -> Move`,
//!    `RcInc`/`RcDec`, drop flags, and strict replacement ordering.
//! 3. [`handoff::run_handoff_lowering`] — pre-send alias retirement,
//!    conditional `FlushSuspects`, and `MakeShared`/`MakeSharedLeaves`.

pub mod arc_elaborate;
pub mod cursor_sroa;
pub mod handoff;
mod last_use;
pub mod recursion;
pub mod tail_loop;

pub use arc_elaborate::{ArcElaborateStats, run_arc_elaboration};
pub use cursor_sroa::{CursorSroaStats, run_cursor_sroa};
pub use handoff::{HandoffStats, run_handoff_lowering};

use crate::ir::{MirFunction, MirModule};
use crate::verify::{VerifyError, check_storage_borrows, verify_function, verify_module};
use arc_elaborate::CallConventions;

/// Combined statistics for a full [`run_module_pipeline`] execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PipelineStats {
    /// Direct cursor SROA metrics.
    pub cursor_sroa: CursorSroaStats,
    /// ARC ownership elaboration metrics.
    pub arc: ArcElaborateStats,
    /// Pre-send handoff barrier metrics.
    pub handoff: HandoffStats,
}

impl PipelineStats {
    fn add(
        &mut self,
        PipelineStats {
            cursor_sroa: cs,
            arc,
            handoff: hf,
        }: PipelineStats,
    ) {
        self.cursor_sroa.cursors_replaced += cs.cursors_replaced;
        self.cursor_sroa.cursor_rc_ops_eliminated += cs.cursor_rc_ops_eliminated;
        self.cursor_sroa.scopes_elided += cs.scopes_elided;
        self.arc.copies_promoted_to_moves += arc.copies_promoted_to_moves;
        self.arc.rc_incs_inserted += arc.rc_incs_inserted;
        self.arc.rc_decs_inserted += arc.rc_decs_inserted;
        self.arc.drop_flags_materialized += arc.drop_flags_materialized;
        self.arc.replacements_ordered += arc.replacements_ordered;
        self.handoff.sites_lowered += hf.sites_lowered;
        self.handoff.aliases_retired += hf.aliases_retired;
        self.handoff.flushes_inserted += hf.flushes_inserted;
        self.handoff.make_shared_inserted += hf.make_shared_inserted;
        self.handoff.make_shared_leaves_inserted += hf.make_shared_leaves_inserted;
    }
}

/// Runs the same checks and passes as optimized module compilation.
pub fn run_function_pipeline(
    module: &MirModule,
    func: &mut MirFunction,
) -> Result<PipelineStats, Vec<VerifyError>> {
    let calls = CallConventions::for_function(module, func);
    let errors = check_storage_borrows(module, func);
    tail_loop::run_tail_loops(module, func);
    let stats = transform(module, func, &calls, true);
    finish(stats, errors, verify_function(module, func))
}

/// Optimizes and verifies a complete module of unelaborated MIR.
pub fn run_module_pipeline(module: &mut MirModule) -> Result<PipelineStats, Vec<VerifyError>> {
    run_module_passes(module, true)
}

pub(crate) fn run_module_passes(
    module: &mut MirModule,
    optimize: bool,
) -> Result<PipelineStats, Vec<VerifyError>> {
    let mut stats = PipelineStats::default();
    let mut errors = Vec::new();
    // Passes read layout definitions and callee conventions, never another
    // function body. Put every body back before the final verifier runs.
    // The search for recursion between the two walks reads all of them.
    let calls = CallConventions::for_module(module);
    let mut functions = std::mem::take(&mut module.functions);
    for func in &mut functions {
        errors.extend(check_storage_borrows(module, func));
        tail_loop::run_tail_loops(module, func);
    }
    module.functions = functions;
    // Only calls that are still calls can make a function recursive.
    recursion::run_recursion_stops(module);
    let mut functions = std::mem::take(&mut module.functions);
    for func in &mut functions {
        stats.add(transform(module, func, &calls, optimize));
    }
    module.functions = functions;
    finish(stats, errors, verify_module(module))
}

fn transform(
    module: &MirModule,
    func: &mut MirFunction,
    calls: &CallConventions,
    optimize: bool,
) -> PipelineStats {
    handoff::publish_initial_state(module, func);
    let cursor_sroa = if optimize {
        run_cursor_sroa(module, func)
    } else {
        CursorSroaStats::default()
    };
    let arc = arc_elaborate::elaborate(module, func, calls);
    let handoff = run_handoff_lowering(module, func);
    PipelineStats {
        cursor_sroa,
        arc,
        handoff,
    }
}

fn finish(
    stats: PipelineStats,
    mut errors: Vec<VerifyError>,
    verified: Result<(), Vec<VerifyError>>,
) -> Result<PipelineStats, Vec<VerifyError>> {
    if let Err(final_errors) = verified {
        errors.extend(final_errors);
    }
    if errors.is_empty() {
        Ok(stats)
    } else {
        Err(errors)
    }
}
