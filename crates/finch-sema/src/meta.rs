//! Versioned, fingerprinted `.meta` module summaries for separate compilation
//! and incremental invalidation (`guide/src/modules-and-workspaces.md`).
//!
//! Four structured sections matching the book specification:
//! 1. [`MetaIdentity`]: format & compiler versions, ABI version, package/module IDs,
//!    target triple, dependency fingerprints, consulted prelude names, and deterministic fingerprint.
//! 2. [`MetaTypeEntry`]: public structs/classes/enums/aliases, fields, cases, synthesized
//!    memberwise `init`/`copy` visibility, `Send` & cycle reachability facts.
//! 3. [`MetaFuncEntry`] / [`MetaConformanceEntry`]: ordered-label signatures, inferred
//!    callback and ownership summaries, exit safety, associated types and witness slots.
//! 4. [`MetaTemplateEntry`]: generic & trait-default body templates and content fingerprints
//!    for downstream monomorphization & invalidation.

mod fingerprint;
mod invalidation;
pub use invalidation::{InvalidationReason, InvalidationStatus, classify_invalidation};

use core::hash::Hasher;
use std::collections::BTreeMap;

use finch_abi::{ABI_VERSION, SupportedTarget};
use finch_syntax::ast::TypeDeclKind;
use serde::{Deserialize, Serialize};

use crate::hir::{
    ConstValue, ExitEffectSummary, HirField, HirGenericParam, HirModule, HirWherePredicate,
    ParamSummary, TypeFacts, TypedPackage, Vis,
};
use crate::ids::{CallableKey, DefId, ModuleId, WellKnown};
use crate::module_loader::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalOrigin, ExternalParamSummary,
    ExternalTraitSummary, ExternalTypeSummary,
};
use crate::ty::Ty;
use fingerprint::{Fnv1aHasher, fingerprint_func_body};

/// Version 5 records field stores between arguments, receivers and results,
/// and how many times a method can invoke a callback through its receiver or
/// arguments. Clients need both facts before permitting an exclusive move.
/// Version 6 numbers user declarations from 1024 instead of 512. An older
/// summary could name a built-in declaration by mistake.
/// Version 7 records labels and defaults of enum cases, and public constants.
/// Version 10 names the owner of a method or constant and each trait by
/// declaration, where older summaries wrote the name alone.
/// Version 11 writes a `nil` pattern as the `.none` case in a body template.
/// Version 12 records the receiver of a method as one input of its ownership
/// summary. Only that summary says whether a call returns or keeps an input.
/// Version 13 fingerprints a captured `par let` binding as a snapshot. Its
/// capture mode of its own said nothing that `forced_par_joins` does not.
pub const META_FORMAT_VERSION: u32 = 13;
/// Compiler version string embedded in `.meta` files.
pub const COMPILER_VERSION: &str = finch_abi::TOOLCHAIN_VERSION;

/// Section 1: Identity, target, ABI, and dependency fingerprints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaIdentity {
    pub format_version: u32,
    pub compiler_version: String,
    pub abi_version: u32,
    pub package_name: String,
    pub module_name: String,
    pub target: String,
    pub fingerprint: u64,
    pub dependency_fingerprints: BTreeMap<String, u64>,
    pub consulted_prelude_names: Vec<String>,
}

fn field_entry(field: &HirField) -> MetaFieldEntry {
    MetaFieldEntry {
        name: field.name.clone(),
        is_pub: field.vis.is_pub(),
        is_var: field.is_var,
        is_weak: field.is_weak,
        ty: field.ty.clone(),
        has_default: field.has_default,
        default_const: field.default_const.clone(),
    }
}

/// Public stored field recorded in `.meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaFieldEntry {
    pub name: String,
    pub is_pub: bool,
    pub is_var: bool,
    pub is_weak: bool,
    pub ty: Ty,
    pub has_default: bool,
    pub default_const: Option<ConstValue>,
}

/// Public enum case recorded in `.meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaEnumCaseEntry {
    pub tag: u32,
    pub name: String,
    pub payload: Vec<Ty>,
    pub labels: Vec<Option<String>>,
    pub defaults: Vec<Option<ConstValue>>,
}

/// Kind of nominal type recorded in `.meta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetaTypeKind {
    Struct,
    Class,
    Actor,
    Enum,
    TypeAlias,
}

/// Section 2: Public type definition, layout/visibility metadata, and `Send`/cycle facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaTypeEntry {
    pub source_def_id: DefId,
    pub name: String,
    pub kind: MetaTypeKind,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub fields: Vec<MetaFieldEntry>,
    pub cases: Vec<MetaEnumCaseEntry>,
    pub alias_target: Option<Ty>,
    pub synthesized_init_pub: bool,
    pub synthesized_copy_pub: bool,
    pub facts: TypeFacts,
}

impl MetaTypeEntry {
    /// An entry without members or facts.
    fn new(id: DefId, name: &str, kind: MetaTypeKind, generics: &[HirGenericParam]) -> Self {
        Self {
            source_def_id: id,
            name: name.to_string(),
            kind,
            generics: generics.to_vec(),
            where_predicates: Vec::new(),
            fields: Vec::new(),
            cases: Vec::new(),
            alias_target: None,
            synthesized_init_pub: false,
            synthesized_copy_pub: false,
            facts: TypeFacts::default(),
        }
    }
}

/// Parameter signature recorded in `.meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaParamEntry {
    pub ext_label: Option<String>,
    pub int_name: String,
    pub ty: Ty,
    pub is_sending: bool,
    pub is_variadic: bool,
    pub has_default: bool,
    pub default_const: Option<ConstValue>,
}

/// Section 3a: Exported function or method signature with inferred callback & exit summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaFuncEntry {
    pub name: String,
    pub callable_key: CallableKey,
    /// The owner as the symbol and the templates spell it.
    pub owner_type: Option<String>,
    /// The nominal type a method belongs to.
    pub owner: Option<DefId>,
    pub is_init: bool,
    pub is_static: bool,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub params: Vec<MetaParamEntry>,
    pub ret_ty: Ty,
    pub callback_summaries: Vec<ParamSummary>,
    /// Cross-module aliasing, retention and task-transfer effects. Absent
    /// for foreign declarations with no Finch body.
    #[serde(default)]
    pub ownership_summary: Option<crate::OwnershipSummary>,
    pub exit_summary: ExitEffectSummary,
    pub symbol: String,
}

/// A public `let` of the module, or a public `static let` of a public type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaConstantEntry {
    pub owner_type: Option<String>,
    /// The type of a `static let`.
    pub owner: Option<DefId>,
    pub name: String,
    pub ty: Ty,
    pub value: Option<ConstValue>,
}

/// A trait as a summary names it. The ids of another module differ from one
/// compilation to the next, so its traits go by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetaTraitRef {
    /// A trait of this module by its `source_def_id`, or a built-in one.
    Local(DefId),
    /// A public trait of another module.
    Named { module: String, name: String },
}

/// Section 3b: Exported trait definition in `.meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaTraitEntry {
    pub source_def_id: DefId,
    pub name: String,
    pub supertraits: Vec<MetaTraitRef>,
    pub assoc_types: Vec<String>,
    pub methods: Vec<MetaFuncEntry>,
}

/// Section 3c: Exported trait conformance with associated-type bindings and witness slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaConformanceEntry {
    pub trait_def: MetaTraitRef,
    pub target_ty: Ty,
    pub generics: Vec<HirGenericParam>,
    pub where_predicates: Vec<HirWherePredicate>,
    pub assoc_bindings: BTreeMap<String, Ty>,
    pub witness_methods: Vec<(CallableKey, String)>,
    pub is_synthesized: bool,
}

/// Section 4: Generic or trait-default body template fingerprint for specialization invalidation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaTemplateEntry {
    pub owner_type: Option<String>,
    pub callable_key: CallableKey,
    pub is_trait_default: bool,
    pub body_fingerprint: u64,
    pub serialized_signature: String,
}

/// Complete 4-section `.meta` summary for one compiled Finch module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleSummary {
    pub identity: MetaIdentity,
    pub types: Vec<MetaTypeEntry>,
    pub traits: Vec<MetaTraitEntry>,
    pub functions: Vec<MetaFuncEntry>,
    pub constants: Vec<MetaConstantEntry>,
    pub conformances: Vec<MetaConformanceEntry>,
    pub templates: Vec<MetaTemplateEntry>,
}

/// Error returned when validating or deserializing a `.meta` summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaError {
    Serialization(String),
    Incompatible {
        field: &'static str,
        expected: String,
        actual: String,
    },
}

impl core::fmt::Display for MetaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Serialization(msg) => write!(f, "`.meta` serialization error: {msg}"),
            Self::Incompatible {
                field,
                expected,
                actual,
            } => write!(
                f,
                "`.meta` mismatch on `{field}`: expected `{expected}`, found `{actual}`"
            ),
        }
    }
}

impl std::error::Error for MetaError {}

impl ModuleSummary {
    /// Builds a deterministic, fingerprinted [`ModuleSummary`] for `module_id` from a
    /// type-checked [`TypedPackage`].
    pub fn from_typed_package(
        pkg: &TypedPackage,
        module_id: ModuleId,
        target: SupportedTarget,
        dependency_fingerprints: BTreeMap<String, u64>,
    ) -> Option<Self> {
        let hmod = pkg.modules.get(&module_id)?;

        // ---- Section 2: Public Types ----
        let mut types = Vec::new();
        let facts = |def| pkg.type_facts.get(&def).cloned().unwrap_or_default();
        for record in hmod.records().filter(|r| r.vis.is_pub()) {
            let kind = match record.kind {
                TypeDeclKind::Struct => MetaTypeKind::Struct,
                TypeDeclKind::Class => MetaTypeKind::Class,
                TypeDeclKind::Actor => MetaTypeKind::Actor,
            };
            let generated = record.memberwise.as_ref();
            let is_generated_pub = generated.is_some_and(|ops| ops.vis.is_pub());
            types.push(MetaTypeEntry {
                fields: record.fields.iter().map(field_entry).collect(),
                synthesized_init_pub: is_generated_pub,
                synthesized_copy_pub: is_generated_pub,
                where_predicates: record.where_predicates.clone(),
                facts: facts(record.def_id),
                ..MetaTypeEntry::new(record.def_id, &record.name, kind, &record.generics)
            });
        }
        for e in hmod.enums.iter().filter(|e| e.vis.is_pub()) {
            let cases = e.cases.iter().map(|c| MetaEnumCaseEntry {
                tag: c.tag,
                name: c.name.clone(),
                payload: c.payload.clone(),
                labels: c.labels.clone(),
                defaults: c
                    .defaults
                    .iter()
                    .map(|d| d.as_ref().and_then(|d| d.value.clone()))
                    .collect(),
            });
            types.push(MetaTypeEntry {
                cases: cases.collect(),
                where_predicates: e.where_predicates.clone(),
                facts: facts(e.def_id),
                ..MetaTypeEntry::new(e.def_id, &e.name, MetaTypeKind::Enum, &e.generics)
            });
        }
        for ta in hmod.type_aliases.iter().filter(|ta| ta.vis.is_pub()) {
            types.push(MetaTypeEntry {
                alias_target: Some(ta.target.clone()),
                ..MetaTypeEntry::new(ta.def_id, &ta.name, MetaTypeKind::TypeAlias, &ta.generics)
            });
        }
        types.sort_by(|a, b| a.name.cmp(&b.name));

        let is_public = |def| types.iter().any(|t| t.source_def_id == def);
        let trait_ref = |def: DefId| {
            if def.raw() < WellKnown::FIRST_USER_DEF || hmod.traits.iter().any(|t| t.def_id == def)
            {
                MetaTraitRef::Local(def)
            } else {
                MetaTraitRef::Named {
                    module: pkg.trait_modules.get(&def).cloned().unwrap_or_default(),
                    name: pkg.def_name(def),
                }
            }
        };
        let mut constants: Vec<_> = hmod
            .module_lets
            .iter()
            .filter(|l| l.vis.is_pub() && l.owner.is_none_or(is_public))
            .map(|l| MetaConstantEntry {
                owner_type: l.owner.map(|owner| pkg.def_name(owner)),
                owner: l.owner,
                name: l.name.clone(),
                ty: l.ty.clone(),
                value: l.const_val.clone(),
            })
            .collect();
        constants.sort_by(|a, b| (&a.owner_type, &a.name).cmp(&(&b.owner_type, &b.name)));

        // ---- Section 3: Traits, Public Functions & Inherent Methods, Conformances ----
        let mut traits = Vec::new();
        let mut templates = Vec::new();

        for tr in &hmod.traits {
            if !tr.vis.is_pub() {
                continue;
            }
            let methods: Vec<MetaFuncEntry> = tr
                .methods
                .iter()
                .map(|m| {
                    let entry = build_func_entry(pkg, hmod, Some(&tr.name), None, m);
                    if m.body.is_some() {
                        templates.push(MetaTemplateEntry {
                            owner_type: Some(tr.name.clone()),
                            callable_key: m.callable_key.clone(),
                            is_trait_default: true,
                            body_fingerprint: fingerprint_func_body(m),
                            serialized_signature: entry.symbol.clone(),
                        });
                    }
                    entry
                })
                .collect();
            traits.push(MetaTraitEntry {
                source_def_id: tr.def_id,
                name: tr.name.clone(),
                supertraits: tr.supertraits.iter().map(|&d| trait_ref(d)).collect(),
                assoc_types: tr.assoc_types.iter().map(|a| a.name.clone()).collect(),
                methods,
            });
        }
        traits.sort_by(|a, b| a.name.cmp(&b.name));

        let mut functions = Vec::new();
        for f in &hmod.functions {
            if f.vis == Vis::Pub && !f.is_test {
                let entry = build_func_entry(pkg, hmod, None, None, f);
                if !f.generics.is_empty() {
                    templates.push(MetaTemplateEntry {
                        owner_type: None,
                        callable_key: f.callable_key.clone(),
                        is_trait_default: false,
                        body_fingerprint: fingerprint_func_body(f),
                        serialized_signature: entry.symbol.clone(),
                    });
                }
                functions.push(entry);
            }
        }
        for imp in &hmod.impls {
            if imp.trait_def.is_some() {
                continue;
            }
            let owner_name = pkg.display_ty(&imp.target_ty);
            let owner = imp.target_ty.nominal_def();
            for m in &imp.methods {
                if m.vis == Vis::Pub {
                    let entry = build_func_entry(pkg, hmod, Some(&owner_name), owner, m);
                    if !imp.generics.is_empty() || !m.generics.is_empty() {
                        templates.push(MetaTemplateEntry {
                            owner_type: Some(owner_name.clone()),
                            callable_key: m.callable_key.clone(),
                            is_trait_default: false,
                            body_fingerprint: fingerprint_func_body(m),
                            serialized_signature: entry.symbol.clone(),
                        });
                    }
                    functions.push(entry);
                }
            }
        }
        functions.sort_by(|a, b| {
            (&a.owner_type, &a.callable_key).cmp(&(&b.owner_type, &b.callable_key))
        });

        let mut conformances = Vec::new();
        for conf in &pkg.conformances {
            if conf.module_id != module_id {
                continue;
            }
            let witness_methods: Vec<(CallableKey, String)> = conf
                .method_impls
                .iter()
                .map(|(k, &mdef)| (k.clone(), pkg.def_name(mdef)))
                .collect();
            conformances.push(MetaConformanceEntry {
                trait_def: trait_ref(conf.trait_def),
                target_ty: conf.target_ty.clone(),
                generics: conf.generics.clone(),
                where_predicates: conf.where_predicates.clone(),
                assoc_bindings: conf.assoc_bindings.clone(),
                witness_methods,
                is_synthesized: conf.is_synthesized,
            });
        }

        let mut summary = Self {
            identity: MetaIdentity {
                format_version: META_FORMAT_VERSION,
                compiler_version: COMPILER_VERSION.to_string(),
                abi_version: ABI_VERSION,
                package_name: pkg.package_name.clone(),
                module_name: hmod.name.clone(),
                target: target.canonical_triple().to_string(),
                fingerprint: 0,
                dependency_fingerprints,
                consulted_prelude_names: hmod.consulted_prelude_names.clone(),
            },
            types,
            traits,
            functions,
            constants,
            conformances,
            templates,
        };
        summary.identity.fingerprint = summary.recompute_fingerprint();
        Some(summary)
    }

    /// Computes a deterministic 64-bit FNV-1a fingerprint over all public interface
    /// facts, callback and ownership effects, exit summaries, `Send`/cycle facts and templates.
    pub fn recompute_fingerprint(&self) -> u64 {
        let identity = MetaIdentity {
            fingerprint: 0,
            ..self.identity.clone()
        };
        let view = ModuleSummaryFingerprintView {
            identity: &identity,
            types: &self.types,
            traits: &self.traits,
            functions: &self.functions,
            constants: &self.constants,
            conformances: &self.conformances,
            templates: &self.templates,
        };
        let mut hasher = Fnv1aHasher::default();
        if serde_json::to_writer(&mut hasher, &view).is_err() {
            return Fnv1aHasher::default().finish();
        }
        hasher.finish()
    }

    /// Serializes this `.meta` summary to pretty JSON.
    pub fn to_json(&self) -> Result<String, MetaError> {
        serde_json::to_string_pretty(self).map_err(|e| MetaError::Serialization(e.to_string()))
    }

    /// Deserializes a `.meta` summary. Call [`Self::verify_compatibility`] before import.
    pub fn from_json(json: &str) -> Result<Self, MetaError> {
        let summary: Self =
            serde_json::from_str(json).map_err(|e| MetaError::Serialization(e.to_string()))?;
        Ok(summary)
    }

    /// Verifies that this `.meta` summary matches the expected format version, ABI version,
    /// target triple, and integrity fingerprint.
    pub fn verify_compatibility(&self, expected_target: SupportedTarget) -> Result<(), MetaError> {
        if self.identity.format_version != META_FORMAT_VERSION {
            return Err(MetaError::Incompatible {
                field: "format_version",
                expected: META_FORMAT_VERSION.to_string(),
                actual: self.identity.format_version.to_string(),
            });
        }
        if self.identity.abi_version != ABI_VERSION {
            return Err(MetaError::Incompatible {
                field: "abi_version",
                expected: ABI_VERSION.to_string(),
                actual: self.identity.abi_version.to_string(),
            });
        }
        if self.identity.target != expected_target.canonical_triple() {
            return Err(MetaError::Incompatible {
                field: "target",
                expected: expected_target.canonical_triple().to_string(),
                actual: self.identity.target.clone(),
            });
        }
        let recomputed = self.recompute_fingerprint();
        if self.identity.fingerprint != recomputed {
            return Err(MetaError::Incompatible {
                field: "fingerprint",
                expected: format!("{recomputed:#018x}"),
                actual: format!("{:#018x}", self.identity.fingerprint),
            });
        }
        Ok(())
    }

    /// Returns `true` if changes between `old` and `self` require re-checking downstream
    /// importers (`guide/src/modules-and-workspaces.md`).
    ///
    /// Editing a private function body that does not alter exported types, signatures,
    /// `Send`/cycle facts, callback summaries, exit summaries, or generic/default templates
    /// produces an identical fingerprint -> returns `false`!
    pub fn invalidates_downstream(&self, previous: &Self) -> bool {
        self.identity.fingerprint != previous.identity.fingerprint
    }

    /// Converts this `.meta` summary into an [`ExternalModuleSummary`] that downstream
    /// compilations can import without re-parsing this module's source files!
    pub fn to_external_module_summary(&self) -> ExternalModuleSummary {
        let types = self
            .types
            .iter()
            .map(|t| ExternalTypeSummary {
                name: t.name.clone(),
                generic_params: t.generics.iter().map(|g| g.name.clone()).collect(),
                facts: t.facts.clone(),
                source_def_id: Some(t.source_def_id),
            })
            .collect();
        let traits = self
            .traits
            .iter()
            .map(|tr| ExternalTraitSummary {
                name: tr.name.clone(),
                assoc_types: tr.assoc_types.clone(),
                methods: tr.methods.iter().map(meta_func_to_external).collect(),
            })
            .collect();
        let functions = self.functions.iter().map(meta_func_to_external).collect();
        ExternalModuleSummary {
            package_name: self.identity.package_name.clone(),
            module_name: self.identity.module_name.clone(),
            origin: ExternalOrigin::FinchMeta(Box::new(self.clone())),
            types,
            traits,
            functions,
            unselected_hints: Vec::new(),
        }
    }
}

fn meta_func_to_external(m: &MetaFuncEntry) -> ExternalFuncSummary {
    ExternalFuncSummary {
        name: m.name.clone(),
        owner_type: m.owner_type.clone(),
        is_static: m.is_static,
        params: m
            .params
            .iter()
            .map(|p| ExternalParamSummary {
                external_label: p.ext_label.clone(),
                internal_name: p.int_name.clone(),
                ty: p.ty.clone(),
                is_sending: p.is_sending,
                has_default: p.has_default,
            })
            .collect(),
        ret_ty: m.ret_ty.clone(),
        ret_sending: false,
        c_symbol: Some(m.symbol.clone()),
        is_blocking: m.exit_summary.can_block,
        is_audited_exit_safe: m.exit_summary.audited_safe,
        callback_summaries: m.callback_summaries.clone(),
        ownership_summary: m.ownership_summary.clone(),
        exit_summary: Some(m.exit_summary.clone()),
    }
}

fn build_func_entry(
    pkg: &TypedPackage,
    hmod: &HirModule,
    owner_type: Option<&str>,
    owner: Option<DefId>,
    f: &crate::hir::HirFunction,
) -> MetaFuncEntry {
    let symbol = match owner_type {
        Some(owner) => format!(
            "{}__{}__{}__{}",
            pkg.package_name, hmod.name, owner, f.callable_key
        ),
        None => format!("{}__{}__{}", pkg.package_name, hmod.name, f.callable_key),
    };
    MetaFuncEntry {
        name: f.name.clone(),
        callable_key: f.callable_key.clone(),
        owner_type: owner_type.map(ToString::to_string),
        owner,
        is_init: f.kind == crate::hir::FuncKind::Init,
        is_static: f.is_static,
        generics: f.generics.clone(),
        where_predicates: f.where_predicates.clone(),
        params: f
            .params
            .iter()
            .map(|p| MetaParamEntry {
                ext_label: p.ext_label.clone(),
                int_name: p.int_name.clone(),
                ty: p.ty.clone(),
                is_sending: p.is_sending,
                is_variadic: p.is_variadic,
                has_default: p.has_default,
                default_const: p.default_const.clone(),
            })
            .collect(),
        ret_ty: f.ret_ty.clone(),
        ownership_summary: pkg.ownership_summaries.get(&f.def_id).cloned(),
        callback_summaries: pkg
            .callback_summaries
            .get(&f.def_id)
            .cloned()
            .unwrap_or_default(),
        exit_summary: pkg
            .exit_summaries
            .get(&f.def_id)
            .cloned()
            .unwrap_or_default(),
        symbol,
    }
}

#[derive(Serialize)]
struct ModuleSummaryFingerprintView<'a> {
    identity: &'a MetaIdentity,
    types: &'a [MetaTypeEntry],
    traits: &'a [MetaTraitEntry],
    functions: &'a [MetaFuncEntry],
    constants: &'a [MetaConstantEntry],
    conformances: &'a [MetaConformanceEntry],
    templates: &'a [MetaTemplateEntry],
}
