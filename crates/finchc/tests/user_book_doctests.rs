#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Automated Rust-book-style doctest gate covering 100% of `guide/src/**/*.md`.
//!
//! Ensures every ` ```finch ` and ` ```finch,no_run ` block in The Finch Programming
//! Language parses, passes full 10-pass `finch-sema` type/isolation/exit checking,
//! and passes `finch-mir` lowering & verification, every ` ```finch,compile_fail `
//! block fails compilation as intended, and every runnable `func main()` snippet
//! compiles and executes natively with exit code 0.

use std::fs;
use std::path::Path;
use std::process::Command;

use finch_diagnostics::ColorMode;
use finchc::doctest::{DoctestOptions, run_doctests};
use tempfile::TempDir;

pub mod common;
use common::{runtime_lib, workspace_root};

#[test]
fn user_book_doctests_check_and_run_all_guide_chapters() {
    let root = workspace_root();
    let guide_src = root.join("guide").join("src");
    assert!(
        guide_src.is_dir(),
        "expected guide/src directory at {}",
        guide_src.display()
    );

    let rt_lib = runtime_lib().to_owned();
    let report = run_doctests(
        &DoctestOptions {
            path: Some(guide_src),
            run: true,
            release: false,
            extended: true,
            deny_warnings: true,
            runtime_lib: Some(rt_lib),
            target: None,
            filter: None,
        },
        ColorMode::Plain,
    )
    .expect("run_doctests returned fatal driver error");

    assert!(
        report.all_passed(),
        "user book doctests failed:\n{}",
        report.render()
    );
    assert!(
        report.files_scanned >= 29,
        "expected at least 29 guide chapters, scanned {}",
        report.files_scanned
    );
    assert!(
        report.passed >= 200,
        "expected at least 200 passing doctests across guide/src, got {}",
        report.passed
    );
}

#[test]
fn agent_skill_examples_check_and_run() {
    let report = run_doctests(
        &DoctestOptions {
            path: Some(workspace_root().join("skills")),
            run: true,
            release: false,
            extended: true,
            deny_warnings: true,
            runtime_lib: Some(runtime_lib().to_owned()),
            target: None,
            filter: None,
        },
        ColorMode::Plain,
    )
    .expect("run_doctests returned fatal driver error");
    assert!(
        report.all_passed(),
        "skill doctests failed:\n{}",
        report.render()
    );
    assert_eq!(report.files_scanned, 2);
}

#[test]
fn coming_from_chapter_compiles_every_finch_example() {
    let root = workspace_root();
    let chapter = root.join("guide").join("src").join("coming-from.md");
    assert!(
        chapter.is_file(),
        "expected coming-from chapter at {}",
        chapter.display()
    );

    let rt_lib = runtime_lib().to_owned();
    let report = run_doctests(
        &DoctestOptions {
            path: Some(chapter),
            run: true,
            release: false,
            extended: false,
            deny_warnings: false,
            runtime_lib: Some(rt_lib),
            target: None,
            filter: None,
        },
        ColorMode::Plain,
    )
    .expect("run_doctests returned fatal driver error");

    assert!(
        report.all_passed(),
        "coming-from.md doctests failed:\n{}",
        report.render()
    );
    assert_eq!(report.files_scanned, 1);
    assert_eq!(
        report.passed, 5,
        "expected the examples for Swift, Go, Ruby and Python and the rejected Swift string"
    );
    assert_eq!(
        report.ignored, 0,
        "expected 0 ignored blocks in coming-from.md"
    );
    assert_eq!(
        report.failed, 0,
        "expected 0 failed blocks in coming-from.md"
    );
}

#[test]
fn mdbook_build_fails_on_invalid_finch_block_and_succeeds_on_valid_book() {
    // Ensure the `finchc` binary is built and up-to-date before invoking the wrapper script.
    let finchc_bin = Path::new(env!("CARGO_BIN_EXE_finchc"));
    assert!(
        finchc_bin.is_file(),
        "expected compiled finchc binary at {}",
        finchc_bin.display()
    );

    let root = workspace_root();
    let wrapper = root.join("scripts").join("mdbook-finch-doctest.sh");
    assert!(
        wrapper.is_file(),
        "expected mdBook preprocessor wrapper at {}",
        wrapper.display()
    );

    let tmp = TempDir::new().expect("tempdir");
    let src_dir = tmp.path().join("src");
    fs::create_dir_all(&src_dir).expect("create src dir");

    let wrapper_toml_path = wrapper.to_string_lossy().replace('\\', "/");
    fs::write(
        tmp.path().join("book.toml"),
        format!(
            "[book]\ntitle = \"Finch Doctest Gate Test\"\nsrc = \"src\"\n\n[preprocessor.finch-doctest]\ncommand = \"{wrapper_toml_path}\"\n"
        ),
    )
    .expect("write book.toml");

    fs::write(
        src_dir.join("SUMMARY.md"),
        "# Summary\n\n- [Chapter One](chapter.md)\n",
    )
    .expect("write SUMMARY.md");

    let chapter_path = src_dir.join("chapter.md");
    fs::write(
        &chapter_path,
        "# Chapter One\n\n```finch\nlet answer: Int = 40 + 2\nassert(answer == 42)\n```\n\n```finch,compile_fail\nlet bad: Int = \"not an int\"\n```\n",
    )
    .expect("write valid chapter.md");

    let ok_output = Command::new("mdbook")
        .arg("build")
        .current_dir(tmp.path())
        .output()
        .expect("failed to invoke mdbook build");
    let ok_stderr = String::from_utf8_lossy(&ok_output.stderr);
    assert!(
        ok_output.status.success(),
        "expected mdbook build to succeed on valid Finch blocks, got status {}:\nstderr:\n{ok_stderr}",
        ok_output.status
    );
    assert!(
        ok_stderr
            .contains("[finch-doctest] Checked 2 Finch code blocks across 1 chapters (0 errors)"),
        "expected preprocessor summary in stderr, got:\n{ok_stderr}"
    );

    // Now introduce a type error into the normal `finch` block and assert mdbook build aborts.
    fs::write(
        &chapter_path,
        "# Chapter One\n\n```finch\nlet x: Int = \"oops\"\n```\n\n```finch,compile_fail\nlet bad: Int = \"not an int\"\n```\n",
    )
    .expect("write invalid chapter.md");

    let fail_output = Command::new("mdbook")
        .arg("build")
        .current_dir(tmp.path())
        .output()
        .expect("failed to invoke mdbook build on invalid book");
    let fail_stderr = String::from_utf8_lossy(&fail_output.stderr);
    assert!(
        !fail_output.status.success(),
        "expected mdbook build to FAIL on invalid Finch block, but it succeeded!\nstderr:\n{fail_stderr}"
    );
    assert!(
        fail_stderr.contains("chapter.md:3 (doctest #1)"),
        "expected failing block location in stderr, got:\n{fail_stderr}"
    );
    assert!(
        fail_stderr.contains("Int") && fail_stderr.contains("String"),
        "expected Finch type-mismatch diagnostic (Int vs String) in stderr, got:\n{fail_stderr}"
    );
}

#[test]
fn doctest_lint_keeps_mdbook_stdout_json_only_and_can_deny_warnings() {
    use std::io::Write;
    use std::process::Stdio;

    let chapter = serde_json::json!({"items": [{"Chapter": {
        "source_path": "chapter.md",
        "content": "# Title\n\n```finch\n# var number = 1\nprint(number)\n```\n\n```finch\nfunc lookup(_ n: Int, _ ok: Bool) -> (Int, Bool) { (n, ok) }\n```\n"
    }}]});
    let input = serde_json::to_vec(&serde_json::json!([{}, chapter])).unwrap();
    for (strict, extended) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_finchc"));
        cli.args(["doctest", "--mdbook-preprocessor"]);
        if extended {
            cli.arg("--extended");
        }
        if strict {
            cli.arg("--deny-warnings");
        }
        let mut child = cli
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&input).unwrap();
        let out = child.wait_with_output().unwrap();
        let warnings = String::from_utf8(out.stderr).unwrap();
        assert!(warnings.contains("chapter.md:4:3"), "{warnings}");
        assert_eq!(warnings.matches("warning[L0001]").count(), 1, "{warnings}");
        assert_eq!(
            warnings.matches("warning[L0027]").count(),
            usize::from(extended),
            "{warnings}"
        );
        if extended {
            assert!(warnings.contains("chapter.md:9:"), "{warnings}");
        }
        if strict {
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
        } else {
            assert!(out.status.success(), "{warnings}");
            let book = serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap();
            assert_eq!(book, chapter);
        }
    }
}
