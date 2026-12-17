//! Native M:N green-thread scheduler, ARC memory manager, CoW collections,
//! structured scopes, synchronization primitives, and non-blocking I/O runtime
//! for Finch.
//!
//! Populated in Wave 1 by the runtime workers.

pub use finch_abi::{ABI_VERSION, CallStatus, ObjHeader, SupportedTarget, TypeDesc};

pub mod ffi;
pub mod io;
pub mod sched;
