//! Standalone native end-to-end execution tests for the 5 Wave 4 core examples:
//! 1. `examples/hello_42.finch`
//! 2. `examples/travel_quote.finch`
//! 3. `examples/collections_and_traits.finch`
//! 4. `examples/report_service.finch`
//! 5. `examples/actor_and_locks.finch`
//!
//! Each test compiles its `.finch` file via `finchc build`, copies ONLY the
//! resulting Mach-O executable into a fresh isolated temporary directory, and
//! executes it under a clean environment (`env_clear().env("PATH", "/usr/bin:/bin")`)
//! without `cargo` or `finchc` available, asserting exit code 0, empty stderr,
//! and exact stdout lines.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn find_or_build_runtime_lib() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_finchc"));
    if let Some(target_profile_dir) = bin.parent() {
        let candidate = target_profile_dir.join("libfinch_rt.a");
        if candidate.is_file() {
            return candidate;
        }
    }
    let root = workspace_root();
    let debug_lib = root.join("target/debug/libfinch_rt.a");
    if debug_lib.is_file() {
        return debug_lib;
    }
    let status = Command::new("cargo")
        .args(["build", "-p", "finch-rt"])
        .current_dir(&root)
        .status()
        .expect("failed to build finch-rt staticlib");
    assert!(status.success(), "cargo build -p finch-rt failed");
    assert!(
        debug_lib.is_file(),
        "expected libfinch_rt.a at {}",
        debug_lib.display()
    );
    debug_lib
}

/// Compiles `examples/<example_name>.finch` with `finchc build`, copies ONLY
/// the linked executable into a brand-new isolated temporary directory, runs it
/// with `env_clear().env("PATH", "/usr/bin:/bin")`, and returns stdout lines.
fn build_and_run_isolated(example_name: &str) -> Vec<String> {
    let root = workspace_root();
    let rt_lib = find_or_build_runtime_lib();
    let src_path = root.join("examples").join(format!("{example_name}.finch"));
    assert!(
        src_path.is_file(),
        "expected example source at {}",
        src_path.display()
    );

    let build_dir = TempDir::new().expect("build tempdir");
    let built_bin = build_dir.path().join(example_name);

    let build_out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            src_path.to_str().expect("utf8 src path"),
            "-o",
            built_bin.to_str().expect("utf8 bin path"),
            "--runtime-lib",
            rt_lib.to_str().expect("utf8 rt path"),
            "--no-cache",
        ])
        .current_dir(&root)
        .output()
        .expect("failed to run finchc build");
    assert!(
        build_out.status.success(),
        "`finchc build {}` failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        src_path.display(),
        build_out.status,
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        built_bin.is_file(),
        "expected compiled executable at {}",
        built_bin.display()
    );

    // Copy ONLY the standalone binary into a separate clean directory.
    let isolated_dir = TempDir::new().expect("isolated run tempdir");
    let isolated_bin = isolated_dir.path().join(example_name);
    fs::copy(&built_bin, &isolated_bin).expect("copy standalone binary to isolated dir");
    drop(build_dir);

    let run_out = Command::new(&isolated_bin)
        .current_dir(isolated_dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("failed to execute standalone Finch binary");

    let stdout = String::from_utf8_lossy(&run_out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run_out.stderr).into_owned();
    assert!(
        run_out.status.success(),
        "standalone `{example_name}` exited with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        run_out.status
    );
    assert!(
        stderr.is_empty(),
        "expected empty stderr for `{example_name}`, got:\n{stderr}"
    );

    stdout.lines().map(ToOwned::to_owned).collect()
}

#[test]
fn example_hello_42_standalone_e2e() {
    let lines = build_and_run_isolated("hello_42");
    assert_eq!(lines, vec!["42"]);
}

#[test]
fn example_travel_quote_standalone_e2e() {
    let lines = build_and_run_isolated("travel_quote");
    assert_eq!(
        lines,
        vec![
            "copy: Rome (3) -> Paris (3)",
            "sequential Rome: 500",
            "parallel Rome: 500",
            "parallel Paris: 660",
            "recovery Atlantis: no hotel for Atlantis",
            "recovery Narnia: no flight for Narnia",
        ]
    );
}

#[test]
fn example_collections_and_traits_standalone_e2e() {
    let lines = build_and_run_isolated("collections_and_traits");
    assert_eq!(
        lines,
        vec![
            "twice(bonus): 42",
            "caption(bonus): 21 points",
            "caption(medal): Gold",
            "any Scored bonus: 21 / 21 points",
            "any Scored medal: 50 / Gold",
            "Scores sum: 42",
            "utf8 exact eq: false",
            "utf8 nfc eq: true",
            "text counts: clusters=2 scalars=6 bytes=18",
            "text clusters: e\u{0301} | \u{1F469}\u{1F3FD}\u{200D}\u{1F4BB}",
            "slice(utf8:): ok=e bad=invalid",
            "array map+filter: 10,8,6",
            "array compactMap: 50,40,30",
            "array reduce: 15",
            "array sorted: 1,2,3,4,5",
            "dict optional: saved=some(some(42)) present=some(nil) absent=none",
            "map counts: base=2 updated=3 batch=16",
            "set union: 1,2,3,4,5",
            "set intersection: 3",
            "set subtracting: 1,2",
        ]
    );
}

#[test]
fn example_report_service_standalone_e2e() {
    let lines = build_and_run_isolated("report_service");
    assert_eq!(
        lines,
        vec![
            "report(7): ready(42)",
            "report(8): missing",
            "report(99): err(unavailable)",
            "sibling cancel: err(unavailable) cleanedUp=1",
            "pool balance: checkouts=4 releases=4",
        ]
    );
}

#[test]
fn example_actor_and_locks_standalone_e2e() {
    let lines = build_and_run_isolated("actor_and_locks");
    assert_eq!(
        lines,
        vec![
            "actor: saved=Ada removed=true current=nil",
            "atomic: before=10 after=14 batch0=14 batch1=18 final=22",
            "mutex: initial=10 prev=10 afterUpdate=11 drained=11 final=0",
            "withLocks2: first=moved second=empty src=0 dst=5",
            "withLocks3: move=moved empty=empty src=1 dst=4 log=Moved one item",
        ]
    );
}
