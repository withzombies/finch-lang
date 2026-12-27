//! Mid-level IR (MIR), structured lowering builders, cursor SROA, ARC
//! ownership elaboration, pre-send publication barriers, deterministic
//! pretty-printer, and formal CFG dataflow verifier for Finch.
//!
//! See `guide/src/green-threads.md`, `guide/src/isolation-and-sending.md`,
//! `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! and `guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop`
//! for language semantics (and the historical design archive `book/mir.md`,
//! `book/cranelift.md`, `book/memory.md`, `book/handoff.md` for internal
//! MIR/Cranelift compiler notes).

pub mod builder;
mod captured;
mod emit;
pub mod ir;
pub mod lower_hir;
pub mod passes;
pub mod pretty;
pub mod verify;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

pub use builder::{
    AcquireSpec, MirBuilder, ParLetPropagateErr, ParLetSlot, ParLetSpec, ScopedBodyTargets,
    ScopedResult, ScopedSpec,
};
pub use captured::TaskCaptures;
pub use finch_abi::CallStatus;
pub use finch_diagnostics::Span;
pub use ir::{
    AggregateKind, BasicBlock, BinaryOp, BlockId, ClassDef, ClassId, ClassKind, ClosureAbi,
    EnumDef, EnumId, EnumShape, EnumVariantDef, ExitActionId, ExitActionMeta, FieldDef, FuncId,
    HandoffArg, HandoffMeta, HandoffMode, LocalDecl, LocalId, LocalKind, MirCallee, MirConst,
    MirFunction, MirModule, MirType, OpaqueDef, OpaqueId, Operand, Place, Projection, Rvalue,
    ScopeData, ScopeId, Statement, StatementKind, StructDef, StructId, Terminator, TerminatorKind,
    TraitId, TrapReason, UnaryOp, WitnessTableDef, WitnessTableId,
};
pub use ir::{
    OPT_NONE_TAG, OPT_SOME_TAG, ORDER_EQUAL_TAG, ORDER_GREATER_TAG, ORDER_LESS_TAG, RES_ERR_TAG,
    RES_OK_TAG,
};
pub use lower_hir::{LowerOptions, VerifiedModule, lower_typed_package};
pub use passes::{
    ArcElaborateStats, Borrow, BorrowStats, CursorSroaStats, HandoffStats, KeptValue, Noise,
    PipelineOptions, PipelineStats, run_arc_elaboration, run_cursor_sroa, run_function_pipeline,
    run_handoff_lowering, run_module_passes, run_module_pipeline,
};
pub use pretty::{
    format_const, format_function, format_module, format_operand, format_place, format_rvalue,
    format_statement, format_terminator, format_type,
};
pub use verify::{
    VerifyError, VerifyErrorKind, verify_function, verify_function_diagnostics, verify_module,
};
