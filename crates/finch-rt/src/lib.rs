//! Native M:N green-thread scheduler, ARC memory manager, CoW collections,
//! structured scopes, synchronization primitives, and non-blocking I/O runtime
//! for Finch.

#![cfg_attr(finch_sanitize = "address", feature(sanitize))]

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
pub mod stream;
pub mod sync;
mod trap;

#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;

pub use finch_abi::{ABI_VERSION, CallStatus, ObjHeader, SupportedTarget, TypeDesc};
