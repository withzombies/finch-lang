//! Declaration collection, built-in/prelude seeding, type expression resolution,
//! visibility checks, and struct memberwise `init`/`copy` synthesis (`guide/src/functions-and-closures.md`,
//! `guide/src/stdlib/prelude.md`, `guide/src/structs-and-classes.md`).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::{
    self, Block, DeclKind, EnumDecl, Expr, FuncDecl, GenericParam, ImplDecl, ImplItem, InitDecl,
    ModuleLetDecl, Param, Path, TraitDecl, TypeAliasDecl, TypeDecl, TypeDeclKind, TypeExpr,
    TypeKind, WhereClause, WherePredicate,
};

use crate::hints;
use crate::hir::{
    ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason, FuncKind,
    HirConformance, HirEnum, HirGenericParam, HirWherePredicate, Implicit, MaxInvocations,
    Memberwise, ParamSummary, PayloadDefault, SemaMetrics, TypeFacts, Vis,
};
use crate::ids::{CallableKey, DefId, DefIdGen, ModuleId, PackageId, TypeParamId, WellKnown};
use crate::module_loader::{
    ExternalModuleSummary, ExternalOrigin, ExternalUnselectedHint, LoadedPackage,
};
use crate::ty::{BuiltinOwner, IntKind, TupleFieldTy, Ty};

mod aliases;
mod blocks;
mod builtin;
mod handles;
mod prelude;
mod properties;
mod runtime;
mod search;
mod standard;
mod test_files;
mod values;

pub use test_files::ModuleNames;

pub(crate) use builtin::{ELEMENT_PARAM, VALUE_PARAM};
use builtin::{
    Owner, arg, bytes, declare, duration, func, handle, in_flight, io_result, labeled, limit,
    named, placeholder, plain_enum, projection, scope, signature, stream,
};

/// Classification of a collected declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DefKind {
    Struct,
    Class,
    Enum,
    Opaque,
    Trait,
    TypeAlias,
    AssocType,
    FreeFunc,
    InherentMethod,
    StaticMethod,
    Init,
    TraitMethod,
    TraitImplMethod,
    SynthesizedInit,
    SynthesizedCopy,
    ComputedProp,
    ModuleLet,
    ExternalFunc,
    ExternalMethod,
}

impl FuncKind {
    /// The classification of the declaration behind a callable of this kind.
    /// A function or method of an external module keeps its own kind.
    pub(crate) fn def_kind(self, external: bool) -> DefKind {
        match self {
            Self::Free if external => DefKind::ExternalFunc,
            Self::Free => DefKind::FreeFunc,
            Self::InherentMethod if external => DefKind::ExternalMethod,
            Self::InherentMethod => DefKind::InherentMethod,
            Self::StaticMethod => DefKind::StaticMethod,
            Self::Init => DefKind::Init,
            Self::TraitRequirement | Self::TraitDefault => DefKind::TraitMethod,
            Self::TraitImplMethod | Self::SynthesizedTraitMethod => DefKind::TraitImplMethod,
            Self::SynthesizedInit => DefKind::SynthesizedInit,
            Self::SynthesizedCopy => DefKind::SynthesizedCopy,
        }
    }
}

/// Core metadata about any declaration in [`SemaContext`].
#[derive(Debug, Clone)]
pub struct DefInfo {
    pub id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub kind: DefKind,
    pub span: Span,
    /// The name inside `span`, or `span` when no source spells it.
    pub name_span: Span,
}

/// Collected parameter signature.
#[derive(Debug, Clone)]
pub struct ParamSig {
    pub ext_label: Option<String>,
    pub int_name: String,
    pub ty: Ty,
    pub is_sending: bool,
    pub is_variadic: bool,
    pub default_expr: Option<Expr>,
    pub default_const: Option<ConstValue>,
    pub span: Span,
}

impl ParamSig {
    /// Whether a call may leave this argument out.
    pub fn has_default(&self) -> bool {
        self.default_expr.is_some() || self.default_const.is_some()
    }

    /// A required parameter that keeps the caller's ownership.
    fn new(ext_label: Option<String>, int_name: String, ty: Ty, span: Span) -> Self {
        Self {
            ext_label,
            int_name,
            ty,
            is_sending: false,
            is_variadic: false,
            default_expr: None,
            default_const: None,
            span,
        }
    }
}

/// Bodies live only for the checking passes. All parsed blocks borrow the
/// loader's syntax tree. The only owned blocks are generated test wrappers.
/// Keeping this table outside the signatures also lets the editor retain
/// symbol information without retaining a second copy of the syntax tree.
#[derive(Default)]
pub struct FunctionBodies<'src> {
    blocks: HashMap<DefId, Cow<'src, Block>>,
}

impl<'src> FunctionBodies<'src> {
    fn record(&mut self, id: DefId, body: Option<&'src Block>) {
        if let Some(body) = body {
            self.blocks.insert(id, Cow::Borrowed(body));
        }
    }

    pub fn get(&self, id: DefId) -> Option<&Block> {
        self.blocks.get(&id).map(AsRef::as_ref)
    }
}

/// Signature used by call resolution. Cloning it never copies the callee body.
#[derive(Debug, Clone)]
pub struct FuncSig {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub kind: FuncKind,
    pub name: String,
    pub callable_key: CallableKey,
    pub vis: Vis,
    pub is_test: bool,
    pub test_options: ast::TestOptions,
    pub is_static: bool,
    pub owner_def: Option<DefId>,
    pub owner_ty: Option<Ty>,
    pub trait_def: Option<DefId>,
    pub impl_id: Option<DefId>,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<ParamSig>,
    pub ret_ty: Ty,
    /// Includes compiler-provided defaults that have no Finch syntax.
    pub has_body: bool,
    pub is_external_ffi: bool,
    pub ffi_c_symbol: Option<String>,
    pub ffi_is_blocking: bool,
    pub span: Span,
}

impl FuncSig {
    /// A private instance callable without an owner, generics or a body.
    pub(crate) fn new(
        def_id: DefId,
        (module_id, package_id): (ModuleId, PackageId),
        kind: FuncKind,
        name: &str,
        params: Vec<ParamSig>,
        ret_ty: Ty,
        span: Span,
    ) -> Self {
        let labels = params.iter().map(|p| p.ext_label.clone()).collect();
        Self {
            def_id,
            module_id,
            package_id,
            kind,
            name: name.to_owned(),
            callable_key: CallableKey::new(name, labels),
            vis: Vis::Private,
            is_test: false,
            test_options: ast::TestOptions::default(),
            is_static: false,
            owner_def: None,
            owner_ty: None,
            trait_def: None,
            impl_id: None,
            generics: vec![],
            where_predicates: vec![],
            params,
            ret_ty,
            has_body: false,
            is_external_ffi: false,
            ffi_c_symbol: None,
            ffi_is_blocking: false,
            span,
        }
    }

    /// Whether the compiler generated this case of a test that draws values. The
    /// test itself takes a parameter.
    pub(crate) fn is_drawing_case(&self) -> bool {
        self.is_test && self.params.is_empty() && self.test_options.tries.is_some()
    }

    /// A method inherits the type parameters of its impl or trait. Getters
    /// already carry the type parameters and conditions of their type in their own signature.
    pub(crate) fn outer_generics<'a>(&self, ctx: &'a SemaContext) -> &'a [HirGenericParam] {
        if let Some(owner) = self.impl_id.and_then(|id| ctx.impls.get(&id)) {
            &owner.generics
        } else if let Some(tr) = self.trait_def.and_then(|id| ctx.traits.get(&id)) {
            &tr.generics
        } else {
            &[]
        }
    }
}

/// Collected stored field metadata.
#[derive(Debug, Clone)]
pub struct FieldInfo {
    pub index: usize,
    pub name: String,
    pub vis: Vis,
    pub is_var: bool,
    pub is_weak: bool,
    pub ty: Ty,
    pub default_expr: Option<Expr>,
    pub default_const: Option<ConstValue>,
    pub span: Span,
    /// The name inside `span`, or `span` when no source spells it.
    pub name_span: Span,
}

impl FieldInfo {
    /// Whether the declaration gives a value, written or already folded.
    /// An imported field has only the folded one.
    pub fn has_default(&self) -> bool {
        self.default_expr.is_some() || self.default_const.is_some()
    }
}

/// Collected computed property metadata.
#[derive(Debug, Clone)]
pub struct ComputedPropInfo {
    pub def_id: DefId,
    pub owner_def: DefId,
    pub name: String,
    pub vis: Vis,
    pub ty: Ty,
    pub span: Span,
}

impl ComputedPropInfo {
    /// Property lookup uses the field namespace. After resolution, check the
    /// getter exactly like any other zero-argument instance method.
    pub(crate) fn getter_signature(
        self,
        module_id: ModuleId,
        package_id: PackageId,
        owner_ty: &Ty,
        (generics, conditions): (&[HirGenericParam], &[HirWherePredicate]),
    ) -> FuncSig {
        let scope = (module_id, package_id);
        let kind = FuncKind::InherentMethod;
        FuncSig {
            vis: self.vis,
            owner_def: Some(self.owner_def),
            owner_ty: Some(owner_ty.clone()),
            generics: generics.to_vec(),
            where_predicates: conditions.to_vec(),
            has_body: true,
            ..FuncSig::new(
                self.def_id,
                scope,
                kind,
                &self.name,
                vec![],
                self.ty,
                self.span,
            )
        }
    }
}

/// Collected `struct`, `class` or `actor` metadata.
#[derive(Debug, Clone)]
pub struct RecordInfo {
    pub def_id: DefId,
    pub kind: TypeDeclKind,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub fields: Vec<FieldInfo>,
    pub computed_props: Vec<ComputedPropInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    /// Absent before synthesis and for a type that gets no generated `init`.
    pub memberwise: Option<Memberwise>,
    pub has_explicit_init: bool,
    pub span: Span,
}

impl RecordInfo {
    pub fn is_actor(&self) -> bool {
        self.kind == TypeDeclKind::Actor
    }

    /// The type inside its own declaration, e.g. `Box<T>`.
    pub(crate) fn self_ty(&self) -> Ty {
        record_ty(self.kind, self.def_id, generic_args(&self.generics))
    }
}

/// The type `def<args>` of a record of this kind.
pub(crate) fn record_ty(kind: TypeDeclKind, def: DefId, args: Vec<Ty>) -> Ty {
    match kind {
        TypeDeclKind::Struct => Ty::Struct { def, args },
        TypeDeclKind::Class | TypeDeclKind::Actor => Ty::Class { def, args },
    }
}

pub use crate::hir::HirEnumCase as EnumCaseInfo;

/// One value that a nominal type stores: a field of a struct or class, or one
/// payload value of an enum case. See [`SemaContext::stored_parts`].
#[derive(Debug, Clone, Copy)]
pub struct StoredPart<'a> {
    pub ty: &'a Ty,
    /// The field, or the case that holds the payload.
    pub span: Span,
    /// Only a class field can be weak.
    pub is_weak: bool,
    /// The name of the field, or of the case that holds the payload.
    pub name: &'a str,
    pub kind: StoredKind,
}

/// Where a [`StoredPart`] is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredKind {
    StructField,
    ClassField,
    Payload,
}

/// Collected `enum` metadata.
#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub cases: Vec<EnumCaseInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    pub span: Span,
}

impl From<&EnumInfo> for HirEnum {
    fn from(info: &EnumInfo) -> Self {
        Self {
            def_id: info.def_id,
            module_id: info.module_id,
            name: info.name.clone(),
            vis: info.vis,
            generics: info.generics.clone(),
            where_predicates: info.where_predicates.clone(),
            cases: info.cases.clone(),
            span: info.span,
        }
    }
}

/// Collected opaque handle metadata (built-in runtime or external Rust type).
#[derive(Debug, Clone)]
pub struct OpaqueInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub facts: TypeFacts,
    pub span: Span,
}

/// Collected `trait` associated type metadata.
#[derive(Debug, Clone)]
pub struct AssocTypeInfo {
    pub def_id: DefId,
    pub name: String,
    pub bounds: Vec<DefId>,
    pub span: Span,
}

/// Collected `trait` metadata.
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub supertraits: Vec<DefId>,
    pub assoc_types: Vec<AssocTypeInfo>,
    pub methods: Vec<DefId>,
    pub span: Span,
}

impl TraitInfo {
    /// The associated type that this trait declares under `name`.
    pub fn assoc_type(&self, name: &str) -> Option<&AssocTypeInfo> {
        self.assoc_types.iter().find(|a| a.name == name)
    }

    /// A trait without type parameters, supertraits or members.
    pub(crate) fn new(
        def_id: DefId,
        (module_id, package_id): (ModuleId, PackageId),
        name: &str,
        vis: Vis,
        span: Span,
    ) -> Self {
        Self {
            def_id,
            module_id,
            package_id,
            name: name.to_owned(),
            vis,
            generics: vec![],
            supertraits: vec![],
            assoc_types: vec![],
            methods: vec![],
            span,
        }
    }
}

/// Collected `typealias` metadata.
#[derive(Debug, Clone)]
pub struct TypeAliasInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub target: Ty,
    pub span: Span,
}

/// Collected `impl` block metadata (both inherent and conformance).
#[derive(Debug, Clone)]
pub struct ImplInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub generics: Vec<HirGenericParam>,
    pub trait_def: Option<DefId>,
    pub target_ty: Ty,
    pub target_nominal: Option<DefId>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub methods: Vec<DefId>,
    pub inits: Vec<DefId>,
    pub is_synthesized: bool,
    pub span: Span,
}

/// Collected module-level `let`/`var` binding metadata.
#[derive(Debug, Clone)]
pub struct ModuleLetInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    /// Set for a `static let`, which is not a name of the module.
    pub owner: Option<ConstantOwner>,
    pub is_var: bool,
    pub annotated_ty: Option<Ty>,
    pub ty: Ty,
    pub ast_init: Expr,
    pub const_val: Option<ConstValue>,
    /// Keep the evaluator's reason until the initializer has been resolved.
    /// A direct Atomic or Service constructor may still be accepted.
    pub(crate) const_error: Option<ConstantError>,
    pub span: Span,
}

/// The type of a `static let` and the `impl` that contains it.
#[derive(Debug, Clone, Copy)]
pub struct ConstantOwner {
    pub nominal: DefId,
    pub impl_id: DefId,
}

#[derive(Debug, Clone)]
pub(crate) enum ConstantError {
    Rejected(Span, String),
    /// A cycle, an expansion error, or a dependency on such a binding.
    Reported,
}

impl ModuleLetInfo {
    pub(crate) fn failed_dependency(&self) -> bool {
        matches!(self.const_error, Some(ConstantError::Reported))
    }
}

/// Per-module symbol tables.
#[derive(Debug, Clone, Default)]
pub struct ModuleScope {
    pub id: ModuleId,
    /// Canonical module identity supplied by the loader for toolchain sources.
    pub trusted_toolchain: Vec<ModuleId>,
    /// See [`crate::PackedModule`].
    pub packed_files: bool,
    /// For diagnostics only. Never seed declarations from an incomplete manifest.
    pub(crate) unlisted_source: Option<(finch_diagnostics::FileId, HashSet<&'static str>)>,
    /// One E0205 stands for every private function that the file disables.
    pub(crate) reported_unlisted_source: bool,
    pub files: Vec<finch_diagnostics::FileId>,
    pub package_id: PackageId,
    pub name: String,
    /// Every name, or those of ordinary code while a pass resolves it.
    names: ModuleNames,
    /// The names without those of tests, if the module has tests.
    ordinary: Option<ModuleNames>,
    /// The `*_tests.finch` files and their text, to explain a missing name.
    test_sources: std::sync::Arc<Vec<(String, String)>>,
    /// Extra module IDs and qualifiers available only to tests.
    pub test_imports: Vec<ModuleId>,
    /// Generated calls for argument rows, kept out of source name lookup.
    pub test_cases: Vec<DefId>,
    pub test_imported_names: HashMap<String, ModuleId>,
    /// Retained even when no dependency is loaded, so a production use can
    /// point back to the declaration that restricted the name.
    pub test_import_spans: BTreeMap<String, Span>,
    /// One resolved use per importing file, independent of the file that
    /// declared the import. A module can share a binding across its files.
    import_uses: BTreeMap<ModuleId, BTreeMap<finch_diagnostics::FileId, Span>>,
    /// Unselected Rust export hints (only populated for external Rust modules).
    pub unselected_hints: Vec<ExternalUnselectedHint>,
    /// Consulted prelude names for incremental invalidation.
    pub consulted_prelude: HashSet<String>,
}

/// Central semantic database populated across all compiler front-end passes.
pub struct SemaContext {
    pub package_id: PackageId,
    pub package_name: String,
    pub root_module: ModuleId,
    pub topo_order: Vec<ModuleId>,
    pub external_module_ids: HashSet<ModuleId>,
    pub def_gen: DefIdGen,
    pub next_type_param: u32,

    pub defs: HashMap<DefId, DefInfo>,
    pub modules: BTreeMap<ModuleId, ModuleScope>,
    pub module_by_name: HashMap<String, ModuleId>,

    pub structs: HashMap<DefId, RecordInfo>,
    /// Classes and actors.
    pub classes: HashMap<DefId, RecordInfo>,
    pub enums: HashMap<DefId, EnumInfo>,
    pub opaques: HashMap<DefId, OpaqueInfo>,
    pub traits: HashMap<DefId, TraitInfo>,
    /// See [`crate::language_forms`].
    pub(crate) form_traits: Vec<(DefId, crate::language_forms::FormTrait)>,
    pub type_aliases: HashMap<DefId, TypeAliasInfo>,
    // Available before field collection, including references to later declarations.
    /// The names of the type parameters that a use of the type has to fill.
    type_params: HashMap<DefId, Vec<String>>,
    pub funcs: HashMap<DefId, FuncSig>,
    pub impls: BTreeMap<DefId, ImplInfo>,
    pub module_lets: HashMap<DefId, ModuleLetInfo>,
    /// The `static let`s of each type, in the order of declaration.
    pub static_lets: HashMap<DefId, Vec<DefId>>,

    /// Inherent methods indexed by nominal owner [`DefId`].
    pub inherent_methods: HashMap<DefId, Vec<DefId>>,
    /// Explicit initializers indexed by nominal owner [`DefId`].
    pub explicit_inits: HashMap<DefId, Vec<DefId>>,
    /// Built-in methods of the types that have no declaration, by owner.
    pub builtin_methods: HashMap<BuiltinOwner, Vec<DefId>>,

    /// Resolved trait conformances (populated by `traits.rs` & `derive.rs`).
    pub conformances: Vec<HirConformance>,
    tests: test_files::TestDeclarations,
    /// The conformances that lookups find. Ordinary code does not see those of
    /// tests, while `conformances` always holds all of them in the order of their ids.
    pub(crate) conformance_index: ConformanceIndex,
    /// Cached constraint environments for functions with nontrivial generic/`where` bounds.
    pub(crate) func_where_envs: HashMap<DefId, crate::assoc::WhereEnv>,
    /// Shared empty [`WhereEnv`](crate::assoc::WhereEnv) borrowed by non-generic functions.
    pub(crate) empty_where_env: crate::assoc::WhereEnv,
    /// Derived sharing & cycle facts keyed by nominal [`DefId`].
    pub type_facts: HashMap<DefId, TypeFacts>,
    /// Indices of generic type parameters actually stored in transferable fields/payloads
    /// of a nominal type (excluding phantom type parameters).
    pub(crate) transfer_conditional_params: HashMap<DefId, Vec<usize>>,
    /// The nominal types that implement `Cursor`. Read it through
    /// [`SemaContext::implements_cursor`].
    cursor_nominals: OnceLock<HashSet<DefId>>,
    /// Compiler-owned declarations seeded only into trusted scopes.
    pub runtime_builtins: HashMap<DefId, finch_abi::builtins::BuiltinId>,
    /// The runtime function behind each built-in callable that is one call.
    pub runtime_symbols: HashMap<DefId, &'static str>,
    /// The witnesses that lowering a built-in callable calls.
    pub(crate) implicit_calls: HashMap<DefId, Implicit>,
    /// The bridge supplies these symbols independently of the source spelling.
    pub rust_functions: std::collections::BTreeMap<String, crate::module_loader::RustFunctionAbi>,
    pub rust_descriptors: HashMap<DefId, String>,
    /// Inferred per-parameter callback summaries keyed by function/method [`DefId`].
    pub callback_summaries: HashMap<DefId, Vec<ParamSummary>>,
    /// Function parameters called with a value that only one task may use.
    /// No caller may pass a function that shares its argument for them.
    pub(crate) confined_callbacks: HashMap<DefId, HashSet<crate::ids::LocalId>>,
    /// Inferred receiver, argument and result ownership across module boundaries.
    pub ownership_summaries: HashMap<DefId, crate::OwnershipSummary>,
    /// Inferred exit-action safety summaries keyed by function/method [`DefId`].
    pub exit_summaries: HashMap<DefId, ExitEffectSummary>,
    /// Scaling and synthesis metrics.
    pub metrics: SemaMetrics,
}

/// Outer type constructor used to index trait conformances in `O(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeHead {
    Nominal(DefId),
    Int(IntKind),
    Float64,
    Bool,
    String,
    Void,
    Never,
    Array,
    Dict,
    Set,
    Optional,
    Result,
    Tuple(usize),
    Fn(usize),
    Existential,
}

impl TypeHead {
    /// Extracts the outer type constructor of `ty`, or `None` for type variables/projections.
    pub fn for_ty(ty: &Ty) -> Option<Self> {
        match ty {
            Ty::Struct { def, .. }
            | Ty::Class { def, .. }
            | Ty::Enum { def, .. }
            | Ty::Opaque { def, .. } => Some(Self::Nominal(*def)),
            Ty::Int(kind) => Some(Self::Int(*kind)),
            Ty::Float64 => Some(Self::Float64),
            Ty::Bool => Some(Self::Bool),
            Ty::String => Some(Self::String),
            Ty::Void => Some(Self::Void),
            Ty::Never => Some(Self::Never),
            Ty::Array(_) => Some(Self::Array),
            Ty::Dict(_, _) => Some(Self::Dict),
            Ty::Set(_) => Some(Self::Set),
            Ty::Optional(_) => Some(Self::Optional),
            Ty::Result { .. } => Some(Self::Result),
            Ty::Tuple(fields) => Some(Self::Tuple(fields.len())),
            Ty::Fn { params, .. } => Some(Self::Fn(params.len())),
            Ty::Existential { .. } => Some(Self::Existential),
            Ty::Param { .. } | Ty::AssocProj { .. } | Ty::SelfTy | Ty::Infer(_) | Ty::Error => None,
        }
    }
}

/// The ids of conformances in the order of their registration.
#[derive(Debug, Default)]
pub(crate) struct ConformanceIndex {
    pub by_trait: HashMap<DefId, Vec<crate::ids::ConformanceId>>,
    pub by_head: HashMap<TypeHead, Vec<crate::ids::ConformanceId>>,
    /// Conformances whose target is an unconstrained parameter or projection.
    pub blanket: Vec<crate::ids::ConformanceId>,
}

impl ConformanceIndex {
    pub fn add(&mut self, conf: &HirConformance) {
        self.by_trait
            .entry(conf.trait_def)
            .or_default()
            .push(conf.id);
        match TypeHead::for_ty(&conf.target_ty) {
            Some(head) => self.by_head.entry(head).or_default().push(conf.id),
            None => self.blanket.push(conf.id),
        }
    }
}

impl ModuleScope {
    /// Index a free function under its full key and under its base name.
    pub(crate) fn add_func(&mut self, key: CallableKey, name: &str, id: DefId) {
        self.funcs.entry(key).or_default().push(id);
        self.funcs_by_base
            .entry(name.to_owned())
            .or_default()
            .push(id);
    }

    /// Whether these files are toolchain source of the standard module
    /// `owner`, as when `finchc test stdlib/io` checks the directory itself.
    /// A directory shared by several modules is source of each of them.
    pub(crate) fn is_toolchain_source_of(&self, owner: ModuleId) -> bool {
        self.trusted_toolchain.contains(&owner)
    }

    pub(crate) fn import_references(&self) -> BTreeMap<String, Vec<Span>> {
        self.imported_names
            .iter()
            .map(|(name, target)| {
                let uses = self
                    .import_uses
                    .get(target)
                    .map(|files| files.values().copied().collect())
                    .unwrap_or_default();
                (name.clone(), uses)
            })
            .collect()
    }
}

impl SemaContext {
    /// Credit an import only after name resolution has selected its module.
    /// Keep the earliest location, even when body checking runs out of order.
    /// Whether `mid` is the prelude, an embedded standard library module, or a
    /// trusted toolchain source file.
    pub fn is_trusted_stdlib_module(&self, mid: ModuleId) -> bool {
        mid == ModuleId::PRELUDE
            || self
                .modules
                .get(&mid)
                .is_some_and(|m| m.package_id == PackageId::STD || !m.trusted_toolchain.is_empty())
    }

    /// Whether code in `from` may use a declaration of `owner` with `vis`:
    /// any `pub` one and all of its own module. The module of packed files
    /// also sees what `fs` keeps private, which is how it opens them.
    /// Decision 196 removes this exception and is not built: a `pub`
    /// `fs.packedRoot(_ table: Int)` would let any program hand the runtime
    /// a forged table address. It needs a result type that only `fs` can
    /// make, or a runtime that validates the table.
    pub(crate) fn can_see(&self, vis: Vis, owner: ModuleId, from: ModuleId) -> bool {
        vis.is_pub()
            || owner == from
            || (owner == ModuleId::STD_FS
                && self.modules.get(&from).is_some_and(|m| m.packed_files))
    }

    pub(crate) fn note_import(&mut self, from: ModuleId, target: ModuleId, span: Span) {
        if target == ModuleId::PRELUDE || span.is_dummy() {
            return;
        }
        if let Some(scope) = self.modules.get_mut(&from)
            && scope.imports.contains(&target)
        {
            let first = scope
                .import_uses
                .entry(target)
                .or_default()
                .entry(span.file)
                .or_insert(span);
            if span.start < first.start {
                *first = span;
            }
        }
    }

    pub(crate) fn note_imported_type(&mut self, from: ModuleId, def: DefId, span: Span) {
        if let Some(target) = self.def_module(def) {
            self.note_import(from, target, span);
        }
    }

    /// An unapplied generic alias cannot name a concrete integer bound.
    pub fn integer_alias(&self, id: DefId) -> Option<IntKind> {
        let alias = self.type_aliases.get(&id)?;
        match alias.target {
            Ty::Int(kind) if alias.generics.is_empty() => Some(kind),
            _ => None,
        }
    }

    /// Appends an accepted [`HirConformance`] and indexes it by trait and target type head.
    pub fn register_conformance(&mut self, mut conf: HirConformance) -> crate::ids::ConformanceId {
        let id = crate::ids::ConformanceId::new(self.conformances.len() as u32);
        conf.id = id;
        self.conformance_index.add(&conf);
        self.conformances.push(conf);
        id
    }

    /// Looks up a registered conformance by [`ConformanceId`](crate::ids::ConformanceId) in `O(1)`.
    pub fn conformance(&self, id: crate::ids::ConformanceId) -> Option<&HirConformance> {
        self.conformances.get(id.raw() as usize)
    }

    /// Returns all conformance IDs registered for `trait_def` in registration order.
    pub fn conformances_for_trait(&self, trait_def: DefId) -> &[crate::ids::ConformanceId] {
        self.conformance_index
            .by_trait
            .get(&trait_def)
            .map_or(&[], Vec::as_slice)
    }

    /// Invokes `f` on every conformance whose head can match normalized `receiver_ty`.
    pub fn for_each_receiver_conformance<'a>(
        &'a self,
        receiver_ty: &Ty,
        mut f: impl FnMut(&'a HirConformance),
    ) {
        if let Some(head) = TypeHead::for_ty(receiver_ty)
            && let Some(ids) = self.conformance_index.by_head.get(&head)
        {
            for &id in ids {
                if let Some(conf) = self.conformance(id) {
                    f(conf);
                }
            }
        }
        for &id in &self.conformance_index.blanket {
            if let Some(conf) = self.conformance(id) {
                f(conf);
            }
        }
    }

    /// Precomputes and caches [`WhereEnv`](crate::assoc::WhereEnv) for all nontrivial generic callables.
    pub(crate) fn cache_function_where_envs(
        &mut self,
        modules: &BTreeMap<ModuleId, crate::hir::HirModule>,
    ) {
        let mut envs = HashMap::new();
        for func in modules.values().flat_map(crate::hir::HirModule::callables) {
            if !crate::assoc::WhereEnv::is_trivial_for(self, func) {
                envs.insert(
                    func.def_id,
                    crate::assoc::WhereEnv::for_function(self, func),
                );
            }
        }
        self.func_where_envs = envs;
    }

    /// Returns a borrowed cached [`WhereEnv`](crate::assoc::WhereEnv) for `func` (or computes one if uncached).
    pub(crate) fn where_env_for(
        &self,
        func: &crate::hir::HirFunction,
    ) -> std::borrow::Cow<'_, crate::assoc::WhereEnv> {
        if crate::assoc::WhereEnv::is_trivial_for(self, func) {
            std::borrow::Cow::Borrowed(&self.empty_where_env)
        } else if let Some(env) = self.func_where_envs.get(&func.def_id) {
            std::borrow::Cow::Borrowed(env)
        } else {
            std::borrow::Cow::Owned(crate::assoc::WhereEnv::for_function(self, func))
        }
    }

    /// Creates a new [`SemaContext`] seeded with the Finch prelude and standard library.
    pub fn new(loaded: &LoadedPackage) -> Self {
        let mut ctx = Self {
            package_id: loaded.package_id,
            package_name: loaded.package_name.clone(),
            root_module: loaded.root_module,
            topo_order: loaded.topo_order.clone(),
            external_module_ids: loaded.external_modules.keys().copied().collect(),
            def_gen: DefIdGen::new(),
            next_type_param: 1,
            defs: HashMap::new(),
            modules: BTreeMap::new(),
            module_by_name: loaded.module_by_name.clone(),
            structs: HashMap::new(),
            classes: HashMap::new(),
            enums: HashMap::new(),
            opaques: HashMap::new(),
            traits: HashMap::new(),
            form_traits: Vec::new(),
            type_aliases: HashMap::new(),
            type_params: HashMap::new(),
            funcs: HashMap::new(),
            impls: BTreeMap::new(),
            module_lets: HashMap::new(),
            static_lets: HashMap::new(),
            inherent_methods: HashMap::new(),
            explicit_inits: HashMap::new(),
            builtin_methods: HashMap::new(),
            conformances: Vec::new(),
            tests: test_files::TestDeclarations::default(),
            conformance_index: ConformanceIndex::default(),
            func_where_envs: HashMap::new(),
            empty_where_env: crate::assoc::WhereEnv::default(),
            type_facts: HashMap::new(),
            transfer_conditional_params: HashMap::new(),
            cursor_nominals: OnceLock::new(),
            runtime_builtins: HashMap::new(),
            runtime_symbols: HashMap::new(),
            implicit_calls: HashMap::new(),
            rust_functions: Default::default(),
            rust_descriptors: HashMap::new(),
            callback_summaries: HashMap::new(),
            confined_callbacks: HashMap::new(),
            ownership_summaries: HashMap::new(),
            exit_summaries: HashMap::new(),
            metrics: SemaMetrics::default(),
        };

        ctx.seed_prelude_and_stdlib();

        // Seed external modules (Rust bindgen / precompiled .meta summaries) in deterministic ModuleId order.
        let mut ext_ids: Vec<ModuleId> = loaded.external_modules.keys().copied().collect();
        ext_ids.sort();
        for mid in ext_ids {
            let ext = &loaded.external_modules[&mid];
            let pkg_id = loaded
                .package_ids
                .get(&ext.package_name)
                .copied()
                .unwrap_or(PackageId::new(999));
            ctx.seed_external_module(mid, pkg_id, ext);
        }

        // Create or update scopes for all loaded modules (user modules and on-demand embedded stdlib modules).
        for (&mid, lm) in &loaded.modules {
            let mut imported_names = HashMap::new();
            for (imp_name, _) in &lm.raw_imports {
                let target_opt = if lm.package_id == PackageId::STD {
                    crate::module_loader::stdlib_module_id(imp_name)
                        .or_else(|| loaded.module_by_name.get(imp_name).copied())
                } else {
                    lm.import_targets.get(imp_name).copied()
                };
                if let Some(target_id) = target_opt {
                    // The loader has refused a second module of the same name.
                    for key in [crate::module_loader::import_qualifier(imp_name), imp_name] {
                        imported_names.entry(key.to_owned()).or_insert(target_id);
                    }
                }
            }
            if let Some(existing) = ctx.modules.get_mut(&mid) {
                existing.imports = lm.resolved_imports.clone();
                existing.imported_names = imported_names;
            } else {
                ctx.modules.insert(
                    mid,
                    ModuleScope {
                        id: mid,
                        package_id: lm.package_id,
                        name: lm.name.clone(),
                        names: ModuleNames {
                            imports: lm.resolved_imports.clone(),
                            imported_names,
                            ..ModuleNames::default()
                        },
                        ..ModuleScope::default()
                    },
                );
            }

            if let Some(scope) = ctx.modules.get_mut(&mid) {
                scope.trusted_toolchain.clone_from(&lm.trusted_toolchain);
                scope.packed_files = lm.packed_files;
                if mid == loaded.root_module {
                    scope.unlisted_source =
                        crate::module_loader::unlisted_toolchain_source(lm, &loaded.source_map);
                }
                scope.files = lm.files.iter().map(|file| file.file).collect();
                scope.test_sources = std::sync::Arc::new(lm.test_sources.clone());
                scope.test_imports = lm.resolved_test_imports.clone();
                for (name, span) in &lm.raw_test_imports {
                    let short = crate::module_loader::import_qualifier(name);
                    for key in [name.as_str(), short] {
                        scope
                            .test_import_spans
                            .entry(key.to_owned())
                            .or_insert(*span);
                        if let Some(&id) = lm.import_targets.get(name)
                            && scope.test_imports.contains(&id)
                            && !scope.imported_names.contains_key(key)
                        {
                            scope
                                .test_imported_names
                                .entry(key.to_owned())
                                .or_insert(id);
                        }
                    }
                }
            }

            ctx.add_test_files(lm.test_files.iter().copied());
            ctx.seed_private_declarations(&lm.trusted_toolchain, mid);
        }

        ctx
    }

    /// Allocates a fresh [`TypeParamId`].
    pub fn alloc_type_param(&mut self) -> TypeParamId {
        let id = TypeParamId::new(self.next_type_param);
        self.next_type_param += 1;
        id
    }

    /// Whether this is `testing.Draw`, which only a test can take.
    pub(crate) fn is_draw(&self, ty: &Ty) -> bool {
        let def = ty.nominal_def().and_then(|id| self.defs.get(&id));
        let module = def.and_then(|def| self.modules.get(&def.module_id));
        def.is_some_and(|def| def.name == "Draw")
            && module.is_some_and(|module| module.is_toolchain_source_of(ModuleId::STD_TESTING))
    }

    /// Human-readable name of a [`DefId`].
    pub fn def_name(&self, id: DefId) -> String {
        self.defs
            .get(&id)
            .map(|d| d.name.clone())
            // A program can meet a native signature without importing `time`,
            // or a library's signature without importing `http`.
            .or_else(|| {
                let mut declared = WellKnown::DECLARED_IN_FINCH.iter();
                let (owner, name, _) = declared.find(|(.., known)| known.def_id() == id)?;
                let (module, _) = crate::module_loader::embedded_stdlib_sources(*owner)?;
                Some(format!("{module}.{name}"))
            })
            .unwrap_or_else(|| format!("{id}"))
    }

    pub fn static_let(&self, nominal: DefId, name: &str) -> Option<DefId> {
        let ids = self.static_lets.get(&nominal)?;
        ids.iter()
            .copied()
            .find(|id| self.module_lets.get(id).is_some_and(|l| l.name == name))
    }

    /// `pageSize`, or `Page.size` for a `static let`.
    pub fn binding_name(&self, id: DefId) -> String {
        let name = self.def_name(id);
        match self.module_lets.get(&id).and_then(|l| l.owner) {
            Some(owner) => format!("{}.{name}", self.def_name(owner.nominal)),
            None => name,
        }
    }

    /// Formats a [`Ty`] with readable nominal names.
    pub fn display_ty(&self, ty: &Ty) -> String {
        ty.display_with(self)
    }

    /// The struct, class or actor that `id` declares.
    pub fn record(&self, id: DefId) -> Option<&RecordInfo> {
        self.structs.get(&id).or_else(|| self.classes.get(&id))
    }

    fn record_mut(&mut self, id: DefId) -> Option<&mut RecordInfo> {
        let found = self.structs.get_mut(&id);
        found.or_else(|| self.classes.get_mut(&id))
    }

    /// Every struct, then every class and actor.
    pub fn records(&self) -> impl Iterator<Item = &RecordInfo> {
        self.structs.values().chain(self.classes.values())
    }

    /// The keyword that declares a type, which is also the noun for messages.
    /// A type of the runtime has no declaration and is a plain `type`.
    pub fn type_keyword(&self, id: DefId) -> &'static str {
        if let Some(record) = self.record(id) {
            return record.kind.keyword();
        }
        match self.defs.get(&id).map(|def| def.kind) {
            Some(DefKind::Enum) => "enum",
            Some(DefKind::Trait) => "trait",
            Some(DefKind::TypeAlias) => "typealias",
            _ => "type",
        }
    }

    /// Adds a struct, class or actor to the table of its kind.
    pub(crate) fn add_record(&mut self, record: RecordInfo) {
        let table = match record.kind {
            TypeDeclKind::Struct => &mut self.structs,
            TypeDeclKind::Class | TypeDeclKind::Actor => &mut self.classes,
        };
        table.insert(record.def_id, record);
    }

    /// The stored fields of a struct or class. Other types have none.
    pub fn stored_fields(&self, id: DefId) -> &[FieldInfo] {
        self.record(id).map_or(&[], |record| &record.fields)
    }

    /// Everything a struct, class or enum stores, in declaration order: the
    /// fields, or the payload values of every case. Each caller writes out
    /// its own filter, such as strong references only or no class fields.
    ///
    /// The answer is `None` when no declaration of `def` is loaded, as for
    /// `time.Duration` in a package that does not import `time`. `Some` of
    /// nothing is a type that stores nothing. `StoredFields::all` answers
    /// false for the first and true for the second. Whether an unloaded type
    /// should count as storing nothing is an open question for the owner, so
    /// the two stay apart here.
    pub fn stored_parts(&self, def: DefId) -> Option<impl Iterator<Item = StoredPart<'_>>> {
        let (kind, fields, cases): (_, &[FieldInfo], &[EnumCaseInfo]) =
            if let Some(record) = self.record(def) {
                let kind = match record.kind {
                    TypeDeclKind::Struct => StoredKind::StructField,
                    TypeDeclKind::Class | TypeDeclKind::Actor => StoredKind::ClassField,
                };
                (kind, &record.fields, &[])
            } else {
                (StoredKind::Payload, &[], &self.enums.get(&def)?.cases)
            };
        let fields = fields.iter().map(move |field| StoredPart {
            ty: &field.ty,
            span: field.span,
            is_weak: field.is_weak,
            name: &field.name,
            kind,
        });
        let payloads = cases.iter().flat_map(|case| {
            case.payload.iter().map(|ty| StoredPart {
                ty,
                span: case.span,
                is_weak: false,
                name: &case.name,
                kind: StoredKind::Payload,
            })
        });
        Some(fields.chain(payloads))
    }

    /// Records that a struct or class declares an initializer of its own.
    pub(crate) fn mark_explicit_init(&mut self, nominal: DefId) {
        if let Some(record) = self.record_mut(nominal) {
            record.has_explicit_init = true;
        }
    }

    /// Whether a nominal type implements `Cursor`. A traversal cursor stays
    /// on one task. The set is built at the first question, which comes after
    /// collection: every `impl` is known by then, and synthesis adds none
    /// for `Cursor`.
    pub(crate) fn implements_cursor(&self, def: DefId) -> bool {
        let cursors = self.cursor_nominals.get_or_init(|| {
            let impls = self.impls.values();
            impls
                .filter(|imp| imp.trait_def == Some(WellKnown::Cursor.def_id()))
                .filter_map(|imp| imp.target_nominal)
                .collect()
        });
        cursors.contains(&def)
    }

    pub fn computed_properties(&self, id: DefId) -> &[ComputedPropInfo] {
        self.record(id).map_or(&[], |record| &record.computed_props)
    }

    /// Whether `func` supplies `requirement` of a built-in trait: it belongs
    /// to the same trait and has the requirement's name and labels.
    pub fn implements(&self, func: &crate::hir::HirFunction, requirement: WellKnown) -> bool {
        self.funcs.get(&requirement.def_id()).is_some_and(|wanted| {
            func.trait_def.is_some()
                && func.trait_def == wanted.trait_def
                && func.callable_key == wanted.callable_key
        })
    }

    /// An actor is a nominal reference with a turn boundary at instance calls.
    pub fn is_actor(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Class { def, .. } if self.classes.get(def).is_some_and(RecordInfo::is_actor))
    }

    /// Returns the owning module of a nominal type.
    pub fn def_module(&self, id: DefId) -> Option<ModuleId> {
        self.defs.get(&id).map(|d| d.module_id)
    }

    /// Returns the owning package of a declaration.
    pub fn def_package(&self, id: DefId) -> Option<PackageId> {
        self.defs.get(&id).map(|d| d.package_id)
    }

    /// Report a reference that would require a test-only module in production.
    pub(crate) fn test_import_error(
        &self,
        mid: ModuleId,
        name: &str,
        span: Span,
    ) -> Option<Diagnostic> {
        let scope = self.modules.get(&mid)?;
        if scope.imported_names.contains_key(name) {
            return None;
        }
        let declaration = *scope.test_import_spans.get(name)?;
        if self.in_test_file(declaration) {
            return Some(
                Diagnostic::error(format!("module `{name}` is only imported for tests"))
                    .with_code("E0214")
                    .with_primary_label(span, "ordinary code cannot use an import of a test file")
                    .with_secondary_label(declaration, "this file belongs to the tests")
                    .with_help(format!("add `import {name}` to this file")),
            );
        }
        Some(
            Diagnostic::error(format!("module `{name}` is only imported for tests"))
                .with_code("E0214")
                .with_primary_label(span, "ordinary code cannot use a test-only import")
                .with_secondary_label(
                    declaration,
                    "available only inside this module's `@Test` functions",
                )
                .with_help(format!(
                    "move a helper for tests to a file whose name ends in `_tests.finch`, or use \
                     `import {name}` without `@Test` if production code needs this module"
                )),
        )
    }

    /// Diagnose unqualified types and functions imported from a standard module.
    pub(crate) fn test_std_item_error(
        &self,
        mid: ModuleId,
        name: &str,
        span: Span,
        is_type: bool,
    ) -> Option<Diagnostic> {
        let scope = self.modules.get(&mid)?;
        for qualifier in scope.test_import_spans.keys() {
            if crate::resolve::stdlib_module_exports(self, qualifier, name, is_type)
                && !self
                    .module_by_name
                    .get(qualifier)
                    .is_some_and(|id| scope.imports.contains(id))
                && let Some(diagnostic) = self.test_import_error(mid, qualifier, span)
            {
                return Some(diagnostic);
            }
        }
        None
    }

    /// Looks up a public type/trait/alias `name` exported by any imported standard library
    /// module (`PackageId::STD`) of `mid`.
    ///
    /// Returns `Ok(Some(def_id))` on a unique match, `Ok(None)` if not found, or
    /// `Err(matches)` with `(module_name, def_id)` pairs if multiple imported stdlib
    /// modules export distinct types with the same name.
    pub fn lookup_imported_std_type(
        &self,
        mid: ModuleId,
        name: &str,
    ) -> Result<Option<DefId>, Vec<(String, DefId)>> {
        let Some(scope) = self.modules.get(&mid) else {
            return Ok(None);
        };
        self.imported_std_type(mid, &scope.imports, name)
    }

    fn imported_std_type(
        &self,
        mid: ModuleId,
        imports: &[ModuleId],
        name: &str,
    ) -> Result<Option<DefId>, Vec<(String, DefId)>> {
        let mut found: Vec<(String, DefId)> = Vec::new();
        for &imp_mid in imports {
            if imp_mid == mid {
                continue;
            }
            let Some(imp_scope) = self.modules.get(&imp_mid) else {
                continue;
            };
            if imp_scope.package_id != PackageId::STD {
                continue;
            }
            if let Some(&def_id) = imp_scope.types.get(name)
                && self.defs.get(&def_id).is_some_and(|d| d.vis.is_pub())
                && !found.iter().any(|(_, id)| {
                    self.plain_nominal_alias(*id) == self.plain_nominal_alias(def_id)
                })
            {
                found.push((imp_scope.name.clone(), def_id));
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.first().map(|(_, id)| *id)),
            _ => Err(found),
        }
    }

    /// A non-generic alias of a plain nominal type denotes the same
    /// declaration. Keep specialized aliases distinct so arguments survive.
    pub(crate) fn plain_nominal_alias(&self, id: DefId) -> DefId {
        if let Some(alias) = self.type_aliases.get(&id)
            && alias.generics.is_empty()
            && let Some((def, [])) = alias.target.declared()
        {
            return def;
        }
        id
    }

    pub(crate) fn register_def(
        &mut self,
        id: DefId,
        (module_id, package_id): (ModuleId, PackageId),
        name: impl Into<String>,
        vis: Vis,
        kind: DefKind,
        span: Span,
    ) {
        self.defs.insert(
            id,
            DefInfo {
                id,
                module_id,
                package_id,
                name: name.into(),
                vis,
                kind,
                span,
                name_span: span,
            },
        );
    }

    /// Record where the source of a definition spells its name. Generated
    /// operations take the name of the type that they belong to.
    pub(crate) fn set_name_span(&mut self, id: DefId, name_span: Span) {
        if let Some(def) = self.defs.get_mut(&id) {
            def.name_span = name_span;
        }
    }

    /// Where the source spells the name of a definition.
    pub(crate) fn name_span(&self, id: DefId) -> Span {
        self.defs.get(&id).map_or(Span::DUMMY, |def| def.name_span)
    }

    /// Record a callable and the declaration behind it. The caller indexes
    /// it under its module, type or trait.
    pub(crate) fn add_func(&mut self, sig: FuncSig) -> DefId {
        self.add_func_as(sig, false)
    }

    /// As [`Self::add_func`], for a module that was compiled elsewhere.
    pub(crate) fn add_external_func(&mut self, sig: FuncSig) -> DefId {
        self.add_func_as(sig, true)
    }

    fn add_func_as(&mut self, sig: FuncSig, external: bool) -> DefId {
        let id = sig.def_id;
        self.register_def(
            id,
            (sig.module_id, sig.package_id),
            &sig.name,
            sig.vis,
            sig.kind.def_kind(external),
            sig.span,
        );
        self.funcs.insert(id, sig);
        id
    }

    /// Allocate and record one associated type of a trait.
    pub(crate) fn add_assoc_type(
        &mut self,
        scope: (ModuleId, PackageId),
        name: &str,
        vis: Vis,
        bounds: Vec<DefId>,
        span: Span,
    ) -> AssocTypeInfo {
        let def_id = self.def_gen.next_id();
        self.register_def(def_id, scope, name, vis, DefKind::AssocType, span);
        AssocTypeInfo {
            def_id,
            name: name.to_owned(),
            bounds,
            span,
        }
    }
}

mod decls;
mod external;
mod memberwise;
mod type_resolve;
mod visibility;

pub(crate) use decls::generic_args;
use decls::*;
use memberwise::*;
pub(crate) use type_resolve::*;
pub use type_resolve::{
    TypeLookup, instantiate_nominal, resolve_generic_params, resolve_trait_path,
    resolve_type_path_def,
};
pub(crate) use visibility::check_ty_not_private;
use visibility::check_visibility_leaks;

/// Converts AST visibility to semantic [`Vis`].
pub fn to_vis(v: ast::Visibility) -> Vis {
    if v.is_pub() { Vis::Pub } else { Vis::Private }
}

impl crate::ty::TypeNames for SemaContext {
    fn name_of(&self, def: DefId) -> String {
        self.def_name(def)
    }

    fn implies_send(&self, traits: &[DefId]) -> bool {
        crate::traits::needs_send(traits, |id| {
            self.traits.get(&id).map_or(&[], |t| &t.supertraits)
        })
    }
}

/// Collects all top-level declarations across all modules, resolves type signatures,
/// validates visibility leaks and inherent `impl` ownership, and computes synthesized
/// struct memberwise `init` and `copy` operations.
pub fn collect_package<'src>(
    ctx: &mut SemaContext,
    loaded: &'src LoadedPackage,
    bag: &mut DiagnosticBag,
) -> FunctionBodies<'src> {
    let mut bodies = FunctionBodies::default();
    // Pass 1: Register all nominal type, trait, and typealias names in every module.
    let order = ctx.topo_order.clone();
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        let scope = ctx.modules.get(&mid);
        let is_source_of = |owner| scope.is_some_and(|m| m.is_toolchain_source_of(owner));
        let declares_forms =
            mid == ModuleId::STD_COLLECTIONS || is_source_of(ModuleId::STD_COLLECTIONS);
        for file in &lm.files {
            for decl in &file.decls {
                let (name, vis, kind, params) = match &decl.kind {
                    DeclKind::Type(t) => {
                        let kind = match t.kind {
                            TypeDeclKind::Struct => DefKind::Struct,
                            TypeDeclKind::Class | TypeDeclKind::Actor => DefKind::Class,
                        };
                        (&t.name, t.vis, kind, &t.generics)
                    }
                    DeclKind::Enum(e) => (&e.name, e.vis, DefKind::Enum, &e.generics),
                    DeclKind::Trait(t) => (&t.name, t.vis, DefKind::Trait, &t.generics),
                    DeclKind::TypeAlias(t) => (&t.name, t.vis, DefKind::TypeAlias, &t.generics),
                    DeclKind::Import(import) => {
                        // The last part names the module in this one.
                        if let Some(name) = import.path.segments.last() {
                            refuse_builtin_name(name, bag);
                        }
                        continue;
                    }
                    _ => continue,
                };
                register_type_stub(
                    ctx,
                    (mid, lm.package_id),
                    name,
                    to_vis(vis),
                    kind,
                    params,
                    decl.span,
                    bag,
                );
                if declares_forms && kind == DefKind::Trait {
                    ctx.note_form_trait(mid, &name.name);
                }
            }
        }
    }

    ctx.separate_test_names();

    // Pass 2: Know the head of each trait. A signature can name an associated type of a trait that is declared later, for
    // example of a supertrait. So know the associated types of every trait first.
    // An alias of `any Clock` has to know whether `Clock` needs `Send`.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for decl in lm.files.iter().flat_map(|f| &f.decls) {
            if let DeclKind::Trait(t) = &decl.kind {
                ctx.look_from(decl.span, false);
                collect_trait_head(ctx, mid, lm.package_id, t, bag);
            }
        }
    }

    // Pass 2.1: Expand aliases in dependency order, including forward references.
    for &mid in &order {
        if let Some(lm) = loaded.modules.get(&mid) {
            aliases::collect(
                ctx,
                mid,
                lm.package_id,
                lm.files.iter().flat_map(|f| &f.decls),
                bag,
            );
        }
    }

    // For the same reason know what each `impl` block is for.
    let mut blocks = Vec::new();
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for decl in lm.files.iter().flat_map(|f| &f.decls) {
            if let DeclKind::Impl(imp) = &decl.kind {
                ctx.look_from(decl.span, false);
                blocks.push(collect_impl_head(ctx, mid, lm.package_id, imp, bag));
            }
        }
    }
    let mut blocks = blocks.into_iter();

    // Pass 3: Collect struct/class/enum/trait members & signatures.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                let is_test = matches!(&decl.kind, DeclKind::Func(f) if f.is_test);
                ctx.look_from(decl.span, is_test);
                match &decl.kind {
                    DeclKind::Type(t) => {
                        collect_properties(ctx, mid, lm.package_id, t, &mut bodies, bag)
                    }
                    DeclKind::Enum(e) => collect_enum(ctx, mid, lm.package_id, e, bag),
                    DeclKind::Trait(t) => {
                        collect_trait_methods(ctx, mid, lm.package_id, t, &mut bodies, bag)
                    }
                    _ => {}
                }
            }
        }
    }

    check_supertrait_cycles(ctx, bag);
    check_repeated_methods(ctx, bag);

    // Pass 4: Collect free functions, module lets, and the members of impl blocks.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                let is_test = matches!(&decl.kind, DeclKind::Func(f) if f.is_test);
                ctx.look_from(decl.span, is_test);
                match &decl.kind {
                    DeclKind::Func(f) => {
                        collect_free_func(ctx, mid, lm.package_id, f, &mut bodies, bag)
                    }
                    DeclKind::ModuleLet(ml) => collect_module_let(ctx, mid, lm.package_id, ml, bag),
                    DeclKind::Impl(imp) => {
                        if let Some(id) = blocks.next() {
                            collect_impl(ctx, id, imp, &mut bodies, bag);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    check_blanket_cycles(ctx, bag);
    ctx.separate_test_names();

    // Pass 5: Validate `weak var` field types (must be optional class references)
    // and synthesize struct memberwise `init` + `copy` & class module-private `init`.
    validate_weak_fields(ctx, bag);
    synthesize_memberwise_ops(ctx);

    // Pass 6: Check public signatures do not leak module-private types,
    // and check for duplicate / overlapping callable keys in each module and inherent impl.
    check_visibility_leaks(ctx, bag);
    crate::resolve::check_callable_overlaps(ctx, bag);
    crate::constant_names::check(ctx, bag);

    runtime::attach_source_builtins(ctx, loaded);
    bodies
}
