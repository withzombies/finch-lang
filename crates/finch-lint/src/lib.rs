//! Clippy-style static linter for Finch operating on parsed `finch-syntax` AST
//! and type-checked `finch-sema` HIR, emitting rich source-spanned warnings via
//! `finch-diagnostics`.

pub mod rules;
pub mod suppression;

#[cfg(any(kani, feature = "kani-check"))]
mod kani_proofs;

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

pub use finch_abi::SupportedTarget;
pub use finch_diagnostics::{
    ColorMode, Diagnostic, DiagnosticBag, DiagnosticEmitter, FileId, SourceMap, Span,
};
use finch_sema::{PackageInput, SemaConfig, TypedPackage, check_package, target_env_for};
use finch_syntax::{ast, parse_with_target};

use crate::rules::LintContext;
use crate::suppression::SuppressionMap;

/// Stable diagnostic code identifying a single `finch-lint` rule (`L0001..=L0016`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LintCode {
    /// `never-mutated-var`: `var` local binding never reassigned or mutated.
    L0001,
    /// `c-style-index-loop`: `var i = 0/1` followed by `while i < seq.count { ...; i += 1 }`.
    L0002,
    /// `collapsible-match`: 2-arm `match` on `Result`/`Optional` replaceable by combinators.
    L0003,
    /// `anonymous-wide-tuple`: function/method return type containing a tuple with `>= 3` elements.
    L0004,
    /// `too-many-parameters`: function/method/initializer taking `> 6` parameters.
    L0005,
    /// `redundant-bool-expr`: `if cond { return true } else { return false }` or `expr == true/false`.
    L0006,
    /// `repeated-compile-in-loop`: `Regex.compile(...)` called inside a `for` or `while` loop.
    L0007,
    /// `sequential-work-in-loop`: blocking/network/compression call inside a sequential loop.
    L0008,
    /// `manual-middleware-stack`: manual 3-layer nested HTTP transport stack.
    L0009,
    /// `deep-nesting`: control-flow or closure block nesting depth exceeds 4.
    L0010,
    /// `prefer-guard-early-return`: trailing loop `if` or nested `if let` flattenable with `guard`.
    L0011,
    /// `single-line-if-else-statement`: statement-level `if ... else` compressed onto a single line.
    L0012,
    /// `redundant-test-import`: the module already has an ordinary import.
    L0013,
    /// `file-too-long`: a source file exceeds the recommended reading length.
    L0014,
    /// `unused-import`: this file has no resolved use of the import.
    L0015,
    /// `prefer-tuple-destructuring`: read several tuple elements by name.
    L0016,
}

impl LintCode {
    /// Ordered list of every lint code registered in `finch-lint`.
    pub const ALL: [Self; 16] = [
        Self::L0001,
        Self::L0002,
        Self::L0003,
        Self::L0004,
        Self::L0005,
        Self::L0006,
        Self::L0007,
        Self::L0008,
        Self::L0009,
        Self::L0010,
        Self::L0011,
        Self::L0012,
        Self::L0013,
        Self::L0014,
        Self::L0015,
        Self::L0016,
    ];

    /// Stable code string (e.g. `"L0001"`).
    pub const fn code(self) -> &'static str {
        match self {
            Self::L0001 => "L0001",
            Self::L0002 => "L0002",
            Self::L0003 => "L0003",
            Self::L0004 => "L0004",
            Self::L0005 => "L0005",
            Self::L0006 => "L0006",
            Self::L0007 => "L0007",
            Self::L0008 => "L0008",
            Self::L0009 => "L0009",
            Self::L0010 => "L0010",
            Self::L0011 => "L0011",
            Self::L0012 => "L0012",
            Self::L0013 => "L0013",
            Self::L0014 => "L0014",
            Self::L0015 => "L0015",
            Self::L0016 => "L0016",
        }
    }

    /// Canonical kebab-case rule name (e.g. `"never-mutated-var"`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::L0001 => "never-mutated-var",
            Self::L0002 => "c-style-index-loop",
            Self::L0003 => "collapsible-match",
            Self::L0004 => "anonymous-wide-tuple",
            Self::L0005 => "too-many-parameters",
            Self::L0006 => "redundant-bool-expr",
            Self::L0007 => "repeated-compile-in-loop",
            Self::L0008 => "sequential-work-in-loop",
            Self::L0009 => "manual-middleware-stack",
            Self::L0010 => "deep-nesting",
            Self::L0011 => "prefer-guard-early-return",
            Self::L0012 => "single-line-if-else-statement",
            Self::L0013 => "redundant-test-import",
            Self::L0014 => "file-too-long",
            Self::L0015 => "unused-import",
            Self::L0016 => "prefer-tuple-destructuring",
        }
    }

    /// Short human-readable summary of what this rule checks.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::L0001 => "`var` local binding is never reassigned or mutated; prefer `let`",
            Self::L0002 => {
                "C-style index loop over `.count`; prefer `for item in seq` or `.slice(...)`"
            }
            Self::L0003 => {
                "2-arm `match` replaceable by `.unwrapOr`, `??`, `.mapError`, `.isOk()`, `.isErr()`, or `!= nil`"
            }
            Self::L0004 => {
                "function/method return type contains a tuple with 3 or more elements; prefer a named `struct`"
            }
            Self::L0005 => {
                "function/method takes more than 6 parameters; consider grouping into a `struct`"
            }
            Self::L0006 => "redundant boolean `if`/`else` or `== true`/`== false` comparison",
            Self::L0007 => {
                "`Regex.compile(...)` called inside a loop; hoist compilation outside the loop"
            }
            Self::L0008 => {
                "blocking/network/compression call inside a sequential loop; consider `withScope` or `streams.parMap`"
            }
            Self::L0009 => {
                "manual 3-layer nested `RetryingTransport`/`DefaultHeadersTransport`/`NativeHttpTransport` stack"
            }
            Self::L0010 => {
                "control-flow or closure nesting depth exceeds 4; flatten with `guard let`, `?`, or helper functions"
            }
            Self::L0011 => {
                "trailing `if` in a loop body or nested `if let` pyramid; prefer `guard ... else { continue }` or `guard let`"
            }
            Self::L0012 => {
                "statement-level `if`/`else` written on a single line; format across multiple lines or bind with `let x = if ...`"
            }
            Self::L0013 => "`@Test import` duplicates an ordinary import in the same module",
            Self::L0014 => "source file exceeds 500 lines including comments and blank lines",
            Self::L0015 => "ordinary or test-only import has no use in its declaring file",
            Self::L0016 => "multiple positions of an immutable tuple are read separately",
        }
    }

    /// Returns the full [`LintRule`] descriptor for this code.
    pub const fn rule(self) -> LintRule {
        LintRule {
            code: self,
            name: self.name(),
            summary: self.summary(),
        }
    }

    /// Parses a lint code (`L0001`, case-insensitive) or rule name
    /// (`never-mutated-var` or `never_mutated_var`, case-insensitive).
    pub fn parse(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        for code in Self::ALL {
            if trimmed.eq_ignore_ascii_case(code.code()) {
                return Some(code);
            }
            if trimmed.eq_ignore_ascii_case(code.name()) {
                return Some(code);
            }
            if trimmed.len() == code.name().len()
                && trimmed
                    .bytes()
                    .zip(code.name().bytes())
                    .all(|(a, b)| a.to_ascii_lowercase() == b || (a == b'_' && b == b'-'))
            {
                return Some(code);
            }
        }
        None
    }
}

impl fmt::Display for LintCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Metadata describing a single lint rule in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LintRule {
    pub code: LintCode,
    pub name: &'static str,
    pub summary: &'static str,
}

impl LintRule {
    /// Returns the complete catalog of built-in `finch-lint` rules.
    pub const fn all() -> [Self; LintCode::ALL.len()] {
        [
            LintCode::L0001.rule(),
            LintCode::L0002.rule(),
            LintCode::L0003.rule(),
            LintCode::L0004.rule(),
            LintCode::L0005.rule(),
            LintCode::L0006.rule(),
            LintCode::L0007.rule(),
            LintCode::L0008.rule(),
            LintCode::L0009.rule(),
            LintCode::L0010.rule(),
            LintCode::L0011.rule(),
            LintCode::L0012.rule(),
            LintCode::L0013.rule(),
            LintCode::L0014.rule(),
            LintCode::L0015.rule(),
            LintCode::L0016.rule(),
        ]
    }
}

/// Configuration controlling which lint rules are active and how warnings are treated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintConfig {
    /// Rules disabled via CLI `--allow <code_or_name>` or programmatic API.
    pub allowed: BTreeSet<LintCode>,
    /// When `true`, callers should exit non-zero if any lint warnings are emitted.
    pub deny_warnings: bool,
    /// Target architecture/OS used for conditional compilation and semantic analysis.
    pub target: SupportedTarget,
}

impl Default for LintConfig {
    fn default() -> Self {
        Self {
            allowed: BTreeSet::new(),
            deny_warnings: false,
            target: SemaConfig::default().target,
        }
    }
}

impl LintConfig {
    /// Creates a new default configuration (all rules enabled, warnings non-fatal).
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

    /// Returns `true` if `code` is currently allowed (suppressed globally).
    pub fn is_allowed(&self, code: LintCode) -> bool {
        self.allowed.contains(&code)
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
    let target_env = target_env_for(config.target);

    let only_ids: Option<BTreeSet<FileId>> = only_file_names.map(|names| {
        source_map
            .files()
            .iter()
            .filter(|sf| names.contains(sf.name()))
            .map(|sf| sf.id())
            .collect()
    });

    let mut asts: BTreeMap<FileId, ast::SourceFile> = BTreeMap::new();
    let mut parse_bag = DiagnosticBag::new();
    for sf in source_map.files() {
        let include = match &only_ids {
            Some(ids) => ids.contains(&sf.id()),
            None => true,
        };
        if include {
            let parsed = parse_with_target(sf.id(), sf.source(), target_env, &mut parse_bag);
            asts.insert(sf.id(), parsed);
        }
    }

    let suppressions = SuppressionMap::build(source_map, &asts);
    let mut ctx = LintContext::new(source_map, config, &suppressions, only_ids.as_ref());

    // Typed HIR passes
    rules::mutability::check_package(package, &mut ctx);
    rules::tuples::check_package(package, &mut ctx);
    rules::matches::check_package(package, &mut ctx);
    rules::booleans::check_package(package, &mut ctx);
    rules::control_flow::check_package(package, &mut ctx);

    // Surface AST passes
    rules::imports::check_package(package, &asts, &mut ctx);
    for ast_file in asts.values() {
        rules::file_length::check_file(ast_file.file, &mut ctx);
        rules::loops::check_file(ast_file, &mut ctx);
        rules::nesting::check_file(ast_file, &mut ctx);
        rules::control_flow::check_file(ast_file, &mut ctx);
        rules::signatures::check_file(ast_file, &mut ctx);
        rules::perf_and_concurrency::check_file(ast_file, &mut ctx);
    }

    ctx.diagnostics.sort_deterministic();
    ctx.diagnostics
}

/// Formats the canonical summary line (e.g. `finch lint: 3 warnings emitted`).
pub fn format_summary(tool: &str, warning_count: usize) -> String {
    match warning_count {
        0 => format!("{tool}: 0 warnings emitted"),
        1 => format!("{tool}: 1 warning emitted"),
        n => format!("{tool}: {n} warnings emitted"),
    }
}
