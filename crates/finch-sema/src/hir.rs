//! Typed High-Level Intermediate Representation (HIR) produced by `finch-sema`
//! for direct Wave 2.5 HIR -> MIR lowering without re-resolving names, labels,
//! associated types, traits, captures, or derived methods.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::Span;
use finch_syntax::ast::{AssignOp, BinaryOp, UnaryOp};
use serde::{Deserialize, Serialize};

use crate::ids::{
    CallableKey, ClosureId, ConformanceId, DefId, LocalId, ModuleId, PackageId, TypeParamId,
};
use crate::ty::{IntKind, Ty};

/// Visibility of a semantic declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Vis {
    Private,
    Pub,
}

impl Vis {
    pub const fn is_pub(self) -> bool {
        matches!(self, Self::Pub)
    }
}

/// Compile-time constant value produced by the constant expression evaluator
/// for default arguments and module `let` bindings (`guide/src/basics.md`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConstValue {
    Void,
    Bool(bool),
    Int {
        kind: IntKind,
        value: i128,
    },
    FloatBits(u64),
    String(String),
    Tuple(Vec<ConstValue>),
    Nil,
    /// Direct `Atomic(init)` module constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
    ModuleAtomic {
        init: i64,
    },
    /// Direct `Service<State>()` module constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
    ModuleService {
        state_ty: Ty,
    },
}

/// Inferred sharing and cycle reachability facts for a nominal type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TypeFacts {
    /// Whether concrete instantiations with `Send` type parameters satisfy `Send`.
    pub is_send: bool,
    /// Indices of generic type parameters that must satisfy `Send` for this type
    /// to satisfy `Send` (conditional `Send` derivation).
    pub send_conditional_params: Vec<usize>,
    /// Whether this type can directly form a strong reference cycle.
    pub can_cycle: bool,
    /// Whether this type can transitively reach a cyclic object.
    pub reaches_cycle: bool,
    /// Whether this type has a user-defined `Drop` hook (or trusted resource destructor).
    pub has_drop: bool,
    /// Human-readable reason explaining why `Send` was not derived.
    pub non_send_reason: Option<String>,
    /// Field path explaining why `reaches_cycle` is `true` (used in `Drop` diagnostics).
    pub cycle_path: Vec<String>,
}

/// Maximum number of times a callback parameter may be invoked (`guide/src/functions-and-closures.md#closures`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MaxInvocations {
    /// Callback is never invoked.
    Zero,
    /// Callback is invoked at most once across all paths and aliases.
    ZeroOrOne,
    /// Callback may be invoked more than once (loops, aliases, repeated calls, unknown).
    #[default]
    Many,
}

impl MaxInvocations {
    /// Combines two sequential invocation counts (`a` followed by `b`).
    pub const fn seq(self, other: Self) -> Self {
        match (self, other) {
            (Self::Zero, x) | (x, Self::Zero) => x,
            _ => Self::Many,
        }
    }

    /// Combines two mutually exclusive branch invocation counts (`if`/`else`).
    pub const fn branch_max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Many, _) | (_, Self::Many) => Self::Many,
            (Self::ZeroOrOne, _) | (_, Self::ZeroOrOne) => Self::ZeroOrOne,
            (Self::Zero, Self::Zero) => Self::Zero,
        }
    }
}

/// Inferred interprocedural summary for one function/method parameter (`guide/src/functions-and-closures.md#closures`, `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ParamSummary {
    /// Whether a closure passed to this parameter can outlive the call.
    pub escapes: bool,
    /// Whether a closure or value passed here can run on / cross to another task.
    pub crosses_task: bool,
    /// Maximum number of times a callback passed here may be invoked.
    pub max_invocations: MaxInvocations,
    /// Whether this parameter forwards to the `onExit:` slot of prelude `scoped`.
    pub forwards_scoped_exit_arg: bool,
    /// Whether this parameter requires a value-level shareable stored closure (e.g. `pair(_ job: Job)`).
    pub requires_shareable_arg: bool,
    /// Whether this parameter's closure environment may be retained in the function's return value.
    pub retains_env_in_return: bool,
    /// Human-readable trace of why `crosses_task` / `escapes` / `Many` / `onExit` was inferred.
    pub trace: Vec<String>,
}

/// Concrete reason why a function or exit action fails bounded/non-suspending exit checks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExitViolationKind {
    Parks,
    BlocksWorker,
    SpawnsChild,
    PropagatesError,
    UnboundedLoop,
    Recursion,
    OpenTraitCall,
    UnknownCallback,
    UnverifiedFfi,
    UnboundedCollectionDrop,
    PendingParLetJoin,
    DropSelfResurrection,
}

/// One traced violation recorded in [`ExitEffectSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitViolationReason {
    pub kind: ExitViolationKind,
    pub detail: String,
    pub call_chain: Vec<String>,
}

/// Inferred interprocedural exit-action safety summary for a function or closure (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExitEffectSummary {
    pub can_park: bool,
    pub can_block: bool,
    pub can_spawn: bool,
    pub can_propagate_error: bool,
    pub unbounded_work: bool,
    pub unbounded_drop: bool,
    pub unknown_call: bool,
    /// Whether this function is an audited runtime primitive exempt from body inspection.
    pub audited_safe: bool,
    pub reasons: Vec<ExitViolationReason>,
}

impl ExitEffectSummary {
    /// Returns `true` if calling this function is legal inside `onExit` and `Drop.drop`.
    pub const fn is_exit_safe(&self) -> bool {
        if self.audited_safe {
            return true;
        }
        !self.can_park
            && !self.can_block
            && !self.can_spawn
            && !self.can_propagate_error
            && !self.unbounded_work
            && !self.unbounded_drop
            && !self.unknown_call
    }

    /// Merges callee effects into `self`, prefixing `caller_name` onto each call chain.
    pub fn merge_from(&mut self, callee: &Self, caller_name: &str) -> bool {
        if callee.audited_safe {
            return false;
        }
        let mut changed = false;
        macro_rules! or_flag {
            ($field:ident) => {
                if callee.$field && !self.$field {
                    self.$field = true;
                    changed = true;
                }
            };
        }
        or_flag!(can_park);
        or_flag!(can_block);
        or_flag!(can_spawn);
        or_flag!(can_propagate_error);
        or_flag!(unbounded_work);
        or_flag!(unbounded_drop);
        or_flag!(unknown_call);

        for r in &callee.reasons {
            let mut chain = vec![caller_name.to_string()];
            chain.extend(r.call_chain.iter().cloned());
            if !self
                .reasons
                .iter()
                .any(|existing| existing.kind == r.kind && existing.detail == r.detail)
            {
                self.reasons.push(ExitViolationReason {
                    kind: r.kind.clone(),
                    detail: r.detail.clone(),
                    call_chain: chain,
                });
                changed = true;
            }
        }
        changed
    }
}

/// Complete semantic checking output for a package.
#[derive(Debug, Clone)]
pub struct TypedPackage {
    pub package_id: PackageId,
    pub package_name: String,
    pub root_module: ModuleId,
    pub modules: BTreeMap<ModuleId, HirModule>,
    /// Canonical names of all definitions (user + well-known) for diagnostics and lowering.
    pub def_names: HashMap<DefId, String>,
    /// Derived sharing & cycle facts keyed by nominal type [`DefId`].
    pub type_facts: HashMap<DefId, TypeFacts>,
    /// All resolved trait conformances (handwritten + compiler-synthesized).
    pub conformances: Vec<HirConformance>,
    /// Inferred per-parameter callback summaries keyed by function/method [`DefId`].
    pub callback_summaries: HashMap<DefId, Vec<ParamSummary>>,
    /// Inferred exit-safety summaries keyed by function/method [`DefId`].
    pub exit_summaries: HashMap<DefId, ExitEffectSummary>,
    /// Diagnostic & scaling metrics collected during semantic analysis.
    pub metrics: SemaMetrics,
}

impl TypedPackage {
    /// Looks up the human-readable name of a [`DefId`].
    pub fn def_name(&self, id: DefId) -> String {
        self.def_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("{id}"))
    }

    /// Formats a [`Ty`] using canonical definition names from this package.
    pub fn display_ty(&self, ty: &Ty) -> String {
        ty.display_with(&|d| self.def_name(d))
    }
}

/// Counters and metrics recorded during semantic checking (including local
/// associated-type inference scaling metrics from historical design archive: `book/plan.md`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemaMetrics {
    /// Number of times associated-type bindings were inferred for a conformance.
    /// Must equal the number of conformances checked, independent of call-site count.
    pub assoc_binding_computations: usize,
    /// Number of projection cache hits during constraint/type checking.
    pub assoc_projection_cache_hits: usize,
    /// Number of compiler-synthesized trait implementations inserted.
    pub synthesized_impl_count: usize,
}

/// One typed Finch module (corresponding to one directory or single-file root).
#[derive(Debug, Clone)]
pub struct HirModule {
    pub id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub imports: Vec<ModuleId>,
    pub structs: Vec<HirStruct>,
    pub classes: Vec<HirClass>,
    pub enums: Vec<HirEnum>,
    pub traits: Vec<HirTrait>,
    pub type_aliases: Vec<HirTypeAlias>,
    pub impls: Vec<HirImpl>,
    pub functions: Vec<HirFunction>,
    pub module_lets: Vec<HirModuleLet>,
    /// Prelude names consulted during name resolution (for incremental invalidation).
    pub consulted_prelude_names: Vec<String>,
}

/// Generic type parameter declaration in HIR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirGenericParam {
    pub id: TypeParamId,
    pub name: String,
    pub bounds: Vec<DefId>,
}

/// Trailing `where` constraint in HIR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirWherePredicate {
    Equal { lhs: Ty, rhs: Ty },
    Bound { ty: Ty, trait_def: DefId },
}

/// Stored field declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirField {
    pub index: usize,
    pub name: String,
    pub vis: Vis,
    pub is_var: bool,
    pub is_weak: bool,
    pub ty: Ty,
    pub has_default: bool,
    pub default_const: Option<ConstValue>,
    pub default_expr: Option<HirExpr>,
    pub span: Span,
}

/// Read-only computed property in HIR.
#[derive(Debug, Clone)]
pub struct HirComputedProp {
    pub def_id: DefId,
    pub name: String,
    pub vis: Vis,
    pub ty: Ty,
    pub body: HirBlock,
    pub locals: Vec<HirLocal>,
    pub span: Span,
}

/// Synthesized memberwise `init` and `copy` metadata on a `struct`.
#[derive(Debug, Clone)]
pub struct SynthesizedStructOps {
    /// DefId for synthesized memberwise `init` (if no explicit `init` exists).
    pub init_def: DefId,
    /// DefId for synthesized `copy(...)` (if no explicit `init` exists).
    pub copy_def: DefId,
    /// Visibility inferred by the 3-part rule (`guide/src/structs-and-classes.md#visibility-rules-for-generated-operations`).
    pub vis: Vis,
    /// Field indices exposed in public `init`/`copy` signatures (omitting private fields).
    pub public_field_indices: Vec<usize>,
}

/// Typed `struct` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirStruct {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub fields: Vec<HirField>,
    pub computed_props: Vec<HirComputedProp>,
    pub synthesized_ops: Option<SynthesizedStructOps>,
    pub has_explicit_init: bool,
    pub span: Span,
}

/// Typed `class` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirClass {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub fields: Vec<HirField>,
    pub computed_props: Vec<HirComputedProp>,
    /// Synthesized module-private memberwise `init` (if no explicit `init` exists).
    pub synthesized_init: Option<DefId>,
    pub has_explicit_init: bool,
    pub span: Span,
}

/// Single variant of an `enum` in HIR.
#[derive(Debug, Clone)]
pub struct HirEnumCase {
    pub tag: u32,
    pub name: String,
    pub payload: Vec<Ty>,
    pub span: Span,
}

/// Typed `enum` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirEnum {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub cases: Vec<HirEnumCase>,
    pub span: Span,
}

/// Associated type requirement on a `trait` in HIR.
#[derive(Debug, Clone)]
pub struct HirAssocType {
    pub def_id: DefId,
    pub name: String,
    pub bounds: Vec<DefId>,
    pub span: Span,
}

/// Typed `trait` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirTrait {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub supertraits: Vec<DefId>,
    pub assoc_types: Vec<HirAssocType>,
    pub methods: Vec<HirFunction>,
    pub span: Span,
}

/// Typed `typealias` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirTypeAlias {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub target: Ty,
    pub span: Span,
}

/// Typed `impl` block (inherent or trait conformance).
#[derive(Debug, Clone)]
pub struct HirImpl {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub generics: Vec<HirGenericParam>,
    pub trait_def: Option<DefId>,
    pub target_ty: Ty,
    pub where_predicates: Vec<HirWherePredicate>,
    pub methods: Vec<HirFunction>,
    pub is_synthesized: bool,
    pub span: Span,
}

/// Resolved trait conformance entry stored in [`TypedPackage::conformances`].
#[derive(Debug, Clone)]
pub struct HirConformance {
    pub id: ConformanceId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub trait_def: DefId,
    pub target_ty: Ty,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    /// Inferred associated type bindings keyed by associated type name (`"Item" -> Ty::Int`).
    pub assoc_bindings: BTreeMap<String, Ty>,
    /// Selected method implementation [`DefId`] for each trait requirement [`CallableKey`]
    /// (pointing either to an `impl` method or the trait's default method).
    pub method_impls: BTreeMap<CallableKey, DefId>,
    pub is_synthesized: bool,
    pub span: Span,
}

/// Module-level `let` binding in HIR (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
#[derive(Debug, Clone)]
pub struct HirModuleLet {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub ty: Ty,
    pub const_val: Option<ConstValue>,
    pub init: HirExpr,
    pub span: Span,
}

/// Parameter of a function, method, or initializer in HIR.
#[derive(Debug, Clone)]
pub struct HirParam {
    pub local_id: LocalId,
    pub ext_label: Option<String>,
    pub int_name: String,
    pub ty: Ty,
    pub is_sending: bool,
    pub is_variadic: bool,
    pub has_default: bool,
    pub default_const: Option<ConstValue>,
    pub span: Span,
}

/// Local variable / binding slot in a function body.
#[derive(Debug, Clone)]
pub struct HirLocal {
    pub id: LocalId,
    pub name: String,
    pub ty: Ty,
    pub is_var: bool,
    pub is_param: bool,
    pub is_self: bool,
    pub is_sending: bool,
    pub is_par_let: bool,
    pub par_let_propagates: bool,
    /// True if an escaping same-task closure mutably captures this `var` slot.
    pub needs_mutable_box: bool,
    pub span: Span,
}

/// Kind of function/method represented by a [`HirFunction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FuncKind {
    Free,
    InherentMethod,
    StaticMethod,
    Init,
    TraitRequirement,
    TraitDefault,
    TraitImplMethod,
    SynthesizedInit,
    SynthesizedCopy,
    SynthesizedTraitMethod,
}

/// Typed function, method, or initializer in HIR.
#[derive(Debug, Clone)]
pub struct HirFunction {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub kind: FuncKind,
    pub name: String,
    pub callable_key: CallableKey,
    pub vis: Vis,
    pub is_test: bool,
    pub is_static: bool,
    pub owner_ty: Option<Ty>,
    pub trait_def: Option<DefId>,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<HirParam>,
    pub ret_ty: Ty,
    pub ret_sending: bool,
    pub locals: Vec<HirLocal>,
    pub body: Option<HirBlock>,
    pub span: Span,
}

/// Typed block `{ stmts... }`.
#[derive(Debug, Clone)]
pub struct HirBlock {
    pub stmts: Vec<HirStmt>,
    /// Optional implicit trailing return expression (Finch's single-expression form).
    pub tail_expr: Option<Box<HirExpr>>,
    pub ty: Ty,
    pub span: Span,
}

/// Typed statement in HIR.
#[derive(Debug, Clone)]
pub struct HirStmt {
    pub kind: HirStmtKind,
    pub span: Span,
}

/// Statement kinds in HIR.
#[derive(Debug, Clone)]
pub enum HirStmtKind {
    Let {
        pattern: HirPattern,
        init: Option<HirExpr>,
    },
    Var {
        pattern: HirPattern,
        init: Option<HirExpr>,
    },
    ParLet {
        local: LocalId,
        init: HirExpr,
        propagates: bool,
        propagate_span: Option<Span>,
    },
    Assign {
        target: HirAssignTarget,
        op: AssignOp,
        value: HirExpr,
    },
    Return(Option<HirExpr>),
    Guard {
        conditions: Vec<HirCondition>,
        else_body: HirBlock,
    },
    While {
        conditions: Vec<HirCondition>,
        body: HirBlock,
    },
    For {
        pattern: HirPattern,
        iterable: Box<HirExpr>,
        /// Resolved `Iterable.cursor(in:)` conformance & method target.
        iterable_conformance: Option<ConformanceId>,
        cursor_ty: Ty,
        item_ty: Ty,
        body: HirBlock,
    },
    Break,
    Continue,
    Expr(HirExpr),
}

/// Typed assignment destination.
#[derive(Debug, Clone)]
pub enum HirAssignTarget {
    Local(LocalId),
    Field {
        receiver: Box<HirExpr>,
        field_index: usize,
        field_name: String,
        is_class_field: bool,
        is_weak: bool,
    },
    Index {
        receiver: Box<HirExpr>,
        index: Box<HirExpr>,
        is_dict: bool,
    },
    Wildcard,
    Tuple(Vec<HirAssignTarget>),
}

/// Typed condition inside `if`, `guard`, or `while`.
#[derive(Debug, Clone)]
pub enum HirCondition {
    Expr(HirExpr),
    Let { local: LocalId, value: HirExpr },
    Case { pattern: HirPattern, value: HirExpr },
}

/// Typed pattern in HIR.
#[derive(Debug, Clone)]
pub struct HirPattern {
    pub kind: HirPatternKind,
    pub ty: Ty,
    pub span: Span,
}

/// Typed pattern literal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HirPatLiteral {
    Int(i128),
    FloatBits(u64),
    Bool(bool),
    String(String),
    Nil,
}

/// Pattern kinds in HIR.
#[derive(Debug, Clone)]
pub enum HirPatternKind {
    Wildcard,
    Binding(LocalId),
    Literal(HirPatLiteral),
    Tuple(Vec<HirPattern>),
    EnumCase {
        enum_def: DefId,
        tag: u32,
        case_name: String,
        args: Vec<HirPattern>,
    },
    Or(Vec<HirPattern>),
    Error,
}

/// Typed `match` arm.
#[derive(Debug, Clone)]
pub struct HirMatchArm {
    pub pattern: HirPattern,
    pub guard: Option<HirExpr>,
    pub body: HirExpr,
    pub span: Span,
}

/// How a closure captures an outer local variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureMode {
    /// Immutable value copy / snapshot at closure creation or child admission.
    ByValueSnapshot,
    /// Shared task-local heap box for a mutable `var` captured by a same-task closure.
    SharedMutableBox,
    /// Lazy first-read join slot for a `par let` binding (resolved before escape/cross-task handoff).
    LazyParLetJoin { par_local: LocalId },
    /// Exclusive `sending` transfer consumed by a single-invocation closure.
    ConsumingSend,
}

/// Single resolved capture on a closure expression.
#[derive(Debug, Clone)]
pub struct HirClosureCapture {
    pub local: LocalId,
    pub name: String,
    pub ty: Ty,
    pub mode: CaptureMode,
    pub is_mutated: bool,
    pub is_consumed: bool,
    pub span: Span,
}

/// Resolved target of a function or method call in HIR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallTarget {
    /// Direct call to a free function, inherent method, static method, or constructor.
    Direct { def_id: DefId, type_args: Vec<Ty> },
    /// Call to a concrete trait conformance method (monomorphized or direct).
    TraitConformance {
        conformance: ConformanceId,
        trait_def: DefId,
        method_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Call on a generic type parameter bounded by `trait_def`.
    GenericTrait {
        trait_def: DefId,
        method_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Dynamic dispatch through an existential witness table (`any Trait`).
    ExistentialWitness {
        trait_def: DefId,
        method_def: DefId,
        witness_slot: usize,
    },
    /// Synthesized struct memberwise constructor.
    StructInit {
        struct_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Synthesized class memberwise constructor.
    ClassInit {
        class_def: DefId,
        type_args: Vec<Ty>,
    },
    /// Synthesized struct `copy(...)` with field indices supplied by arguments.
    StructCopy {
        struct_def: DefId,
        supplied_fields: Vec<usize>,
    },
    /// Enum variant constructor (`.ok(x)`, `Lookup.stale(a, b)`).
    EnumVariant { enum_def: DefId, tag: u32 },
    /// Indirect call through a closure or function value expression.
    Indirect,
    /// External Rust FFI call imported from a binding summary.
    ExternalFfi {
        module_id: ModuleId,
        c_symbol: String,
        is_blocking: bool,
    },
    /// Unresolved / erroneous call target.
    Error,
}

/// Typed expression in HIR carrying its resolved [`Ty`] and [`Span`].
#[derive(Debug, Clone)]
pub struct HirExpr {
    pub kind: HirExprKind,
    pub ty: Ty,
    pub span: Span,
}

/// Segment of an interpolated string in HIR.
#[derive(Debug, Clone)]
pub enum HirStringPart {
    Literal(String),
    Expr(Box<HirExpr>),
}

/// Expression kinds in HIR.
#[derive(Debug, Clone)]
pub enum HirExprKind {
    IntLit {
        value: i128,
        kind: IntKind,
    },
    FloatLit(f64),
    BoolLit(bool),
    NilLit,
    StringLit(String),
    InterpolatedString(Vec<HirStringPart>),
    Local(LocalId),
    ModuleLet(DefId),
    /// Reference to a named function or method selector as a value (`scoped(_:onExit:)`, `makeCache`).
    FuncRef {
        def_id: DefId,
        receiver: Option<Box<HirExpr>>,
        type_args: Vec<Ty>,
    },
    Tuple(Vec<HirExpr>),
    ArrayLit(Vec<HirExpr>),
    DictLit(Vec<(HirExpr, HirExpr)>),
    Unary {
        op: UnaryOp,
        operand: Box<HirExpr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<HirExpr>,
        rhs: Box<HirExpr>,
    },
    FieldAccess {
        receiver: Box<HirExpr>,
        field_index: usize,
        field_name: String,
        is_class_field: bool,
        is_weak: bool,
    },
    ComputedPropAccess {
        receiver: Box<HirExpr>,
        prop_def: DefId,
    },
    TupleIndex {
        receiver: Box<HirExpr>,
        index: u32,
    },
    OptionalChainField {
        receiver: Box<HirExpr>,
        field_index: usize,
        field_name: String,
        is_class_field: bool,
        is_weak: bool,
        flattens_optional: bool,
    },
    OptionalChainTupleIndex {
        receiver: Box<HirExpr>,
        index: u32,
        flattens_optional: bool,
    },
    OptionalChainCall {
        receiver: Box<HirExpr>,
        target: CallTarget,
        args: Vec<HirExpr>,
        flattens_optional: bool,
    },
    Call {
        callee: Option<Box<HirExpr>>,
        receiver: Option<Box<HirExpr>>,
        target: CallTarget,
        args: Vec<HirExpr>,
    },
    Index {
        receiver: Box<HirExpr>,
        index: Box<HirExpr>,
        is_dict: bool,
    },
    Propagate(Box<HirExpr>),
    ForceUnwrap(Box<HirExpr>),
    EnumUnit {
        enum_def: DefId,
        tag: u32,
    },
    BoxExistential {
        inner: Box<HirExpr>,
        conformance: Option<ConformanceId>,
    },
    Closure {
        id: ClosureId,
        params: Vec<HirParam>,
        ret_ty: Ty,
        locals: Vec<HirLocal>,
        captures: Vec<HirClosureCapture>,
        body: HirBlock,
        /// Filled in by `closures.rs`: whether this closure crosses tasks or escapes.
        escapes: bool,
        crosses_task: bool,
        /// Pending `par let` locals that must be joined before this closure leaves its scope.
        forced_par_joins: Vec<LocalId>,
    },
    Block(HirBlock),
    If {
        conditions: Vec<HirCondition>,
        then_branch: HirBlock,
        else_branch: Option<Box<HirExpr>>,
    },
    Match {
        subject: Box<HirExpr>,
        arms: Vec<HirMatchArm>,
    },
    Expect {
        expr: Box<HirExpr>,
        source_text: String,
    },
    Error,
}
