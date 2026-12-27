//! `finchc lint`, and the steps of it that `finch lint` runs for each package.

use std::collections::{BTreeMap, BTreeSet};

use finch_abi::SupportedTarget;
use finch_diagnostics::{DiagnosticBag, SourceMap};
use finch_lint::{LintConfig, analyze_modules, fixes::FixPlan};
use finch_sema::{ImportGraph, PackageInput, SemaConfig, check_loaded_package_for};

use super::DriverError;
use crate::cli::LintArgs;
use crate::project::load_project_for;

/// Result of running `finchc lint`.
#[derive(Debug)]
pub struct LintOutcome {
    pub edits: String,
    pub target: SupportedTarget,
    pub package_name: String,
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
    pub warning_count: usize,
    pub files_linted: usize,
}

/// The error line of `finchc lint` and `finch lint` for a rule that does not exist.
pub fn unknown_lint_rule(rule: &str) -> String {
    format!("error: unknown lint rule `{rule}` passed to `--allow`\n")
}

/// Applies comma-separated `--allow <code_or_name>` rules onto `config`, returning
/// `Err(rule)` for the first unrecognized rule identifier.
pub fn apply_lint_allow_args(config: &mut LintConfig, allow: &[String]) -> Result<(), String> {
    for raw in allow {
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !config.allow_by_name(trimmed) {
                return Err(trimmed.to_string());
            }
        }
    }
    Ok(())
}

/// Prepares and either previews (`dry_run`) or atomically writes and overlays (`fix`)
/// conservative `finch-lint` rewrites across `targets`.
pub fn apply_or_preview_lint_fixes(
    targets: &mut [(PackageInput, BTreeSet<String>)],
    fix: bool,
    dry_run: bool,
    config: &LintConfig,
) -> Result<String, String> {
    if !fix && !dry_run {
        return Ok(String::new());
    }
    let plan = FixPlan::prepare(targets.iter().map(|(input, files)| (input, files)), config)?;
    let report = plan.finish(dry_run)?;
    if plan.checks_edited_text(dry_run) {
        for (input, _) in targets {
            plan.overlay(input);
        }
    }
    Ok(report)
}

/// Loads, parses, type-checks, and lints `input` in a single parse pass: the
/// parsed `ast::SourceFile` trees that `finch_sema::check_loaded_package_for`
/// returns go to `finch_lint::analyze_modules` without re-parsing any file.
pub fn check_and_lint_retaining_asts(
    input: &PackageInput,
    target: SupportedTarget,
    graph: ImportGraph,
    config: &LintConfig,
    selected_files: &BTreeSet<String>,
) -> Result<(SourceMap, DiagnosticBag, DiagnosticBag), DriverError> {
    let (loaded, package, sema_bag) = check_loaded_package_for(input, SemaConfig { target }, graph);
    if sema_bag.has_errors() {
        return Err(DriverError::Diagnostics {
            source_map: loaded.source_map,
            diagnostics: sema_bag,
        });
    }

    let ast_by_id: BTreeMap<_, _> = loaded
        .modules
        .values()
        .flat_map(|m| &m.files)
        .map(|ast_file| (ast_file.file, ast_file))
        .collect();
    let selected_asts = loaded
        .source_map
        .files()
        .iter()
        .filter(|sf| selected_files.contains(sf.name()))
        .filter_map(|sf| ast_by_id.get(&sf.id()).copied());
    let lint_bag = analyze_modules(
        &package.modules,
        &package.conformances,
        &package.exit_summaries,
        &package.callback_summaries,
        &loaded.source_map,
        config,
        selected_asts,
    )
    .diagnostics;

    Ok((loaded.source_map, sema_bag, lint_bag))
}

/// Runs front-end parsing and semantic checking followed by `finch-lint` passes (`finchc lint`).
pub fn lint(args: &LintArgs) -> Result<LintOutcome, DriverError> {
    let project = load_project_for(
        args.path.as_deref(),
        args.target.as_deref(),
        ImportGraph::Tests,
    )?;
    let mut config = LintConfig::new()
        .with_extended(args.extended)
        .with_deny_warnings(args.deny_warnings)
        .with_target(project.target);
    apply_lint_allow_args(&mut config, &args.allow).map_err(DriverError::UnknownLintRule)?;

    let user_files: BTreeSet<String> = project
        .package_input
        .modules
        .iter()
        .filter(|m| {
            m.package_name
                .as_ref()
                .is_none_or(|name| *name == project.package_input.package_name)
        })
        .flat_map(|m| m.files.iter().map(|(name, _)| name.clone()))
        .collect();
    let files_linted = user_files.len();
    let package_name = project.package_input.package_name.clone();
    let mut targets = [(project.package_input, user_files)];
    let edits = apply_or_preview_lint_fixes(&mut targets, args.fix, args.dry_run, &config)
        .map_err(DriverError::LintFix)?;
    let [(package_input, selected_files)] = targets;

    let (source_map, mut diagnostics, lint_bag) = check_and_lint_retaining_asts(
        &package_input,
        project.target,
        ImportGraph::Tests,
        &config,
        &selected_files,
    )?;
    diagnostics.extend(lint_bag);
    diagnostics.sort_deterministic();
    let warning_count = diagnostics.warning_count();

    Ok(LintOutcome {
        edits,
        target: project.target,
        package_name,
        source_map,
        diagnostics,
        warning_count,
        files_linted,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod lint_tests {
    use std::fs;

    use crate::cli::{Command, parse_args};
    use crate::driver::lint;

    #[test]
    fn finchc_lint_parses_and_reports_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.finch");
        fs::write(
            &file,
            "func main() {\n    var unusedMut = 7\n    print(unusedMut)\n}\n",
        )
        .unwrap();

        let Command::Lint(args) =
            parse_args(["lint", "-D", "warnings", file.to_str().unwrap()]).unwrap()
        else {
            panic!("expected Command::Lint");
        };
        assert!(args.deny_warnings);
        let outcome = lint(&args).unwrap();
        assert_eq!(outcome.warning_count, 1);
        assert_eq!(outcome.files_linted, 1);

        let Command::Lint(allow_args) = parse_args([
            "lint",
            "--allow",
            "never-mutated-var",
            file.to_str().unwrap(),
        ])
        .unwrap() else {
            panic!("expected Command::Lint");
        };
        let clean = lint(&allow_args).unwrap();
        assert_eq!(clean.warning_count, 0);
    }

    /// The lint path gets the one diagnostic for a copy of a library from
    /// the check itself, where it used to check the package a second time.
    #[test]
    #[cfg_attr(miri, ignore = "reads the standard library from the file system")]
    fn lint_of_a_copied_library_reports_the_one_checkout_diagnostic() {
        use std::collections::BTreeSet;
        use std::path::Path;

        use super::{DriverError, check_and_lint_retaining_asts};
        use finch_sema::{ImportGraph, load_directory_input};

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib/bignum");
        let mut input = load_directory_input(&dir, "bignum").unwrap();
        for (path, _) in &mut input.modules[0].files {
            let file = Path::new(path).file_name().unwrap().to_str().unwrap();
            *path = format!("other/stdlib/bignum/{file}");
        }
        let refused = check_and_lint_retaining_asts(
            &input,
            finch_abi::SupportedTarget::MacOsArm64,
            ImportGraph::Tests,
            &finch_lint::LintConfig::new(),
            &BTreeSet::new(),
        );
        let Err(DriverError::Diagnostics {
            source_map,
            diagnostics,
        }) = refused
        else {
            panic!("a copied library must be refused");
        };
        let [only] = diagnostics.diagnostics() else {
            panic!("expected one diagnostic: {:#?}", diagnostics.diagnostics());
        };
        assert_eq!(only.code.unwrap().0, "E0206");
        let span = only.primary_span().unwrap();
        assert!(source_map.snippet(span).unwrap().starts_with("rt_bignum_"));
    }

    #[test]
    fn finchc_lint_fails_on_type_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.finch");
        fs::write(&file, "func main() {\n    let x: Int = true\n}\n").unwrap();

        let Command::Lint(args) = parse_args(["lint", file.to_str().unwrap()]).unwrap() else {
            panic!("expected Command::Lint");
        };
        assert!(lint(&args).is_err());
    }
}
