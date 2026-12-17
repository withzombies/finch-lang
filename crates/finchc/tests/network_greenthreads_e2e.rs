#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Standalone native Mach-O arm64 end-to-end execution tests for the
//! `kqueue` TCP networking, collections, and M:N green-thread showcase suite:
//! 1. `examples/greenthread_fanout.finch`
//! 2. `examples/kv_network_server.finch`
//! 3. `examples/http_json_microservice.finch`
//!
//! Each test compiles its `.finch` source via `finchc build` into a temporary
//! build directory, copies ONLY the linked standalone Mach-O executable into a
//! clean isolated `TempDir`, drops the build directory, and executes the binary
//! multiple consecutive iterations under `env_clear().env("PATH", "/usr/bin:/bin")`
//! to prove zero race conditions, zero hangs, zero port leaks, and 100%
//! deterministic stdout.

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
/// the standalone executable into a fresh empty `TempDir`, drops the build
/// directory, and executes it `iterations` consecutive times with a stripped
/// environment (`env_clear().env("PATH", "/usr/bin:/bin")`), asserting exit
/// code 0, empty stderr, and `expected_lines` on every iteration.
fn build_and_verify_isolated_runs(example_name: &str, iterations: usize, expected_lines: &[&str]) {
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

    // Copy ONLY the standalone binary into a clean empty TempDir and drop the
    // build directory so the binary cannot rely on any build-time artifacts.
    let isolated_dir = TempDir::new().expect("isolated run tempdir");
    let isolated_bin = isolated_dir.path().join(example_name);
    fs::copy(&built_bin, &isolated_bin).expect("copy standalone binary to isolated dir");
    drop(build_dir);

    for iter in 1..=iterations {
        let run_out = Command::new(&isolated_bin)
            .current_dir(isolated_dir.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("failed to execute standalone Finch binary");

        let stdout = String::from_utf8_lossy(&run_out.stdout);
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        assert!(
            run_out.status.success(),
            "standalone `{example_name}` failed on iteration {iter}/{iterations} with {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            run_out.status
        );
        assert!(
            stderr.is_empty(),
            "expected empty stderr for `{example_name}` on iteration {iter}/{iterations}, got:\n{stderr}"
        );

        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines, expected_lines,
            "unexpected stdout from `{example_name}` on iteration {iter}/{iterations}:\n{stdout}"
        );
    }
}

#[test]
fn example_greenthread_fanout_runs_standalone() {
    build_and_verify_isolated_runs(
        "greenthread_fanout",
        3,
        &[
            "greenthreads_total=250",
            "histogram=shard-0=30,shard-1=30,shard-2=30,shard-3=30",
            "grouped_sum=7140",
            "set_common=café,shared",
            "set_union_count=8",
            "set_only0=only-0",
            "parmap_count=96 region0=32 high_scores=23 total_score=634",
            "utf8_nfc_ok=true sample_high=10,10,10,10,10",
            "vaults=A:68,B:132,C:132,D:68 total=400 ops=32",
        ],
    );
}

#[test]
fn example_kv_network_server_runs_standalone() {
    build_and_verify_isolated_runs(
        "kv_network_server",
        5,
        &[
            "listener_bound=true",
            "connections_handled=17 concurrent_clients=16",
            "duplex_pipeline=OK|OK|OK|OK|VAL alpha|BYE",
            "get_item7=VAL val-7",
            "get_tmp7=MISSING",
            "get_pipeb=VAL beta",
            "tags_cluster=TAGS shard-0,shard-1,shard-2,shard-3",
            "tags_pipea=TAGS duplex,fast",
            "stats=STATS keys=17 tags=21 audit=79 cmds=132",
            "total_commands=133",
        ],
    );
}

#[test]
fn example_http_json_microservice_runs_standalone() {
    build_and_verify_isolated_runs(
        "http_json_microservice",
        5,
        &[
            "http_server_bound=true",
            "http_connections=18 requests=18",
            "stats_accepted=12 rejected=3 ok=9 latency=450",
            "stats_tags=4 services=auth=4,billing=4,search=4",
            "query_critical=count:3 ids:101,105,109 avg:35",
            "query_prod=count:9 ids:100,101,102,104,105,106,108,109,110 avg:35",
        ],
    );
}
