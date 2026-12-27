//! Rust-book-style Markdown doctest runner for Finch (`finchc doctest` / `finch doctest`).
//!
//! Discovers fenced ` ```finch ` code blocks inside `.md` files, strips `# ` hidden
//! setup lines (without touching `#if`, `#elseif`, `#else`, `#endif`, `#expect`, or
//! raw strings `#"..."#`), hoists top-level `import` and declaration items while
//! auto-wrapping bare statements inside `func main()`, and checks every block through
//! the full `finch-sema` + `finch-mir` pipeline. Ordinary and `no_run` examples
//! also run `finch-lint` on that same typed package. Use `--run` to execute
//! runnable snippets, `--extended` to include design checks and `--deny-warnings`
//! to fail on lint warnings.

use core::fmt::Write as _;
use std::path::PathBuf;

use finch_diagnostics::ColorMode;

use crate::driver::DriverError;

pub mod command;
mod extract;
mod fence;
mod lint;
mod mdbook;
mod prepare;
mod runner;

#[cfg(test)]
pub(crate) use extract::extract_fences;
pub use extract::{extract_markdown_doctests, parse_fence_info};
pub use mdbook::check_mdbook;
use mdbook::run_preprocessor;
use prepare::SourceChunk;
pub use prepare::{prepare_doctest_source, unwrap_hidden_lines};
pub use runner::{discover_markdown_files, run_doctests};

/// Execution/check mode parsed from a Markdown fenced code block info string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DoctestMode {
    /// Default (` ```finch `): must pass `finch-sema` + `finch-mir`; executes if `--run`.
    Check,
    /// ` ```finch,no_run `: must pass `finch-sema` + `finch-mir`, never executed.
    NoRun,
    /// ` ```finch,compile_fail `: must fail `finch-syntax`, `finch-sema`, or `finch-mir`.
    CompileFail,
    /// ` ```finch,ignore `: skipped and counted as ignored.
    Ignore,
}

impl DoctestMode {
    /// Returns a concise display label for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::NoRun => "no_run",
            Self::CompileFail => "compile_fail",
            Self::Ignore => "ignore",
        }
    }
}

/// Where a ` ```finch ` block is, and how it is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestLocation {
    /// Path to the Markdown chapter or standard library source containing the fence.
    pub file: PathBuf,
    /// 1-based line number of the opening fence line in `file`.
    pub start_line: usize,
    /// 1-based index of this Finch doctest block within the rendered chapter.
    pub index: usize,
    /// Parsed doctest mode (`Check`, `NoRun`, `CompileFail`, `Ignore`).
    pub mode: DoctestMode,
}

impl DoctestLocation {
    /// Formats a crisp Rust-style location label such as `guide/src/basics.md:45 (doctest #3)`.
    pub fn display_label(&self) -> String {
        format!(
            "{}:{} (doctest #{})",
            self.file.display(),
            self.start_line,
            self.index
        )
    }
}

/// A single extracted ` ```finch ` code block from a Markdown document.
/// It reads as its [`DoctestLocation`]: `block.file`, `block.display_label()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestBlock {
    pub location: DoctestLocation,
    /// Raw contents inside the fence (before stripping `# ` hidden lines).
    pub raw_source: String,
}

impl core::ops::Deref for DoctestBlock {
    type Target = DoctestLocation;

    fn deref(&self) -> &DoctestLocation {
        &self.location
    }
}

/// Prepared Finch source ready for semantic analysis and MIR lowering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDoctest {
    /// Final compilable Finch source code.
    pub source: String,
    /// Whether bare statements were wrapped inside a generated function.
    pub wrapped: bool,
    /// Whether the prepared source defines a top-level `func main`.
    pub has_main: bool,
    /// Whether the prepared source contains at least one `@Test` function.
    pub has_test: bool,
}

/// Options controlling `run_doctests`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestOptions {
    /// File or directory to scan for `.md` files (`None` auto-discovers `guide/src`, `doc`, or `README.md`).
    pub path: Option<PathBuf>,
    /// When `true`, compile and execute runnable `Check` doctests and assert exit code 0.
    pub run: bool,
    /// Also run the opt-in group from `finch lint --extended`.
    pub extended: bool,
    /// Treat each block with unsuppressed lint warnings as one failed doctest.
    pub deny_warnings: bool,
    /// Build executed doctests in release mode.
    pub release: bool,
    /// Explicit path to `libfinch_rt.a` (used when `--run` is enabled).
    pub runtime_lib: Option<PathBuf>,
    /// Optional target triple override.
    pub target: Option<String>,
    /// Substring of the chapter path or the source label `<file>:<line> (doctest #<n>)`.
    pub filter: Option<String>,
}

/// Recorded failure for a single Markdown doctest block.
/// It reads as its [`DoctestLocation`], as a [`DoctestBlock`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctestFailure {
    pub location: DoctestLocation,
    /// Human-readable reason / rendered compiler diagnostic.
    pub reason: String,
}

impl core::ops::Deref for DoctestFailure {
    type Target = DoctestLocation;

    fn deref(&self) -> &DoctestLocation {
        &self.location
    }
}

/// Summary report returned by [`run_doctests`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DoctestReport {
    /// Number of `.md` files scanned.
    pub files_scanned: usize,
    /// Number of doctest blocks that passed.
    pub passed: usize,
    /// Number of doctest blocks that failed.
    pub failed: usize,
    /// Number of doctest blocks skipped via `ignore` (or filter).
    pub ignored: usize,
    /// Detailed failure entries in deterministic execution order.
    pub failures: Vec<DoctestFailure>,
    /// Rendered lint diagnostics in chapter and original source order.
    pub warnings: Vec<String>,
}

impl DoctestReport {
    /// Returns `true` when zero doctests failed.
    pub const fn all_passed(&self) -> bool {
        self.failed == 0
    }

    /// Formats a human-readable summary and any failure diagnostics.
    pub fn render(&self) -> String {
        self.render_warnings() + &self.render_results()
    }

    pub(super) fn render_warnings(&self) -> String {
        if self.warnings.is_empty() {
            return String::new();
        }
        let summary = finch_lint::format_summary("doctest", self.warnings.len());
        format!("{}{}\n", self.warnings.join("\n"), summary)
    }

    pub(super) fn render_results(&self) -> String {
        let mut out = String::new();
        for failure in &self.failures {
            let _ = writeln!(
                out,
                "---- {} [{}] FAILED ----",
                failure.display_label(),
                failure.mode.as_str()
            );
            out.push_str(&failure.reason);
            if !failure.reason.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        let status = if self.all_passed() { "ok" } else { "FAILED" };
        let _ = writeln!(
            out,
            "doctest result: {status}. {} passed; {} failed; {} ignored ({} file(s))",
            self.passed, self.failed, self.ignored, self.files_scanned
        );
        out
    }
}

/// Both CLI drivers use the same warning policy and keep mdBook stdout JSON-only.
pub fn execute(
    opts: &DoctestOptions,
    mdbook_preprocessor: bool,
    color: ColorMode,
) -> Result<u8, DriverError> {
    if mdbook_preprocessor {
        return run_preprocessor(opts, color);
    }
    let report = run_doctests(opts, color)?;
    eprint!("{}", report.render_warnings());
    print!("{}", report.render_results());
    Ok(u8::from(!report.all_passed()))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]
mod tests {
    use std::fs;
    use std::path::Path;

    use finch_abi::SupportedTarget;
    use serde_json::Value as JsonValue;
    use tempfile::TempDir;

    use super::*;
    use crate::stdlib_docs::Origins;

    /// Decision 191: `node_modules` is a directory as any other, so its
    /// Markdown files are read. Build output, git metadata and the cache
    /// directory are not.
    #[test]
    #[cfg_attr(miri, ignore = "reads and writes files")]
    fn the_markdown_walk_enters_node_modules_and_skips_build_output() {
        let dir = tempfile::tempdir().unwrap();
        for (folder, file) in [
            ("node_modules", "a.md"),
            ("target", "b.md"),
            (".git", "c.md"),
            (finch_project::CACHE_DIR_NAME, "d.md"),
            ("docs", "e.md"),
        ] {
            fs::create_dir(dir.path().join(folder)).unwrap();
            fs::write(dir.path().join(folder).join(file), "# Notes\n").unwrap();
        }
        let found: Vec<std::path::PathBuf> = discover_markdown_files(Some(dir.path()))
            .unwrap()
            .into_iter()
            .map(|path| path.strip_prefix(dir.path()).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            found,
            [
                std::path::PathBuf::from("docs/e.md"),
                std::path::PathBuf::from("node_modules/a.md")
            ]
        );
    }

    #[test]
    fn parses_fence_info_modes_accurately() {
        assert_eq!(parse_fence_info("finch"), Some(DoctestMode::Check));
        assert_eq!(parse_fence_info("  finch  "), Some(DoctestMode::Check));
        assert_eq!(parse_fence_info("finch,no_run"), Some(DoctestMode::NoRun));
        assert_eq!(parse_fence_info("finch no_run"), Some(DoctestMode::NoRun));
        assert_eq!(
            parse_fence_info("finch,compile_fail"),
            Some(DoctestMode::CompileFail)
        );
        assert_eq!(parse_fence_info("finch,ignore"), Some(DoctestMode::Ignore));
        assert_eq!(
            parse_fence_info("finch,no_run,ignore"),
            Some(DoctestMode::Ignore)
        );
        assert_eq!(parse_fence_info("rust"), None);
        assert_eq!(parse_fence_info("swift"), None);
        assert_eq!(parse_fence_info("finchx"), None);
        assert_eq!(parse_fence_info(""), None);
    }

    #[test]
    fn unwraps_hidden_lines_preserving_directives_and_raw_strings() {
        let input = "\
# func helper() -> Int { 42 }
#
    # let hidden = 1
#if os(macOS)
let raw = #\"hello # world\"#
let raw2 = ##\"nested\"##
#expect(helper() == 42)
#elseif os(Linux)
let other = 2
#else
let fallback = 3
#endif";
        let out = unwrap_hidden_lines(input);
        assert_eq!(
            out.lines().count(),
            input.lines().count(),
            "line count must stay 1-to-1"
        );
        let lines: Vec<&str> = out.split('\n').collect();
        assert_eq!(lines[0], "func helper() -> Int { 42 }");
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "    let hidden = 1");
        assert_eq!(lines[3], "#if os(macOS)");
        assert_eq!(lines[4], "let raw = #\"hello # world\"#");
        assert_eq!(lines[5], "let raw2 = ##\"nested\"##");
        assert_eq!(lines[6], "#expect(helper() == 42)");
        assert_eq!(lines[7], "#elseif os(Linux)");
        assert_eq!(lines[9], "#else");
        assert_eq!(lines[11], "#endif");
    }

    #[test]
    fn extracts_blocks_with_nested_fences_and_exact_line_numbers() {
        let md = "\
# Sample Chapter

```finch
let a = 1
```

````markdown
```finch
this is inside an outer markdown block and must not be extracted
```
````

```finch,compile_fail
let bad: Int = \"nope\"
```

~~~finch,ignore
pub func synopsisOnly() -> Void
~~~
";
        let blocks = extract_markdown_doctests(Path::new("guide/src/demo.md"), md);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].start_line, 3);
        assert_eq!(blocks[0].index, 1);
        assert_eq!(blocks[0].mode, DoctestMode::Check);
        assert_eq!(blocks[0].raw_source, "let a = 1");

        assert_eq!(blocks[1].start_line, 13);
        assert_eq!(blocks[1].index, 2);
        assert_eq!(blocks[1].mode, DoctestMode::CompileFail);

        assert_eq!(blocks[2].start_line, 17);
        assert_eq!(blocks[2].index, 3);
        assert_eq!(blocks[2].mode, DoctestMode::Ignore);
    }

    #[test]
    fn generated_diagnostics_name_the_source_fence_and_check_the_rendered_body() {
        let chapter = Path::new("guide/src/api/fixture.md");
        let source = Path::new("stdlib/fixture/example.finch");
        let heading = "# Generated example\n\n";
        let rendered = format!("{heading}```finch\nmissingFromExample()\n```\n");
        let origins = Origins::from([(heading.len(), (source.to_owned(), 8))]);
        let blocks = extract_fences(chapter, &rendered, &origins);
        let mut report = DoctestReport::default();
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &DoctestOptions::default(),
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(report.failed, 1);
        let failure = &report.failures[0];
        assert_eq!(failure.file, source);
        assert_eq!(failure.start_line, 8);
        assert!(
            failure
                .reason
                .contains("stdlib/fixture/example.finch:8 (doctest #1)")
        );
        assert!(failure.reason.contains("missingFromExample"));
        assert!(!report.render().contains("fixture.md"));
    }

    #[test]
    fn doctest_lint_keeps_source_order_and_statement_scope_after_hoisting() {
        let markdown = r#"# Chapter

```finch
# // finch-lint: allow(L0001)
var allowed = 1
# let tag = "🐦"; var visible = 2
import sync // finch-lint: allow(unused-import)
import json
var inline = 3 // finch-lint: allow(never-mutated-var)
print(allowed + visible + inline)
```

```finch,no_run
# // finch-lint: allow(L0001)
#
var first = 1
var second = 2
print(first + second)
```

```finch,ignore
var ignored = 1
```

```finch,compile_fail
var illegal = 1
print(missing)
```
"#;
        let blocks = extract_markdown_doctests(Path::new("guide/chapter.md"), markdown);
        let mut report = DoctestReport::default();
        let opts = DoctestOptions {
            deny_warnings: true,
            ..DoctestOptions::default()
        };
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &opts,
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(
            (report.passed, report.failed, report.ignored),
            (2, 1, 1),
            "{}",
            report.render()
        );
        assert_eq!(report.warnings.len(), 2, "{}", report.render());
        // The second statement has moved into main. The source column still
        // includes the hidden prefix and counts the bird as one character.
        assert!(report.warnings[0].contains("guide/chapter.md:6:18"));
        assert!(report.warnings[0].contains("var visible = 2"));
        assert!(report.warnings[1].contains("guide/chapter.md:8:1"));
        assert!(report.warnings[1].contains("import json"));
    }

    #[test]
    fn doctest_lint_uses_the_original_stdlib_line_even_with_identical_examples() {
        let rendered = "```finch\nfunc main() {\n    var count = 42\n    print(count)\n}\n```\n";
        let origins = Origins::from([
            (0, (PathBuf::from("stdlib/a/one.finch"), 3)),
            (rendered.len(), (PathBuf::from("stdlib/b/two.finch"), 12)),
        ]);
        let blocks = extract_fences(Path::new("reference.md"), &rendered.repeat(2), &origins);
        let mut report = DoctestReport::default();
        report
            .check(
                blocks,
                SupportedTarget::MacOsArm64,
                &DoctestOptions::default(),
                None,
                ColorMode::Plain,
            )
            .unwrap();
        assert_eq!(report.passed, 2, "{}", report.render());
        assert_eq!(report.warnings.len(), 2);
        assert!(report.warnings[0].contains("stdlib/a/one.finch:5:8"));
        assert!(report.warnings[1].contains("stdlib/b/two.finch:14:8"));
        assert!(report.warnings[1].contains("//     var count = 42"));
        assert!(!report.render().contains("reference.md"));
    }

    #[test]
    fn preserves_test_only_imports_and_contextual_actor_declarations() {
        for attr in ["@Test import json", "@Test\nimport json"] {
            let source = format!(
                "{attr}\nactor Box {{}}\n@Test func encodes() {{ #expect(json.encode(2).isOk) }}"
            );
            let prepared = prepare_doctest_source(&source);
            assert_eq!(prepared.source, source);
            assert!(prepared.has_test && !prepared.has_main && !prepared.wrapped);
            let mixed = prepare_doctest_source(&format!("{attr}\nactor Box {{}}\nprint(2)"));
            assert!(mixed.source.starts_with(attr), "{}", mixed.source);
            assert!(
                mixed.source.find("actor Box") < mixed.source.find("func main"),
                "{}",
                mixed.source
            );
            assert!(mixed.has_main && !mixed.has_test);
        }
    }

    /// `var` and `static` are statements in a snippet, and so is a value
    /// that happens to be called `actor`.
    #[test]
    fn keeps_var_static_and_a_value_named_actor_in_the_wrapper() {
        let prepared = prepare_doctest_source(
            "func one() -> Int { 1 }\nvar actor = one()\nactor = 2\nstatic let limit = 3",
        );
        assert!(prepared.wrapped && prepared.has_main);
        let at = |text: &str| prepared.source.find(text).expect(text);
        assert!(
            at("func one()") < at("func main() {"),
            "{}",
            prepared.source
        );
        for statement in [
            "    var actor = one()",
            "    actor = 2",
            "    static let limit = 3",
        ] {
            assert!(at("func main() {") < at(statement), "{}", prepared.source);
        }
    }

    #[test]
    fn auto_wraps_statements_and_hoists_imports_and_decls() {
        let pure_mod = "func add(_ a: Int, _ b: Int) -> Int {\n    a + b\n}\n";
        let prep_mod = prepare_doctest_source(pure_mod);
        assert!(!prep_mod.wrapped);
        assert!(!prep_mod.has_main);
        assert_eq!(prep_mod.source, pure_mod);

        let mixed = "\
import tasks
struct Item {
    let value: Int
}
let item = Item(value: 42)
assert(item.value == 42)";
        let prep_mixed = prepare_doctest_source(mixed);
        assert!(prep_mixed.wrapped);
        assert!(prep_mixed.has_main);
        assert!(prep_mixed.source.starts_with("import tasks\n"));
        assert!(prep_mixed.source.contains("struct Item {"));
        assert!(prep_mixed.source.contains("func main() {"));
        assert!(prep_mixed.source.contains("    let item = Item(value: 42)"));
    }

    #[test]
    fn runs_doctests_across_all_modes_and_reports_failures_crisply() {
        let tmp = TempDir::new().expect("tempdir");
        let md_path = tmp.path().join("sample.md");
        fs::write(
            &md_path,
            "\
# Doctest Demo

```finch
# func compute() -> Int { 42 }
let answer = compute()
assert(answer == 42)
```

```finch,no_run
func main() {
    print(\"checked but not run\")
}
```

```finch,compile_fail
let wrong: Int = \"not an int\"
```

```finch,ignore
// Bare API signature synopsis
func map<U>(_ transform: (T) -> U) -> [U]
```
",
        )
        .expect("write md");

        let report = run_doctests(
            &DoctestOptions {
                path: Some(md_path.clone()),
                run: false,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run doctests");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.ignored, 1);

        // Verify compile_fail fails when code compiles cleanly, and Check fails on type error.
        let bad_md = tmp.path().join("bad.md");
        fs::write(
            &bad_md,
            "\
```finch,compile_fail
let valid = 1 + 2
```

```finch
let oops: Int = true
```
",
        )
        .expect("write bad md");

        let bad_report = run_doctests(
            &DoctestOptions {
                path: Some(bad_md),
                run: false,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run bad doctests");

        assert!(!bad_report.all_passed());
        assert_eq!(bad_report.passed, 0);
        assert_eq!(bad_report.failed, 2);
        assert!(
            bad_report.failures[0]
                .display_label()
                .contains("doctest #1")
        );
        assert!(
            bad_report.failures[1]
                .display_label()
                .contains("doctest #2")
        );
    }

    #[test]
    fn doctest_run_mode_executes_wrapped_and_main_blocks() {
        let tmp = TempDir::new().expect("tempdir");
        let md_path = tmp.path().join("exec.md");
        fs::write(
            &md_path,
            "\
```finch
var sum = 0
for i in 1...5 {
    sum += i
}
assert(sum == 15)
```

```finch
func main() {
    let x = 20 + 22
    precondition(x == 42)
}
```
",
        )
        .expect("write exec md");

        let report = run_doctests(
            &DoctestOptions {
                path: Some(md_path),
                run: true,
                ..DoctestOptions::default()
            },
            ColorMode::Plain,
        )
        .expect("run doctests with --run");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn mdbook_preprocessor_checks_v05_items_and_nested_sub_items() {
        let payload = serde_json::json!([
            {
                "root": "/book",
                "config": {},
                "renderer": "html",
                "mdbook_version": "0.5.1"
            },
            {
                "items": [
                    { "PartTitle": "Part I" },
                    {
                        "Chapter": {
                            "name": "Basics",
                            "content": "# Basics\n\n```finch\nlet x: Int = 1 + 2\nassert(x == 3)\n```\n\n```finch,compile_fail\nlet bad: Int = \"nope\"\n```\n",
                            "number": [1],
                            "sub_items": [
                                {
                                    "Chapter": {
                                        "name": "Nested",
                                        "content": "```finch,no_run\nfunc helper() -> Int { 42 }\n```\n\n```finch,ignore\n// synopsis\n```\n",
                                        "number": [1, 1],
                                        "sub_items": [],
                                        "path": "nested/sub.md",
                                        "source_path": "nested/sub.md",
                                        "parent_names": ["Basics"]
                                    }
                                }
                            ],
                            "path": "basics.md",
                            "source_path": "basics.md",
                            "parent_names": []
                        }
                    },
                    "Separator",
                    {
                        "Chapter": {
                            "name": "Draft",
                            "content": "",
                            "number": [2],
                            "sub_items": [],
                            "path": null,
                            "source_path": null,
                            "parent_names": []
                        }
                    }
                ]
            }
        ]);

        let (report, book_json) = check_mdbook(
            &payload.to_string(),
            &DoctestOptions::default(),
            ColorMode::Plain,
        )
        .expect("mdbook check");

        assert!(report.all_passed(), "{}", report.render());
        assert_eq!(report.files_scanned, 3);
        assert_eq!(report.passed, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.ignored, 1);

        let parsed_out: JsonValue = serde_json::from_str(&book_json).expect("valid json");
        assert_eq!(parsed_out, payload[1]);
    }

    #[test]
    fn mdbook_preprocessor_supports_v04_sections_and_reports_failures() {
        let payload = serde_json::json!([
            { "root": "/book", "renderer": "html", "mdbook_version": "0.4.40" },
            {
                "sections": [
                    {
                        "Chapter": {
                            "name": "Broken",
                            "content": "# Broken\n\n```finch\nlet x: Int = \"oops\"\n```\n\n```finch,compile_fail\nlet valid = 42\n```\n",
                            "sub_items": [],
                            "path": "broken.md",
                            "source_path": "broken.md"
                        }
                    }
                ]
            }
        ]);

        let (report, _book_json) = check_mdbook(
            &payload.to_string(),
            &DoctestOptions::default(),
            ColorMode::Plain,
        )
        .expect("mdbook check");

        assert!(!report.all_passed());
        assert_eq!(report.files_scanned, 1);
        assert_eq!(report.passed, 0);
        assert_eq!(report.failed, 2);
        assert!(report.failures[0].display_label().contains("broken.md:3"));
        assert!(report.failures[1].display_label().contains("broken.md:7"));

        // Invalid payloads return a clean DriverError instead of panicking.
        assert!(check_mdbook("not json", &DoctestOptions::default(), ColorMode::Plain).is_err());
        assert!(check_mdbook("{}", &DoctestOptions::default(), ColorMode::Plain).is_err());
        assert!(check_mdbook("[{}]", &DoctestOptions::default(), ColorMode::Plain).is_err());
    }
}
