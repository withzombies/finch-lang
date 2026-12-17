#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};

use finch_diagnostics::render_plain;
use finch_sema::{DefId, SemaConfig, SemaOutput, WellKnown, check_directory, check_source};

fn assert_ok(src: &str) -> SemaOutput {
    let out = check_source("test.finch", src);
    if !out.is_ok() {
        let mut msg = String::from("expected zero diagnostics, got:\n");
        for d in out.diagnostics.diagnostics() {
            msg.push_str(&render_plain(&out.source_map, d));
            msg.push('\n');
        }
        panic!("{msg}");
    }
    out
}

fn assert_reject(src: &str, needle: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection containing `{needle}`, but source passed cleanly:\n{src}"
    );
    let rendered: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains(needle),
        "expected diagnostic containing `{needle}`, got:\n{rendered}"
    );
}

fn collect_finch_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_finch_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("finch") {
            out.push(path);
        }
    }
}

fn workspace_stdlib_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("stdlib")
}

#[test]
fn stdlib_all_finch_files_typecheck_cleanly() {
    let stdlib_root = workspace_stdlib_dir();
    assert!(
        stdlib_root.is_dir(),
        "expected stdlib directory at {}",
        stdlib_root.display()
    );

    let mut files = Vec::new();
    collect_finch_files(&stdlib_root, &mut files);
    assert!(
        files.len() >= 10,
        "expected at least 10 stdlib .finch files, found {}",
        files.len()
    );

    // 1. Check each individual `.finch` file standalone
    for file in &files {
        let src = fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
        let rel = file
            .strip_prefix(stdlib_root.parent().unwrap_or(&stdlib_root))
            .unwrap_or(file);
        let out = check_source(rel.display().to_string(), src);
        if !out.is_ok() {
            let mut msg = format!(
                "stdlib file `{}` failed semantic checking:\n",
                rel.display()
            );
            for d in out.diagnostics.diagnostics() {
                msg.push_str(&render_plain(&out.source_map, d));
                msg.push('\n');
            }
            panic!("{msg}");
        }
    }

    // 2. Check each stdlib module directory via directory-as-module loader
    for subdir in ["core", "tasks", "sync", "streams", "io", "codec"] {
        let dir = stdlib_root.join(subdir);
        assert!(dir.is_dir(), "missing stdlib/{subdir} directory");
        let out = check_directory(&dir, format!("std_{subdir}"), SemaConfig::default())
            .unwrap_or_else(|e| panic!("failed to load stdlib/{subdir}: {e}"));
        if !out.is_ok() {
            let mut msg = format!("stdlib directory `stdlib/{subdir}` failed semantic checking:\n");
            for d in out.diagnostics.diagnostics() {
                msg.push_str(&render_plain(&out.source_map, d));
                msg.push('\n');
            }
            panic!("{msg}");
        }
    }
}

#[test]
fn well_known_abi_discriminants_preserved_and_new_ids_above_200() {
    // Verify existing discriminants 1..=192 remain unchanged for parallel ABI stability with `mir-lower`.
    let existing: &[(u32, WellKnown)] = &[
        (1, WellKnown::Print),
        (2, WellKnown::Assert),
        (3, WellKnown::Precondition),
        (4, WellKnown::Scoped),
        (5, WellKnown::ScopedAcquire),
        (6, WellKnown::WithScope),
        (10, WellKnown::Send),
        (11, WellKnown::Drop),
        (12, WellKnown::Cursor),
        (13, WellKnown::Iterable),
        (14, WellKnown::Encode),
        (15, WellKnown::Encoder),
        (16, WellKnown::Decode),
        (17, WellKnown::Decoder),
        (18, WellKnown::RecordDecoder),
        (19, WellKnown::Debug),
        (20, WellKnown::Display),
        (21, WellKnown::Equatable),
        (22, WellKnown::Hashable),
        (23, WellKnown::Comparable),
        (30, WellKnown::Optional),
        (31, WellKnown::Result),
        (32, WellKnown::Never),
        (33, WellKnown::Field),
        (40, WellKnown::EncodeError),
        (41, WellKnown::DecodeError),
        (59, WellKnown::Cancellation),
        (60, WellKnown::TimeoutError),
        (61, WellKnown::CancellationError),
        (62, WellKnown::Socket),
        (63, WellKnown::File),
        (64, WellKnown::Reader),
        (65, WellKnown::IOError),
        (66, WellKnown::JsonError),
        (80, WellKnown::TasksWithTimeout),
        (81, WellKnown::TasksWithCancellation),
        (85, WellKnown::SyncWithLocks2),
        (93, WellKnown::SyncWithLocks10),
        (94, WellKnown::StreamsMerge),
        (95, WellKnown::StreamsChain),
        (96, WellKnown::StreamsZip),
        (188, WellKnown::EncoderBeginRecordMethod),
        (189, WellKnown::EncoderFieldMethod),
        (190, WellKnown::EncoderEndRecordMethod),
        (191, WellKnown::EncoderBeginEnumMethod),
        (192, WellKnown::EncoderEndEnumMethod),
    ];
    for &(raw, wk) in existing {
        assert_eq!(wk as u32, raw);
        assert_eq!(WellKnown::from_def_id(DefId(raw)), Some(wk));
    }

    // Verify new Wave 2B variants are strictly >= 200 and < FIRST_USER_DEF.
    let added: &[WellKnown] = &[
        WellKnown::MapAlias,
        WellKnown::DefaultTrait,
        WellKnown::DefaultValueMethod,
        WellKnown::Listener,
        WellKnown::Stream,
        WellKnown::SetCtor,
        WellKnown::SetFromMethod,
        WellKnown::EncoderIntegerMethod,
        WellKnown::EncoderStringMethod,
        WellKnown::EncoderBooleanMethod,
        WellKnown::EncoderNullMethod,
        WellKnown::DecoderRecordMethod,
        WellKnown::DecoderIntegerMethod,
        WellKnown::DecoderStringMethod,
        WellKnown::DecoderBooleanMethod,
        WellKnown::DecoderOptionalMethod,
        WellKnown::RecordDecoderFieldMethod,
        WellKnown::RecordDecoderRequiredMethod,
        WellKnown::ListenerBindMethod,
        WellKnown::ListenerAcceptMethod,
        WellKnown::ListenerLocalPortMethod,
        WellKnown::ListenerConnectionsMethod,
        WellKnown::ListenerCloseMethod,
        WellKnown::StreamsMergeCollection,
    ];
    for &wk in added {
        let raw = wk as u32;
        assert!(
            (200..WellKnown::FIRST_USER_DEF).contains(&raw),
            "new WellKnown::{wk:?} has out-of-range discriminant {raw}"
        );
        assert_eq!(WellKnown::from_def_id(DefId(raw)), Some(wk));
    }
}

#[test]
fn book_exact_error_enum_variants_and_rejections() {
    // CancellationError<E>: `.cancelled`, `.operation(E)` (`guide/src/stdlib/tasks.md` line 149)
    assert_ok(
        r#"
import tasks
enum MyErr { case boom }
func run() -> Result<Int, CancellationError<MyErr>> {
    let stop = tasks.Cancellation()
    let r = tasks.withCancellation(stop) {
        let v: Result<Int, MyErr> = .err(.boom)
        return v
    }
    return match r {
        case let .ok(n) => .ok(n)
        case .err(.cancelled) => .err(.cancelled)
        case let .err(.operation(e)) => .err(.operation(e))
    }
}
"#,
    );

    // Reject obsolete `.failed` on CancellationError and TimeoutError
    assert_reject(
        r#"
enum MyErr { case boom }
func bad() -> CancellationError<MyErr> {
    .failed(.boom)
}
"#,
        "has no case `.failed`",
    );
    assert_reject(
        r#"
enum MyErr { case boom }
func bad() -> TimeoutError<MyErr> {
    .failed(.boom)
}
"#,
        "has no case `.failed`",
    );

    // Reject bare integer body in `tasks.withCancellation` and `stop.reset()` (`guide/src/stdlib/tasks.md`)
    assert_reject(
        r#"
import tasks
func bad() {
    let stop = tasks.Cancellation()
    let _ = tasks.withCancellation(stop) { 42 }
}
"#,
        "cannot infer generic type parameter",
    );
    assert_reject(
        r#"
import tasks
func bad() {
    let stop = tasks.Cancellation()
    stop.reset()
}
"#,
        "has no method `reset()`",
    );

    // Reject obsolete `.missingField` on DecodeError (`guide/src/stdlib/codecs.md#decoder-and-recorddecoder` uses `.missingKey`)
    assert_reject(
        r#"
func bad() -> DecodeError {
    .missingField("name")
}
"#,
        "has no case `.missingField`",
    );
}

#[test]
fn map_alias_default_trait_and_listener_rules() {
    // Map<K, V>, Dictionary<K, V>, and [K: V] are fully interchangeable
    assert_ok(
        r#"
func takeDict(_ d: Dictionary<String, Int>) -> Int {
    d.get("k", default: 0)
}
func takeMap(_ m: Map<String, Int>) -> Int {
    takeDict(m)
}
func main() {
    let a: [String: Int] = ["k": 42]
    let b: Map<String, Int> = a
    let _ = takeMap(b)
}
"#,
    );

    // Reject non-Default custom struct passed to `<T: Default>`
    assert_reject(
        r#"
struct NoDefault { let x: Int }
func makeDefault<T: Default>() -> T { T.defaultValue() }
func bad() -> NoDefault { makeDefault() }
"#,
        "does not satisfy required bound `Default`",
    );

    // Listener is Send across tasks, close() is exit-safe, accept() is rejected in onExit
    assert_ok(
        r#"
import io
func serve(_ listener: Listener) {
    withScope { scope in
        scope.spawn {
            let _ = listener.localPort()
        }
    }
}
"#,
    );
    assert_reject(
        r#"
import io
func bad(_ listener: Listener) {
    scoped {
        let _ = 1
    } onExit: {
        let _ = listener.accept()
    }
}
"#,
        "onExit",
    );
}

#[test]
fn streams_and_sync_with_locks_boundaries() {
    // Reject `streams.merge(names, scores)` and `streams.chain(names, scores)` (`guide/src/stdlib/streams.md#streamsmerge-2-way--collection-fan-in`)
    assert_reject(
        r#"
import streams
func bad() {
    let names = ["Ada", "Lin"]
    let scores = [10, 20, 30]
    let _ = streams.merge(names, scores)
}
"#,
        "equality constraint not satisfied",
    );
    assert_reject(
        r#"
import streams
func bad() {
    let names = ["Ada", "Lin"]
    let scores = [10, 20, 30]
    let _ = streams.chain(names, scores)
}
"#,
        "equality constraint not satisfied",
    );

    // Reject `streams.merge` over non-Send class items
    assert_reject(
        r#"
import streams
class LocalItem { var n: Int }
func bad(_ a: [LocalItem], _ b: [LocalItem]) {
    let _ = streams.merge(a, b)
}
"#,
        "does not satisfy required bound `Send`",
    );

    // Reject 1 mutex or 11 mutexes in `sync.withLocks` (`guide/src/stdlib/sync.md` lines 156 & 182)
    assert_reject(
        r#"
import sync
func bad(_ a: Mutex<Int>) -> Int {
    sync.withLocks(a) { x in (x, x) }
}
"#,
        "withLocks",
    );
    assert_reject(
        r#"
import sync
func bad(_ m: Mutex<Int>) -> Int {
    sync.withLocks(m, m, m, m, m, m, m, m, m, m, m) {
        a, b, c, d, e, f, g, h, i, j, k in
        ((a, b, c, d, e, f, g, h, i, j, k), a)
    }
}
"#,
        "withLocks",
    );
}

#[test]
fn codec_encoder_decoder_record_decoder_contracts() {
    // Minimal `Tiny` encoder implementing beginRecord, field, endRecord, integer (defaulting string/boolean/null)
    assert_ok(
        r#"
class MiniWriter { var out: String }
impl Encoder for MiniWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> {
        value.encode(to: self)
    }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
}
struct Port { let raw: Int }
impl Encode for Port {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        self.raw.encode(to: encoder)
    }
}
impl Decode for Port {
    static func decode<D: Decoder>(from decoder: D) -> Result<Port, DecodeError> {
        let n = decoder.integer()?
        if n < 1 { return .err(.invalidValue("Port")) }
        return .ok(Port(raw: n))
    }
}
"#,
    );

    // Reject `Encoder` impl missing required `integer(_:)`
    assert_reject(
        r#"
class BadWriter {}
impl Encoder for BadWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
}
"#,
        "missing required method `integer(_:)`",
    );

    // Reject `Decode` impl with non-static `decode`
    assert_reject(
        r#"
struct BadPort { let raw: Int }
impl Decode for BadPort {
    func decode<D: Decoder>(from decoder: D) -> Result<BadPort, DecodeError> {
        let n = decoder.integer()?
        return .ok(BadPort(raw: n))
    }
}
"#,
        "is `static`, but implementation omits `static`",
    );

    // Reject `Decoder` impl missing required `optional()`
    assert_reject(
        r#"
class Rec {}
impl RecordDecoder for Rec {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> { .ok(.missing) }
}
class BadDec {}
impl Decoder for BadDec {
    func record(_ name: String) -> Result<Rec, DecodeError> { .ok(Rec()) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
}
"#,
        "missing required method `optional()`",
    );
}

#[test]
fn collection_and_string_label_boundaries() {
    // Distinct labels coexist without type-based overloading
    assert_ok(
        r#"
func check(_ xs: [Int], _ m: Map<String, Int>) {
    let _ = xs.contains(1)
    let _ = xs.contains(where: { x in x > 0 })
    let _ = xs.sorted()
    let _ = xs.sorted(by: { a, b in a < b })
    let _ = xs.appending(1)
    let _ = xs.appending(contentsOf: [2, 3])
    let _ = xs.first
    let _ = xs.first(where: { x in x > 0 })
    let _ = m.get("a", default: 0)
    let s = Set.from([1, 2, 3])
    let _ = s.isSubset(of: s)
    let _ = s.isSuperset(of: s)
    let _ = s.isDisjoint(with: s)
}
"#,
    );

    // Reject empty `Set()` without type context
    assert_reject(
        r#"
func bad() {
    let s = Set()
}
"#,
        "cannot infer element type of empty `Set()`",
    );

    // Reject `Set.from` with non-array
    assert_reject(
        r#"
func bad() {
    let _ = Set.from(42)
}
"#,
        "`Set.from(_:)` expects an array `[T]`",
    );

    // Reject wrong label on `Dictionary.get(_:default:)`
    assert_reject(
        r#"
func bad(_ m: Map<String, Int>) {
    let _ = m.get("a")
}
"#,
        "get",
    );

    // Reject integer indexing on `String`
    assert_reject(
        r#"
func bad(_ s: String) {
    let _ = s[0]
}
"#,
        "cannot index `String`",
    );
}

#[test]
fn unified_stdlib_on_demand_loading_prelude_purity_and_test_stripping() {
    // 1. Unimported program loads ZERO embedded stdlib HIR modules and keeps prelude pure.
    let plain = assert_ok(
        r#"
func abs(_ x: Int) -> Int {
    if x < 0 { 0 - x } else { x }
}

func min(_ a: Int, _ b: Int) -> Int {
    if a < b { a } else { b }
}

func main() {
    print(abs(-7) + min(3, 9))
}
"#,
    );
    assert_eq!(
        plain.package.modules.len(),
        1,
        "unimported program must not load embedded stdlib HIR modules"
    );

    // 2. Unimported stdlib qualifier and function suggestions work cleanly.
    assert_reject(
        r#"
func main() {
    let _ = math.gcd(12, 18)
}
"#,
        "add `import math`",
    );
    assert_reject(
        r#"
func main() {
    let _ = gcd(12, 18)
}
"#,
        "import math",
    );
    assert_reject(
        r#"
func main() {
    let _ = time.Duration.seconds(5)
}
"#,
        "add `import time`",
    );

    // 3. Importing all unified stdlib modules loads them on demand, strips `@Test` functions,
    //    and supports both module-qualified and unqualified access plus `Send` derivation.
    let all_imported = assert_ok(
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

func main() {
    // Qualified + unqualified `time`
    let d1: time.Duration = time.Duration.seconds(5)
    let d2: Duration = Duration.milliseconds(250)
    assert(d1.millis == 5000 && d2.millis == 250)

    // Qualified + unqualified `math`
    assert(math.gcd(12, 18) == 6)
    assert(lcm(4, 6) == 12)
    let err: math.MathError = math.MathError.divisionByZero
    let err2: MathError = MathError.overflow
    assert(err != err2)

    // Qualified + unqualified `strings`
    let n1 = strings.parseInt("42")
    let n2 = parseInt("ff", radix: 16)
    assert(n1.unwrapOr(0) == 42 && n2.unwrapOr(0) == 255)

    // Qualified + unqualified `io` (built-in + pure-Finch unified in `io`)
    let hp1 = io.HostPort.parse("127.0.0.1:8080")
    let hp2 = HostPort.parse("localhost:9000")
    let p1 = io.joinPath("/etc", "hosts")
    let p2 = normalizePath("/a/b/../c")
    assert(p1 == "/etc/hosts" && p2 == "/a/c")
    assert(hp1.unwrapOr(HostPort(host: "x", port: 1)).port == 8080)
    assert(hp2.unwrapOr(HostPort(host: "x", port: 1)).port == 9000)

    // Qualified + unqualified `collections`
    let q0: collections.Queue<Int> = collections.emptyQueue()
    let q1 = collections.queueEnqueue(q0, 10)
    let q2: Queue<Int> = queueEnqueue(q1, 20)
    assert(queuePeek(q2).unwrapOr(0) == 10)
    let e1: collections.Either<Int, String> = collections.Either<Int, String>.left(7)
    assert(collections.eitherLeft(e1).unwrapOr(0) == 7)

    // Qualified + unqualified `tasks`, `sync`, `streams`, `codec`
    let pol = tasks.RetryPolicy.fixed(attempts: 2, delayMs: 0)
    assert(pol.isValid())
    let flag = sync.OnceFlag.create()
    assert(flag.tryClaim() && !flag.tryClaim())
    let taken = streams.takeStream(streams.chain([1, 2], [3, 4]), count: 3)
    assert(taken.count == 3)
    let rt = codec.roundTripJson(d1)
    assert(rt.unwrapOr(Duration.zero()).millis == 5000)

    // Embedded stdlib types derive `Send` and transfer across `par let`
    par let a = d1.millis + 1
    par let b = pol.maxAttempts + 1
    assert(a == 5001 && b == 3)
}
"#,
    );

    // Every loaded stdlib module must have ZERO `@Test` functions.
    for (mid, hmod) in &all_imported.package.modules {
        if mid.raw() < finch_sema::ModuleId::FIRST_USER {
            let std_tests: Vec<&str> = hmod
                .functions
                .iter()
                .filter(|f| f.is_test)
                .map(|f| f.name.as_str())
                .collect();
            assert!(
                std_tests.is_empty(),
                "embedded stdlib module `{}` leaked @Test functions: {std_tests:?}",
                hmod.name
            );
        }
    }

    // 4. Private declarations inside embedded stdlib modules must remain inaccessible.
    assert_reject(
        r#"
import io
func main() {
    let _ = io.parsePortDigits("80")
}
"#,
        "is private to module `io`",
    );
    assert_reject(
        r#"
import codec
func main() {
    let _ = codec.CodecPoint(x: 1, y: 2)
}
"#,
        "is private",
    );
}

#[test]
fn wave1a_json_rename_tiny_retired_and_21_new_stdlib_modules() {
    assert_eq!(finch_sema::ModuleId::FIRST_USER, 64);

    // 1. `json` works; legacy `Json` and `Tiny` are rejected as unknown modules.
    assert_ok(
        r#"
import json

struct Item: Encode, Decode, Equatable {
    let id: Int
    let name: String
}

func main() {
    let raw = json.encode(Item(id: 1, name: "ok")).unwrapOr("{}")
    let parsed: Result<Item, JsonError> = json.decode(raw)
    let q = json.quote("hi")
    let n = json.decodeInt("42")
    let _ = (parsed, q, n)
}
"#,
    );

    assert_reject(
        r#"
import Json
func main() {}
"#,
        "unknown module `Json`",
    );

    assert_reject(
        r#"
import Tiny
func main() {}
"#,
        "unknown module `Tiny`",
    );

    // 2. All 21 new stdlib modules import cleanly with IDs < FIRST_USER. Wave 1 and
    //    Wave 2 modules expose real APIs; any remaining slots are still placeholders.
    let all_new_imports = r#"
import toml
import asn1
import encoding
import bytes
import mem
import iter
import bignum
import datetime
import log
import trace
import fs
import tempfile
import watch
import hash
import crypto
import compress
import regex
import sqlite
import http
import redis
import postgres
import sql
import mysql
import tls
import process

func main() {
    let _ = (
        toml.parse("a = 1"),
        asn1.ObjectIdentifier.parse("1.3.101.112"),
        encoding.encodeHex([1, 2]),
        bytes.calcSize(">H"),
        mem.constantTimeEq([1], [1]),
        iter.chunked([1, 2, 3], size: 2),
        bignum.BigInt.parse("-12345678901234567890"),
        datetime.CivilDate.of(year: 2026, month: 12, day: 17),
        log.Level.parse("info"),
        trace.SpanId.parseHex("00f067aa0ba902b7"),
        fs.globMatch(pattern: "src/**/*.finch", path: "src/a/b.finch"),
        tempfile.TempDir.create(prefix: "probe-"),
        watch.MockWatcher.empty(),
        hash.sha256([1, 2, 3]),
        crypto.randomBytes(16),
        compress.gzip([1, 2, 3]),
        regex.Regex.compile("a+b"),
        sqlite.SqliteDb.openInMemory(),
        http.Url.parse("https://example.com/v1"),
        redis.encodeCommand(["PING"]),
        postgres.PostgresConfig.connect(host: "127.0.0.1", port: 5432, user: "app", password: "pw", database: "app"),
        sql.rewritePlaceholders("SELECT $1", to: .sqlite),
        mysql.MySqlConfig.connect(host: "127.0.0.1", port: 3306, user: "app", password: "pw", database: "app"),
        tls.TlsClientConfig.defaultWebpki(),
        process.platform(),
    )
}
"#;
    let res = assert_ok(all_new_imports);
    for (name, mid) in finch_sema::module_loader::STDLIB_MODULES {
        assert!(
            mid.raw() > 0 && mid.raw() < finch_sema::ModuleId::FIRST_USER,
            "stdlib module `{name}` id {} must be in 1..FIRST_USER",
            mid.raw()
        );
        assert_eq!(
            finch_sema::module_loader::stdlib_module_id(name),
            Some(*mid)
        );
    }
    assert!(
        res.package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_POSTGRES)
    );

    // 3. On-demand transitive stdlib loading: importing ONLY `sync` transitively loads `tasks`
    //    because `stdlib/sync/sync.finch` imports `tasks`, ordering `tasks` before `sync`.
    let transitive_src = r#"
import sync

func main() {
    let q = sync.makeBoundedQueue<Int>(capacity: 4)
    let _ = q
}
"#;
    let transitive = assert_ok(transitive_src);
    assert!(
        transitive
            .package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_SYNC),
        "expected STD_SYNC to be loaded"
    );
    assert!(
        transitive
            .package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_TASKS),
        "expected STD_TASKS to be transitively loaded by STD_SYNC"
    );
    let mut load_bag = finch_diagnostics::DiagnosticBag::new();
    let loaded = finch_sema::module_loader::load_package(
        &finch_sema::module_loader::PackageInput::single_file("transitive.finch", transitive_src),
        finch_syntax::TargetEnv {
            os: "macOS",
            arch: "arm64",
        },
        &mut load_bag,
    );
    assert!(!load_bag.has_errors());
    let tasks_pos = loaded
        .topo_order
        .iter()
        .position(|&m| m == finch_sema::ModuleId::STD_TASKS)
        .expect("STD_TASKS in topo_order");
    let sync_pos = loaded
        .topo_order
        .iter()
        .position(|&m| m == finch_sema::ModuleId::STD_SYNC)
        .expect("STD_SYNC in topo_order");
    assert!(
        tasks_pos < sync_pos,
        "STD_TASKS must precede STD_SYNC in topological order"
    );

    // 4. Module-private `__rt_*` runtime intrinsics are NEVER accessible from user modules.
    assert_reject(
        r#"
import crypto

func main() {
    let _ = crypto.__rt_random_bytes(16)
}
"#,
        "is private to module `crypto`",
    );
    assert_reject(
        r#"
import sqlite

func main() {
    let _ = sqlite.__rt_sqlite_open(":memory:", 2)
}
"#,
        "is private to module `sqlite`",
    );
}

#[test]
fn wave1a_standalone_stdlib_files_seed_private_rt_batt_intrinsics() {
    let cases: &[(&str, &str)] = &[
        (
            "stdlib/crypto/crypto.finch",
            r#"
pub func probe(_ b: [UInt8], _ s: String) -> Int {
    let r1: [UInt8] = __rt_random_bytes(32)
    let r2: [UInt8] = __rt_hash_hmac(0, b, b)
    let r3: [UInt8] = __rt_hkdf_sha256(b, b, b, 32)
    let r4: [UInt8] = __rt_aead_seal(0, b, b, b, b)
    let r5: [UInt8] = __rt_aead_open(0, b, b, b, r4)
    let r6: [UInt8] = __rt_ed25519_pubkey(b)
    let r7: [UInt8] = __rt_ed25519_sign(b, b)
    let v1: Int = __rt_ed25519_verify(r6, b, r7)
    let r8: [UInt8] = __rt_x25519_pubkey(b)
    let r9: [UInt8] = __rt_x25519_dh(b, r8)
    let r10: [UInt8] = __rt_argon2id_hash(b, b, 65536, 3, 1)
    let v2: Int = __rt_argon2id_verify(b, s)
    let _ = (r1, r2, r3, r5, r9, r10)
    return v1 + v2
}
"#,
        ),
        (
            "stdlib/hash/hash.finch",
            r#"
pub func probe(_ b: [UInt8]) -> [UInt8] {
    let d: [UInt8] = __rt_hash_digest(0, b)
    return __rt_hash_hmac(0, d, b)
}
"#,
        ),
        (
            "stdlib/compress/compress.finch",
            r#"
pub func probe(_ b: [UInt8]) -> [UInt8] {
    let c: [UInt8] = __rt_compress(0, 6, b)
    return __rt_decompress(0, 1024, c)
}
"#,
        ),
        (
            "stdlib/regex/regex.finch",
            r#"
pub func probe(_ pat: String, _ text: String) -> Int {
    let v: [UInt8] = __rt_regex_validate(pat, 0)
    let m: Int = __rt_regex_is_match(pat, 0, text)
    let fa: [UInt8] = __rt_regex_find_all(pat, 0, text, 10)
    let cap: [UInt8] = __rt_regex_captures(pat, 0, text)
    let rep: [UInt8] = __rt_regex_replace(pat, 0, text, "X", 0)
    let sp: [UInt8] = __rt_regex_split(pat, 0, text, 0)
    let _ = (v, fa, cap, rep, sp)
    return m
}
"#,
        ),
        (
            "stdlib/fs/fs.finch",
            r#"
pub func probe(_ p: String, _ b: [UInt8]) -> [UInt8] {
    return __rt_fs_op(1, p, "", b, 0)
}
"#,
        ),
        (
            "stdlib/tempfile/tempfile.finch",
            r#"
pub func probe(_ dir: String, _ b: [UInt8]) -> [UInt8] {
    return __rt_fs_op(14, dir, "tmp-", b, 0)
}
"#,
        ),
        (
            "stdlib/watch/watch.finch",
            r#"
pub func probe(_ w: [UInt8]) -> [UInt8] {
    return __rt_watch_poll(w, 100)
}
"#,
        ),
        (
            "stdlib/datetime/datetime.finch",
            r#"
pub func probe(_ tz: String) -> [UInt8] {
    let now: [UInt8] = __rt_datetime_now_utc()
    let _ = now
    return __rt_datetime_tz_info(1, tz)
}
"#,
        ),
        (
            "stdlib/sqlite/sqlite.finch",
            r#"
pub func probe(_ path: String, _ params: [UInt8]) -> [UInt8] {
    let opened: [UInt8] = __rt_sqlite_open(path, 2)
    let rows: [UInt8] = __rt_sqlite_query(1, "SELECT 1", params)
    let closed: [UInt8] = __rt_sqlite_close(1)
    let _ = (opened, closed)
    return rows
}
"#,
        ),
        (
            "stdlib/http/http.finch",
            r#"
pub func probe(_ url: String, _ wire: [UInt8]) -> [UInt8] {
    return __rt_http_exchange("GET", url, wire)
}
"#,
        ),
        (
            "stdlib/core/math.finch",
            r#"
pub func probe(_ x: Float64, _ y: Float64) -> Float64 {
    let a: Float64 = __rt_math_unary(0, x)
    return __rt_math_binary(0, a, y)
}
"#,
        ),
        (
            "stdlib/bignum/bignum.finch",
            r#"
pub func probe(_ a: [UInt8], _ s: String) -> [UInt8] {
    let parsed: [UInt8] = __rt_bignum_str_op(1, s, [], 10)
    return __rt_bignum_op(1, a, parsed, [], 0)
}
"#,
        ),
        (
            "stdlib/mem/mem.finch",
            r#"
pub func probe(_ a: [UInt8], _ b: [UInt8]) -> Int {
    let eq: Int = __rt_mem_ct_eq(a, b)
    let w: Int = __rt_mem_wipe_handle(a)
    return eq + w
}
"#,
        ),
        (
            "stdlib/tls/tls.finch",
            r#"
pub func probe(_ sni: String, _ cfg: [UInt8], _ pem: String) -> [UInt8] {
    let c: [UInt8] = __rt_tls_client_new(sni, cfg)
    let s: [UInt8] = __rt_tls_server_new(pem, pem, cfg)
    let ioRes: [UInt8] = __rt_tls_io(1, 4, [])
    let freed: [UInt8] = __rt_tls_free(1)
    let cert: [UInt8] = __rt_tls_self_signed_cert("localhost")
    let _ = (c, s, ioRes, freed)
    return cert
}
"#,
        ),
        (
            "stdlib/process/process.finch",
            r#"
pub func probe(_ spec: [UInt8], _ data: [UInt8], _ key: String) -> [UInt8] {
    let r: [UInt8] = __rt_process_run(spec)
    let s: [UInt8] = __rt_process_spawn(spec)
    let ioRes: [UInt8] = __rt_process_child_io(1, 10, data, 0)
    let envRes: [UInt8] = __rt_process_env_op(0, key)
    let _ = (r, s, ioRes)
    return envRes
}
"#,
        ),
    ];

    for &(file_name, src) in cases {
        let res = check_source(file_name, src);
        assert!(
            res.is_ok(),
            "expected 0 errors checking standalone `{file_name}`, got:\n{}",
            res.diagnostics
                .diagnostics()
                .iter()
                .map(|d| render_plain(&res.source_map, d))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[test]
fn wave2a_float64_methods_io_write_bytes_and_new_stdlib_slots() {
    let src = r#"
import io
import sql
import mysql
import tls

func probeFloat(_ x: Float64) -> Bool {
    let bits: UInt64 = x.toBits()
    let back: Float64 = Float64.fromBits(bits)
    let _ = (
        sql.rewritePlaceholders("SELECT $1", to: .mysql),
        mysql.MySqlConfig.connect(host: "127.0.0.1", port: 3306, user: "app", password: "pw", database: "app"),
        tls.TlsClientConfig.defaultWebpki(),
    )
    return back.isFinite && back.isFinite() && !back.isNaN && !back.isNaN() &&
        !back.isInfinite && !back.isInfinite() && !back.isSignNegative && !back.isSignNegative()
}

func probeWriteBytes(_ sock: io.Socket, _ file: io.File, _ raw: [UInt8]) -> Result<Void, IOError> {
    sock.writeBytes(raw)?
    file.writeBytes(raw)?
    return .ok(())
}
"#;
    let res = assert_ok(src);
    assert!(
        res.package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_SQL)
    );
    assert!(
        res.package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_MYSQL)
    );
    assert!(
        res.package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_TLS)
    );
}
