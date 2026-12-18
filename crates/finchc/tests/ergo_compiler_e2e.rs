//! End-to-end native execution tests for:
//! 1. Explicit generic type arguments on qualified/unqualified type receivers & static calls
//!    (`sync.ConcurrentSet<String>.new()`, `sync.ConcurrentMap<String, String>.new()`,
//!    `ConcurrentSet<String>.from(...)`, `pkg.Box<Int>(value: 7)`).
//! 2. Synthesized `Encode` & `Decode` for structs containing `[T]`, `[String: V]`, and `Float64`.
//! 3. Fallible stream pipeline combinators: `.tryMap`, `.tryParMap`, `.tryParMapOrdered`.
//! 4. `for a in record.attrs` + string interpolation with `Display` field (no `MIR009`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use tempfile::TempDir;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn runtime_lib() -> &'static PathBuf {
    static RT: OnceLock<PathBuf> = OnceLock::new();
    RT.get_or_init(|| {
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_finchc"));
        if let Some(dir) = bin.parent() {
            let candidate = dir.join("libfinch_rt.a");
            if candidate.is_file() {
                return candidate;
            }
        }
        let root = workspace_root();
        let status = Command::new("cargo")
            .args(["build", "-p", "finch-rt"])
            .current_dir(&root)
            .status()
            .expect("cargo build -p finch-rt");
        assert!(status.success(), "cargo build -p finch-rt failed");
        root.join("target/debug/libfinch_rt.a")
    })
}

fn run_finch(name: &str, src: &str) -> Vec<String> {
    let root = workspace_root();
    let rt_lib = runtime_lib();
    let dir = TempDir::new().expect("tempdir");
    let src_path = dir.path().join(format!("{name}.finch"));
    let bin_path = dir.path().join(name);
    fs::write(&src_path, src).expect("write source");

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
        .current_dir(&root)
        .output()
        .expect("run finchc build");
    assert!(
        build.status.success(),
        "finchc build {name} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let out = Command::new(&bin_path).output().expect("run binary");
    assert!(
        out.status.success(),
        "{name} exited with {:?}:\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn check_finch_fails(name: &str, src: &str) -> String {
    let root = workspace_root();
    let dir = TempDir::new().expect("tempdir");
    let src_path = dir.path().join(format!("{name}.finch"));
    fs::write(&src_path, src).expect("write source");
    let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(["check", src_path.to_str().unwrap(), "--no-cache"])
        .current_dir(&root)
        .output()
        .expect("run finchc check");
    assert!(
        !out.status.success(),
        "expected {name} to fail type-checking, but it succeeded"
    );
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn explicit_generic_receiver_static_calls_and_comparison_backtrack() {
    let src = r#"
import sync

struct Pair {
    let a: Int
    let b: Int
}

struct Box<T> {
    let value: T
}

func main() {
    let seenDirs = sync.ConcurrentSet<String>.new()
    _ = seenDirs.insert("/tmp")
    _ = seenDirs.insert("/var")
    assert(seenDirs.contains("/tmp"))
    assert(!seenDirs.contains("/etc"))

    let accepted = sync.ConcurrentMap<String, String>.new()
    _ = accepted.set("k1", "v1")
    if let v = accepted.get("k1") {
        assert(v == "v1")
    } else {
        assert(false)
    }

    let s = ConcurrentSet<String>.from(["a", "b"])
    assert(s.contains("a"))
    assert(s.contains("b"))

    let b = Box<Int>(value: 7)
    assert(b.value == 7)

    // Ensure `<` in `a.b < c.d` still parses as binary comparison!
    let p = Pair(a: 1, b: 2)
    let q = Pair(a: 3, b: 4)
    assert(p.b < q.a)
    assert(!(q.b < p.a))

    print("ok-generics")
}
"#;
    let lines = run_finch("ergo_generics", src);
    assert_eq!(lines, vec!["ok-generics"]);

    // Reject wrong arity and unsatisfied Send/Hashable bound.
    let err_arity = check_finch_fails(
        "ergo_generics_arity",
        r#"
import sync
func main() {
    let bad = sync.ConcurrentSet<String, Int>.new()
    _ = bad
}
"#,
    );
    assert!(
        err_arity.contains("E0367") || err_arity.contains("generic argument"),
        "unexpected arity diagnostic:\n{err_arity}"
    );

    let err_bound = check_finch_fails(
        "ergo_generics_bound",
        r#"
import sync
class LocalOnly {
    var x: Int
}
func main() {
    let bad = sync.ConcurrentSet<LocalOnly>.new()
    _ = bad
}
"#,
    );
    assert!(
        err_bound.contains("E0368") || err_bound.contains("bound"),
        "unexpected bound diagnostic:\n{err_bound}"
    );
}

#[test]
fn synthesized_json_encode_decode_array_map_float() {
    let src = r#"
import json

struct ArchivedEntry: Encode, Decode {
    pub let url: String
    pub let status: Int
    pub let ratio: Float64
}

struct ArchiveManifest: Encode, Decode {
    pub let entries: [ArchivedEntry]
    pub let labels: [String: String]
    pub let matrix: [[Int]]
    pub let score: Float64
}

func run() -> Result<Int, JsonError> {
    let e1 = ArchivedEntry(url: "https://a.test", status: 200, ratio: 0.75)
    let e2 = ArchivedEntry(url: "https://b.test", status: 404, ratio: 0.0)
    let manifest = ArchiveManifest(
        entries: [e1, e2],
        labels: ["env": "prod", "region": "us"],
        matrix: [[1, 2], [3]],
        score: 9.5
    )
    let encoded = json.encode(manifest)?
    let decoded: ArchiveManifest = json.decode(encoded)?
    assert(decoded.entries.count == 2)
    assert(decoded.entries[0].url == "https://a.test")
    assert(decoded.entries[0].status == 200)
    assert(decoded.entries[0].ratio == 0.75)
    assert(decoded.entries[1].url == "https://b.test")
    assert(decoded.entries[1].status == 404)
    assert(decoded.entries[1].ratio == 0.0)
    assert(decoded.score == 9.5)
    assert(decoded.matrix.count == 2)
    assert(decoded.matrix[0][0] == 1)
    assert(decoded.matrix[0][1] == 2)
    assert(decoded.matrix[1][0] == 3)
    if let env = decoded.labels["env"] {
        assert(env == "prod")
    } else {
        assert(false)
    }
    if let reg = decoded.labels["region"] {
        assert(reg == "us")
    } else {
        assert(false)
    }
    return .ok(decoded.entries.count)
}

func main() {
    match run() {
        case .ok(n) => print(n)
        case .err(_) => assert(false)
    }
}
"#;
    let lines = run_finch("ergo_codec", src);
    assert_eq!(lines, vec!["2"]);
}

#[test]
fn stream_try_map_try_par_map_and_ordered() {
    let src = r#"
import streams

func main() {
    let inputs: [Result<Int, String>] = [.ok(2), .err("bad"), .ok(5), .ok(0)]

    // 1. tryMap: .ok flows through, .err short-circuits unchanged, new .err emitted.
    let s1 = inputs.stream().tryMap { n -> Result<Int, String> in
        if n == 0 {
            return .err("zero")
        }
        return .ok(n * 10)
    }
    let out1 = s1.toArray()
    assert(out1.count == 4)
    match out1[0] {
        case .ok(v) => assert(v == 20)
        case .err(_) => assert(false)
    }
    match out1[1] {
        case .err(e) => assert(e == "bad")
        case .ok(_) => assert(false)
    }
    match out1[2] {
        case .ok(v) => assert(v == 50)
        case .err(_) => assert(false)
    }
    match out1[3] {
        case .err(e) => assert(e == "zero")
        case .ok(_) => assert(false)
    }

    // 2. tryParMapOrdered: preserves order across .ok and .err.
    let s2 = inputs.stream().tryParMapOrdered(limit: 4) { n -> Result<Int, String> in
        return .ok(n + 1)
    }
    let out2 = s2.toArray()
    assert(out2.count == 4)
    match out2[0] {
        case .ok(v) => assert(v == 3)
        case .err(_) => assert(false)
    }
    match out2[1] {
        case .err(e) => assert(e == "bad")
        case .ok(_) => assert(false)
    }
    match out2[2] {
        case .ok(v) => assert(v == 6)
        case .err(_) => assert(false)
    }
    match out2[3] {
        case .ok(v) => assert(v == 1)
        case .err(_) => assert(false)
    }

    // 3. tryParMap: concurrent, unordered.
    let s3 = inputs.stream().tryParMap(limit: 2, maxInFlight: 8) { n -> Result<Int, String> in
        return .ok(n * 2)
    }
    var okSum = 0
    var errCount = 0
    for item in s3 {
        match item {
            case .ok(v) => {
                okSum = okSum + v
            }
            case .err(e) => {
                assert(e == "bad")
                errCount = errCount + 1
            }
        }
    }
    assert(okSum == 14)
    assert(errCount == 1)

    print("ok-trymap")
}
"#;
    let lines = run_finch("ergo_try_map", src);
    assert_eq!(lines, vec!["ok-trymap"]);

    // Reject tryMap on non-Result stream.
    let err_non_res = check_finch_fails(
        "ergo_try_map_non_res",
        r#"
import streams
func main() {
    let s = [1, 2, 3].stream().tryMap { x -> Result<Int, String> in .ok(x) }
    _ = s
}
"#,
    );
    assert!(
        err_non_res.contains("Stream<Result<T, E>>") || err_non_res.contains("E0371"),
        "unexpected non-Result diagnostic:\n{err_non_res}"
    );
}

#[test]
fn for_loop_string_interpolation_with_display_field_no_mir009() {
    let src = r#"
enum AttrValue {
    case text(String)
    case num(Int)
}

impl Display for AttrValue {
    func description() -> String {
        match self {
            case .text(s) => s
            case .num(n) => "\(n)"
        }
    }
}

struct Attr {
    let key: String
    let value: AttrValue
}

struct Record {
    let attrs: [Attr]
}

func formatRecord(_ record: Record) -> String {
    var out = "rec"
    for a in record.attrs {
        out = out + " \(a.key)=\(a.value)"
    }
    return out
}

func main() {
    let r = Record(attrs: [
        Attr(key: "host", value: .text("localhost")),
        Attr(key: "port", value: .num(8080))
    ])
    print(formatRecord(r))
}
"#;
    let lines = run_finch("ergo_for_interp", src);
    assert_eq!(lines, vec!["rec host=localhost port=8080"]);
}
