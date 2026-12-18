//! Declaration collection, built-in/prelude seeding, type expression resolution,
//! visibility checks, and struct memberwise `init`/`copy` synthesis (`guide/src/functions-and-closures.md`,
//! `guide/src/stdlib/prelude.md`, `guide/src/structs-and-classes.md`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{
    self, Block, ClassDecl, DeclKind, EnumDecl, Expr, FuncDecl, GenericParam, ImplDecl, ImplItem,
    InitDecl, ModuleLetDecl, Param, Path, StructDecl, TraitDecl, TypeAliasDecl, TypeExpr, TypeKind,
    WhereClause, WherePredicate,
};

use crate::hir::{
    ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason, FuncKind,
    HirConformance, HirGenericParam, HirWherePredicate, MaxInvocations, ParamSummary, SemaMetrics,
    SynthesizedStructOps, TypeFacts, Vis,
};
use crate::ids::{
    CallableKey, ConformanceId, DefId, DefIdGen, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::module_loader::{ExternalModuleSummary, ExternalUnselectedHint, LoadedPackage};
use crate::ty::{IntKind, TupleFieldTy, Ty};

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

/// Collected function/method/init signature and optional AST body.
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
    pub has_body: bool,
    pub ast_body: Option<Block>,
    pub is_external_ffi: bool,
    pub ffi_c_symbol: Option<String>,
    pub ffi_is_blocking: bool,
    pub span: Span,
}

impl FuncSig {
    /// Returns all callable label sequences this signature accepts when omitting
    /// parameters that have default values (`guide/src/functions-and-closures.md#multiple-trailing-closures`).
    pub fn callable_label_sequences(&self) -> Vec<Vec<Option<String>>> {
        let mut results = vec![Vec::new()];
        for p in &self.params {
            let mut next = Vec::new();
            for seq in &results {
                if p.default_expr.is_some() || p.default_const.is_some() {
                    // Omitted
                    next.push(seq.clone());
                }
                let mut with_p = seq.clone();
                with_p.push(p.ext_label.clone());
                next.push(with_p);
            }
            results = next;
        }
        results.sort();
        results.dedup();
        results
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
    pub ast_body: Block,
    pub span: Span,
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

/// Collected `class` metadata.
#[derive(Debug, Clone)]
pub struct ClassInfo {
    pub def_id: DefId,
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

/// Collected `enum` variant metadata.
#[derive(Debug, Clone)]
pub struct EnumCaseInfo {
    pub tag: u32,
    pub name: String,
    pub payload: Vec<Ty>,
    pub span: Span,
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
    pub cases: Vec<EnumCaseInfo>,
    pub synthesized_trait_paths: Vec<Path>,
    pub span: Span,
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
    pub is_var: bool,
    pub annotated_ty: Option<Ty>,
    pub ty: Ty,
    pub ast_init: Expr,
    pub const_val: Option<ConstValue>,
    pub span: Span,
}

/// Per-module symbol tables.
#[derive(Debug, Clone, Default)]
pub struct ModuleScope {
    pub id: ModuleId,
    pub package_id: PackageId,
    pub name: String,
    pub imports: Vec<ModuleId>,
    pub imported_names: HashMap<String, ModuleId>,
    /// Type/trait/alias definitions in this module by simple name.
    pub types: HashMap<String, DefId>,
    /// Module-level `let` bindings by name.
    pub values: HashMap<String, DefId>,
    /// Free functions in this module grouped by canonical `(base_name, labels)`.
    pub funcs: HashMap<CallableKey, Vec<DefId>>,
    /// Free functions indexed by base name for diagnostics & suggestions.
    pub funcs_by_base: HashMap<String, Vec<DefId>>,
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
    pub next_conformance: u32,

    pub defs: HashMap<DefId, DefInfo>,
    pub modules: BTreeMap<ModuleId, ModuleScope>,
    pub module_by_name: HashMap<String, ModuleId>,

    pub structs: HashMap<DefId, StructInfo>,
    pub classes: HashMap<DefId, ClassInfo>,
    pub enums: HashMap<DefId, EnumInfo>,
    pub opaques: HashMap<DefId, OpaqueInfo>,
    pub traits: HashMap<DefId, TraitInfo>,
    pub type_aliases: HashMap<DefId, TypeAliasInfo>,
    pub funcs: HashMap<DefId, FuncSig>,
    pub impls: Vec<ImplInfo>,
    pub module_lets: HashMap<DefId, ModuleLetInfo>,

    /// Inherent methods indexed by nominal owner [`DefId`].
    pub inherent_methods: HashMap<DefId, Vec<DefId>>,
    /// Explicit initializers indexed by nominal owner [`DefId`].
    pub explicit_inits: HashMap<DefId, Vec<DefId>>,
    /// Built-in methods on primitive/container types (`"String"`, `"Array"`, `"Dict"`, `"Set"`, `"Int"`, `"Result"`, `"Optional"`).
    pub builtin_methods: HashMap<&'static str, Vec<DefId>>,

    /// Resolved trait conformances (populated by `traits.rs` & `derive.rs`).
    pub conformances: Vec<HirConformance>,
    /// Derived sharing & cycle facts keyed by nominal [`DefId`].
    pub type_facts: HashMap<DefId, TypeFacts>,
    /// Inferred per-parameter callback summaries keyed by function/method [`DefId`].
    pub callback_summaries: HashMap<DefId, Vec<ParamSummary>>,
    /// Inferred exit-action safety summaries keyed by function/method [`DefId`].
    pub exit_summaries: HashMap<DefId, ExitEffectSummary>,
    /// Scaling and synthesis metrics.
    pub metrics: SemaMetrics,
}

impl SemaContext {
    /// Creates a new [`SemaContext`] seeded with the Finch prelude and standard library.
    pub fn new(loaded: &LoadedPackage) -> Self {
        let mut ctx = Self {
            package_id: loaded.package_id,
            package_name: loaded.package_name.clone(),
            root_module: loaded.root_module,
            topo_order: loaded.topo_order.clone(),
            def_gen: DefIdGen::new(),
            next_type_param: 1,
            next_conformance: 0,
            defs: HashMap::new(),
            modules: BTreeMap::new(),
            module_by_name: loaded.module_by_name.clone(),
            structs: HashMap::new(),
            classes: HashMap::new(),
            enums: HashMap::new(),
            opaques: HashMap::new(),
            traits: HashMap::new(),
            type_aliases: HashMap::new(),
            funcs: HashMap::new(),
            impls: Vec::new(),
            module_lets: HashMap::new(),
            inherent_methods: HashMap::new(),
            explicit_inits: HashMap::new(),
            builtin_methods: HashMap::new(),
            conformances: Vec::new(),
            type_facts: HashMap::new(),
            callback_summaries: HashMap::new(),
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
                    loaded.module_by_name.get(imp_name).copied()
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
                        imports: lm.resolved_imports.clone(),
                        imported_names,
                        ..ModuleScope::default()
                    },
                );
            }

            // When checking or testing a `stdlib/<mod>/<mod>.finch` file directly
            // as a standalone user module (e.g. `finchc test stdlib/crypto/crypto.finch`
            // or opening it in `finch-lsp`), seed that stdlib module's private `__rt_*`
            // runtime intrinsics into the root module scope as well.
            if mid.raw() >= ModuleId::FIRST_USER {
                let mut seeded_dirs: HashSet<ModuleId> = HashSet::new();
                for sf in &lm.files {
                    if let Some(file) = loaded.source_map.get(sf.file)
                        && let Some(std_mid) = detect_stdlib_dir_module(file.name())
                        && seeded_dirs.insert(std_mid)
                    {
                        ctx.seed_battery_intrinsics_for_std_module(std_mid, mid, lm.package_id);
                    }
                }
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

    /// Allocates a fresh [`ConformanceId`].
    pub fn alloc_conformance_id(&mut self) -> ConformanceId {
        let id = ConformanceId::new(self.next_conformance);
        self.next_conformance += 1;
        id
    }

    /// Human-readable name of a [`DefId`].
    pub fn def_name(&self, id: DefId) -> String {
        self.defs
            .get(&id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| format!("{id}"))
    }

    /// Formats a [`Ty`] with readable nominal names.
    pub fn display_ty(&self, ty: &Ty) -> String {
        ty.display_with(&|d| self.def_name(d))
    }

    /// Returns the owning module of a nominal type.
    pub fn def_module(&self, id: DefId) -> Option<ModuleId> {
        self.defs.get(&id).map(|d| d.module_id)
    }

    /// Returns the owning package of a declaration.
    pub fn def_package(&self, id: DefId) -> Option<PackageId> {
        self.defs.get(&id).map(|d| d.package_id)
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
                && !found.iter().any(|(_, id)| *id == def_id)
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

    fn seed_prelude_and_stdlib(&mut self) {
        self.modules.insert(
            ModuleId::PRELUDE,
            ModuleScope {
                id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: "prelude".to_string(),
                ..ModuleScope::default()
            },
        );
        for &(name, mid) in crate::module_loader::STDLIB_MODULES {
            self.modules.insert(
                mid,
                ModuleScope {
                    id: mid,
                    package_id: PackageId::STD,
                    name: name.to_string(),
                    ..ModuleScope::default()
                },
            );
        }

        // ---- Built-in traits ----
        self.seed_trait(WellKnown::Send, "Send", &[], &[]);
        self.seed_trait(WellKnown::Drop, "Drop", &[], &[]);
        self.seed_trait(WellKnown::Cursor, "Cursor", &[("Item", &[])], &[]);
        self.seed_trait(
            WellKnown::Iterable,
            "Iterable",
            &[("Iter", &[WellKnown::Cursor.def_id()])],
            &[],
        );
        self.seed_trait(WellKnown::Encode, "Encode", &[], &[]);
        self.seed_trait(WellKnown::Encoder, "Encoder", &[], &[]);
        self.seed_trait(WellKnown::Decode, "Decode", &[], &[]);
        self.seed_trait(WellKnown::RecordDecoder, "RecordDecoder", &[], &[]);
        self.seed_trait(
            WellKnown::Decoder,
            "Decoder",
            &[("Record", &[WellKnown::RecordDecoder.def_id()])],
            &[],
        );
        self.seed_trait(WellKnown::Debug, "Debug", &[], &[]);
        self.seed_trait(WellKnown::Display, "Display", &[], &[]);
        self.seed_trait(WellKnown::Equatable, "Equatable", &[], &[]);
        self.seed_trait(
            WellKnown::Hashable,
            "Hashable",
            &[],
            &[WellKnown::Equatable.def_id()],
        );
        self.seed_trait(
            WellKnown::Comparable,
            "Comparable",
            &[],
            &[WellKnown::Equatable.def_id()],
        );
        self.seed_trait(WellKnown::DefaultTrait, "Default", &[], &[]);

        // ---- Trait methods ----
        // Drop.drop()
        self.seed_trait_method(
            WellKnown::Drop,
            WellKnown::DropMethod,
            "drop",
            false,
            vec![],
            vec![],
            Ty::Void,
        );
        // Cursor.next() -> Item?
        let cursor_item = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_string(),
        };
        self.seed_trait_method(
            WellKnown::Cursor,
            WellKnown::CursorNextMethod,
            "next",
            false,
            vec![],
            vec![],
            Ty::optional(cursor_item),
        );
        // Iterable.cursor(in scope: Scope) -> Iter
        let iter_proj = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Iterable.def_id(),
            assoc_name: "Iter".to_string(),
        };
        self.seed_trait_method(
            WellKnown::Iterable,
            WellKnown::IterableCursorMethod,
            "cursor",
            false,
            vec![],
            vec![(
                Some("in"),
                "scope",
                Ty::well_known_opaque(WellKnown::Scope, vec![]),
                false,
            )],
            iter_proj,
        );
        // Encode.encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError>
        let tp_enc = self.alloc_type_param();
        self.seed_trait_method(
            WellKnown::Encode,
            WellKnown::EncodeMethod,
            "encode",
            false,
            vec![HirGenericParam {
                id: tp_enc,
                name: "E".to_string(),
                bounds: vec![WellKnown::Encoder.def_id()],
            }],
            vec![(
                Some("to"),
                "encoder",
                Ty::Param {
                    id: tp_enc,
                    name: "E".to_string(),
                },
                false,
            )],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        // Encoder methods: beginRecord(_:), field(_:value:), endRecord()
        self.seed_trait_method(
            WellKnown::Encoder,
            WellKnown::EncoderBeginRecordMethod,
            "beginRecord",
            false,
            vec![],
            vec![(None, "name", Ty::String, false)],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        let tp_fv = self.alloc_type_param();
        self.seed_trait_method(
            WellKnown::Encoder,
            WellKnown::EncoderFieldMethod,
            "field",
            false,
            vec![HirGenericParam {
                id: tp_fv,
                name: "T".to_string(),
                bounds: vec![WellKnown::Encode.def_id()],
            }],
            vec![
                (None, "name", Ty::String, false),
                (
                    Some("value"),
                    "value",
                    Ty::Param {
                        id: tp_fv,
                        name: "T".to_string(),
                    },
                    false,
                ),
            ],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        self.seed_trait_method(
            WellKnown::Encoder,
            WellKnown::EncoderEndRecordMethod,
            "endRecord",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        self.seed_trait_method(
            WellKnown::Encoder,
            WellKnown::EncoderIntegerMethod,
            "integer",
            false,
            vec![],
            vec![(None, "value", Ty::int(), false)],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        self.seed_trait_method_default(
            WellKnown::Encoder,
            WellKnown::EncoderStringMethod,
            "string",
            false,
            vec![],
            vec![(None, "value", Ty::String, false)],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        self.seed_trait_method_default(
            WellKnown::Encoder,
            WellKnown::EncoderBooleanMethod,
            "boolean",
            false,
            vec![],
            vec![(None, "value", Ty::Bool, false)],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        self.seed_trait_method_default(
            WellKnown::Encoder,
            WellKnown::EncoderNullMethod,
            "null",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::EncodeError, vec![]),
            ),
        );
        // Decoder methods: record(_:), integer(), string(), boolean() (default), optional<T: Decode>()
        let decoder_record_proj = Ty::AssocProj {
            base: Box::new(Ty::SelfTy),
            trait_def: WellKnown::Decoder.def_id(),
            assoc_name: "Record".to_string(),
        };
        self.seed_trait_method(
            WellKnown::Decoder,
            WellKnown::DecoderRecordMethod,
            "record",
            false,
            vec![],
            vec![(None, "name", Ty::String, false)],
            Ty::result(
                decoder_record_proj,
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        self.seed_trait_method(
            WellKnown::Decoder,
            WellKnown::DecoderIntegerMethod,
            "integer",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::int(),
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        self.seed_trait_method(
            WellKnown::Decoder,
            WellKnown::DecoderStringMethod,
            "string",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::String,
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        self.seed_trait_method_default(
            WellKnown::Decoder,
            WellKnown::DecoderBooleanMethod,
            "boolean",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::Bool,
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        let tp_dec_opt = self.alloc_type_param();
        self.seed_trait_method(
            WellKnown::Decoder,
            WellKnown::DecoderOptionalMethod,
            "optional",
            false,
            vec![HirGenericParam {
                id: tp_dec_opt,
                name: "T".to_string(),
                bounds: vec![WellKnown::Decode.def_id()],
            }],
            vec![],
            Ty::result(
                Ty::optional(Ty::Param {
                    id: tp_dec_opt,
                    name: "T".to_string(),
                }),
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        // RecordDecoder methods: field<T: Decode>(_:), required<T: Decode>(_:) (default)
        let tp_rd_field = self.alloc_type_param();
        self.seed_trait_method(
            WellKnown::RecordDecoder,
            WellKnown::RecordDecoderFieldMethod,
            "field",
            false,
            vec![HirGenericParam {
                id: tp_rd_field,
                name: "T".to_string(),
                bounds: vec![WellKnown::Decode.def_id()],
            }],
            vec![(None, "name", Ty::String, false)],
            Ty::result(
                Ty::well_known_enum(
                    WellKnown::Field,
                    vec![Ty::Param {
                        id: tp_rd_field,
                        name: "T".to_string(),
                    }],
                ),
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        let tp_rd_req = self.alloc_type_param();
        self.seed_trait_method_default(
            WellKnown::RecordDecoder,
            WellKnown::RecordDecoderRequiredMethod,
            "required",
            false,
            vec![HirGenericParam {
                id: tp_rd_req,
                name: "T".to_string(),
                bounds: vec![WellKnown::Decode.def_id()],
            }],
            vec![(None, "name", Ty::String, false)],
            Ty::result(
                Ty::Param {
                    id: tp_rd_req,
                    name: "T".to_string(),
                },
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        // Decode: static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>
        let tp_dec = self.alloc_type_param();
        self.seed_trait_method(
            WellKnown::Decode,
            WellKnown::DecodeMethod,
            "decode",
            true,
            vec![HirGenericParam {
                id: tp_dec,
                name: "D".to_string(),
                bounds: vec![WellKnown::Decoder.def_id()],
            }],
            vec![(
                Some("from"),
                "decoder",
                Ty::Param {
                    id: tp_dec,
                    name: "D".to_string(),
                },
                false,
            )],
            Ty::result(
                Ty::SelfTy,
                Ty::well_known_enum(WellKnown::DecodeError, vec![]),
            ),
        );
        // Debug.debugDescription() -> String
        self.seed_trait_method(
            WellKnown::Debug,
            WellKnown::DebugDescriptionMethod,
            "debugDescription",
            false,
            vec![],
            vec![],
            Ty::String,
        );
        // Display.description() -> String
        self.seed_trait_method(
            WellKnown::Display,
            WellKnown::DisplayDescriptionMethod,
            "description",
            false,
            vec![],
            vec![],
            Ty::String,
        );
        // Equatable.equals(_ other: Self) -> Bool
        self.seed_trait_method(
            WellKnown::Equatable,
            WellKnown::EquatableEqualsMethod,
            "equals",
            false,
            vec![],
            vec![(None, "other", Ty::SelfTy, false)],
            Ty::Bool,
        );
        // Hashable.hash(into hasher: Hasher) -> Void
        self.seed_trait_method(
            WellKnown::Hashable,
            WellKnown::HashableHashMethod,
            "hash",
            false,
            vec![],
            vec![(
                Some("into"),
                "hasher",
                Ty::well_known_opaque(WellKnown::Hasher, vec![]),
                false,
            )],
            Ty::Void,
        );
        // Comparable.compare(to other: Self) -> Ordering
        self.seed_trait_method(
            WellKnown::Comparable,
            WellKnown::ComparableCompareMethod,
            "compare",
            false,
            vec![],
            vec![(Some("to"), "other", Ty::SelfTy, false)],
            Ty::well_known_enum(WellKnown::Ordering, vec![]),
        );
        // Default: static func defaultValue() -> Self
        self.seed_trait_method(
            WellKnown::DefaultTrait,
            WellKnown::DefaultValueMethod,
            "defaultValue",
            true,
            vec![],
            vec![],
            Ty::SelfTy,
        );

        // ---- Prelude typealias: `pub typealias Map<K, V> = Dictionary<K, V>` ----
        {
            let mk = self.alloc_type_param();
            let mv = self.alloc_type_param();
            let map_def = WellKnown::MapAlias.def_id();
            self.register_def(
                map_def,
                ModuleId::PRELUDE,
                PackageId::STD,
                "Map",
                Vis::Pub,
                DefKind::TypeAlias,
                Span::DUMMY,
            );
            self.type_aliases.insert(
                map_def,
                TypeAliasInfo {
                    def_id: map_def,
                    module_id: ModuleId::PRELUDE,
                    package_id: PackageId::STD,
                    name: "Map".to_string(),
                    vis: Vis::Pub,
                    generics: vec![
                        HirGenericParam {
                            id: mk,
                            name: "K".to_string(),
                            bounds: vec![],
                        },
                        HirGenericParam {
                            id: mv,
                            name: "V".to_string(),
                            bounds: vec![],
                        },
                    ],
                    target: Ty::dict(
                        Ty::Param {
                            id: mk,
                            name: "K".to_string(),
                        },
                        Ty::Param {
                            id: mv,
                            name: "V".to_string(),
                        },
                    ),
                    span: Span::DUMMY,
                },
            );
            if let Some(m) = self.modules.get_mut(&ModuleId::PRELUDE) {
                m.types.insert("Map".to_string(), map_def);
            }
        }

        // ---- Built-in enums ----
        // Never {}
        self.seed_enum(
            WellKnown::Never,
            ModuleId::PRELUDE,
            "Never",
            vec![],
            vec![],
            true,
        );
        // Optional<T> { case none; case some(T) }
        let opt_t = self.alloc_type_param();
        self.seed_enum(
            WellKnown::Optional,
            ModuleId::PRELUDE,
            "Optional",
            vec![HirGenericParam {
                id: opt_t,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![
                ("none", vec![]),
                (
                    "some",
                    vec![Ty::Param {
                        id: opt_t,
                        name: "T".to_string(),
                    }],
                ),
            ],
            true,
        );
        // Result<T, E> { case ok(T); case err(E) }
        let res_t = self.alloc_type_param();
        let res_e = self.alloc_type_param();
        self.seed_enum(
            WellKnown::Result,
            ModuleId::PRELUDE,
            "Result",
            vec![
                HirGenericParam {
                    id: res_t,
                    name: "T".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: res_e,
                    name: "E".to_string(),
                    bounds: vec![],
                },
            ],
            vec![
                (
                    "ok",
                    vec![Ty::Param {
                        id: res_t,
                        name: "T".to_string(),
                    }],
                ),
                (
                    "err",
                    vec![Ty::Param {
                        id: res_e,
                        name: "E".to_string(),
                    }],
                ),
            ],
            true,
        );
        // Field<T> { case missing; case present(T) }
        let field_t = self.alloc_type_param();
        self.seed_enum(
            WellKnown::Field,
            ModuleId::PRELUDE,
            "Field",
            vec![HirGenericParam {
                id: field_t,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![
                ("missing", vec![]),
                (
                    "present",
                    vec![Ty::Param {
                        id: field_t,
                        name: "T".to_string(),
                    }],
                ),
            ],
            true,
        );
        // NormalizationForm
        self.seed_enum(
            WellKnown::NormalizationForm,
            ModuleId::PRELUDE,
            "NormalizationForm",
            vec![],
            vec![
                ("nfc", vec![]),
                ("nfd", vec![]),
                ("nfkc", vec![]),
                ("nfkd", vec![]),
            ],
            true,
        );
        // Ordering
        self.seed_enum(
            WellKnown::Ordering,
            ModuleId::PRELUDE,
            "Ordering",
            vec![],
            vec![("less", vec![]), ("equal", vec![]), ("greater", vec![])],
            true,
        );
        // EncodeError / DecodeError / JsonError / IOError / SendError / ServiceError / PermitAttempt
        self.seed_enum(
            WellKnown::EncodeError,
            ModuleId::PRELUDE,
            "EncodeError",
            vec![],
            vec![
                ("failed", vec![Ty::String]),
                ("ambiguousNull", vec![]),
                ("unsupportedName", vec![Ty::String]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::DecodeError,
            ModuleId::PRELUDE,
            "DecodeError",
            vec![],
            vec![
                ("missingKey", vec![Ty::String]),
                ("unknownKey", vec![Ty::String]),
                ("duplicateKey", vec![Ty::String]),
                ("invalidValue", vec![Ty::String]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::JsonError,
            ModuleId::PRELUDE,
            "JsonError",
            vec![],
            vec![
                ("invalidSyntax", vec![Ty::String]),
                ("missingKey", vec![Ty::String]),
                ("unknownKey", vec![Ty::String]),
                ("duplicateKey", vec![Ty::String]),
                ("invalidValue", vec![Ty::String]),
                ("ambiguousNull", vec![]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::IOError,
            ModuleId::PRELUDE,
            "IOError",
            vec![],
            vec![
                ("closed", vec![]),
                ("unsupported", vec![]),
                ("notFound", vec![]),
                ("other", vec![Ty::String]),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::SendError,
            ModuleId::PRELUDE,
            "SendError",
            vec![],
            vec![("closed", vec![]), ("full", vec![])],
            true,
        );
        self.seed_enum(
            WellKnown::ServiceError,
            ModuleId::PRELUDE,
            "ServiceError",
            vec![],
            vec![
                ("unavailable", vec![]),
                ("closed", vec![]),
                ("outcomeUnknown", vec![]),
            ],
            true,
        );
        let se_e = self.alloc_type_param();
        self.seed_enum(
            WellKnown::StartupError,
            ModuleId::PRELUDE,
            "StartupError",
            vec![HirGenericParam {
                id: se_e,
                name: "E".to_string(),
                bounds: vec![],
            }],
            vec![
                (
                    "service",
                    vec![Ty::well_known_enum(WellKnown::ServiceError, vec![])],
                ),
                (
                    "initialization",
                    vec![Ty::Param {
                        id: se_e,
                        name: "E".to_string(),
                    }],
                ),
            ],
            true,
        );
        let te_e = self.alloc_type_param();
        self.seed_enum(
            WellKnown::TimeoutError,
            ModuleId::PRELUDE,
            "TimeoutError",
            vec![HirGenericParam {
                id: te_e,
                name: "E".to_string(),
                bounds: vec![],
            }],
            vec![
                ("expired", vec![]),
                (
                    "operation",
                    vec![Ty::Param {
                        id: te_e,
                        name: "E".to_string(),
                    }],
                ),
            ],
            true,
        );
        let ce_e = self.alloc_type_param();
        self.seed_enum(
            WellKnown::CancellationError,
            ModuleId::PRELUDE,
            "CancellationError",
            vec![HirGenericParam {
                id: ce_e,
                name: "E".to_string(),
                bounds: vec![],
            }],
            vec![
                ("cancelled", vec![]),
                (
                    "operation",
                    vec![Ty::Param {
                        id: ce_e,
                        name: "E".to_string(),
                    }],
                ),
            ],
            true,
        );
        self.seed_enum(
            WellKnown::PermitAttempt,
            ModuleId::PRELUDE,
            "PermitAttempt",
            vec![],
            vec![("granted", vec![]), ("busy", vec![])],
            true,
        );

        // ---- Built-in opaque / runtime handles ----
        self.seed_opaque(
            WellKnown::Range,
            ModuleId::PRELUDE,
            "Range",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::ClosedRange,
            ModuleId::PRELUDE,
            "ClosedRange",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::Utf8View,
            ModuleId::PRELUDE,
            "Utf8View",
            0,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::ScalarView,
            ModuleId::PRELUDE,
            "ScalarView",
            0,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::UnicodeScalar,
            ModuleId::PRELUDE,
            "UnicodeScalar",
            0,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Hasher,
            ModuleId::PRELUDE,
            "Hasher",
            0,
            false,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Scope,
            ModuleId::PRELUDE,
            "Scope",
            0,
            false,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Atomic,
            ModuleId::PRELUDE,
            "Atomic",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Mutex,
            ModuleId::PRELUDE,
            "Mutex",
            1,
            true,
            vec![0],
            false,
        );
        self.seed_opaque(
            WellKnown::Semaphore,
            ModuleId::PRELUDE,
            "Semaphore",
            0,
            true,
            vec![],
            false,
        );
        // Service<State> is ALWAYS Send even when State is a task-local class (`guide/src/isolation-and-sending.md#value-sharing-with-send`)!
        self.seed_opaque(
            WellKnown::Service,
            ModuleId::PRELUDE,
            "Service",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Channel,
            ModuleId::PRELUDE,
            "Channel",
            1,
            true,
            vec![],
            false,
        );
        self.seed_opaque(
            WellKnown::Cancellation,
            ModuleId::PRELUDE,
            "Cancellation",
            0,
            true,
            vec![],
            false,
        );
        // Socket & Listener are trusted Send handles (`guide/src/files-and-networking.md#connecting-a-client-and-full-duplex-socket-sharing`)!
        self.seed_opaque(
            WellKnown::Socket,
            ModuleId::PRELUDE,
            "Socket",
            0,
            true,
            vec![],
            true,
        );
        self.seed_opaque(
            WellKnown::Listener,
            ModuleId::PRELUDE,
            "Listener",
            0,
            true,
            vec![],
            true,
        );
        // Stream<T> is a lazy Iterable handle, Send when T: Send (`guide/src/actors-locks-and-cleanup.md#pull-based-and-concurrent-streams`, `guide/src/stdlib/streams.md#streamsmerge-2-way--collection-fan-in`).
        self.seed_opaque(
            WellKnown::Stream,
            ModuleId::PRELUDE,
            "Stream",
            1,
            true,
            vec![0],
            false,
        );
        // tasks.Pool is an opaque Send handle bounding ambient concurrency.
        self.seed_opaque(
            WellKnown::Pool,
            ModuleId::STD_TASKS,
            "Pool",
            0,
            true,
            vec![],
            false,
        );
        self.register_def(
            WellKnown::PoolCtor.def_id(),
            ModuleId::STD_TASKS,
            PackageId::STD,
            "Pool",
            Vis::Pub,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        self.exit_summaries
            .insert(WellKnown::PoolCtor.def_id(), ExitEffectSummary::default());
        // streams.Feeder<T> is an opaque worklist feeder handle, Send when T: Send.
        self.seed_opaque(
            WellKnown::Feeder,
            ModuleId::STD_STREAMS,
            "Feeder",
            1,
            true,
            vec![0],
            false,
        );
        // File & Reader are task-local resource classes (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`)!
        self.seed_opaque(
            WellKnown::File,
            ModuleId::PRELUDE,
            "File",
            0,
            false,
            vec![],
            true,
        );
        self.seed_opaque(
            WellKnown::Reader,
            ModuleId::PRELUDE,
            "Reader",
            0,
            false,
            vec![],
            true,
        );

        // Expose stdlib types under their respective stdlib modules as well as prelude
        // (e.g. `tasks.Cancellation()`, `io.Listener.bind(...)`, `sync.Mutex(...)`).
        for (mid, pairs) in [
            (
                ModuleId::STD_TASKS,
                vec![
                    ("Cancellation", WellKnown::Cancellation.def_id()),
                    ("CancellationError", WellKnown::CancellationError.def_id()),
                    ("TimeoutError", WellKnown::TimeoutError.def_id()),
                ],
            ),
            (
                ModuleId::STD_SYNC,
                vec![
                    ("Atomic", WellKnown::Atomic.def_id()),
                    ("Mutex", WellKnown::Mutex.def_id()),
                    ("Semaphore", WellKnown::Semaphore.def_id()),
                    ("Service", WellKnown::Service.def_id()),
                    ("ServiceError", WellKnown::ServiceError.def_id()),
                    ("StartupError", WellKnown::StartupError.def_id()),
                    ("PermitAttempt", WellKnown::PermitAttempt.def_id()),
                ],
            ),
            (
                ModuleId::STD_STREAMS,
                vec![("Stream", WellKnown::Stream.def_id())],
            ),
            (
                ModuleId::STD_IO,
                vec![
                    ("Socket", WellKnown::Socket.def_id()),
                    ("Listener", WellKnown::Listener.def_id()),
                    ("File", WellKnown::File.def_id()),
                    ("Reader", WellKnown::Reader.def_id()),
                    ("IOError", WellKnown::IOError.def_id()),
                ],
            ),
            (
                ModuleId::STD_JSON,
                vec![("JsonError", WellKnown::JsonError.def_id())],
            ),
        ] {
            if let Some(m) = self.modules.get_mut(&mid) {
                for (tname, tid) in pairs {
                    m.types.insert(tname.to_string(), tid);
                }
            }
        }

        // ---- Prelude functions (`guide/src/stdlib/prelude.md`) ----
        // pub func print<T: Display>(_ value: T)
        let tp_print = self.alloc_type_param();
        self.seed_prelude_fn(
            WellKnown::Print,
            "print",
            vec![HirGenericParam {
                id: tp_print,
                name: "T".to_string(),
                bounds: vec![WellKnown::Display.def_id()],
            }],
            vec![(
                None,
                "value",
                Ty::Param {
                    id: tp_print,
                    name: "T".to_string(),
                },
                false,
            )],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`print(_:)` can park on output I/O".to_string(),
                    call_chain: vec!["print".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        // pub func assert(_ condition: Bool)
        self.seed_prelude_fn(
            WellKnown::Assert,
            "assert",
            vec![],
            vec![(None, "condition", Ty::Bool, false)],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            },
        );
        // pub func precondition(_ condition: Bool)
        self.seed_prelude_fn(
            WellKnown::Precondition,
            "precondition",
            vec![],
            vec![(None, "condition", Ty::Bool, false)],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            },
        );
        // pub func scoped<T>(_ body: () -> T, onExit: () -> Void) -> T
        let tp_st = self.alloc_type_param();
        let st_ty = Ty::Param {
            id: tp_st,
            name: "T".to_string(),
        };
        self.seed_prelude_fn(
            WellKnown::Scoped,
            "scoped",
            vec![HirGenericParam {
                id: tp_st,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![
                (None, "body", Ty::func(vec![], st_ty.clone()), false),
                (Some("onExit"), "onExit", Ty::func(vec![], Ty::Void), false),
            ],
            st_ty,
            vec![
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    forwards_scoped_exit_arg: true,
                    trace: vec!["prelude `scoped(_:onExit:)` exit action".to_string()],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary::default(),
        );
        // pub func scoped<R, T>(acquire: () -> R, _ body: (R) -> T, onExit: (R) -> Void) -> T
        let tp_sr = self.alloc_type_param();
        let tp_st2 = self.alloc_type_param();
        let sr_ty = Ty::Param {
            id: tp_sr,
            name: "R".to_string(),
        };
        let st2_ty = Ty::Param {
            id: tp_st2,
            name: "T".to_string(),
        };
        self.seed_prelude_fn(
            WellKnown::ScopedAcquire,
            "scoped",
            vec![
                HirGenericParam {
                    id: tp_sr,
                    name: "R".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: tp_st2,
                    name: "T".to_string(),
                    bounds: vec![],
                },
            ],
            vec![
                (
                    Some("acquire"),
                    "acquire",
                    Ty::func(vec![], sr_ty.clone()),
                    false,
                ),
                (
                    None,
                    "body",
                    Ty::func(vec![sr_ty.clone()], st2_ty.clone()),
                    false,
                ),
                (
                    Some("onExit"),
                    "onExit",
                    Ty::func(vec![sr_ty], Ty::Void),
                    false,
                ),
            ],
            st2_ty,
            vec![
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    forwards_scoped_exit_arg: true,
                    trace: vec!["prelude `scoped(acquire:_:onExit:)` exit action".to_string()],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary::default(),
        );
        // pub func withScope<T>(_ body: (Scope) -> T) -> T
        let tp_ws = self.alloc_type_param();
        let ws_ty = Ty::Param {
            id: tp_ws,
            name: "T".to_string(),
        };
        self.seed_prelude_fn(
            WellKnown::WithScope,
            "withScope",
            vec![HirGenericParam {
                id: tp_ws,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "body",
                Ty::func(
                    vec![Ty::well_known_opaque(WellKnown::Scope, vec![])],
                    ws_ty.clone(),
                ),
                false,
            )],
            ws_ty,
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`withScope(_:)` creates a child task scope".to_string(),
                    call_chain: vec!["withScope".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // ---- Seed stdlib module functions (`tasks`, `sync`, `streams`, `Json`, `Tiny`) ----
        self.seed_stdlib_module_functions();
        // ---- Seed built-in methods on runtime & primitive types ----
        self.seed_builtin_methods();
    }

    fn seed_trait(
        &mut self,
        wk: WellKnown,
        name: &str,
        assocs: &[(&str, &[DefId])],
        supertraits: &[DefId],
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Trait,
            Span::DUMMY,
        );
        let mut assoc_types = Vec::new();
        for (aname, bounds) in assocs {
            let aid = self.def_gen.next_id();
            self.register_def(
                aid,
                ModuleId::PRELUDE,
                PackageId::STD,
                *aname,
                Vis::Pub,
                DefKind::AssocType,
                Span::DUMMY,
            );
            assoc_types.push(AssocTypeInfo {
                def_id: aid,
                name: (*aname).to_string(),
                bounds: bounds.to_vec(),
                span: Span::DUMMY,
            });
        }
        self.traits.insert(
            def_id,
            TraitInfo {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics: vec![],
                supertraits: supertraits.to_vec(),
                assoc_types,
                methods: vec![],
                span: Span::DUMMY,
            },
        );
        if let Some(m) = self.modules.get_mut(&ModuleId::PRELUDE) {
            m.types.insert(name.to_string(), def_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_trait_method(
        &mut self,
        trait_wk: WellKnown,
        method_wk: WellKnown,
        name: &str,
        is_static: bool,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool)>,
        ret_ty: Ty,
    ) {
        self.seed_trait_method_inner(
            trait_wk, method_wk, name, is_static, generics, params, ret_ty, false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_trait_method_default(
        &mut self,
        trait_wk: WellKnown,
        method_wk: WellKnown,
        name: &str,
        is_static: bool,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool)>,
        ret_ty: Ty,
    ) {
        self.seed_trait_method_inner(
            trait_wk, method_wk, name, is_static, generics, params, ret_ty, true,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_trait_method_inner(
        &mut self,
        trait_wk: WellKnown,
        method_wk: WellKnown,
        name: &str,
        is_static: bool,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool)>,
        ret_ty: Ty,
        has_default: bool,
    ) {
        let trait_def = trait_wk.def_id();
        let def_id = method_wk.def_id();
        let key = CallableKey::new(
            name,
            params
                .iter()
                .map(|(l, _, _, _)| l.map(ToString::to_string))
                .collect(),
        );
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::TraitMethod,
            Span::DUMMY,
        );
        let param_sigs: Vec<ParamSig> = params
            .into_iter()
            .map(|(l, n, ty, is_sending)| ParamSig {
                ext_label: l.map(ToString::to_string),
                int_name: n.to_string(),
                ty,
                is_sending,
                is_variadic: false,
                default_expr: None,
                default_const: None,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                kind: if has_default {
                    FuncKind::TraitDefault
                } else {
                    FuncKind::TraitRequirement
                },
                name: name.to_string(),
                callable_key: key,
                vis: Vis::Pub,
                is_test: false,
                is_static,
                owner_def: Some(trait_def),
                owner_ty: Some(Ty::SelfTy),
                trait_def: Some(trait_def),
                impl_id: None,
                generics,
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: has_default,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        if let Some(tr) = self.traits.get_mut(&trait_def) {
            tr.methods.push(def_id);
        }
    }

    fn seed_enum(
        &mut self,
        wk: WellKnown,
        module_id: ModuleId,
        name: &str,
        generics: Vec<HirGenericParam>,
        cases: Vec<(&str, Vec<Ty>)>,
        is_send: bool,
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Enum,
            Span::DUMMY,
        );
        let case_infos: Vec<EnumCaseInfo> = cases
            .into_iter()
            .enumerate()
            .map(|(idx, (cname, payload))| EnumCaseInfo {
                tag: idx as u32,
                name: cname.to_string(),
                payload,
                span: Span::DUMMY,
            })
            .collect();
        let cond_params: Vec<usize> = (0..generics.len()).collect();
        self.enums.insert(
            def_id,
            EnumInfo {
                def_id,
                module_id,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics,
                cases: case_infos,
                synthesized_trait_paths: vec![],
                span: Span::DUMMY,
            },
        );
        self.type_facts.insert(
            def_id,
            TypeFacts {
                is_send,
                send_conditional_params: cond_params,
                can_cycle: false,
                reaches_cycle: false,
                has_drop: false,
                non_send_reason: None,
                cycle_path: vec![],
            },
        );
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.types.insert(name.to_string(), def_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_opaque(
        &mut self,
        wk: WellKnown,
        module_id: ModuleId,
        name: &str,
        num_generics: usize,
        is_send: bool,
        send_conditional_params: Vec<usize>,
        has_drop: bool,
    ) {
        let def_id = wk.def_id();
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::Opaque,
            Span::DUMMY,
        );
        let mut generics = Vec::with_capacity(num_generics);
        for i in 0..num_generics {
            let tp = self.alloc_type_param();
            generics.push(HirGenericParam {
                id: tp,
                name: format!("T{i}"),
                bounds: vec![],
            });
        }
        let facts = TypeFacts {
            is_send,
            send_conditional_params,
            can_cycle: false,
            reaches_cycle: false,
            has_drop,
            non_send_reason: (!is_send).then(|| format!("`{name}` is task-local and not `Send`")),
            cycle_path: vec![],
        };
        self.opaques.insert(
            def_id,
            OpaqueInfo {
                def_id,
                module_id,
                package_id: PackageId::STD,
                name: name.to_string(),
                vis: Vis::Pub,
                generics,
                facts: facts.clone(),
                span: Span::DUMMY,
            },
        );
        self.type_facts.insert(def_id, facts);
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.types.insert(name.to_string(), def_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_prelude_fn(
        &mut self,
        wk: WellKnown,
        name: &str,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool)>,
        ret_ty: Ty,
        cb_summaries: Vec<ParamSummary>,
        exit_summary: ExitEffectSummary,
    ) {
        self.seed_std_fn(
            ModuleId::PRELUDE,
            wk,
            name,
            generics,
            params,
            ret_ty,
            cb_summaries,
            exit_summary,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_std_fn(
        &mut self,
        module_id: ModuleId,
        wk: WellKnown,
        name: &str,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool)>,
        ret_ty: Ty,
        cb_summaries: Vec<ParamSummary>,
        exit_summary: ExitEffectSummary,
    ) {
        let def_id = wk.def_id();
        let key = CallableKey::new(
            name,
            params
                .iter()
                .map(|(l, _, _, _)| l.map(ToString::to_string))
                .collect(),
        );
        self.register_def(
            def_id,
            module_id,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        let param_sigs: Vec<ParamSig> = params
            .into_iter()
            .map(|(l, n, ty, is_sending)| ParamSig {
                ext_label: l.map(ToString::to_string),
                int_name: n.to_string(),
                ty,
                is_sending,
                is_variadic: false,
                default_expr: None,
                default_const: None,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id,
                package_id: PackageId::STD,
                kind: FuncKind::Free,
                name: name.to_string(),
                callable_key: key.clone(),
                vis: Vis::Pub,
                is_test: false,
                is_static: false,
                owner_def: None,
                owner_ty: None,
                trait_def: None,
                impl_id: None,
                generics,
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        self.callback_summaries.insert(def_id, cb_summaries);
        self.exit_summaries.insert(def_id, exit_summary);
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.funcs.entry(key).or_default().push(def_id);
            m.funcs_by_base
                .entry(name.to_string())
                .or_default()
                .push(def_id);
        }
    }

    fn seed_private_runtime_intrinsic(
        &mut self,
        module_id: ModuleId,
        package_id: PackageId,
        name: &str,
        params: Vec<(&str, Ty)>,
        ret_ty: Ty,
    ) {
        let def_id = self.def_gen.next_id();
        let key = CallableKey::new(name, vec![None; params.len()]);
        self.register_def(
            def_id,
            module_id,
            package_id,
            name,
            Vis::Private,
            DefKind::FreeFunc,
            Span::DUMMY,
        );
        let cb_summaries = vec![ParamSummary::default(); params.len()];
        let param_sigs: Vec<ParamSig> = params
            .into_iter()
            .map(|(n, ty)| ParamSig {
                ext_label: None,
                int_name: n.to_string(),
                ty,
                is_sending: false,
                is_variadic: false,
                default_expr: None,
                default_const: None,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id,
                package_id,
                kind: FuncKind::Free,
                name: name.to_string(),
                callable_key: key.clone(),
                vis: Vis::Private,
                is_test: false,
                is_static: false,
                owner_def: None,
                owner_ty: None,
                trait_def: None,
                impl_id: None,
                generics: vec![],
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        self.callback_summaries.insert(def_id, cb_summaries);
        self.exit_summaries
            .insert(def_id, ExitEffectSummary::default());
        if let Some(m) = self.modules.get_mut(&module_id) {
            m.funcs.entry(key).or_default().push(def_id);
            m.funcs_by_base
                .entry(name.to_string())
                .or_default()
                .push(def_id);
        }
    }

    fn seed_battery_intrinsics_for_std_module(
        &mut self,
        std_mod: ModuleId,
        target_mid: ModuleId,
        target_pkg: PackageId,
    ) {
        let bytes = || Ty::array(Ty::Int(IntKind::UInt8));
        match std_mod {
            ModuleId::STD_CRYPTO => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_random_bytes",
                    vec![("count", Ty::int())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_hash_hmac",
                    vec![("alg", Ty::int()), ("key", bytes()), ("data", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_hkdf_sha256",
                    vec![
                        ("ikm", bytes()),
                        ("salt", bytes()),
                        ("info", bytes()),
                        ("outLen", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_aead_seal",
                    vec![
                        ("alg", Ty::int()),
                        ("key", bytes()),
                        ("nonce", bytes()),
                        ("aad", bytes()),
                        ("plaintext", bytes()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_aead_open",
                    vec![
                        ("alg", Ty::int()),
                        ("key", bytes()),
                        ("nonce", bytes()),
                        ("aad", bytes()),
                        ("ciphertext", bytes()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_ed25519_pubkey",
                    vec![("seed", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_ed25519_sign",
                    vec![("seed", bytes()), ("msg", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_ed25519_verify",
                    vec![("pubkey", bytes()), ("msg", bytes()), ("sig", bytes())],
                    Ty::int(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_x25519_pubkey",
                    vec![("secret", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_x25519_dh",
                    vec![("secret", bytes()), ("peerPub", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_argon2id_hash",
                    vec![
                        ("password", bytes()),
                        ("salt", bytes()),
                        ("mCostKib", Ty::int()),
                        ("tCost", Ty::int()),
                        ("pCost", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_argon2id_verify",
                    vec![("password", bytes()), ("phc", Ty::String)],
                    Ty::int(),
                );
            }
            ModuleId::STD_HASH => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_hash_digest",
                    vec![("alg", Ty::int()), ("data", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_hash_hmac",
                    vec![("alg", Ty::int()), ("key", bytes()), ("data", bytes())],
                    bytes(),
                );
            }
            ModuleId::STD_COMPRESS => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_compress",
                    vec![("alg", Ty::int()), ("level", Ty::int()), ("input", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_decompress",
                    vec![
                        ("alg", Ty::int()),
                        ("maxOut", Ty::int()),
                        ("input", bytes()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_REGEX => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_validate",
                    vec![("pattern", Ty::String), ("flags", Ty::int())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_is_match",
                    vec![
                        ("pattern", Ty::String),
                        ("flags", Ty::int()),
                        ("text", Ty::String),
                    ],
                    Ty::int(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_find_all",
                    vec![
                        ("pattern", Ty::String),
                        ("flags", Ty::int()),
                        ("text", Ty::String),
                        ("maxMatches", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_captures",
                    vec![
                        ("pattern", Ty::String),
                        ("flags", Ty::int()),
                        ("text", Ty::String),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_replace",
                    vec![
                        ("pattern", Ty::String),
                        ("flags", Ty::int()),
                        ("text", Ty::String),
                        ("replacement", Ty::String),
                        ("limit", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_regex_split",
                    vec![
                        ("pattern", Ty::String),
                        ("flags", Ty::int()),
                        ("text", Ty::String),
                        ("limit", Ty::int()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_FS | ModuleId::STD_TEMPFILE => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_fs_op",
                    vec![
                        ("op", Ty::int()),
                        ("pathA", Ty::String),
                        ("pathB", Ty::String),
                        ("data", bytes()),
                        ("flags", Ty::int()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_WATCH => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_watch_poll",
                    vec![("pathsWire", bytes()), ("timeoutMs", Ty::int())],
                    bytes(),
                );
            }
            ModuleId::STD_DATETIME => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_datetime_now_utc",
                    vec![],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_datetime_tz_info",
                    vec![("op", Ty::int()), ("tzName", Ty::String)],
                    bytes(),
                );
            }
            ModuleId::STD_SQLITE => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_sqlite_open",
                    vec![("path", Ty::String), ("flags", Ty::int())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_sqlite_close",
                    vec![("dbId", Ty::int())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_sqlite_query",
                    vec![
                        ("dbId", Ty::int()),
                        ("sql", Ty::String),
                        ("paramsWire", bytes()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_HTTP => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_http_exchange",
                    vec![
                        ("method", Ty::String),
                        ("url", Ty::String),
                        ("reqWire", bytes()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_MATH => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_math_unary",
                    vec![("op", Ty::int()), ("x", Ty::Float64)],
                    Ty::Float64,
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_math_binary",
                    vec![("op", Ty::int()), ("a", Ty::Float64), ("b", Ty::Float64)],
                    Ty::Float64,
                );
            }
            ModuleId::STD_BIGNUM => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_bignum_op",
                    vec![
                        ("op", Ty::int()),
                        ("a", bytes()),
                        ("b", bytes()),
                        ("c", bytes()),
                        ("param", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_bignum_str_op",
                    vec![
                        ("op", Ty::int()),
                        ("text", Ty::String),
                        ("bytes", bytes()),
                        ("param", Ty::int()),
                    ],
                    bytes(),
                );
            }
            ModuleId::STD_MEM => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_mem_ct_eq",
                    vec![("a", bytes()), ("b", bytes())],
                    Ty::int(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_mem_wipe_handle",
                    vec![("buf", bytes())],
                    Ty::int(),
                );
            }
            ModuleId::STD_TLS => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_tls_client_new",
                    vec![("serverName", Ty::String), ("configWire", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_tls_server_new",
                    vec![
                        ("certPem", Ty::String),
                        ("keyPem", Ty::String),
                        ("alpnWire", bytes()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_tls_io",
                    vec![
                        ("sessionId", Ty::int()),
                        ("op", Ty::int()),
                        ("data", bytes()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_tls_free",
                    vec![("sessionId", Ty::int())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_tls_self_signed_cert",
                    vec![("hostnamesCsv", Ty::String)],
                    bytes(),
                );
            }
            ModuleId::STD_PROCESS => {
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_process_run",
                    vec![("specWire", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_process_spawn",
                    vec![("specWire", bytes())],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_process_child_io",
                    vec![
                        ("childId", Ty::int()),
                        ("op", Ty::int()),
                        ("data", bytes()),
                        ("param", Ty::int()),
                    ],
                    bytes(),
                );
                self.seed_private_runtime_intrinsic(
                    target_mid,
                    target_pkg,
                    "__rt_process_env_op",
                    vec![("op", Ty::int()), ("key", Ty::String)],
                    bytes(),
                );
            }
            _ => {}
        }
    }

    fn seed_stdlib_module_functions(&mut self) {
        // tasks.withTimeout<T, E>(milliseconds: Int, _ work: () -> Result<T, E>) -> Result<T, TimeoutError<E>>
        let t1 = self.alloc_type_param();
        let e1 = self.alloc_type_param();
        let t1_ty = Ty::Param {
            id: t1,
            name: "T".to_string(),
        };
        let e1_ty = Ty::Param {
            id: e1,
            name: "E".to_string(),
        };
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksWithTimeout,
            "withTimeout",
            vec![
                HirGenericParam {
                    id: t1,
                    name: "T".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: e1,
                    name: "E".to_string(),
                    bounds: vec![],
                },
            ],
            vec![
                (Some("milliseconds"), "milliseconds", Ty::int(), false),
                (
                    None,
                    "work",
                    Ty::func(vec![], Ty::result(t1_ty.clone(), e1_ty.clone())),
                    false,
                ),
            ],
            Ty::result(
                t1_ty,
                Ty::well_known_enum(WellKnown::TimeoutError, vec![e1_ty]),
            ),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`tasks.withTimeout` waits on a timer".to_string(),
                    call_chain: vec!["tasks.withTimeout".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // tasks.withCancellation<T, E>(_ stop: Cancellation, _ body: () -> Result<T, E>) -> Result<T, CancellationError<E>>
        let ct = self.alloc_type_param();
        let ce = self.alloc_type_param();
        let ct_ty = Ty::Param {
            id: ct,
            name: "T".to_string(),
        };
        let ce_ty = Ty::Param {
            id: ce,
            name: "E".to_string(),
        };
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksWithCancellation,
            "withCancellation",
            vec![
                HirGenericParam {
                    id: ct,
                    name: "T".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: ce,
                    name: "E".to_string(),
                    bounds: vec![],
                },
            ],
            vec![
                (
                    None,
                    "stop",
                    Ty::well_known_opaque(WellKnown::Cancellation, vec![]),
                    false,
                ),
                (
                    None,
                    "body",
                    Ty::func(vec![], Ty::result(ct_ty.clone(), ce_ty.clone())),
                    false,
                ),
            ],
            Ty::result(
                ct_ty,
                Ty::well_known_enum(WellKnown::CancellationError, vec![ce_ty]),
            ),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary::default(),
        );

        // tasks.parRace<T: Send>(_ first: () -> T, _ second: () -> T) -> T
        let pr_t = self.alloc_type_param();
        let pr_ty = Ty::Param {
            id: pr_t,
            name: "T".to_string(),
        };
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksParRace,
            "parRace",
            vec![HirGenericParam {
                id: pr_t,
                name: "T".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (None, "first", Ty::func(vec![], pr_ty.clone()), false),
                (None, "second", Ty::func(vec![], pr_ty.clone()), false),
            ],
            pr_ty,
            vec![
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    trace: vec!["`tasks.parRace` runs competitor on a child task".to_string()],
                    ..ParamSummary::default()
                },
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    trace: vec!["`tasks.parRace` runs competitor on a child task".to_string()],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`tasks.parRace` spawns competing child tasks".to_string(),
                    call_chain: vec!["tasks.parRace".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // tasks.sleep(milliseconds: Int) -> Void
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksSleep,
            "sleep",
            vec![],
            vec![(Some("milliseconds"), "milliseconds", Ty::int(), false)],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`tasks.sleep` suspends the task".to_string(),
                    call_chain: vec!["tasks.sleep".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // tasks.yieldNow() -> Void
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksYieldNow,
            "yieldNow",
            vec![],
            vec![],
            Ty::Void,
            vec![],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`tasks.yieldNow` yields the current task".to_string(),
                    call_chain: vec!["tasks.yieldNow".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // tasks.withPool<R>(limit: Int, _ body: () -> R) -> R
        // Runs `body` synchronously on the calling task (local task, NOT cross-task).
        let wpl_r = self.alloc_type_param();
        let wpl_r_ty = Ty::Param {
            id: wpl_r,
            name: "R".to_string(),
        };
        let with_pool_exit = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "`tasks.withPool` configures a concurrent worker pool scope".to_string(),
                call_chain: vec!["tasks.withPool".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksWithPoolLimit,
            "withPool",
            vec![HirGenericParam {
                id: wpl_r,
                name: "R".to_string(),
                bounds: vec![],
            }],
            vec![
                (Some("limit"), "limit", Ty::int(), false),
                (None, "body", Ty::func(vec![], wpl_r_ty.clone()), false),
            ],
            wpl_r_ty,
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
            ],
            with_pool_exit.clone(),
        );

        // tasks.withPool<R>(_ pool: Pool, _ body: () -> R) -> R
        let wph_r = self.alloc_type_param();
        let wph_r_ty = Ty::Param {
            id: wph_r,
            name: "R".to_string(),
        };
        self.seed_std_fn(
            ModuleId::STD_TASKS,
            WellKnown::TasksWithPoolHandle,
            "withPool",
            vec![HirGenericParam {
                id: wph_r,
                name: "R".to_string(),
                bounds: vec![],
            }],
            vec![
                (
                    None,
                    "pool",
                    Ty::well_known_opaque(WellKnown::Pool, vec![]),
                    false,
                ),
                (None, "body", Ty::func(vec![], wph_r_ty.clone()), false),
            ],
            wph_r_ty,
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: false,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    ..ParamSummary::default()
                },
            ],
            with_pool_exit,
        );

        // sync.withLocks (2..=10 mutexes, `guide/src/actors-locks-and-cleanup.md#deadlock-free-multi-locking-with-syncwithlocks`)
        let lock_wks = [
            (2usize, WellKnown::SyncWithLocks2),
            (3, WellKnown::SyncWithLocks3),
            (4, WellKnown::SyncWithLocks4),
            (5, WellKnown::SyncWithLocks5),
            (6, WellKnown::SyncWithLocks6),
            (7, WellKnown::SyncWithLocks7),
            (8, WellKnown::SyncWithLocks8),
            (9, WellKnown::SyncWithLocks9),
            (10, WellKnown::SyncWithLocks10),
        ];
        let param_letters = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J"];
        let arg_names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
        for (arity, wk) in lock_wks {
            let mut generics = Vec::with_capacity(arity + 1);
            let mut val_tys = Vec::with_capacity(arity);
            let mut params = Vec::with_capacity(arity + 1);
            let mut cb_summaries = Vec::with_capacity(arity + 1);
            for i in 0..arity {
                let tp = self.alloc_type_param();
                let name = param_letters[i];
                generics.push(HirGenericParam {
                    id: tp,
                    name: name.to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                });
                let pty = Ty::Param {
                    id: tp,
                    name: name.to_string(),
                };
                params.push((
                    None,
                    arg_names[i],
                    Ty::well_known_opaque(WellKnown::Mutex, vec![pty.clone()]),
                    false,
                ));
                val_tys.push(pty);
                cb_summaries.push(ParamSummary::default());
            }
            let tp_r = self.alloc_type_param();
            let r_ty = Ty::Param {
                id: tp_r,
                name: "R".to_string(),
            };
            generics.push(HirGenericParam {
                id: tp_r,
                name: "R".to_string(),
                bounds: vec![],
            });
            let repl_tuple = Ty::Tuple(
                val_tys
                    .iter()
                    .map(|t| TupleFieldTy {
                        label: None,
                        ty: t.clone(),
                    })
                    .collect(),
            );
            let work_ret = Ty::Tuple(vec![
                TupleFieldTy {
                    label: None,
                    ty: repl_tuple,
                },
                TupleFieldTy {
                    label: None,
                    ty: r_ty.clone(),
                },
            ]);
            params.push((None, "work", Ty::func(val_tys, work_ret), false));
            cb_summaries.push(ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            });
            self.seed_std_fn(
                ModuleId::STD_SYNC,
                wk,
                "withLocks",
                generics,
                params,
                r_ty,
                cb_summaries,
                ExitEffectSummary {
                    can_park: true,
                    reasons: vec![ExitViolationReason {
                        kind: ExitViolationKind::Parks,
                        detail: "`sync.withLocks` can park acquiring mutexes".to_string(),
                        call_chain: vec!["sync.withLocks".to_string()],
                    }],
                    ..ExitEffectSummary::default()
                },
            );
        }

        // Json.encode<T: Encode>(_ value: T) -> Result<String, JsonError>
        let jt = self.alloc_type_param();
        self.seed_std_fn(
            ModuleId::STD_JSON,
            WellKnown::JsonEncode,
            "encode",
            vec![HirGenericParam {
                id: jt,
                name: "T".to_string(),
                bounds: vec![WellKnown::Encode.def_id()],
            }],
            vec![(
                None,
                "value",
                Ty::Param {
                    id: jt,
                    name: "T".to_string(),
                },
                false,
            )],
            Ty::result(
                Ty::String,
                Ty::well_known_enum(WellKnown::JsonError, vec![]),
            ),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        // Json.decode<T: Decode>(_ text: String) -> Result<T, JsonError>
        let jd = self.alloc_type_param();
        let jd_ty = Ty::Param {
            id: jd,
            name: "T".to_string(),
        };
        self.seed_std_fn(
            ModuleId::STD_JSON,
            WellKnown::JsonDecode,
            "decode",
            vec![HirGenericParam {
                id: jd,
                name: "T".to_string(),
                bounds: vec![WellKnown::Decode.def_id()],
            }],
            vec![(None, "text", Ty::String, false)],
            Ty::result(jd_ty, Ty::well_known_enum(WellKnown::JsonError, vec![])),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        // Json.decodeInt(_ text: String) -> Result<Int, JsonError>
        self.seed_std_fn(
            ModuleId::STD_JSON,
            WellKnown::JsonDecodeInt,
            "decodeInt",
            vec![],
            vec![(None, "text", Ty::String, false)],
            Ty::result(Ty::int(), Ty::well_known_enum(WellKnown::JsonError, vec![])),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        // json.quote(_ text: String) -> String
        self.seed_std_fn(
            ModuleId::STD_JSON,
            WellKnown::JsonQuote,
            "quote",
            vec![],
            vec![(None, "text", Ty::String, false)],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );

        // Seed module-private `rt_batt_*` runtime intrinsics inside each stdlib module.
        for std_mid in [
            ModuleId::STD_CRYPTO,
            ModuleId::STD_HASH,
            ModuleId::STD_COMPRESS,
            ModuleId::STD_REGEX,
            ModuleId::STD_FS,
            ModuleId::STD_TEMPFILE,
            ModuleId::STD_WATCH,
            ModuleId::STD_DATETIME,
            ModuleId::STD_SQLITE,
            ModuleId::STD_HTTP,
            ModuleId::STD_MATH,
            ModuleId::STD_BIGNUM,
            ModuleId::STD_MEM,
            ModuleId::STD_TLS,
            ModuleId::STD_PROCESS,
        ] {
            self.seed_battery_intrinsics_for_std_module(std_mid, std_mid, PackageId::STD);
        }

        let iter_item_proj = |base: Ty| Ty::AssocProj {
            base: Box::new(Ty::AssocProj {
                base: Box::new(base),
                trait_def: WellKnown::Iterable.def_id(),
                assoc_name: "Iter".to_string(),
            }),
            trait_def: WellKnown::Cursor.def_id(),
            assoc_name: "Item".to_string(),
        };

        // streams.merge<A: Iterable & Send, B: Iterable & Send>(_ a: A, _ b: B) -> Stream<A.Iter.Item>
        // where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send
        let sa = self.alloc_type_param();
        let sb = self.alloc_type_param();
        let sa_ty = Ty::Param {
            id: sa,
            name: "A".to_string(),
        };
        let sb_ty = Ty::Param {
            id: sb,
            name: "B".to_string(),
        };
        let a_item = iter_item_proj(sa_ty.clone());
        let b_item = iter_item_proj(sb_ty.clone());
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsMerge,
            "merge",
            vec![
                HirGenericParam {
                    id: sa,
                    name: "A".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
                },
                HirGenericParam {
                    id: sb,
                    name: "B".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
                },
            ],
            vec![
                (None, "first", sa_ty, false),
                (None, "second", sb_ty, false),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![a_item.clone()]),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`streams.merge` starts producer tasks".to_string(),
                    call_chain: vec!["streams.merge".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsMerge.def_id()) {
            sig.where_predicates = vec![
                HirWherePredicate::Equal {
                    lhs: a_item.clone(),
                    rhs: b_item,
                },
                HirWherePredicate::Bound {
                    ty: a_item,
                    trait_def: WellKnown::Send.def_id(),
                },
            ];
        }

        // streams.merge<S: Iterable & Send>(_ sources: [S]) -> Stream<S.Iter.Item> where S.Iter.Item: Send
        let sm = self.alloc_type_param();
        let sm_ty = Ty::Param {
            id: sm,
            name: "S".to_string(),
        };
        let sm_item = iter_item_proj(sm_ty.clone());
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsMergeCollection,
            "merge",
            vec![HirGenericParam {
                id: sm,
                name: "S".to_string(),
                bounds: vec![WellKnown::Iterable.def_id(), WellKnown::Send.def_id()],
            }],
            vec![(None, "sources", Ty::array(sm_ty), false)],
            Ty::well_known_opaque(WellKnown::Stream, vec![sm_item.clone()]),
            vec![ParamSummary::default()],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`streams.merge` starts producer tasks".to_string(),
                    call_chain: vec!["streams.merge".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamsMergeCollection.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: sm_item,
                trait_def: WellKnown::Send.def_id(),
            }];
        }

        // streams.worklist<T: Send, U: Send>(seeds: [T], limit: Int = 0, maxInFlight: Int = 0, _ worker: (T, Feeder<T>) -> U) -> Stream<U>
        let zero_int = ConstValue::Int {
            kind: IntKind::Int,
            value: 0,
        };
        let wl_exit = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "`streams.worklist` spawns concurrent worker tasks".to_string(),
                call_chain: vec!["streams.worklist".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        let wl_t = self.alloc_type_param();
        let wl_u = self.alloc_type_param();
        let wl_t_ty = Ty::Param {
            id: wl_t,
            name: "T".to_string(),
        };
        let wl_u_ty = Ty::Param {
            id: wl_u,
            name: "U".to_string(),
        };
        let wl_feeder_ty = Ty::well_known_opaque(WellKnown::Feeder, vec![wl_t_ty.clone()]);
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsWorklist,
            "worklist",
            vec![
                HirGenericParam {
                    id: wl_t,
                    name: "T".to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                },
                HirGenericParam {
                    id: wl_u,
                    name: "U".to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                },
            ],
            vec![
                (Some("seeds"), "seeds", Ty::array(wl_t_ty.clone()), false),
                (Some("limit"), "limit", Ty::int(), false),
                (Some("maxInFlight"), "maxInFlight", Ty::int(), false),
                (
                    None,
                    "worker",
                    Ty::func(vec![wl_t_ty, wl_feeder_ty], wl_u_ty.clone()),
                    false,
                ),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![wl_u_ty]),
            vec![
                ParamSummary::default(),
                ParamSummary::default(),
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`streams.worklist` runs worker concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            wl_exit.clone(),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsWorklist.def_id()) {
            sig.params[1].default_const = Some(zero_int.clone());
            sig.params[2].default_const = Some(zero_int.clone());
        }

        // streams.worklist<T: Send, K: Hashable & Send, U: Send>(seeds: [T], dedupBy: (T) -> K, limit: Int = 0, maxInFlight: Int = 0, _ worker: (T, Feeder<T>) -> U) -> Stream<U>
        let wld_t = self.alloc_type_param();
        let wld_k = self.alloc_type_param();
        let wld_u = self.alloc_type_param();
        let wld_t_ty = Ty::Param {
            id: wld_t,
            name: "T".to_string(),
        };
        let wld_k_ty = Ty::Param {
            id: wld_k,
            name: "K".to_string(),
        };
        let wld_u_ty = Ty::Param {
            id: wld_u,
            name: "U".to_string(),
        };
        let wld_feeder_ty = Ty::well_known_opaque(WellKnown::Feeder, vec![wld_t_ty.clone()]);
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsWorklistDedup,
            "worklist",
            vec![
                HirGenericParam {
                    id: wld_t,
                    name: "T".to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                },
                HirGenericParam {
                    id: wld_k,
                    name: "K".to_string(),
                    bounds: vec![WellKnown::Hashable.def_id(), WellKnown::Send.def_id()],
                },
                HirGenericParam {
                    id: wld_u,
                    name: "U".to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                },
            ],
            vec![
                (Some("seeds"), "seeds", Ty::array(wld_t_ty.clone()), false),
                (
                    Some("dedupBy"),
                    "dedupBy",
                    Ty::func(vec![wld_t_ty.clone()], wld_k_ty),
                    false,
                ),
                (Some("limit"), "limit", Ty::int(), false),
                (Some("maxInFlight"), "maxInFlight", Ty::int(), false),
                (
                    None,
                    "worker",
                    Ty::func(vec![wld_t_ty, wld_feeder_ty], wld_u_ty.clone()),
                    false,
                ),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![wld_u_ty]),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`streams.worklist` runs dedupBy concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
                ParamSummary::default(),
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`streams.worklist` runs worker concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            wl_exit,
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamsWorklistDedup.def_id())
        {
            sig.params[2].default_const = Some(zero_int.clone());
            sig.params[3].default_const = Some(zero_int);
        }

        // streams.chain<A: Iterable, B: Iterable>(_ a: A, _ b: B) -> Stream<A.Iter.Item>
        // where A.Iter.Item == B.Iter.Item
        let ca = self.alloc_type_param();
        let cb = self.alloc_type_param();
        let ca_ty = Ty::Param {
            id: ca,
            name: "A".to_string(),
        };
        let cb_ty = Ty::Param {
            id: cb,
            name: "B".to_string(),
        };
        let ca_item = iter_item_proj(ca_ty.clone());
        let cb_item = iter_item_proj(cb_ty.clone());
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsChain,
            "chain",
            vec![
                HirGenericParam {
                    id: ca,
                    name: "A".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id()],
                },
                HirGenericParam {
                    id: cb,
                    name: "B".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id()],
                },
            ],
            vec![
                (None, "first", ca_ty, false),
                (None, "second", cb_ty, false),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![ca_item.clone()]),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamsChain.def_id()) {
            sig.where_predicates = vec![HirWherePredicate::Equal {
                lhs: ca_item,
                rhs: cb_item,
            }];
        }

        // streams.zip<A: Iterable, B: Iterable>(_ a: A, _ b: B) -> Stream<(A.Iter.Item, B.Iter.Item)>
        let za = self.alloc_type_param();
        let zb = self.alloc_type_param();
        let za_ty = Ty::Param {
            id: za,
            name: "A".to_string(),
        };
        let zb_ty = Ty::Param {
            id: zb,
            name: "B".to_string(),
        };
        let za_item = iter_item_proj(za_ty.clone());
        let zb_item = iter_item_proj(zb_ty.clone());
        self.seed_std_fn(
            ModuleId::STD_STREAMS,
            WellKnown::StreamsZip,
            "zip",
            vec![
                HirGenericParam {
                    id: za,
                    name: "A".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id()],
                },
                HirGenericParam {
                    id: zb,
                    name: "B".to_string(),
                    bounds: vec![WellKnown::Iterable.def_id()],
                },
            ],
            vec![
                (None, "first", za_ty, false),
                (None, "second", zb_ty, false),
            ],
            Ty::well_known_opaque(
                WellKnown::Stream,
                vec![Ty::Tuple(vec![
                    TupleFieldTy {
                        label: None,
                        ty: za_item,
                    },
                    TupleFieldTy {
                        label: None,
                        ty: zb_item,
                    },
                ])],
            ),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn seed_owner_method(
        &mut self,
        owner_wk: WellKnown,
        method_wk: WellKnown,
        name: &str,
        is_static: bool,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool, Option<ConstValue>)>,
        ret_ty: Ty,
        cb_summaries: Vec<ParamSummary>,
        exit_summary: ExitEffectSummary,
    ) {
        let owner_def = owner_wk.def_id();
        let def_id = method_wk.def_id();
        let key = CallableKey::new(
            name,
            params
                .iter()
                .map(|(l, _, _, _, _)| l.map(ToString::to_string))
                .collect(),
        );
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            if is_static {
                DefKind::StaticMethod
            } else {
                DefKind::InherentMethod
            },
            Span::DUMMY,
        );
        let param_sigs: Vec<ParamSig> = params
            .into_iter()
            .map(|(l, n, ty, is_sending, default_const)| ParamSig {
                ext_label: l.map(ToString::to_string),
                int_name: n.to_string(),
                ty,
                is_sending,
                is_variadic: false,
                default_expr: None,
                default_const,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                kind: if is_static {
                    FuncKind::StaticMethod
                } else {
                    FuncKind::InherentMethod
                },
                name: name.to_string(),
                callable_key: key,
                vis: Vis::Pub,
                is_test: false,
                is_static,
                owner_def: Some(owner_def),
                owner_ty: None,
                trait_def: None,
                impl_id: None,
                generics,
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        self.callback_summaries.insert(def_id, cb_summaries);
        self.exit_summaries.insert(def_id, exit_summary);
        self.inherent_methods
            .entry(owner_def)
            .or_default()
            .push(def_id);
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn seed_builtin_method(
        &mut self,
        bucket: &'static str,
        method_wk: WellKnown,
        name: &str,
        generics: Vec<HirGenericParam>,
        params: Vec<(Option<&str>, &str, Ty, bool, Option<ConstValue>)>,
        ret_ty: Ty,
        cb_summaries: Vec<ParamSummary>,
        exit_summary: ExitEffectSummary,
    ) {
        let def_id = method_wk.def_id();
        let key = CallableKey::new(
            name,
            params
                .iter()
                .map(|(l, _, _, _, _)| l.map(ToString::to_string))
                .collect(),
        );
        self.register_def(
            def_id,
            ModuleId::PRELUDE,
            PackageId::STD,
            name,
            Vis::Pub,
            DefKind::InherentMethod,
            Span::DUMMY,
        );
        let param_sigs: Vec<ParamSig> = params
            .into_iter()
            .map(|(l, n, ty, is_sending, default_const)| ParamSig {
                ext_label: l.map(ToString::to_string),
                int_name: n.to_string(),
                ty,
                is_sending,
                is_variadic: false,
                default_expr: None,
                default_const,
                span: Span::DUMMY,
            })
            .collect();
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id: ModuleId::PRELUDE,
                package_id: PackageId::STD,
                kind: FuncKind::InherentMethod,
                name: name.to_string(),
                callable_key: key,
                vis: Vis::Pub,
                is_test: false,
                is_static: false,
                owner_def: None,
                owner_ty: None,
                trait_def: None,
                impl_id: None,
                generics,
                where_predicates: vec![],
                params: param_sigs,
                ret_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        self.callback_summaries.insert(def_id, cb_summaries);
        self.exit_summaries.insert(def_id, exit_summary);
        self.builtin_methods.entry(bucket).or_default().push(def_id);
    }

    fn seed_builtin_methods(&mut self) {
        // Scope.spawn(_ work: () -> Void)
        self.seed_owner_method(
            WellKnown::Scope,
            WellKnown::ScopeSpawnMethod,
            "spawn",
            false,
            vec![],
            vec![(None, "work", Ty::func(vec![], Ty::Void), false, None)],
            Ty::Void,
            vec![ParamSummary {
                escapes: true,
                crosses_task: true,
                max_invocations: MaxInvocations::ZeroOrOne,
                trace: vec!["`scope.spawn` runs on a child task".to_string()],
                ..ParamSummary::default()
            }],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`scope.spawn` starts a child task".to_string(),
                    call_chain: vec!["Scope.spawn".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        // Scope.serve<State, E: Send>(_ service: Service<State>, _ makeState: () -> Result<State, E>) -> Result<Void, StartupError<E>>
        let s_state = self.alloc_type_param();
        let s_err = self.alloc_type_param();
        let state_ty = Ty::Param {
            id: s_state,
            name: "State".to_string(),
        };
        let err_ty = Ty::Param {
            id: s_err,
            name: "E".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Scope,
            WellKnown::ScopeServeMethod,
            "serve",
            false,
            vec![
                HirGenericParam {
                    id: s_state,
                    name: "State".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: s_err,
                    name: "E".to_string(),
                    bounds: vec![WellKnown::Send.def_id()],
                },
            ],
            vec![
                (
                    None,
                    "service",
                    Ty::well_known_opaque(WellKnown::Service, vec![state_ty.clone()]),
                    false,
                    None,
                ),
                (
                    None,
                    "makeState",
                    Ty::func(vec![], Ty::result(state_ty, err_ty.clone())),
                    false,
                    None,
                ),
            ],
            Ty::result(
                Ty::Void,
                Ty::well_known_enum(WellKnown::StartupError, vec![err_ty]),
            ),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::ZeroOrOne,
                    trace: vec![
                        "`scope.serve` runs the service factory on the owner task".to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_park: true,
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`scope.serve` starts a service owner task and waits for readiness"
                        .to_string(),
                    call_chain: vec!["Scope.serve".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // Service<State>.call<R: Send>(_ work: (State) -> R) -> Result<R, ServiceError>
        let svc_state_tp = self.opaques[&WellKnown::Service.def_id()].generics[0].id;
        let svc_state_ty = Ty::Param {
            id: svc_state_tp,
            name: "State".to_string(),
        };
        let r_tp = self.alloc_type_param();
        let r_ty = Ty::Param {
            id: r_tp,
            name: "R".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Service,
            WellKnown::ServiceCallMethod,
            "call",
            false,
            vec![HirGenericParam {
                id: r_tp,
                name: "R".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![(
                None,
                "work",
                Ty::func(vec![svc_state_ty], r_ty.clone()),
                false,
                None,
            )],
            Ty::result(r_ty, Ty::well_known_enum(WellKnown::ServiceError, vec![])),
            vec![ParamSummary {
                escapes: true,
                crosses_task: true,
                max_invocations: MaxInvocations::ZeroOrOne,
                trace: vec!["`Service.call` submits closure to the owner task".to_string()],
                ..ParamSummary::default()
            }],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Service.call` waits for mailbox capacity and reply".to_string(),
                    call_chain: vec!["Service.call".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // Atomic<Int> methods: read(), add(_:), fetchAdd(_:)
        let atomic_safe = ExitEffectSummary {
            audited_safe: true,
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Atomic,
            WellKnown::AtomicReadMethod,
            "read",
            false,
            vec![],
            vec![],
            Ty::int(),
            vec![],
            atomic_safe.clone(),
        );
        self.seed_owner_method(
            WellKnown::Atomic,
            WellKnown::AtomicAddMethod,
            "add",
            false,
            vec![],
            vec![(None, "delta", Ty::int(), false, None)],
            Ty::int(),
            vec![ParamSummary::default()],
            atomic_safe.clone(),
        );
        self.seed_owner_method(
            WellKnown::Atomic,
            WellKnown::AtomicFetchAddMethod,
            "fetchAdd",
            false,
            vec![],
            vec![(None, "delta", Ty::int(), false, None)],
            Ty::int(),
            vec![ParamSummary::default()],
            atomic_safe,
        );

        // Mutex<T>: read(), update(_:), withLock(_:), unlock()
        let mtx_t_tp = self.opaques[&WellKnown::Mutex.def_id()].generics[0].id;
        let mtx_t = Ty::Param {
            id: mtx_t_tp,
            name: "T".to_string(),
        };
        let mtx_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "acquiring a `Mutex` can park".to_string(),
                call_chain: vec!["Mutex.lock".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Mutex,
            WellKnown::MutexReadMethod,
            "read",
            false,
            vec![],
            vec![],
            mtx_t.clone(),
            vec![],
            mtx_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Mutex,
            WellKnown::MutexUpdateMethod,
            "update",
            false,
            vec![],
            vec![(
                None,
                "transform",
                Ty::func(vec![mtx_t.clone()], mtx_t.clone()),
                false,
                None,
            )],
            mtx_t.clone(),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            mtx_park.clone(),
        );
        let mtx_r_tp = self.alloc_type_param();
        let mtx_r = Ty::Param {
            id: mtx_r_tp,
            name: "R".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Mutex,
            WellKnown::MutexWithLockMethod,
            "withLock",
            false,
            vec![HirGenericParam {
                id: mtx_r_tp,
                name: "R".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "body",
                Ty::func(
                    vec![mtx_t.clone()],
                    Ty::Tuple(vec![
                        TupleFieldTy {
                            label: None,
                            ty: mtx_t,
                        },
                        TupleFieldTy {
                            label: None,
                            ty: mtx_r.clone(),
                        },
                    ]),
                ),
                false,
                None,
            )],
            mtx_r,
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            mtx_park,
        );
        self.seed_owner_method(
            WellKnown::Mutex,
            WellKnown::MutexUnlockMethod,
            "unlock",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            },
        );

        // Semaphore: acquire(), tryAcquire(), release(), withPermit(_:), tryWithPermit(_:)
        self.seed_owner_method(
            WellKnown::Semaphore,
            WellKnown::SemaphoreAcquireMethod,
            "acquire",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Semaphore.acquire` can park waiting for a permit".to_string(),
                    call_chain: vec!["Semaphore.acquire".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        self.seed_owner_method(
            WellKnown::Semaphore,
            WellKnown::SemaphoreTryAcquireMethod,
            "tryAcquire",
            false,
            vec![],
            vec![],
            Ty::well_known_enum(WellKnown::PermitAttempt, vec![]),
            vec![],
            ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            },
        );
        self.seed_owner_method(
            WellKnown::Semaphore,
            WellKnown::SemaphoreReleaseMethod,
            "release",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            ExitEffectSummary {
                audited_safe: true,
                ..ExitEffectSummary::default()
            },
        );
        let sem_t = self.alloc_type_param();
        let sem_ty = Ty::Param {
            id: sem_t,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Semaphore,
            WellKnown::SemaphoreWithPermitMethod,
            "withPermit",
            false,
            vec![HirGenericParam {
                id: sem_t,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![(None, "work", Ty::func(vec![], sem_ty.clone()), false, None)],
            sem_ty,
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Semaphore.withPermit` can park acquiring a permit".to_string(),
                    call_chain: vec!["Semaphore.withPermit".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        let sem_t2 = self.alloc_type_param();
        let sem_ty2 = Ty::Param {
            id: sem_t2,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Semaphore,
            WellKnown::SemaphoreTryWithPermitMethod,
            "tryWithPermit",
            false,
            vec![HirGenericParam {
                id: sem_t2,
                name: "T".to_string(),
                bounds: vec![],
            }],
            vec![(None, "work", Ty::func(vec![], sem_ty2.clone()), false, None)],
            Ty::optional(sem_ty2),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );

        // Cancellation: cancel(), isCancelled() (NO `reset()` per `guide/src/green-threads.md#cancellation-boundaries-with-taskscancellation`)
        let cancel_safe = ExitEffectSummary {
            audited_safe: true,
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Cancellation,
            WellKnown::CancellationCancelMethod,
            "cancel",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            cancel_safe.clone(),
        );
        self.seed_owner_method(
            WellKnown::Cancellation,
            WellKnown::CancellationIsCancelledMethod,
            "isCancelled",
            false,
            vec![],
            vec![],
            Ty::Bool,
            vec![],
            cancel_safe,
        );

        // Hasher: combine<T: Hashable>(_ value: T), finish() -> Int
        let h_tp = self.alloc_type_param();
        self.seed_owner_method(
            WellKnown::Hasher,
            WellKnown::HasherCombineMethod,
            "combine",
            false,
            vec![HirGenericParam {
                id: h_tp,
                name: "T".to_string(),
                bounds: vec![WellKnown::Hashable.def_id()],
            }],
            vec![(
                None,
                "value",
                Ty::Param {
                    id: h_tp,
                    name: "T".to_string(),
                },
                false,
                None,
            )],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::Hasher,
            WellKnown::HasherFinishMethod,
            "finish",
            false,
            vec![],
            vec![],
            Ty::int(),
            vec![],
            ExitEffectSummary::default(),
        );

        // Utf8View.toArray() -> [UInt8], ScalarView.toArray() -> [UnicodeScalar]
        self.seed_owner_method(
            WellKnown::Utf8View,
            WellKnown::Utf8ViewToArrayMethod,
            "toArray",
            false,
            vec![],
            vec![],
            Ty::array(Ty::u8()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::ScalarView,
            WellKnown::ScalarViewToArrayMethod,
            "toArray",
            false,
            vec![],
            vec![],
            Ty::array(Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![])),
            vec![],
            ExitEffectSummary::default(),
        );

        // tasks.Pool: limit() -> Int
        let audited_safe_exit = ExitEffectSummary {
            audited_safe: true,
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Pool,
            WellKnown::PoolLimitMethod,
            "limit",
            false,
            vec![],
            vec![],
            Ty::int(),
            vec![],
            audited_safe_exit.clone(),
        );

        // streams.Feeder<T>: push(_:) -> Bool, pushAll(_:) -> Void, close() -> Void
        let fd_t_tp = self.opaques[&WellKnown::Feeder.def_id()].generics[0].id;
        let fd_t = Ty::Param {
            id: fd_t_tp,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Feeder,
            WellKnown::FeederPushMethod,
            "push",
            false,
            vec![],
            vec![(None, "item", fd_t.clone(), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::Feeder,
            WellKnown::FeederPushAllMethod,
            "pushAll",
            false,
            vec![],
            vec![(None, "items", Ty::array(fd_t), false, None)],
            Ty::Void,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::Feeder,
            WellKnown::FeederCloseMethod,
            "close",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            audited_safe_exit.clone(),
        );

        // Range<T>.stream() -> Stream<T> and ClosedRange<T>.stream() -> Stream<T> (pure lazy wrappers)
        let range_t_tp = self.opaques[&WellKnown::Range.def_id()].generics[0].id;
        let range_t = Ty::Param {
            id: range_t_tp,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Range,
            WellKnown::RangeStreamMethod,
            "stream",
            false,
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![range_t]),
            vec![],
            audited_safe_exit.clone(),
        );
        let crange_t_tp = self.opaques[&WellKnown::ClosedRange.def_id()].generics[0].id;
        let crange_t = Ty::Param {
            id: crange_t_tp,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::ClosedRange,
            WellKnown::ClosedRangeStreamMethod,
            "stream",
            false,
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![crange_t]),
            vec![],
            audited_safe_exit.clone(),
        );

        // Stream<T>: buffer(capacity:), latest(), map(_:), filter(_:), parMap(limit:maxInFlight:_:),
        // parMapOrdered(limit:maxInFlight:_:), parReduce(limit:identity:fold:merge:), parEach(limit:_:),
        // batched(size:flushAfterMs:), stream(), toArray()
        let str_t_tp = self.opaques[&WellKnown::Stream.def_id()].generics[0].id;
        let str_t = Ty::Param {
            id: str_t_tp,
            name: "T".to_string(),
        };
        let stream_spawn = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "concurrent stream stage spawns child tasks".to_string(),
                call_chain: vec!["Stream".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamBufferMethod,
            "buffer",
            false,
            vec![],
            vec![(Some("capacity"), "capacity", Ty::int(), false, None)],
            Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            vec![ParamSummary::default()],
            stream_spawn.clone(),
        );
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamLatestMethod,
            "latest",
            false,
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            vec![],
            stream_spawn.clone(),
        );
        let sm_u = self.alloc_type_param();
        let sm_u_ty = Ty::Param {
            id: sm_u,
            name: "U".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamMapMethod,
            "map",
            false,
            vec![HirGenericParam {
                id: sm_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![str_t.clone()], sm_u_ty.clone()),
                false,
                None,
            )],
            Ty::well_known_opaque(WellKnown::Stream, vec![sm_u_ty]),
            vec![ParamSummary {
                escapes: true,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamFilterMethod,
            "filter",
            false,
            vec![],
            vec![(
                None,
                "predicate",
                Ty::func(vec![str_t.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            vec![ParamSummary {
                escapes: true,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        let spm_u = self.alloc_type_param();
        let spm_u_ty = Ty::Param {
            id: spm_u,
            name: "U".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamParMapMethod,
            "parMap",
            false,
            vec![HirGenericParam {
                id: spm_u,
                name: "U".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    Some("maxInFlight"),
                    "maxInFlight",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "transform",
                    Ty::func(vec![str_t.clone()], spm_u_ty.clone()),
                    false,
                    None,
                ),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![spm_u_ty]),
            vec![
                ParamSummary::default(),
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Stream.parMap` runs transform concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            stream_spawn.clone(),
        );
        let spmo_u = self.alloc_type_param();
        let spmo_u_ty = Ty::Param {
            id: spmo_u,
            name: "U".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamParMapOrderedMethod,
            "parMapOrdered",
            false,
            vec![HirGenericParam {
                id: spmo_u,
                name: "U".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    Some("maxInFlight"),
                    "maxInFlight",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "transform",
                    Ty::func(vec![str_t.clone()], spmo_u_ty.clone()),
                    false,
                    None,
                ),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![spmo_u_ty]),
            vec![
                ParamSummary::default(),
                ParamSummary::default(),
                ParamSummary {
                    escapes: true,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Stream.parMapOrdered` runs transform concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            stream_spawn.clone(),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamParMapOrderedMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: str_t.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        // Fallible stream pipeline combinators on `Stream<Result<Ok, E>>`:
        // `tryMap(_:)`, `tryParMap(limit:maxInFlight:_:)`, `tryParMapOrdered(limit:maxInFlight:_:)`.
        let stm_u = self.alloc_type_param();
        let stm_ok = self.alloc_type_param();
        let stm_err = self.alloc_type_param();
        let stm_u_ty = Ty::Param {
            id: stm_u,
            name: "U".to_string(),
        };
        let stm_ok_ty = Ty::Param {
            id: stm_ok,
            name: "Ok".to_string(),
        };
        let stm_err_ty = Ty::Param {
            id: stm_err,
            name: "E".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamTryMapMethod,
            "tryMap",
            false,
            vec![
                HirGenericParam {
                    id: stm_u,
                    name: "U".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: stm_ok,
                    name: "Ok".to_string(),
                    bounds: vec![],
                },
                HirGenericParam {
                    id: stm_err,
                    name: "E".to_string(),
                    bounds: vec![],
                },
            ],
            vec![(
                None,
                "transform",
                Ty::func(
                    vec![stm_ok_ty.clone()],
                    Ty::result(stm_u_ty.clone(), stm_err_ty.clone()),
                ),
                false,
                None,
            )],
            Ty::well_known_opaque(
                WellKnown::Stream,
                vec![Ty::result(stm_u_ty, stm_err_ty.clone())],
            ),
            vec![ParamSummary {
                escapes: true,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        if let Some(sig) = self.funcs.get_mut(&WellKnown::StreamTryMapMethod.def_id()) {
            sig.owner_ty = Some(Ty::well_known_opaque(
                WellKnown::Stream,
                vec![Ty::result(stm_ok_ty, stm_err_ty)],
            ));
        }
        for (wk, name) in [
            (WellKnown::StreamTryParMapMethod, "tryParMap"),
            (WellKnown::StreamTryParMapOrderedMethod, "tryParMapOrdered"),
        ] {
            let u = self.alloc_type_param();
            let ok = self.alloc_type_param();
            let err = self.alloc_type_param();
            let u_ty = Ty::Param {
                id: u,
                name: "U".to_string(),
            };
            let ok_ty = Ty::Param {
                id: ok,
                name: "Ok".to_string(),
            };
            let err_ty = Ty::Param {
                id: err,
                name: "E".to_string(),
            };
            self.seed_owner_method(
                WellKnown::Stream,
                wk,
                name,
                false,
                vec![
                    HirGenericParam {
                        id: u,
                        name: "U".to_string(),
                        bounds: vec![WellKnown::Send.def_id()],
                    },
                    HirGenericParam {
                        id: ok,
                        name: "Ok".to_string(),
                        bounds: vec![WellKnown::Send.def_id()],
                    },
                    HirGenericParam {
                        id: err,
                        name: "E".to_string(),
                        bounds: vec![WellKnown::Send.def_id()],
                    },
                ],
                vec![
                    (
                        Some("limit"),
                        "limit",
                        Ty::int(),
                        false,
                        Some(ConstValue::Int {
                            kind: IntKind::Int,
                            value: 0,
                        }),
                    ),
                    (
                        Some("maxInFlight"),
                        "maxInFlight",
                        Ty::int(),
                        false,
                        Some(ConstValue::Int {
                            kind: IntKind::Int,
                            value: 0,
                        }),
                    ),
                    (
                        None,
                        "transform",
                        Ty::func(
                            vec![ok_ty.clone()],
                            Ty::result(u_ty.clone(), err_ty.clone()),
                        ),
                        false,
                        None,
                    ),
                ],
                Ty::well_known_opaque(WellKnown::Stream, vec![Ty::result(u_ty, err_ty.clone())]),
                vec![
                    ParamSummary::default(),
                    ParamSummary::default(),
                    ParamSummary {
                        escapes: true,
                        crosses_task: true,
                        max_invocations: MaxInvocations::Many,
                        trace: vec![format!(
                            "`Stream.{name}` runs transform concurrently across worker tasks"
                        )],
                        ..ParamSummary::default()
                    },
                ],
                stream_spawn.clone(),
            );
            if let Some(sig) = self.funcs.get_mut(&wk.def_id()) {
                sig.owner_ty = Some(Ty::well_known_opaque(
                    WellKnown::Stream,
                    vec![Ty::result(ok_ty, err_ty)],
                ));
            }
        }
        let spr_acc = self.alloc_type_param();
        let spr_acc_ty = Ty::Param {
            id: spr_acc,
            name: "Acc".to_string(),
        };
        let spr_cb = ParamSummary {
            escapes: true,
            crosses_task: true,
            max_invocations: MaxInvocations::Many,
            trace: vec![
                "`Stream.parReduce` runs reduction closure concurrently across worker tasks"
                    .to_string(),
            ],
            ..ParamSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamParReduceMethod,
            "parReduce",
            false,
            vec![HirGenericParam {
                id: spr_acc,
                name: "Acc".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    Some("identity"),
                    "identity",
                    Ty::func(vec![], spr_acc_ty.clone()),
                    false,
                    None,
                ),
                (
                    Some("fold"),
                    "fold",
                    Ty::func(vec![spr_acc_ty.clone(), str_t.clone()], spr_acc_ty.clone()),
                    false,
                    None,
                ),
                (
                    Some("merge"),
                    "merge",
                    Ty::func(
                        vec![spr_acc_ty.clone(), spr_acc_ty.clone()],
                        spr_acc_ty.clone(),
                    ),
                    false,
                    None,
                ),
            ],
            spr_acc_ty,
            vec![
                ParamSummary::default(),
                spr_cb.clone(),
                spr_cb.clone(),
                spr_cb,
            ],
            stream_spawn.clone(),
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::StreamParReduceMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: str_t.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamBatchedMethod,
            "batched",
            false,
            vec![],
            vec![
                (Some("size"), "size", Ty::int(), false, None),
                (
                    Some("flushAfterMs"),
                    "flushAfterMs",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
            ],
            Ty::well_known_opaque(WellKnown::Stream, vec![Ty::array(str_t.clone())]),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Stream.batched` may wait for a flush timeout".to_string(),
                    call_chain: vec!["Stream.batched".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamStreamMethod,
            "stream",
            false,
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![str_t.clone()]),
            vec![],
            audited_safe_exit.clone(),
        );
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamParEachMethod,
            "parEach",
            false,
            vec![],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "body",
                    Ty::func(vec![str_t.clone()], Ty::Void),
                    false,
                    None,
                ),
            ],
            Ty::Void,
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Stream.parEach` runs body concurrently across worker tasks".to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            stream_spawn,
        );
        self.seed_owner_method(
            WellKnown::Stream,
            WellKnown::StreamToArrayMethod,
            "toArray",
            false,
            vec![],
            vec![],
            Ty::array(str_t),
            vec![],
            ExitEffectSummary::default(),
        );

        // Channel<T>.send(_ value: sending T) -> Result<Void, SendError>
        let ch_t_tp = self.opaques[&WellKnown::Channel.def_id()].generics[0].id;
        let ch_t = Ty::Param {
            id: ch_t_tp,
            name: "T".to_string(),
        };
        self.seed_owner_method(
            WellKnown::Channel,
            WellKnown::ChannelSendMethod,
            "send",
            false,
            vec![],
            vec![(None, "value", ch_t.clone(), true, None)],
            Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::SendError, vec![])),
            vec![ParamSummary::default()],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Channel.send` can park waiting for buffer space".to_string(),
                    call_chain: vec!["Channel.send".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        self.seed_owner_method(
            WellKnown::Channel,
            WellKnown::ChannelRecvMethod,
            "recv",
            false,
            vec![],
            vec![],
            Ty::optional(ch_t),
            vec![],
            ExitEffectSummary {
                can_park: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::Parks,
                    detail: "`Channel.recv` can park waiting for an item".to_string(),
                    call_chain: vec!["Channel.recv".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );

        // Socket, Listener, File & Reader I/O methods (I/O waits park; close/localPort are exit-safe)
        let sock_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "socket I/O can suspend the task".to_string(),
                call_chain: vec!["Socket.io".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        let io_close_safe = ExitEffectSummary {
            audited_safe: true,
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketConnectMethod,
            "connect",
            true,
            vec![],
            vec![(None, "address", Ty::String, false, None)],
            Ty::result(
                Ty::well_known_opaque(WellKnown::Socket, vec![]),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![ParamSummary::default()],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketReadMethod,
            "read",
            false,
            vec![],
            vec![(Some("maxBytes"), "maxBytes", Ty::int(), false, None)],
            Ty::result(
                Ty::array(Ty::u8()),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![ParamSummary::default()],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketReadByteMethod,
            "readByte",
            false,
            vec![],
            vec![],
            Ty::result(Ty::int(), Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketReadLineMethod,
            "readLine",
            false,
            vec![],
            vec![],
            Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketWriteAllMethod,
            "writeAll",
            false,
            vec![],
            vec![(None, "text", Ty::String, false, None)],
            Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![ParamSummary::default()],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketWriteBytesMethod,
            "writeBytes",
            false,
            vec![],
            vec![(None, "bytes", Ty::array(Ty::u8()), false, None)],
            Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![ParamSummary::default()],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Socket,
            WellKnown::SocketCloseMethod,
            "close",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            io_close_safe.clone(),
        );

        // Listener: bind(_:), accept(), localPort(), connections(), close()
        self.seed_owner_method(
            WellKnown::Listener,
            WellKnown::ListenerBindMethod,
            "bind",
            true,
            vec![],
            vec![(None, "address", Ty::String, false, None)],
            Ty::result(
                Ty::well_known_opaque(WellKnown::Listener, vec![]),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![ParamSummary::default()],
            sock_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Listener,
            WellKnown::ListenerAcceptMethod,
            "accept",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::well_known_opaque(WellKnown::Socket, vec![]),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![],
            sock_park,
        );
        self.seed_owner_method(
            WellKnown::Listener,
            WellKnown::ListenerLocalPortMethod,
            "localPort",
            false,
            vec![],
            vec![],
            Ty::int(),
            vec![],
            io_close_safe.clone(),
        );
        self.seed_owner_method(
            WellKnown::Listener,
            WellKnown::ListenerConnectionsMethod,
            "connections",
            false,
            vec![],
            vec![],
            Ty::well_known_opaque(
                WellKnown::Stream,
                vec![Ty::well_known_opaque(WellKnown::Socket, vec![])],
            ),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_owner_method(
            WellKnown::Listener,
            WellKnown::ListenerCloseMethod,
            "close",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            io_close_safe.clone(),
        );

        let file_park = ExitEffectSummary {
            can_park: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::Parks,
                detail: "file I/O can suspend the task".to_string(),
                call_chain: vec!["File.io".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileOpenMethod,
            "open",
            true,
            vec![],
            vec![(None, "path", Ty::String, false, None)],
            Ty::result(
                Ty::well_known_opaque(WellKnown::File, vec![]),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![ParamSummary::default()],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileReadLineMethod,
            "readLine",
            false,
            vec![],
            vec![],
            Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileReadAllMethod,
            "readAll",
            false,
            vec![],
            vec![],
            Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileWriteAllMethod,
            "writeAll",
            false,
            vec![],
            vec![(None, "text", Ty::String, false, None)],
            Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![ParamSummary::default()],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileWriteBytesMethod,
            "writeBytes",
            false,
            vec![],
            vec![(None, "bytes", Ty::array(Ty::u8()), false, None)],
            Ty::result(Ty::Void, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![ParamSummary::default()],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileReaderMethod,
            "reader",
            false,
            vec![],
            vec![],
            Ty::result(
                Ty::well_known_opaque(WellKnown::Reader, vec![]),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::File,
            WellKnown::FileCloseMethod,
            "close",
            false,
            vec![],
            vec![],
            Ty::Void,
            vec![],
            io_close_safe,
        );
        self.seed_owner_method(
            WellKnown::Reader,
            WellKnown::ReaderReadLineMethod,
            "readLine",
            false,
            vec![],
            vec![],
            Ty::result(Ty::String, Ty::well_known_enum(WellKnown::IOError, vec![])),
            vec![],
            file_park.clone(),
        );
        self.seed_owner_method(
            WellKnown::Reader,
            WellKnown::ReaderReadBytesMethod,
            "readBytes",
            false,
            vec![],
            vec![(Some("maxBytes"), "maxBytes", Ty::int(), false, None)],
            Ty::result(
                Ty::array(Ty::u8()),
                Ty::well_known_enum(WellKnown::IOError, vec![]),
            ),
            vec![ParamSummary::default()],
            file_park,
        );

        // ---- Built-in Array<T> methods ----
        // Use a dedicated receiver placeholder TypeParamId(0) or handle specially in infer.rs.
        // We seed canonical DefIds so callback/exit summaries work seamlessly by DefId!
        let arr_elem = Ty::Param {
            id: TypeParamId::new(0),
            name: "Element".to_string(),
        };
        let arr_u = self.alloc_type_param();
        let arr_u_ty = Ty::Param {
            id: arr_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayAppendingMethod,
            "appending",
            vec![],
            vec![(None, "value", arr_elem.clone(), false, None)],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayContainsMethod,
            "contains",
            vec![],
            vec![(None, "value", arr_elem.clone(), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayContainsWhereMethod,
            "contains",
            vec![],
            vec![(
                Some("where"),
                "predicate",
                Ty::func(vec![arr_elem.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::Bool,
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayForEachMethod,
            "forEach",
            vec![],
            vec![(
                None,
                "body",
                Ty::func(vec![arr_elem.clone()], Ty::Void),
                false,
                None,
            )],
            Ty::Void,
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayMapMethod,
            "map",
            vec![HirGenericParam {
                id: arr_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![arr_elem.clone()], arr_u_ty.clone()),
                false,
                None,
            )],
            Ty::array(arr_u_ty),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::Many,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        let pm_u = self.alloc_type_param();
        let pm_u_ty = Ty::Param {
            id: pm_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayParMapMethod,
            "parMap",
            vec![HirGenericParam {
                id: pm_u,
                name: "U".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "transform",
                    Ty::func(vec![arr_elem.clone()], pm_u_ty.clone()),
                    false,
                    None,
                ),
            ],
            Ty::array(pm_u_ty),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Array.parMap` runs transform concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parMap` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parMap".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        let pmo_u = self.alloc_type_param();
        let pmo_u_ty = Ty::Param {
            id: pmo_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayParMapOrderedMethod,
            "parMapOrdered",
            vec![HirGenericParam {
                id: pmo_u,
                name: "U".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "transform",
                    Ty::func(vec![arr_elem.clone()], pmo_u_ty.clone()),
                    false,
                    None,
                ),
            ],
            Ty::array(pmo_u_ty),
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Array.parMapOrdered` runs transform concurrently across worker tasks"
                            .to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parMapOrdered` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parMapOrdered".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::ArrayParMapOrderedMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: arr_elem.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        let apr_acc = self.alloc_type_param();
        let apr_acc_ty = Ty::Param {
            id: apr_acc,
            name: "Acc".to_string(),
        };
        let apr_cb = ParamSummary {
            escapes: false,
            crosses_task: true,
            max_invocations: MaxInvocations::Many,
            trace: vec![
                "`Array.parReduce` runs reduction closure concurrently across worker tasks"
                    .to_string(),
            ],
            ..ParamSummary::default()
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayParReduceMethod,
            "parReduce",
            vec![HirGenericParam {
                id: apr_acc,
                name: "Acc".to_string(),
                bounds: vec![WellKnown::Send.def_id()],
            }],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    Some("identity"),
                    "identity",
                    Ty::func(vec![], apr_acc_ty.clone()),
                    false,
                    None,
                ),
                (
                    Some("fold"),
                    "fold",
                    Ty::func(
                        vec![apr_acc_ty.clone(), arr_elem.clone()],
                        apr_acc_ty.clone(),
                    ),
                    false,
                    None,
                ),
                (
                    Some("merge"),
                    "merge",
                    Ty::func(
                        vec![apr_acc_ty.clone(), apr_acc_ty.clone()],
                        apr_acc_ty.clone(),
                    ),
                    false,
                    None,
                ),
            ],
            apr_acc_ty,
            vec![
                ParamSummary::default(),
                apr_cb.clone(),
                apr_cb.clone(),
                apr_cb,
            ],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parReduce` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parReduce".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        if let Some(sig) = self
            .funcs
            .get_mut(&WellKnown::ArrayParReduceMethod.def_id())
        {
            sig.where_predicates = vec![HirWherePredicate::Bound {
                ty: arr_elem.clone(),
                trait_def: WellKnown::Send.def_id(),
            }];
        }
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayParEachMethod,
            "parEach",
            vec![],
            vec![
                (
                    Some("limit"),
                    "limit",
                    Ty::int(),
                    false,
                    Some(ConstValue::Int {
                        kind: IntKind::Int,
                        value: 0,
                    }),
                ),
                (
                    None,
                    "body",
                    Ty::func(vec![arr_elem.clone()], Ty::Void),
                    false,
                    None,
                ),
            ],
            Ty::Void,
            vec![
                ParamSummary::default(),
                ParamSummary {
                    escapes: false,
                    crosses_task: true,
                    max_invocations: MaxInvocations::Many,
                    trace: vec![
                        "`Array.parEach` runs body concurrently across worker tasks".to_string(),
                    ],
                    ..ParamSummary::default()
                },
            ],
            ExitEffectSummary {
                can_spawn: true,
                reasons: vec![ExitViolationReason {
                    kind: ExitViolationKind::SpawnsChild,
                    detail: "`Array.parEach` spawns parallel worker tasks".to_string(),
                    call_chain: vec!["Array.parEach".to_string()],
                }],
                ..ExitEffectSummary::default()
            },
        );
        // Additional Array<T> Swift/Rust-style methods
        let sync_many = ParamSummary {
            escapes: false,
            crosses_task: false,
            max_invocations: MaxInvocations::Many,
            ..ParamSummary::default()
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayFilterMethod,
            "filter",
            vec![],
            vec![(
                None,
                "predicate",
                Ty::func(vec![arr_elem.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::array(arr_elem.clone()),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayGetMethod,
            "get",
            vec![],
            vec![(None, "index", Ty::int(), false, None)],
            Ty::optional(arr_elem.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArraySliceMethod,
            "slice",
            vec![],
            vec![(
                None,
                "range",
                Ty::well_known_opaque(WellKnown::Range, vec![Ty::int()]),
                false,
                None,
            )],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayAppendingContentsOfMethod,
            "appending",
            vec![],
            vec![(
                Some("contentsOf"),
                "other",
                Ty::array(arr_elem.clone()),
                false,
                None,
            )],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayInsertingAtMethod,
            "inserting",
            vec![],
            vec![
                (None, "value", arr_elem.clone(), false, None),
                (Some("at"), "index", Ty::int(), false, None),
            ],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayRemovingAtMethod,
            "removing",
            vec![],
            vec![(Some("at"), "index", Ty::int(), false, None)],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayRemovingFirstMethod,
            "removingFirst",
            vec![],
            vec![],
            Ty::array(arr_elem.clone()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayRemovingLastMethod,
            "removingLast",
            vec![],
            vec![],
            Ty::array(arr_elem.clone()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayReplacingAtWithMethod,
            "replacing",
            vec![],
            vec![
                (Some("at"), "index", Ty::int(), false, None),
                (Some("with"), "value", arr_elem.clone(), false, None),
            ],
            Ty::array(arr_elem.clone()),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayReversedMethod,
            "reversed",
            vec![],
            vec![],
            Ty::array(arr_elem.clone()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArraySortedMethod,
            "sorted",
            vec![],
            vec![],
            Ty::array(arr_elem.clone()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArraySortedByMethod,
            "sorted",
            vec![],
            vec![(
                Some("by"),
                "areInIncreasingOrder",
                Ty::func(vec![arr_elem.clone(), arr_elem.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::array(arr_elem.clone()),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        let cm_u = self.alloc_type_param();
        let cm_u_ty = Ty::Param {
            id: cm_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayCompactMapMethod,
            "compactMap",
            vec![HirGenericParam {
                id: cm_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![arr_elem.clone()], Ty::optional(cm_u_ty.clone())),
                false,
                None,
            )],
            Ty::array(cm_u_ty),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        let fm_u = self.alloc_type_param();
        let fm_u_ty = Ty::Param {
            id: fm_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayFlatMapMethod,
            "flatMap",
            vec![HirGenericParam {
                id: fm_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![arr_elem.clone()], Ty::array(fm_u_ty.clone())),
                false,
                None,
            )],
            Ty::array(fm_u_ty),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        let red_acc = self.alloc_type_param();
        let red_acc_ty = Ty::Param {
            id: red_acc,
            name: "Acc".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayReduceMethod,
            "reduce",
            vec![HirGenericParam {
                id: red_acc,
                name: "Acc".to_string(),
                bounds: vec![],
            }],
            vec![
                (None, "initial", red_acc_ty.clone(), false, None),
                (
                    None,
                    "combine",
                    Ty::func(
                        vec![red_acc_ty.clone(), arr_elem.clone()],
                        red_acc_ty.clone(),
                    ),
                    false,
                    None,
                ),
            ],
            red_acc_ty,
            vec![ParamSummary::default(), sync_many.clone()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayEnumeratedMethod,
            "enumerated",
            vec![],
            vec![],
            Ty::array(Ty::Tuple(vec![
                TupleFieldTy {
                    label: None,
                    ty: Ty::int(),
                },
                TupleFieldTy {
                    label: None,
                    ty: arr_elem.clone(),
                },
            ])),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayFirstWhereMethod,
            "first",
            vec![],
            vec![(
                Some("where"),
                "predicate",
                Ty::func(vec![arr_elem.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::optional(arr_elem.clone()),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayAllSatisfyMethod,
            "allSatisfy",
            vec![],
            vec![(
                None,
                "predicate",
                Ty::func(vec![arr_elem.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::Bool,
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayJoinMethod,
            "join",
            vec![],
            vec![(None, "separator", Ty::String, false, None)],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        let arr_cursor_ty = Ty::AssocProj {
            base: Box::new(Ty::array(arr_elem.clone())),
            trait_def: WellKnown::Iterable.def_id(),
            assoc_name: "Iter".to_string(),
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayCursorZeroArgMethod,
            "cursor",
            vec![],
            vec![],
            arr_cursor_ty.clone(),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayCursorInMethod,
            "cursor",
            vec![],
            vec![(
                Some("in"),
                "scope",
                Ty::well_known_opaque(WellKnown::Scope, vec![]),
                false,
                None,
            )],
            arr_cursor_ty,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        let arr_stream_spawn = ExitEffectSummary {
            can_spawn: true,
            reasons: vec![ExitViolationReason {
                kind: ExitViolationKind::SpawnsChild,
                detail: "buffered array stream spawns a producer task".to_string(),
                call_chain: vec!["Array.stream".to_string()],
            }],
            ..ExitEffectSummary::default()
        };
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayBufferMethod,
            "buffer",
            vec![],
            vec![(Some("capacity"), "capacity", Ty::int(), false, None)],
            Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem.clone()]),
            vec![ParamSummary::default()],
            arr_stream_spawn.clone(),
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayLatestMethod,
            "latest",
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem.clone()]),
            vec![],
            arr_stream_spawn,
        );
        self.seed_builtin_method(
            "Array",
            WellKnown::ArrayStreamMethod,
            "stream",
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![arr_elem]),
            vec![],
            audited_safe_exit.clone(),
        );

        // ---- Built-in Optional<T> methods ----
        let opt_info = self.enums[&WellKnown::Optional.def_id()].clone();
        let ot = Ty::Param {
            id: opt_info.generics[0].id,
            name: "T".to_string(),
        };
        let om_u = self.alloc_type_param();
        let om_u_ty = Ty::Param {
            id: om_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Optional",
            WellKnown::OptionalMapMethod,
            "map",
            vec![HirGenericParam {
                id: om_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![ot.clone()], om_u_ty.clone()),
                false,
                None,
            )],
            Ty::optional(om_u_ty),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        let oat_u = self.alloc_type_param();
        let oat_u_ty = Ty::Param {
            id: oat_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Optional",
            WellKnown::OptionalAndThenMethod,
            "andThen",
            vec![HirGenericParam {
                id: oat_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "next",
                Ty::func(vec![ot.clone()], Ty::optional(oat_u_ty.clone())),
                false,
                None,
            )],
            Ty::optional(oat_u_ty),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Optional",
            WellKnown::OptionalUnwrapOrMethod,
            "unwrapOr",
            vec![],
            vec![(None, "fallback", ot.clone(), false, None)],
            ot,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );

        // ---- Built-in Result<T, E> methods (`guide/src/error-handling.md#transforming-results-with-standard-methods`) ----
        let res_info = self.enums[&WellKnown::Result.def_id()].clone();
        let rt = Ty::Param {
            id: res_info.generics[0].id,
            name: "T".to_string(),
        };
        let re = Ty::Param {
            id: res_info.generics[1].id,
            name: "E".to_string(),
        };
        let rm_u = self.alloc_type_param();
        let rm_u_ty = Ty::Param {
            id: rm_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultMapMethod,
            "map",
            vec![HirGenericParam {
                id: rm_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![rt.clone()], rm_u_ty.clone()),
                false,
                None,
            )],
            Ty::result(rm_u_ty, re.clone()),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        let rme_f = self.alloc_type_param();
        let rme_f_ty = Ty::Param {
            id: rme_f,
            name: "F".to_string(),
        };
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultMapErrorMethod,
            "mapError",
            vec![HirGenericParam {
                id: rme_f,
                name: "F".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![re.clone()], rme_f_ty.clone()),
                false,
                None,
            )],
            Ty::result(rt.clone(), rme_f_ty),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        let rat_u = self.alloc_type_param();
        let rat_u_ty = Ty::Param {
            id: rat_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultAndThenMethod,
            "andThen",
            vec![HirGenericParam {
                id: rat_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "next",
                Ty::func(vec![rt.clone()], Ty::result(rat_u_ty.clone(), re.clone())),
                false,
                None,
            )],
            Ty::result(rat_u_ty, re.clone()),
            vec![ParamSummary {
                escapes: false,
                crosses_task: false,
                max_invocations: MaxInvocations::ZeroOrOne,
                ..ParamSummary::default()
            }],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultUnwrapOrMethod,
            "unwrapOr",
            vec![],
            vec![(None, "fallback", rt.clone(), false, None)],
            rt.clone(),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultOkMethod,
            "ok",
            vec![],
            vec![],
            Ty::optional(rt),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Result",
            WellKnown::ResultErrMethod,
            "err",
            vec![],
            vec![],
            Ty::optional(re),
            vec![],
            ExitEffectSummary::default(),
        );

        // ---- Built-in String methods ----
        self.seed_builtin_method(
            "String",
            WellKnown::StringNormalizedMethod,
            "normalized",
            vec![],
            vec![(
                None,
                "form",
                Ty::well_known_enum(WellKnown::NormalizationForm, vec![]),
                false,
                None,
            )],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringPrefixMethod,
            "prefix",
            vec![],
            vec![(None, "count", Ty::int(), false, None)],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringSliceUtf8Method,
            "slice",
            vec![],
            vec![(
                Some("utf8"),
                "range",
                Ty::well_known_opaque(WellKnown::Range, vec![Ty::int()]),
                false,
                None,
            )],
            Ty::optional(Ty::String),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringSuffixMethod,
            "suffix",
            vec![],
            vec![(None, "count", Ty::int(), false, None)],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringDropFirstMethod,
            "dropFirst",
            vec![],
            vec![(
                None,
                "count",
                Ty::int(),
                false,
                Some(ConstValue::Int {
                    kind: IntKind::Int,
                    value: 1,
                }),
            )],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringDropLastMethod,
            "dropLast",
            vec![],
            vec![(
                None,
                "count",
                Ty::int(),
                false,
                Some(ConstValue::Int {
                    kind: IntKind::Int,
                    value: 1,
                }),
            )],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringHasPrefixMethod,
            "hasPrefix",
            vec![],
            vec![(None, "prefix", Ty::String, false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringHasSuffixMethod,
            "hasSuffix",
            vec![],
            vec![(None, "suffix", Ty::String, false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringContainsMethod,
            "contains",
            vec![],
            vec![(None, "substring", Ty::String, false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringByteOffsetOfMethod,
            "byteOffset",
            vec![],
            vec![(Some("of"), "substring", Ty::String, false, None)],
            Ty::optional(Ty::int()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringTrimmedMethod,
            "trimmed",
            vec![],
            vec![],
            Ty::String,
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringLowercasedMethod,
            "lowercased",
            vec![],
            vec![],
            Ty::String,
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringUppercasedMethod,
            "uppercased",
            vec![],
            vec![],
            Ty::String,
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringReplacingMethod,
            "replacing",
            vec![],
            vec![
                (None, "target", Ty::String, false, None),
                (Some("with"), "replacement", Ty::String, false, None),
            ],
            Ty::String,
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringSplitSeparatorMethod,
            "split",
            vec![],
            vec![(Some("separator"), "separator", Ty::String, false, None)],
            Ty::array(Ty::String),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringLinesMethod,
            "lines",
            vec![],
            vec![],
            Ty::array(Ty::String),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "String",
            WellKnown::StringRepeatingMethod,
            "repeating",
            vec![],
            vec![(None, "count", Ty::int(), false, None)],
            Ty::String,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );

        // ---- Built-in Dictionary<K, V> / Map<K, V> methods ----
        let dk = Ty::Param {
            id: TypeParamId::new(0),
            name: "K".to_string(),
        };
        let dv = Ty::Param {
            id: TypeParamId::new(u32::MAX - 1),
            name: "V".to_string(),
        };
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictRemovingMethod,
            "removing",
            vec![],
            vec![(None, "key", dk.clone(), false, None)],
            Ty::dict(dk.clone(), dv.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictContainsKeyMethod,
            "containsKey",
            vec![],
            vec![(None, "key", dk.clone(), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictGetDefaultMethod,
            "get",
            vec![],
            vec![
                (None, "key", dk.clone(), false, None),
                (Some("default"), "fallback", dv.clone(), false, None),
            ],
            dv.clone(),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictInsertingForKeyMethod,
            "inserting",
            vec![],
            vec![
                (None, "value", dv.clone(), false, None),
                (Some("forKey"), "key", dk.clone(), false, None),
            ],
            Ty::dict(dk.clone(), dv.clone()),
            vec![ParamSummary::default(), ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictMergingMethod,
            "merging",
            vec![],
            vec![(None, "other", Ty::dict(dk.clone(), dv.clone()), false, None)],
            Ty::dict(dk.clone(), dv.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        let dmv_u = self.alloc_type_param();
        let dmv_u_ty = Ty::Param {
            id: dmv_u,
            name: "U".to_string(),
        };
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictMapValuesMethod,
            "mapValues",
            vec![HirGenericParam {
                id: dmv_u,
                name: "U".to_string(),
                bounds: vec![],
            }],
            vec![(
                None,
                "transform",
                Ty::func(vec![dv.clone()], dmv_u_ty.clone()),
                false,
                None,
            )],
            Ty::dict(dk.clone(), dmv_u_ty),
            vec![sync_many.clone()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictFilterMethod,
            "filter",
            vec![],
            vec![(
                None,
                "predicate",
                Ty::func(vec![dk.clone(), dv.clone()], Ty::Bool),
                false,
                None,
            )],
            Ty::dict(dk.clone(), dv.clone()),
            vec![sync_many],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictKeysMethod,
            "keys",
            vec![],
            vec![],
            Ty::array(dk),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Dict",
            WellKnown::DictValuesMethod,
            "values",
            vec![],
            vec![],
            Ty::array(dv),
            vec![],
            ExitEffectSummary::default(),
        );

        // ---- Built-in Set<T> methods ----
        let se = Ty::Param {
            id: TypeParamId::new(0),
            name: "Element".to_string(),
        };
        self.seed_builtin_method(
            "Set",
            WellKnown::SetContainsMethod,
            "contains",
            vec![],
            vec![(None, "value", se.clone(), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetInsertingMethod,
            "inserting",
            vec![],
            vec![(None, "value", se.clone(), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetRemovingMethod,
            "removing",
            vec![],
            vec![(None, "value", se.clone(), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetUnionMethod,
            "union",
            vec![],
            vec![(None, "other", Ty::set(se.clone()), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetIntersectionMethod,
            "intersection",
            vec![],
            vec![(None, "other", Ty::set(se.clone()), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetSubtractingMethod,
            "subtracting",
            vec![],
            vec![(None, "other", Ty::set(se.clone()), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetSymmetricDifferenceMethod,
            "symmetricDifference",
            vec![],
            vec![(None, "other", Ty::set(se.clone()), false, None)],
            Ty::set(se.clone()),
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetIsSubsetOfMethod,
            "isSubset",
            vec![],
            vec![(Some("of"), "other", Ty::set(se.clone()), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetIsSupersetOfMethod,
            "isSuperset",
            vec![],
            vec![(Some("of"), "other", Ty::set(se.clone()), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetIsDisjointWithMethod,
            "isDisjoint",
            vec![],
            vec![(Some("with"), "other", Ty::set(se.clone()), false, None)],
            Ty::Bool,
            vec![ParamSummary::default()],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetToArrayMethod,
            "toArray",
            vec![],
            vec![],
            Ty::array(se.clone()),
            vec![],
            ExitEffectSummary::default(),
        );
        self.seed_builtin_method(
            "Set",
            WellKnown::SetStreamMethod,
            "stream",
            vec![],
            vec![],
            Ty::well_known_opaque(WellKnown::Stream, vec![se]),
            vec![],
            audited_safe_exit,
        );

        // ---- Built-in integer checked/saturating/math methods ----
        let int_self = Ty::SelfTy;
        let int_safe = ExitEffectSummary {
            audited_safe: true,
            ..ExitEffectSummary::default()
        };
        for (wk, name, is_opt) in [
            (WellKnown::IntCheckedAddMethod, "checkedAdd", true),
            (WellKnown::IntCheckedSubMethod, "checkedSubtract", true),
            (WellKnown::IntCheckedMulMethod, "checkedMultiply", true),
            (WellKnown::IntCheckedDivMethod, "checkedDivide", true),
            (WellKnown::IntSatAddMethod, "saturatingAdd", false),
            (WellKnown::IntSatSubMethod, "saturatingSubtract", false),
            (WellKnown::IntSatMulMethod, "saturatingMultiply", false),
            (WellKnown::IntMinMethod, "min", false),
            (WellKnown::IntMaxMethod, "max", false),
        ] {
            let ret = if is_opt {
                Ty::optional(int_self.clone())
            } else {
                int_self.clone()
            };
            self.seed_builtin_method(
                "Int",
                wk,
                name,
                vec![],
                vec![(None, "other", int_self.clone(), false, None)],
                ret,
                vec![ParamSummary::default()],
                int_safe.clone(),
            );
        }
        self.seed_builtin_method(
            "Int",
            WellKnown::IntAbsMethod,
            "abs",
            vec![],
            vec![],
            int_self.clone(),
            vec![],
            int_safe.clone(),
        );
        self.seed_builtin_method(
            "Int",
            WellKnown::IntClampedToMethod,
            "clamped",
            vec![],
            vec![(
                Some("to"),
                "range",
                Ty::well_known_opaque(WellKnown::ClosedRange, vec![int_self.clone()]),
                false,
                None,
            )],
            int_self,
            vec![ParamSummary::default()],
            int_safe.clone(),
        );

        // ---- Built-in Float64 bit-cast & IEEE-754 classification methods ----
        self.seed_builtin_method(
            "Float64",
            WellKnown::Float64ToBitsMethod,
            "toBits",
            vec![],
            vec![],
            Ty::Int(IntKind::UInt64),
            vec![],
            int_safe.clone(),
        );
        for (wk, name) in [
            (WellKnown::Float64IsNaNMethod, "isNaN"),
            (WellKnown::Float64IsInfiniteMethod, "isInfinite"),
            (WellKnown::Float64IsFiniteMethod, "isFinite"),
            (WellKnown::Float64IsSignNegativeMethod, "isSignNegative"),
        ] {
            self.seed_builtin_method(
                "Float64",
                wk,
                name,
                vec![],
                vec![],
                Ty::Bool,
                vec![],
                int_safe.clone(),
            );
        }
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

        let mut type_defs: HashMap<String, DefId> = HashMap::new();
        let mut def_remap: HashMap<DefId, DefId> = HashMap::new();
        for et in &ext.types {
            let def_id = self.def_gen.next_id();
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
                let key = em.callable_key();
                self.register_def(
                    mdef,
                    mid,
                    pkg_id,
                    &em.name,
                    Vis::Pub,
                    DefKind::TraitMethod,
                    Span::DUMMY,
                );
                let params: Vec<ParamSig> = em
                    .params
                    .iter()
                    .map(|p| ParamSig {
                        ext_label: p.external_label.clone(),
                        int_name: p.internal_name.clone(),
                        ty: remap_external_ty(&p.ty, &def_remap),
                        is_sending: p.is_sending,
                        is_variadic: false,
                        default_expr: None,
                        default_const: None,
                        span: Span::DUMMY,
                    })
                    .collect();
                self.funcs.insert(
                    mdef,
                    FuncSig {
                        def_id: mdef,
                        module_id: mid,
                        package_id: pkg_id,
                        kind: FuncKind::TraitRequirement,
                        name: em.name.clone(),
                        callable_key: key,
                        vis: Vis::Pub,
                        is_test: false,
                        is_static: em.is_static,
                        owner_def: Some(def_id),
                        owner_ty: Some(Ty::SelfTy),
                        trait_def: Some(def_id),
                        impl_id: None,
                        generics: vec![],
                        where_predicates: vec![],
                        params,
                        ret_ty: remap_external_ty(&em.ret_ty, &def_remap),
                        ret_sending: em.ret_sending,
                        has_body: false,
                        ast_body: None,
                        is_external_ffi: false,
                        ffi_c_symbol: None,
                        ffi_is_blocking: false,
                        span: Span::DUMMY,
                    },
                );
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
            let kind = if owner_def.is_some() {
                if ef.is_static {
                    DefKind::StaticMethod
                } else {
                    DefKind::ExternalMethod
                }
            } else {
                DefKind::ExternalFunc
            };
            self.register_def(fdef, mid, pkg_id, &ef.name, Vis::Pub, kind, Span::DUMMY);
            let params: Vec<ParamSig> = ef
                .params
                .iter()
                .map(|p| ParamSig {
                    ext_label: p.external_label.clone(),
                    int_name: p.internal_name.clone(),
                    ty: remap_external_ty(&p.ty, &def_remap),
                    is_sending: p.is_sending,
                    is_variadic: false,
                    default_expr: None,
                    default_const: None,
                    span: Span::DUMMY,
                })
                .collect();
            self.funcs.insert(
                fdef,
                FuncSig {
                    def_id: fdef,
                    module_id: mid,
                    package_id: pkg_id,
                    kind: if owner_def.is_some() {
                        if ef.is_static {
                            FuncKind::StaticMethod
                        } else {
                            FuncKind::InherentMethod
                        }
                    } else {
                        FuncKind::Free
                    },
                    name: ef.name.clone(),
                    callable_key: key.clone(),
                    vis: Vis::Pub,
                    is_test: false,
                    is_static: ef.is_static,
                    owner_def,
                    owner_ty: owner_def.map(|d| Ty::Opaque {
                        def: d,
                        args: vec![],
                    }),
                    trait_def: None,
                    impl_id: None,
                    generics: vec![],
                    where_predicates: vec![],
                    params,
                    ret_ty: remap_external_ty(&ef.ret_ty, &def_remap),
                    ret_sending: ef.ret_sending,
                    has_body: false,
                    ast_body: None,
                    is_external_ffi: ext.is_rust_binding,
                    ffi_c_symbol: ef.c_symbol.clone(),
                    ffi_is_blocking: ef.is_blocking,
                    span: Span::DUMMY,
                },
            );
            if !ef.callback_summaries.is_empty() {
                self.callback_summaries
                    .insert(fdef, ef.callback_summaries.clone());
            } else {
                self.callback_summaries
                    .insert(fdef, vec![ParamSummary::default(); ef.params.len()]);
            }
            let exit_sum = if let Some(es) = &ef.exit_summary {
                es.clone()
            } else if ef.is_audited_exit_safe {
                ExitEffectSummary {
                    audited_safe: true,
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
pub fn collect_package(ctx: &mut SemaContext, loaded: &LoadedPackage, bag: &mut DiagnosticBag) {
    // Pass 1: Register all nominal type, trait, and typealias names in every module.
    let order = ctx.topo_order.clone();
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                match &decl.kind {
                    DeclKind::Struct(s) => register_type_stub(
                        ctx,
                        mid,
                        lm.package_id,
                        &s.name,
                        to_vis(s.vis),
                        DefKind::Struct,
                        s.span,
                        bag,
                    ),
                    DeclKind::Class(c) => register_type_stub(
                        ctx,
                        mid,
                        lm.package_id,
                        &c.name,
                        to_vis(c.vis),
                        DefKind::Class,
                        c.span,
                        bag,
                    ),
                    DeclKind::Enum(e) => register_type_stub(
                        ctx,
                        mid,
                        lm.package_id,
                        &e.name,
                        to_vis(e.vis),
                        DefKind::Enum,
                        e.span,
                        bag,
                    ),
                    DeclKind::Trait(t) => register_type_stub(
                        ctx,
                        mid,
                        lm.package_id,
                        &t.name,
                        to_vis(t.vis),
                        DefKind::Trait,
                        t.span,
                        bag,
                    ),
                    DeclKind::TypeAlias(ta) => register_type_stub(
                        ctx,
                        mid,
                        lm.package_id,
                        &ta.name,
                        to_vis(ta.vis),
                        DefKind::TypeAlias,
                        ta.span,
                        bag,
                    ),
                    _ => {}
                }
            }
        }
    }

    // Pass 2: Resolve type aliases (with cycle detection) before resolving fields and signatures.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                if let DeclKind::TypeAlias(ta) = &decl.kind {
                    collect_type_alias(ctx, mid, lm.package_id, ta, bag);
                }
            }
        }
    }
    check_type_alias_cycles(ctx, bag);

    // Pass 3: Collect struct/class/enum/trait members & signatures.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                match &decl.kind {
                    DeclKind::Struct(s) => collect_struct(ctx, mid, lm.package_id, s, bag),
                    DeclKind::Class(c) => collect_class(ctx, mid, lm.package_id, c, bag),
                    DeclKind::Enum(e) => collect_enum(ctx, mid, lm.package_id, e, bag),
                    DeclKind::Trait(t) => collect_trait(ctx, mid, lm.package_id, t, bag),
                    _ => {}
                }
            }
        }
    }

    // Pass 4: Collect free functions, module lets, and impl blocks.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                match &decl.kind {
                    DeclKind::Func(f) => collect_free_func(ctx, mid, lm.package_id, f, bag),
                    DeclKind::ModuleLet(ml) => collect_module_let(ctx, mid, lm.package_id, ml, bag),
                    DeclKind::Impl(imp) => collect_impl(ctx, mid, lm.package_id, imp, bag),
                    _ => {}
                }
            }
        }
    }

    // Pass 5: Validate `weak var` field types (must be optional class references)
    // and synthesize struct memberwise `init` + `copy` & class module-private `init`.
    validate_weak_fields(ctx, bag);
    synthesize_memberwise_ops(ctx);

    // Pass 6: Check public signatures do not leak module-private types,
    // and check for duplicate / overlapping callable keys in each module and inherent impl.
    check_visibility_leaks(ctx, bag);
    crate::resolve::check_callable_overlaps(ctx, bag);
}

#[allow(clippy::too_many_arguments)]
fn register_type_stub(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ident: &ast::Ident,
    vis: Vis,
    kind: DefKind,
    span: Span,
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
    let id = ctx.def_gen.next_id();
    ctx.register_def(id, mid, pkg_id, &ident.name, vis, kind, span);
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.types.insert(ident.name.clone(), id);
    }
}

/// Resolves a list of generic parameters into [`HirGenericParam`]s and a name->id scope map.
pub fn resolve_generic_params(
    ctx: &mut SemaContext,
    mid: ModuleId,
    params: &[GenericParam],
    bag: &mut DiagnosticBag,
) -> (Vec<HirGenericParam>, HashMap<String, TypeParamId>) {
    let mut out = Vec::with_capacity(params.len());
    let mut map = HashMap::new();
    for gp in params {
        if map.contains_key(&gp.name.name) {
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
        map.insert(gp.name.name.clone(), id);
        out.push(HirGenericParam {
            id,
            name: gp.name.name.clone(),
            bounds,
        });
    }
    (out, map)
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
            Ok(Some(id)) => return Some(id),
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
        let mut diag = Diagnostic::error(format!("cannot find type `{name}` in this scope"))
            .with_code("E0213")
            .with_primary_label(path.span, "not found in scope");
        if matches!(name.as_str(), "Pool" | "Feeder")
            && let Some((mod_name, qual)) = crate::resolve::stdlib_import_suggestion(name)
        {
            diag = diag.with_help(format!("add `import {mod_name}` and use `{qual}.{name}`"));
        }
        bag.emit(diag);
        return None;
    }

    // Qualified path: `module.Type` or `a.b.Type`
    let type_seg = path.segments.last()?;
    let mod_prefix: String = path.segments[..path.segments.len() - 1]
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join(".");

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
        if crate::module_loader::stdlib_module_id(&mod_prefix).is_some() {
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

    let Some(&def_id) = ctx
        .modules
        .get(&target_mid)
        .and_then(|m| m.types.get(&type_seg.name))
    else {
        bag.emit(
            Diagnostic::error(format!(
                "module `{mod_prefix}` has no type `{}`",
                type_seg.name
            ))
            .with_code("E0215")
            .with_primary_label(type_seg.span, "not found in module"),
        );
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
#[allow(clippy::too_many_arguments)]
pub fn resolve_type_expr(
    ctx: &mut SemaContext,
    mid: ModuleId,
    te: &TypeExpr,
    tp_scope: &HashMap<String, TypeParamId>,
    tp_bounds: &HashMap<TypeParamId, Vec<DefId>>,
    self_ty: Option<&Ty>,
    in_trait: Option<DefId>,
    bag: &mut DiagnosticBag,
) -> (Ty, bool) {
    match &te.kind {
        TypeKind::Sending(inner) => {
            let (ty, _) =
                resolve_type_expr(ctx, mid, inner, tp_scope, tp_bounds, self_ty, in_trait, bag);
            (ty, true)
        }
        TypeKind::Optional(inner) => {
            let (ty, _) =
                resolve_type_expr(ctx, mid, inner, tp_scope, tp_bounds, self_ty, in_trait, bag);
            (Ty::optional(ty), false)
        }
        TypeKind::Array(inner) => {
            let (ty, _) =
                resolve_type_expr(ctx, mid, inner, tp_scope, tp_bounds, self_ty, in_trait, bag);
            (Ty::array(ty), false)
        }
        TypeKind::Dict { key, value } => {
            let (k, _) =
                resolve_type_expr(ctx, mid, key, tp_scope, tp_bounds, self_ty, in_trait, bag);
            let (v, _) =
                resolve_type_expr(ctx, mid, value, tp_scope, tp_bounds, self_ty, in_trait, bag);
            (Ty::dict(k, v), false)
        }
        TypeKind::Tuple(elems) => {
            if elems.is_empty() {
                return (Ty::Void, false);
            }
            let fields = elems
                .iter()
                .map(|e| {
                    let (ty, _) = resolve_type_expr(
                        ctx, mid, &e.ty, tp_scope, tp_bounds, self_ty, in_trait, bag,
                    );
                    TupleFieldTy {
                        label: e.label.as_ref().map(|l| l.name.clone()),
                        ty,
                    }
                })
                .collect();
            (Ty::Tuple(fields), false)
        }
        TypeKind::Func { params, ret } => {
            let mut p_tys = Vec::with_capacity(params.len());
            let mut p_sending = Vec::with_capacity(params.len());
            for p in params {
                let (pt, ps) =
                    resolve_type_expr(ctx, mid, p, tp_scope, tp_bounds, self_ty, in_trait, bag);
                p_tys.push(pt);
                p_sending.push(ps);
            }
            let (r_ty, r_send) =
                resolve_type_expr(ctx, mid, ret, tp_scope, tp_bounds, self_ty, in_trait, bag);
            (
                Ty::Fn {
                    params: p_tys,
                    ret: Box::new(r_ty),
                    param_sending: p_sending,
                    ret_sending: r_send,
                },
                false,
            )
        }
        TypeKind::Existential(bounds) => {
            let mut traits = Vec::new();
            let mut is_send = false;
            for b in bounds {
                if let Some(tdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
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
            let ty = resolve_type_path(
                ctx, mid, segments, te.span, tp_scope, tp_bounds, self_ty, in_trait, bag,
            );
            (ty, false)
        }
        TypeKind::Error => (Ty::Error, false),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_type_path(
    ctx: &mut SemaContext,
    mid: ModuleId,
    segments: &[ast::TypePathSegment],
    span: Span,
    tp_scope: &HashMap<String, TypeParamId>,
    tp_bounds: &HashMap<TypeParamId, Vec<DefId>>,
    self_ty: Option<&Ty>,
    in_trait: Option<DefId>,
    bag: &mut DiagnosticBag,
) -> Ty {
    if segments.is_empty() {
        return Ty::Error;
    }

    let first = &segments[0];
    let first_name = first.name.name.as_str();

    // 1. Check built-in primitive / container types on single-segment paths.
    if segments.len() == 1 {
        match first_name {
            "Void" => return Ty::Void,
            "Never" => return Ty::Never,
            "Bool" => return Ty::Bool,
            "Float64" => return Ty::Float64,
            "String" => return Ty::String,
            "Self" => return self_ty.cloned().unwrap_or(Ty::SelfTy),
            "Array" => {
                let elem = first
                    .args
                    .first()
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                return Ty::array(elem);
            }
            "Dictionary" | "Map" => {
                let k = first
                    .args
                    .first()
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                let v = first
                    .args
                    .get(1)
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                return Ty::dict(k, v);
            }
            "Set" => {
                let elem = first
                    .args
                    .first()
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                return Ty::set(elem);
            }
            "Optional" => {
                let inner = first
                    .args
                    .first()
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                return Ty::optional(inner);
            }
            "Result" => {
                let ok = first
                    .args
                    .first()
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                let err = first
                    .args
                    .get(1)
                    .map(|a| {
                        resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag)
                            .0
                    })
                    .unwrap_or(Ty::Error);
                return Ty::result(ok, err);
            }
            other => {
                if let Some(ik) = IntKind::from_name(other) {
                    return Ty::Int(ik);
                }
            }
        }
    }

    // 2. Check if first segment is `Self` or a generic type parameter -> possibly projected (`C.Item`, `A.Iter.Item`).
    if first_name == "Self" || tp_scope.contains_key(first_name) {
        let mut base = if first_name == "Self" {
            self_ty.cloned().unwrap_or(Ty::SelfTy)
        } else {
            Ty::Param {
                id: tp_scope[first_name],
                name: first_name.to_string(),
            }
        };
        for seg in &segments[1..] {
            let assoc_name = seg.name.name.as_str();
            let found_trait = find_assoc_trait_for_base(
                ctx, &base, assoc_name, tp_bounds, in_trait, seg.span, bag,
            );
            base = Ty::AssocProj {
                base: Box::new(base),
                trait_def: found_trait.unwrap_or(DefId(0)),
                assoc_name: assoc_name.to_string(),
            };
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
            let mod_prefix: String = candidate_path.segments[..split - 1]
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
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

    let type_args: Vec<Ty> = segments[consumed - 1]
        .args
        .iter()
        .map(|a| resolve_type_expr(ctx, mid, a, tp_scope, tp_bounds, self_ty, in_trait, bag).0)
        .collect();

    let mut base = instantiate_nominal(ctx, def_id, type_args, span, bag);

    // Apply any remaining segments as associated type projections (`Scores.Iter.Item`).
    for seg in &segments[consumed..] {
        let assoc_name = seg.name.name.as_str();
        let found_trait =
            find_assoc_trait_for_base(ctx, &base, assoc_name, tp_bounds, in_trait, seg.span, bag);
        base = Ty::AssocProj {
            base: Box::new(base),
            trait_def: found_trait.unwrap_or(DefId(0)),
            assoc_name: assoc_name.to_string(),
        };
    }

    base
}

fn find_assoc_trait_for_base(
    ctx: &SemaContext,
    base: &Ty,
    assoc_name: &str,
    tp_bounds: &HashMap<TypeParamId, Vec<DefId>>,
    in_trait: Option<DefId>,
    span: Span,
    bag: &mut DiagnosticBag,
) -> Option<DefId> {
    let mut candidate_traits: Vec<DefId> = Vec::new();
    match base {
        Ty::Param { id, .. } => {
            if let Some(bounds) = tp_bounds.get(id) {
                for &b in bounds {
                    collect_traits_with_assoc(ctx, b, assoc_name, &mut candidate_traits);
                }
            }
        }
        Ty::SelfTy => {
            if let Some(tdef) = in_trait {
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
            // Concrete nominal base: look across all known traits for matching associated type.
            for tinfo in ctx.traits.values() {
                if tinfo.assoc_types.iter().any(|a| a.name == assoc_name) {
                    candidate_traits.push(tinfo.def_id);
                }
            }
        }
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
            .with_primary_label(span, "ambiguous associated type projection"),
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
    if let Some(tinfo) = ctx.traits.get(&trait_def) {
        if tinfo.assoc_types.iter().any(|a| a.name == assoc_name) {
            out.push(trait_def);
        }
        for &sup in &tinfo.supertraits {
            collect_traits_with_assoc(ctx, sup, assoc_name, out);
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
        DefKind::Opaque => Ty::Opaque { def: def_id, args },
        DefKind::TypeAlias => {
            if let Some(ta) = ctx.type_aliases.get(&def_id) {
                let mut subst = HashMap::new();
                for (gp, arg) in ta.generics.iter().zip(args) {
                    subst.insert(gp.id, arg);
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

fn collect_type_alias(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    ta: &TypeAliasDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&ta.name.name))
    else {
        return;
    };
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &ta.generics, bag);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();
    let (target, _) =
        resolve_type_expr(ctx, mid, &ta.target, &tp_scope, &tp_bounds, None, None, bag);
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

fn check_type_alias_cycles(_ctx: &SemaContext, _bag: &mut DiagnosticBag) {
    // Aliases are expanded eagerly on resolution; recursive aliases resolve to Error or self-reference.
}

fn collect_struct(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    s: &StructDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&s.name.name))
    else {
        return;
    };
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &s.generics, bag);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();
    let self_ty = Ty::Struct {
        def: def_id,
        args: generics
            .iter()
            .map(|g| Ty::Param {
                id: g.id,
                name: g.name.clone(),
            })
            .collect(),
    };

    let mut fields = Vec::with_capacity(s.fields.len());
    let mut seen_names = HashSet::new();
    for (idx, f) in s.fields.iter().enumerate() {
        if !seen_names.insert(f.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate field `{}` in struct `{}`",
                    f.name.name, s.name.name
                ))
                .with_code("E0218")
                .with_primary_label(f.name.span, "duplicate field"),
            );
        }
        if f.is_weak {
            bag.emit(
                Diagnostic::error("`weak` properties are only allowed on `class` declarations")
                    .with_code("E0219")
                    .with_primary_label(f.span, "`weak` is not permitted on a `struct` field"),
            );
        }
        let (ty, is_sending) = resolve_type_expr(
            ctx,
            mid,
            &f.ty,
            &tp_scope,
            &tp_bounds,
            Some(&self_ty),
            None,
            bag,
        );
        if is_sending {
            bag.emit(
                Diagnostic::error("`sending` is only valid on parameters and return types")
                    .with_code("E0220")
                    .with_primary_label(f.ty.span, "unexpected `sending` on stored field"),
            );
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

    let mut computed_props = Vec::with_capacity(s.computed_props.len());
    for cp in &s.computed_props {
        if !seen_names.insert(cp.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate property `{}` in struct `{}`",
                    cp.name.name, s.name.name
                ))
                .with_code("E0218")
                .with_primary_label(cp.name.span, "duplicate property"),
            );
        }
        let (ty, _) = resolve_type_expr(
            ctx,
            mid,
            &cp.ty,
            &tp_scope,
            &tp_bounds,
            Some(&self_ty),
            None,
            bag,
        );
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
        computed_props.push(ComputedPropInfo {
            def_id: pdef,
            owner_def: def_id,
            name: cp.name.name.clone(),
            vis: to_vis(cp.vis),
            ty,
            ast_body: cp.body.clone(),
            span: cp.span,
        });
    }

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

fn collect_class(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    c: &ClassDecl,
    bag: &mut DiagnosticBag,
) {
    let Some(&def_id) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.types.get(&c.name.name))
    else {
        return;
    };
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &c.generics, bag);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();
    let self_ty = Ty::Class {
        def: def_id,
        args: generics
            .iter()
            .map(|g| Ty::Param {
                id: g.id,
                name: g.name.clone(),
            })
            .collect(),
    };

    let mut fields = Vec::with_capacity(c.fields.len());
    let mut seen_names = HashSet::new();
    for (idx, f) in c.fields.iter().enumerate() {
        if !seen_names.insert(f.name.name.clone()) {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate field `{}` in class `{}`",
                    f.name.name, c.name.name
                ))
                .with_code("E0218")
                .with_primary_label(f.name.span, "duplicate field"),
            );
        }
        if f.is_weak && !f.is_var {
            bag.emit(
                Diagnostic::error("`weak` properties must be declared with `weak var`")
                    .with_code("E0219")
                    .with_primary_label(
                        f.span,
                        "weak references can become `nil` and require `var`",
                    ),
            );
        }
        let (ty, _) = resolve_type_expr(
            ctx,
            mid,
            &f.ty,
            &tp_scope,
            &tp_bounds,
            Some(&self_ty),
            None,
            bag,
        );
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

    let mut computed_props = Vec::with_capacity(c.computed_props.len());
    for cp in &c.computed_props {
        let (ty, _) = resolve_type_expr(
            ctx,
            mid,
            &cp.ty,
            &tp_scope,
            &tp_bounds,
            Some(&self_ty),
            None,
            bag,
        );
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
        computed_props.push(ComputedPropInfo {
            def_id: pdef,
            owner_def: def_id,
            name: cp.name.name.clone(),
            vis: to_vis(cp.vis),
            ty,
            ast_body: cp.body.clone(),
            span: cp.span,
        });
    }

    ctx.classes.insert(
        def_id,
        ClassInfo {
            def_id,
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
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &e.generics, bag);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();
    let self_ty = Ty::Enum {
        def: def_id,
        args: generics
            .iter()
            .map(|g| Ty::Param {
                id: g.id,
                name: g.name.clone(),
            })
            .collect(),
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
            .map(|p| {
                resolve_type_expr(
                    ctx,
                    mid,
                    p,
                    &tp_scope,
                    &tp_bounds,
                    Some(&self_ty),
                    None,
                    bag,
                )
                .0
            })
            .collect();
        cases.push(EnumCaseInfo {
            tag: idx as u32,
            name: c.name.name.clone(),
            payload,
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

fn collect_trait(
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
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &t.generics, bag);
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

    // Insert trait shell first so method signatures can resolve `Self.Assoc` and bare `Assoc`.
    ctx.traits.insert(
        def_id,
        TraitInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: t.name.name.clone(),
            vis: to_vis(t.vis),
            generics: generics.clone(),
            supertraits: supertraits.clone(),
            assoc_types,
            methods: vec![],
            span: t.span,
        },
    );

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
            &generics,
            &tp_scope,
            bag,
        );
        method_ids.push(mdef);
    }

    if let Some(tinfo) = ctx.traits.get_mut(&def_id) {
        tinfo.methods = method_ids;
    }
}

fn collect_free_func(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    f: &FuncDecl,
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
        &[],
        &HashMap::new(),
        bag,
    );
    let key = ctx.funcs[&fdef].callable_key.clone();
    if let Some(m) = ctx.modules.get_mut(&mid) {
        m.funcs.entry(key).or_default().push(fdef);
        m.funcs_by_base
            .entry(f.name.name.clone())
            .or_default()
            .push(fdef);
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
    let annotated_ty = ml.ty.as_ref().map(|te| {
        resolve_type_expr(
            ctx,
            mid,
            te,
            &HashMap::new(),
            &HashMap::new(),
            None,
            None,
            bag,
        )
        .0
    });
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
    ctx.module_lets.insert(
        def_id,
        ModuleLetInfo {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            name: ml.name.name.clone(),
            vis: to_vis(ml.vis),
            is_var: ml.is_var,
            annotated_ty: annotated_ty.clone(),
            ty: annotated_ty.unwrap_or(Ty::Error),
            ast_init: ml.init.clone(),
            const_val: None,
            span: ml.span,
        },
    );
}

fn collect_impl(
    ctx: &mut SemaContext,
    mid: ModuleId,
    pkg_id: PackageId,
    imp: &ImplDecl,
    bag: &mut DiagnosticBag,
) {
    let (generics, tp_scope) = resolve_generic_params(ctx, mid, &imp.generics, bag);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();

    let trait_def = imp
        .trait_ref
        .as_ref()
        .and_then(|tr| resolve_trait_path(ctx, mid, &tr.path, bag));
    let (target_ty, _) = resolve_type_expr(
        ctx,
        mid,
        &imp.target_ty,
        &tp_scope,
        &tp_bounds,
        None,
        None,
        bag,
    );
    let target_nominal = target_ty.nominal_def();
    let where_predicates = resolve_where_clause(
        ctx,
        mid,
        imp.where_clause.as_ref(),
        &tp_scope,
        &tp_bounds,
        Some(&target_ty),
        trait_def,
        bag,
    );

    // Enforce inherent `impl Type` ownership rule (`guide/src/structs-and-classes.md`, `guide/src/traits-and-generics.md`):
    // ONLY the defining module of the underlying nominal type (resolving through typealias!)
    // may write an inherent `impl Type`.
    if trait_def.is_none()
        && let Some(nom_def) = target_nominal
        && let Some(owner_mod) = ctx.def_module(nom_def)
        && owner_mod != mid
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
                    &generics,
                    &tp_scope,
                    bag,
                );
                inits.push(idef);
                if let Some(nom) = target_nominal {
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
                    &generics,
                    &tp_scope,
                    bag,
                );
                methods.push(mdef);
                if trait_def.is_none()
                    && let Some(nom) = target_nominal
                {
                    ctx.inherent_methods.entry(nom).or_default().push(mdef);
                }
            }
        }
    }

    ctx.impls.push(ImplInfo {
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
    });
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
    outer_generics: &[HirGenericParam],
    outer_tp_scope: &HashMap<String, TypeParamId>,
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

    let (own_generics, own_tp_scope) = resolve_generic_params(ctx, mid, &f.generics, bag);
    let mut combined_tp_scope = outer_tp_scope.clone();
    combined_tp_scope.extend(own_tp_scope);

    let mut all_generics = outer_generics.to_vec();
    all_generics.extend(own_generics.clone());

    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> = all_generics
        .iter()
        .map(|g| (g.id, g.bounds.clone()))
        .collect();

    let params = collect_params(
        ctx,
        mid,
        &f.params,
        &combined_tp_scope,
        &tp_bounds,
        owner_ty.as_ref(),
        trait_def,
        bag,
    );
    let (ret_ty, ret_sending) = match &f.ret_ty {
        Some(rt) => resolve_type_expr(
            ctx,
            mid,
            rt,
            &combined_tp_scope,
            &tp_bounds,
            owner_ty.as_ref(),
            trait_def,
            bag,
        ),
        None => (Ty::Void, false),
    };
    let where_predicates = resolve_where_clause(
        ctx,
        mid,
        f.where_clause.as_ref(),
        &combined_tp_scope,
        &tp_bounds,
        owner_ty.as_ref(),
        trait_def,
        bag,
    );

    let key = CallableKey::new(
        &f.name.name,
        params.iter().map(|p| p.ext_label.clone()).collect(),
    );

    ctx.funcs.insert(
        def_id,
        FuncSig {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            kind,
            name: f.name.name.clone(),
            callable_key: key,
            vis,
            is_test: f.is_test,
            is_static: f.is_static,
            owner_def,
            owner_ty,
            trait_def,
            impl_id,
            generics: own_generics,
            where_predicates,
            params,
            ret_ty,
            ret_sending,
            has_body: f.body.is_some(),
            ast_body: f.body.clone(),
            is_external_ffi: false,
            ffi_c_symbol: None,
            ffi_is_blocking: false,
            span: f.span,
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
    outer_generics: &[HirGenericParam],
    outer_tp_scope: &HashMap<String, TypeParamId>,
    bag: &mut DiagnosticBag,
) -> DefId {
    let def_id = ctx.def_gen.next_id();
    let vis = to_vis(init.vis);
    ctx.register_def(def_id, mid, pkg_id, "init", vis, DefKind::Init, init.span);
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> = outer_generics
        .iter()
        .map(|g| (g.id, g.bounds.clone()))
        .collect();
    let params = collect_params(
        ctx,
        mid,
        &init.params,
        outer_tp_scope,
        &tp_bounds,
        Some(owner_ty),
        None,
        bag,
    );
    let where_predicates = resolve_where_clause(
        ctx,
        mid,
        init.where_clause.as_ref(),
        outer_tp_scope,
        &tp_bounds,
        Some(owner_ty),
        None,
        bag,
    );
    let key = CallableKey::new("init", params.iter().map(|p| p.ext_label.clone()).collect());
    ctx.funcs.insert(
        def_id,
        FuncSig {
            def_id,
            module_id: mid,
            package_id: pkg_id,
            kind: FuncKind::Init,
            name: "init".to_string(),
            callable_key: key,
            vis,
            is_test: false,
            is_static: true,
            owner_def,
            owner_ty: Some(owner_ty.clone()),
            trait_def: None,
            impl_id: Some(impl_id),
            generics: vec![],
            where_predicates,
            params,
            ret_ty: owner_ty.clone(),
            ret_sending: false,
            has_body: true,
            ast_body: Some(init.body.clone()),
            is_external_ffi: false,
            ffi_c_symbol: None,
            ffi_is_blocking: false,
            span: init.span,
        },
    );
    def_id
}

#[allow(clippy::too_many_arguments)]
fn collect_params(
    ctx: &mut SemaContext,
    mid: ModuleId,
    params: &[Param],
    tp_scope: &HashMap<String, TypeParamId>,
    tp_bounds: &HashMap<TypeParamId, Vec<DefId>>,
    self_ty: Option<&Ty>,
    in_trait: Option<DefId>,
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
        let (mut ty, is_sending) =
            resolve_type_expr(ctx, mid, &p.ty, tp_scope, tp_bounds, self_ty, in_trait, bag);
        if p.is_variadic {
            ty = Ty::array(ty);
        }
        out.push(ParamSig {
            ext_label: p.external_label().map(ToString::to_string),
            int_name: p.int_name.name.clone(),
            ty,
            is_sending,
            is_variadic: p.is_variadic,
            default_expr: p.default.clone(),
            default_const: None,
            span: p.span,
        });
    }
    out
}

/// Resolves and validates a trailing `where` clause (`guide/src/traits-and-generics.md#associated-types-and-where-clauses`).
/// Rejects direct bounds (`where T: Scored`) and direct parameter equalities (`where T == U`).
#[allow(clippy::too_many_arguments)]
pub fn resolve_where_clause(
    ctx: &mut SemaContext,
    mid: ModuleId,
    clause: Option<&WhereClause>,
    tp_scope: &HashMap<String, TypeParamId>,
    tp_bounds: &HashMap<TypeParamId, Vec<DefId>>,
    self_ty: Option<&Ty>,
    in_trait: Option<DefId>,
    bag: &mut DiagnosticBag,
) -> Vec<HirWherePredicate> {
    let Some(clause) = clause else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pred in &clause.predicates {
        match pred {
            WherePredicate::Bound { ty, bounds, span } => {
                let (resolved_ty, _) =
                    resolve_type_expr(ctx, mid, ty, tp_scope, tp_bounds, self_ty, in_trait, bag);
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
                    if let Some(tdef) = resolve_trait_path(ctx, mid, &b.path, bag) {
                        out.push(HirWherePredicate::Bound {
                            ty: resolved_ty.clone(),
                            trait_def: tdef,
                        });
                    }
                }
            }
            WherePredicate::Equal { lhs, rhs, span } => {
                let (l_ty, _) =
                    resolve_type_expr(ctx, mid, lhs, tp_scope, tp_bounds, self_ty, in_trait, bag);
                let (r_ty, _) =
                    resolve_type_expr(ctx, mid, rhs, tp_scope, tp_bounds, self_ty, in_trait, bag);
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
                Ty::Optional(inner) if matches!(inner.as_ref(), Ty::Class { .. }) => {}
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
        if s.has_explicit_init {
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

        let init_def = ctx.def_gen.next_id();
        ctx.register_def(
            init_def,
            s.module_id,
            s.package_id,
            "init",
            syn_vis,
            DefKind::SynthesizedInit,
            s.span,
        );
        let copy_def = ctx.def_gen.next_id();
        ctx.register_def(
            copy_def,
            s.module_id,
            s.package_id,
            "copy",
            syn_vis,
            DefKind::SynthesizedCopy,
            s.span,
        );

        let self_ty = Ty::Struct {
            def: sid,
            args: s
                .generics
                .iter()
                .map(|g| Ty::Param {
                    id: g.id,
                    name: g.name.clone(),
                })
                .collect(),
        };

        let init_params: Vec<ParamSig> = s
            .fields
            .iter()
            .map(|f| ParamSig {
                ext_label: Some(f.name.clone()),
                int_name: f.name.clone(),
                ty: f.ty.clone(),
                is_sending: false,
                is_variadic: false,
                default_expr: f.default_expr.clone(),
                default_const: None,
                span: f.span,
            })
            .collect();
        let init_key = CallableKey::new(
            "init",
            init_params.iter().map(|p| p.ext_label.clone()).collect(),
        );
        ctx.funcs.insert(
            init_def,
            FuncSig {
                def_id: init_def,
                module_id: s.module_id,
                package_id: s.package_id,
                kind: FuncKind::SynthesizedInit,
                name: "init".to_string(),
                callable_key: init_key,
                vis: syn_vis,
                is_test: false,
                is_static: true,
                owner_def: Some(sid),
                owner_ty: Some(self_ty.clone()),
                trait_def: None,
                impl_id: None,
                generics: vec![],
                where_predicates: vec![],
                params: init_params,
                ret_ty: self_ty.clone(),
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: s.span,
            },
        );
        // Copy has every field optional (omitted fields copied from receiver).
        let copy_params: Vec<ParamSig> = s
            .fields
            .iter()
            .map(|f| ParamSig {
                ext_label: Some(f.name.clone()),
                int_name: f.name.clone(),
                ty: f.ty.clone(),
                is_sending: false,
                is_variadic: false,
                default_expr: None,
                default_const: Some(ConstValue::Void), // marks optional in overlap checking
                span: f.span,
            })
            .collect();
        let copy_key = CallableKey::new(
            "copy",
            copy_params.iter().map(|p| p.ext_label.clone()).collect(),
        );
        ctx.funcs.insert(
            copy_def,
            FuncSig {
                def_id: copy_def,
                module_id: s.module_id,
                package_id: s.package_id,
                kind: FuncKind::SynthesizedCopy,
                name: "copy".to_string(),
                callable_key: copy_key,
                vis: syn_vis,
                is_test: false,
                is_static: false,
                owner_def: Some(sid),
                owner_ty: Some(self_ty.clone()),
                trait_def: None,
                impl_id: None,
                generics: vec![],
                where_predicates: vec![],
                params: copy_params,
                ret_ty: self_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: s.span,
            },
        );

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
        let init_def = ctx.def_gen.next_id();
        ctx.register_def(
            init_def,
            c.module_id,
            c.package_id,
            "init",
            Vis::Private,
            DefKind::SynthesizedInit,
            c.span,
        );
        let self_ty = Ty::Class {
            def: cid,
            args: c
                .generics
                .iter()
                .map(|g| Ty::Param {
                    id: g.id,
                    name: g.name.clone(),
                })
                .collect(),
        };
        let init_params: Vec<ParamSig> = c
            .fields
            .iter()
            .map(|f| ParamSig {
                ext_label: Some(f.name.clone()),
                int_name: f.name.clone(),
                ty: f.ty.clone(),
                is_sending: false,
                is_variadic: false,
                default_expr: f.default_expr.clone(),
                default_const: None,
                span: f.span,
            })
            .collect();
        let init_key = CallableKey::new(
            "init",
            init_params.iter().map(|p| p.ext_label.clone()).collect(),
        );
        ctx.funcs.insert(
            init_def,
            FuncSig {
                def_id: init_def,
                module_id: c.module_id,
                package_id: c.package_id,
                kind: FuncKind::SynthesizedInit,
                name: "init".to_string(),
                callable_key: init_key,
                vis: Vis::Private,
                is_test: false,
                is_static: true,
                owner_def: Some(cid),
                owner_ty: Some(self_ty.clone()),
                trait_def: None,
                impl_id: None,
                generics: vec![],
                where_predicates: vec![],
                params: init_params,
                ret_ty: self_ty,
                ret_sending: false,
                has_body: false,
                ast_body: None,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: c.span,
            },
        );
        if let Some(cl) = ctx.classes.get_mut(&cid) {
            cl.synthesized_init = Some(init_def);
        }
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

/// Remaps synthetic or source `DefId`s inside an `ExternalModuleSummary` type
/// to the newly allocated `DefId`s in `def_remap` so methods on returned opaque
/// Rust handles resolve identically.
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
        } => Ty::Fn {
            params: params
                .iter()
                .map(|p| remap_external_ty(p, def_remap))
                .collect(),
            ret: Box::new(remap_external_ty(ret, def_remap)),
            param_sending: param_sending.clone(),
            ret_sending: *ret_sending,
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

/// Detects when a standalone source file lives inside a stdlib module directory
/// (`stdlib/<mod>/...`) so that module's private `__rt_*` runtime intrinsics are
/// seeded into the file's module scope during direct `finchc test` or `finch-lsp` checks.
fn detect_stdlib_dir_module(file_name: &str) -> Option<ModuleId> {
    let norm = file_name.replace('\\', "/");
    if norm == "stdlib/core/math.finch" || norm.ends_with("/stdlib/core/math.finch") {
        return Some(ModuleId::STD_MATH);
    }
    for &(dir, mid) in &[
        ("crypto", ModuleId::STD_CRYPTO),
        ("hash", ModuleId::STD_HASH),
        ("compress", ModuleId::STD_COMPRESS),
        ("regex", ModuleId::STD_REGEX),
        ("fs", ModuleId::STD_FS),
        ("tempfile", ModuleId::STD_TEMPFILE),
        ("watch", ModuleId::STD_WATCH),
        ("datetime", ModuleId::STD_DATETIME),
        ("sqlite", ModuleId::STD_SQLITE),
        ("http", ModuleId::STD_HTTP),
        ("bignum", ModuleId::STD_BIGNUM),
        ("mem", ModuleId::STD_MEM),
        ("tls", ModuleId::STD_TLS),
        ("process", ModuleId::STD_PROCESS),
    ] {
        let rel_prefix = format!("stdlib/{dir}/");
        let abs_needle = format!("/stdlib/{dir}/");
        if norm.starts_with(&rel_prefix) || norm.contains(&abs_needle) {
            return Some(mid);
        }
    }
    None
}
