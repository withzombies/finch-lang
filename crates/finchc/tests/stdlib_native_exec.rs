//! Native end-to-end execution tests for `finchc build` and `finchc test`.
//!
//! Verifies:
//! 1. Compiling and natively executing `add(19, 23)` -> `42` as a standalone
//!    Mach-O / ELF binary linked against `libfinch_rt.a`.
//! 2. Compiling and executing each logical `stdlib/` module with `finchc test`.
//! 3. Checking separately compiled library clients and their upstream test references.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

pub mod common;
use common::{passed_count, run_bounded, runtime_lib, workspace_root};
use finch_sema::module_loader::{STDLIB_MODULES, embedded_stdlib_sources};
use finch_syntax::ast::{DeclKind, SourceFile};

#[test]
fn build_and_execute_standalone_add_42() {
    let rt_lib = runtime_lib();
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

fn parse_suite(text: &str) -> SourceFile {
    use finch_diagnostics::{DiagnosticBag, FileId};
    let mut bag = DiagnosticBag::new();
    let ast = finch_syntax::parse_source(FileId::new(0), text, &mut bag);
    assert!(
        !bag.has_errors(),
        "invalid standard library source: {bag:?}"
    );
    ast
}

/// Report the attribute byte offset and number of registered calls for each
/// test declaration. A table registers one call for each input row.
fn test_declarations(ast: &SourceFile) -> impl Iterator<Item = (usize, usize)> {
    ast.decls.iter().filter_map(|decl| {
        let DeclKind::Func(f) = &decl.kind else {
            return None;
        };
        Some((
            f.test_attr_span?.start.to_usize(),
            f.test_cases.len().max(1),
        ))
    })
}

fn expected_tests(text: &str) -> usize {
    test_declarations(&parse_suite(text))
        .map(|(_, calls)| calls)
        .sum()
}

#[test]
fn test_rows_count_individually_without_counting_imports_or_comments() {
    let source = r#"
@Test import json
/*
@Test
*/
@Test func one() {}
@Test(arguments: [(1, 2), (2, 3)])
func next(_ n: Int, _ expected: Int) { #expect(n + 1 == expected) }
"#;
    assert_eq!(test_declarations(&parse_suite(source)).count(), 2);
    assert_eq!(expected_tests(source), 3);
}

fn run_native_suite(file: &Path, expected: usize) {
    let out = run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("test")
            .arg(file)
            .arg("--runtime-lib")
            .arg(runtime_lib())
            .arg("--no-cache")
            .current_dir(workspace_root()),
        Duration::from_secs(300),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && passed_count(&stdout) == Some(expected),
        "expected {expected} tests to pass for {} ({:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        file.display(),
        out.status
    );
}

const SUITES_AT_ONCE: usize = 4;

#[test]
fn all_stdlib_finch_suites_execute_natively_and_pass() {
    let root = workspace_root();
    // Type-check coverage verifies the manifest includes each source exactly
    // once. One entry loads all its siblings, including every test fixture.
    let suites: Vec<_> = STDLIB_MODULES
        .iter()
        .filter_map(|&(_, owner)| embedded_stdlib_sources(owner))
        .map(|(_, files)| {
            let expected = files.iter().map(|(_, text)| expected_tests(text)).sum();
            (root.join(files.first().expect("module entry").0), expected)
        })
        .collect();
    // Compiling takes one core for each module. The cases of a module already use the others.
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..SUITES_AT_ONCE {
            scope.spawn(|| {
                while let Some((file, expected)) = suites.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    run_native_suite(file, *expected);
                }
            });
        }
    });
}

// Count projects, not links. Three cases in one upstream file give one
// independent source. A moving branch would make a future review ambiguous.
fn pinned_project(line: &str) -> Option<&str> {
    let url = line.strip_prefix("// https://github.com/")?;
    let (project, blob) = url.split_once("/blob/")?;
    let (commit, location) = blob.split_once('/')?;
    let (path, line_number) = location.rsplit_once("#L")?;
    let (owner, repo) = project.split_once('/')?;
    (!owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && commit.len() == 40
        && commit.bytes().all(|b| b.is_ascii_hexdigit())
        && !path.is_empty()
        && line_number.parse::<usize>().ok()? > 0)
        .then_some(project)
}

fn check_references(name: &str, text: &str, ast: &SourceFile) {
    let mut projects = BTreeSet::new();
    for (offset, _) in test_declarations(ast) {
        let prefix = text[..offset].trim_end();
        let project = prefix
            .lines()
            .rev()
            .take_while(|line| line.starts_with("//"))
            .find_map(pinned_project)
            .unwrap_or_else(|| panic!("{name} test at byte {offset} needs an upstream permalink"));
        projects.insert(project.to_ascii_lowercase());
    }
    assert!(
        projects.len() >= 3,
        "{name} needs three tests from distinct projects with pinned source lines, found {projects:?}"
    );
}

fn reference_clients() -> Vec<PathBuf> {
    let dir = workspace_root().join("stress/stdlib/reference");
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "finch"))
        .collect();
    paths.sort();
    paths
}

#[test]
fn reference_suites_cover_every_module_and_the_prelude() {
    // The registry includes native JSON. Some modules share a directory,
    // so a filesystem count would miss gaps in coverage.
    let mut missing = BTreeSet::from(["prelude".to_owned()]);
    for &(name, id) in STDLIB_MODULES {
        missing.insert(name.to_owned());
        // Protocol tests reuse private in-memory peers in their own modules.
        // Only count a suite if the compiler actually embeds it there.
        if let Some((_, files)) = embedded_stdlib_sources(id) {
            for &(path, text) in files {
                if path.ends_with("/reference_tests.finch") {
                    assert!(missing.remove(name), "duplicate reference suite for {name}");
                    check_references(name, text, &parse_suite(text));
                }
            }
        }
    }
    for file in reference_clients() {
        let name = file.file_stem().unwrap().to_str().unwrap();
        assert!(
            missing.remove(name),
            "unknown or duplicate reference suite for {name}"
        );
        let text = fs::read_to_string(&file).unwrap();
        let ast = parse_suite(&text);
        let imports_module = ast.decls.iter().any(|decl| {
            matches!(&decl.kind, DeclKind::Import(import) if import.path.as_single() == Some(name))
        });
        assert!(
            name == "prelude" || imports_module,
            "{} must import {name}",
            file.display()
        );
        check_references(name, &text, &ast);
    }
    assert!(
        missing.is_empty(),
        "missing reference suites for {missing:?}"
    );
}

#[test]
fn public_reference_suites_run_as_independent_clients() {
    for file in reference_clients() {
        let source = fs::read_to_string(&file).unwrap();
        run_native_suite(&file, expected_tests(&source));
    }
}

fn build_and_run_finch_source(name: &str, src: &str) -> String {
    let rt_lib = runtime_lib();
    let tmp = TempDir::new().expect("tempdir");
    let src_path = tmp.path().join(format!("{name}.finch"));
    let bin_path = tmp.path().join(name);
    fs::write(&src_path, src).expect("write finch source");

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
        "finchc build {name} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );

    let run_out = Command::new(&bin_path)
        .output()
        .expect("run compiled binary");
    assert!(
        run_out.status.success(),
        "{name} binary failed with {:?}\nstdout: {}\nstderr: {}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    String::from_utf8_lossy(&run_out.stdout).trim().to_owned()
}

#[test]
fn native_existential_par_let_never_weak_drop_and_scoped_non_closure() {
    let out = build_and_run_finch_source(
        "core_fixes",
        r#"
import tasks
import time

trait Scored {
    func score() -> Int
    func doubled() -> Int {
        return self.score() * 2
    }
}

struct Bonus {
    let value: Int
}
impl Scored for Bonus {
    func score() -> Int {
        return self.value
    }
}

struct Medal {
    let label: String
    let points: Int
}
impl Scored for Medal {
    func score() -> Int {
        return self.points
    }
    func doubled() -> Int {
        return self.points * 3
    }
}

enum CostError {
    case noFlight(String)
    case noHotel(String)
}

func fetchFlight(_ city: String) -> Result<Int, CostError> {
    tasks.sleep(time.Duration.milliseconds(15))
    return .ok(200)
}

func fetchHotel(_ city: String) -> Result<Int, CostError> {
    if city == "Atlantis" {
        return .err(.noHotel(city))
    }
    return .ok(150)
}

func quote(_ city: String) -> Result<Int, CostError> {
    par let f = fetchFlight(city)?
    par let h = fetchHotel(city)?
    return .ok(f + h)
}

class DropLog {
    var events: Array<String>
}

impl DropLog {
    func push(_ e: String) {
        self.events = self.events.appending(e)
    }
}

class Token {
    let version: Int
    let log: DropLog
}

impl Drop for Token {
    func drop() {
        self.log.push(f"drop-{self.version}")
    }
}

class Screen {
    weak var weakToken: Token?
}

func runWithLog(_ log: DropLog) {
    scoped {
        log.push("body")
    } onExit: {
        log.push("exit")
    }
}

func main() {
    // 1. Dynamic `any Trait` existential dispatch across Bonus & Medal
    let items: Array<any Scored> = [Bonus(value: 3), Medal(label: "gold", points: 10)]
    var total = 0
    for item in items {
        total = total + item.score() + item.doubled()
    }
    assert(total == 49)

    // 2. `par let ...?` child `.err(e)` propagation with String payload
    match quote("Paris") {
        case let .ok(v) => assert(v == 350)
        case .err(_) => assert(false)
    }
    match quote("Atlantis") {
        case .ok(_) => assert(false)
        case let .err(.noHotel(city)) => assert(city == "Atlantis")
        case .err(.noFlight(_)) => assert(false)
    }

    // 3. Uninhabited `Never` payload exhaustiveness
    let okRes: Result<Int, Never> = .ok(7)
    match okRes {
        case let .ok(n) => assert(n == 7)
    }

    // 4. `WeakStore` strong-RC balance: replacing `tok` drops version 1 and clears `weakToken`
    let log = DropLog(events: [])
    let screen = Screen(weakToken: nil)
    var tok = Token(version: 1, log: log)
    screen.weakToken = .some(tok)
    assert(screen.weakToken != nil)
    tok = Token(version: 2, log: log)
    assert(screen.weakToken == nil)
    assert(log.events.count == 1)
    assert(log.events[0] == "drop-1")

    // 5. Non-closure parameter captured inside `scoped` `onExit:`
    runWithLog(log)
    assert(log.events.count == 3)
    assert(log.events[1] == "body")
    assert(log.events[2] == "exit")

    print("CORE_OK")
}
"#,
    );
    assert_eq!(out, "CORE_OK");
}

#[test]
fn native_kqueue_tcp_ping_pong_and_file_readers() {
    let tmp = TempDir::new().expect("tempdir");
    let data_file = tmp.path().join("sample.txt");
    fs::write(&data_file, "first-line\nsecond-line\n").expect("write sample.txt");

    let src = format!(
        r#"
import io

func runTcpAndFile() -> Result<Int, IOError> {{
    let listener = io.Listener.bind("127.0.0.1:0")?
    let port = listener.localPort()
    assert(port > 0)

    par let server = listener.accept()?
    par let client = io.Socket.connect(f"127.0.0.1:{{port}}")?

    let clientReader = client
    par let replyByte = clientReader.readByte()?
    client.writeAll("ping\n")?

    let gotLine = server.readLine()?
    assert(gotLine == "ping")
    server.writeAll("*")?

    assert(replyByte == 42)
    client.close()
    server.close()
    listener.close()

    let f = io.File.open("{}")?
    let r1 = f.reader()?
    let r2 = f.reader()?
    assert(r1.readLine()? == "first-line")
    assert(r1.readLine()? == "second-line")
    assert(r2.readLine()? == "first-line")
    let rawBytes = r2.readBytes(maxBytes: 6)?
    assert(rawBytes.count == 6)
    f.close()

    return .ok(replyByte)
}}

func main() {{
    match runTcpAndFile() {{
        case let .ok(v) => print(v)
        case .err(_) => assert(false)
    }}
}}
"#,
        data_file.display()
    );
    let out = build_and_run_finch_source("tcp_file_io", &src);
    assert_eq!(out, "42");
}

#[test]
fn native_json_and_tiny_trait_dispatched_codecs() {
    let out = build_and_run_finch_source(
        "codecs_real",
        r#"
import json
import codec

struct Point: Encode, Decode, Equatable {
    let x: Int
    let y: Int
}

struct AccessToken {
    let raw: String
}

struct User {
    let name: String
    let token: AccessToken
}

impl Encode for User {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("User")?
        encoder.field("name", value: self.name)?
        return encoder.endRecord()
    }
}

struct Hyphenated {
    let id: Int
}

impl Encode for Hyphenated {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("Hyphenated")?
        encoder.field("user-id", value: self.id)?
        return encoder.endRecord()
    }
}

struct SettingsInput: Decode, Equatable {
    let port: Int
    let label: String?
    let retries: Int = 3
}

struct Port: Equatable {
    let value: Int
}

impl Decode for Port {
    static func decode<D: Decoder>(from decoder: D) -> Result<Port, DecodeError> {
        let v = decoder.integer()?
        if v < 1 || v > 65535 {
            return .err(.invalidValue("Port"))
        }
        return .ok(Port(value: v))
    }
}

struct ProfilePatch {
    let name: Field<String?>
}

impl Decode for ProfilePatch {
    static func decode<D: Decoder>(from decoder: D) -> Result<ProfilePatch, DecodeError> {
        let rec = decoder.record("ProfilePatch")?
        let name: Field<String?> = rec.field("name")?
        return .ok(ProfilePatch(name: name))
    }
}

func main() {
    let p = Point(x: 3, y: 4)
    match json.encode(p) {
        case let .ok(s) => assert(s == "{\"x\":3,\"y\":4}")
        case .err(_) => assert(false)
    }
    match codec.encodeWithTinyWriter(p) {
        case let .ok(s) => assert(s == "Point{x=3;y=4;}")
        case .err(_) => assert(false)
    }
    let pBack: Result<Point, JsonError> = json.decode("{\"x\":3,\"y\":4}")
    match pBack {
        case let .ok(v) => assert(v == p)
        case .err(_) => assert(false)
    }

    let u = User(name: "Ada", token: AccessToken(raw: "secret-xyz"))
    match json.encode(u) {
        case let .ok(s) => {
            assert(s == "{\"name\":\"Ada\"}")
            assert(!s.contains("secret-xyz"))
        }
        case .err(_) => assert(false)
    }

    match codec.encodeWithTinyWriter(Hyphenated(id: 7)) {
        case .ok(_) => assert(false)
        case let .err(.unsupportedName(bad)) => assert(bad == "user-id")
        case .err(_) => assert(false)
    }

    let cleared: String?? = .some(nil)
    match json.encode(cleared) {
        case .ok(_) => assert(false)
        case .err(.ambiguousNull) => {}
        case .err(_) => assert(false)
    }

    let s1: Result<SettingsInput, JsonError> = json.decode("{\"port\":8080,\"label\":null}")
    match s1 {
        case let .ok(v) => assert(v == SettingsInput(port: 8080, label: nil, retries: 3))
        case .err(_) => assert(false)
    }
    let s2: Result<SettingsInput, JsonError> = json.decode("{\"port\":8080}")
    match s2 {
        case .ok(_) => assert(false)
        case let .err(.missingKey(k)) => assert(k == "label")
        case .err(_) => assert(false)
    }
    let s3: Result<SettingsInput, JsonError> = json.decode("{\"port\":8080,\"label\":\"ok\",\"extra\":1}")
    match s3 {
        case .ok(_) => assert(false)
        case let .err(.unknownKey(k)) => assert(k == "extra")
        case .err(_) => assert(false)
    }
    let s4: Result<SettingsInput, JsonError> = json.decode("{\"port\":8080,\"p\\u006frt\":9090,\"label\":null}")
    match s4 {
        case .ok(_) => assert(false)
        case let .err(.duplicateKey(k)) => assert(k == "port")
        case .err(_) => assert(false)
    }
    let s5: Result<SettingsInput, JsonError> = json.decode("{\"port\":8080,\"label\":null} trailing")
    match s5 {
        case .ok(_) => assert(false)
        case .err(.invalidSyntax(_)) => {}
        case .err(_) => assert(false)
    }

    match json.decodeInt("42") {
        case let .ok(n) => assert(n == 42)
        case .err(_) => assert(false)
    }
    let badPort: Result<Port, JsonError> = json.decode("70000")
    match badPort {
        case .ok(_) => assert(false)
        case let .err(.invalidValue(m)) => assert(m == "Port")
        case .err(_) => assert(false)
    }

    let patchNull: Result<ProfilePatch, JsonError> = json.decode("{\"name\":null}")
    match patchNull {
        case let .ok(pp) => {
            match pp.name {
                case .missing => assert(false)
                case let .present(opt) => assert(opt == nil)
            }
        }
        case .err(_) => assert(false)
    }

    print("CODECS_OK")
}
"#,
    );
    assert_eq!(out, "CODECS_OK");
}

#[test]
fn native_rust_ffi_opaque_handle_method_dispatch() {
    let rt_lib = runtime_lib();
    let tmp = TempDir::new().expect("tempdir");

    // 1. Create a tiny Rust crate exporting an opaque handle `Counter` with `new`, `add(&mut self, i64)`, and `get(&self)`.
    let rs_dir = tmp.path().join("counter_rs");
    fs::create_dir_all(rs_dir.join("src")).expect("create counter_rs/src");
    fs::write(
        rs_dir.join("Cargo.toml"),
        r#"[package]
name = "counter_rs"
version = "0.1.0"
edition = "2024"
"#,
    )
    .expect("write counter_rs Cargo.toml");
    fs::write(
        rs_dir.join("src/lib.rs"),
        r#"pub struct Counter {
    total: i64,
}

impl Counter {
    pub fn new(start: i64) -> Self {
        Self { total: start }
    }

    pub fn add(&mut self, delta: i64) -> i64 {
        self.total += delta;
        self.total
    }

    pub fn get(&self) -> i64 {
        self.total
    }
}
"#,
    )
    .expect("write counter_rs src/lib.rs");

    // 2. Create a Finch package with `[rust.counter]` importing `Counter` and calling `new`, `add`, and `get`.
    let pkg_dir = tmp.path().join("app");
    fs::create_dir_all(pkg_dir.join("src")).expect("create app/src");
    fs::write(
        pkg_dir.join("finch.toml"),
        format!(
            r#"[package]
name = "app"
version = "0.1.0"

[rust.counter]
crate = "counter_rs"
path = "{}"
exports = "*"
"#,
            rs_dir.display()
        ),
    )
    .expect("write app finch.toml");
    fs::write(
        pkg_dir.join("src/main.finch"),
        r#"import counter

func main() {
    let c = counter.Counter.new(10)
    let after = c.add(32)
    assert(after == 42)
    assert(c.get() == 42)
    print(c.get())
}
"#,
    )
    .expect("write app src/main.finch");

    let bin_path = tmp.path().join("app_bin");
    let build_out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            pkg_dir.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
            "--runtime-lib",
            rt_lib.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .expect("run finchc build on rust FFI package");
    assert!(
        build_out.status.success(),
        "finchc build FFI app failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&build_out.stdout),
        String::from_utf8_lossy(&build_out.stderr)
    );

    let run_out = Command::new(&bin_path)
        .output()
        .expect("run compiled FFI app binary");
    assert!(
        run_out.status.success(),
        "FFI app binary failed with {:?}\nstdout: {}\nstderr: {}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "42");
}

#[test]
fn native_string_comparisons_and_sorted() {
    let out = build_and_run_finch_source(
        "string_cmp_sorted",
        r#"
func main() {
    assert("alpha" < "beta")
    assert("beta" > "alpha")
    assert("alpha" <= "alpha")
    assert("gamma" >= "beta")
    let words = ["delta", "alpha", "charlie", "bravo"]
    let ordered = words.sorted()
    print(ordered.join(","))
}
"#,
    );
    assert_eq!(out, "alpha,bravo,charlie,delta");
}
