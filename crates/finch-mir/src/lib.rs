//! Mid-level IR (MIR), control-flow lowering, cursor SROA, ARC elaboration,
//! pre-send publication barriers, and MIR verifier for Finch.
//!
//! Populated in Wave 2 by the MIR worker.

pub use finch_abi::CallStatus;
pub use finch_diagnostics::Span;
