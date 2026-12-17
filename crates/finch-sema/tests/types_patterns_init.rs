//! TDD tests for bidirectional type inference, constant expression evaluation,
//! contextual enum inference, `Never`, optional chaining vs `Result` `?`,
//! immutability, collections/strings, Maranget exhaustiveness, and definite init.

use finch_sema::check_source;

fn assert_ok(src: &str) {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
}

fn assert_reject(src: &str, expected_substr: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection containing `{expected_substr}`, but program passed!"
    );
    let combined: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let mut s = d.message.clone();
            for l in &d.labels {
                if let Some(m) = &l.message {
                    s.push(' ');
                    s.push_str(m);
                }
            }
            for h in &d.suggestions {
                s.push(' ');
                s.push_str(&h.message);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined
            .to_lowercase()
            .contains(&expected_substr.to_lowercase()),
        "expected diagnostic containing `{expected_substr}`, got:\n{combined}"
    );
}

#[test]
fn constant_defaults_accepted_and_runtime_or_overflow_defaults_rejected() {
    assert_ok(
        r#"
let batchSize = 8 * 4

func fetch(limit: Int = batchSize) -> Int { limit }

func main() {
    print(fetch())
    print(fetch(limit: 10))
}
"#,
    );

    assert_reject(
        r#"
func readPort() -> Int { 8080 }
func listen(port: Int = readPort()) {}
"#,
        "compile-time constant",
    );

    assert_reject(
        r#"
func bad(x: Int8 = 127 + 1) {}
"#,
        "overflows `Int8`",
    );
}

#[test]
fn contextual_enum_inference_and_serve_error_propagation() {
    assert_ok(
        r#"
class ProfileCache {
    var count: Int
}

func startCaches(
    in scope: Scope,
    first: Service<ProfileCache>,
    second: Service<ProfileCache>
) -> Result<Void, StartupError<Never>> {
    scope.serve(first) { .ok(ProfileCache(count: 0)) }?
    scope.serve(second) { .ok(ProfileCache(count: 0)) }?
    return .ok(())
}
"#,
    );

    // Reject bare `.ok(42)` without contextual type
    assert_reject(
        r#"
func main() {
    let answer = .ok(42)
}
"#,
        "without a contextual type",
    );

    // Reject unannotated `let ready = scope.serve(owner) { .ok(ProfileCache()) }`
    assert_reject(
        r#"
class ProfileCache {
    var count: Int
}
func run(_ scope: Scope, _ owner: Service<ProfileCache>) {
    let ready = scope.serve(owner) { .ok(ProfileCache(count: 0)) }
}
"#,
        "cannot infer generic type parameter `E`",
    );
}

#[test]
fn never_empty_enum_rules() {
    assert_ok(
        r#"
func sendIt<T: Send>(_ v: T) {}

func main() {
    let answer: Result<Int, Never> = .ok(42)
    let missing: Result<Int, Void> = .err(())
    sendIt(answer)
}
"#,
    );

    // Reject `Never()`
    assert_reject("func main() { let n = Never() }\n", "`Never` has no cases");

    // Reject `.err(())` for `Result<Int, Never>`
    assert_reject(
        "func main() { let x: Result<Int, Never> = .err(()) }\n",
        "expected `Never`, found `Void`",
    );

    // Reject returning normally from `-> Never`
    assert_reject(
        "func halt() -> Never { return () }\n",
        "cannot return normally from a function returning `Never`",
    );
}

#[test]
fn optional_chaining_flattening_and_strict_result_separation() {
    assert_ok(
        r#"
struct User {
    let name: String
    let nickname: String?
    let deep: String??
}

enum DbError {
    case failed
}

func fetchUser() -> Result<User, DbError> {
    .ok(User(name: "Ada", nickname: .some("A"), deep: .some(nil)))
}

func displayName(_ user: User?) -> String {
    let a: String? = user?.name
    let b: String? = user?.nickname
    let c: String?? = user?.deep
    return b ?? "Guest"
}

func userName() -> Result<String, DbError> {
    return .ok((fetchUser()?).name)
}
"#,
    );

    // Reject `let name: String = user?.nickname`
    assert_reject(
        r#"
struct User { let nickname: String? }
func f(_ user: User?) -> String {
    let name: String = user?.nickname
    return name
}
"#,
        "expected `String`, found `String?`",
    );

    // Reject `fetchUser()?.name` on `Result` with `(fetchUser()?).name` suggestion!
    assert_reject(
        r#"
struct User { let name: String }
enum DbError { case failed }
func fetchUser() -> Result<User, DbError> { .err(.failed) }
func bad() -> Result<String, DbError> {
    return .ok(fetchUser()?.name ?? "")
}
"#,
        "(expr?).name",
    );

    // Reject bare `opt?` on optional
    assert_reject(
        r#"
enum E { case fail }
func bad(_ x: Int?) -> Result<Int, E> {
    let v = x?
    return .ok(v)
}
"#,
        "only propagates `Result<T, E>`, not optional",
    );

    // Reject implicit `.ok` wrapping
    assert_reject(
        r#"
enum DbError { case failed }
func bad() -> Result<String, DbError> {
    return "Ada"
}
"#,
        "does not implicitly wrap values in `.ok(...)`",
    );

    // Reject mismatched error types in `Result.andThen`
    assert_reject(
        r#"
enum ParseError { case bad }
enum ImportError { case invalid }
func parse(_ s: String) -> Result<Int, ParseError> { .ok(1) }
func validate(_ n: Int) -> Result<Int, ImportError> { .ok(n) }
func bad(_ s: String) -> Result<Int, ImportError> {
    parse(s).andThen { n in validate(n) }
}
"#,
        "expected `(Int) -> Result<Int, ParseError>`, found `(Int) -> Result<Int, ImportError>`",
    );
}

#[test]
fn immutability_dictionary_writes_strings_and_for_scope() {
    assert_ok(
        r#"
struct Batch {
    let id: Int
    var samples: [Int]
}

class Counter {
    var count: Int
}

func main() {
    let original = Batch(id: 7, samples: [10, 20])
    var edited = original
    edited.samples = edited.samples.appending(30)

    let c = Counter(count: 0)
    c.count = 1

    var optScores: [String: Int?] = [:]
    optScores["Ada"] = .some(42)
    optScores["Ada"] = nil
    let looked: Int?? = optScores["Ada"]

    let text = "hello"
    let b: UInt8 = text.utf8[0]
    let sl: String? = text.slice(utf8: 0..<2)
    let brightness: UInt8 = 240
    let clamped: UInt8 = brightness.saturatingAdd(30)
}
"#,
    );

    // Reject `let` value-path mutation `original.samples = ...`
    assert_reject(
        r#"
struct Batch { let id: Int; var samples: [Int] }
func main() {
    let original = Batch(id: 1, samples: [1])
    original.samples = [2]
}
"#,
        "immutable value path",
    );

    // Reject struct `self` mutation inside method
    assert_reject(
        r#"
struct Counter { var count: Int }
impl Counter {
    func bump() {
        self.count += 1
    }
}
"#,
        "struct `self` is immutable",
    );

    // Reject writing to computed property
    assert_reject(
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
        "read-only computed property",
    );

    // Reject `counts["Ada"] = nil` on non-optional `[String: Int]`
    assert_reject(
        r#"
func main() {
    var counts: [String: Int] = ["Ada": 1]
    counts["Ada"] = nil
}
"#,
        "`nil` requires an optional type",
    );

    // Reject integer and range indexing on `String`
    assert_reject(
        r#"
func main() {
    let text = "cafe"
    let c = text[0]
}
"#,
        "cannot index `String`",
    );

    // Reject mixed integer widths (`UInt8` + `Int`)
    assert_reject(
        r#"
func bad(_ x: Int) {
    let b: UInt8 = 240
    let _ = b.saturatingAdd(x)
}
"#,
        "expected `UInt8`, found `Int`",
    );

    // Reject `source.cursor()` even inside `withScope` (`for` is the ONLY implicit scope supplier!)
    assert_reject(
        r#"
struct Scores { let xs: [Int] }
class ScoreCursor { var i: Int }
impl Cursor for ScoreCursor { func next() -> Int? { nil } }
impl Iterable for Scores {
    func cursor(in scope: Scope) -> ScoreCursor { ScoreCursor(i: 0) }
}
func main() {
    let s = Scores(xs: [1])
    withScope { scope in
        let c = s.cursor()
    }
}
"#,
        "missing required argument `in:`",
    );
}

#[test]
fn maranget_exhaustiveness_nested_enums_never_and_unreachable_arms() {
    // Complete nested `Result<Int?, DbError>` and empty `Never` match: ACCEPT
    assert_ok(
        r#"
enum DbError { case failed }

func describe(_ r: Result<Int?, DbError>) -> String {
    match r {
        case let .ok(.some(n)) => "\(n)"
        case .ok(.none) => "Guest"
        case let .err(_) => "err"
    }
}

func absurd(_ n: Never) -> Int {
    match n {}
}
"#,
    );

    // Missing `.stale(_, _)` in `Lookup<Int>`: REJECT with concrete witness!
    assert_reject(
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
        ".stale(_, _)",
    );

    // Missing `.err(.outcomeUnknown)` in `Result<Int, ServiceError>`: REJECT!
    assert_reject(
        r#"
func handle(_ r: Result<Int, ServiceError>) -> Int {
    match r {
        case let .ok(v) => v
        case .err(.closed) => 0
        case .err(.unavailable) => 0
    }
}
"#,
        "outcomeUnknown",
    );

    // Unreachable arm after wildcard: REJECT!
    assert_reject(
        r#"
func bad(_ b: Bool) -> Int {
    match b {
        case _ => 1
        case true => 2
    }
}
"#,
        "unreachable match arm",
    );

    // Open domain `Int` without wildcard: REJECT!
    assert_reject(
        r#"
func bad(_ x: Int) -> Int {
    match x {
        case 0 => 1
        case 1 => 2
    }
}
"#,
        "non-exhaustive `match`",
    );
}

#[test]
fn definite_initialization_let_once_init_fields_partial_self_and_guard() {
    // Valid `RetryPolicy` initializing `let limit` once on both branches: ACCEPT
    assert_ok(
        r#"
pub struct RetryPolicy {
    let limit: Int
}
impl RetryPolicy {
    pub init(interactive: Bool) {
        if interactive {
            self.limit = 1
        } else {
            self.limit = 5
        }
    }
}
"#,
    );

    // Missing `else` branch leaves `self.limit` uninitialized: REJECT
    assert_reject(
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
        "without initializing stored field(s): limit",
    );

    // Reassigning `let` field that ALREADY has a declaration default in explicit `init`: REJECT!
    assert_reject(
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
        "already initialized by its declaration default",
    );

    // Optional field without `= nil` must be initialized in explicit `init`: REJECT!
    assert_reject(
        r#"
struct Holder {
    let tag: String?
}
impl Holder {
    init() {}
}
"#,
        "without initializing stored field(s): tag",
    );

    // Escaping partially initialized `self` in `init`: REJECT!
    assert_reject(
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
        "before all stored fields are initialized",
    );

    // Reading uninitialized local `var`: REJECT!
    assert_reject(
        r#"
func bad(_ cond: Bool) -> Int {
    var x: Int
    if cond {
        x = 1
    }
    return x
}
"#,
        "used before being initialized",
    );

    // `guard ... else` falling through: REJECT!
    assert_reject(
        r#"
func bad(_ score: Int?) -> Int {
    guard let score else {
        print("missing")
    }
    return score
}
"#,
        "`guard` body may not fall through",
    );

    // Missing return in non-`Void` function: REJECT!
    assert_reject(
        r#"
func bad(_ flag: Bool) -> Int {
    if flag {
        return 1
    }
}
"#,
        "missing return",
    );
}
