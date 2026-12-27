//! Wave 4 End-to-End Compile-Fail **Reject** Diagnostic Suite (`guide/src/SUMMARY.md` & `AGENTS.md`).
//!
//! Exercises the real `finchc build -o <temp_out> --keep-obj` driver across 65+
//! distinct **Reject** cases spanning:
//! - Calls, labels, trailing closures, control-flow braces & constant defaults
//! - Types, `Void`, `Never`, `Result<T, E>` `?` vs `Optional` `?.`
//! - Exhaustive `match`, `guard let`, definite initialization & standalone `init`
//! - Immutability, struct `self`, cross-module visibility, `copy`, strings & dicts
//! - Traits, `associatedtype`, `where` constraints, coherence, synthesis & `Decode`
//! - Closures, `Send`, `move` region isolation, `Scope`, `weak var`, `Drop`,
//!   `scoped` `onExit` verification & module state
//!
//! For every **Reject** case this suite asserts:
//! 1. `finchc build` exits with a non-zero status and never panics.
//! 2. Rendered plain-text stderr includes a located `file:line:col` span AND
//!    the expected diagnostic reason / suggestion substring(s).
//! 3. **No output binary or object file exists** at `<temp_out>` or `<temp_out>.o`
//!    (historical design archive `book/compiler.md`: "No object should be linked after an error").

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

/// Returns `true` if `stderr` contains a rendered `filename:line:col` location
/// where both `line` and `col` are positive decimal integers.
fn has_located_span(stderr: &str, filename: &str) -> bool {
    let mut search_from = 0;
    while let Some(idx) = stderr[search_from..].find(filename) {
        let abs = search_from + idx + filename.len();
        let rest = &stderr[abs..];
        if let Some(after_colon) = rest.strip_prefix(':') {
            let line_digits: usize = after_colon
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if line_digits > 0 && after_colon.as_bytes().get(line_digits) == Some(&b':') {
                let after_line = &after_colon[line_digits + 1..];
                let col_digits: usize = after_line
                    .bytes()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if col_digits > 0 {
                    return true;
                }
            }
        }
        search_from = abs;
    }
    false
}

/// Compiles a single-file `.finch` program via `finchc build -o <temp_out> --keep-obj`
/// and verifies non-zero failure, located `file:line:col` diagnostic, expected
/// diagnostic substrings, and zero emitted executable or `.o` object artifacts.
fn assert_compile_fails(name: &str, finch_src: &str, expected_substrings: &[&str]) {
    let tmp = TempDir::new().expect("create tempdir");
    let filename = format!("{name}.finch");
    let src_path = tmp.path().join(&filename);
    let out_bin = tmp.path().join(format!("{name}_bin"));
    let out_obj = tmp.path().join(format!("{name}_bin.o"));

    fs::write(&src_path, finch_src).expect("write finch source");

    let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            src_path.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
            "--keep-obj",
            "--no-cache",
        ])
        .output()
        .expect("execute finchc build");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !output.status.success(),
        "[{name}] expected `finchc build` to fail, but it succeeded!\nstdout:\n{stdout}\nstderr:\n{stderr}\nsource:\n{finch_src}"
    );
    assert!(
        !stderr.contains("panicked"),
        "[{name}] compiler panicked instead of emitting a diagnostic:\n{stderr}"
    );
    assert!(
        has_located_span(&stderr, &filename),
        "[{name}] expected `{filename}:line:col` location in rendered diagnostic:\n{stderr}"
    );
    let lower = stderr.to_lowercase();
    for expected in expected_substrings {
        assert!(
            lower.contains(&expected.to_lowercase()),
            "[{name}] expected diagnostic containing `{expected}`, got:\n{stderr}"
        );
    }
    assert!(
        !out_bin.exists(),
        "[{name}] output binary `{}` must NOT be created after a compile error",
        out_bin.display()
    );
    assert!(
        !out_obj.exists(),
        "[{name}] object file `{}` must NOT be created after a compile error",
        out_obj.display()
    );
}

/// Compiles a multi-file / multi-module / multi-package Finch project rooted at
/// `entry_subdir` via `finchc build -o <temp_out> --keep-obj` and verifies failure,
/// located `expected_file:line:col` diagnostic, expected substrings, and no emitted
/// executable or `.o` object.
fn assert_project_compile_fails(
    name: &str,
    files: &[(&str, &str)],
    entry_subdir: &str,
    expected_file: &str,
    expected_substrings: &[&str],
) {
    let tmp = TempDir::new().expect("create tempdir");
    for (rel_path, contents) in files {
        let full = tmp.path().join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&full, contents).expect("write project file");
    }

    let entry_path: &Path = if entry_subdir.is_empty() {
        tmp.path()
    } else {
        &tmp.path().join(entry_subdir)
    };
    let out_bin = tmp.path().join(format!("{name}_bin"));
    let out_obj = tmp.path().join(format!("{name}_bin.o"));

    let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args([
            "build",
            entry_path.to_str().unwrap(),
            "-o",
            out_bin.to_str().unwrap(),
            "--keep-obj",
            "--no-cache",
        ])
        .output()
        .expect("execute finchc build on project");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !output.status.success(),
        "[{name}] expected project `finchc build` to fail, but it succeeded!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "[{name}] compiler panicked instead of emitting a diagnostic:\n{stderr}"
    );
    assert!(
        has_located_span(&stderr, expected_file),
        "[{name}] expected `{expected_file}:line:col` location in rendered diagnostic:\n{stderr}"
    );
    let lower = stderr.to_lowercase();
    for expected in expected_substrings {
        assert!(
            lower.contains(&expected.to_lowercase()),
            "[{name}] expected diagnostic containing `{expected}`, got:\n{stderr}"
        );
    }
    assert!(
        !out_bin.exists(),
        "[{name}] output binary `{}` must NOT be created after a compile error",
        out_bin.display()
    );
    assert!(
        !out_obj.exists(),
        "[{name}] object file `{}` must NOT be created after a compile error",
        out_obj.display()
    );
}

// ============================================================================
// 1. Calls, Labels, Trailing Closures, Control-Flow Braces & Constant Defaults
// ============================================================================

#[test]
fn reject_call_missing_label() {
    assert_compile_fails(
        "call_missing_label",
        r#"
func doTheThing(withCollection items: [Int]) -> Int {
    items.count
}

func main() {
    let _ = doTheThing([1, 2])
}
"#,
        &["withCollection:"],
    );
}

#[test]
fn reject_call_wrong_label() {
    assert_compile_fails(
        "call_wrong_label",
        r#"
func doTheThing(withCollection items: [Int]) -> Int {
    items.count
}

func main() {
    let _ = doTheThing(items: [1, 2])
}
"#,
        &["withCollection:"],
    );
}

#[test]
fn reject_call_unexpected_label_on_unlabeled_param() {
    assert_compile_fails(
        "call_unexpected_label",
        r#"
func contains(_ items: [Int], value: Int) -> Bool { true }

func main() {
    let _ = contains(items: [1], value: 1)
}
"#,
        &["unexpected argument label"],
    );
}

#[test]
fn reject_call_swapped_labels_and_swapped_copy_labels() {
    assert_compile_fails(
        "call_swapped_labels",
        r#"
func connect(host: String, port: Int) -> Int { port }

func main() {
    let _ = connect(port: 8080, host: "localhost")
}
"#,
        &["host:", "port:"],
    );

    assert_compile_fails(
        "copy_swapped_labels",
        r#"
struct User {
    let id: Int
    let name: String
    let active: Bool
}

func main() {
    let u = User(id: 1, name: "A", active: false)
    let _ = u.copy(active: true, name: "B")
}
"#,
        &["out of declaration order"],
    );
}

#[test]
fn reject_type_based_function_overload() {
    assert_compile_fails(
        "type_based_overload",
        r#"
func find(byID id: Int) -> Int { id }
func find(byID id: String) -> String { id }
"#,
        &["duplicate declaration of `find(byID:)`"],
    );
}

#[test]
fn reject_overlapping_default_arg_labels() {
    assert_compile_fails(
        "overlapping_default_args",
        r#"
func fetch(limit: Int = 10, offset: Int = 0) -> Int { limit + offset }
func fetch(limit: Int) -> Int { limit }
"#,
        &["overlaps with"],
    );
}

#[test]
fn reject_missing_second_trailing_closure_label() {
    assert_compile_fails(
        "missing_second_trailing_closure_label",
        r#"
func retry(_ work: () -> Int, when shouldRetry: (Int) -> Bool) -> Int {
    let v = work()
    let _ = shouldRetry(v)
    return v
}

func main() {
    let _ = retry { 42 } { _ in false }
}
"#,
        &["E0111", "label"],
    );
}

/// A closure after the parentheses fills the function field of a struct.
/// The labels inside the parentheses are still checked, and the error
/// points at the argument with the wrong one.
#[test]
fn reject_wrong_label_before_trailing_closure_of_struct_init() {
    assert_compile_fails(
        "struct_init_wrong_label_trailing_closure",
        r#"struct Step {
    let name: String
    let run: (Int) -> Int
}

func main() {
    let step = Step(title: "double") { n in n * 2 }
    print(step.run(2))
}
"#,
        &[
            "E0236",
            "expected argument label `name:`, found `title:`",
            "struct_init_wrong_label_trailing_closure.finch:7:21",
        ],
    );
}

/// `copy` takes no closure after its parentheses.
#[test]
fn reject_trailing_closure_of_copy() {
    assert_compile_fails(
        "struct_copy_trailing_closure",
        r#"struct Step {
    let name: String
    let run: (Int) -> Int
}

func main() {
    let step = Step(name: "double") { n in n * 2 }
    let other = step.copy(name: "triple") { n in n * 3 }
    print(other.run(2))
}
"#,
        &[
            "E0236",
            "`copy` requires labeled field arguments",
            "struct_copy_trailing_closure.finch:8:43",
        ],
    );
}

#[test]
fn reject_unparenthesized_trailing_closure_in_if_condition() {
    assert_compile_fails(
        "unparenthesized_trailing_closure_if",
        r#"
struct User { let active: Bool }

func check(_ users: [User]) {
    if users.contains { u in u.active } {
        print("found")
    }
}
"#,
        &["E0110", "parentheses"],
    );
}

#[test]
fn reject_non_constant_default_arg() {
    assert_compile_fails(
        "non_constant_default_arg",
        r#"
func runtimeFn() -> Int { 8080 }
func listen(port: Int = runtimeFn()) {}
"#,
        &["compile-time constant"],
    );
}

// ============================================================================
// 2. Types, Void, Never & Result vs Optional Errors
// ============================================================================

#[test]
fn reject_void_argument_to_int_add() {
    assert_compile_fails(
        "void_arg_to_add",
        r#"
func add(_ a: Int, _ b: Int) -> Int {
    return a + b
}

func main() {
    let answer = add(19, print(23))
    print(answer)
}
"#,
        &["expected `Int`, found `Void`"],
    );
}

#[test]
fn reject_missing_return_in_non_void_function() {
    assert_compile_fails(
        "missing_return",
        r#"
func choose(_ flag: Bool) -> Int {
    if flag {
        return 1
    }
}
"#,
        &["missing return"],
    );
}

#[test]
fn reject_bare_dot_ok_without_context() {
    assert_compile_fails(
        "bare_dot_ok",
        r#"
func main() {
    let x = .ok(42)
}
"#,
        &["without a contextual type"],
    );
}

#[test]
fn reject_optional_chaining_on_result() {
    assert_compile_fails(
        "result_optional_chaining",
        r#"
struct User { let name: String }
enum DbError { case failed }

func fetchUser() -> Result<User, DbError> { .err(.failed) }

func bad() -> Result<String, DbError> {
    return .ok(fetchUser()?.name ?? "")
}
"#,
        &["(expr?).name"],
    );
}

#[test]
fn reject_bare_question_mark_on_optional() {
    assert_compile_fails(
        "bare_qmark_on_optional",
        r#"
enum E { case fail }

func bad(_ opt: Int?) -> Result<Int, E> {
    let v = opt?
    return .ok(v)
}
"#,
        &["only propagates `Result<T, E>`, not optional"],
    );
}

#[test]
fn reject_implicit_ok_return_wrapping() {
    assert_compile_fails(
        "implicit_ok_wrapping",
        r#"
enum DbError { case failed }

func bad() -> Result<String, DbError> {
    return "Ada"
}
"#,
        &["does not implicitly wrap values in `.ok(...)`"],
    );
}

#[test]
fn reject_assigning_optional_chain_directly_to_string() {
    assert_compile_fails(
        "optional_chain_to_string",
        r#"
struct User { let nickname: String? }

func bad(_ user: User?) -> String {
    let name: String = user?.nickname
    return name
}
"#,
        &["expected `String`, found `String?`"],
    );
}

#[test]
fn reject_constructing_never() {
    assert_compile_fails(
        "construct_never",
        r#"
func main() {
    let _ = Never()
}
"#,
        &["`Never` has no cases"],
    );
}

#[test]
fn reject_err_void_on_result_never() {
    assert_compile_fails(
        "err_void_on_result_never",
        r#"
func main() {
    let _: Result<Int, Never> = .err(())
}
"#,
        &["expected `Never`, found `Void`"],
    );
}

// ============================================================================
// 3. Match, Guard & Definite Initialization
// ============================================================================

#[test]
fn reject_non_exhaustive_match_missing_stale() {
    assert_compile_fails(
        "match_missing_stale",
        r#"
enum Lookup<T> {
    case found(T)
    case absent
    case stale(T, Int)
}

func usable(_ item: Lookup<Int>) -> Int? {
    match item {
        case let .found(v) => .some(v)
        case .absent => nil
    }
}
"#,
        &[".stale(_, _)"],
    );
}

#[test]
fn reject_non_exhaustive_match_missing_outcome_unknown() {
    assert_compile_fails(
        "match_missing_outcome_unknown",
        r#"
func handle(_ r: Result<Int, ServiceError>) -> Int {
    match r {
        case let .ok(v) => v
        case .err(.closed) => 0
        case .err(.unavailable) => 0
    }
}
"#,
        &["outcomeUnknown"],
    );
}

#[test]
fn reject_unreachable_match_arm() {
    assert_compile_fails(
        "unreachable_match_arm",
        r#"
func bad(_ flag: Bool) -> Int {
    match flag {
        case _ => 1
        case true => 2
    }
}
"#,
        &["unreachable match arm"],
    );
}

/// These three compiled before. The first two read a payload that was not
/// there (a pointer printed as an `Int`, and 0) and the third trapped.
#[test]
fn reject_let_pattern_that_can_fail() {
    assert_compile_fails(
        "let_ok_of_result",
        r#"
func main() {
    let r: Result<Int, String> = .err("bad")
    let .ok(v) = r
    print(f"{v}")
}
"#,
        &[
            "error[E0312]: `let` pattern does not match `.err(_)`",
            "let_ok_of_result.finch:4:9",
            "missing case `.err(_)`",
            "`guard case let`",
            "`match`",
        ],
    );
    assert_compile_fails(
        "var_some_of_optional",
        r#"
func main() {
    let opt: Int? = nil
    var .some(x) = opt
    x += 1
    print(f"{x}")
}
"#,
        &[
            "error[E0312]: `var` pattern does not match `.none`",
            "var_some_of_optional.finch:4:9",
            "`guard let`",
        ],
    );
    assert_compile_fails(
        "let_literal",
        r#"
func main() {
    let n = 2
    let 1 = n
    print("after")
}
"#,
        &[
            "error[E0312]: `let` pattern does not match every `Int`",
            "let_literal.finch:4:9",
            "this pattern can fail",
        ],
    );
}

#[test]
fn reject_for_pattern_that_can_fail() {
    assert_compile_fails(
        "for_ok_of_result",
        r#"
func main() {
    let results: [Result<Int, String>] = [.ok(1), .err("bad")]
    for .ok(item) in results {
        print(f"{item}")
    }
}
"#,
        &[
            "error[E0312]: `for` pattern does not match `.err(_)`",
            "for_ok_of_result.finch:4:9",
            "`if case let`",
        ],
    );
}

/// The payload of `Wrap.one` is declared as the associated type `S.Item`.
/// These compiled, because the cases under such a payload were not counted,
/// and then trapped or read a payload that was not there.
#[test]
fn reject_pattern_that_can_fail_under_an_associated_type_payload() {
    assert_compile_fails(
        "let_under_associated_type",
        r#"
trait Source { associatedtype Item
    func next() -> Self.Item }
enum Wrap<S: Source> { case one(S.Item) }
struct Ring { let n: Int }
impl Source for Ring { func next() -> Result<Int, String> { .err("bad") } }
func main() {
    let w: Wrap<Ring> = .one(.err("bad"))
    let .one(.ok(x)) = w
    print(f"{x}")
}
"#,
        &[
            "error[E0312]: `let` pattern does not match `.one(.err(_))`",
            "let_under_associated_type.finch:9:9",
            "missing case `.one(.err(_))`",
            "`guard case let`",
        ],
    );
    assert_compile_fails(
        "for_under_associated_type",
        r#"
trait Source { associatedtype Item
    func next() -> Self.Item }
enum Wrap<S: Source> { case one(S.Item) }
struct Ring { let n: Int }
impl Source for Ring { func next() -> Int? { nil } }
func main() {
    let none: Int? = nil
    let ws: [Wrap<Ring>] = [.one(none)]
    for .one(.some(x)) in ws { print(f"for {x}") }
    print("after")
}
"#,
        &[
            "error[E0312]: `for` pattern does not match `.one(.none)`",
            "for_under_associated_type.finch:10:9",
            "`if case let`",
        ],
    );
    assert_compile_fails(
        "let_under_where_clause",
        r#"
trait Source { associatedtype Item
    func next() -> Self.Item }
enum Wrap<S: Source> { case one(S.Item) }
struct Ring { let n: Int }
impl Source for Ring { func next() -> Result<Int, String> { .err("bad") } }
func open<S: Source>(_ w: Wrap<S>) -> Int where S.Item == Result<Int, String> {
    let .one(.ok(x)) = w
    return x
}
func main() {
    let w: Wrap<Ring> = .one(.err("bad"))
    print(f"{open(w)}")
}
"#,
        &[
            "error[E0312]: `let` pattern does not match `.one(.err(_))`",
            "let_under_where_clause.finch:8:9",
        ],
    );
    assert_compile_fails(
        "match_under_associated_type",
        r#"
trait Source { associatedtype Item
    func next() -> Self.Item }
enum Wrap<S: Source> { case one(S.Item) }
struct Ring { let n: Int }
impl Source for Ring { func next() -> Result<Int, String> { .err("bad") } }
func main() {
    let w: Wrap<Ring> = .one(.err("bad"))
    let n = match w {
        case .one(.ok(x)) => x
    }
    print(f"{n}")
}
"#,
        &[
            "error[E0311]: non-exhaustive `match` on `Wrap<Ring>`: missing pattern `.one(.err(_))`",
            "match_under_associated_type.finch:9:13",
        ],
    );
}

#[test]
fn reject_guard_let_else_falling_through() {
    assert_compile_fails(
        "guard_let_fallthrough",
        r#"
func bad(_ score: Int?) -> Int {
    guard let score else {
        print("missing")
    }
    return score
}
"#,
        &["`guard` body may not fall through"],
    );
}

#[test]
fn reject_reading_uninitialized_var() {
    assert_compile_fails(
        "uninitialized_var_read",
        r#"
func bad(_ cond: Bool) -> Int {
    var x: Int
    if cond {
        x = 1
    }
    return x
}
"#,
        &["used before being initialized"],
    );
}

#[test]
fn reject_missing_field_init_on_if_branch_in_init() {
    assert_compile_fails(
        "missing_field_init_branch",
        r#"
pub struct RetryPolicy {
    let limit: Int
}

impl RetryPolicy {
    pub init(interactive: Bool) {
        if interactive {
            self.limit = 1
        }
    }
}
"#,
        &["without initializing stored field(s): limit"],
    );
}

#[test]
fn reject_double_write_to_local_let() {
    assert_compile_fails(
        "double_write_local_let",
        r#"
func bad() {
    let x = 1
    x = 2
}
"#,
        &["immutable"],
    );
}

#[test]
fn reject_double_write_to_let_field_with_declaration_default() {
    assert_compile_fails(
        "double_write_let_default_field",
        r#"
struct Policy {
    let limit: Int = 5
}

impl Policy {
    init() {
        self.limit = 3
    }
}
"#,
        &["already initialized by its declaration default"],
    );
}

#[test]
fn reject_outer_let_assigned_in_for_loop() {
    assert_compile_fails(
        "outer_let_in_for_loop",
        r#"
func bad(_ xs: [Int]) {
    let x: Int
    for n in xs {
        x = n
    }
}
"#,
        &["cannot assign to immutable `let` binding `x` more than once"],
    );
}

#[test]
fn reject_outer_let_assigned_in_while_loop() {
    assert_compile_fails(
        "outer_let_in_while_loop",
        r#"
func bad(_ cond: Bool) {
    let x: Int
    while cond {
        x = 1
    }
}
"#,
        &["cannot assign to immutable `let` binding `x` more than once"],
    );
}

#[test]
fn reject_escaping_partial_self_in_init() {
    assert_compile_fails(
        "escaping_partial_self",
        r#"
struct Box {
    let a: Int
    let b: Int
}

impl Box {
    func inspect() -> Int { self.a }

    init() {
        self.a = 1
        let _ = self.inspect()
        self.b = 2
    }
}
"#,
        &["before all stored fields are initialized"],
    );
}

#[test]
fn reject_standalone_pub_init() {
    assert_compile_fails(
        "standalone_pub_init",
        r#"
pub init() {}
"#,
        &["standalone `init` outside `impl`"],
    );
}

// ============================================================================
// 4. Mutability, Structs & Cross-Module Visibility
// ============================================================================

#[test]
fn reject_mutating_let_struct_path() {
    assert_compile_fails(
        "mutate_let_struct_path",
        r#"
struct Batch {
    let id: Int
    var samples: [Int]
}

func main() {
    let original = Batch(id: 1, samples: [1])
    original.samples = [2]
}
"#,
        &["immutable value path"],
    );
}

#[test]
fn reject_writing_to_let_field() {
    assert_compile_fails(
        "write_let_field",
        r#"
pub struct RetrySettings {
    pub let retries: Int = 3
}

func main() {
    var custom = RetrySettings(retries: 5)
    custom.retries = 7
}
"#,
        &["immutable"],
    );
}

#[test]
fn reject_mutating_struct_self() {
    assert_compile_fails(
        "mutate_struct_self",
        r#"
struct Counter {
    var count: Int
}

impl Counter {
    func bump() {
        self.count += 1
    }
}
"#,
        &["struct `self` is immutable"],
    );
}

#[test]
fn reject_calling_private_init_from_another_module() {
    let interval_mod = r#"
pub enum RangeError {
    case invalidRange
}

pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
"#;
    assert_project_compile_fails(
        "private_init_cross_module",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/geometry/interval.finch", interval_mod),
            (
                "src/main.finch",
                "import app.geometry\nfunc main() {\n    let _ = geometry.Interval(low: 9, high: 2)\n}\n",
            ),
        ],
        "",
        "main.finch",
        &["private"],
    );
}

#[test]
fn reject_calling_suppressed_copy_from_another_module() {
    let interval_mod = r#"
pub enum RangeError {
    case invalidRange
}

pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
"#;
    assert_project_compile_fails(
        "suppressed_copy_cross_module",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/geometry/interval.finch", interval_mod),
            (
                "src/main.finch",
                r#"
import app.geometry

func bad(_ iv: geometry.Interval) -> geometry.Interval {
    iv.copy(low: 9)
}
"#,
            ),
        ],
        "",
        "main.finch",
        &["copy"],
    );
}

#[test]
fn reject_passing_private_field_label_to_public_init_and_copy() {
    let ticket_mod = r#"
pub struct Ticket {
    pub let title: String
    let formatVersion: Int = 1
    var revision: Int = 0
}
"#;
    assert_project_compile_fails(
        "private_label_in_init",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/issues/ticket.finch", ticket_mod),
            (
                "src/main.finch",
                "import app.issues\nfunc main() {\n    let _ = issues.Ticket(title: \"x\", revision: 5)\n}\n",
            ),
        ],
        "",
        "main.finch",
        &["revision"],
    );

    assert_project_compile_fails(
        "private_label_in_copy",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/issues/ticket.finch", ticket_mod),
            (
                "src/main.finch",
                "import app.issues\nfunc main() {\n    let t = issues.Ticket(title: \"x\")\n    let _ = t.copy(revision: 5)\n}\n",
            ),
        ],
        "",
        "main.finch",
        &["revision"],
    );
}

#[test]
fn reject_inherent_impl_in_foreign_module() {
    let interval_mod = r#"
pub struct Interval {
    pub let low: Int
    pub let high: Int
}
"#;
    assert_project_compile_fails(
        "inherent_impl_foreign_module",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            ("src/geometry/interval.finch", interval_mod),
            (
                "src/main.finch",
                r#"
import app.geometry

typealias Span = geometry.Interval

impl Span {
    func width() -> Int { self.high - self.low }
}
"#,
            ),
        ],
        "",
        "main.finch",
        &["inherent `impl Interval` is only allowed in its defining module"],
    );
}

#[test]
fn reject_methods_on_timeout_error_outside_the_tasks_module() {
    assert_compile_fails(
        "timeout_error_method",
        r#"
impl<E> TimeoutError<E> {
    func isExpired() -> Bool { true }
}

func main() {}
"#,
        &["inherent `impl TimeoutError` is only allowed in its defining module"],
    );
}

#[test]
fn reject_assigning_to_read_only_computed_property() {
    assert_compile_fails(
        "assign_computed_property",
        r#"
struct Rect {
    let w: Int
    let h: Int
    var area: Int { self.w * self.h }
}

func main() {
    var r = Rect(w: 2, h: 3)
    r.area = 10
}
"#,
        &["read-only computed property"],
    );
}

#[test]
fn reject_string_integer_and_range_indexing() {
    assert_compile_fails(
        "string_int_index",
        r#"
func main() {
    let text = "cafe"
    let _ = text[0]
}
"#,
        &["cannot index `String`"],
    );

    assert_compile_fails(
        "string_range_index",
        r#"
func main() {
    let text = "cafe"
    let _ = text[0..<1]
}
"#,
        &["cannot index `String`"],
    );
}

#[test]
fn reject_dict_nil_assignment_on_non_optional_value() {
    assert_compile_fails(
        "dict_nil_on_int",
        r#"
func main() {
    var dict: [String: Int] = ["k": 1]
    dict["k"] = nil
}
"#,
        &["`nil` requires an optional type"],
    );
}

// ============================================================================
// 5. Traits, Generics, Associated Types, Coherence & Synthesis
// ============================================================================

#[test]
fn reject_type_keyword_in_trait_suggesting_associatedtype() {
    assert_compile_fails(
        "type_in_trait",
        r#"
trait Container {
    type Item
    func first() -> Item?
}
"#,
        &["associatedtype"],
    );
}

#[test]
fn reject_associatedtype_in_impl() {
    assert_compile_fails(
        "associatedtype_in_impl",
        r#"
trait Boxed {
    associatedtype Item
    func get() -> Item
}

struct NumBox { let v: Int }

impl Boxed for NumBox {
    associatedtype Item = Int
    func get() -> Int { self.v }
}
"#,
        &["explicit `associatedtype` bindings are not allowed in `impl` blocks"],
    );
}

#[test]
fn reject_conflicting_and_missing_associated_type_inference() {
    assert_compile_fails(
        "conflicting_assoc_type",
        r#"
trait Buffer {
    associatedtype Item
    func read() -> Item?
    func put(_ value: Item)
}

class BadBuf {
    var x: Int
}

impl Buffer for BadBuf {
    func read() -> Int? { .some(self.x) }
    func put(_ value: String) {}
}
"#,
        &["conflicting inferred types for associated type `Item`"],
    );

    assert_compile_fails(
        "missing_assoc_type",
        r#"
trait EmptyAssoc {
    associatedtype Item
    func peek() -> Item? { nil }
}

struct Box {}

impl EmptyAssoc for Box {}
"#,
        &["could not infer associated type `Item`"],
    );
}

#[test]
fn reject_direct_bound_and_param_equality_in_where() {
    assert_compile_fails(
        "where_direct_bound",
        r#"
trait Scored { func points() -> Int }
func f<T>(_ x: T) -> Int where T: Scored { x.points() }
"#,
        &["must be written inline"],
    );

    assert_compile_fails(
        "where_direct_equality",
        r#"
func same<T, U>(_ a: T, _ b: U) where T == U {}
"#,
        &["must involve an associated type"],
    );
}

#[test]
fn reject_mismatched_where_assoc_equality() {
    assert_compile_fails(
        "mismatched_where_assoc_eq",
        r#"
trait Sink {
    associatedtype Input
    func write(_ value: Input)
}

class IntCursor { var i: Int }
impl Cursor for IntCursor {
    func next() -> Int? { nil }
}

class StrSink { var last: String }
impl Sink for StrSink {
    func write(_ value: String) { self.last = value }
}

func drain<C: Cursor, D: Sink>(_ cursor: C, into sink: D) where C.Item == D.Input {
    while let item = cursor.next() {
        sink.write(item)
    }
}

func main() {
    drain(IntCursor(i: 0), into: StrSink(last: ""))
}
"#,
        &["`where` equality constraint not satisfied"],
    );
}

#[test]
fn reject_struct_implementing_cursor() {
    assert_compile_fails(
        "empty_cursor_struct",
        r#"
struct EmptyCursor {}

impl Cursor for EmptyCursor {
    func next() -> Int? { nil }
}
"#,
        &["only a `class` can implement the standard `Cursor` trait"],
    );
}

#[test]
fn reject_instance_method_for_static_trait_requirement() {
    assert_compile_fails(
        "instance_method_for_static_req",
        r#"
trait Parseable {
    static func parse(_ s: String) -> Int
}

struct Num {}

impl Parseable for Num {
    func parse(_ s: String) -> Int { 0 }
}
"#,
        &["is `static`, but implementation omits `static`"],
    );
}

#[test]
fn reject_any_cursor_next_and_any_decode() {
    assert_compile_fails(
        "any_cursor_next",
        r#"
func step(_ c: any Cursor) {
    let _ = c.next()
}
"#,
        &["erasure hides its associated type"],
    );

    assert_compile_fails(
        "any_decode_static_call",
        r#"
func bad<D: Decoder>(_ reader: D) {
    let _ = Decode.decode(from: reader)
}
"#,
        &["cannot call static trait method"],
    );
}

#[test]
fn reject_orphan_impl_foreign_trait_for_foreign_type() {
    assert_project_compile_fails(
        "orphan_foreign_impl",
        &[
            (
                "uuid_pkg/finch.toml",
                "[package]\nname = \"uuid_pkg\"\nversion = \"0.1.0\"\n",
            ),
            (
                "uuid_pkg/src/uuid.finch",
                "pub struct Id {\n    pub let text: String\n}\n",
            ),
            (
                "fmt_pkg/finch.toml",
                "[package]\nname = \"fmt_pkg\"\nversion = \"0.1.0\"\n",
            ),
            (
                "fmt_pkg/src/fmt.finch",
                "pub trait Serialize {\n    func toText() -> String\n}\n",
            ),
            (
                "app/finch.toml",
                r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
uuid_pkg = { path = "../uuid_pkg" }
fmt_pkg = { path = "../fmt_pkg" }
"#,
            ),
            (
                "app/src/main.finch",
                r#"
import uuid_pkg
import fmt_pkg

impl fmt_pkg.Serialize for uuid_pkg.Id {
    func toText() -> String { self.text }
}
"#,
            ),
        ],
        "app",
        "main.finch",
        &[
            "cannot implement foreign trait `Serialize` for foreign type `Id`",
            "local one-field `struct`",
        ],
    );

    // Also verify `typealias` preserves the original foreign nominal owner!
    assert_project_compile_fails(
        "orphan_foreign_impl_via_typealias",
        &[
            (
                "uuid_pkg/finch.toml",
                "[package]\nname = \"uuid_pkg\"\nversion = \"0.1.0\"\n",
            ),
            (
                "uuid_pkg/src/uuid.finch",
                "pub struct Id {\n    pub let text: String\n}\n",
            ),
            (
                "fmt_pkg/finch.toml",
                "[package]\nname = \"fmt_pkg\"\nversion = \"0.1.0\"\n",
            ),
            (
                "fmt_pkg/src/fmt.finch",
                "pub trait Serialize {\n    func toText() -> String\n}\n",
            ),
            (
                "app/finch.toml",
                r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
uuid_pkg = { path = "../uuid_pkg" }
fmt_pkg = { path = "../fmt_pkg" }
"#,
            ),
            (
                "app/src/main.finch",
                r#"
import uuid_pkg
import fmt_pkg

typealias LocalId = uuid_pkg.Id

impl fmt_pkg.Serialize for LocalId {
    func toText() -> String { self.text }
}
"#,
            ),
        ],
        "app",
        "main.finch",
        &[
            "cannot implement foreign trait `Serialize` for foreign type `Id`",
            "typealias",
        ],
    );
}

#[test]
fn reject_duplicate_synthesized_and_handwritten_impl_debug() {
    assert_project_compile_fails(
        "duplicate_synth_and_handwritten_debug",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/point.finch",
                "struct Point: Debug {\n    let x: Int\n}\n",
            ),
            (
                "src/debug.finch",
                "impl Debug for Point {\n    func debugDescription() -> String { \"pt\" }\n}\n",
            ),
        ],
        "",
        "debug.finch",
        &["conflicting implementations of trait `Debug`"],
    );
}

#[test]
fn reject_unsupported_synthesized_trait() {
    assert_compile_fails(
        "unsupported_synth_trait",
        r#"
trait Scored {
    func points() -> Int
}

struct Bonus: Scored {
    let amount: Int
}
"#,
        &["does not support compiler synthesis"],
    );
}

#[test]
fn reject_synthesized_decode_on_private_field_or_explicit_init() {
    assert_compile_fails(
        "decode_private_default_field",
        r#"
pub struct Issue: Decode {
    pub let title: String
    var revision: Int = 0
}
"#,
        &["revision"],
    );

    assert_compile_fails(
        "decode_private_field_port",
        r#"
pub struct Port: Decode {
    let value: Int
}
"#,
        &["value"],
    );

    assert_compile_fails(
        "decode_explicit_init",
        r#"
pub struct Port: Decode {
    pub let value: Int
}

impl Port {
    init(value: Int) {
        self.value = value
    }
}
"#,
        &["explicit initializer suppresses memberwise construction"],
    );
}

#[test]
fn reject_synthesized_encode_missing_field_conformance() {
    assert_compile_fails(
        "encode_missing_field_conformance",
        r#"
struct AccessToken {
    let raw: String
}

impl Debug for AccessToken {
    func debugDescription() -> String { "<redacted>" }
}

struct User: Encode, Debug {
    let userID: Int
    let token: AccessToken
}
"#,
        &["stored field `token`"],
    );
}

#[test]
fn reject_secret_as_text_json_or_an_equality_operand() {
    for (name, body, expected) in [
        (
            "secret_in_text",
            r#"let token = mem.Secret("tok_1")
    print(f"token {token}")"#,
            "`Secret<String>` requires `Display`",
        ),
        (
            "secret_as_string_attribute",
            r#"let token = mem.Secret("tok_1")
    print(log.Attr.str("token", token))"#,
            "expected `String`, found `Secret<String>`",
        ),
        (
            "secret_encoded",
            r#"let token = mem.Secret("tok_1")
    print(json.encode(token).unwrapOr(""))"#,
            "Encode",
        ),
        (
            "secret_compared",
            r#"let token = mem.Secret("tok_1")
    print(token == mem.Secret("tok_1"))"#,
            "Equatable",
        ),
        (
            "secret_as_key",
            r#"let seen = Set.from([mem.Secret("tok_1")])
    print(seen.count)"#,
            "Hashable",
        ),
        (
            "secret_of_task_local_value",
            r#"let secret = mem.Secret(Local())
    print(needsSend(secret))"#,
            "Send",
        ),
    ] {
        let source = format!(
            "import json\nimport log\nimport mem\n\nclass Local {{ var n: Int = 0 }}\n\n\
             func needsSend<T: Send>(_ value: T) -> Int {{\n    let _ = value\n    return 1\n}}\n\n\
             func main() {{\n    {body}\n}}\n"
        );
        assert_compile_fails(name, &source, &[expected]);
    }

    assert_compile_fails(
        "secret_field_encoded",
        r#"
import mem

struct Login: Encode {
    let user: String
    let password: mem.Secret<String>
}
"#,
        &["stored field `password`", "does not conform to `Encode`"],
    );
}

// ============================================================================
// 6. Closures, Isolation, Resources, Weak, Drop, Scoped & Module State
// ============================================================================

#[test]
fn reject_captured_var_write_in_par_each_spawn_and_service_call() {
    assert_compile_fails(
        "captured_var_par_each",
        r#"
func bad(_ values: [Int]) {
    var total = 0
    values.parEach(limit: 4) { value in
        total += value
    }
}
"#,
        &["cannot write to captured `var total`"],
    );

    assert_compile_fails(
        "captured_var_scope_spawn",
        r#"
func bad() {
    var count = 0
    withScope { scope in
        scope.spawn {
            count += 1
        }
    }
}
"#,
        &["cannot write to captured `var count`"],
    );

    assert_compile_fails(
        "captured_var_service_call",
        r#"
class ProfileCache { var count: Int }

func bad(_ owner: Service<ProfileCache>) {
    var hits = 0
    let _ = owner.call { cache in
        hits += 1
        return cache.count
    }
}
"#,
        &["cannot write to captured `var hits`"],
    );
}

#[test]
fn reject_captured_var_write_through_forwarding_helper() {
    assert_compile_fails(
        "captured_var_forwarding_distribute",
        r#"
func distribute(_ values: [Int], _ work: (Int) -> Void) {
    values.parEach(limit: 4) { value in
        work(value)
    }
}

func bad(_ values: [Int]) {
    var total = 0
    distribute(values) { value in
        total += value
    }
}
"#,
        &["cannot write to captured `var total`"],
    );
}

#[test]
fn reject_stored_mutable_closure_sharing_pair_counter() {
    assert_compile_fails(
        "pair_counter_stored_closure",
        r#"
struct Job {
    let run: () -> Int
}

func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}

func execute(_ job: Job) -> Int { job.run() }

func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}

func main() {
    let counter = Job(run: makeCounter())
    let _ = pair(counter)
}
"#,
        &["cannot share `counter` across tasks"],
    );
}

#[test]
fn reject_generic_send_bound_on_struct_with_function_field() {
    assert_compile_fails(
        "identity_send_on_fn_field_struct",
        r#"
struct Job {
    let run: () -> Int
}

func identity<T: Send>(_ value: T) -> T { value }

func main() {
    let answer = 42
    let fixed = Job(run: { answer })
    let _ = identity(fixed)
}
"#,
        &["does not conform to `Send`"],
    );
}

#[test]
fn reject_consuming_move_capture_in_twice() {
    assert_compile_fails(
        "consuming_move_twice",
        r#"
class Scratch { var bytes: [Int] }
func process(_ buffer: Scratch) {}

func twice(_ work: () -> Void) {
    work()
    work()
}

func main() {
    let buffer = Scratch(bytes: [10])
    twice { process(move buffer) }
}
"#,
        &["may be invoked more than once"],
    );
}

#[test]
fn reject_reading_sender_alias_after_move() {
    // 1. Direct alias read after transfer
    assert_compile_fails(
        "move_direct_alias",
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}

func bad() {
    let a = Buffer(bytes: [1])
    let alias = a
    consume(move a)
    print(alias.bytes.count)
}
"#,
        &["cannot use `alias` after its region was transferred"],
    );

    // 2. Alias inside enum `Job.pending(buf)`
    assert_compile_fails(
        "move_enum_alias",
        r#"
class Buffer { var bytes: [Int] }
enum Job {
    case pending(Buffer)
    case finished(Int)
}

func submit(_ queue: Channel<Job>) -> Result<Void, SendError> {
    let buf = Buffer(bytes: [1])
    let job = Job.pending(buf)
    let res = queue.send(move job)
    print(buf.bytes.count)
    return res
}
"#,
        &["cannot use `buf` after its region was transferred"],
    );

    // 3. Conditional `if` branch transfer
    assert_compile_fails(
        "move_conditional_branch",
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}

func bad(_ flag: Bool) {
    let buf = Buffer(bytes: [1])
    if flag {
        consume(move buf)
    }
    print(buf.bytes.count)
}
"#,
        &["cannot use `buf` after its region was transferred"],
    );
}

#[test]
fn reject_sharing_task_local_class_across_par_let_and_service_call() {
    assert_compile_fails(
        "share_class_par_let",
        r#"
class Box { var n: Int }
func read(_ b: Box) -> Int { b.n }

func bad() -> Int {
    let box = Box(n: 42)
    par let a = read(box)
    par let b = read(box)
    return a + b
}
"#,
        &["cannot share `box` across tasks"],
    );

    assert_compile_fails(
        "share_class_service_call",
        r#"
class ProfileCache { var count: Int }
class LocalConn { var id: Int }

func bad(_ owner: Service<ProfileCache>, _ conn: LocalConn) {
    let _ = owner.call { cache in
        let _ = conn.id
        return cache.count
    }
}
"#,
        &["task-local"],
    );
}

#[test]
fn reject_escaping_scope() {
    assert_compile_fails(
        "escaping_scope",
        r#"
func bad() -> Scope {
    withScope { scope in
        return scope
    }
}
"#,
        &["`Scope` cannot escape"],
    );
}

#[test]
fn reject_freestanding_spawn() {
    assert_compile_fails(
        "freestanding_spawn",
        r#"
func main() {
    spawn { print(1) }
}
"#,
        &["freestanding `spawn` is not allowed"],
    );
}

#[test]
fn reject_cursor_without_in_scope() {
    assert_compile_fails(
        "cursor_without_in_scope",
        r#"
struct Updates { let items: [Int] }
class UpdateCursor { var i: Int }
impl Cursor for UpdateCursor { func next() -> Int? { nil } }
impl Iterable for Updates {
    func cursor(in scope: Scope) -> UpdateCursor { UpdateCursor(i: 0) }
}

func main() {
    let updates = Updates(items: [1])
    withScope { scope in
        let _ = updates.cursor()
    }
}
"#,
        &["missing required argument `in:`"],
    );
}

#[test]
fn reject_invalid_weak_var_declarations() {
    // Non-class optional
    assert_compile_fails(
        "weak_non_class",
        "class Bad { weak var count: Int? }\n",
        &["optional class type"],
    );

    // Non-optional class
    assert_compile_fails(
        "weak_non_optional",
        "class Node { weak var parent: Node }\n",
        &["optional class type"],
    );

    // Struct property
    assert_compile_fails(
        "weak_on_struct",
        "class Node {}\nstruct Bad { weak var n: Node? }\n",
        &["only allowed on `class`"],
    );

    // Parameter type signature
    assert_compile_fails(
        "weak_in_param",
        "class Node {}\nfunc show(_ node: weak Node) {}\n",
        &["`weak` is not allowed in type signatures"],
    );
}

#[test]
fn reject_drop_on_struct_cyclic_class_and_foreign_module() {
    // Drop on struct
    assert_compile_fails(
        "drop_on_struct",
        r#"
struct Token { let id: Int }
impl Drop for Token {
    func drop() {}
}
"#,
        &["only a `class` can implement `Drop`"],
    );

    // Drop on cyclic class
    assert_compile_fails(
        "drop_on_cyclic_class",
        r#"
class Ring {
    var next: Ring?
}
impl Drop for Ring {
    func drop() {}
}
"#,
        &["strong reference cycle"],
    );

    // Drop in foreign module
    assert_project_compile_fails(
        "drop_in_foreign_module",
        &[
            (
                "finch.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
            ),
            (
                "src/res/handle.finch",
                "pub class Handle { pub var id: Int }\n",
            ),
            (
                "src/main.finch",
                "import app.res\nimpl Drop for res.Handle {\n    func drop() {}\n}\n",
            ),
        ],
        "",
        "main.finch",
        &["only be implemented in its defining module"],
    );
}

#[test]
fn reject_direct_drop_call() {
    assert_compile_fails(
        "direct_drop_call",
        r#"
class Sub { var active: Bool }
impl Drop for Sub {
    func drop() { self.active = false }
}

func main() {
    let s = Sub(active: true)
    s.drop()
}
"#,
        &["only be invoked by the runtime"],
    );
}

#[test]
fn reject_self_resurrection_in_drop() {
    assert_compile_fails(
        "drop_self_resurrection",
        r#"
class Sub { var active: Bool }
func save(_ s: Sub) {}

impl Drop for Sub {
    func drop() {
        save(self)
    }
}
"#,
        &["resurrection of dying `self`"],
    );
}

#[test]
fn reject_parking_spawning_and_open_trait_in_scoped_on_exit() {
    // Parking in `onExit`
    assert_compile_fails(
        "on_exit_parking",
        r#"
import tasks
import time

func flush() { tasks.sleep(time.Duration.milliseconds(10)) }

func bad() {
    scoped {
        assert(true)
    } onExit: {
        flush()
    }
}
"#,
        &["can suspend/park"],
    );

    // Spawning in `onExit`
    assert_compile_fails(
        "on_exit_spawning",
        r#"
func bad() {
    scoped {
        assert(true)
    } onExit: {
        withScope { scope in
            assert(true)
        }
    }
}
"#,
        &["cannot spawn child tasks"],
    );

    // Open trait call in `onExit`
    assert_compile_fails(
        "on_exit_open_trait",
        r#"
trait Finishable { func finish() }

func run<T: Finishable>(_ item: T) {
    scoped {
        assert(true)
    } onExit: {
        item.finish()
    }
}
"#,
        &["unverified target"],
    );
}

#[test]
fn reject_indirect_scoped_with_parking_exit_and_parking_in_drop() {
    assert_compile_fails(
        "indirect_scoped_parking",
        r#"
func waitForEvent() { print("wait") }

func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { waitForEvent() })
}

func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
}
"#,
        &["can suspend/park"],
    );

    assert_compile_fails(
        "parking_in_drop",
        r#"
class Sub { var active: Bool }
impl Drop for Sub {
    func drop() {
        print("dropping")
    }
}
"#,
        &["can suspend/park"],
    );
}

#[test]
fn reject_scoped_acquire_eager_void_call() {
    assert_compile_fails(
        "scoped_acquire_void",
        r#"
func bad(_ gate: Semaphore) {
    scoped(acquire: gate.acquire()) {
        assert(true)
    } onExit: {
        gate.release()
    }
}
"#,
        &["expected `() -> R`, found `Void`"],
    );
}

#[test]
fn reject_module_var_and_module_let_class_or_mutex() {
    assert_compile_fails(
        "module_var",
        "var count = 0\n",
        &["module-level `var count` is forbidden"],
    );

    assert_compile_fails(
        "module_let_class",
        "class Cache { var n: Int }\nlet c = Cache(n: 0)\n",
        &["cannot store task-local type"],
    );

    assert_compile_fails(
        "module_let_mutex",
        "let seats = Mutex(20)\n",
        &["cannot store a `Mutex`"],
    );
}
