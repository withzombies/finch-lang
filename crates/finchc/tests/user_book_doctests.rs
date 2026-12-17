#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Automated Rust-book-style doctest gate covering 100% of `guide/src/**/*.md`.
//!
//! Ensures every ` ```finch ` and ` ```finch,no_run ` block in The Finch Programming
//! Language parses, passes full 10-pass `finch-sema` type/isolation/exit checking,
//! and passes `finch-mir` lowering & verification, every ` ```finch,compile_fail `
//! block fails compilation as intended, and every runnable `func main()` snippet
//! compiles and executes natively with exit code 0.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use finch_diagnostics::ColorMode;
use finchc::doctest::{DoctestOptions, run_doctests};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn ensure_runtime_lib() -> PathBuf {
    static RT_LIB: OnceLock<PathBuf> = OnceLock::new();
    RT_LIB
        .get_or_init(|| {
            let root = workspace_root();
            let status = Command::new("cargo")
                .args(["build", "-p", "finch-rt"])
                .current_dir(&root)
                .status()
                .expect("failed to build finch-rt");
            assert!(status.success(), "cargo build -p finch-rt failed");
            let lib = root.join("target").join("debug").join("libfinch_rt.a");
            assert!(
                lib.is_file(),
                "expected built runtime archive at {}",
                lib.display()
            );
            lib
        })
        .clone()
}

#[test]
fn user_book_doctests_check_and_run_all_guide_chapters() {
    let root = workspace_root();
    let guide_src = root.join("guide").join("src");
    assert!(
        guide_src.is_dir(),
        "expected guide/src directory at {}",
        guide_src.display()
    );

    let rt_lib = ensure_runtime_lib();
    let report = run_doctests(
        &DoctestOptions {
            path: Some(guide_src),
            run: true,
            release: false,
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
