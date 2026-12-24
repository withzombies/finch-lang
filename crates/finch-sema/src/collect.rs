//! Declaration collection, built-in/prelude seeding, type expression resolution,
//! visibility checks, and struct memberwise `init`/`copy` synthesis (`guide/src/functions-and-closures.md`,
//! `guide/src/stdlib/prelude.md`, `guide/src/structs-and-classes.md`).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{
    self, Block, ClassDecl, DeclKind, EnumDecl, Expr, FuncDecl, GenericParam, ImplDecl, ImplItem,
    InitDecl, ModuleLetDecl, Param, Path, StructDecl, TraitDecl, TypeAliasDecl, TypeExpr, TypeKind,
    WhereClause, WherePredicate,
};

use crate::hints::{self, WithHint};
use crate::hir::{
    ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason, FuncKind,
    HirConformance, HirEnum, HirGenericParam, HirWherePredicate, MaxInvocations, ParamSummary,
    PayloadDefault, SemaMetrics, SynthesizedStructOps, TypeFacts, Vis,
};
use crate::ids::{CallableKey, DefId, DefIdGen, ModuleId, PackageId, TypeParamId, WellKnown};
use crate::module_loader::{ExternalModuleSummary, ExternalUnselectedHint, LoadedPackage};
use crate::ty::{IntKind, TupleFieldTy, Ty};

mod aliases;
mod builtin;
mod handles;
mod prelude;
mod runtime;
mod search;
mod standard;
mod test_files;
mod values;

pub use test_files::ModuleNames;

use builtin::{
    Owner, arg, declare, duration, func, handle, io_result, labeled, named, placeholder,
    plain_enum, projection, scope, signature, stream,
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
    pub is_static: bool,
    pub owner_def: Option<DefId>,
    pub owner_ty: Option<Ty>,
    pub trait_def: Option<DefId>,
    pub impl_id: Option<DefId>,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<ParamSig>,
    pub ret_ty: Ty,
    pub ret_sending: bool,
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
            is_static: false,
            owner_def: None,
            owner_ty: None,
            trait_def: None,
            impl_id: None,
            generics: vec![],
            where_predicates: vec![],
            params,
            ret_ty,
            ret_sending: false,
            has_body: false,
            is_external_ffi: false,
            ffi_c_symbol: None,
            ffi_is_blocking: false,
            span,
        }
    }

    /// A method inherits the type parameters of its impl or trait. Getters
    /// already carry their nominal type parameters in their own signature.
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
        generics: &[HirGenericParam],
    ) -> FuncSig {
        let scope = (module_id, package_id);
        let kind = FuncKind::InherentMethod;
        FuncSig {
            vis: self.vis,
            owner_def: Some(self.owner_def),
            owner_ty: Some(owner_ty.clone()),
            generics: generics.to_vec(),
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

/// Collected `struct` metadata.
#[derive(Debug, Clone)]
pub struct StructInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub fields: Vec<FieldInfo>,
    pub computed_props: Vec<ComputedPropInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    pub synthesized_ops: Option<SynthesizedStructOps>,
    pub has_explicit_init: bool,
    pub span: Span,
}

/// Collected class or actor metadata.
#[derive(Debug, Clone)]
pub struct ClassInfo {
    pub def_id: DefId,
    pub is_actor: bool,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
    pub fields: Vec<FieldInfo>,
    pub computed_props: Vec<ComputedPropInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    pub synthesized_init: Option<DefId>,
    pub has_explicit_init: bool,
    pub span: Span,
}

pub use crate::hir::HirEnumCase as EnumCaseInfo;

/// Collected `enum` metadata.
#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub def_id: DefId,
    pub module_id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub vis: Vis,
    pub generics: Vec<HirGenericParam>,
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
    /// For diagnostics only. Never seed declarations from an incomplete manifest.
    pub(crate) unlisted_source: Option<(finch_diagnostics::FileId, HashSet<&'static str>)>,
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
    pub def_gen: DefIdGen,
    pub next_type_param: u32,

    pub defs: HashMap<DefId, DefInfo>,
    pub modules: BTreeMap<ModuleId, ModuleScope>,
    pub module_by_name: HashMap<String, ModuleId>,

    pub structs: HashMap<DefId, StructInfo>,
    pub classes: HashMap<DefId, ClassInfo>,
    pub enums: HashMap<DefId, EnumInfo>,
    pub opaques: HashMap<DefId, OpaqueInfo>,
    pub traits: HashMap<DefId, TraitInfo>,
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
    /// Built-in methods on primitive/container types (`"String"`, `"Array"`, `"Dict"`, `"Set"`, `"Int"`, `"Result"`, `"Optional"`).
    pub builtin_methods: HashMap<&'static str, Vec<DefId>>,

    /// Resolved trait conformances (populated by `traits.rs` & `derive.rs`).
    pub conformances: Vec<HirConformance>,
    tests: test_files::TestDeclarations,
    /// Derived sharing & cycle facts keyed by nominal [`DefId`].
    pub type_facts: HashMap<DefId, TypeFacts>,
    /// Compiler-owned declarations seeded only into trusted scopes.
    pub runtime_builtins: HashMap<DefId, finch_abi::builtins::BuiltinId>,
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

impl ModuleScope {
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

    /// Creates a new [`SemaContext`] seeded with the Finch prelude and standard library.
    pub fn new(loaded: &LoadedPackage) -> Self {
        let mut ctx = Self {
            package_id: loaded.package_id,
            package_name: loaded.package_name.clone(),
            root_module: loaded.root_module,
            topo_order: loaded.topo_order.clone(),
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
            type_facts: HashMap::new(),
            runtime_builtins: HashMap::new(),
            rust_functions: Default::default(),
            rust_descriptors: HashMap::new(),
            callback_summaries: HashMap::new(),
            confined_callbacks: HashMap::new(),
            ownership_summaries: HashMap::new(),
            exit_summaries: HashMap::new(),
            metrics: SemaMetrics::default(),
        };

        ctx.seed_prelude_and_stdlib();

        // Seed external modules (Rust bindgen / precompiled .meta summaries).
        for (&mid, ext) in &loaded.external_modules {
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
                    let short = imp_name.rsplit('.').next().unwrap_or(imp_name).to_string();
                    imported_names.insert(short, target_id);
                    imported_names.insert(imp_name.clone(), target_id);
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
                if mid == loaded.root_module {
                    scope.unlisted_source =
                        crate::module_loader::unlisted_toolchain_source(lm, &loaded.source_map);
                }
                scope.files = lm.files.iter().map(|file| file.file).collect();
                scope.test_sources = std::sync::Arc::new(lm.test_sources.clone());
                scope.test_imports = lm.resolved_test_imports.clone();
                for (name, span) in &lm.raw_test_imports {
                    let short = name.rsplit('.').next().unwrap_or(name);
                    for key in [name.as_str(), short] {
                        scope
                            .test_import_spans
                            .entry(key.to_owned())
                            .or_insert(*span);
                        if let Some(&id) = lm.import_targets.get(name)
                            && scope.test_imports.contains(&id)
                            && !scope.imported_names.contains_key(key)
                        {
                            scope.test_imported_names.insert(key.to_owned(), id);
                        }
                    }
                }
            }

            ctx.add_test_files(lm.test_files.iter().copied());
            if lm.trusted_toolchain.as_slice() == [ModuleId::STD_IO] {
                ctx.seed_udp_operations(mid);
                ctx.seed_shared_file_operations(mid);
            }
            if lm.trusted_toolchain.contains(&ModuleId::STD_JSON) {
                ctx.seed_json_error_place(mid);
            }
            if lm.trusted_toolchain.contains(&ModuleId::STD_PROCESS) {
                ctx.seed_signal_registration(mid);
            }
            if lm.trusted_toolchain.contains(&ModuleId::STD_TASKS) {
                ctx.seed_scoped_slots(mid);
            }
            if lm.trusted_toolchain.contains(&ModuleId::STD_RANGES) {
                ctx.seed_range_positions(mid);
            }
            if lm.trusted_toolchain.contains(&ModuleId::STD_ITER) {
                ctx.seed_pull_stream_factory(mid);
            }
            if mid.raw() >= ModuleId::FIRST_USER && !lm.trusted_toolchain.is_empty() {
                ctx.seed_runtime_builtins(&lm.trusted_toolchain, mid);
            }
        }

        ctx
    }

    /// Allocates a fresh [`TypeParamId`].
    pub fn alloc_type_param(&mut self) -> TypeParamId {
        let id = TypeParamId::new(self.next_type_param);
        self.next_type_param += 1;
        id
    }

    /// Human-readable name of a [`DefId`].
    pub fn def_name(&self, id: DefId) -> String {
        self.defs
            .get(&id)
            .map(|d| d.name.clone())
            // A program can meet a native signature without importing `time`.
            .or_else(|| (id == WellKnown::Duration.def_id()).then(|| "time.Duration".to_owned()))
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
        ty.display_with(&|d| self.def_name(d))
    }

    /// The stored fields of a struct or class. Other types have none.
    pub fn stored_fields(&self, id: DefId) -> &[FieldInfo] {
        let fields = self.structs.get(&id).map(|s| &s.fields);
        fields
            .or_else(|| self.classes.get(&id).map(|c| &c.fields))
            .map_or(&[], Vec::as_slice)
    }

    pub fn computed_properties(&self, id: DefId) -> &[ComputedPropInfo] {
        let properties = self.structs.get(&id).map(|s| &s.computed_props);
        properties
            .or_else(|| self.classes.get(&id).map(|c| &c.computed_props))
            .map_or(&[], Vec::as_slice)
    }

    /// An actor is a nominal reference with a turn boundary at instance calls.
    pub fn is_actor(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Class { def, .. } if self.classes.get(def).is_some_and(|c| c.is_actor)
            || self.type_facts.get(def).is_some_and(|f| f.is_actor))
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
        // Some embedded modules have no declarations loaded in the production
        // graph. Use the usual import suggestions without loading a test edge.
        if let Some((module, _)) = crate::resolve::stdlib_import_suggestion(name)
            && let Some(diagnostic) = self.test_import_error(mid, module, span)
        {
            return Some(diagnostic);
        }
        for qualifier in scope.test_import_spans.keys() {
            let Some(imp) = self
                .module_by_name
                .get(qualifier)
                .and_then(|id| self.modules.get(id))
            else {
                continue;
            };
            if imp.package_id != PackageId::STD || scope.imports.contains(&imp.id) {
                continue;
            }
            let visible = |id: &DefId| self.defs.get(id).is_some_and(|d| d.vis.is_pub());
            let exported = if is_type {
                imp.types.get(name).is_some_and(visible)
            } else {
                imp.funcs_by_base
                    .get(name)
                    .is_some_and(|ids| ids.iter().any(visible))
            };
            if exported {
                return self.test_import_error(mid, qualifier, span);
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
        let mut found: Vec<(String, DefId)> = Vec::new();
        for &imp_mid in &scope.imports {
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
            && let Ty::Struct { def, args }
            | Ty::Class { def, args }
            | Ty::Enum { def, args }
            | Ty::Opaque { def, args } = &alias.target
            && args.is_empty()
        {
            return *def;
        }
        id
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_def(
        &mut self,
        id: DefId,
        module_id: ModuleId,
        package_id: PackageId,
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
            },
        );
    }
    fn seed_external_module(
        &mut self,
        mid: ModuleId,
        pkg_id: PackageId,
        ext: &ExternalModuleSummary,
    ) {
        let mut scope = ModuleScope {
            id: mid,
            package_id: pkg_id,
            name: ext.module_name.clone(),
            unselected_hints: ext.unselected_hints.clone(),
            ..ModuleScope::default()
        };

        let rust = ext.rust_abi.as_deref().filter(|_| ext.is_rust_binding);
        if let Some(abi) = rust {
            self.rust_functions.extend(abi.functions.clone());
        }
        let mut type_defs: HashMap<String, DefId> = HashMap::new();
        let mut def_remap: HashMap<DefId, DefId> = HashMap::new();
        for et in &ext.types {
            let def_id = self.def_gen.next_id();
            if let Some(symbol) = rust.and_then(|abi| abi.descriptors.get(&et.name)) {
                self.rust_descriptors.insert(def_id, symbol.clone());
            }
            if let Some(src_def) = et.source_def_id {
                def_remap.insert(src_def, def_id);
            }
            let kind = if et.is_opaque {
                DefKind::Opaque
            } else if et.is_class {
                DefKind::Class
            } else {
                DefKind::Struct
            };
            self.register_def(def_id, mid, pkg_id, &et.name, Vis::Pub, kind, Span::DUMMY);
            let generics: Vec<HirGenericParam> = et
                .generic_params
                .iter()
                .map(|g| HirGenericParam {
                    id: self.alloc_type_param(),
                    name: g.clone(),
                    bounds: vec![],
                })
                .collect();
            self.opaques.insert(
                def_id,
                OpaqueInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: et.name.clone(),
                    vis: Vis::Pub,
                    generics,
                    facts: et.facts.clone(),
                    span: Span::DUMMY,
                },
            );
            self.type_facts.insert(def_id, et.facts.clone());
            scope.types.insert(et.name.clone(), def_id);
            type_defs.insert(et.name.clone(), def_id);
        }

        for etr in &ext.traits {
            let def_id = self.def_gen.next_id();
            self.register_def(
                def_id,
                mid,
                pkg_id,
                &etr.name,
                Vis::Pub,
                DefKind::Trait,
                Span::DUMMY,
            );
            let mut assoc_types = Vec::new();
            for aname in &etr.assoc_types {
                let aid = self.def_gen.next_id();
                self.register_def(
                    aid,
                    mid,
                    pkg_id,
                    aname,
                    Vis::Pub,
                    DefKind::AssocType,
                    Span::DUMMY,
                );
                assoc_types.push(AssocTypeInfo {
                    def_id: aid,
                    name: aname.clone(),
                    bounds: vec![],
                    span: Span::DUMMY,
                });
            }
            let mut method_ids = Vec::new();
            for em in &etr.methods {
                let mdef = self.def_gen.next_id();
                self.register_def(
                    mdef,
                    mid,
                    pkg_id,
                    &em.name,
                    Vis::Pub,
                    DefKind::TraitMethod,
                    Span::DUMMY,
                );
                let params = external_params(&em.params, &def_remap);
                let ret_ty = remap_external_ty(&em.ret_ty, &def_remap);
                let kind = FuncKind::TraitRequirement;
                self.funcs.insert(
                    mdef,
                    FuncSig {
                        vis: Vis::Pub,
                        is_static: em.is_static,
                        owner_def: Some(def_id),
                        owner_ty: Some(Ty::SelfTy),
                        trait_def: Some(def_id),
                        ret_sending: em.ret_sending,
                        ..FuncSig::new(
                            mdef,
                            (mid, pkg_id),
                            kind,
                            &em.name,
                            params,
                            ret_ty,
                            Span::DUMMY,
                        )
                    },
                );
                if let Some(effects) = &em.ownership_summary {
                    self.ownership_summaries.insert(mdef, effects.clone());
                }
                if !em.callback_summaries.is_empty() {
                    self.callback_summaries
                        .insert(mdef, em.callback_summaries.clone());
                }
                method_ids.push(mdef);
            }
            self.traits.insert(
                def_id,
                TraitInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: etr.name.clone(),
                    vis: Vis::Pub,
                    generics: vec![],
                    supertraits: vec![],
                    assoc_types,
                    methods: method_ids,
                    span: Span::DUMMY,
                },
            );
            scope.types.insert(etr.name.clone(), def_id);
        }

        for ef in &ext.functions {
            let fdef = self.def_gen.next_id();
            let key = ef.callable_key();
            let owner_def = ef
                .owner_type
                .as_ref()
                .and_then(|o| type_defs.get(o).copied());
            let (def_kind, kind) = match (owner_def, ef.is_static) {
                (None, _) => (DefKind::ExternalFunc, FuncKind::Free),
                (Some(_), true) => (DefKind::StaticMethod, FuncKind::StaticMethod),
                (Some(_), false) => (DefKind::ExternalMethod, FuncKind::InherentMethod),
            };
            self.register_def(fdef, mid, pkg_id, &ef.name, Vis::Pub, def_kind, Span::DUMMY);
            let params = external_params(&ef.params, &def_remap);
            let ret_ty = remap_external_ty(&ef.ret_ty, &def_remap);
            self.funcs.insert(
                fdef,
                FuncSig {
                    vis: Vis::Pub,
                    is_static: ef.is_static,
                    owner_def,
                    owner_ty: owner_def.map(|def| Ty::Opaque { def, args: vec![] }),
                    ret_sending: ef.ret_sending,
                    is_external_ffi: ext.is_rust_binding,
                    ffi_c_symbol: ef.c_symbol.clone(),
                    ffi_is_blocking: ef.is_blocking,
                    ..FuncSig::new(
                        fdef,
                        (mid, pkg_id),
                        kind,
                        &ef.name,
                        params,
                        ret_ty,
                        Span::DUMMY,
                    )
                },
            );
            if let Some(effects) = &ef.ownership_summary {
                self.ownership_summaries.insert(fdef, effects.clone());
            } else if !ext.is_rust_binding {
                self.ownership_summaries.insert(
                    fdef,
                    crate::OwnershipSummary::unknown_external(ef.params.len()),
                );
            }
            let callbacks = if ef.callback_summaries.is_empty() {
                vec![ParamSummary::default(); ef.params.len()]
            } else {
                ef.callback_summaries.clone()
            };
            self.callback_summaries.insert(fdef, callbacks);
            let exit_sum = if let Some(es) = &ef.exit_summary {
                es.clone()
            } else if ef.is_audited_exit_safe {
                ExitEffectSummary {
                    audited_safe: true,
                    ..ExitEffectSummary::default()
                }
            } else if ef
                .c_symbol
                .as_ref()
                .and_then(|symbol| self.rust_functions.get(symbol))
                .is_some_and(|call| call.execution.is_async())
            {
                ExitEffectSummary {
                    can_park: true,
                    reasons: vec![ExitViolationReason {
                        kind: ExitViolationKind::Parks,
                        detail: format!(
                            "async Rust call `{}` can suspend and is forbidden in exit actions",
                            ef.name
                        ),
                        call_chain: vec![ef.name.clone()],
                    }],
                    ..ExitEffectSummary::default()
                }
            } else if ext.is_rust_binding {
                ExitEffectSummary {
                    can_block: ef.is_blocking,
                    unknown_call: !ef.is_audited_exit_safe,
                    reasons: vec![ExitViolationReason {
                        kind: if ef.is_blocking {
                            ExitViolationKind::BlocksWorker
                        } else {
                            ExitViolationKind::UnverifiedFfi
                        },
                        detail: format!(
                            "foreign function `{}` lacks an audited exit-safe contract",
                            ef.name
                        ),
                        call_chain: vec![ef.name.clone()],
                    }],
                    ..ExitEffectSummary::default()
                }
            } else {
                ExitEffectSummary::default()
            };
            self.exit_summaries.insert(fdef, exit_sum);

            if let Some(odef) = owner_def {
                self.inherent_methods.entry(odef).or_default().push(fdef);
            } else {
                scope.funcs.entry(key).or_default().push(fdef);
                scope
                    .funcs_by_base
                    .entry(ef.name.clone())
                    .or_default()
                    .push(fdef);
            }
        }

        self.modules.insert(mid, scope);
    }
}

/// Converts AST visibility to semantic [`Vis`].
pub fn to_vis(v: ast::Visibility) -> Vis {
    if v.is_pub() { Vis::Pub } else { Vis::Private }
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
        // The module `time`, also when its own files are being tested.
        let declares_time =
            mid == ModuleId::STD_TIME || lm.trusted_toolchain.contains(&ModuleId::STD_TIME);
        for file in &lm.files {
            for decl in &file.decls {
                let (name, vis, kind, params) = match &decl.kind {
                    DeclKind::Struct(s) => (&s.name, s.vis, DefKind::Struct, &s.generics),
                    DeclKind::Class(c) => (&c.name, c.vis, DefKind::Class, &c.generics),
                    DeclKind::Enum(e) => (&e.name, e.vis, DefKind::Enum, &e.generics),
                    DeclKind::Trait(t) => (&t.name, t.vis, DefKind::Trait, &t.generics),
                    DeclKind::TypeAlias(t) => (&t.name, t.vis, DefKind::TypeAlias, &t.generics),
                    _ => continue,
                };
                register_type_stub(
                    ctx,
                    mid,
                    lm.package_id,
                    name,
                    to_vis(vis),
                    kind,
                    params,
                    decl.span,
                    declares_time,
                    bag,
                );
            }
        }
    }

    ctx.separate_test_names();

    // Pass 2: Expand aliases in dependency order, including forward references.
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

    // A signature can name an associated type of a trait that is declared later, for
    // example of a supertrait. So know the associated types of every trait first.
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
                    DeclKind::Struct(s) => collect_properties(
                        ctx,
                        mid,
                        lm.package_id,
                        PropertyOwner::Struct(s),
                        &mut bodies,
                        bag,
                    ),
                    DeclKind::Class(c) => collect_properties(
                        ctx,
                        mid,
                        lm.package_id,
                        PropertyOwner::Class(c),
                        &mut bodies,
                        bag,
                    ),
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

    // Pass 4: Collect free functions, module lets, and impl blocks.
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
                        collect_impl(ctx, mid, lm.package_id, imp, &mut bodies, bag)
                    }
                    _ => {}
                }
            }
        }
    }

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

    // A source-backed optimization is attached only after the ordinary
    // declaration and its labels have been resolved in the trusted module.
    for (&mid, module) in &loaded.modules {
        let &[source] = module.trusted_toolchain.as_slice() else {
            continue;
        };
        let Some((owner, _)) = crate::module_loader::embedded_stdlib_sources(source) else {
            continue;
        };
        for decl in finch_abi::builtins::ALL {
            if decl.lowering == finch_abi::builtins::Lowering::Runtime
                || !decl.modules.contains(&owner)
            {
                continue;
            }
            let Some(ids) = ctx.modules[&mid].funcs_by_base.get(decl.symbol) else {
                continue;
            };
            for &id in ids {
                let sig = &ctx.funcs[&id];
                if sig.has_body
                    && sig.vis.is_pub()
                    && !sig.is_external_ffi
                    && sig.generics.is_empty()
                    && sig.ret_ty == runtime::runtime_type(&decl.result)
                    && sig.params.len() == decl.params.len()
                    && sig.params.iter().zip(decl.params).all(|(p, expected)| {
                        p.ext_label.as_deref() == expected.label
                            && p.ty == runtime::runtime_type(&expected.ty)
                            && !p.is_variadic
                            && !p.is_sending
                    })
                {
                    ctx.runtime_builtins.insert(id, decl.id);
                }
            }
        }
    }
    bodies
}

#[allow(clippy::too_many_arguments)]
fn register_type_stub(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ident: &ast::Ident,
    vis: Vis,
    kind: DefKind,
    params: &[ast::GenericParam],
    span: Span,
    declares_time: bool,
    bag: &mut DiagnosticBag,
) {
    if let Some(&prev_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(&ident.name)) {
        let prev_span = ctx.defs[&prev_id].span;
        bag.emit(
            Diagnostic::error(format!(
                "duplicate type or trait declaration `{}`",
                ident.name
            ))
            .with_code("E0210")
            .with_primary_label(ident.span, "redeclared here")
            .with_secondary_label(prev_span, "first declared here"),
        );
        return;
    }
    // Native calls such as `tasks.sleep` name this type in their signatures.
    let duration = WellKnown::Duration.def_id();
    let id = if ident.name == "Duration" && declares_time && !ctx.defs.contains_key(&duration) {
        duration
    } else {
        ctx.def_gen.next_id()
    };
    let params = params.iter().map(|p| p.name.name.clone()).collect();
    ctx.type_params.insert(id, params);
    ctx.register_def(id, mid, pkg_id, &ident.name, vis, kind, span);
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.types.insert(ident.name.clone(), id);
    }
}

/// Generic parameters that a declaration can name, with their inline bounds.
#[derive(Debug, Default, Clone)]
pub(crate) struct TypeParams {
    pub ids: HashMap<String, TypeParamId>,
    pub bounds: HashMap<TypeParamId, Vec<DefId>>,
}

impl TypeParams {
    /// Add `generics`. A parameter hides an earlier one with the same name.
    pub fn extend<'a>(&mut self, generics: impl IntoIterator<Item = &'a HirGenericParam>) {
        for g in generics {
            self.ids.insert(g.name.clone(), g.id);
            self.bounds.insert(g.id, g.bounds.clone());
        }
    }
}

impl<'a> FromIterator<&'a HirGenericParam> for TypeParams {
    fn from_iter<I: IntoIterator<Item = &'a HirGenericParam>>(generics: I) -> Self {
        let mut params = Self::default();
        params.extend(generics);
        params
    }
}

/// What a written type can refer to besides the declarations of its module.
#[derive(Clone, Copy)]
pub(crate) struct TypeScope<'a> {
    pub module: ModuleId,
    pub params: &'a TypeParams,
    pub self_ty: Option<&'a Ty>,
    pub in_trait: Option<DefId>,
}

/// Resolves a list of generic parameters into [`HirGenericParam`]s.
pub fn resolve_generic_params(
    ctx: &mut SemaContext,
    mid: ModuleId,
    params: &[GenericParam],
    bag: &mut DiagnosticBag,
) -> Vec<HirGenericParam> {
    let mut out: Vec<HirGenericParam> = Vec::with_capacity(params.len());
    for gp in params {
        if out.iter().any(|g| g.name == gp.name.name) {
            bag.emit(
                Diagnostic::error(format!("duplicate generic parameter `{}`", gp.name.name))
                    .with_code("E0211")
                    .with_primary_label(gp.name.span, "duplicate type parameter"),
            );
            continue;
        }
        let id = ctx.alloc_type_param();
        let mut bounds = Vec::new();
        for b in &gp.bounds {
            if let Some(tdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
                bounds.push(tdef);
            }
        }
        out.push(HirGenericParam {
            id,
            name: gp.name.name.clone(),
            bounds,
        });
    }
    out
}

/// Resolves a trait [`Path`] in `mid` (local module, imported module, or prelude).
pub fn resolve_trait_path(
    ctx: &mut SemaContext,
    mid: ModuleId,
    path: &Path,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    let def_id = resolve_type_path_def(ctx, mid, path, bag)?;
    if ctx.traits.contains_key(&def_id)
        || ctx
            .defs
            .get(&def_id)
            .is_some_and(|d| d.kind == DefKind::Trait)
    {
        Some(def_id)
    } else {
        bag.emit(
            Diagnostic::error(format!("`{}` is not a trait", ctx.def_name(def_id)))
                .with_code("E0212")
                .with_primary_label(path.span, "expected a trait"),
        );
        None
    }
}

/// Resolves a [`Path`] to a nominal type/trait/alias [`DefId`], enforcing `pub` visibility across modules.
pub fn resolve_type_path_def(
    ctx: &mut SemaContext,
    mid: ModuleId,
    path: &Path,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    if path.segments.len() == 1 {
        let name = &path.segments[0].name;
        if let Some(&id) = ctx.modules.get(&mid).and_then(|m| m.types.get(name)) {
            return Some(id);
        }
        if let Some(&id) = ctx
            .modules
            .get(&ModuleId::PRELUDE)
            .and_then(|m| m.types.get(name))
        {
            if let Some(m) = ctx.modules.get_mut(&mid) {
                m.consulted_prelude.insert(name.clone());
            }
            return Some(id);
        }
        match ctx.lookup_imported_std_type(mid, name) {
            Ok(Some(id)) => {
                ctx.note_imported_type(mid, id, path.span);
                return Some(id);
            }
            Err(matches) => {
                let quals: Vec<String> = matches
                    .iter()
                    .map(|(m, _)| format!("`{m}.{name}`"))
                    .collect();
                bag.emit(
                    Diagnostic::error(format!(
                        "ambiguous type `{name}`: imported from multiple standard modules ({})",
                        quals.join(", ")
                    ))
                    .with_code("E0213")
                    .with_primary_label(path.span, "ambiguous type name")
                    .with_help(format!("qualify the type as {}", quals.join(" or "))),
                );
                return None;
            }
            Ok(None) => {}
        }
        if let Some(diag) = ctx
            .test_file_item_error(mid, name, path.span)
            .or_else(|| ctx.test_std_item_error(mid, name, path.span, true))
        {
            bag.emit(diag);
            return None;
        }
        let mut diag = Diagnostic::error(format!("cannot find type `{name}` in this scope"))
            .with_code("E0213")
            .with_primary_label(path.span, "not found in scope");
        if matches!(name.as_str(), "Pool" | "Feeder")
            && let Some((mod_name, qual)) = crate::resolve::stdlib_import_suggestion(name)
        {
            diag = diag.with_help(format!("add `import {mod_name}` and use `{qual}.{name}`"));
        }
        diag = diag.with_hint(hints::type_name(name));
        bag.emit(diag);
        return None;
    }

    // Qualified path: `module.Type` or `a.b.Type`
    let type_seg = path.segments.last()?;
    let mod_prefix = ast::dotted(&path.segments[..path.segments.len() - 1]);

    let target_mid = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.imported_names.get(&mod_prefix).copied())
        .or_else(|| {
            // Also check full module name if imported
            ctx.module_by_name.get(&mod_prefix).copied().filter(|tid| {
                ctx.modules
                    .get(&mid)
                    .is_some_and(|m| m.imports.contains(tid))
            })
        });

    let Some(target_mid) = target_mid else {
        if let Some(diag) = ctx.test_import_error(mid, &mod_prefix, path.span) {
            bag.emit(diag);
        } else if crate::module_loader::stdlib_module_id(&mod_prefix).is_some() {
            bag.emit(
                Diagnostic::error(format!("module `{mod_prefix}` is not imported"))
                    .with_code("E0214")
                    .with_primary_label(
                        path.span,
                        format!("use of unimported module `{mod_prefix}`"),
                    )
                    .with_help(format!("add `import {mod_prefix}` at the top of this file")),
            );
        } else {
            bag.emit(
                Diagnostic::error(format!("cannot find module `{mod_prefix}`"))
                    .with_code("E0214")
                    .with_primary_label(path.span, "unknown module qualifier"),
            );
        }
        return None;
    };

    ctx.note_import(mid, target_mid, path.span);
    let Some(&def_id) = ctx
        .modules
        .get(&target_mid)
        .and_then(|m| m.types.get(&type_seg.name))
    else {
        let error = ctx.test_file_item_error(target_mid, &type_seg.name, type_seg.span);
        bag.emit(error.unwrap_or_else(|| {
            Diagnostic::error(format!(
                "module `{mod_prefix}` has no type `{}`",
                type_seg.name
            ))
            .with_code("E0215")
            .with_primary_label(type_seg.span, "not found in module")
        }));
        return None;
    };

    if target_mid != mid && !ctx.defs[&def_id].vis.is_pub() {
        bag.emit(
            Diagnostic::error(format!(
                "type `{}` is private to module `{mod_prefix}`",
                type_seg.name
            ))
            .with_code("E0216")
            .with_primary_label(type_seg.span, "private type cannot be accessed here")
            .with_secondary_label(ctx.defs[&def_id].span, "declared private here"),
        );
        return None;
    }

    Some(def_id)
}

/// Resolves an AST [`TypeExpr`] to a semantic [`Ty`] and returns `(ty, is_sending)`.
pub(crate) fn resolve_type_expr(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    te: &TypeExpr,
    bag: &mut DiagnosticBag,
) -> (Ty, bool) {
    let resolved = match &te.kind {
        TypeKind::Optional(inner) => {
            let (ty, _) = resolve_type_expr(ctx, scope, inner, bag);
            (Ty::optional(ty), false)
        }
        TypeKind::Array(inner) => {
            let (ty, _) = resolve_type_expr(ctx, scope, inner, bag);
            (Ty::array(ty), false)
        }
        TypeKind::Dict { key, value } => {
            let (k, _) = resolve_type_expr(ctx, scope, key, bag);
            let (v, _) = resolve_type_expr(ctx, scope, value, bag);
            (Ty::dict(k, v), false)
        }
        TypeKind::Tuple(elems) => {
            if elems.is_empty() {
                return (Ty::Void, false);
            }
            let fields = elems
                .iter()
                .map(|e| {
                    let (ty, _) = resolve_type_expr(ctx, scope, &e.ty, bag);
                    TupleFieldTy {
                        label: e.label.as_ref().map(|l| l.name.clone()),
                        ty,
                    }
                })
                .collect();
            (Ty::Tuple(fields), false)
        }
        TypeKind::Func {
            params,
            ret,
            bounds,
        } => {
            let mut p_tys = Vec::with_capacity(params.len());
            let mut p_sending = Vec::with_capacity(params.len());
            for p in params {
                let (pt, ps) = resolve_type_expr(ctx, scope, p, bag);
                p_tys.push(pt);
                p_sending.push(ps);
            }
            let (r_ty, r_send) = resolve_type_expr(ctx, scope, ret, bag);
            (
                Ty::Fn {
                    params: p_tys,
                    ret: Box::new(r_ty),
                    param_sending: p_sending,
                    ret_sending: r_send,
                    is_send: resolve_function_bounds(ctx, scope.module, bounds, bag),
                },
                false,
            )
        }
        TypeKind::Existential(bounds) => {
            let mut traits = Vec::new();
            let mut is_send = false;
            for b in bounds {
                if let Some(tdef) = resolve_trait_path(ctx, scope.module, &b.path, bag) {
                    if tdef == WellKnown::Send.def_id() {
                        is_send = true;
                    } else {
                        traits.push(tdef);
                    }
                }
            }
            (Ty::Existential { traits, is_send }, false)
        }
        TypeKind::Path { segments } => {
            let ty = resolve_type_path(ctx, scope, segments, te.span, bag);
            (ty, false)
        }
        TypeKind::Error => (Ty::Error, false),
    };
    if !resolved.0.fits_expansion(None, None) {
        bag.emit(crate::ty::expansion_error(te.span));
        return (Ty::Error, false);
    }
    if let Some(payload) = crate::noncopyable::noncopyable_payload(&resolved.0) {
        bag.emit(crate::noncopyable::storage_error(
            ctx,
            payload,
            te.span,
            "a copyable type",
        ));
    }
    resolved
}

const NO_PARAMS: &[&str] = &[];

fn builtin_type_params(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "Void" | "Never" | "Bool" | "Float64" | "String" | "Self" => Some(&[]),
        "Array" | "Set" | "Optional" => Some(&["T"]),
        "Dictionary" | "Map" => Some(&["K", "V"]),
        "Result" => Some(&["T", "E"]),
        other => IntKind::from_name(other).map(|_| &[][..]),
    }
}

pub(crate) fn check_type_arity(
    name: &str,
    expected: usize,
    found: usize,
    span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    if found == expected {
        return true;
    }
    bag.emit(type_arity_error(name, expected, found, span));
    false
}

impl SemaContext {
    /// The type parameters of a declaration, also of one that the compiler
    /// supplies. `None` if it is no type that takes arguments.
    fn written_params(&self, def: DefId) -> Option<Vec<String>> {
        if let Some(params) = self.type_params.get(&def) {
            return Some(params.clone());
        }
        let supplied = (self.enums.get(&def).map(|t| &t.generics))
            .or_else(|| self.opaques.get(&def).map(|t| &t.generics))
            .or_else(|| self.type_aliases.get(&def).map(|t| &t.generics))?;
        Some(match supplied.as_slice() {
            // The compiler numbers the parameters of its own types.
            [only] if only.name == "T0" => vec!["T".to_string()],
            params => params.iter().map(|p| p.name.clone()).collect(),
        })
    }
}

fn type_arity_error(name: &str, expected: usize, found: usize, span: Span) -> Diagnostic {
    Diagnostic::error(format!(
        "wrong number of generic arguments for `{name}`: expected {expected}, found {found}"
    ))
    .with_code("E0367")
    .with_primary_label(span, format!("expected {expected} generic argument(s)"))
}

fn resolve_type_path(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    segments: &[ast::TypePathSegment],
    span: Span,
    bag: &mut DiagnosticBag,
) -> Ty {
    let TypeScope {
        module: mid,
        self_ty,
        in_trait,
        ..
    } = scope;
    if segments.is_empty() {
        return Ty::Error;
    }

    let first = &segments[0];
    let first_name = first.name.name.as_str();

    // A type annotation, unlike a constructor call, cannot infer missing
    // arguments. Check arity before substitution, even inside an alias.
    if segments.len() == 1
        && let Some(params) = builtin_type_params(first_name)
    {
        if !check_written_arity(first, params, bag) {
            return Ty::Error;
        }
        let mut args = first
            .args
            .iter()
            .map(|arg| resolve_type_expr(ctx, scope, arg, bag).0);
        let mut arg = || args.next().unwrap_or(Ty::Error);
        return match first_name {
            "Void" => Ty::Void,
            "Never" => Ty::Never,
            "Bool" => Ty::Bool,
            "Float64" => Ty::Float64,
            "String" => Ty::String,
            "Self" => self_ty.cloned().unwrap_or(Ty::SelfTy),
            "Array" => Ty::array(arg()),
            "Dictionary" | "Map" => Ty::dict(arg(), arg()),
            "Set" => Ty::set(arg()),
            "Optional" => Ty::optional(arg()),
            "Result" => Ty::result(arg(), arg()),
            other => IntKind::from_name(other).map_or(Ty::Error, Ty::Int),
        };
    }

    // 2. Check if first segment is `Self` or a generic type parameter -> possibly projected (`C.Item`, `A.Iter.Item`).
    let parameter = scope.params.ids.get(first_name);
    if first_name == "Self" || parameter.is_some() {
        if !check_written_arity(first, NO_PARAMS, bag) {
            return Ty::Error;
        }
        let mut base = match parameter {
            Some(&id) if first_name != "Self" => Ty::Param {
                id,
                name: first_name.to_string(),
            },
            _ => self_ty.cloned().unwrap_or(Ty::SelfTy),
        };
        for seg in &segments[1..] {
            let assoc_name = seg.name.name.as_str();
            let found_trait =
                find_assoc_trait_for_base(ctx, scope, &base, assoc_name, seg.span, bag);
            base = project_type(base, found_trait, assoc_name);
        }
        return base;
    }

    // 3. Inside a trait body, bare associated type name (`Item`, `Iter`) means `Self.Item`.
    if segments.len() == 1
        && let Some(tdef) = in_trait
        && let Some(tinfo) = ctx.traits.get(&tdef)
        && tinfo.assoc_types.iter().any(|a| a.name == first_name)
    {
        return Ty::AssocProj {
            base: Box::new(self_ty.cloned().unwrap_or(Ty::SelfTy)),
            trait_def: tdef,
            assoc_name: first_name.to_string(),
        };
    }

    // 4. Otherwise resolve as a nominal type path (possibly module-qualified like `geometry.Interval` or `Uuid.Id`)
    // and optional trailing associated projections (`Scores.Iter.Item`).
    // Try longest module-qualified prefix first.
    let mut resolved_def: Option<(DefId, usize)> = None;

    // Check if segments[0..k] is `module.Type` or `Type`.
    for split in (1..=segments.len()).rev() {
        let candidate_path = Path {
            segments: segments[..split].iter().map(|s| s.name.clone()).collect(),
            span,
        };
        if split == 1 {
            let n = &segments[0].name.name;
            if let Some(&id) = ctx.modules.get(&mid).and_then(|m| m.types.get(n)) {
                resolved_def = Some((id, 1));
                break;
            }
            if let Some(&id) = ctx
                .modules
                .get(&ModuleId::PRELUDE)
                .and_then(|m| m.types.get(n))
            {
                if let Some(m) = ctx.modules.get_mut(&mid) {
                    m.consulted_prelude.insert(n.clone());
                }
                resolved_def = Some((id, 1));
                break;
            }
            match ctx.lookup_imported_std_type(mid, n) {
                Ok(Some(id)) => {
                    ctx.note_imported_type(mid, id, span);
                    resolved_def = Some((id, 1));
                    break;
                }
                Err(matches) => {
                    let quals: Vec<String> =
                        matches.iter().map(|(m, _)| format!("`{m}.{n}`")).collect();
                    bag.emit(
                        Diagnostic::error(format!(
                            "ambiguous type `{n}`: imported from multiple standard modules ({})",
                            quals.join(", ")
                        ))
                        .with_code("E0213")
                        .with_primary_label(segments[0].span, "ambiguous type name")
                        .with_help(format!("qualify the type as {}", quals.join(" or "))),
                    );
                    return Ty::Error;
                }
                Ok(None) => {}
            }
        } else {
            let mod_prefix = ast::dotted(&candidate_path.segments[..split - 1]);
            let target_mid = ctx
                .modules
                .get(&mid)
                .and_then(|m| m.imported_names.get(&mod_prefix).copied());
            if let Some(tmid) = target_mid
                && let Some(&id) = ctx
                    .modules
                    .get(&tmid)
                    .and_then(|m| m.types.get(&segments[split - 1].name.name))
            {
                if tmid != mid && !ctx.defs[&id].vis.is_pub() {
                    bag.emit(
                        Diagnostic::error(format!(
                            "type `{}` is private to module `{mod_prefix}`",
                            segments[split - 1].name.name
                        ))
                        .with_code("E0216")
                        .with_primary_label(segments[split - 1].span, "private type")
                        .with_secondary_label(ctx.defs[&id].span, "declared private here"),
                    );
                    return Ty::Error;
                }
                ctx.note_import(mid, tmid, span);
                resolved_def = Some((id, split));
                break;
            }
        }
    }

    let Some((def_id, consumed)) = resolved_def else {
        // Re-run resolve_type_path_def to emit an accurate diagnostic.
        let full_path = Path {
            segments: segments.iter().map(|s| s.name.clone()).collect(),
            span,
        };
        let _ = resolve_type_path_def(ctx, mid, &full_path, bag);
        return Ty::Error;
    };

    let nominal = &segments[consumed - 1];
    let params = ctx.written_params(def_id);
    let count = params.as_ref().map_or(0, Vec::len);
    if let Some(params) = params
        && !check_written_arity(nominal, &params, bag)
    {
        // Retain the receiver identity for completions while the user
        // types `Atomic` or `Mutex`. An error argument cannot reach MIR.
        if ctx.opaques.contains_key(&def_id) && consumed == segments.len() {
            return Ty::Opaque {
                def: def_id,
                args: vec![Ty::Error; count],
            };
        }
        return Ty::Error;
    }
    let type_args: Vec<Ty> = nominal
        .args
        .iter()
        .map(|a| resolve_type_expr(ctx, scope, a, bag).0)
        .collect();

    let mut base = instantiate_nominal(ctx, def_id, type_args, span, bag);

    // Apply any remaining segments as associated type projections (`Scores.Iter.Item`).
    for seg in &segments[consumed..] {
        let assoc_name = seg.name.name.as_str();
        let found_trait = find_assoc_trait_for_base(ctx, scope, &base, assoc_name, seg.span, bag);
        base = project_type(base, found_trait, assoc_name);
    }

    base
}

/// A type annotation gives an argument for each parameter in `params`.
fn check_written_arity(
    segment: &ast::TypePathSegment,
    params: &[impl AsRef<str>],
    bag: &mut DiagnosticBag,
) -> bool {
    let name = &segment.name.name;
    let found = segment.args.len();
    if found == params.len() {
        return true;
    }
    let form = if params.is_empty() {
        format!("write `{name}`")
    } else {
        let params: Vec<_> = params.iter().map(AsRef::as_ref).collect();
        format!("write the full form, `{name}<{}>`", params.join(", "))
    };
    bag.emit(type_arity_error(name, params.len(), found, segment.span).with_help(form));
    false
}

/// The shorthand `S.Item` for an iterable is exactly `S.Iter.Item`. Keep
/// one representation so generic bounds and where-equalities agree.
fn project_type(base: Ty, found: Option<DefId>, name: &str) -> Ty {
    let trait_def = found.unwrap_or_default();
    if name == "Item" && trait_def == WellKnown::Iterable.def_id() {
        return Ty::AssocProj {
            base: Box::new(crate::traits::iter_projection(base)),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_owned(),
        };
    }
    Ty::AssocProj {
        base: Box::new(base),
        trait_def,
        assoc_name: name.to_string(),
    }
}

fn find_assoc_trait_for_base(
    ctx: &SemaContext,
    scope: TypeScope<'_>,
    base: &Ty,
    assoc_name: &str,
    span: Span,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    let mut candidate_traits: Vec<DefId> = Vec::new();
    match base {
        Ty::Param { id, .. } => {
            if let Some(bounds) = scope.params.bounds.get(id) {
                for &b in bounds {
                    collect_traits_with_assoc(ctx, b, assoc_name, &mut candidate_traits);
                }
            }
        }
        Ty::SelfTy => {
            if let Some(tdef) = scope.in_trait {
                collect_traits_with_assoc(ctx, tdef, assoc_name, &mut candidate_traits);
            }
        }
        Ty::AssocProj {
            trait_def,
            assoc_name: prev_assoc,
            ..
        } => {
            if let Some(tinfo) = ctx.traits.get(trait_def)
                && let Some(ainfo) = tinfo.assoc_types.iter().find(|a| a.name == *prev_assoc)
            {
                for &b in &ainfo.bounds {
                    collect_traits_with_assoc(ctx, b, assoc_name, &mut candidate_traits);
                }
            }
        }
        _ => {
            // Restrict concrete lookups to relevant declarations when known.
            for imp in ctx.impls.values() {
                if let Some(trait_def) = imp.trait_def
                    && crate::traits::match_conformance_head(&imp.target_ty, base).is_some()
                {
                    collect_traits_with_assoc(ctx, trait_def, assoc_name, &mut candidate_traits);
                }
            }
            if crate::traits::builtin_iterable_item(base).is_some() || base.is_range() {
                collect_traits_with_assoc(
                    ctx,
                    WellKnown::Iterable.def_id(),
                    assoc_name,
                    &mut candidate_traits,
                );
            }
            if candidate_traits.is_empty() {
                // A method or typealias can precede the implementation it names.
                for tinfo in ctx.traits.values() {
                    if tinfo.assoc_types.iter().any(|a| a.name == assoc_name) {
                        candidate_traits.push(tinfo.def_id);
                    }
                }
            }
        }
    }

    // Sequence.Iter and Iterable.Iter share one associated type. For a
    // cursor, its own Item always wins over the derived shorthand.
    if assoc_name == "Iter" && candidate_traits.contains(&WellKnown::Iterable.def_id()) {
        candidate_traits.retain(|t| *t != WellKnown::Sequence.def_id());
    }
    if assoc_name == "Item" && candidate_traits.contains(&WellKnown::Cursor.def_id()) {
        candidate_traits.retain(|t| *t != WellKnown::Iterable.def_id());
    }
    candidate_traits.sort();
    candidate_traits.dedup();

    if candidate_traits.len() == 1 {
        Some(candidate_traits[0])
    } else if candidate_traits.len() > 1 {
        let names: Vec<String> = candidate_traits.iter().map(|&d| ctx.def_name(d)).collect();
        bag.emit(
            Diagnostic::error(format!(
                "ambiguous associated type `{assoc_name}` (provided by traits: {})",
                names.join(", ")
            ))
            .with_code("E0240")
            .with_primary_label(span, "ambiguous associated type projection")
            .with_help(if assoc_name == "Item" {
                format!(
                    "write `{}.Iter.Item` to name the loop element",
                    ctx.display_ty(base)
                )
            } else {
                "choose a bound that supplies just one associated type with this name".to_string()
            }),
        );
        Some(candidate_traits[0])
    } else {
        bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no associated type `{assoc_name}`",
                ctx.display_ty(base)
            ))
            .with_code("E0241")
            .with_primary_label(span, "no associated type found on bounds of base type"),
        );
        None
    }
}

fn collect_traits_with_assoc(
    ctx: &SemaContext,
    trait_def: DefId,
    assoc_name: &str,
    out: &mut Vec<DefId>,
) {
    // Walk each bound once, including when recovering from an invalid cycle.
    for id in crate::traits::erased_bounds(ctx, &[trait_def]) {
        if (id == WellKnown::Iterable.def_id() && assoc_name == "Item")
            || ctx
                .traits
                .get(&id)
                .is_some_and(|info| info.assoc_types.iter().any(|a| a.name == assoc_name))
        {
            out.push(id);
        }
    }
}

fn check_supertrait_cycles(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    let mut roots: Vec<_> = ctx.traits.keys().copied().collect();
    roots.sort_unstable();
    let graph = crate::graph::Dependencies::build(roots, |id| {
        ctx.traits
            .get(&id)
            .into_iter()
            .flat_map(|info| info.supertraits.iter().copied())
    });
    for cycle in graph.cycles {
        if let Some(info) = cycle.first().and_then(|id| ctx.traits.get(id)) {
            let mut diagnostic =
                Diagnostic::error(format!("cycle in supertraits of `{}`", info.name))
                    .with_code("E0376")
                    .with_primary_label(info.span, "this trait requires itself");
            for id in cycle.iter().skip(1) {
                if let Some(other) = ctx.traits.get(id) {
                    diagnostic =
                        diagnostic.with_secondary_label(other.span, "also part of this cycle");
                }
            }
            bag.emit(diagnostic);
        }
    }
}

/// Expands a nominal `DefId` (including `typealias` substitution preserving original owner!) into a `Ty`.
pub fn instantiate_nominal(
    ctx: &SemaContext,
    def_id: DefId,
    args: Vec<Ty>,
    span: Span,
    bag: &mut DiagnosticBag,
) -> Ty {
    let Some(info) = ctx.defs.get(&def_id) else {
        return Ty::Error;
    };
    match info.kind {
        DefKind::Struct => Ty::Struct { def: def_id, args },
        DefKind::Class => Ty::Class { def: def_id, args },
        DefKind::Enum => {
            if def_id == WellKnown::Never.def_id() {
                Ty::Never
            } else if def_id == WellKnown::Optional.def_id() {
                Ty::optional(args.into_iter().next().unwrap_or(Ty::Error))
            } else if def_id == WellKnown::Result.def_id() {
                let mut it = args.into_iter();
                let ok = it.next().unwrap_or(Ty::Error);
                let err = it.next().unwrap_or(Ty::Error);
                Ty::result(ok, err)
            } else {
                Ty::Enum { def: def_id, args }
            }
        }
        DefKind::Opaque => {
            check_atomic_argument(def_id, &args, span, bag);
            Ty::Opaque { def: def_id, args }
        }
        DefKind::TypeAlias => {
            if let Some(ta) = ctx.type_aliases.get(&def_id) {
                let mut subst = HashMap::new();
                for (gp, arg) in ta.generics.iter().zip(args) {
                    subst.insert(gp.id, arg);
                }
                if !subst.is_empty() && !ta.target.fits_expansion(Some(&subst), None) {
                    bag.emit(crate::ty::expansion_error(span));
                    return Ty::Error;
                }
                ta.target.substitute(&subst, None)
            } else {
                Ty::Error
            }
        }
        DefKind::Trait => {
            bag.emit(
                Diagnostic::error(format!(
                    "trait `{}` cannot be used directly as a concrete type",
                    info.name
                ))
                .with_code("E0217")
                .with_primary_label(
                    span,
                    format!(
                        "use `any {}` or a generic bound `T: {}`",
                        info.name, info.name
                    ),
                ),
            );
            Ty::Error
        }
        _ => Ty::Error,
    }
}

/// The constructor and the annotation must agree on the one payload
/// supported by the atomic load, store and arithmetic operations.
pub(crate) fn check_atomic_argument(
    def: DefId,
    args: &[Ty],
    span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    if def == WellKnown::Atomic.def_id()
        && let [ty] = args
        && !ty.contains_error()
        && *ty != Ty::int()
    {
        bag.emit(
            Diagnostic::error("`Atomic` only supports `Int`")
                .with_code("E0371")
                .with_primary_label(span, "expected `Atomic<Int>`")
                .with_help("use a Mutex for other shareable payload types"),
        );
        return false;
    }
    true
}

fn collect_type_alias(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ta: &TypeAliasDecl,
    bag: &mut DiagnosticBag,
) {
    ctx.look_from(ta.span, false);
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&ta.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &ta.generics, bag);
    let params = generics.iter().collect();
    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: None,
        in_trait: None,
    };
    let (target, _) = resolve_type_expr(ctx, scope, &ta.target, bag);
    ctx.type_aliases.insert(
        def_id,
        TypeAliasInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: ta.name.name.clone(),
            vis: to_vis(ta.vis),
            generics,
            target,
            span: ta.span,
        },
    );
}

/// Type arguments for a declaration's own generic parameters, e.g. Box<T>.
pub(crate) fn generic_args(generics: &[HirGenericParam]) -> Vec<Ty> {
    generics.iter().map(HirGenericParam::ty).collect()
}

enum PropertyOwner<'src> {
    Struct(&'src StructDecl),
    Class(&'src ClassDecl),
}

/// Resolve fields and accessors in their owner's generic environment.
fn collect_properties<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    owner: PropertyOwner<'src>,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let (kind, name, params, stored, computed) = match owner {
        PropertyOwner::Struct(s) => (
            "struct",
            &s.name.name,
            &s.generics,
            &s.fields,
            &s.computed_props,
        ),
        PropertyOwner::Class(c) => (
            if c.is_actor { "actor" } else { "class" },
            &c.name.name,
            &c.generics,
            &c.fields,
            &c.computed_props,
        ),
    };
    let Some(&def_id) = ctx.modules.get(&mid).and_then(|m| m.types.get(name)) else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, params, bag);
    let type_params = generics.iter().collect();
    let args = generic_args(&generics);
    let self_ty = match owner {
        PropertyOwner::Struct(_) => Ty::Struct { def: def_id, args },
        PropertyOwner::Class(_) => Ty::Class { def: def_id, args },
    };

    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: Some(&self_ty),
        in_trait: None,
    };
    let mut fields = Vec::with_capacity(stored.len());
    let mut seen_names = HashSet::new();
    for (idx, f) in stored.iter().enumerate() {
        if !seen_names.insert(&f.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate field `{}` in {kind} `{name}`",
                    f.name.name
                ))
                .with_code("E0218")
                .with_primary_label(f.name.span, "duplicate field"),
            );
        }
        if f.is_weak {
            match owner {
                PropertyOwner::Struct(_) => bag.emit(
                    Diagnostic::error("`weak` properties are only allowed on `class` declarations")
                        .with_code("E0219")
                        .with_primary_label(f.span, "`weak` is not permitted on a `struct` field"),
                ),
                PropertyOwner::Class(_) if !f.is_var => bag.emit(
                    Diagnostic::error("`weak` properties must be declared with `weak var`")
                        .with_code("E0219")
                        .with_primary_label(
                            f.span,
                            "weak references can become `nil` and require `var`",
                        ),
                ),
                PropertyOwner::Class(_) => {}
            }
        }
        let (ty, _) = resolve_type_expr(ctx, scope, &f.ty, bag);

        if ty.is_noncopyable() {
            let invalid_storage = match owner {
                PropertyOwner::Struct(_) => Some("a struct field"),
                PropertyOwner::Class(_) if f.is_var => Some("a replaceable `var` field"),
                PropertyOwner::Class(_) => None,
            };
            if let Some(reason) = invalid_storage {
                bag.emit(crate::noncopyable::storage_error(ctx, &ty, f.span, reason));
            }
        }
        fields.push(FieldInfo {
            index: idx,
            name: f.name.name.clone(),
            vis: to_vis(f.vis),
            is_var: f.is_var,
            is_weak: f.is_weak,
            ty,
            default_expr: f.default.clone(),
            default_const: None,
            span: f.span,
        });
    }

    let mut computed_props = Vec::with_capacity(computed.len());
    for cp in computed {
        if !seen_names.insert(&cp.name.name) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate property `{}` in {kind} `{name}`",
                    cp.name.name
                ))
                .with_code("E0218")
                .with_primary_label(cp.name.span, "duplicate property"),
            );
        }
        let (ty, _) = resolve_type_expr(ctx, scope, &cp.ty, bag);
        let pdef = ctx.def_gen.next_id();
        ctx.register_def(
            pdef,
            mid,
            pkg_id,
            &cp.name.name,
            to_vis(cp.vis),
            DefKind::ComputedProp,
            cp.span,
        );
        bodies.record(pdef, Some(&cp.body));
        computed_props.push(ComputedPropInfo {
            def_id: pdef,
            owner_def: def_id,
            name: cp.name.name.clone(),
            vis: to_vis(cp.vis),
            ty,
            span: cp.span,
        });
    }

    match owner {
        PropertyOwner::Struct(s) => {
            ctx.structs.insert(
                def_id,
                StructInfo {
                    def_id,
                    module_id: mid,
                    package_id: pkg_id,
                    name: s.name.name.clone(),
                    vis: to_vis(s.vis),
                    generics,
                    fields,
                    computed_props,
                    synthesized_trait_paths: s.synthesized_traits.clone(),
                    synthesized_ops: None,
                    has_explicit_init: false,
                    span: s.span,
                },
            );
        }
        PropertyOwner::Class(c) => {
            ctx.classes.insert(
                def_id,
                ClassInfo {
                    def_id,
                    is_actor: c.is_actor,
                    module_id: mid,
                    package_id: pkg_id,
                    name: c.name.name.clone(),
                    vis: to_vis(c.vis),
                    generics,
                    fields,
                    computed_props,
                    synthesized_trait_paths: c.synthesized_traits.clone(),
                    synthesized_init: None,
                    has_explicit_init: false,
                    span: c.span,
                },
            );
        }
    }
}

fn collect_enum(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    e: &EnumDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&e.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &e.generics, bag);
    let params = generics.iter().collect();
    let self_ty = Ty::Enum {
        def: def_id,
        args: generic_args(&generics),
    };

    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: Some(&self_ty),
        in_trait: None,
    };
    let mut cases = Vec::with_capacity(e.cases.len());
    let mut seen = HashSet::new();
    for (idx, c) in e.cases.iter().enumerate() {
        if !seen.insert(c.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate case `{}` in enum `{}`",
                    c.name.name, e.name.name
                ))
                .with_code("E0221")
                .with_primary_label(c.name.span, "duplicate case"),
            );
        }
        let payload = c
            .payload
            .iter()
            .map(|p| resolve_type_expr(ctx, scope, p, bag).0)
            .collect();
        for ty in &payload {
            if Ty::is_noncopyable(ty) {
                bag.emit(crate::noncopyable::storage_error(
                    ctx,
                    ty,
                    c.span,
                    "an enum payload",
                ));
            }
        }
        let mut keys = HashSet::new();
        let labels = c
            .labels
            .iter()
            .enumerate()
            .map(|(i, label)| {
                let key = label
                    .as_ref()
                    .map_or_else(|| format!("_{i}"), |l| l.name.clone());
                if !keys.insert(key.clone()) {
                    bag.emit(
                        Diagnostic::error(format!("duplicate enum payload key `{key}`"))
                            .with_code("E0221")
                            .with_primary_label(
                                label.as_ref().map_or(c.span, |l| l.span),
                                "each payload needs a distinct key",
                            ),
                    );
                }
                label.as_ref().map(|l| l.name.clone())
            })
            .collect();
        cases.push(EnumCaseInfo {
            labels,
            data_record: None,
            tag: idx as u32,
            name: c.name.name.clone(),
            payload,
            defaults: c
                .defaults
                .iter()
                .map(|d| d.clone().map(|expr| PayloadDefault { expr, value: None }))
                .collect(),
            span: c.span,
        });
    }

    ctx.enums.insert(
        def_id,
        EnumInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: e.name.name.clone(),
            vis: to_vis(e.vis),
            generics,
            cases,
            synthesized_trait_paths: e.synthesized_traits.clone(),
            span: e.span,
        },
    );
}

fn collect_trait_head(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    t: &TraitDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&t.name.name))
    else {
        return;
    };
    let generics = resolve_generic_params(ctx, mid, &t.generics, bag);
    let mut supertraits = Vec::new();
    for sup in &t.supertraits {
        if let Some(sdef) = resolve_trait_path(ctx, mid, &sup.path, bag) {
            supertraits.push(sdef);
        }
    }

    let mut assoc_types = Vec::new();
    let mut seen_assocs = HashSet::new();
    for at in &t.assoc_types {
        if !seen_assocs.insert(at.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate associated type `{}` in trait `{}`",
                    at.name.name, t.name.name
                ))
                .with_code("E0222")
                .with_primary_label(at.name.span, "duplicate associated type"),
            );
            continue;
        }
        let mut bounds = Vec::new();
        for b in &at.bounds {
            if let Some(bdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
                bounds.push(bdef);
            }
        }
        let aid = ctx.def_gen.next_id();
        ctx.register_def(
            aid,
            mid,
            pkg_id,
            &at.name.name,
            to_vis(t.vis),
            DefKind::AssocType,
            at.span,
        );
        assoc_types.push(AssocTypeInfo {
            def_id: aid,
            name: at.name.name.clone(),
            bounds,
            span: at.span,
        });
    }

    ctx.traits.insert(
        def_id,
        TraitInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: t.name.name.clone(),
            vis: to_vis(t.vis),
            generics,
            supertraits,
            assoc_types,
            methods: vec![],
            span: t.span,
        },
    );
}

fn collect_trait_methods<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    t: &'src TraitDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let Some((def_id, generics)) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&t.name.name))
        .and_then(|id| ctx.traits.get(id))
        .map(|info| (info.def_id, info.generics.clone()))
    else {
        return;
    };
    let mut method_ids = Vec::new();
    for m in &t.methods {
        let mdef = collect_func_sig(
            ctx,
            mid,
            pkg_id,
            m,
            if m.body.is_some() {
                FuncKind::TraitDefault
            } else {
                FuncKind::TraitRequirement
            },
            to_vis(t.vis),
            Some(def_id),
            Some(Ty::SelfTy),
            Some(def_id),
            None,
            &generics.iter().collect(),
            bag,
        );
        bodies.record(mdef, m.body.as_ref());
        method_ids.push(mdef);
    }

    if let Some(tinfo) = ctx.traits.get_mut(&def_id) {
        tinfo.methods = method_ids;
    }
}

fn collect_free_func<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &'src FuncDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    if f.name.name == "init" {
        bag.emit(
            Diagnostic::error("`init` declarations are only allowed inside `impl Type` blocks")
                .with_code("E0223")
                .with_primary_label(f.span, "standalone `init` is not permitted"),
        );
        return;
    }
    let fdef = collect_func_sig(
        ctx,
        mid,
        pkg_id,
        f,
        FuncKind::Free,
        to_vis(f.vis),
        None,
        None,
        None,
        None,
        &TypeParams::default(),
        bag,
    );
    bodies.record(fdef, f.body.as_ref());
    let key = ctx.funcs[&fdef].callable_key.clone();
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.funcs.entry(key).or_default().push(fdef);
        m.funcs_by_base
            .entry(f.name.name.clone())
            .or_default()
            .push(fdef);
    }
    if f.is_test {
        collect_test_cases(ctx, mid, pkg_id, f, fdef, bodies, bag);
    }
}

fn collect_test_cases(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
    fdef: DefId,
    bodies: &mut FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) {
    if !f.generics.is_empty() || (f.test_cases.is_empty() && !f.params.is_empty()) {
        bag.emit(
            Diagnostic::error("a test requires concrete arguments for every parameter")
                .with_code("E0238")
                .with_primary_label(
                    f.name.span,
                    "use a nongeneric signature and supply `@Test(arguments: [...])`",
                ),
        );
        return;
    }
    let returns_result = match &ctx.funcs[&fdef].ret_ty {
        Ty::Void | Ty::Error => false,
        Ty::Result { ok, .. } if matches!(**ok, Ty::Void | Ty::Error) => true,
        _ => {
            bag.emit(
                Diagnostic::error("a test returns nothing or `Result<Void, E>`")
                    .with_code("E0238")
                    .with_primary_label(
                        f.ret_ty.as_ref().map_or(f.name.span, |ty| ty.span),
                        "nothing would read this value",
                    ),
            );
            return;
        }
    };
    // The harness calls a test directly if it has no arguments and no result.
    let only = ast::TestCase {
        name: f.name.name.clone(),
        arguments: Vec::new(),
        span: f.name.span,
    };
    let cases = if returns_result && f.test_cases.is_empty() {
        std::slice::from_ref(&only)
    } else {
        &f.test_cases
    };
    for (index, case) in cases.iter().enumerate() {
        let is_row = !f.test_cases.is_empty();
        if case.arguments.len() != f.params.len() || (is_row && f.params.is_empty()) {
            bag.emit(
                Diagnostic::error(format!(
                    "test case {index} supplies {} arguments for {} parameters",
                    case.arguments.len(),
                    f.params.len(),
                ))
                .with_code("E0238")
                .with_primary_label(case.span, "supply one value per parameter")
                .with_secondary_label(f.name.span, "test declared here"),
            );
            continue;
        }
        // Each row is a real zero-argument test calling the checked body.
        // Normal call checking supplies contextual types, labels, ownership
        // checks and diagnostics using the original argument spans.
        let id = ast::NodeId::DUMMY;
        let span = case.span;
        let callee = Expr {
            id,
            span,
            kind: ast::ExprKind::Ident(ast::Ident::new(&f.name.name, span)),
        };
        let args = f
            .params
            .iter()
            .zip(&case.arguments)
            .map(|(param, expr)| ast::CallArg {
                label: param
                    .external_label()
                    .map(|label| ast::Ident::new(label, expr.span)),
                value: expr.clone(),
                move_span: None,
                is_trailing_closure: false,
                span: expr.span,
            })
            .collect();
        let expr = Expr {
            id,
            span,
            kind: ast::ExprKind::Call {
                callee: Box::new(callee),
                type_args: Vec::new(),
                args,
            },
        };
        let expr = if returns_result {
            let kind = ast::ExprKind::Expect {
                expr: Box::new(expr),
                source_text: case.name.clone(),
                is_test_call: true,
            };
            Expr { id, span, kind }
        } else {
            expr
        };
        let stmt = ast::Stmt {
            id,
            span,
            kind: ast::StmtKind::Expr {
                expr,
                has_semi: true,
            },
        };
        let wrapper = FuncDecl {
            id,
            span,
            doc: None,
            is_test: true,
            test_attr_span: f.test_attr_span,
            test_cases: Vec::new(),
            vis: ast::Visibility::Private,
            is_static: false,
            name: ast::Ident::new(&case.name, span),
            generics: Vec::new(),
            params: Vec::new(),
            ret_ty: None,
            where_clause: None,
            body: Some(Block {
                id,
                span,
                stmts: vec![stmt],
            }),
        };
        let def = collect_func_sig(
            ctx,
            mid,
            pkg_id,
            &wrapper,
            FuncKind::Free,
            Vis::Private,
            None,
            None,
            None,
            None,
            &TypeParams::default(),
            bag,
        );
        if let Some(body) = wrapper.body {
            bodies.blocks.insert(def, Cow::Owned(body));
        }
        if let Some(scope) = ctx.modules.get_mut(&mid) {
            scope.test_cases.push(def);
        }
    }
}

fn collect_module_let(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ml: &ModuleLetDecl,
    bag: &mut DiagnosticBag,
) {
    let def_id = ctx.def_gen.next_id();
    ctx.register_def(
        def_id,
        mid,
        pkg_id,
        &ml.name.name,
        to_vis(ml.vis),
        DefKind::ModuleLet,
        ml.span,
    );
    record_binding(ctx, def_id, (mid, pkg_id), ml, None, bag);
    ctx.show_tests();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        if let Some(&prev) = m.values.get(&ml.name.name) {
            let prev_span = ctx.defs[&prev].span;
            bag.emit(
                Diagnostic::error(format!("duplicate module binding `{}`", ml.name.name))
                    .with_code("E0224")
                    .with_primary_label(ml.name.span, "redeclared here")
                    .with_secondary_label(prev_span, "first declared here"),
            );
        } else {
            m.values.insert(ml.name.name.clone(), def_id);
        }
    }
}

/// A constant of a type. Its written type can name the parameters of the
/// `impl`, and `scope` has them.
fn collect_static_let(
    ctx: &mut SemaContext,
    pkg_id: PackageId,
    binding: &ModuleLetDecl,
    owner: ConstantOwner,
    scope: TypeScope<'_>,
    bag: &mut DiagnosticBag,
) {
    let def_id = ctx.def_gen.next_id();
    ctx.register_def(
        def_id,
        scope.module,
        pkg_id,
        &binding.name.name,
        to_vis(binding.vis),
        DefKind::ModuleLet,
        binding.span,
    );
    record_binding(
        ctx,
        def_id,
        (scope.module, pkg_id),
        binding,
        Some((owner, scope)),
        bag,
    );
    ctx.static_lets
        .entry(owner.nominal)
        .or_default()
        .push(def_id);
}

fn record_binding(
    ctx: &mut SemaContext,
    def_id: DefId,
    (module_id, package_id): (ModuleId, PackageId),
    binding: &ModuleLetDecl,
    owner: Option<(ConstantOwner, TypeScope<'_>)>,
    bag: &mut DiagnosticBag,
) {
    let params = TypeParams::default();
    let scope = owner.map_or(
        TypeScope {
            module: module_id,
            params: &params,
            self_ty: None,
            in_trait: None,
        },
        |(_, scope)| scope,
    );
    let annotated_ty = binding
        .ty
        .as_ref()
        .map(|te| resolve_type_expr(ctx, scope, te, bag).0);
    ctx.module_lets.insert(
        def_id,
        ModuleLetInfo {
            def_id,
            module_id,
            package_id,
            name: binding.name.name.clone(),
            vis: to_vis(binding.vis),
            owner: owner.map(|(owner, _)| owner),
            is_var: binding.is_var,
            annotated_ty: annotated_ty.clone(),
            ty: annotated_ty.unwrap_or(Ty::Error),
            ast_init: binding.init.clone(),
            const_val: None,
            const_error: None,
            span: binding.span,
        },
    );
}

/// These types are seeded in the prelude for name lookup. Only their canonical
/// standard-library source owns inherent APIs.
fn owns_seeded_type(ctx: &SemaContext, module: ModuleId, nominal: DefId) -> bool {
    let owner = match WellKnown::from_def_id(nominal) {
        Some(WellKnown::Socket | WellKnown::Listener | WellKnown::File | WellKnown::Reader) => {
            ModuleId::STD_IO
        }
        Some(WellKnown::JsonError) => ModuleId::STD_JSON,
        Some(WellKnown::TimeoutError) => ModuleId::STD_TASKS,
        _ => return false,
    };
    let module = ctx.modules.get(&module);
    module.is_some_and(|m| m.trusted_toolchain.as_slice() == [owner])
}

fn collect_impl<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    imp: &'src ImplDecl,
    bodies: &mut FunctionBodies<'src>,
    bag: &mut DiagnosticBag,
) {
    let generics = resolve_generic_params(ctx, mid, &imp.generics, bag);
    let params = generics.iter().collect();

    let trait_def = imp
        .trait_ref
        .as_ref()
        .and_then(|tr| resolve_trait_path(ctx, mid, &tr.path, bag));
    let scope = TypeScope {
        module: mid,
        params: &params,
        self_ty: None,
        in_trait: None,
    };
    let (target_ty, _) = resolve_type_expr(ctx, scope, &imp.target_ty, bag);
    let target_nominal = target_ty.nominal_def();
    let scope = TypeScope {
        self_ty: Some(&target_ty),
        in_trait: trait_def,
        ..scope
    };
    let where_predicates = resolve_where_clause(ctx, scope, imp.where_clause.as_ref(), bag);

    // Enforce inherent `impl Type` ownership rule (`guide/src/structs-and-classes.md`, `guide/src/traits-and-generics.md`):
    // ONLY the defining module of the underlying nominal type (resolving through typealias!)
    // may write an inherent `impl Type`.
    if trait_def.is_none()
        && let Some(nom_def) = target_nominal
        && let Some(owner_mod) = ctx.def_module(nom_def)
        && owner_mod != mid
        && !owns_seeded_type(ctx, mid, nom_def)
    {
        bag.emit(
            Diagnostic::error(format!(
                "inherent `impl {}` is only allowed in its defining module `{}`",
                ctx.def_name(nom_def),
                ctx.modules
                    .get(&owner_mod)
                    .map(|m| m.name.as_str())
                    .unwrap_or("<external>")
            ))
            .with_code("E0225")
            .with_primary_label(
                imp.target_ty.span,
                "cannot define inherent `impl` for a type from another module",
            )
            .with_help("define a free function or implement a local trait instead"),
        );
    }

    if trait_def == Some(WellKnown::Drop.def_id())
        && let Some(nominal) = target_nominal
    {
        ctx.check_test_impl(nominal, imp.span, "a `Drop` implementation", bag);
    }

    let impl_def = ctx.def_gen.next_id();
    let mut methods = Vec::new();
    let mut inits = Vec::new();

    for item in &imp.items {
        match item {
            ImplItem::Init(init) => {
                if trait_def.is_some() {
                    bag.emit(
                        Diagnostic::error(
                            "`init` is not allowed inside a trait conformance `impl`",
                        )
                        .with_code("E0226")
                        .with_primary_label(
                            init.span,
                            "move `init` into an inherent `impl Type` block",
                        ),
                    );
                    continue;
                }
                let idef = collect_init_sig(
                    ctx,
                    mid,
                    pkg_id,
                    init,
                    target_nominal,
                    &target_ty,
                    impl_def,
                    &params,
                    bag,
                );
                bodies.record(idef, Some(&init.body));
                inits.push(idef);
                if let Some(nom) = target_nominal {
                    ctx.check_test_impl(nom, init.span, "an initializer", bag);
                    ctx.explicit_inits.entry(nom).or_default().push(idef);
                    if let Some(s) = ctx.structs.get_mut(&nom) {
                        s.has_explicit_init = true;
                    }
                    if let Some(c) = ctx.classes.get_mut(&nom) {
                        c.has_explicit_init = true;
                    }
                }
            }
            ImplItem::Method(m) => {
                let kind = if trait_def.is_some() {
                    FuncKind::TraitImplMethod
                } else if m.is_static {
                    FuncKind::StaticMethod
                } else {
                    FuncKind::InherentMethod
                };
                let vis = if let Some(td) = trait_def {
                    ctx.defs.get(&td).map(|d| d.vis).unwrap_or(Vis::Private)
                } else {
                    to_vis(m.vis)
                };
                let mdef = collect_func_sig(
                    ctx,
                    mid,
                    pkg_id,
                    m,
                    kind,
                    vis,
                    target_nominal,
                    Some(target_ty.clone()),
                    trait_def,
                    Some(impl_def),
                    &params,
                    bag,
                );
                bodies.record(mdef, m.body.as_ref());
                methods.push(mdef);
                if trait_def.is_none()
                    && let Some(nom) = target_nominal
                {
                    ctx.inherent_methods.entry(nom).or_default().push(mdef);
                }
            }
            ImplItem::Constant(binding) => {
                // The parser reported one in a trait conformance, and a
                // foreign or unknown type has an error above.
                if trait_def.is_some() || imp.trait_ref.is_some() || target_ty.is_error() {
                    continue;
                }
                let Some(nominal) = target_nominal else {
                    bag.emit(
                        Diagnostic::error(format!(
                            "`static let {}` needs a struct, class, actor or enum of this module",
                            binding.name.name
                        ))
                        .with_code("E0225")
                        .with_primary_label(imp.target_ty.span, "this type has no constants")
                        .with_help("declare the constant with a module-level `let`"),
                    );
                    continue;
                };
                {
                    let owner = ConstantOwner {
                        nominal,
                        impl_id: impl_def,
                    };
                    let scope = TypeScope {
                        module: mid,
                        params: &params,
                        self_ty: Some(&target_ty),
                        in_trait: None,
                    };
                    collect_static_let(ctx, pkg_id, binding, owner, scope, bag);
                }
            }
        }
    }

    ctx.impls.insert(
        impl_def,
        ImplInfo {
            def_id: impl_def,
            module_id: mid,
            package_id: pkg_id,
            generics,
            trait_def,
            target_ty,
            target_nominal,
            where_predicates,
            methods,
            inits,
            is_synthesized: false,
            span: imp.span,
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn collect_func_sig(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
    kind: FuncKind,
    vis: Vis,
    owner_def: Option<DefId>,
    owner_ty: Option<Ty>,
    trait_def: Option<DefId>,
    impl_id: Option<DefId>,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let def_id = ctx.def_gen.next_id();
    let dkind = match kind {
        FuncKind::Free => DefKind::FreeFunc,
        FuncKind::InherentMethod => DefKind::InherentMethod,
        FuncKind::StaticMethod => DefKind::StaticMethod,
        FuncKind::Init => DefKind::Init,
        FuncKind::TraitRequirement | FuncKind::TraitDefault => DefKind::TraitMethod,
        FuncKind::TraitImplMethod | FuncKind::SynthesizedTraitMethod => DefKind::TraitImplMethod,
        FuncKind::SynthesizedInit => DefKind::SynthesizedInit,
        FuncKind::SynthesizedCopy => DefKind::SynthesizedCopy,
    };
    ctx.register_def(def_id, mid, pkg_id, &f.name.name, vis, dkind, f.span);

    let generics = resolve_generic_params(ctx, mid, &f.generics, bag);
    let mut type_params = outer.clone();
    type_params.extend(&generics);
    let scope = TypeScope {
        module: mid,
        params: &type_params,
        self_ty: owner_ty.as_ref(),
        in_trait: trait_def,
    };
    let params = collect_params(ctx, scope, &f.params, bag);
    let (ret_ty, ret_sending) = match &f.ret_ty {
        Some(rt) => resolve_type_expr(ctx, scope, rt, bag),
        None => (Ty::Void, false),
    };
    let where_predicates = resolve_where_clause(ctx, scope, f.where_clause.as_ref(), bag);

    ctx.funcs.insert(
        def_id,
        FuncSig {
            vis,
            is_test: f.is_test,
            is_static: f.is_static,
            owner_def,
            owner_ty,
            trait_def,
            impl_id,
            generics,
            where_predicates,
            ret_sending,
            has_body: f.body.is_some(),
            ..FuncSig::new(
                def_id,
                (mid, pkg_id),
                kind,
                &f.name.name,
                params,
                ret_ty,
                f.span,
            )
        },
    );

    def_id
}

#[allow(clippy::too_many_arguments)]
fn collect_init_sig(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    init: &InitDecl,
    owner_def: Option<DefId>,
    owner_ty: &Ty,
    impl_id: DefId,
    outer: &TypeParams,
    bag: &mut DiagnosticBag,
) -> DefId {
    let def_id = ctx.def_gen.next_id();
    let vis = to_vis(init.vis);
    ctx.register_def(def_id, mid, pkg_id, "init", vis, DefKind::Init, init.span);
    let scope = TypeScope {
        module: mid,
        params: outer,
        self_ty: Some(owner_ty),
        in_trait: None,
    };
    let params = collect_params(ctx, scope, &init.params, bag);
    let where_predicates = resolve_where_clause(ctx, scope, init.where_clause.as_ref(), bag);
    let ret_ty = owner_ty.clone();
    ctx.funcs.insert(
        def_id,
        FuncSig {
            vis,
            is_static: true,
            owner_def,
            owner_ty: Some(owner_ty.clone()),
            impl_id: Some(impl_id),
            where_predicates,
            has_body: true,
            ..FuncSig::new(
                def_id,
                (mid, pkg_id),
                FuncKind::Init,
                "init",
                params,
                ret_ty,
                init.span,
            )
        },
    );
    def_id
}

fn collect_params(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    params: &[Param],
    bag: &mut DiagnosticBag,
) -> Vec<ParamSig> {
    let mut out = Vec::with_capacity(params.len());
    let mut seen_names = HashSet::new();
    for (idx, p) in params.iter().enumerate() {
        if !seen_names.insert(p.int_name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!("duplicate parameter name `{}`", p.int_name.name))
                    .with_code("E0227")
                    .with_primary_label(p.int_name.span, "duplicate parameter"),
            );
        }
        if p.is_variadic && idx + 1 != params.len() {
            bag.emit(
                Diagnostic::error("variadic parameter must be the final parameter")
                    .with_code("E0228")
                    .with_primary_label(p.span, "variadic parameter only permitted at end of list"),
            );
        }
        let (mut ty, is_sending) = resolve_type_expr(ctx, scope, &p.ty, bag);
        if p.is_variadic {
            ty = Ty::array(ty);
        }
        let label = p.external_label().map(ToString::to_string);
        out.push(ParamSig {
            is_sending,
            is_variadic: p.is_variadic,
            default_expr: p.default.clone(),
            ..ParamSig::new(label, p.int_name.name.clone(), ty, p.span)
        });
    }
    out
}

/// Resolves and validates a trailing `where` clause (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`).
/// Rejects direct bounds (`where T: Scored`) and direct parameter equalities (`where T == U`).
pub(crate) fn resolve_where_clause(
    ctx: &mut SemaContext,
    scope: TypeScope<'_>,
    clause: Option<&WhereClause>,
    bag: &mut DiagnosticBag,
) -> Vec<HirWherePredicate> {
    let Some(clause) = clause else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pred in &clause.predicates {
        match pred {
            WherePredicate::Bound { ty, bounds, span } => {
                let (resolved_ty, _) = resolve_type_expr(ctx, scope, ty, bag);
                if !resolved_ty.is_error() && !resolved_ty.mentions_assoc_proj() {
                    bag.emit(
                        Diagnostic::error(format!(
                            "direct bound on `{}` must be written inline on the generic parameter, not in a `where` clause",
                            ctx.display_ty(&resolved_ty)
                        ))
                        .with_code("E0242")
                        .with_primary_label(*span, "direct bounds belong inline, e.g. `<T: Scored>`"),
                    );
                }
                for b in bounds {
                    if let Some(tdef) = resolve_trait_path(ctx, scope.module, &b.path, bag) {
                        out.push(HirWherePredicate::Bound {
                            ty: resolved_ty.clone(),
                            trait_def: tdef,
                        });
                    }
                }
            }
            WherePredicate::Equal { lhs, rhs, span } => {
                let (l_ty, _) = resolve_type_expr(ctx, scope, lhs, bag);
                let (r_ty, _) = resolve_type_expr(ctx, scope, rhs, bag);
                if !l_ty.is_error()
                    && !r_ty.is_error()
                    && !l_ty.mentions_assoc_proj()
                    && !r_ty.mentions_assoc_proj()
                {
                    bag.emit(
                        Diagnostic::error(
                            "`where` equality constraints must involve an associated type",
                        )
                        .with_code("E0243")
                        .with_primary_label(
                            *span,
                            "reuse one generic parameter instead of `where T == U`",
                        ),
                    );
                }
                out.push(HirWherePredicate::Equal {
                    lhs: l_ty,
                    rhs: r_ty,
                });
            }
        }
    }
    out
}

/// Validates that every `weak var` class property holds an optional `class` reference (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`).
fn validate_weak_fields(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    for cinfo in ctx.classes.values() {
        for f in &cinfo.fields {
            if !f.is_weak {
                continue;
            }
            match &f.ty {
                Ty::Optional(inner)
                    if !cinfo.is_actor
                        && matches!(inner.as_ref(), Ty::Class { .. })
                        && !ctx.is_actor(inner) => {}
                Ty::Error => {}
                other => {
                    bag.emit(
                        Diagnostic::error(format!(
                            "`weak var {}` must have an optional class type, found `{}`",
                            f.name,
                            ctx.display_ty(other)
                        ))
                        .with_code("E0219")
                        .with_primary_label(
                            f.span,
                            "weak properties are only allowed for optional class references (e.g. `Node?`)",
                        ),
                    );
                }
            }
        }
    }
}

/// Computes synthesized memberwise `init` and `copy` for structs (and module-private
/// memberwise `init` for classes) following `guide/src/structs-and-classes.md`.
fn synthesize_memberwise_ops(ctx: &mut SemaContext) {
    let struct_ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    for sid in struct_ids {
        let s = ctx.structs[&sid].clone();
        if s.has_explicit_init
            || s.fields.iter().any(|f| {
                f.ty.is_noncopyable() || crate::noncopyable::noncopyable_payload(&f.ty).is_some()
            })
        {
            continue;
        }
        // Public iff:
        // 1. struct is `pub`
        // 2. every private stored field has a declaration default
        // 3. no explicit `init`
        let all_private_have_defaults = s
            .fields
            .iter()
            .filter(|f| !f.vis.is_pub())
            .all(|f| f.default_expr.is_some());
        let syn_vis = if s.vis.is_pub() && all_private_have_defaults {
            Vis::Pub
        } else {
            Vis::Private
        };
        let public_field_indices: Vec<usize> = s
            .fields
            .iter()
            .filter(|f| f.vis.is_pub())
            .map(|f| f.index)
            .collect();

        let owner = Synthesized {
            def: sid,
            ty: Ty::Struct {
                def: sid,
                args: generic_args(&s.generics),
            },
            scope: (s.module_id, s.package_id),
            fields: &s.fields,
            vis: syn_vis,
            span: s.span,
        };
        let init_def = owner.register(ctx, DefKind::SynthesizedInit);
        let copy_def = owner.register(ctx, DefKind::SynthesizedCopy);

        if let Some(st) = ctx.structs.get_mut(&sid) {
            st.synthesized_ops = Some(SynthesizedStructOps {
                init_def,
                copy_def,
                vis: syn_vis,
                public_field_indices,
            });
        }
    }

    // Classes get a module-private synthesized memberwise `init` (if no explicit `init`) and NO `copy`.
    let class_ids: Vec<DefId> = ctx.classes.keys().copied().collect();
    for cid in class_ids {
        let c = ctx.classes[&cid].clone();
        if c.has_explicit_init {
            continue;
        }
        let owner = Synthesized {
            def: cid,
            ty: Ty::Class {
                def: cid,
                args: generic_args(&c.generics),
            },
            scope: (c.module_id, c.package_id),
            fields: &c.fields,
            vis: Vis::Private,
            span: c.span,
        };
        let init_def = owner.register(ctx, DefKind::SynthesizedInit);
        if let Some(cl) = ctx.classes.get_mut(&cid) {
            cl.synthesized_init = Some(init_def);
        }
    }
}

/// A type whose memberwise operations have one parameter per stored field.
struct Synthesized<'a> {
    def: DefId,
    ty: Ty,
    scope: (ModuleId, PackageId),
    fields: &'a [FieldInfo],
    vis: Vis,
    span: Span,
}

impl Synthesized<'_> {
    /// Add `init` or `copy`. A parameter of `copy` can always be omitted, so
    /// it has a placeholder default.
    fn register(&self, ctx: &mut SemaContext, operation: DefKind) -> DefId {
        let is_init = operation == DefKind::SynthesizedInit;
        let (name, kind) = if is_init {
            ("init", FuncKind::SynthesizedInit)
        } else {
            ("copy", FuncKind::SynthesizedCopy)
        };
        let id = ctx.def_gen.next_id();
        let (module, package) = self.scope;
        ctx.register_def(id, module, package, name, self.vis, operation, self.span);
        let params = self
            .fields
            .iter()
            .map(|f| ParamSig {
                default_expr: f.default_expr.clone().filter(|_| is_init),
                default_const: (!is_init).then_some(ConstValue::Void),
                ..ParamSig::new(Some(f.name.clone()), f.name.clone(), f.ty.clone(), f.span)
            })
            .collect();
        let ret_ty = self.ty.clone();
        ctx.funcs.insert(
            id,
            FuncSig {
                vis: self.vis,
                is_static: is_init,
                owner_def: Some(self.def),
                owner_ty: Some(self.ty.clone()),
                ..FuncSig::new(id, self.scope, kind, name, params, ret_ty, self.span)
            },
        );
        id
    }
}

/// Checks that public signatures do not expose module-private nominal types (`guide/src/modules-and-workspaces.md#directory-as-module-and-pub-visibility`).
fn check_visibility_leaks(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    // Public functions & methods
    for f in ctx.funcs.values() {
        if f.def_id.raw() < WellKnown::FIRST_USER_DEF
            || !f.vis.is_pub()
            || f.kind == FuncKind::SynthesizedInit
            || f.kind == FuncKind::SynthesizedCopy
        {
            continue;
        }
        // Only check user-declared public methods/functions
        if matches!(
            f.kind,
            FuncKind::Free | FuncKind::InherentMethod | FuncKind::StaticMethod | FuncKind::Init
        ) {
            // If method on a private type, skip (the type itself isn't exported)
            if let Some(odef) = f.owner_def
                && !ctx.defs[&odef].vis.is_pub()
            {
                continue;
            }
            for p in &f.params {
                check_ty_not_private(ctx, &p.ty, f.module_id, p.span, &f.name, bag);
            }
            check_ty_not_private(ctx, &f.ret_ty, f.module_id, f.span, &f.name, bag);
        }
    }

    // Public struct/class fields & public enum payloads
    for s in ctx.structs.values() {
        if !s.vis.is_pub() {
            continue;
        }
        for field in &s.fields {
            if field.vis.is_pub() {
                check_ty_not_private(ctx, &field.ty, s.module_id, field.span, &field.name, bag);
            }
        }
    }
    for e in ctx.enums.values() {
        if e.def_id.raw() < WellKnown::FIRST_USER_DEF || !e.vis.is_pub() {
            continue;
        }
        for c in &e.cases {
            for p in &c.payload {
                check_ty_not_private(ctx, p, e.module_id, c.span, &c.name, bag);
            }
        }
    }
}

fn check_ty_not_private(
    ctx: &SemaContext,
    ty: &Ty,
    decl_mod: ModuleId,
    span: Span,
    decl_name: &str,
    bag: &mut DiagnosticBag,
) {
    match ty {
        Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Enum { def, args } => {
            if let Some(info) = ctx.defs.get(def)
                && info.module_id == decl_mod
                && !info.vis.is_pub()
            {
                bag.emit(
                    Diagnostic::error(format!(
                        "public declaration `{decl_name}` exposes private type `{}`",
                        info.name
                    ))
                    .with_code("E0229")
                    .with_primary_label(span, format!("exposes private type `{}`", info.name))
                    .with_secondary_label(info.span, "declared private here"),
                );
            }
            for a in args {
                check_ty_not_private(ctx, a, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Opaque { args, .. } => {
            for a in args {
                check_ty_not_private(ctx, a, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Array(inner) | Ty::Set(inner) | Ty::Optional(inner) => {
            check_ty_not_private(ctx, inner, decl_mod, span, decl_name, bag);
        }
        Ty::Dict(k, v) => {
            check_ty_not_private(ctx, k, decl_mod, span, decl_name, bag);
            check_ty_not_private(ctx, v, decl_mod, span, decl_name, bag);
        }
        Ty::Result { ok, err } => {
            check_ty_not_private(ctx, ok, decl_mod, span, decl_name, bag);
            check_ty_not_private(ctx, err, decl_mod, span, decl_name, bag);
        }
        Ty::Tuple(fields) => {
            for f in fields {
                check_ty_not_private(ctx, &f.ty, decl_mod, span, decl_name, bag);
            }
        }
        Ty::Fn { params, ret, .. } => {
            for p in params {
                check_ty_not_private(ctx, p, decl_mod, span, decl_name, bag);
            }
            check_ty_not_private(ctx, ret, decl_mod, span, decl_name, bag);
        }
        Ty::Existential { traits, .. } => {
            for t in traits {
                if let Some(info) = ctx.defs.get(t)
                    && info.module_id == decl_mod
                    && !info.vis.is_pub()
                {
                    bag.emit(
                        Diagnostic::error(format!(
                            "public declaration `{decl_name}` exposes private trait `{}`",
                            info.name
                        ))
                        .with_code("E0229")
                        .with_primary_label(span, format!("exposes private trait `{}`", info.name)),
                    );
                }
            }
        }
        _ => {}
    }
}

/// A closure can promise only that several tasks may call it.
fn resolve_function_bounds(
    ctx: &mut SemaContext,
    mid: ModuleId,
    bounds: &[ast::TraitBound],
    bag: &mut DiagnosticBag,
) -> bool {
    let mut is_send = false;
    for bound in bounds {
        match resolve_trait_path(ctx, mid, &bound.path, bag) {
            Some(def) if def == WellKnown::Send.def_id() => is_send = true,
            Some(def) => bag.emit(
                Diagnostic::error(format!(
                    "a function type cannot conform to `{}`",
                    ctx.def_name(def)
                ))
                .with_code("E0368")
                .with_primary_label(bound.span, "only `Send` can follow a function type")
                .with_help("use `any` with a trait whose method does this work"),
            ),
            None => {}
        }
    }
    is_send
}

/// Remaps synthetic or source `DefId`s inside an `ExternalModuleSummary` type
/// to the newly allocated `DefId`s in `def_remap` so methods on returned opaque
/// Rust handles resolve identically.
fn external_params(
    params: &[crate::module_loader::ExternalParamSummary],
    def_remap: &HashMap<DefId, DefId>,
) -> Vec<ParamSig> {
    params
        .iter()
        .map(|p| ParamSig {
            is_sending: p.is_sending,
            ..ParamSig::new(
                p.external_label.clone(),
                p.internal_name.clone(),
                remap_external_ty(&p.ty, def_remap),
                Span::DUMMY,
            )
        })
        .collect()
}

fn remap_external_ty(ty: &Ty, def_remap: &HashMap<DefId, DefId>) -> Ty {
    if def_remap.is_empty() {
        return ty.clone();
    }
    match ty {
        Ty::Opaque { def, args } => Ty::Opaque {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Struct { def, args } => Ty::Struct {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Class { def, args } => Ty::Class {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Enum { def, args } => Ty::Enum {
            def: def_remap.get(def).copied().unwrap_or(*def),
            args: args
                .iter()
                .map(|a| remap_external_ty(a, def_remap))
                .collect(),
        },
        Ty::Array(inner) => Ty::Array(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Dict(k, v) => Ty::Dict(
            Box::new(remap_external_ty(k, def_remap)),
            Box::new(remap_external_ty(v, def_remap)),
        ),
        Ty::Set(inner) => Ty::Set(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Optional(inner) => Ty::Optional(Box::new(remap_external_ty(inner, def_remap))),
        Ty::Result { ok, err } => Ty::Result {
            ok: Box::new(remap_external_ty(ok, def_remap)),
            err: Box::new(remap_external_ty(err, def_remap)),
        },
        Ty::Tuple(fields) => Ty::Tuple(
            fields
                .iter()
                .map(|f| TupleFieldTy {
                    label: f.label.clone(),
                    ty: remap_external_ty(&f.ty, def_remap),
                })
                .collect(),
        ),
        Ty::AssocProj {
            base,
            trait_def,
            assoc_name,
        } => Ty::AssocProj {
            base: Box::new(remap_external_ty(base, def_remap)),
            trait_def: def_remap.get(trait_def).copied().unwrap_or(*trait_def),
            assoc_name: assoc_name.clone(),
        },
        Ty::Fn {
            params,
            ret,
            param_sending,
            ret_sending,
            is_send,
        } => Ty::Fn {
            params: params
                .iter()
                .map(|p| remap_external_ty(p, def_remap))
                .collect(),
            ret: Box::new(remap_external_ty(ret, def_remap)),
            param_sending: param_sending.clone(),
            ret_sending: *ret_sending,
            is_send: *is_send,
        },
        Ty::Existential { traits, is_send } => Ty::Existential {
            traits: traits
                .iter()
                .map(|t| def_remap.get(t).copied().unwrap_or(*t))
                .collect(),
            is_send: *is_send,
        },
        other => other.clone(),
    }
}
