#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! End-to-end native execution tests for unified Finch standard library imports.
//!
//! Verifies that a standalone `.finch` program in a fresh temporary directory
//! (with NO `finch.toml` and NO copied `stdlib/` files) can `import` every
//! standard library module (`io`, `tasks`, `sync`, `streams`, `time`, `math`,
//! `strings`, `collections`, `codec`, `Json`, `Tiny`), seamlessly combining
//! runtime-backed intrinsics and embedded Finch implementations under one module
//! namespace, without polluting the unimported prelude or leaking stdlib `@Test`s.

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

#[test]
fn standalone_program_imports_and_executes_all_unified_stdlib_modules() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("all_stdlib.finch");
    let bin_path = tmp.path().join("all_stdlib");
    let sample_file = tmp.path().join("greeting.txt");
    fs::write(&sample_file, "hello unified stdlib\nsecond line\n").expect("write sample file");

    let sample_path_escaped = sample_file
        .to_str()
        .expect("utf8 path")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");

    let program = format!(
        r#"
import io
import tasks
import sync
import streams
import time
import math
import strings
import collections
import codec
import Json
import Tiny

struct Config: Equatable, Debug, Encode, Decode {{
    let host: String
    let port: Int
}}

func main() {{
    // 1. `time`: Duration factories, arithmetic, Display
    let dur: time.Duration = time.Duration.seconds(2)
    let bonus: Duration = Duration.milliseconds(500)
    assert(dur.millis == 2000)
    assert(bonus.millis == 500)
    print("time=\(dur.millis + bonus.millis)")

    // 2. `math`: qualified & unqualified helpers + MathError
    let g = math.gcd(42, 18)
    let l = lcm(6, 15)
    let p = math.checkedPow(2, exp: 10).unwrapOr(0)
    let c = clamp(25, min: 0, max: 10)
    let s = math.sumInts([1, 2, 3, 4])
    assert(g == 6 && l == 30 && p == 1024 && c == 10 && s == 10)
    match math.divEuclid(10, by: 0) {{
        case .err(.divisionByZero) => {{}}
        case _ => {{ assert(false) }}
    }}
    print("math=\(g),\(l),\(p),\(c),\(s)")

    // 3. `strings`: radix parseInt, formatInt, padLeft, reverseClusters
    let parsed = strings.parseInt("ff", radix: 16).unwrapOr(0)
    let formatted = formatInt(255, radix: 16)
    let padded = strings.padLeft("7", toLength: 3, with: "0")
    let rev = reverseClusters("finch")
    assert(parsed == 255 && formatted == "ff" && padded == "007" && rev == "hcnif")
    print("strings=\(parsed),\(formatted),\(padded),\(rev)")

    // 4. `collections`: Queue, Stack, Pair, Either, chunked, frequencies
    let q0: collections.Queue<Int> = collections.emptyQueue()
    let q1 = collections.queueEnqueue(q0, 10)
    let q2 = queueEnqueue(q1, 20)
    let (q3, first) = collections.queueDequeue(q2)
    assert(first.unwrapOr(0) == 10 && queuePeek(q3).unwrapOr(0) == 20)
    let pair = collections.Pair(first: "k", second: 99)
    let swappedPair = collections.swapped(pair)
    assert(swappedPair.first == 99 && swappedPair.second == "k")
    let e: collections.Either<Int, String> = collections.Either<Int, String>.left(7)
    let e2 = collections.mapLeft(e) {{ x in x * 6 }}
    assert(eitherLeft(e2).unwrapOr(0) == 42)
    let chunks = collections.chunked([1, 2, 3, 4, 5], size: 2)
    let freqs = frequencies(["a", "b", "a"])
    assert(chunks.count == 3 && freqs.get("a", default: 0) == 2)
    print("collections=\(first.unwrapOr(0)),\(eitherLeft(e2).unwrapOr(0)),\(chunks.count)")

    // 5. `io`: unified runtime File + pure-Finch withFile, HostPort, joinPath, normalizePath
    let hp = io.HostPort.parse("127.0.0.1:8080").unwrapOr(HostPort(host: "", port: 0))
    let joined = io.joinPath("/usr/local", "bin/finch")
    let norm = normalizePath("/a/b/../c/./d")
    let stem = io.fileStem("/tmp/archive.tar.gz").unwrapOr("")
    let ext = fileExtension("/tmp/archive.tar.gz").unwrapOr("")
    assert(hp.host == "127.0.0.1" && hp.port == 8080)
    assert(joined == "/usr/local/bin/finch" && norm == "/a/c/d")
    assert(stem == "archive.tar" && ext == "gz")
    let fileFirstLine = io.withFile("{sample_path_escaped}", body: {{ f in
        f.readLine()
    }}).unwrapOr("")
    assert(fileFirstLine == "hello unified stdlib")
    print("io=\(hp.port),\(norm),\(fileFirstLine)")

    // 6. `tasks`: unified RetryPolicy + retry + parFilter + yieldNow
    let policy = tasks.RetryPolicy.immediate(attempts: 3)
    assert(policy.isValid())
    let tries = sync.Atomic(0)
    let retryVal = tasks.retryWithPolicy(policy, operation: {{
        let n = tries.add(1)
        if n < 2 {{
            return Result<Int, String>.err("retry")
        }}
        tasks.yieldNow()
        return .ok(n * 21)
    }}).unwrapOr(0)
    let evens = tasks.parFilter([1, 2, 3, 4, 5, 6], limit: 2, predicate: {{ x in x % 2 == 0 }})
    assert(retryVal == 42 && evens.count == 3)
    print("tasks=\(retryVal),\(evens.count)")

    // 7. `sync`: unified Atomic/Mutex/Service + OnceFlag, TokenBucket, BoundedQueue, ActorCell
    let flag = sync.OnceFlag.create()
    assert(flag.tryClaim() && !flag.tryClaim() && flag.isSet())
    let bucket = TokenBucket.create(capacity: 3, initial: 2)
    assert(bucket.tryAcquire(1) && bucket.tryAcquire(1) && !bucket.tryAcquire(1))
    let bq: sync.BoundedQueue<Int> = sync.makeBoundedQueue(capacity: 2)
    assert(sync.boundedQueueTryPush(bq, 100) && boundedQueueTryPush(bq, 200))
    assert(!boundedQueueTryPush(bq, 300))
    let popped = sync.boundedQueueTryPop(bq).unwrapOr(0)
    assert(popped == 100)
    let m1 = sync.Mutex(10)
    let m2 = sync.Mutex(32)
    let lockedSum = sync.withLocks(m1, m2) {{ a, b in ((a, b), a + b) }}
    assert(lockedSum == 42)
    print("sync=\(popped),\(lockedSum)")

    // 8. `streams`: unified chain/zip + takeStream, dropStream, foldStream, countStream
    let chained = streams.chain([1, 2, 3], [4, 5])
    let head3 = streams.takeStream(chained, count: 3)
    let tail2 = dropStream(streams.chain([1, 2, 3], [4, 5]), count: 3)
    let total = streams.foldStream(streams.chain([10, 20], [12]), initial: 0, combine: {{ acc, x in acc + x }})
    assert(head3.count == 3 && tail2.count == 2 && total == 42)
    print("streams=\(head3.count),\(tail2.count),\(total)")

    // 9. `codec` + `Json` + `Tiny`: roundTripJson, roundTripTiny, applyField
    let cfg = Config(host: "finch.local", port: 443)
    let cfgJson = codec.roundTripJson(cfg).unwrapOr(Config(host: "", port: 0))
    let cfgTiny = roundTripTiny(cfg).unwrapOr(Config(host: "", port: 0))
    let patchedPort = codec.applyField(80, .present(443))
    let keptPort = applyField(80, .missing)
    assert(cfgJson == cfg && cfgTiny == cfg)
    assert(patchedPort == 443 && keptPort == 80)
    print("codec=\(cfgJson.host):\(cfgTiny.port),\(patchedPort),\(keptPort)")
}}
"#
    );

    fs::write(&src_path, program).expect("write all_stdlib.finch");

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
    assert!(bin_path.is_file(), "expected compiled native binary");

    let run_out = Command::new(&bin_path)
        .output()
        .expect("run compiled all_stdlib binary");
    assert!(
        run_out.status.success(),
        "all_stdlib binary failed with {:?}\nstdout: {}\nstderr: {}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let expected = "\
time=2500
math=6,30,1024,10,10
strings=255,ff,007,hcnif
collections=10,42,3
io=8080,/a/c/d,hello unified stdlib
tasks=42,3
sync=100,42
streams=3,2,42
codec=finch.local:443,443,80
";
    assert_eq!(stdout, expected, "unexpected program output:\n{stdout}");
}

#[test]
fn finchc_test_with_stdlib_imports_runs_only_user_tests() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let test_path = tmp.path().join("user_only_tests.finch");

    fs::write(
        &test_path,
        r#"
import io
import tasks
import sync
import streams
import time
import math
import strings
import collections
import codec

@Test
func userMathAndTimeTest() {
    #expect(math.gcd(15, 25) == 5)
    #expect(time.Duration.seconds(3).millis == 3000)
}

@Test
func userStringsAndCollectionsTest() {
    #expect(strings.parseInt("123").unwrapOr(0) == 123)
    #expect(collections.chunked([1, 2, 3, 4], size: 2).count == 2)
}
"#,
    )
    .expect("write user_only_tests.finch");

    let test_out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "test",
            test_path.to_str().unwrap(),
            "--runtime-lib",
            rt_lib.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .expect("run finchc test");
    assert!(
        test_out.status.success(),
        "finchc test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&test_out.stdout);
    assert!(
        stdout.contains("userMathAndTimeTest") && stdout.contains("userStringsAndCollectionsTest"),
        "expected both user tests to run:\n{stdout}"
    );
    let test_lines: Vec<&str> = stdout.lines().filter(|l| l.starts_with("test ")).collect();
    assert_eq!(
        test_lines.len(),
        2,
        "expected ONLY the 2 user @Test functions to run (no leaked stdlib @Tests):\n{stdout}"
    );
    assert!(
        stdout.contains("tests passed:\n2"),
        "expected exactly 2 tests passed:\n{stdout}"
    );
}

#[test]
fn unimported_prelude_allows_user_abs_and_min_natively() {
    let rt_lib = find_or_build_runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join("user_abs_min.finch");
    let bin_path = tmp.path().join("user_abs_min");

    fs::write(
        &src_path,
        r#"
func abs(_ x: Int) -> Int {
    if x < 0 { 0 - x } else { x }
}

func min(_ a: Int, _ b: Int) -> Int {
    if a < b { a } else { b }
}

func main() {
    print(abs(-35) + min(7, 19))
}
"#,
    )
    .expect("write user_abs_min.finch");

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
        "finchc build failed:\nstderr: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    let run_out = Command::new(&bin_path).output().expect("run binary");
    assert!(run_out.status.success());
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "42");
}
