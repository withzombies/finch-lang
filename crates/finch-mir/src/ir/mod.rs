//! Core Mid-Level IR (MIR) data structures for Finch.

pub(crate) mod dataflow;
pub mod func;
pub mod layout;
pub mod module;
pub mod place;
pub mod release;
pub mod stmt;
pub mod term;
pub mod types;

pub use finch_sema::module_loader::{RustExecution, RustFunctionAbi, RustSlot};
pub use func::{
    BasicBlock, ExitActionMeta, HandoffArg, HandoffMeta, HandoffMode, LocalDecl, LocalKind,
    MirFunction, ScopeData,
};
pub use layout::{
    ClassDef, ClassKind, EnumDef, EnumShape, EnumVariantDef, FieldDef, OPT_NONE_TAG, OPT_SOME_TAG,
    ORDER_EQUAL_TAG, ORDER_GREATER_TAG, ORDER_LESS_TAG, OpaqueDef, RES_ERR_TAG, RES_OK_TAG,
    StructDef, WitnessTableDef,
};
pub use module::MirModule;
pub use place::{MirConst, Operand, Place, Projection};
pub use release::VisibleReleases;
pub use stmt::{AggregateKind, BinaryOp, Rvalue, Statement, StatementKind, UnaryOp};
pub use term::{MirCallee, Terminator, TerminatorKind, TrapReason};
pub use types::{
    BlockId, ClassId, ClosureAbi, EnumId, ExitActionId, FuncId, LocalId, MirType, OpaqueId,
    ScopeId, StructId, TraitId, WitnessTableId,
};
