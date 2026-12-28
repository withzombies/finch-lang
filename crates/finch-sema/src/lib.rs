//! Semantic analysis, module resolution, type and trait checking, compiler synthesis,
//! isolation checking, exit-action verification, and `.meta` summaries for Finch.

pub mod api;
pub mod assoc;
mod check_loaded;
pub use check_loaded::check_loaded_package_for;
mod closures;
pub mod collect;
mod constant_names;
mod definite_init;
mod derive;
mod exhaustiveness;
mod exit_check;
mod first_stores;
mod formatting;
mod generic_recursion;
pub mod graph;
mod hints;
pub mod hir;
pub mod ids;
mod infer;
pub mod isolation;
pub mod language_forms;
pub mod meta;
pub mod module_loader;
mod noncopyable;
pub mod operators;
mod ownership;
pub use ownership::OwnershipSummary;
mod packed_files;
pub mod presentation;
mod process_text;
pub mod ranges;
mod resolve;
mod self_builds;
#[cfg(test)]
mod toolchain_names;
pub mod traits;
pub mod ty;
mod type_bounds;
pub mod updates;
mod value_layout;
pub mod visit;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use std::collections::BTreeMap;
use std::path::Path;

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{Diagnostic, DiagnosticBag, SourceMap, Span};
use finch_syntax::TargetEnv;

pub use hir::{
    CallTarget, CaptureMode, ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason,
    FuncKind, HirBlock, HirClosureCapture, HirConformance, HirEnum, HirExpr, HirExprKind, HirField,
    HirFunction, HirImpl, HirLocal, HirMatchArm, HirModule, HirModuleLet, HirParam, HirPattern,
    HirPatternKind, HirRecord, HirStmt, HirStmtKind, HirTrait, MaxInvocations, NumericConversion,
    ParamSummary, SemaMetrics, TypeFacts, TypedPackage, Vis,
};
pub use ids::{
    CallableKey, ClosureId, ConformanceId, DefId, LocalId, ModuleId, PackageId, TypeParamId,
    WellKnown,
};
pub use infer::properties::{BuiltinProperty, FloatTest};
pub use meta::{MetaError, ModuleSummary};
pub use module_loader::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalOrigin, ExternalParamSummary,
    ExternalTraitSummary, ExternalTypeSummary, ExternalUnselectedHint, ImportGraph, ModuleInput,
    PackageInput, PackedModule, child_module_name, include_source_dir, load_directory_input,
    source_root_of,
};
pub use ty::{BuiltinOwner, IntKind, TupleFieldTy, Ty};

/// Configuration for running semantic analysis.
#[derive(Debug, Clone, Copy)]
pub struct SemaConfig {
    pub target: SupportedTarget,
}

impl Default for SemaConfig {
    fn default() -> Self {
        Self {
            target: SupportedTarget::MacOsArm64,
        }
    }
}

/// Complete output of `finch-sema`: typed HIR package, source map, and diagnostics.
#[derive(Debug)]
pub struct SemaOutput {
    pub package: TypedPackage,
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
}

impl SemaOutput {
    /// Returns `true` if semantic analysis succeeded with zero errors.
    pub fn is_ok(&self) -> bool {
        !self.diagnostics.has_errors()
    }

    /// Emits a `.meta` summary for `module_id` using `target`.
    pub fn emit_module_summary(
        &self,
        module_id: ModuleId,
        target: SupportedTarget,
    ) -> Option<ModuleSummary> {
        ModuleSummary::from_typed_package(&self.package, module_id, target, BTreeMap::new())
    }
}

/// Convenience entry point: parses and type-checks a single `.finch` source string.
pub fn check_source(file_name: impl Into<String>, source: impl Into<String>) -> SemaOutput {
    check_package(
        &PackageInput::single_file(file_name, source),
        SemaConfig::default(),
    )
}

/// Convenience entry point: loads a directory tree as a Finch package (directory-as-module)
/// and runs the full semantic analysis pipeline.
pub fn check_directory(
    root_dir: &Path,
    package_name: impl Into<String>,
    config: SemaConfig,
) -> std::io::Result<SemaOutput> {
    let input = load_directory_input(root_dir, package_name)?;
    Ok(check_package(&input, config))
}

/// Runs the complete Finch semantic analysis pipeline on `input`:
/// 1. Module loading, parsing & acyclic import graph validation (`module_loader`)
/// 2. Declaration collection, visibility checks & struct memberwise `init`/`copy` synthesis (`collect` + `resolve`)
/// 3. Inline storage that would contain itself (`value_layout`)
/// 4. Compiler trait synthesis (`: Encode`, `: Decode`, `: Debug`, `: Equatable`, `: Hashable`) (`derive`)
/// 5. Trait coherence, local associated-type inference & `where` group validation (`traits` + `assoc`)
/// 6. Synthesized field conformance verification (`derive`)
/// 7. Bidirectional type checking, constant evaluation, pattern exhaustiveness & definite init (`infer`, `exhaustiveness`, `definite_init`)
/// 8. Bounds of the type arguments in every declaration and body (`type_bounds`)
/// 9. Generic calls that need ever larger types, if nothing failed so far (`generic_recursion`)
/// 10. Derived `Send`, strong reference cycle reachability, `Drop` acyclicity & module state checks (`isolation`)
/// 11. Interprocedural callback summaries, closure capture & stored-closure sharing proofs (`closures`)
/// 12. Region-based CFG isolation dataflow for caller-side `move` (`ownership`)
/// 13. The first assignment to each `var` declared without a value (`first_stores`)
/// 14. Transitive `onExit` (direct + forwarded + indirect `scoped`) & `Drop.drop` verification (`exit_check`)
pub fn check_package(input: &PackageInput, config: SemaConfig) -> SemaOutput {
    check_package_for(input, config, ImportGraph::Tests)
}

/// Check a package in the selected graph. Production builds omit test
/// declarations and their private dependencies before name resolution.
pub fn check_package_for(
    input: &PackageInput,
    config: SemaConfig,
    graph: ImportGraph,
) -> SemaOutput {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);
    let loaded = module_loader::load_package_for(input, target_env, graph, &mut bag);
    let package = analyze_loaded_package(&loaded, &mut bag).into_typed_package();
    bag.sort_deterministic();
    if bag.has_errors()
        && input.modules.len() == 1
        && input.external_modules.is_empty()
        && let Some(problem) = module_loader::copied_stdlib_diagnostic(&loaded, &bag)
    {
        bag = DiagnosticBag::new();
        bag.emit(problem);
    }

    SemaOutput {
        package,
        source_map: loaded.source_map,
        diagnostics: bag,
    }
}

/// Full front-end state. Editors need declarations as well as typed bodies.
/// Batch clients can discard the lookup tables with [`Self::into_typed_package`].
pub struct PackageAnalysis {
    pub ctx: collect::SemaContext,
    pub modules: BTreeMap<ModuleId, HirModule>,
}

impl PackageAnalysis {
    /// Transfer the results needed for lowering, linting and metadata emission.
    pub fn into_typed_package(self) -> TypedPackage {
        let Self { ctx, modules } = self;
        let mut prelude_enums: Vec<_> = ctx
            .enums
            .values()
            .filter(|e| e.module_id == ModuleId::PRELUDE)
            .map(HirEnum::from)
            .collect();
        prelude_enums.sort_unstable_by_key(|e| e.def_id);
        TypedPackage {
            erased_impl_bounds: traits::erased_impl_bounds(&ctx),
            prelude_requirements: ctx
                .traits
                .values()
                .filter(|t| t.module_id == ModuleId::PRELUDE)
                .flat_map(|t| &t.methods)
                .filter_map(|id| ctx.funcs.get(id).map(|sig| (*id, sig.into())))
                .collect(),
            builtin_signatures: ctx
                .funcs
                .iter()
                .filter(|(id, sig)| {
                    sig.trait_def.is_none() && WellKnown::from_def_id(**id).is_some()
                })
                .map(|(id, sig)| (*id, sig.into()))
                .collect(),
            package_id: ctx.package_id,
            package_name: ctx.package_name,
            root_module: ctx.root_module,
            modules,
            prelude_enums,
            trait_modules: ctx
                .traits
                .values()
                .filter_map(|t| Some((t.def_id, ctx.modules.get(&t.module_id)?.name.clone())))
                .collect(),
            def_names: ctx
                .defs
                .into_iter()
                .map(|(id, info)| (id, info.name))
                .collect(),
            runtime_builtins: ctx.runtime_builtins,
            runtime_symbols: ctx.runtime_symbols,
            rust_functions: ctx.rust_functions,
            rust_descriptors: ctx.rust_descriptors,
            type_facts: ctx.type_facts,
            conformances_by_trait: hir::ConformancesByTrait::new(&ctx.conformances),
            conformances: ctx.conformances,
            callback_summaries: ctx.callback_summaries,
            ownership_summaries: ctx.ownership_summaries,
            exit_summaries: ctx.exit_summaries,
            metrics: ctx.metrics,
        }
    }
}

/// Check an already parsed import graph. Both editor overlays and batch builds
/// use this pass order. The caller adds any tool-specific diagnostics and sorts
/// the bag once before reporting. The syntax trees stay with the caller.
pub fn analyze_loaded_package(
    loaded: &module_loader::LoadedPackage,
    bag: &mut DiagnosticBag,
) -> PackageAnalysis {
    // The largest recursive frames belong to expression inference. In
    // debug builds each call can occupy tens of KiB. The parser bounds
    // the tree, but a permitted chain can still exceed a host thread's
    // stack, especially in an editor or test worker.
    let inline_limit = if cfg!(debug_assertions) { 20 } else { 128 };
    let deep = loaded
        .modules
        .values()
        .flat_map(|m| &m.files)
        .find(|file| file.tree_height > inline_limit);
    let Some(file) = deep else {
        return analyze(loaded, bag);
    };
    let result = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("finch-sema".into())
            .stack_size(32 * 1024 * 1024)
            .spawn_scoped(scope, || analyze(loaded, bag))
            .map(|worker| worker.join())
    });
    match result {
        Ok(Ok(analysis)) => analysis,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(err) => {
            bag.emit(
                finch_diagnostics::Diagnostic::error(format!("cannot start type checker: {err}"))
                    .with_primary_label(file.span, "this file needs a larger compiler stack"),
            );
            PackageAnalysis {
                ctx: collect::SemaContext::new(loaded),
                modules: BTreeMap::new(),
            }
        }
    }
}

fn analyze(loaded: &module_loader::LoadedPackage, bag: &mut DiagnosticBag) -> PackageAnalysis {
    let mut ctx = collect::SemaContext::new(loaded);
    let bodies = collect::collect_package(&mut ctx, loaded, bag);
    value_layout::check(&ctx, bag);

    // Coherence must see synthesized impls before field bounds are checked.
    let pending_synthesis = derive::expand_synthesized_traits(&mut ctx, bag);
    traits::check_traits_and_coherence(&mut ctx, bag);
    derive::verify_synthesized_field_bounds(&mut ctx, &pending_synthesis, bag);

    let mut modules = infer::check_all_bodies(&mut ctx, &bodies, bag);
    drop(bodies);
    ctx.cache_function_where_envs(&modules);
    for module in modules.values() {
        type_bounds::check_declarations(&mut ctx, module, bag);
    }
    ctx.show_tests();
    // Only complete calls and layouts have reliable parameter mappings.
    // In particular, an infinite inline layout already has a diagnostic.
    if !bag.has_errors() {
        generic_recursion::check(&ctx, &modules, bag);
    }
    isolation::derive_type_facts_and_check_module_state(&mut ctx, &modules, bag);
    closures::analyze_closures_and_callbacks(&mut ctx, &mut modules, bag);
    ownership::check_region_isolation(&mut ctx, &mut modules, bag);
    first_stores::check(&modules, bag);
    exit_check::verify_exit_actions_and_drops(&mut ctx, &modules, bag);

    PackageAnalysis { ctx, modules }
}

/// Conditional compilation environment shared by parsing and test selection.
pub fn target_env_for(target: SupportedTarget) -> TargetEnv<'static> {
    TargetEnv::new(target.finch_os(), target.finch_arch())
}
