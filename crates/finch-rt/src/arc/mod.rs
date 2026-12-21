//! Automatic Reference Counting (ARC), weak control blocks, iterative heap
//! destruction worklist, publication promotion, lazy CoW demotion, per-task
//! Bacon–Rajan cycle collection, and heap outcome records.

// Only the last owner calls this, immediately after its release RMW
// changed the count to zero. ThreadSanitizer cannot see a standalone
// acquire fence. As in Rust's Arc, acquire the same release sequence
// with a load of the zero count in instrumented builds.
macro_rules! acquire_final_release {
    ($counter:expr) => {{
        #[cfg(finch_sanitize = "thread")]
        let _ = $counter.load(std::sync::atomic::Ordering::Acquire);
        #[cfg(not(finch_sanitize = "thread"))]
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
    }};
}

pub(crate) mod actors;
pub(crate) mod claim;
pub mod cycles;
pub mod header;
pub mod outcome;
pub(crate) mod publication;
pub(crate) mod retire;
pub mod rt_handle;
pub mod weak;
pub mod worklist;

pub use cycles::{
    DEFAULT_CYCLE_THRESHOLD, TaskSuspectList, collect_cycles_current, flush_suspects_current,
    is_sweeping_current, rt_collect_cycles, rt_flush_suspects, suspect_count_current,
    with_current_suspects,
};
pub use header::{
    TelemetrySnapshot, alloc_obj_local, alloc_obj_shared, live_allocations,
    register_variable_storage_free_hook, rt_alloc_obj, rt_dealloc_obj, rt_make_shared,
    rt_make_shared_leaves, rt_rc_dec, rt_rc_dec_acyclic, rt_rc_dec_cyclic, rt_rc_inc,
    rt_rc_is_unique, total_allocations, total_deallocations, total_demotions, total_drops,
    try_demote_unique_cow_buffer,
};
pub use outcome::{live_outcomes, outcome_payload_ptr, rt_outcome_free, rt_outcome_new};
pub use weak::{
    WeakControlBlock, live_weak_blocks, rt_weak_clear, rt_weak_destroy, rt_weak_load, rt_weak_store,
};
