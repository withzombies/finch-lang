//! Typed High-Level Intermediate Representation (HIR) produced by `finch-sema`
//! for direct Wave 2.5 HIR -> MIR lowering without re-resolving names, labels,
//! associated types, traits, captures, or derived methods.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{BytePos, Span};
pub use finch_syntax::ast::{AssignOp, BinaryOp, CheckKind, TypeDeclKind, UnaryOp};
use finch_syntax::ast::{CallArg, Ident, TestOptions};
use serde::{Deserialize, Serialize};

use crate::collect::FuncSig;
use crate::first_stores::FirstStore;
use crate::ids::{
    CallableKey, ClosureId, ConformanceId, DefId, LocalId, ModuleId, PackageId, TypeParamId,
};
use crate::infer::properties::BuiltinProperty;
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
    /// The use supplies the element type, also when the list is empty.
    Array(Vec<ConstValue>),
    /// Entries in source order. A later duplicate key replaces an earlier one.
    Dict(Vec<(ConstValue, ConstValue)>),
    /// Every field, including those that took their default.
    Struct {
        struct_def: DefId,
        parts: ConstParts,
    },
    /// A case without values.
    EnumUnit {
        enum_def: DefId,
        tag: u32,
    },
    /// A case with values. `.some(x)` is an `OptionalSome`.
    EnumCase {
        enum_def: DefId,
        tag: u32,
        parts: ConstParts,
    },
    /// Direct `Atomic(init)` module constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
    ModuleAtomic {
        init: i64,
    },
    /// Direct `Service<State>()` module constructor (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).
    ModuleService {
        state_ty: Ty,
    },
    /// Keep every layer, including the distinction between .some(nil) and nil.
    OptionalSome(Box<ConstValue>),
    /// The only constant set. The use supplies the element type.
    EmptySet,
}

/// The values in a struct or an enum case. The declared types let any module
/// rebuild the value without the declaration: the arguments of the final type
/// replace `params` in them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConstParts {
    pub params: Vec<TypeParamId>,
    pub values: Vec<(Ty, ConstValue)>,
}

impl ConstParts {
    /// Expressions for the values inside `ty`, a use of the declared type.
    fn rebuild(
        &self,
        ty: &Ty,
        span: Span,
        build: fn(&ConstValue, Ty, Span) -> HirExpr,
    ) -> Vec<HirExpr> {
        let args = ty.nominal_args();
        let subst = self.params.iter().copied().zip(args).collect();
        self.values
            .iter()
            .map(|(ty, value)| build(value, ty.substitute(&subst, None), span))
            .collect()
    }
}

impl ConstValue {
    /// The values directly inside this one.
    pub fn children(&self) -> Vec<&Self> {
        match self {
            Self::Tuple(items) | Self::Array(items) => items.iter().collect(),
            Self::Dict(entries) => entries.iter().flat_map(|(k, v)| [k, v]).collect(),
            Self::Struct { parts, .. } | Self::EnumCase { parts, .. } => {
                parts.values.iter().map(|(_, value)| value).collect()
            }
            Self::OptionalSome(value) => vec![value],
            _ => Vec::new(),
        }
    }
}

/// When a declared type is `Send`. The declaration alone gives no yes or no:
/// a generic type that stores its parameter depends on the argument.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SendCondition {
    #[default]
    Never,
    Always,
    /// If the arguments at these places are, which are the ones it stores.
    IfArguments(Vec<usize>),
}

impl SendCondition {
    /// For a type that can be `Send` and stores the parameters `stored`.
    pub fn if_arguments(stored: Vec<usize>) -> Self {
        if stored.is_empty() {
            Self::Always
        } else {
            Self::IfArguments(stored)
        }
    }

    /// Whether the type is `Send` with `args`. An argument that is missing
    /// does not count: the audit of the guide's table asks without any, which
    /// leaves the type's own storage to decide.
    pub fn holds_for(&self, args: &[Ty], mut is_send: impl FnMut(&Ty) -> bool) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::IfArguments(stored) => {
                let mut stored = stored.iter();
                stored.all(|&index| args.get(index).is_none_or(&mut is_send))
            }
        }
    }
}

/// Inferred sharing and cycle reachability facts for a nominal type (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TypeFacts {
    /// An isolated value can change tasks under exclusive ownership.
    #[serde(default)]
    pub can_transfer: bool,
    /// Read through [`TypeFacts::send_condition`]. Whether a type with its
    /// arguments is `Send` is a question for [`crate::traits::is_ty_send`] or,
    /// after the checks, [`crate::traits::is_concrete_ty_send`].
    send: SendCondition,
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

impl TypeFacts {
    pub fn new(send: SendCondition) -> Self {
        Self {
            send,
            ..Self::default()
        }
    }

    /// When the type is `Send`, for a text or a rule about its declaration.
    pub const fn send_condition(&self) -> &SendCondition {
        &self.send
    }
}

/// Maximum number of times a callback parameter may be invoked (`guide/src/functions-and-closures.md#closures`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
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

/// The strongest callback obligation among all uses of a parameter.
/// Sending the entire value also requires any elements to be shareable.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub enum ShareRequirement {
    #[default]
    Local,
    Elements,
    Value,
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
    /// A reduction can pass this callback's result to its first parameter
    /// on a subsequent iteration, including through a generic wrapper.
    #[serde(default)]
    pub feeds_result_back: bool,
    /// What a caller must prove before supplying a callback or collection.
    #[serde(default)]
    pub required_sharing: ShareRequirement,
    /// Whether another task can use part of this argument. Passing it to an
    /// unknown function requires sharing too, but does not set this.
    #[serde(default)]
    pub reaches_task: bool,
    /// Whether this callback can receive a value whose environment nobody
    /// checked, or is kept where its later calls are unknown.
    #[serde(default)]
    pub called_unchecked: bool,
    /// Whether this parameter's closure environment may be retained in the function's return value.
    pub retains_env_in_return: bool,
    /// Human-readable trace of why `crosses_task` / `escapes` / `Many` / `onExit` was inferred.
    pub trace: Vec<String>,
}

impl ParamSummary {
    /// Only element use can leave the containing cursor on its owner task.
    pub fn requires_shared_value(&self) -> bool {
        self.crosses_task || self.required_sharing == ShareRequirement::Value
    }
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
            let existing = self.reasons.iter_mut().find(|old| {
                // Every member of a recursive component already has a
                // direct witness. Keep one shortest path to recursion.
                old.kind == r.kind
                    && (r.kind == ExitViolationKind::Recursion || old.detail == r.detail)
            });
            // A caller can be visited before a shorter route becomes known.
            // Only copy a chain when we will actually keep it.
            if existing
                .as_ref()
                .is_some_and(|old| old.call_chain.len() <= r.call_chain.len() + 1)
            {
                continue;
            }
            let mut call_chain = Vec::with_capacity(r.call_chain.len() + 1);
            call_chain.push(caller_name.to_owned());
            call_chain.extend_from_slice(&r.call_chain);
            if let Some(old) = existing {
                old.detail.clone_from(&r.detail);
                old.call_chain = call_chain;
            } else {
                self.reasons.push(ExitViolationReason {
                    kind: r.kind.clone(),
                    detail: r.detail.clone(),
                    call_chain,
                });
            }
            changed = true;
        }
        changed
    }
}

/// One case that the harness of a test program can run.
#[derive(Debug, Clone)]
pub struct HirTestCase {
    pub def_id: DefId,
    pub name: String,
    pub span: Span,
    pub options: TestOptions,
}

/// Whether the name of a test contains one of `patterns`, or there are none.
pub fn is_selected(name: &str, patterns: &[String]) -> bool {
    patterns.is_empty() || patterns.iter().any(|part| name.contains(part))
}

/// What a declaration without an HIR function takes and returns, as the
/// collector seeded it. `Self` and the generic parameters are not replaced.
#[derive(Debug, Clone)]
pub struct DeclaredSignature {
    pub callable_key: CallableKey,
    /// The trait of a requirement or a default method.
    pub trait_def: Option<DefId>,
    /// A static declaration takes no receiver.
    pub is_static: bool,
    pub generics: Vec<TypeParamId>,
    /// The internal name and the type of each parameter after the receiver.
    pub params: Vec<(String, Ty)>,
    pub result: Ty,
}

impl From<&FuncSig> for DeclaredSignature {
    fn from(sig: &FuncSig) -> Self {
        let param = |p: &crate::collect::ParamSig| (p.int_name.clone(), p.ty.clone());
        Self {
            callable_key: sig.callable_key.clone(),
            trait_def: sig.trait_def,
            is_static: sig.is_static,
            generics: sig.generics.iter().map(|g| g.id).collect(),
            params: sig.params.iter().map(param).collect(),
            result: sig.ret_ty.clone(),
        }
    }
}

/// The trait methods that lowering a built-in method calls on its items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Implicit {
    /// `hash(into:)` and `==` of the key.
    Lookup,
    /// `==` of the item.
    EqualItem,
    /// `compare(to:)` of the item.
    CompareItem,
    /// `compare(to:)` of what the function argument returns.
    CompareReturned,
    /// `zero()` and `+` of the item.
    SumItem,
}

/// Where a table of conformances has those to each trait, in the order of the
/// table. Lowering and lint both choose an implementation here.
#[derive(Debug, Clone, Default)]
pub struct ConformancesByTrait(HashMap<DefId, Vec<usize>>);

impl ConformancesByTrait {
    pub fn new(table: &[HirConformance]) -> Self {
        let mut places: HashMap<_, Vec<_>> = HashMap::new();
        for (place, conf) in table.iter().enumerate() {
            places.entry(conf.trait_def).or_default().push(place);
        }
        Self(places)
    }

    /// The conformances to `trait_def` in `table`, from which this was built.
    pub fn of<'a>(
        &'a self,
        table: &'a [HirConformance],
        trait_def: DefId,
    ) -> impl Iterator<Item = &'a HirConformance> {
        let places = self.0.get(&trait_def).into_iter().flatten();
        places.filter_map(|&place| table.get(place))
    }

    /// The conformance of `ty` whose head and conditions fit, with the type
    /// arguments of `ty`. The caller decides whether a condition holds.
    pub fn applicable<'a>(
        &'a self,
        table: &'a [HirConformance],
        ty: &Ty,
        trait_def: DefId,
        satisfies: impl Fn(&Ty, DefId) -> bool,
        equal: impl Fn(&Ty, &Ty) -> bool,
    ) -> Option<(&'a HirConformance, HashMap<TypeParamId, Ty>)> {
        self.of(table, trait_def).find_map(|conf| {
            crate::traits::match_applicable_conformance(conf, ty, &satisfies, &equal)
                .map(|subst| (conf, subst))
        })
    }
}

/// Complete semantic checking output for a package.
#[derive(Debug, Clone)]
pub struct TypedPackage {
    pub package_id: PackageId,
    pub package_name: String,
    pub root_module: ModuleId,
    pub modules: BTreeMap<ModuleId, HirModule>,
    /// The prelude has no source module. Keep its declared cases available
    /// to the same layout and synthesis passes as source-defined enums.
    pub prelude_enums: Vec<HirEnum>,
    /// Requirements seeded without an HIR function still have an ordered
    /// label sequence. Lower them by the same key as user-defined methods.
    pub prelude_requirements: HashMap<DefId, DeclaredSignature>,
    /// The functions and methods that the compiler supplies. They have no
    /// HIR function either.
    pub builtin_signatures: HashMap<DefId, DeclaredSignature>,
    /// Canonical names of all definitions (user + well-known) for diagnostics and lowering.
    pub def_names: HashMap<DefId, String>,
    /// The module that declares each trait, as an import names it. A summary
    /// names the trait of another module by this and the trait's own name.
    pub trait_modules: HashMap<DefId, String>,
    /// Trusted compiler-private declarations. Never inferred from a source spelling.
    pub runtime_builtins: HashMap<DefId, finch_abi::builtins::BuiltinId>,
    /// The runtime function behind each built-in callable that is one call.
    pub runtime_symbols: HashMap<DefId, &'static str>,
    /// The bridge supplies these symbols independently of the source spelling.
    pub rust_functions: std::collections::BTreeMap<String, crate::module_loader::RustFunctionAbi>,
    pub rust_descriptors: HashMap<DefId, String>,
    /// Derived sharing & cycle facts keyed by nominal type [`DefId`].
    pub type_facts: HashMap<DefId, TypeFacts>,
    /// Trait bounds on implementations that can accept erased arguments.
    pub erased_impl_bounds: HashSet<DefId>,
    /// All resolved trait conformances (handwritten + compiler-synthesized).
    pub conformances: Vec<HirConformance>,
    pub(crate) conformances_by_trait: ConformancesByTrait,
    /// Inferred per-parameter callback summaries keyed by function/method [`DefId`].
    pub callback_summaries: HashMap<DefId, Vec<ParamSummary>>,
    /// Inferred receiver, argument and result ownership across module boundaries.
    pub ownership_summaries: HashMap<DefId, crate::OwnershipSummary>,
    /// Inferred exit-safety summaries keyed by function/method [`DefId`].
    pub exit_summaries: HashMap<DefId, ExitEffectSummary>,
    /// Diagnostic & scaling metrics collected during semantic analysis.
    pub metrics: SemaMetrics,
}

impl TypedPackage {
    pub fn conformances_for(&self, trait_def: DefId) -> impl Iterator<Item = &HirConformance> {
        self.conformances_by_trait.of(&self.conformances, trait_def)
    }

    /// See [`ConformancesByTrait::applicable`].
    pub fn applicable_conformance(
        &self,
        ty: &Ty,
        trait_def: DefId,
        satisfies: impl Fn(&Ty, DefId) -> bool,
        equal: impl Fn(&Ty, &Ty) -> bool,
    ) -> Option<(&HirConformance, HashMap<TypeParamId, Ty>)> {
        self.conformances_by_trait
            .applicable(&self.conformances, ty, trait_def, satisfies, equal)
    }

    /// The conformance of `ty` whose head fits, whatever its conditions say. An
    /// associated type is read this way, because a condition can name that
    /// type. The checker rejects overlaps, so at most one head fits.
    pub fn head_conformance(
        &self,
        ty: &Ty,
        trait_def: DefId,
    ) -> Option<(&HirConformance, HashMap<TypeParamId, Ty>)> {
        self.conformances_for(trait_def).find_map(|conf| {
            crate::traits::match_conformance_head(&conf.target_ty, ty).map(|subst| (conf, subst))
        })
    }

    /// A program starts at the root module's zero-argument overload. Neither
    /// an imported main nor a declaration requiring specialization qualifies.
    pub fn entry_point(&self) -> Option<&HirFunction> {
        self.modules
            .get(&self.root_module)?
            .functions
            .iter()
            .find(|f| {
                f.name == "main"
                    && f.params.is_empty()
                    && f.generics.is_empty()
                    && !f.is_test
                    && f.body.is_some()
            })
    }

    /// Test harness order, shared with the package and single-file runners.
    pub fn test_cases(&self) -> Vec<HirTestCase> {
        let mut tests: Vec<_> = self
            .modules
            .values()
            .flat_map(|module| &module.functions)
            .filter(|f| f.is_test && f.generics.is_empty() && f.params.is_empty())
            // A generated case calls a test that returns a `Result`.
            .filter(|f| f.ret_ty == Ty::Void)
            .map(|f| HirTestCase {
                def_id: f.def_id,
                name: f.name.clone(),
                span: f.span,
                options: f.test_options.clone(),
            })
            .collect();
        tests.sort_by_key(|test| test.def_id);
        tests
    }

    /// Keep the tests that `patterns` [select](is_selected). This happens after checking rows and before emitting
    /// the harness.
    pub fn filter_tests(&mut self, patterns: &[String]) {
        for f in self
            .modules
            .values_mut()
            .flat_map(|module| &mut module.functions)
        {
            if f.is_test && !is_selected(&f.name, patterns) {
                f.is_test = false;
            }
        }
    }

    /// Looks up the human-readable name of a [`DefId`].
    pub fn def_name(&self, id: DefId) -> String {
        self.def_names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("{id}"))
    }

    /// Formats a [`Ty`] using canonical definition names from this package.
    pub fn display_ty(&self, ty: &Ty) -> String {
        ty.display_with(self)
    }
}

impl crate::ty::TypeNames for TypedPackage {
    fn name_of(&self, def: DefId) -> String {
        self.def_name(def)
    }

    fn implies_send(&self, traits: &[DefId]) -> bool {
        crate::traits::needs_send(traits, |id| {
            let mut declared = self.modules.values().flat_map(|module| &module.traits);
            let found = declared.find(|t| t.def_id == id);
            found.map_or(&[], |t| t.supertraits.as_slice())
        })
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
    /// Source files that share this import scope, including import-only files.
    pub files: Vec<finch_diagnostics::FileId>,
    pub package_id: PackageId,
    pub name: String,
    pub imports: Vec<ModuleId>,
    /// Extra dependencies used only while checking inline tests.
    pub test_imports: Vec<ModuleId>,
    /// Those of `files` that belong to the tests as a whole.
    pub test_files: Vec<finch_diagnostics::FileId>,
    /// Each loaded import name maps to its first resolved use per source file.
    /// An empty list distinguishes an unused import from an unchecked test graph.
    pub import_uses: BTreeMap<String, Vec<Span>>,
    pub structs: Vec<HirRecord>,
    /// Classes and actors.
    pub classes: Vec<HirRecord>,
    pub enums: Vec<HirEnum>,
    pub traits: Vec<HirTrait>,
    pub type_aliases: Vec<HirTypeAlias>,
    pub impls: Vec<HirImpl>,
    pub functions: Vec<HirFunction>,
    pub module_lets: Vec<HirModuleLet>,
    /// Prelude names consulted during name resolution (for incremental invalidation).
    pub consulted_prelude_names: Vec<String>,
}

impl HirModule {
    /// Every source-level callable has one frame, including property getters.
    /// Keep this order stable for passes that choose a diagnostic witness.
    pub fn callables(&self) -> impl Iterator<Item = &HirFunction> {
        self.functions_and_methods().chain(self.getters())
    }

    /// The structs, then the classes and actors.
    pub fn records(&self) -> impl Iterator<Item = &HirRecord> {
        self.structs.iter().chain(&self.classes)
    }

    pub(crate) fn functions_and_methods(&self) -> impl Iterator<Item = &HirFunction> {
        self.functions
            .iter()
            .chain(self.impls.iter().flat_map(|i| &i.methods))
            .chain(self.traits.iter().flat_map(|t| &t.methods))
    }

    pub(crate) fn getters(&self) -> impl Iterator<Item = &HirFunction> {
        let records = self.classes.iter().chain(&self.structs);
        records.flat_map(|record| &record.computed_props)
    }

    pub(crate) fn callables_mut(&mut self) -> impl Iterator<Item = &mut HirFunction> {
        let records = self.classes.iter_mut().chain(&mut self.structs);
        self.functions
            .iter_mut()
            .chain(self.impls.iter_mut().flat_map(|i| &mut i.methods))
            .chain(self.traits.iter_mut().flat_map(|t| &mut t.methods))
            .chain(records.flat_map(|record| &mut record.computed_props))
    }
}

/// Generic type parameter declaration in HIR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HirGenericParam {
    pub id: TypeParamId,
    pub name: String,
    pub bounds: Vec<DefId>,
}

impl HirGenericParam {
    /// The type that this parameter names in its scope.
    pub fn ty(&self) -> Ty {
        Ty::Param {
            id: self.id,
            name: self.name.clone(),
        }
    }
}

/// The argument for each parameter of a generic declaration.
pub fn bind_generics(generics: &[HirGenericParam], args: &[Ty]) -> HashMap<TypeParamId, Ty> {
    let bound = generics.iter().zip(args);
    bound.map(|(g, arg)| (g.id, arg.clone())).collect()
}

/// Trailing `where` constraint in HIR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HirWherePredicate {
    Equal { lhs: Ty, rhs: Ty },
    Bound { ty: Ty, trait_def: DefId },
}

impl HirWherePredicate {
    /// The same condition with each of its types replaced.
    pub fn map_types(&self, mut f: impl FnMut(&Ty) -> Ty) -> Self {
        match self {
            Self::Equal { lhs, rhs } => Self::Equal {
                lhs: f(lhs),
                rhs: f(rhs),
            },
            Self::Bound { ty, trait_def } => Self::Bound {
                ty: f(ty),
                trait_def: *trait_def,
            },
        }
    }

    /// Whether the condition is met once `apply` has put the types of the
    /// use in place of its own.
    pub fn holds(
        &self,
        apply: impl Fn(&Ty) -> Ty,
        satisfies: impl FnOnce(&Ty, DefId) -> bool,
        equal: impl FnOnce(&Ty, &Ty) -> bool,
    ) -> bool {
        match self {
            Self::Equal { lhs, rhs } => equal(&apply(lhs), &apply(rhs)),
            Self::Bound { ty, trait_def } => satisfies(&apply(ty), *trait_def),
        }
    }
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

/// The generated memberwise `init` and `copy` of a type without an `init` of
/// its own (`guide/src/structs-and-classes.md#visibility-rules-for-generated-operations`).
#[derive(Debug, Clone)]
pub struct Memberwise {
    /// The generated `copy(...)`. Only a struct has one.
    pub copy_def: Option<DefId>,
    /// The visibility of both. That of a class or actor is always private.
    pub vis: Vis,
}

/// A checked `struct`, `class` or `actor`. An actor has the identity and the
/// initializer rules of a class, with a turn boundary on instance methods.
#[derive(Debug, Clone)]
pub struct HirRecord {
    pub def_id: DefId,
    pub kind: TypeDeclKind,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub fields: Vec<HirField>,
    /// Read-only getters, kept separate from method lookup.
    pub computed_props: Vec<HirFunction>,
    pub memberwise: Option<Memberwise>,
    pub span: Span,
}

impl HirRecord {
    pub fn is_actor(&self) -> bool {
        self.kind == TypeDeclKind::Actor
    }
}

/// Single variant of an `enum` in HIR.
#[derive(Debug, Clone)]
pub struct HirEnumCase {
    pub labels: Vec<Option<String>>,
    /// Private record used for the nested data field of synthesized codecs.
    pub data_record: Option<DefId>,
    pub tag: u32,
    pub name: String,
    pub payload: Vec<Ty>,
    /// One entry for each value. A case of the prelude has none.
    pub defaults: Vec<Option<PayloadDefault>>,
    pub span: Span,
    /// The name inside `span`, or `span` when no source declares the case.
    pub name_span: Span,
}

/// `= value` of a payload value, and the constant once it is known.
#[derive(Debug, Clone)]
pub struct PayloadDefault {
    pub expr: finch_syntax::ast::Expr,
    pub value: Option<ConstValue>,
}

impl HirEnumCase {
    pub fn default_at(&self, index: usize) -> Option<&PayloadDefault> {
        self.defaults.get(index)?.as_ref()
    }
}

/// Typed `enum` declaration in HIR.
#[derive(Debug, Clone)]
pub struct HirEnum {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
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
    /// The type of a `static let`.
    pub owner: Option<DefId>,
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
    /// Source of the inferred ownership requirement, for diagnostics and editor hints.
    pub move_origin: Option<Span>,
    pub is_variadic: bool,
    pub has_default: bool,
    pub default_const: Option<ConstValue>,
    pub span: Span,
}

/// Local variable / binding slot in a function body.
#[derive(Debug, Clone)]
pub struct HirLocal {
    pub id: LocalId,
    /// Compiler-created value with no source binding or lexical lifetime.
    pub is_temporary: bool,
    pub name: String,
    pub ty: Ty,
    pub is_var: bool,
    pub is_param: bool,
    pub is_self: bool,
    pub is_sending: bool,
    pub is_par_let: bool,
    pub par_let_propagates: bool,
    /// True if an escaping same-task closure shares the cell of this `var`.
    /// MIR lowering also sets it, in its own copy for each frame, where a
    /// closure that does not escape shares the cell.
    pub needs_mutable_box: bool,
    /// An exclusive transfer may retire this local's mutable capture cell.
    /// The listed assignments start a fresh lifetime if the cell is boxed.
    pub cell_rebindings: Option<Vec<Span>>,
    /// Assignments that can give a `var` declared empty its first value. In
    /// an initializer, those of `self` are where the whole value has to exist.
    pub first_stores: Vec<FirstStore>,
    pub span: Span,
}

impl HirLocal {
    /// Whether the assignment at `span` begins a new lifetime. If closures
    /// share the variable, it then needs a new cell instead of a store.
    pub fn needs_new_cell(&self, span: Span) -> bool {
        self.cell_rebindings
            .as_ref()
            .is_some_and(|sites| sites.contains(&span))
            || self.first_stores.iter().any(|store| store.span == span)
    }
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
    pub test_options: TestOptions,
    pub is_static: bool,
    pub owner_ty: Option<Ty>,
    pub trait_def: Option<DefId>,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<HirParam>,
    pub ret_ty: Ty,
    pub locals: Vec<HirLocal>,
    pub body: Option<HirBlock>,
    /// The body before an assignment through a library type became a call. It
    /// has each name where the program has it, so an editor reads this one.
    pub written: Option<HirBlock>,
    pub span: Span,
}

impl HirFunction {
    /// The body as it stands in the program.
    pub fn written_body(&self) -> Option<&HirBlock> {
        self.written.as_ref().or(self.body.as_ref())
    }
}

impl HirExpr {
    /// The values that a program with changes of itself can give in place of a
    /// literal. Nothing but the question which one it is comes before them.
    pub fn changed_literal(&self) -> Option<[&Self; 2]> {
        let HirExprKind::If {
            conditions,
            then_branch,
            else_branch: Some(rest),
        } = &self.kind
        else {
            return None;
        };
        let asks = matches!(
            conditions.as_slice(),
            [HirCondition::Expr(Self {
                kind: HirExprKind::Change { .. },
                ..
            })]
        );
        let rest = match &rest.kind {
            HirExprKind::Block(block) => block.value_after_notes()?,
            _ => rest,
        };
        asks.then_some([then_branch.value_after_notes()?, rest])
    }
}

/// Typed block `{ stmts... }`.
#[derive(Debug, Clone)]
pub struct HirBlock {
    pub stmts: Vec<HirStmt>,
    /// Value produced on fallthrough, if any.
    pub tail_expr: Option<Box<HirExpr>>,
    pub ty: Ty,
    pub span: Span,
}

impl HirBlock {
    fn value_after_notes(&self) -> Option<&HirExpr> {
        let is_note = |stmt: &HirStmt| {
            matches!(
                stmt.kind,
                HirStmtKind::Expr(HirExpr {
                    kind: HirExprKind::Change { .. },
                    ..
                })
            )
        };
        let value = self.tail_expr.as_deref()?;
        self.stmts.iter().all(is_note).then_some(value)
    }

    /// Whether the block starts a child with `par let`. It waits for its
    /// children after its value is known.
    pub fn has_par_let(&self) -> bool {
        let is_child = |stmt: &HirStmt| matches!(stmt.kind, HirStmtKind::ParLet { .. });
        self.stmts.iter().any(is_child)
    }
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
        /// Where the program writes the name.
        name_span: Span,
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

impl HirAssignTarget {
    /// Call `write` for each variable that the assignment changes, wholly or
    /// in part, in source order.
    pub fn for_each_written_local(&self, write: &mut impl FnMut(LocalId)) {
        match self {
            Self::Local(id) => write(*id),
            Self::Field { receiver, .. } | Self::Index { receiver, .. } => {
                if let Some(id) = assigned_local(receiver) {
                    write(id);
                }
            }
            Self::Tuple(parts) => {
                for part in parts {
                    part.for_each_written_local(write);
                }
            }
            Self::Wildcard => {}
        }
    }
}

/// An update to a projected value changes the origin of its containing
/// local. Inspect all intermediate containers, including nested subscripts.
pub fn assigned_local(mut expr: &HirExpr) -> Option<LocalId> {
    loop {
        match &expr.kind {
            HirExprKind::Local(id) => return Some(*id),
            HirExprKind::FieldAccess { receiver, .. }
            | HirExprKind::Index { receiver, .. }
            | HirExprKind::TupleIndex { receiver, .. }
            | HirExprKind::ForceUnwrap(receiver)
            | HirExprKind::Check { expr: receiver, .. } => expr = receiver,
            _ => return None,
        }
    }
}

/// Typed condition inside `if`, `guard`, or `while`.
#[derive(Debug, Clone)]
pub enum HirCondition {
    Expr(HirExpr),
    /// `if case .ok(n) = v`. Also `if let x = v`, as the pattern `.some(x)`.
    Case {
        pattern: HirPattern,
        value: HirExpr,
    },
}

impl HirCondition {
    /// The expression that the condition evaluates, before any binding.
    pub fn value(&self) -> &HirExpr {
        match self {
            Self::Expr(value) | Self::Case { value, .. } => value,
        }
    }

    /// Take `content` out of the optional `value`, as `if let` does. Nothing
    /// in the source names the case, so its name has a dummy span.
    pub(crate) fn unwrapping(content: HirPattern, value: HirExpr) -> Self {
        let pattern = HirPattern {
            span: content.span,
            ty: value.ty.clone(),
            kind: HirPatternKind::EnumCase {
                enum_def: crate::ids::WellKnown::Optional.def_id(),
                tag: OPTIONAL_SOME_TAG,
                case_name: "some".to_string(),
                name_span: Span::DUMMY,
                args: vec![content],
            },
        };
        Self::Case { pattern, value }
    }

    /// The name and the optional of `if let x = v`. A condition that writes
    /// the case, such as `if case .some(let x) = v`, is not one of these.
    pub fn optional_binding(&self) -> Option<(LocalId, &HirExpr)> {
        let Self::Case { pattern, value } = self else {
            return None;
        };
        match &pattern.kind {
            HirPatternKind::EnumCase {
                name_span, args, ..
            } if name_span.is_dummy() => match args.as_slice() {
                [
                    HirPattern {
                        kind: HirPatternKind::Binding(local),
                        ..
                    },
                ] => Some((*local, value)),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Typed pattern in HIR.
#[derive(Debug, Clone)]
pub struct HirPattern {
    pub kind: HirPatternKind,
    pub ty: Ty,
    pub span: Span,
}

impl HirPattern {
    /// Call `bind` for each variable of the pattern and its type, in source order.
    pub fn for_each_binding(&self, bind: &mut impl FnMut(LocalId, &Ty)) {
        if let HirPatternKind::Binding(id) = &self.kind {
            bind(*id, &self.ty);
        }
        for part in self.children() {
            part.for_each_binding(bind);
        }
    }

    /// The patterns directly inside this one, in source order.
    pub fn children(&self) -> &[HirPattern] {
        match &self.kind {
            HirPatternKind::Tuple(parts)
            | HirPatternKind::Or(parts)
            | HirPatternKind::EnumCase { args: parts, .. } => parts,
            HirPatternKind::Wildcard
            | HirPatternKind::Binding(_)
            | HirPatternKind::Literal(_)
            | HirPatternKind::Error => &[],
        }
    }
}

/// Typed pattern literal.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HirPatLiteral {
    Int(i128),
    FloatBits(u64),
    Bool(bool),
    String(String),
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
        /// Where the program writes the name. A dummy when another pattern
        /// selects the case, such as `nil` or the binding of an `if let`.
        name_span: Span,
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
    /// Capturing this binding consumes the owner's claim. Also end the
    /// other listed bindings after installing their captured values.
    pub transfer_aliases: Option<Vec<LocalId>>,
    pub span: Span,
}

impl HirClosureCapture {
    /// Whether creating the closure ends the owner's use of the variable.
    pub fn is_taken(&self) -> bool {
        self.mode == CaptureMode::ConsumingSend || self.transfer_aliases.is_some()
    }

    /// Whether the closure and the owner go on using one cell.
    pub fn shares_cell(&self) -> bool {
        self.mode == CaptureMode::SharedMutableBox && self.transfer_aliases.is_none()
    }
}

/// Source-level policy for a numeric conversion. Argument labels disappear
/// after checking, so the policy must travel with the resolved call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericConversion {
    /// Ordinary conversion. An out-of-range integer result traps.
    Checked,
    /// The `exactly:` integer conversion returns an optional.
    Exact,
    /// The `truncatingIfNeeded:` integer conversion preserves the low bits.
    Truncating,
}

/// Resolved target of a function or method call in HIR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallTarget {
    /// Direct call to a free function, inherent method, static method, or constructor.
    Direct {
        def_id: DefId,
        /// Static and initializer calls have no receiver expression. Keep the
        /// selected owner separate from any method-level type arguments.
        static_receiver: Option<Box<Ty>>,
        type_args: Vec<Ty>,
    },
    /// Call to a concrete trait conformance method (monomorphized or direct).
    TraitConformance {
        conformance: ConformanceId,
        trait_def: DefId,
        method_def: DefId,
        /// The type to the left of a static call. Instance calls carry a value receiver.
        static_receiver: Option<Box<Ty>>,
        type_args: Vec<Ty>,
    },
    /// Call on a generic type parameter bounded by `trait_def`.
    GenericTrait {
        trait_def: DefId,
        method_def: DefId,
        /// In `T.method<U>()` this is `T`, independent of `U` and the result.
        static_receiver: Option<Box<Ty>>,
        type_args: Vec<Ty>,
    },
    /// Dynamic dispatch through an existential witness table (`any Trait`).
    ExistentialWitness { trait_def: DefId, method_def: DefId },
    /// Synthesized struct memberwise constructor.
    StructInit {
        struct_def: DefId,
        type_args: Vec<Ty>,
        /// Declaration index of each argument after resolving labels and defaults.
        supplied_fields: Vec<usize>,
    },
    /// Synthesized class memberwise constructor.
    ClassInit {
        class_def: DefId,
        type_args: Vec<Ty>,
        supplied_fields: Vec<usize>,
    },
    /// Synthesized struct `copy(...)` with field indices supplied by arguments.
    StructCopy {
        struct_def: DefId,
        supplied_fields: Vec<usize>,
    },
    /// Enum variant constructor (`.ok(x)`, `Lookup.stale(a, b)`).
    EnumVariant { enum_def: DefId, tag: u32 },
    /// A built-in scalar conversion with the checked argument policy.
    NumericConversion(NumericConversion),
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

impl CallTarget {
    /// A call of the function `def_id` with the signature `sig`: through its
    /// C symbol if it is foreign and directly otherwise.
    pub(crate) fn for_sig(sig: &FuncSig, def_id: DefId) -> Self {
        if !sig.is_external_ffi {
            return Self::direct(def_id, vec![]);
        }
        Self::ExternalFfi {
            module_id: sig.module_id,
            c_symbol: sig.ffi_c_symbol.clone().unwrap_or_default(),
            is_blocking: sig.ffi_is_blocking,
        }
    }

    pub fn direct(def_id: DefId, type_args: Vec<Ty>) -> Self {
        Self::Direct {
            def_id,
            static_receiver: None,
            type_args,
        }
    }

    /// The function or method that the call reaches, including the
    /// requirement behind a call through `any Trait`.
    pub fn callee_def(&self) -> Option<DefId> {
        match self {
            Self::ExistentialWitness { method_def, .. } => Some(*method_def),
            Self::Direct { .. }
            | Self::TraitConformance { .. }
            | Self::GenericTrait { .. }
            | Self::StructInit { .. }
            | Self::ClassInit { .. }
            | Self::StructCopy { .. }
            | Self::EnumVariant { .. }
            | Self::NumericConversion(_)
            | Self::Indirect
            | Self::ExternalFfi { .. }
            | Self::Error => self.static_callee_def(),
        }
    }

    /// The function or method that the call names where it is written. A
    /// call through `any Trait` has none: its body is chosen as it runs.
    pub fn static_callee_def(&self) -> Option<DefId> {
        match self {
            Self::Direct { def_id, .. }
            | Self::TraitConformance {
                method_def: def_id, ..
            }
            | Self::GenericTrait {
                method_def: def_id, ..
            } => Some(*def_id),
            Self::ExistentialWitness { .. }
            | Self::StructInit { .. }
            | Self::ClassInit { .. }
            | Self::StructCopy { .. }
            | Self::EnumVariant { .. }
            | Self::NumericConversion(_)
            | Self::Indirect
            | Self::ExternalFfi { .. }
            | Self::Error => None,
        }
    }

    /// The struct, class or enum whose value the call puts together.
    pub fn nominal_def(&self) -> Option<DefId> {
        match self {
            Self::StructInit {
                struct_def: def, ..
            }
            | Self::StructCopy {
                struct_def: def, ..
            }
            | Self::ClassInit { class_def: def, .. }
            | Self::EnumVariant { enum_def: def, .. } => Some(*def),
            Self::Direct { .. }
            | Self::TraitConformance { .. }
            | Self::GenericTrait { .. }
            | Self::ExistentialWitness { .. }
            | Self::NumericConversion(_)
            | Self::Indirect
            | Self::ExternalFfi { .. }
            | Self::Error => None,
        }
    }

    /// The type whose fields a memberwise constructor or `copy` sets, and
    /// the declaration index of the field for each argument.
    pub fn supplied_fields(&self) -> Option<(DefId, &[usize])> {
        match self {
            Self::StructInit {
                struct_def: def,
                supplied_fields,
                ..
            }
            | Self::StructCopy {
                struct_def: def,
                supplied_fields,
            }
            | Self::ClassInit {
                class_def: def,
                supplied_fields,
                ..
            } => Some((*def, supplied_fields)),
            _ => None,
        }
    }

    /// A memberwise constructor, `copy` or an enum case: the call runs no
    /// declared body.
    pub fn is_aggregate_constructor(&self) -> bool {
        self.nominal_def().is_some()
    }
}

/// Typed expression in HIR carrying its resolved [`Ty`] and [`Span`].
#[derive(Debug, Clone)]
pub struct HirExpr {
    pub kind: HirExprKind,
    pub ty: Ty,
    pub span: Span,
}

impl HirExpr {
    /// A call without a receiver.
    pub(crate) fn call(target: CallTarget, args: Vec<Self>, ty: Ty, span: Span) -> Self {
        Self {
            kind: HirExprKind::Call {
                callee: None,
                receiver: None,
                target,
                args,
                names: CallNames::default(),
            },
            ty,
            span,
        }
    }

    /// Record what the program writes for a checked call. An error or another
    /// expression that stands for the call stays as it is.
    pub(crate) fn named(mut self, callee: &Ident, arguments: &[CallArg]) -> Self {
        if let HirExprKind::Call { target, names, .. } = &mut self.kind {
            names.callee = callee.span;
            if target.supplied_fields().is_some() {
                let label = |arg: &CallArg| arg.label.as_ref().map_or(Span::DUMMY, |l| l.span);
                names.labels = arguments.iter().map(label).collect();
            }
        }
        self
    }

    /// Rebuild an expression from a folded constant with its contextual type.
    /// Aggregates must go through ordinary HIR lowering so their tags, fields
    /// and ownership all use the same layout as an explicit constructor.
    /// The program makes a list or dictionary once.
    pub fn from_const(cv: &ConstValue, ty: Ty, span: Span) -> Self {
        match cv {
            ConstValue::Array(items) if items.is_empty() => Self::build_const(cv, ty, span),
            ConstValue::Dict(entries) if entries.is_empty() => Self::build_const(cv, ty, span),
            ConstValue::Array(_) | ConstValue::Dict(_) => Self {
                kind: HirExprKind::Constant(Box::new(cv.clone())),
                ty,
                span,
            },
            _ => Self::rebuild(cv, ty, span, Self::from_const),
        }
    }

    /// The expression that makes a constant, with everything in it.
    pub fn build_const(cv: &ConstValue, ty: Ty, span: Span) -> Self {
        Self::rebuild(cv, ty, span, Self::build_const)
    }

    fn rebuild(
        cv: &ConstValue,
        ty: Ty,
        span: Span,
        build: fn(&ConstValue, Ty, Span) -> Self,
    ) -> Self {
        let kind = match cv {
            ConstValue::Void => HirExprKind::Tuple(vec![]),
            ConstValue::Bool(b) => HirExprKind::BoolLit(*b),
            ConstValue::Int { kind, value } => HirExprKind::IntLit {
                value: *value,
                kind: *kind,
            },
            ConstValue::FloatBits(bits) => HirExprKind::FloatLit(f64::from_bits(*bits)),
            ConstValue::String(s) => HirExprKind::StringLit(s.clone()),
            ConstValue::Nil => HirExprKind::NilLit,
            ConstValue::Array(items) => {
                let Ty::Array(element) = &ty else {
                    return Self::error(span);
                };
                let items = items.iter();
                HirExprKind::ArrayLit(
                    items
                        .map(|item| build(item, (**element).clone(), span))
                        .collect(),
                )
            }
            ConstValue::Dict(entries) => {
                let Ty::Dict(key, value) = &ty else {
                    return Self::error(span);
                };
                let entries = entries.iter().map(|(k, v)| {
                    (
                        build(k, (**key).clone(), span),
                        build(v, (**value).clone(), span),
                    )
                });
                HirExprKind::DictLit(entries.collect())
            }
            ConstValue::Struct { struct_def, parts } => {
                let args = parts.rebuild(&ty, span, build);
                let target = CallTarget::StructInit {
                    struct_def: *struct_def,
                    type_args: ty.nominal_args(),
                    supplied_fields: (0..args.len()).collect(),
                };
                return Self::call(target, args, ty, span);
            }
            ConstValue::EnumCase {
                enum_def,
                tag,
                parts,
            } => {
                let args = parts.rebuild(&ty, span, build);
                let target = CallTarget::EnumVariant {
                    enum_def: *enum_def,
                    tag: *tag,
                };
                return Self::call(target, args, ty, span);
            }
            ConstValue::EnumUnit { enum_def, tag } => HirExprKind::EnumUnit {
                enum_def: *enum_def,
                tag: *tag,
                name_span: Span::DUMMY,
            },
            ConstValue::OptionalSome(value) => {
                let Ty::Optional(inner) = &ty else {
                    return Self::error(span);
                };
                HirExprKind::some(build(value, (**inner).clone(), span))
            }
            ConstValue::Tuple(items) => {
                let Ty::Tuple(fields) = &ty else {
                    return Self::error(span);
                };
                if items.len() != fields.len() {
                    return Self::error(span);
                }
                HirExprKind::Tuple(
                    items
                        .iter()
                        .zip(fields)
                        .map(|(item, field)| build(item, field.ty.clone(), span))
                        .collect(),
                )
            }
            ConstValue::EmptySet => {
                let Ty::Set(item) = ty else {
                    return Self::error(span);
                };
                return Self::empty_set(*item, span);
            }
            ConstValue::ModuleService { .. } | ConstValue::ModuleAtomic { .. } => {
                return Self::error(span);
            }
        };
        Self { kind, ty, span }
    }

    pub(crate) fn empty_set(item: Ty, span: Span) -> Self {
        let make = CallTarget::direct(crate::ids::WellKnown::SetCtor.def_id(), vec![item.clone()]);
        Self::call(make, vec![], Ty::set(item), span)
    }

    /// Preserve the failing expression's location while suppressing follow-on
    /// type errors. Use after reporting the underlying diagnostic.
    pub(crate) fn error(span: Span) -> Self {
        Self {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
    }
}

/// Where the source of a call spells its names. The compiler also makes
/// calls, for an operator or a default value. Those have no names.
#[derive(Debug, Clone)]
pub struct CallNames {
    /// The function, method, type or case, without what qualifies it.
    pub callee: Span,
    /// The type before an enum case, `Mood` in `module.Mood.some(1)`. A dummy
    /// for `.some(1)`, `Self.some(1)` and every other call.
    pub case_owner: Span,
    /// The label of each argument of a memberwise operation, in the order of
    /// its `supplied_fields`. A closure after the parentheses can have none.
    /// Empty for every other call.
    pub labels: Vec<Span>,
}

impl Default for CallNames {
    fn default() -> Self {
        Self {
            callee: Span::DUMMY,
            case_owner: Span::DUMMY,
            labels: Vec::new(),
        }
    }
}

/// Segment of an interpolated string in HIR.
pub type HirStringPart = finch_syntax::ast::Interpolation<Box<HirExpr>>;
pub type HirFormatField = finch_syntax::ast::FormatField<Box<HirExpr>>;

/// What a program that holds changes of itself asks or tells about one of them.
/// One process uses one change at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeStep {
    /// `Bool`: whether this process uses the change. It also notes that a test
    /// came here.
    IsOn,
    /// `Void`: with the change, other code would run here. A test can notice
    /// that even if the values are the same.
    RunsOther,
    /// `Void`: with the change, the value here would be another one.
    HasOtherValue,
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
    /// Whether the assignment with this span can run inside of an update, only
    /// written by the compiler. In `self.pages[k] = change(self.pages[k])` the
    /// function can change `self.pages`. The finished module tells if it does.
    IsQuiet(Span),
    /// A question about one change of the program, only written by a
    /// [`crate::rewrite::RewriteBodies`].
    Change {
        number: u32,
        step: ChangeStep,
    },
    NilLit,
    StringLit(String),
    /// A list or dictionary that the program makes once, see [`HirExpr::from_const`].
    Constant(Box<ConstValue>),
    InterpolatedString(Vec<HirStringPart>),
    Local(LocalId),
    /// Caller relinquishes this whole binding when the argument is evaluated.
    Move {
        local: LocalId,
        marker: Span,
        /// Other sender bindings invalidated by this exclusive transfer.
        aliases: Vec<LocalId>,
    },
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
        /// Where the program writes the name. A dummy in a read that the
        /// compiler adds.
        name_span: Span,
        /// Set for a property that the compiler supplies, such as `count`.
        /// The index then only tells two properties of one receiver apart.
        builtin: Option<BuiltinProperty>,
        is_class_field: bool,
        is_weak: bool,
    },
    ComputedPropAccess {
        receiver: Box<HirExpr>,
        prop_def: DefId,
        name_span: Span,
    },
    TupleIndex {
        receiver: Box<HirExpr>,
        index: u32,
    },
    Call {
        callee: Option<Box<HirExpr>>,
        receiver: Option<Box<HirExpr>>,
        target: CallTarget,
        args: Vec<HirExpr>,
        names: CallNames,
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
        /// Where the program writes the name. A dummy for the value of a
        /// constant.
        name_span: Span,
    },
    /// Add or drop the `& Send` promise of a function type. Adding it asks
    /// for the same proof of the captures as passing the closure to a task.
    ConvertFunction(Box<HirExpr>),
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
        /// Filled in by `closures`: whether this closure crosses tasks or escapes.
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
    /// A check of a test. `#require` has the value inside its optional or
    /// `Result`, and ends the test like a cancelled task if there is none.
    /// Every other check has no value.
    Check {
        kind: CheckKind,
        expr: Box<HirExpr>,
        source: CheckSource,
    },
    Error,
}

/// What the program wrote in a check, or the name of a test that the compiler
/// calls.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckSource {
    pub text: String,
    /// The start of `text`. The parts of the operand have spans in it.
    pub start: BytePos,
}

impl CheckSource {
    /// The spelling of a part.
    pub fn part(&self, span: Span) -> Option<&str> {
        let start = span.start.to_usize().checked_sub(self.start.to_usize())?;
        let end = span.end.to_usize().checked_sub(self.start.to_usize())?;
        self.text.get(start..end)
    }
}

/// The tag of `.some`. The declaration of `Optional` has `.none` first.
const OPTIONAL_SOME_TAG: u32 = 1;

impl HirExprKind {
    pub(crate) fn some(value: HirExpr) -> Self {
        Self::Call {
            callee: None,
            receiver: None,
            target: CallTarget::EnumVariant {
                enum_def: crate::ids::WellKnown::Optional.def_id(),
                tag: OPTIONAL_SOME_TAG,
            },
            args: vec![value],
            names: CallNames::default(),
        }
    }
}
