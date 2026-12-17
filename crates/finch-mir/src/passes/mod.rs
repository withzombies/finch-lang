//! MIR optimization, ownership elaboration, and publication barrier passes.
//!
//! Canonical pass order (historical design archive: `book/mir.md#pass-order-and-a-worked-example`):
//! 1. [`cursor_sroa::run_cursor_sroa`] — scalar replacement of non-escaping
//!    `Range` and `Array` cursors (before ARC expansion).
//! 2. [`arc_elaborate::run_arc_elaboration`] — last-use `Copy -> Move`,
//!    `RcInc`/`RcDec`, drop flags, and strict replacement ordering.
//! 3. [`handoff::run_handoff_lowering`] — pre-send alias retirement,
//!    conditional `FlushSuspects`, and `MakeShared`/`MakeSharedLeaves`.

pub mod arc_elaborate;
pub mod cursor_sroa;
pub mod handoff;

pub use arc_elaborate::{ArcElaborateStats, run_arc_elaboration};
pub use cursor_sroa::{CursorSroaStats, run_cursor_sroa};
pub use handoff::{HandoffStats, run_handoff_lowering};

use crate::ir::{MirFunction, MirModule};
use crate::verify::{VerifyError, verify_function, verify_module};

/// Combined statistics for a full [`run_pipeline`] execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PipelineStats {
    /// Direct cursor SROA metrics.
    pub cursor_sroa: CursorSroaStats,
    /// ARC ownership elaboration metrics.
    pub arc: ArcElaborateStats,
    /// Pre-send handoff barrier metrics.
    pub handoff: HandoffStats,
}

/// Runs all standard MIR passes in canonical order (`cursor_sroa` ->
/// `arc_elaborate` -> `handoff`) on a single function, then verifies it.
pub fn run_function_pipeline(
    module: &MirModule,
    func: &mut MirFunction,
) -> Result<PipelineStats, Vec<VerifyError>> {
    let cursor_sroa = run_cursor_sroa(module, func);
    let arc = run_arc_elaboration(module, func);
    let handoff = run_handoff_lowering(module, func);
    verify_function(module, func)?;
    Ok(PipelineStats {
        cursor_sroa,
        arc,
        handoff,
    })
}

/// Runs the canonical MIR pass pipeline across every function in `module`, then
/// verifies the entire module.
pub fn run_module_pipeline(module: &mut MirModule) -> Result<PipelineStats, Vec<VerifyError>> {
    let mut total = PipelineStats::default();
    let count = module.functions.len();
    // Run passes on each function with read-only access to module layout defs.
    for idx in 0..count {
        let mut func = std::mem::replace(
            &mut module.functions[idx],
            MirFunction::new(
                crate::ir::FuncId::new(idx as u32),
                "",
                Vec::new(),
                crate::ir::MirType::Void,
                finch_diagnostics::Span::DUMMY,
            ),
        );
        let cs = run_cursor_sroa(module, &mut func);
        let arc = run_arc_elaboration(module, &mut func);
        let hf = run_handoff_lowering(module, &mut func);
        module.functions[idx] = func;

        total.cursor_sroa.cursors_replaced += cs.cursors_replaced;
        total.cursor_sroa.cursor_rc_ops_eliminated += cs.cursor_rc_ops_eliminated;
        total.cursor_sroa.scopes_elided += cs.scopes_elided;
        total.arc.copies_promoted_to_moves += arc.copies_promoted_to_moves;
        total.arc.rc_incs_inserted += arc.rc_incs_inserted;
        total.arc.rc_decs_inserted += arc.rc_decs_inserted;
        total.arc.drop_flags_materialized += arc.drop_flags_materialized;
        total.arc.replacements_ordered += arc.replacements_ordered;
        total.handoff.sites_lowered += hf.sites_lowered;
        total.handoff.aliases_retired += hf.aliases_retired;
        total.handoff.flushes_inserted += hf.flushes_inserted;
        total.handoff.make_shared_inserted += hf.make_shared_inserted;
        total.handoff.make_shared_leaves_inserted += hf.make_shared_leaves_inserted;
    }

    verify_module(module)?;
    Ok(total)
}
