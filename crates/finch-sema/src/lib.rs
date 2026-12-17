//! Semantic analysis, module resolution, type and trait checking, compiler synthesis,
//! isolation checking, exit-action verification, and `.meta` summaries for Finch.

pub mod assoc;
pub mod closures;
pub mod collect;
pub mod definite_init;
pub mod derive;
pub mod exhaustiveness;
pub mod exit_check;
pub mod hir;
pub mod ids;
pub mod infer;
pub mod isolation;
pub mod meta;
pub mod module_loader;
pub mod resolve;
pub mod traits;
pub mod ty;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{Diagnostic, DiagnosticBag, SourceMap, Span};
use finch_syntax::TargetEnv;

pub use hir::{
    CallTarget, CaptureMode, ConstValue, ExitEffectSummary, ExitViolationKind, ExitViolationReason,
    FuncKind, HirBlock, HirClass, HirClosureCapture, HirConformance, HirEnum, HirExpr, HirExprKind,
    HirField, HirFunction, HirImpl, HirLocal, HirMatchArm, HirModule, HirModuleLet, HirParam,
    HirPattern, HirPatternKind, HirStmt, HirStmtKind, HirStruct, HirTrait, MaxInvocations,
    ParamSummary, SemaMetrics, TypeFacts, TypedPackage, Vis,
};
pub use ids::{
    CallableKey, ClosureId, ConformanceId, DefId, LocalId, ModuleId, PackageId, TypeParamId,
    WellKnown,
};
pub use meta::{MetaError, ModuleSummary};
pub use module_loader::{
    ExternalFuncSummary, ExternalModuleSummary, ExternalParamSummary, ExternalTraitSummary,
    ExternalTypeSummary, ExternalUnselectedHint, ModuleInput, PackageInput, load_directory_input,
};
pub use ty::{IntKind, TupleFieldTy, Ty};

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
/// 3. Compiler trait synthesis (`: Encode`, `: Decode`, `: Debug`, `: Equatable`, `: Hashable`) (`derive`)
/// 4. Trait coherence, local associated-type inference & `where` group validation (`traits` + `assoc`)
/// 5. Synthesized field conformance verification (`derive`)
/// 6. Bidirectional type checking, constant evaluation, pattern exhaustiveness & definite init (`infer`, `exhaustiveness`, `definite_init`)
/// 7. Derived `Send`, Tarjan SCC cycle reachability, `Drop` acyclicity & module state checks (`isolation`)
/// 8. Interprocedural callback summaries, closure capture & stored-closure sharing proofs (`closures`)
/// 9. Region-based CFG isolation dataflow for `sending T` (`isolation`)
/// 10. Transitive `onExit` (direct + forwarded + indirect `scoped`) & `Drop.drop` verification (`exit_check`)
pub fn check_package(input: &PackageInput, config: SemaConfig) -> SemaOutput {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);

    // 1. Load & parse all files, verify acyclic import graph.
    let loaded = module_loader::load_package(input, target_env, &mut bag);

    // 2. Seed prelude/stdlib/externals & collect all declarations, visibility, overlaps, struct init/copy.
    let mut ctx = collect::SemaContext::new(&loaded);
    collect::collect_package(&mut ctx, &loaded, &mut bag);

    // 3. Expand compiler-synthesized traits (`: Encode, Decode, Debug, Equatable, Hashable`) BEFORE coherence.
    let pending_synthesis = derive::expand_synthesized_traits(&mut ctx, &mut bag);

    // 4. Coherence checking, special `Cursor`/`Drop`/`Send` trait rules, local associated-type inference.
    traits::check_traits_and_coherence(&mut ctx, &mut bag);

    // 5. Verify stored fields of synthesized types conform to their requested traits.
    derive::verify_synthesized_field_bounds(&ctx, &pending_synthesis, &mut bag);

    // 6. Bidirectional type checking, const eval, exhaustiveness, definite init -> typed HIR.
    let mut hir_modules = infer::check_all_bodies(&mut ctx, &mut bag);

    // 7. Derived `Send`, Tarjan SCC `can_cycle`/`reaches_cycle`, `Drop` acyclicity, module state checks.
    isolation::derive_type_facts_and_check_module_state(&mut ctx, &hir_modules, &mut bag);

    // 8. Interprocedural callback summary inference, closure captures, stored-closure sharing, `par let` & `Scope`.
    closures::analyze_closures_and_callbacks(&mut ctx, &mut hir_modules, &mut bag);

    // 9. Region-based CFG isolation dataflow for `sending T`.
    isolation::check_region_isolation(&ctx, &hir_modules, &mut bag);

    // 10. Transitive `onExit` (direct + forwarded + indirect `scoped`) & `Drop.drop` verifier.
    exit_check::verify_exit_actions_and_drops(&mut ctx, &hir_modules, &mut bag);

    bag.sort_deterministic();

    let def_names: HashMap<DefId, String> = ctx
        .defs
        .iter()
        .map(|(&id, info)| (id, info.name.clone()))
        .collect();

    let package = TypedPackage {
        package_id: ctx.package_id,
        package_name: ctx.package_name,
        root_module: ctx.root_module,
        modules: hir_modules,
        def_names,
        type_facts: ctx.type_facts,
        conformances: ctx.conformances,
        callback_summaries: ctx.callback_summaries,
        exit_summaries: ctx.exit_summaries,
        metrics: ctx.metrics,
    };

    SemaOutput {
        package,
        source_map: loaded.source_map,
        diagnostics: bag,
    }
}

fn target_env_for(target: SupportedTarget) -> TargetEnv<'static> {
    match target {
        SupportedTarget::MacOsArm64 => TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        SupportedTarget::LinuxArm64 => TargetEnv {
            os: "Linux",
            arch: "arm64",
        },
        SupportedTarget::LinuxX86_64 => TargetEnv {
            os: "Linux",
            arch: "x86_64",
        },
    }
}
