//! Bounded runtime checks. Run `scripts/verify-kani.sh` for the selected
//! symbolic proofs. The `kani-check` feature exercises concrete inputs.
//! Neither a tag nor a passing smoke test establishes a symbolic result.

#[cfg(all(feature = "kani-check", not(kani)))]
pub(crate) mod kani {
    #[inline]
    pub fn any<T: Default>() -> T {
        T::default()
    }

    #[inline]
    pub fn assume(_cond: bool) {}
}

pub mod actor_edges;
pub mod allocation;
pub mod arc;
pub mod array;
pub mod array_claims;
pub mod array_output;
pub mod batteries_crypto_regex;
pub mod batteries_sys;
#[cfg(any(kani, test))]
pub(crate) mod bounded;
pub mod claims;
pub mod codec_and_core_io;
pub mod codec_handles;
pub mod collections;
pub mod cycles;
pub mod dictionary;
pub mod ffi_and_io;
pub mod foreign_slots;
pub mod formatting;
#[cfg(any(kani, test))]
pub(crate) mod graph;
pub mod io_calls;
#[cfg(kani)]
mod leaf;
pub mod mega_arc_weak;
pub mod mega_collections_cow;
pub mod mega_sched_arm64;
pub mod mega_sync_protocols;
pub mod mega_utf8_codec;
pub mod mutex_abi;
pub mod network;
pub mod open_files;
pub mod publication;
pub mod retire;
pub mod ring_queue;
pub mod roots;
pub mod sched;
pub mod sched_x64;
pub mod scope_and_sync;
#[cfg(kani)]
pub(crate) mod serial;
pub mod set;
pub mod sqlite_rows;
pub mod storage;
pub mod string;
pub mod table;
pub mod task_contracts;
pub mod tbb_engine;
pub mod text;
pub mod uring;
pub mod weak;
pub mod worklist;

/// Executes all `finch-rt` Kani harnesses on default inputs for compile-time
/// type checking, Clippy linting, and Miri smoke verification under `--features kani-check`.
#[cfg(all(feature = "kani-check", not(kani)))]
pub fn run_all_kani_smoke_proofs() {
    actor_edges::smoke();
    allocation::smoke();
    arc::run_smoke_proofs();
    array::run_smoke_proofs();
    array_claims::smoke();
    array_output::smoke();
    batteries_crypto_regex::run_smoke_proofs();
    batteries_sys::run_smoke_proofs();
    claims::smoke();
    collections::run_smoke_proofs();
    cycles::run_smoke_proofs();
    dictionary::run_smoke_proofs();
    codec_and_core_io::run_smoke_proofs();
    codec_handles::smoke();
    ffi_and_io::run_smoke_proofs();
    foreign_slots::smoke();
    formatting::run_smoke_proofs();
    io_calls::smoke();
    network::run_smoke_proofs();
    open_files::smoke();
    publication::smoke();
    roots::smoke();
    text::run_smoke_proofs();
    retire::run_smoke_proofs();
    ring_queue::smoke();
    sched::run_smoke_proofs();
    sched_x64::run_smoke_proofs();
    scope_and_sync::run_smoke_proofs();
    set::run_smoke_proofs();
    storage::proof_buffer_storage_contract();
    string::smoke();
    table::smoke();
    task_contracts::run_smoke_proofs();
    tbb_engine::run_smoke_proofs();
    uring::run_smoke_proofs();
    weak::smoke();
    worklist::smoke();
}

#[cfg(all(test, feature = "kani-check", not(kani)))]
mod smoke_tests {
    use super::run_all_kani_smoke_proofs;

    #[test]
    fn kani_check_rt_smoke_proofs_pass() {
        run_all_kani_smoke_proofs();
    }
}
