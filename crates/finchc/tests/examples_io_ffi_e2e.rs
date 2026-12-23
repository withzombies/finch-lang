//! Standalone native Mach-O arm64 end-to-end execution tests for the Wave 4
//! codec, stream, `kqueue` TCP/File I/O, and standalone Rust crate FFI examples:
//! - `examples/json_and_tiny.finch`
//! - `examples/stream_pipeline.finch`
//! - `examples/tcp_ping_pong.finch`
//! - `examples/rust_interop_demo/` (+ negative `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml` export-policy checks)
//!
//! Every compiled executable is copied into a fresh isolated `TempDir` and
//! executed with `env_clear().env("PATH", "/usr/bin:/bin")` to prove zero
//! runtime dependency on `cargo` or `finchc`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

pub mod common;
use common::{runtime_lib, workspace_root};

fn build_and_run_isolated(source_path: &Path, bin_name: &str, use_cache: bool) -> Output {
    let rt_lib = runtime_lib();
    let build_dir = TempDir::new().expect("build tempdir");
    let built_bin = build_dir.path().join(bin_name);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_finchc"));
    cmd.args([
        "build",
        source_path.to_str().expect("utf8 source path"),
        "-o",
        built_bin.to_str().expect("utf8 output path"),
        "--runtime-lib",
        rt_lib.to_str().expect("utf8 runtime lib path"),
    ]);
    if !use_cache {
        cmd.arg("--no-cache");
    }

    let build_out = cmd.output().expect("failed to execute finchc build");
    assert!(
        build_out.status.success(),
        "finchc build failed for {}:\nstdout:\n{}\nstderr:\n{}",
        source_path.display(),
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(
        built_bin.is_file(),
        "expected compiled executable at {}",
        built_bin.display()
    );

    // Copy ONLY the standalone executable into a clean empty TempDir and run
    // with stripped environment (`env -i PATH=/usr/bin:/bin`).
    let run_dir = TempDir::new().expect("isolated run tempdir");
    let isolated_bin = run_dir.path().join(bin_name);
    fs::rename(&built_bin, &isolated_bin).expect("move compiled binary to isolated run dir");

    // Remove the build directory before running so the binary cannot depend on
    // any build-time objects, caches, or archives.
    drop(build_dir);

    let run_out = Command::new(&isolated_bin)
        .current_dir(run_dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("failed to execute standalone Finch binary");

    assert!(
        run_out.status.success(),
        "standalone `{bin_name}` failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    run_out
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create destination dir");
    for entry in fs::read_dir(src).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "target" || name_str == ".finch-cache" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).expect("copy file");
        }
    }
}

#[test]
fn example_json_and_tiny_runs_standalone() {
    let example = workspace_root().join("examples/json_and_tiny.finch");
    let out = build_and_run_isolated(&example, "json_and_tiny", false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();

    assert_eq!(
        lines,
        vec![
            r#"point_json={"x":3,"y":4}"#,
            "point_tiny=Point{x=3;y=4;}",
            "point_debug=Point(x: 3, y: 4)",
            "point_roundtrip=Point(x: 3, y: 4)",
            r#"user_json={"user_id":7}"#,
            "user_tiny=User{user_id=7;}",
            "user_debug=User(userID: 7, token: <redacted>)",
            "settings_default=443:3",
            "settings_explicit=8080:api:5",
            "settings_unknown=ERR:unknownKey",
            "settings_dup=ERR:duplicateKey",
            "port_ok=443",
            "port_zero=ERR:invalidValue",
            "patch_missing=Sam",
            "patch_null=nil",
            "patch_value=Rae",
            "nested_none=null",
            "nested_some_nil=ERR:ambiguousNull",
            r#"nested_some_some="Ada""#,
        ],
        "unexpected stdout from json_and_tiny:\n{stdout}"
    );
}

#[test]
fn example_stream_pipeline_runs_standalone() {
    let example = workspace_root().join("examples/stream_pipeline.finch");
    let out = build_and_run_isolated(&example, "stream_pipeline", false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();

    assert_eq!(
        lines,
        vec![
            "chain_sum=36",
            "zip=Ada:10,Lin:20",
            "merge_two=5:36",
            "merge_many=30",
            "heterogeneous=15:2",
            "par_map_sum=91",
            "early_break_taken=3",
            "latest=42",
        ],
        "unexpected stdout from stream_pipeline:\n{stdout}"
    );
}

#[test]
fn example_tcp_ping_pong_runs_standalone() {
    let example = workspace_root().join("examples/tcp_ping_pong.finch");
    let expected = vec![
        "port_ok=true",
        "ping_byte=42",
        "client_read=pong:ping",
        "server_read=hello finch",
        "reader_independent=true",
        "file_shared_alias=true",
        "reader_bytes_ok=true",
    ];

    // 1. Run standalone in a completely empty TempDir (`env -i PATH=/usr/bin:/bin`).
    let out_empty = build_and_run_isolated(&example, "tcp_ping_pong", false);
    let stdout_empty = String::from_utf8_lossy(&out_empty.stdout);
    let lines_empty: Vec<&str> = stdout_empty.lines().collect();
    assert_eq!(
        lines_empty, expected,
        "unexpected stdout from tcp_ping_pong (empty dir):\n{stdout_empty}"
    );

    // 2. Also verify independent `file.reader()` positional reads on a freshly created
    //    temporary file (`finch_io_demo.tmp`) inside a clean isolated TempDir.
    let rt_lib = runtime_lib();
    let build_dir = TempDir::new().expect("build tempdir");
    let built_bin = build_dir.path().join("tcp_ping_pong");
    let build_out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            example.to_str().expect("utf8 path"),
            "-o",
            built_bin.to_str().expect("utf8 output path"),
            "--runtime-lib",
            rt_lib.to_str().expect("utf8 runtime lib path"),
            "--no-cache",
        ])
        .output()
        .expect("run finchc build for tcp_ping_pong");
    assert!(build_out.status.success());

    let run_dir = TempDir::new().expect("temp file run dir");
    let isolated_bin = run_dir.path().join("tcp_ping_pong");
    fs::rename(&built_bin, &isolated_bin).expect("move tcp_ping_pong binary");
    fs::write(
        run_dir.path().join("finch_io_demo.tmp"),
        "line-one\nline-two\n",
    )
    .expect("write temp file");
    drop(build_dir);

    let out_tmp = Command::new(&isolated_bin)
        .current_dir(run_dir.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run tcp_ping_pong with temp file");
    assert!(
        out_tmp.status.success(),
        "tcp_ping_pong (temp file) failed: {:?}",
        out_tmp.status
    );
    let stdout_tmp = String::from_utf8_lossy(&out_tmp.stdout);
    let lines_tmp: Vec<&str> = stdout_tmp.lines().collect();
    assert_eq!(
        lines_tmp, expected,
        "unexpected stdout from tcp_ping_pong (temp file):\n{stdout_tmp}"
    );
}

#[test]
fn relative_package_paths_resolve_rust_imports_from_the_finch_manifest() {
    let stage = TempDir::new().expect("stage tempdir");
    let package = stage.path().join("examples/rust demo");
    copy_dir_recursive(
        &workspace_root().join("examples/rust_interop_demo"),
        &package,
    );

    // Cargo builds the generated wrapper from a different directory. The
    // dependency must still point at the same crate that Finch inspected.
    for (cwd, input) in [
        (stage.path(), "examples/rust demo"),
        (package.as_path(), "."),
        (package.as_path(), "finch.toml"),
    ] {
        let binary = stage.path().join("demo");
        let build = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .current_dir(cwd)
            .args(["build", input, "--runtime-lib"])
            .arg(runtime_lib())
            .arg("-o")
            .arg(&binary)
            .output()
            .expect("build with a relative package path");
        assert!(build.status.success(), "{input}: {build:?}");
        let run = Command::new(&binary).output().expect("run demo");
        assert!(run.status.success(), "{input}: {run:?}");
        assert_eq!(run.stdout, b"42\npush1=22\npush2=42\ntotal=42\n");
        fs::remove_file(binary).expect("remove previous build");
    }
}

#[test]
fn example_rust_interop_demo_runs_standalone_and_enforces_export_rules() {
    let repo_demo = workspace_root().join("examples/rust_interop_demo");
    let stage_dir = TempDir::new().expect("stage tempdir");
    let demo_copy = stage_dir.path().join("rust_interop_demo");
    copy_dir_recursive(&repo_demo, &demo_copy);

    // 1. Positive standalone native execution (zero `cargo` or `finchc` on PATH!).
    let out = build_and_run_isolated(&demo_copy, "rust_interop_demo", true);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec!["42", "push1=22", "push2=42", "total=42"],
        "unexpected stdout from rust_interop_demo:\n{stdout}"
    );

    // 2. Negative test (`guide/src/json-and-rust-interop.md#selected-exports-exports--`): calling unselected `stats.internalDebugMagic()`
    //    MUST fail `finchc check` and `finchc build` BEFORE linking (no binary emitted).
    let neg_unselected_dir = TempDir::new().expect("unselected neg tempdir");
    let neg_unselected = neg_unselected_dir.path().join("rust_interop_demo");
    copy_dir_recursive(&repo_demo, &neg_unselected);
    fs::write(
        neg_unselected.join("src/main.finch"),
        "import stats\n\nfunc main() {\n    print(stats.internalDebugMagic())\n}\n",
    )
    .expect("overwrite main.finch with unselected call");

    let check_unselected = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "check",
            neg_unselected.to_str().expect("utf8 path"),
            "--no-cache",
        ])
        .output()
        .expect("run finchc check");
    assert!(
        !check_unselected.status.success(),
        "calling unselected stats.internalDebugMagic() must fail finchc check"
    );
    let stderr_unselected = String::from_utf8_lossy(&check_unselected.stderr);
    assert!(
        stderr_unselected.contains("internalDebugMagic")
            && stderr_unselected.contains("not exported"),
        "expected unselected export diagnostic:\n{stderr_unselected}"
    );
    assert!(
        stderr_unselected.contains("internal_debug_magic")
            && stderr_unselected.contains("finch.toml"),
        "expected finch.toml suggestion for internal_debug_magic:\n{stderr_unselected}"
    );

    let bad_bin = neg_unselected_dir.path().join("should_not_exist");
    let build_unselected = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            neg_unselected.to_str().expect("utf8 path"),
            "-o",
            bad_bin.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("run finchc build on unselected");
    assert!(
        !build_unselected.status.success(),
        "unselected call must fail build before linking"
    );
    assert!(!bad_bin.exists(), "no binary may be emitted on sema error");
    assert!(
        !neg_unselected.join(".finch-cache/rust").exists(),
        "must fail semantic checking before invoking cargo for Rust wrapper staticlib"
    );

    // 3. Negative test (`guide/src/json-and-rust-interop.md#whole-crate-exports-exports--`): switching `exports = "*"` MUST fail
    //    before linking naming the unsupported generic item `generic_helper`.
    let neg_whole_dir = TempDir::new().expect("whole-crate neg tempdir");
    let neg_whole = neg_whole_dir.path().join("rust_interop_demo");
    copy_dir_recursive(&repo_demo, &neg_whole);
    fs::write(
        neg_whole.join("finch.toml"),
        "[package]\nname = \"rust_interop_demo\"\nversion = \"0.1.0\"\n\n[rust.stats]\ncrate = \"rust_stats\"\npath = \"rust_stats\"\nexports = \"*\"\n",
    )
    .expect("overwrite finch.toml with exports = \"*\"");

    let check_whole = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "check",
            neg_whole.to_str().expect("utf8 path"),
            "--no-cache",
        ])
        .output()
        .expect("run finchc check with exports = *");
    assert!(
        !check_whole.status.success(),
        "exports = \"*\" must fail because rust_stats contains unsupported generic_helper<T>"
    );
    let stderr_whole = String::from_utf8_lossy(&check_whole.stderr);
    assert!(
        stderr_whole.contains("generic_helper"),
        "expected diagnostic naming unsupported generic item `generic_helper`:\n{stderr_whole}"
    );
}
