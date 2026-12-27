//! Clippy-style static linter for Finch operating on parsed `finch-syntax` AST
//! and type-checked `finch-sema` HIR, emitting rich source-spanned warnings via
//! `finch-diagnostics`.

mod catalog;
pub mod fixes;
pub use fixes::LintFix;
pub mod rules;
pub mod suppression;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{
    ColorMode, Diagnostic, DiagnosticBag, DiagnosticEmitter, FileId, SourceMap, Span,
};
use finch_sema::{
    DefId, ExitEffectSummary, HirConformance, HirModule, ModuleId, PackageInput, ParamSummary,
    SemaConfig, TypedPackage, check_package, target_env_for,
};
use finch_syntax::{ast, parse_with_target};

use crate::rules::LintContext;
use crate::suppression::SuppressionMap;

pub use catalog::{LintCode, LintRule, format_catalog};

/// Configuration controlling which lint rules are active and how warnings are treated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintConfig {
    /// Rules disabled via CLI `--allow <code_or_name>` or programmatic API.
    pub allowed: BTreeSet<LintCode>,
    /// Opt into additional heuristics that require a design judgment.
    pub extended: bool,
    /// When `true`, callers should exit non-zero if any lint warnings are emitted.
    pub deny_warnings: bool,
    /// Target architecture/OS used for conditional compilation and semantic analysis.
    pub target: SupportedTarget,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            allowed: BTreeSet::new(),
            extended: false,
            deny_warnings: false,
            target: SemaConfig::default().target,
        }
    }
}

impl LintConfig {
    /// Creates a new default configuration (standard rules, warnings non-fatal).
    pub fn new() -> Self {
        Self::default()
    }

    /// Disables `code`.
    pub fn allow(&mut self, code: LintCode) {
        self.allowed.insert(code);
    }

    /// Parses `token` (code, rule name, or `"all"`) and disables matching rule(s).
    /// Returns `false` if `token` is unrecognized.
    pub fn allow_by_name(&mut self, token: &str) -> bool {
        let trimmed = token.trim();
        if trimmed.eq_ignore_ascii_case("all") {
            self.allowed.extend(LintCode::ALL);
            return true;
        }
        if let Some(code) = LintCode::parse(trimmed) {
            self.allowed.insert(code);
            true
        } else {
            false
        }
    }

    /// Parses CLI `--allow` values (each may be comma-separated) and disables matching rule(s).
    /// Returns the first unrecognized token in `Err`.
    pub fn parse_allow_flags<I, S>(&mut self, values: I) -> Result<(), String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for raw in values {
            for token in raw.as_ref().split(',') {
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !self.allow_by_name(trimmed) {
                    return Err(trimmed.to_string());
                }
            }
        }
        Ok(())
    }

    /// Returns `true` if `code` is currently allowed (suppressed globally).
    pub fn is_allowed(&self, code: LintCode) -> bool {
        self.allowed.contains(&code)
    }

    /// Select the extended rules in addition to the default set.
    pub const fn with_extended(mut self, extended: bool) -> Self {
        self.extended = extended;
        self
    }

    /// Whether a rule is active before checking local suppressions.
    pub fn is_enabled(&self, code: LintCode) -> bool {
        (self.extended || !code.extended_only()) && !self.is_allowed(code)
    }

    /// Builder setter for `deny_warnings`.
    pub const fn with_deny_warnings(mut self, deny: bool) -> Self {
        self.deny_warnings = deny;
        self
    }

    /// Builder setter for `target`.
    pub const fn with_target(mut self, target: SupportedTarget) -> Self {
        self.target = target;
        self
    }
}

/// Complete output of a lint invocation.
#[derive(Debug, Clone)]
pub struct LintReport {
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
    pub warning_count: usize,
    pub files_linted: usize,
}

impl LintReport {
    /// Returns `true` if there are zero hard compile errors and zero lint warnings.
    pub fn is_clean(&self) -> bool {
        !self.diagnostics.has_errors() && self.warning_count == 0
    }

    /// Returns `true` if front-end parsing or semantic checking reported errors.
    pub fn has_errors(&self) -> bool {
        self.diagnostics.has_errors()
    }

    /// Renders all recorded diagnostics using [`DiagnosticEmitter`].
    pub fn render(&self, color: ColorMode) -> String {
        DiagnosticEmitter::new(&self.source_map, color).render_bag(&self.diagnostics)
    }

    /// Returns the conventional exit code (`1` on errors or `deny_warnings && warning_count > 0`, else `0`).
    pub fn exit_code(&self, deny_warnings: bool) -> i32 {
        if self.has_errors() || (deny_warnings && self.warning_count > 0) {
            1
        } else {
            0
        }
    }
}

/// Parses, type-checks, and lints an in-memory Finch source string.
pub fn lint_source(
    file_name: impl Into<String>,
    source: impl Into<String>,
    config: &LintConfig,
) -> LintReport {
    let input = PackageInput::single_file(file_name, source);
    lint_package(&input, config)
}

/// Reads, parses, type-checks, and lints a standalone `.finch` file on disk.
pub fn lint_standalone_file(path: &Path, config: &LintConfig) -> std::io::Result<LintReport> {
    let source = fs::read_to_string(path)?;
    Ok(lint_source(path.display().to_string(), source, config))
}

/// Parses, type-checks, and lints a full [`PackageInput`].
///
/// If parsing or semantic checking produces any hard errors, lint passes are skipped
/// and those errors are returned directly.
pub fn lint_package(input: &PackageInput, config: &LintConfig) -> LintReport {
    let user_files: BTreeSet<String> = input
        .modules
        .iter()
        .flat_map(|m| m.files.iter().map(|(name, _)| name.clone()))
        .collect();
    let sema = check_package(
        input,
        SemaConfig {
            target: config.target,
        },
    );
    let files_linted = user_files.len();
    if !sema.is_ok() {
        return LintReport {
            source_map: sema.source_map,
            diagnostics: sema.diagnostics,
            warning_count: 0,
            files_linted,
        };
    }

    let mut diagnostics = sema.diagnostics;
    let lint_bag = lint_checked_package(&sema.package, &sema.source_map, config, Some(&user_files));
    diagnostics.extend(lint_bag);
    diagnostics.sort_deterministic();
    let warning_count = diagnostics.warning_count();

    LintReport {
        source_map: sema.source_map,
        diagnostics,
        warning_count,
        files_linted,
    }
}

/// Runs all enabled `finch-lint` passes against an already type-checked [`TypedPackage`]
/// and its [`SourceMap`].
///
/// When `only_file_names` is `Some`, only files whose registered `SourceFile::name()`
/// appears in that set are linted (useful for avoiding duplicate warnings across
/// shared library/binary or dependency compilations in a workspace).
pub fn lint_checked_package(
    package: &TypedPackage,
    source_map: &SourceMap,
    config: &LintConfig,
    only_file_names: Option<&BTreeSet<String>>,
) -> DiagnosticBag {
    analyze_checked_package(package, source_map, config, only_file_names).diagnostics
}

/// Diagnostics and conservative, source-based edits from the same analysis.
/// An advisory lint can have no edit when it would require a design decision.
#[derive(Default)]
pub struct LintAnalysis {
    pub diagnostics: DiagnosticBag,
    pub fixes: Vec<LintFix>,
}

/// Collect diagnostics and byte-range fixes from the same checked program.
pub fn analyze_checked_package(
    package: &TypedPackage,
    source_map: &SourceMap,
    config: &LintConfig,
    only_file_names: Option<&BTreeSet<String>>,
) -> LintAnalysis {
    let target_env = target_env_for(config.target);

    let mut parse_bag = DiagnosticBag::new();
    let asts: Vec<_> = source_map
        .files()
        .iter()
        .filter(|sf| only_file_names.is_none_or(|names| names.contains(sf.name())))
        .map(|sf| parse_with_target(sf.id(), sf.source(), target_env, &mut parse_bag))
        .collect();
    analyze_modules(
        &package.modules,
        &package.conformances,
        &package.exit_summaries,
        &package.callback_summaries,
        source_map,
        config,
        &asts,
    )
}

/// Borrow the same type-checked modules from a CLI package or an editor snapshot.
pub type CheckedModules = BTreeMap<ModuleId, HirModule>;

/// Analyze the selected source files of a successful check. Editors pass the
/// parsed files from that same revision, avoiding a second parse or HIR copy.
pub fn analyze_modules<'a>(
    modules: &CheckedModules,
    conformances: &[HirConformance],
    exit_summaries: &HashMap<DefId, ExitEffectSummary>,
    callback_summaries: &HashMap<DefId, Vec<ParamSummary>>,
    source_map: &SourceMap,
    config: &LintConfig,
    files: impl IntoIterator<Item = &'a ast::SourceFile>,
) -> LintAnalysis {
    let asts: BTreeMap<_, _> = files.into_iter().map(|ast| (ast.file, ast)).collect();
    let only_ids = asts.keys().copied().collect();
    let suppressions = SuppressionMap::build(source_map, &asts);
    let mut ctx = LintContext::new(source_map, config, &suppressions, Some(&only_ids));

    // Typed HIR passes (fused per-body walk + whole-program recursion check)
    rules::run_hir_body_passes(
        modules,
        conformances,
        exit_summaries,
        callback_summaries,
        &mut ctx,
    );
    rules::recursion::check_modules(modules, &mut ctx);
    rules::operators::check_modules(modules, &mut ctx);

    // Surface AST passes
    rules::imports::check_modules(modules, &asts, &mut ctx);
    for ast_file in asts.values() {
        rules::file_length::check_file(ast_file.file, &mut ctx);
        rules::check_ast_blocks_fused(ast_file, &mut ctx);
        rules::nesting::check_file(ast_file, &mut ctx);
        rules::control_flow::check_file(ast_file, &mut ctx);
    }

    // A mutation, reference or import use can be hidden in an inactive
    // target branch. A warning is still useful for the selected target,
    // but edits in such a module need a human review.
    if !ctx.fixes.is_empty() {
        let candidates: BTreeSet<_> = ctx.fixes.iter().map(|edit| edit.span.file).collect();
        for module in modules.values() {
            if module.files.iter().any(|id| candidates.contains(id))
                && module
                    .files
                    .iter()
                    .filter_map(|id| source_map.get(*id))
                    .any(|file| file.source().contains("#if"))
            {
                ctx.fixes
                    .retain(|edit| !module.files.contains(&edit.span.file));
            }
        }
    }
    ctx.diagnostics.sort_deterministic();
    LintAnalysis {
        diagnostics: ctx.diagnostics,
        fixes: ctx.fixes,
    }
}

/// Formats the canonical summary line (e.g. `finch lint: 3 warnings emitted`).
pub fn format_summary(tool: &str, warning_count: usize) -> String {
    match warning_count {
        0 => format!("{tool}: 0 warnings emitted"),
        1 => format!("{tool}: 1 warning emitted"),
        n => format!("{tool}: {n} warnings emitted"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_allow_flags_accepts_csv_and_reports_unknown() {
        let mut cfg = LintConfig::new();
        cfg.parse_allow_flags(["L0001, , never-mutated-var", "unused-import"])
            .expect("valid allow flags");
        assert!(cfg.is_allowed(LintCode::L0001));
        assert!(cfg.is_allowed(LintCode::L0015));

        let err = cfg
            .parse_allow_flags(["L0002,does-not-exist,L0003"])
            .expect_err("unknown rule must fail");
        assert_eq!(err, "does-not-exist");
        assert!(cfg.is_allowed(LintCode::L0002));
        assert!(!cfg.is_allowed(LintCode::L0003));
    }
}
