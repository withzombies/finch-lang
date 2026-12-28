#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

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

/// Private functions cannot cross modules, so io and tls each have this one.
#[test]
fn io_and_tls_delay_a_cancellation_in_the_same_way() {
    let mut texts = Vec::new();
    let mut files = Vec::new();
    collect_finch_files(&workspace_stdlib_dir(), &mut files);
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let calls = text.matches("rt_keep_").count();
        if calls == 0 {
            continue;
        }
        assert_eq!(calls, 2, "{} calls the entries elsewhere", file.display());
        let from = text.find("// Take bytes out of a link").unwrap();
        let end = from + text[from..].find("\n}\n").unwrap();
        texts.push(text[from..end].to_owned());
    }
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0], texts[1]);
}

#[test]
fn every_stdlib_source_has_one_owner_and_matches_the_embedded_text() {
    use finch_sema::module_loader::{
        STDLIB_MODULES, embedded_stdlib_sources, stdlib_module_id, toolchain_manifest_member,
    };
    use std::collections::BTreeSet;

    let stdlib = workspace_stdlib_dir().canonicalize().unwrap();
    let mut files = Vec::new();
    collect_finch_files(&stdlib, &mut files);
    let mut unregistered: BTreeSet<_> = files.into_iter().collect();
    for &(name, owner) in STDLIB_MODULES {
        assert_eq!(stdlib_module_id(name), Some(owner));
        let (module, sources) =
            embedded_stdlib_sources(owner).unwrap_or_else(|| panic!("{name} has no Finch sources"));
        assert_eq!(module, name);
        for &(relative, embedded) in sources {
            let path = stdlib.parent().unwrap().join(relative);
            assert!(
                unregistered.remove(&path),
                "missing or duplicate source {relative}"
            );
            assert_eq!(toolchain_manifest_member(&path), Some((owner, embedded)));
            assert_eq!(fs::read_to_string(path).unwrap(), embedded, "{relative}");
        }
    }
    assert!(
        unregistered.is_empty(),
        "unregistered sources {unregistered:?}"
    );
}

#[test]
fn checking_one_topic_includes_its_module_but_not_unrelated_neighbors() {
    use finch_sema::module_loader::{embedded_stdlib_sources, toolchain_manifest_member};
    let root = workspace_stdlib_dir().canonicalize().unwrap();
    for topic in [
        "http/routing.finch",
        "core/modulus.finch",
        "io/transport_tests.finch",
    ] {
        let path = root.join(topic);
        let (owner, _) = toolchain_manifest_member(&path).unwrap();
        let (_, expected) = embedded_stdlib_sources(owner).unwrap();
        let out = check_source(
            path.display().to_string(),
            fs::read_to_string(&path).unwrap(),
        );
        assert!(out.is_ok(), "{topic}: {:?}", out.diagnostics.diagnostics());
        let actual = out
            .source_map
            .files()
            .iter()
            .filter(|f| Path::new(f.name()).starts_with(&root))
            .map(|f| Path::new(f.name()))
            .collect::<Vec<_>>();
        assert_eq!(actual.len(), expected.len(), "{topic}: {actual:?}");
        for &(sibling, _) in expected {
            assert!(
                actual.iter().any(|p| p.ends_with(sibling)),
                "missing {sibling}"
            );
        }
    }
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

    // 1. Check each individual `.finch` file standalone. Each check takes one core.
    let next = AtomicUsize::new(0);
    let check_files = || {
        while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            let src = fs::read_to_string(file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
            let rel = file
                .strip_prefix(stdlib_root.parent().unwrap_or(&stdlib_root))
                .unwrap_or(file);
            let out = check_source(file.display().to_string(), src);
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
    };
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(check_files);
        }
    });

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
        (520, WellKnown::Additive),
        (530, WellKnown::Addable),
        (523, WellKnown::Divisible),
        (529, WellKnown::RemainderRemainderMethod),
        (534, WellKnown::ArraySumMethod),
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
        (538, WellKnown::ListDecoder),
        (545, WellKnown::DecodeErrorPlaced),
    ];
    for &(raw, wk) in existing {
        assert_eq!(wk as u32, raw);
        assert_eq!(WellKnown::from_def_id(DefId(raw)), Some(wk));
    }

    // Verify new Wave 2B variants are strictly >= 200 and < FIRST_USER_DEF.
    let added: &[WellKnown] = &[
        WellKnown::MapAlias,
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
        WellKnown::EncoderFloatMethod,
        WellKnown::DecoderFloatMethod,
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

    // Reject a struct without the bound of a generic function that has no arguments
    assert_reject(
        r#"
trait Blank { static func blank() -> Self }
struct NotBlank { let x: Int }
func makeBlank<T: Blank>() -> T { T.blank() }
func bad() -> NotBlank { makeBlank() }
"#,
        "does not satisfy required bound `Blank`",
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
    // A format says itself what it does with every kind of value.
    assert_ok(
        r#"
class MiniWriter { var out: String }
impl Encoder for MiniWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> {
        value.encode(to: self)
    }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func beginList(count: Int) -> Result<Void, EncodeError> { .ok(()) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func float(_ value: Float64) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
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

    // Every kind of value that is left out is an error of its own.
    for (omitted, requirement) in [
        ("integer(_ value: Int)", "integer(_:)"),
        ("string(_ value: String)", "string(_:)"),
        ("boolean(_ value: Bool)", "boolean(_:)"),
        ("float(_ value: Float64)", "float(_:)"),
        ("null()", "null()"),
    ] {
        let writer = r"
class BadWriter {}
impl Encoder for BadWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func beginList(count: Int) -> Result<Void, EncodeError> { .ok(()) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func float(_ value: Float64) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
}
";
        let line = format!("    func {omitted} -> Result<Void, EncodeError> {{ .ok(()) }}\n");
        assert!(writer.contains(&line));
        assert_reject(
            &writer.replace(&line, ""),
            &format!("missing required method `{requirement}`"),
        );
    }
    for (kind, ok) in [("boolean", "Bool"), ("float", "Float64")] {
        let reader = r#"
class BadDec {}
impl Decoder for BadDec {
    func record(_ name: String) -> Result<Never, DecodeError> { .err(.invalidValue(name)) }
    func list() -> Result<Never, DecodeError> { .err(.invalidValue("Array")) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func boolean() -> Result<Bool, DecodeError> { .ok(false) }
    func float() -> Result<Float64, DecodeError> { .ok(0.0) }
    func optional<T: Decode>() -> Result<T?, DecodeError> { .ok(nil) }
}
"#;
        let omitted = format!("    func {kind}() -> Result<{ok}, DecodeError>");
        let kept: Vec<_> = reader
            .lines()
            .filter(|line| !line.starts_with(&omitted))
            .collect();
        assert_eq!(kept.len() + 1, reader.lines().count());
        assert_reject(
            &kept.join("\n"),
            &format!("missing required method `{kind}()`"),
        );
    }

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
    func keys() -> [String] { [] }
}
class BadDec {}
impl Decoder for BadDec {
    func record(_ name: String) -> Result<Rec, DecodeError> { .ok(Rec()) }
    func list() -> Result<Never, DecodeError> { .err(.invalidValue("Array")) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func boolean() -> Result<Bool, DecodeError> { .ok(false) }
    func float() -> Result<Float64, DecodeError> { .ok(0.0) }
}
"#,
        "missing required method `optional()`",
    );

    // Reject a format without lists. A default could only return an error.
    assert_reject(
        r#"
class BadWriter {}
impl Encoder for BadWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func float(_ value: Float64) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
}
"#,
        "missing required method `beginList(count:)`",
    );
    assert_reject(
        r#"
class BadDec {}
impl Decoder for BadDec {
    func record(_ name: String) -> Result<Never, DecodeError> { .err(.invalidValue(name)) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func boolean() -> Result<Bool, DecodeError> { .ok(false) }
    func float() -> Result<Float64, DecodeError> { .ok(0.0) }
    func optional<T: Decode>() -> Result<T?, DecodeError> { .ok(nil) }
}
"#,
        "missing required method `list()`",
    );

    // No default could know the names in the source.
    assert_reject(
        r#"
class Rec {}
impl RecordDecoder for Rec {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> { .ok(.missing) }
}
"#,
        "missing required method `keys()`",
    );
}

#[test]
fn codec_calls_carry_their_method_type_arguments_in_hir() {
    use finch_sema::{CallTarget, HirExpr, HirExprKind, Ty, visit::visit_block};

    let out = assert_ok(
        r#"
func transfer<T: Encode & Decode, E: Encoder, D: Decoder, R: RecordDecoder>(
    _ value: T, _ encoder: E, _ decoder: D, _ record: R
) -> Result<Void, DecodeError> {
    let _ = value.encode(to: encoder)
    let _ = encoder.field("id", value: 7)
    let _: T = T.decode(from: decoder)?
    let _: Field<String?> = record.field("note")?
    let _: [Int] = record.required("bays")?
    let _: Bool? = decoder.optional()?
    return .ok(())
}
"#,
    );
    let transfer = &out.package.modules[&out.package.root_module].functions[0];
    let mut calls = Vec::new();
    visit_block(transfer.body.as_ref().unwrap(), &mut |expr: &HirExpr| {
        if let HirExprKind::Call {
            target:
                CallTarget::GenericTrait {
                    method_def,
                    static_receiver,
                    type_args,
                    ..
                },
            ..
        } = &expr.kind
        {
            let method = WellKnown::from_def_id(*method_def).unwrap();
            if method == WellKnown::DecodeMethod {
                // T selects the conformance. D specializes its decode method.
                assert_eq!(static_receiver.as_deref(), Some(&transfer.params[0].ty));
            }
            calls.push((method, type_args.clone()));
        }
        true
    });
    assert_eq!(
        calls,
        [
            (WellKnown::EncodeMethod, vec![transfer.params[1].ty.clone()]),
            (WellKnown::EncoderFieldMethod, vec![Ty::int()]),
            (WellKnown::DecodeMethod, vec![transfer.params[2].ty.clone()]),
            (
                WellKnown::RecordDecoderFieldMethod,
                vec![Ty::optional(Ty::String)]
            ),
            (
                WellKnown::RecordDecoderRequiredMethod,
                vec![Ty::array(Ty::int())]
            ),
            (WellKnown::DecoderOptionalMethod, vec![Ty::Bool]),
        ]
    );
}

#[test]
fn ambiguous_codec_calls_report_the_missing_type_at_the_call() {
    for call in [
        r#"record.field("note")"#,
        r#"record.required("id")"#,
        "decoder.optional()",
        "list.next()",
    ] {
        let source = format!(
            "func read<R: RecordDecoder, D: Decoder, L: ListDecoder>(_ record: R, _ decoder: D, _ list: L) {{ let _ = {call} }}"
        );
        let out = check_source("test.finch", source);
        let errors = out.diagnostics.diagnostics();
        assert!(
            errors
                .iter()
                .any(|d| d.code.is_some_and(|code| code.as_str() == "E0367")
                    && d.message
                        .contains("cannot infer generic type parameter `T`")
                    && d.primary_span().and_then(|s| out.source_map.snippet(s)) == Some(call)),
            "{call}: {errors:?}"
        );
    }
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
    let s = #{1, 2, 3}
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
        "cannot infer type argument `T` for `Set`",
    );

    // Reject `Set.from` with non-array
    assert_reject(
        r#"
func bad() {
    let _ = Set.from(42)
}
"#,
        "expected an array",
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
    let n1 = Int.parse("42")
    let n2 = Int.parse("ff", radix: 16)
    assert(n1.unwrapOr(0) == 42 && n2.unwrapOr(0) == 255)

    // Qualified + unqualified `io` (built-in + pure-Finch unified in `io`)
    let hp1 = io.HostPort.parse("127.0.0.1:8080")
    let hp2 = HostPort.parse("localhost:9000")
    let p1 = io.joinPath("/etc", "hosts")
    let p2 = normalizePath("/a/b/../c")
    assert(p1 == "/etc/hosts" && p2 == "/a/c")
    assert(hp1.map { pair in pair.port }.unwrapOr(0) == 8080)
    assert(hp2.map { pair in pair.port }.unwrapOr(0) == 9000)

    // Qualified + unqualified `collections`
    let q0: collections.Deque<Int> = Deque()
    let q1: Deque<Int> = q0.appending(10)
    assert(q1.first == .some(10))
    let e1: collections.Either<Int, String> = collections.Either<Int, String>.left(7)
    assert(collections.eitherLeft(e1).unwrapOr(0) == 7)

    // Qualified + unqualified `tasks`, `sync`, `streams`, `codec`
    let pol = tasks.RetryPolicy.fixed(attempts: 2, delay: time.Duration.zero())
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
        "module `codec` has no function `CodecPoint`",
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

    // 2. Exercise public APIs together and check every registered standard
    //    module ID stays below FIRST_USER.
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
import testing
import tls
import process

func main() {
    let _ = (
        toml.parse("a = 1"),
        asn1.ObjectIdentifier.parse("1.3.101.112"),
        encoding.encodeHex([1, 2]),
        bytes.calcSize(">H"),
        mem.constantTimeEq([1], [1]),
        iter.stepBy([1, 2, 3], step: 2),
        bignum.BigInt.parse("-12345678901234567890"),
        datetime.CivilDate.of(year: 2026, month: 12, day: 17),
        log.Level.parse("info"),
        trace.SpanId.parseHex("00f067aa0ba902b7"),
        fs.globMatch(pattern: "src/**/*.finch", path: "src/a/b.finch"),
        tempfile.TempDir.create(prefix: "probe-"),
        watch.MockWatcher(testing.Answers.inTurn([])),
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

    // Test-only task helpers must not leak into a production sync import.
    let sync = assert_ok(
        "import sync\nfunc main() { let _ = sync.TokenBucket.create(capacity: 3, initial: 2) }",
    );
    assert!(
        sync.package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_SYNC)
    );
    assert!(
        !sync
            .package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_TASKS)
    );

    // 3. Loading ranges brings in iter first, even with no direct import.
    let transitive_src = r#"
import ranges

func main() {
    let q = ranges.view([1, 2, 3])
    let _ = q
}
"#;
    let transitive = assert_ok(transitive_src);
    assert!(
        transitive
            .package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_RANGES),
        "expected STD_RANGES to be loaded"
    );
    assert!(
        transitive
            .package
            .modules
            .contains_key(&finch_sema::ModuleId::STD_ITER),
        "expected STD_ITER to be transitively loaded by STD_RANGES"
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
    let iter_pos = loaded
        .topo_order
        .iter()
        .position(|&m| m == finch_sema::ModuleId::STD_ITER)
        .expect("STD_ITER in topo_order");
    let ranges_pos = loaded
        .topo_order
        .iter()
        .position(|&m| m == finch_sema::ModuleId::STD_RANGES)
        .expect("STD_RANGES in topo_order");
    assert!(
        iter_pos < ranges_pos,
        "STD_ITER must precede STD_RANGES in topological order"
    );

    // 4. User modules cannot call module-private `rt_*` runtime operations.
    assert_reject(
        r#"
import crypto

func main() {
    let _ = crypto.rt_crypto_random_bytes(16)
}
"#,
        "is private to module `crypto`",
    );
    assert_reject(
        r#"
import sqlite

func main() {
    let _ = sqlite.rt_sqlite_open(":memory:", 2)
}
"#,
        "is private to module `sqlite`",
    );
}

#[test]
fn combined_core_sources_keep_each_owner_and_reject_an_untrusted_sibling() {
    let root = workspace_stdlib_dir().join("core");
    let files = ["math.finch", "strings.finch"].map(|name| {
        let path = root.join(name);
        (
            path.display().to_string(),
            fs::read_to_string(path).unwrap(),
        )
    });
    let mut input = finch_sema::PackageInput {
        package_name: "core".into(),
        root_module_name: "core".into(),
        modules: vec![finch_sema::ModuleInput {
            name: "core".into(),
            package_name: None,
            files: files.to_vec(),
        }],
        external_modules: vec![],
        packed_modules: Vec::new(),
    };
    assert!(finch_sema::check_package(&input, SemaConfig::default()).is_ok());
    input.modules[0].files.push((
        "other.finch".into(),
        "func forged() -> Float64 { rt_math_sqrt(4.0) }".into(),
    ));
    let unrelated = finch_sema::check_package(&input, SemaConfig::default());
    assert!(!unrelated.is_ok());
    assert!(
        !unrelated
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|c| c.0 == "E0205"))
    );

    // Simulate checking a new local sibling with yesterday's compiler.
    // No changes to the real library directory are needed.
    let new_path = root.join("new-test.finch").display().to_string();
    input.modules[0].files[2] = (
        new_path.clone(),
        r#"
func failed() -> Int { missingUserFunction() }
func typo() -> Int { rt_math_sqr_typo(4) }
func foreign() -> Int { rt_tls_session_info(1) }
func forged() -> Float64 { rt_math_sqrt(4.0) }
"#
        .into(),
    );
    for _ in 0..2 {
        input.modules[0].files.reverse();
        let stale = finch_sema::check_package(&input, SemaConfig::default());
        let errors = stale.diagnostics.diagnostics();
        let mut missing = errors
            .iter()
            .filter(|d| d.code.is_some_and(|c| c.0 == "E0205"));
        let span = missing
            .next()
            .expect("one manifest diagnostic")
            .primary_span()
            .unwrap();
        assert_eq!(stale.source_map.get(span.file).unwrap().name(), new_path);
        assert!(missing.next().is_none());
        assert!(!stale.is_ok());
        for name in [
            "missingUserFunction",
            "rt_math_sqr_typo",
            "rt_tls_session_info",
        ] {
            assert!(
                errors.iter().any(|d| d.message.contains(name)),
                "{errors:?}"
            );
        }
        for name in ["rt_math_sqrt", "rt_text_count_occurrences"] {
            assert!(
                !errors.iter().any(|d| d.message.contains(name)),
                "{errors:?}"
            );
        }
    }
}

fn copied_library(name: &str) -> finch_sema::PackageInput {
    let dir = workspace_stdlib_dir().join(name);
    let mut input = finch_sema::load_directory_input(&dir, name).unwrap();
    // A downloaded compiler embeds the same files with a different root.
    for (path, _) in &mut input.modules[0].files {
        let file = Path::new(path).file_name().unwrap().to_str().unwrap();
        *path = format!("other/stdlib/{name}/{file}");
    }
    input
}

#[test]
fn a_second_checkout_reports_one_failed_lookup_with_a_rebuild_command() {
    for (name, location) in [("bignum", "rt_bignum_"), ("streams", "import streams")] {
        let input = copied_library(name);
        let copy = finch_sema::check_package(&input, SemaConfig::default());
        let errors = copy.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{name}: expected one checkout diagnostic");
        assert_eq!(errors[0].code.unwrap().0, "E0206");
        let span = errors[0].primary_span().unwrap();
        let text = copy.source_map.snippet(span).unwrap();
        assert!(text.starts_with(location), "{name}: {text}");
        let message = render_plain(&copy.source_map, &errors[0]);
        assert!(message.contains(&format!("`import {name}`")), "{message}");
        assert!(message.contains("target/release/finchc"), "{message}");
    }
}

#[test]
fn a_library_path_alone_cannot_hide_user_errors_or_grant_private_calls() {
    let mut input = copied_library("bignum");
    let files = &mut input.modules[0].files;
    let edited = "\nfunc myValue() -> Int { missingUserFunction() }\n";
    files[0].1.push_str(edited);
    let checked = finch_sema::check_package(&input, SemaConfig::default());
    let errors = checked.diagnostics.diagnostics();
    for name in ["missingUserFunction", "rt_bignum_add"] {
        assert!(errors.iter().any(|d| d.message.contains(name)), "{name}");
    }
    assert!(
        !errors
            .iter()
            .any(|d| d.code.is_some_and(|code| code.0 == "E0206"))
    );
}

#[test]
fn an_incomplete_library_or_unrelated_package_keeps_its_own_errors() {
    let mut partial = copied_library("bignum");
    partial.modules[0]
        .files
        .retain(|(path, _)| !path.ends_with("/bignum_tests.finch"));
    let checked = finch_sema::check_package(&partial, SemaConfig::default());
    assert!(
        checked
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message.contains("mustInt"))
    );

    let mut alias = copied_library("ranges");
    alias.package_name = "iter".into();
    alias.root_module_name = "iter".into();
    alias.modules[0].name = "iter".into();
    let checked = finch_sema::check_package(&alias, SemaConfig::default());
    assert!(
        checked
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|code| code.0 == "E0202"))
    );
}

#[test]
fn bare_toolchain_directories_keep_their_own_native_imports() {
    let directory = workspace_stdlib_dir().join("io");
    let checked = check_directory(&directory, "io", SemaConfig::default()).unwrap();
    assert!(checked.is_ok(), "{:?}", checked.diagnostics.diagnostics());

    let input = finch_sema::PackageInput {
        package_name: "io".into(),
        root_module_name: "io".into(),
        modules: vec![finch_sema::ModuleInput {
            name: "io".into(),
            package_name: None,
            files: vec![("user.finch".into(), "import io".into())],
        }],
        external_modules: vec![],
        packed_modules: Vec::new(),
    };
    assert!(!finch_sema::check_package(&input, SemaConfig::default()).is_ok());
}

#[test]
fn private_builtins_require_toolchain_membership_and_declaration_identity() {
    let source = "func f() -> [UInt8] { rt_crypto_random_bytes(8) }";
    for file in [
        "stdlib/crypto/crypto.finch",
        "/tmp/my/stdlib/crypto/crypto.finch",
    ] {
        let checked = check_source(file, source);
        assert!(
            !checked.is_ok(),
            "lookalike {file} gained private declarations"
        );
    }
    let real = workspace_stdlib_dir().join("crypto/crypto.finch");
    let checked = check_source(real.display().to_string(), source);
    assert!(
        !checked.is_ok(),
        "a forged source with the toolchain path is untrusted"
    );
    let checked = check_source(
        real.display().to_string(),
        fs::read_to_string(&real).unwrap(),
    );
    assert!(checked.is_ok());
    let declared = checked
        .package
        .runtime_builtins
        .values()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    for decl in finch_abi::builtins::ALL {
        if decl.lowering == finch_abi::builtins::Lowering::Runtime {
            assert!(declared.contains(&decl.id), "missing {}", decl.symbol);
        }
    }
    let fake_package = finch_sema::PackageInput {
        package_name: "crypto".into(),
        root_module_name: "crypto".into(),
        modules: vec![finch_sema::ModuleInput {
            name: "crypto".into(),
            package_name: None,
            files: vec![
                (
                    real.display().to_string(),
                    fs::read_to_string(&real).unwrap(),
                ),
                ("sibling.finch".into(), source.into()),
            ],
        }],
        external_modules: vec![],
        packed_modules: Vec::new(),
    };
    assert!(!finch_sema::check_package(&fake_package, SemaConfig::default()).is_ok());
    assert_reject(
        r#"import bignum
func main() { let _ = bignum.rt_bignum_parse_radix("a", radix: 16) }"#,
        "BigUInt.parseRadix(_:radix:)",
    );
    assert_reject(
        r#"import bignum
func main() { let _ = bignum.rt_bignum_format_radix([], radix: 16) }"#,
        "BigUInt.toRadixString(_:)",
    );
    assert_ok(
        r#"import bignum
func rt_bignum_parse_radix(_ x: Int) -> Int { x + 1 }
func __rt_bignum_str_op(_ x: Int) -> Int { x * 2 }
func main() { print(rt_bignum_parse_radix(__rt_bignum_str_op(3))) }"#,
    );
}

#[test]
fn wave2a_float64_methods_io_write_bytes_and_new_stdlib_slots() {
    let src = r#"
import io
import sql
import mysql
import testing
import tls

func probeFloat(_ x: Float64) -> Bool {
    let bits: UInt64 = x.toBits()
    let back: Float64 = Float64.fromBits(bits)
    let _ = (
        sql.rewritePlaceholders("SELECT $1", to: .mysql),
        mysql.MySqlConfig.connect(host: "127.0.0.1", port: 3306, user: "app", password: "pw", database: "app"),
        tls.TlsClientConfig.defaultWebpki(),
    )
    return back.isFinite && !back.isNaN && !back.isInfinite && !back.isSignNegative
}

func probeWriteBytes(_ sock: io.Socket, _ file: io.File, _ raw: [UInt8]) -> Result<Void, IOError> {
    sock.writeBytes(raw)?
    file.writeBytes(raw)?
    return .ok(())
}
"#;
    let res = assert_ok(src);
    assert_reject(
        "func bad(_ x: Float64) -> Bool { x.isNaN() }",
        "type `Float64` has no method `isNaN()`",
    );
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

#[test]
fn router_handlers_are_shared_even_when_forwarded() {
    assert_reject(
        r#"import http
import io
func add(_ handler: (RoutedRequest) -> Response) -> RouterBuilder {
    Router.builder().get("/", handler: handler)
}
func bad(_ file: File) {
    let _ = add { _ in
        let _ = file.readLine()
        return Response.ok("ok")
    }
}
func main() {}
"#,
        "cannot capture non-`Send` variable `file` (`File`) across tasks",
    );
    assert_reject(
        r#"import http
func main() {
    var count = 0
    let _ = Router.builder().get("/") { _ in
        count += 1
        return Response.ok("ok")
    }
}"#,
        "count",
    );
}

#[test]
fn streaming_response_reader_loans_follow_aliases_and_only_the_reader() {
    let program = |result: &str, body: &str| {
        format!(
            r#"import http
import io
class Slot {{ var value: BodyReader? = nil }}
func remember(_ input: BodyReader, _ slot: Slot) {{ slot.value = .some(input) }}
func main() {{
    let slot = Slot()
    var saved: BodyReader? = nil
    let client = http.mockClient()
    let req = Request.get("https://example.test/file")
    let _: Result<{result}, BodyError<IOError>> = client.withResponseBody(req) {{ response, reader in
        {body}
    }}
}}"#,
        )
    };
    let stream = |result: &str, body: &str| {
        format!(
            r#"import http
import io
class Slot {{ var value: BodyReader? = nil }}
func remember(_ input: BodyReader, _ slot: Slot) {{ slot.value = .some(input) }}
func read(_ stream: ResponseStream) -> Result<{result}, IOError> {{
    let slot = Slot()
    var saved: BodyReader? = nil
    return stream.use {{ response, reader in
        {body}
    }}
}}"#,
        )
    };
    for (output, body) in [
        ("BodyReader", "return .ok(reader)"),
        (
            "() -> Result<[UInt8], IOError>",
            "return .ok({ reader.read(1) })",
        ),
        ("Int", "saved = .some(reader)\n        return .ok(1)"),
        ("Int", "slot.value = .some(reader)\n        return .ok(1)"),
        ("Int", "remember(reader, slot)\n        return .ok(1)"),
        (
            "[BodyReader]",
            "let alias = reader\n        return .ok([alias])",
        ),
    ] {
        assert_reject(&program(output, body), "borrowed HTTP body");
        assert_reject(&stream(output, body), "borrowed HTTP body");
    }
    assert_ok(&stream("ResponseHead", "return .ok(response)"));
    assert_ok(&stream("[UInt8]", "return reader.read(1024)"));
    assert_ok(&program("ResponseHead", "return .ok(response)"));
    assert_ok(&program("[UInt8]", "return reader.read(1024)"));
    assert_reject(
        &program("Int", "return .ok(response.status)").replace(
            "http.mockClient()",
            "http.clientWithTransport(NativeHttpTransport())",
        ),
        "StreamingTransport",
    );
}

#[test]
fn a_request_body_stays_in_the_block_of_its_route() {
    let program = |body: &str| {
        format!(
            r#"import http
import io
import time
func size(_ route: RoutedRequest, _ body: BodyReader) -> Result<Answer, IOError> {{
    .ok(Answer.text(200, f"{{(body.read(9)?).count}}"))
}}
func keep(_ route: RoutedRequest, _ body: BodyReader) -> Result<Answer, IOError> {{
    .ok(Answer(status: 200, headers: Headers.empty(), body: .pieces(length: nil, {{ out in
        out.writeAll(body.read(9)?)
    }})))
}}
func main() {{
    let _ = Router.builder().receive(.put, "/a", atMost: 9, within: Duration.seconds(1){body}
}}"#
        )
    };
    assert_ok(&program(", handler: size)"));
    assert_ok(&program(") { route, body in size(route, body) }"));
    assert_ok(&program(
        ") { route, body in
            let form = MultipartReader.over(body, for: route.request)?
            while let part = form.next()? { _ = part.bytes(atMost: 9)? }
            return .ok(Answer.text(200, \"\"))
        }",
    ));
    for body in [
        ", handler: keep)",
        ") { route, body in keep(route, body) }",
        ") { _, body in
            .ok(Answer(status: 200, headers: Headers.empty(), body: .pieces(length: nil, { out in
                out.writeAll(body.read(9)?)
            })))
        }",
    ] {
        assert_reject(&program(body), "borrowed HTTP body");
    }
    assert_reject(
        &program(
            ") { _, body in\n withScope { scope in scope.spawn { _ = body.read(9) } }\n return .ok(Answer.text(200, \"\")) }",
        ),
        "across tasks",
    );
}

#[test]
fn inherent_impl_bounds_are_checked_independently_of_method_generics() {
    let program = r#"trait Show { func text() -> String }
struct Box<T> { let value: T }
impl<T: Show> Box<T> { func display() -> String { self.value.text() } }
func main() {
    let box = Box(value: 1)
    let _ = box.display()
}"#;
    assert_reject(program, "does not conform to `Show`");
    assert_reject(&program.replace("box.display()", "box.display"), "Show");
}

/// Only the declaration in `http` is lent to a callback, and only the views of
/// `ranges` get its method `any`.
#[test]
fn a_type_of_the_program_named_like_a_library_type_has_ordinary_rules() {
    assert_ok(
        r#"import http
import io
class BodyReader { let size: Int }
func lend<T>(_ run: (BodyReader) -> T) -> T { run(BodyReader(size: 3)) }
func main() {
    var saved: BodyReader? = nil
    let kept = lend { reader in
        saved = .some(reader)
        return reader
    }
    print(kept.size)
}"#,
    );
    let own_view = r#"import ranges
struct View { let size: Int }
func main() { print(View(size: 3).any { n in n == 3 }) }"#;
    let out = check_source("test.finch", own_view);
    let [error] = out.diagnostics.diagnostics() else {
        panic!("{:?}", out.diagnostics.diagnostics());
    };
    let span = error.primary_span().unwrap();
    assert_eq!(out.source_map.snippet(span), Some("any"), "{error:?}");
    assert_ok("import ranges\nfunc main() { print([1, 3].view().any { n in n == 3 }) }");
}

/// Compiled module metadata holds these numbers. Add a line for a new module,
/// and never change or reuse a number.
#[test]
fn standard_module_numbers_stay_fixed() {
    use finch_sema::{ids::ModuleId, module_loader::STDLIB_MODULES};

    const NUMBERS: &[(&str, u32)] = &[
        ("tasks", 1),
        ("sync", 2),
        ("streams", 3),
        ("json", 4),
        ("io", 6),
        ("time", 7),
        ("math", 8),
        ("strings", 9),
        ("collections", 10),
        ("codec", 11),
        ("toml", 12),
        ("asn1", 13),
        ("encoding", 14),
        ("bytes", 15),
        ("mem", 16),
        ("iter", 17),
        ("bignum", 18),
        ("datetime", 19),
        ("log", 20),
        ("trace", 21),
        ("fs", 22),
        ("tempfile", 23),
        ("watch", 24),
        ("hash", 25),
        ("crypto", 26),
        ("compress", 27),
        ("regex", 28),
        ("sqlite", 29),
        ("http", 30),
        ("redis", 31),
        ("postgres", 32),
        ("sql", 33),
        ("mysql", 34),
        ("tls", 35),
        ("process", 36),
        ("uri", 37),
        ("cli", 38),
        ("fmt", 39),
        ("term", 40),
        ("bits", 42),
        ("ip", 43),
        ("dns", 44),
        ("path", 45),
        ("shlex", 46),
        ("pubsub", 47),
        ("ranges", 50),
        ("endian", 51),
        ("random", 52),
        ("uuid", 53),
        ("archive", 56),
        ("tar", 57),
        ("zip", 58),
        ("websocket", 59),
        ("connections", 60),
        ("decimal", 61),
        ("money", 62),
        ("testing", 63),
    ];
    let mut declared: Vec<(&str, u32)> = STDLIB_MODULES
        .iter()
        .map(|&(name, id)| (name, id.raw()))
        .collect();
    declared.sort_by_key(|&(_, number)| number);
    assert_eq!(declared, NUMBERS);
    for pair in declared.windows(2) {
        assert_ne!(pair[0].1, pair[1].1, "{pair:?} share a number");
    }
    for (name, number) in declared {
        assert_ne!(number, ModuleId::PRELUDE.raw(), "{name}");
        assert_ne!(number, 5, "{name} takes the retired number");
        assert!(number < ModuleId::FIRST_USER, "{name}");
    }
}

/// The error is at the value that has no encoding, not in the format.
#[test]
fn an_item_without_a_codec_is_reported_where_it_is_given() {
    let source = r#"
struct Secret { let text: String }
struct Bird: Encode { let names: [Secret] }
func write<E: Encoder>(_ encoder: E, _ secret: Secret, _ all: [Secret]) {
    let _ = encoder.item(secret)
    let _ = encoder.field("all", value: all)
    let _ = all.encode(to: encoder)
}
func read<L: ListDecoder>(_ list: L) -> Result<Void, DecodeError> {
    let item: Secret? = list.next()?
    return .ok(())
}
"#;
    let out = check_source("test.finch", source);
    let errors = out.diagnostics.diagnostics();
    let places: Vec<_> = errors
        .iter()
        .filter_map(|d| d.primary_span().and_then(|s| out.source_map.snippet(s)))
        .collect();
    assert_eq!(
        places,
        [
            "let names: [Secret]",
            "encoder.item(secret)",
            "encoder.field(\"all\", value: all)",
            "encode",
            "list.next()"
        ]
    );
    assert!(errors.iter().all(|d| d.message.contains("Secret")));
}
