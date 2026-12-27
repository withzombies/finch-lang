//! MIR optimization, ownership elaboration, and publication barrier passes.
//!
//! Check borrowed storage and publish actor fields before the ownership passes.
//! First, [`tail_loop`] turns calls into loops and [`recursion`] prepares the
//! functions that still call themselves to stop at their start. [`quiet`]
//! answers whether anything can look at storage while it has no value.
//! 1. [`cursor_sroa::run_cursor_sroa`] — scalar replacement of non-escaping
//!    `Range` and `Array` cursors (before ARC expansion).
//! 2. [`take`] — the last read of a field moves its collection out, so that
//!    a change of it finds one owner.
//! 3. [`borrow`] — which calls and variables read without a claim, see
//!    [`PipelineOptions::borrow`].
//! 4. [`arc_elaborate::run_arc_elaboration`] — last-use `Copy -> Move`,
//!    `RcInc`/`RcDec`, drop flags, and strict replacement ordering.
//! 5. [`handoff::run_handoff_lowering`] — pre-send alias retirement,
//!    conditional `FlushSuspects`, and `MakeShared`/`MakeSharedLeaves`.

pub mod arc_elaborate;
pub mod borrow;
pub mod cursor_sroa;
pub mod handoff;
mod last_use;
mod quiet;
pub mod recursion;
pub mod tail_loop;
mod take;

pub use arc_elaborate::{ArcElaborateStats, run_arc_elaboration};
pub use borrow::BorrowStats;
pub use cursor_sroa::{CursorSroaStats, run_cursor_sroa};
pub use handoff::{HandoffStats, run_handoff_lowering};
pub use quiet::{KeptValue, Noise};

use crate::ir::{MirFunction, MirModule, VisibleReleases};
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
    /// Calls and variables that read without a claim.
    pub borrow: BorrowStats,
    /// Parts of a local that the last read moved out.
    pub taken: usize,
}

/// Which calls lend an argument instead of handing over a claim on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub enum Borrow {
    /// None. Every function owns its arguments.
    Off,
    /// Calls of a known function that does not keep the argument, the
    /// receiver of a trait method, and the environment of a closure.
    #[default]
    All,
}

/// How to compile a complete module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineOptions {
    /// Replace cursors that do not escape by plain locals.
    pub optimize: bool,
    /// Which calls lend their arguments. Without any, only the last read of a
    /// field whose end can be seen moves its value.
    pub borrow: Borrow,
}

impl PipelineStats {
    fn add(
        &mut self,
        PipelineStats {
            cursor_sroa: cs,
            arc,
            handoff: hf,
            borrow,
            taken,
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
        self.taken += taken;
        self.borrow.parameters += borrow.parameters;
        self.borrow.locals += borrow.locals;
        self.borrow.entries += borrow.entries;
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
    let cursor_sroa = prepare(module, func, true);
    let arc = arc_elaborate::elaborate(module, func, &calls);
    let handoff = run_handoff_lowering(module, func);
    let stats = PipelineStats {
        cursor_sroa,
        arc,
        handoff,
        ..PipelineStats::default()
    };
    finish(stats, errors, verify_function(module, func))
}

/// Optimizes and verifies a complete module of unelaborated MIR.
pub fn run_module_pipeline(module: &mut MirModule) -> Result<PipelineStats, Vec<VerifyError>> {
    let options = PipelineOptions {
        optimize: true,
        borrow: Borrow::Off,
    };
    run_module_passes(module, options)
}

/// Compiles and verifies a complete module of unelaborated MIR.
pub fn run_module_passes(
    module: &mut MirModule,
    options: PipelineOptions,
) -> Result<PipelineStats, Vec<VerifyError>> {
    let mut stats = PipelineStats::default();
    let mut errors = Vec::new();
    // Passes read layout definitions and callee conventions, never another
    // function body. Put every body back before the final verifier runs.
    // The search for recursion between the two walks reads all of them.
    let mut functions = std::mem::take(&mut module.functions);
    for func in &mut functions {
        errors.extend(check_storage_borrows(module, func));
        tail_loop::run_tail_loops(module, func);
    }
    module.functions = functions;
    // Only calls that are still calls can make a function recursive.
    recursion::run_recursion_stops(module);
    quiet::run(module);
    let mut functions = std::mem::take(&mut module.functions);
    for func in &mut functions {
        stats.add(PipelineStats {
            cursor_sroa: prepare(module, func, options.optimize),
            ..PipelineStats::default()
        });
    }
    let borrows = options.borrow == Borrow::All;
    module.visible_releases = Some(VisibleReleases::of(module, &functions));
    // A program can see where an object with a `drop` method ends, so that is
    // the same with every option.
    module.lends_receivers = true;
    let parts = if borrows {
        take::Parts::All
    } else {
        take::Parts::WithVisibleEnd
    };
    stats.taken = take::run(module, &mut functions, parts);
    module.lends_receivers = borrows;
    if borrows {
        borrow::parameters(module, &mut functions, &mut stats.borrow);
    }
    let calls = CallConventions::of(&functions);
    for func in &mut functions {
        let promoted = last_use::move_last_uses(module, func, &calls);
        if borrows {
            stats.borrow.locals += borrow::locals(module, func);
        }
        stats.add(PipelineStats {
            arc: arc_elaborate::insert_claims(module, func, &calls, promoted),
            handoff: run_handoff_lowering(module, func),
            ..PipelineStats::default()
        });
    }
    module.functions = functions;
    finish(stats, errors, verify_module(module))
}

/// The passes that run before references are counted.
fn prepare(module: &MirModule, func: &mut MirFunction, optimize: bool) -> CursorSroaStats {
    handoff::publish_initial_state(module, func);
    if optimize {
        run_cursor_sroa(module, func)
    } else {
        CursorSroaStats::default()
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
