//! Standalone native end-to-end execution tests for core examples:
//! 1. `examples/hello_42.finch`
//! 2. `examples/travel_quote.finch`
//! 3. `examples/collections_and_traits.finch`
//! 4. `examples/report_service.finch`
//! 5. `examples/actor_and_locks.finch`
//! 6. `examples/lazy_ranges.finch`
//! 7. `examples/command_pipeline.finch`
//! 8. `examples/process_stream.finch`
//! 9. `examples/scoped_copy.finch`
//! 10. `examples/watch_changes.finch`
//!
//! Each test compiles its `.finch` file via `finchc build`, copies ONLY the
//! resulting native executable into a fresh isolated temporary directory, and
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
use std::process::Command;

use tempfile::TempDir;

pub mod common;
use common::{runtime_lib, workspace_root};

/// Compiles `examples/<example_name>.finch` with `finchc build`, copies ONLY
/// the linked executable into a brand-new isolated temporary directory, runs it
/// with `env_clear().env("PATH", "/usr/bin:/bin")`, and returns stdout lines.
fn build_and_run_isolated(example_name: &str) -> Vec<String> {
    let root = workspace_root();
    let rt_lib = runtime_lib();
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

    // Move ONLY the standalone binary into a separate clean directory. Linux refuses to
    // run a copy while a process that another test starts still has it open for writing.
    let isolated_dir = TempDir::new().expect("isolated run tempdir");
    let isolated_bin = isolated_dir.path().join(example_name);
    fs::rename(&built_bin, &isolated_bin).expect("move standalone binary to isolated dir");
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

#[test]
fn lazy_range_pulls_only_the_requested_elements() {
    assert_eq!(build_and_run_isolated("lazy_ranges"), ["5"]);
}

#[test]
fn command_pipeline_distinguishes_expected_failure_from_an_example_crash() {
    assert_eq!(
        build_and_run_isolated("command_pipeline"),
        [
            "MAY'S NOTES; WORK && PLAY (100%)",
            "Caught the expected failure in stage 0. Ignoring the count.",
        ]
    );
}

#[test]
fn process_stream_counts_the_complete_input_without_assuming_chunk_sizes() {
    let lines = build_and_run_isolated("process_stream");
    let [line] = lines.as_slice() else {
        panic!("expected one count, got {lines:?}")
    };
    assert!(
        line.starts_with("Read 2097152 bytes, largest chunk "),
        "{line}"
    );
}

#[test]
fn scoped_copy_preserves_the_original_when_the_limit_is_too_small() {
    assert_eq!(
        build_and_run_isolated("scoped_copy"),
        ["The 4-byte limit kept the original. The 5-byte copy succeeded."]
    );
}

#[test]
fn watcher_reports_a_change_or_an_explicit_poll_result() {
    let lines = build_and_run_isolated("watch_changes");
    assert!(
        lines.iter().any(|line| {
            line.contains("notes.txt")
                || line.starts_with("Re-read all watched paths")
                || line.starts_with("No file notifications")
        }),
        "{lines:?}"
    );
}
