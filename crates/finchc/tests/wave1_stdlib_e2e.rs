#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! End-to-end native tests for the Wave 1 pure-Finch standard library modules
//! (`encoding`, `bytes`, `mem`, `iter`, `bignum`, `toml`, `asn1`, `log`, `trace`).
//!
//! Verifies that:
//! 1. every module's embedded `@Test` suite compiles and passes natively through
//!    `finchc test stdlib/<mod>/<mod>.finch`, with at least 20 tests per module;
//! 2. a standalone user program in a fresh temporary directory (no `finch.toml`,
//!    no copied `stdlib/`) can `import` all nine modules plus `json` and execute
//!    one representative call from each.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const WAVE1_PURE_MODULES: [&str; 9] = [
    "encoding", "bytes", "mem", "iter", "bignum", "toml", "asn1", "log", "trace",
];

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
    debug_lib
}

/// Parses the `tests passed:\n<N>` summary printed by `finchc test`.
fn passed_count(stdout: &str) -> Option<usize> {
    let mut lines = stdout.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if line == "tests passed:" {
            return lines.next().and_then(|n| n.parse().ok());
        }
    }
    None
}

#[test]
fn wave1_pure_stdlib_suites_pass_natively() {
    let rt_lib = find_or_build_runtime_lib();
    let root = workspace_root();
    let mut total = 0usize;
    for module in WAVE1_PURE_MODULES {
        let file = root
            .join("stdlib")
            .join(module)
            .join(format!("{module}.finch"));
        assert!(file.is_file(), "missing {}", file.display());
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
            "`finchc test {}` failed ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            file.display(),
            out.status
        );
        let passed = passed_count(&stdout).unwrap_or_else(|| {
            panic!("no `tests passed:` summary for {module}:\nstdout:\n{stdout}\nstderr:\n{stderr}")
        });
        assert!(
            passed >= 20,
            "expected at least 20 passing @Tests in stdlib/{module}, got {passed}"
        );
        total += passed;
    }
    assert!(total >= 200, "expected >= 200 Wave 1 @Tests, got {total}");
}

const USER_PROGRAM: &str = r#"import encoding
import bytes
import mem
import iter
import bignum
import toml
import asn1
import log
import trace
import json

struct Point: Equatable, Encode, Decode {
    let x: Int
    let y: Int
}

func main() {
    print(encoding.encodeHex([222, 173, 190, 239]))
    match encoding.decodeBase64("aGk=") {
        case let .ok(raw) => print(raw.count)
        case .err(_) => print("bad base64")
    }

    match bytes.pack(">H", [.u16(258)]) {
        case let .ok(packed) => print(packed.count)
        case .err(_) => print("bad pack")
    }

    print(mem.constantTimeEq([1, 2, 3], [1, 2, 3]))

    let chunks = iter.chunked([1, 2, 3, 4, 5], size: 2)
    print(chunks.count)

    match bignum.BigUInt.parse("340282366920938463463374607431768211456") {
        case let .ok(big) => print(big.mul(big).toString().count)
        case .err(_) => print("bad bignum")
    }

    match toml.parse("[server]\nport = 8080\n") {
        case let .ok(doc) => print(doc.get("server") != nil)
        case .err(_) => print("bad toml")
    }

    match asn1.ObjectIdentifier.parse("1.3.101.112") {
        case let .ok(oid) => print(oid.toString())
        case .err(_) => print("bad oid")
    }

    let sink = log.MemorySink.create()
    let logger = log.makeLogger(sink: sink, target: "app")
    logger.info("started")
    print(sink.count())

    match trace.SpanContext.parseTraceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01") {
        case let .ok(ctx) => print(ctx.toTraceparent())
        case .err(_) => print("bad traceparent")
    }

    match json.encode(Point(x: 1, y: 2)) {
        case let .ok(text) => print(text)
        case .err(_) => print("bad json")
    }
}
"#;

#[test]
fn standalone_program_imports_all_wave1_pure_stdlib_modules() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("wave1_imports.finch");
    let bin_path = tmp.path().join("wave1_imports");
    fs::write(&src_path, USER_PROGRAM).expect("write program");

    let build = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            src_path.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
            "--runtime-lib",
            rt_lib.to_str().unwrap(),
            "--no-cache",
        ])
        .current_dir(tmp.path())
        .output()
        .expect("run finchc build");
    assert!(
        build.status.success(),
        "finchc build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let run = Command::new(&bin_path).output().expect("run binary");
    assert!(
        run.status.success(),
        "wave1_imports exited with {:?}\nstderr: {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    assert_eq!(
        lines,
        vec![
            "deadbeef",
            "2",
            "2",
            "true",
            "3",
            "78",
            "true",
            "1.3.101.112",
            "1",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            r#"{"x":1,"y":2}"#,
        ],
        "unexpected output:\n{stdout}"
    );
}
