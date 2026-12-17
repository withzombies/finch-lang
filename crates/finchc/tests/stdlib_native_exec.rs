//! Native end-to-end execution tests for `finchc build` and `finchc test`.
//!
//! Verifies:
//! 1. Compiling and natively executing `add(19, 23)` -> `42` as a standalone
//!    Mach-O / ELF binary linked against `libfinch_rt.a`.
//! 2. Compiling and natively executing every `.finch` test suite under `stdlib/`
//!    (all 10 files) via `finchc test`.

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

fn collect_finch_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read stdlib dir")
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_finch_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("finch") {
            out.push(path);
        }
    }
}

#[test]
fn build_and_execute_standalone_add_42() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("add42.finch");
    let bin_path = tmp.path().join("add42");

    fs::write(
        &src_path,
        r#"
func add(_ a: Int, _ b: Int) -> Int {
    a + b
}

func main() {
    print(add(19, 23))
}
"#,
    )
    .expect("write add42.finch");

    let build_out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            src_path.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
            "--runtime-lib",
            rt_lib.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .expect("run finchc build");
    assert!(
        build_out.status.success(),
        "finchc build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );
    assert!(bin_path.is_file(), "expected output binary");

    let run_out = Command::new(&bin_path)
        .output()
        .expect("run compiled add42 binary");
    assert!(
        run_out.status.success(),
        "add42 binary failed with {:?}\nstderr: {}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "42");
}

#[test]
fn all_stdlib_finch_suites_execute_natively_and_pass() {
    let rt_lib = find_or_build_runtime_lib();
    let root = workspace_root();
    let stdlib_dir = root.join("stdlib");
    let mut files = Vec::new();
    collect_finch_files(&stdlib_dir, &mut files);
    assert!(
        files.len() >= 10,
        "expected at least 10 stdlib .finch files, found {}",
        files.len()
    );

    for file in &files {
        let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .args([
                "test",
                file.to_str().unwrap(),
                "--runtime-lib",
                rt_lib.to_str().unwrap(),
                "--no-cache",
            ])
            .current_dir(&root)
            .output()
            .expect("run finchc test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "native `finchc test {}` failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            file.display(),
            out.status
        );
        assert!(
            stdout.contains("tests passed:"),
            "expected `tests passed:` summary for {}:\nstdout:\n{stdout}\nstderr:\n{stderr}",
            file.display()
        );
    }
}
