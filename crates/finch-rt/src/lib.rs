//! Native M:N green-thread scheduler, ARC memory manager, CoW collections,
//! structured scopes, synchronization primitives, and non-blocking I/O runtime
//! for Finch.

#![cfg_attr(finch_sanitize = "address", feature(sanitize))]

// The attributes of exported functions, `runtime` and `builtin`.
#[macro_use]
extern crate finch_exports;

pub mod arc;
pub mod batteries;
pub mod batteries_sys;
pub mod codec;
pub mod collections;
pub mod core_io;
pub mod ffi;
pub mod io;
pub mod sched;
pub mod sched_bridge;
pub mod scope;
pub(crate) mod sharded;
pub mod stream;
pub mod sync;
pub mod test_case;
pub mod test_changes;
pub mod test_counts;
pub mod test_draws;
pub mod test_log;
pub mod test_memory;
mod trap;

#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;

/// Exists for its name, which holds a stamp of the runtime's sources. The
/// compiler reads the name in the archive's index and refuses another stamp.
// SAFETY: No other symbol has this prefix. Nothing reads the value.
#[unsafe(export_name = env!("FINCH_RUNTIME_SOURCES_SYMBOL"))]
pub static RUNTIME_SOURCES: u8 = 0;

pub use finch_abi::{ABI_VERSION, CallStatus, ObjHeader, SupportedTarget, TypeDesc};
