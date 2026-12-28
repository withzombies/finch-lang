//! TDD tests for bidirectional type inference, constant expression evaluation,
//! contextual enum inference, `Never`, optional chaining vs `Result` `?`,
//! immutability, collections/strings, Maranget exhaustiveness, and definite init.

use finch_sema::check_source;

fn assert_ok(src: &str) -> finch_sema::SemaOutput {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
    out
}

fn assert_fully_inferred(sema: &finch_sema::SemaOutput) {
    for function in &sema.package.modules[&sema.package.root_module].functions {
        for local in &function.locals {
            assert!(!local.ty.contains_infer(), "{local:?}");
        }
        if let Some(body) = &function.body {
            finch_sema::visit::visit_block(body, &mut |expr: &finch_sema::HirExpr| {
                assert!(!expr.ty.contains_infer(), "{expr:?}");
                true
            });
        }
    }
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
fn array_addition_needs_an_array_of_the_same_type_on_both_sides() {
    for (expression, code, part, help) in [
        ("a + 3", "E0356", "3", Some("[value]")),
        ("a += 3", "E0331", "3", Some("[value]")),
        ("a + (1...3)", "E0356", "(1...3)", None),
        ("a + invalid", "E0356", "invalid", None),
        ("a += invalid", "E0331", "invalid", None),
    ] {
        let source = format!("func f() {{ var a = [1]; let invalid = [true]; {expression} }}");
        let out = check_source("arrays.finch", &source);
        let diagnostics = out.diagnostics.diagnostics();
        assert_eq!(out.diagnostics.error_count(), 1, "{diagnostics:?}");
        let error = diagnostics
            .iter()
            .find(|d| d.is_error())
            .expect("one error");
        assert!(error.message.contains("joins two arrays"), "{error:?}");
        assert_eq!(error.code.map(|c| c.to_string()).as_deref(), Some(code));
        let marked = error.primary_span().and_then(|s| source.get(s.range()));
        assert_eq!(marked, Some(part), "{expression}");
        assert_eq!(
            error
                .suggestions
                .iter()
                .any(|s| help.is_some_and(|h| s.message.contains(h))),
            help.is_some(),
            "{error:?}"
        );
    }
    assert_ok(
        "func f() { var a = [1]; a += [2]; a = a + a + []; let b = [] + a; let c: [Int] = [] + [] }",
    );
    assert_reject("func f() { let c = [] + [] }", "cannot infer element type");
    assert_reject("func f() { let a = [1]; let b = a - a }", "not defined for");
    assert_reject(
        "func f() { var rooms: [String: [Int]] = [:]; rooms[\"a\"] += [1] }",
        "reads an optional value",
    );
    for stmt in ["let _ = a + [true]", "a += [true]"] {
        let source = format!("func f() {{ var a = [1]; {stmt} }}");
        let out = check_source("arrays.finch", &source);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(out.diagnostics.error_count(), 1, "{errors:?}");
        assert!(errors.iter().any(|d| d.message.contains("array element")));
    }
    assert_reject(
        "func f() { let _ = true + false }",
        "not defined for `Bool`",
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
fn propagation_refines_a_generic_result_from_the_argument() {
    assert_ok(
        r#"
import tasks

func price() -> Result<Int, String> { .ok(42) }
func relay<T>(_ body: () -> T) -> T { body() }
func identity<T>(_ value: T) -> T { value }

func main() -> Result<Void, String> {
    let pooled = tasks.withPool(limit: 2) { price() }?
    let contextual = relay { .ok(41) }?
    let direct = identity(price())?
    let literal = identity(.ok(42))?
    par let child = relay { price() }?
    precondition(pooled == 42)
    precondition(contextual < pooled)
    precondition(direct == child && direct == literal)
    return .ok(())
}
"#,
    );
}

#[test]
fn inferred_result_uses_all_return_paths_and_joins() {
    let sema = assert_ok(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func choose<T>(_ a: T, _ b: T) -> T { b }
func first<T>(_ a: () -> T, _ b: () -> T) -> T { a() }
func sum(_ fail: Bool) -> Result<Int, String> {
    let a = relay {
        if fail { return .err("early") }
        return .ok(10)
    }?
    let b = relay {
        if fail { .err("conditional") } else { .ok(11) }
    }?
    let c = relay {
        match fail {
            case true => .err("match")
            case false => .ok(12)
        }
    }?
    let d = relay {
        if fail { return .err("mixed") } else { .ok(13) }
    }?
    let e = relay {
        if !fail { return .ok(14) } else { .err("mixed") }
    }?
    let f = choose(.err("earlier"), .ok(15))?
    let g = first({ .err("earlier") }, { .ok(16) })?
    return .ok(a + b + c + d + e + f + g)
}
"#,
    );
    // The early .err must carry the same success layout as the later .ok
    // even though no comparison on the final value could reveal that.
    assert_fully_inferred(&sema);
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func bad(_ flag: Bool) -> Result<Void, String> {
    let a = relay {
        if flag { return .ok("forty-two") }
        return .ok(42)
    }?
    return .ok(())
}
"#,
        "expected `String`",
    );
}

#[test]
fn memberwise_inference_keeps_the_known_parts_of_field_types() {
    for declaration in ["struct", "class"] {
        let source = r#"
TYPE Packet<T> {
    let rows: [T]
    let index: [String: T]
    let previous: T?
    let read: Result<T, String>
    let describe: (T) -> String
    let key: T
}
TYPE Fields<T> { let pair: (UInt8, T); let rows: [UInt8: T] }
TYPE Values<T> { let item: T?; let read: Result<T, String> }
TYPE Table<K: Hashable> { let index: [K: Int] }
TYPE Items<T> { let entries: [T?] }
TYPE Labels<T> { let entries: [String: T?] }
TYPE Nested<T> { let result: Result<[T], String>; let pair: (UInt8, T?); let key: T }
func wrap<K: Hashable>(_ key: K) -> Int {
    let table = Table(index: [key: 1])
    return table.index[key] ?? 0
}
func main() {
    let packet = Packet(
        rows: [], index: [:], previous: nil, read: .err("empty"),
        describe: { x in f"next = {x + 1}" }, key: 42
    )
    let fields = Fields(pair: (0, "a"), rows: [0: "b"])
    let values = Values(item: .some(1), read: .ok(2))
    let items = Items(entries: [nil, .some(2)])
    let labels = Labels(entries: ["a": nil, "b": .some(7)])
    let nested = Nested(result: .ok([]), pair: (0, nil), key: 42)
    precondition(fields.rows[fields.pair.0] == .some("b"))
    precondition(packet.key == 42 && values.item == .some(1))
    precondition(items.entries[1] == .some(2))
    precondition(labels.entries["b"] == .some(.some(7)))
    precondition(nested.result == .ok([]) && nested.pair.1 == nil)
}
"#
        .replace("TYPE", declaration);
        assert_fully_inferred(&assert_ok(&source));
    }
}

/// A type argument that nothing fixes is E0367 at the call, for a generated
/// initializer as for any other call. It was E0359, the code of a value
/// that cannot be called.
#[test]
fn memberwise_inference_failure_is_a_missing_type_argument() {
    let source =
        "struct Box<T> { let rows: [T] }\nfunc f() { _ = Box(rows: []) }\nfunc main() { }\n";
    let out = check_source("test.finch", source);
    let [error] = out.diagnostics.diagnostics() else {
        panic!("{:#?}", out.diagnostics.diagnostics());
    };
    assert_eq!(error.code.map(|c| c.to_string()).as_deref(), Some("E0367"));
    assert_eq!(error.message, "cannot infer type argument `T` for `Box`");
    let at = error.primary_span().and_then(|s| source.get(s.range()));
    assert_eq!(at, Some("Box(rows: [])"));
}

#[test]
fn memberwise_inference_requires_evidence_and_checks_all_fields() {
    for source in [
        "struct Box<T> { let rows: [T] } func f() { _ = Box(rows: []) }",
        "class Box<T> { let item: T? } func f() { _ = Box(item: nil) }",
        "struct Box<T> { let read: Result<T, Int> } func f() { _ = Box(read: .err(1)) }",
    ] {
        assert_reject(source, "cannot infer type argument `T` for `Box`");
    }
    assert_reject(
        r#"
struct Box<T> { let item: T?; let key: T }
func f() { _ = Box(item: .some("text"), key: 10) }
"#,
        "expected `String`, found `Int`",
    );
}

#[test]
fn a_partial_return_reports_the_conflicting_payload() {
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func fail() -> Result<Int, Int> { .err(4) }
func f(_ early: Bool) -> Result<Int, String> {
    let x = relay { if early { return fail() }; return .ok(3) }?
    return .ok(x)
}
"#,
        "expected error type `String`, found `Int`",
    );
}

#[test]
fn propagation_does_not_hide_an_incompatible_error_or_an_unknown_success() {
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func price() -> Result<Int, Int> { .ok(42) }
func bad() -> Result<Void, String> {
    let value = relay { price() }?
    return .ok(())
}
"#,
        "propagated error",
    );
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func price() -> Result<Int, Int> { .ok(42) }
func bad() -> Result<Void, String> {
    let value = relay { () -> Result<Int, String> in price() }?
    return .ok(())
}
"#,
        "type mismatch in return value",
    );
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func bad() -> Result<Void, String> {
    let value = relay { .err("missing") }?
    return .ok(())
}
"#,
        "cannot infer generic type parameter `T`",
    );
    assert_reject(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func bad<T>(_ value: T) -> Result<Void, String> {
    let inferred = relay { .ok(value) }?
    precondition(inferred == value)
    return .ok(())
}
"#,
        "`T` to conform to `Equatable`",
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
fn bad_generic_arguments_do_not_hide_or_duplicate_the_primary_diagnostic() {
    for expr in ["p.2", "p.4294967296", "missing()"] {
        let src = format!("func main() {{ let p = (1, 2)\n print({expr}) }}");
        let out = check_source("test.finch", &src);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(out.diagnostics.error_count(), 1, "{expr}: {errors:?}");
        assert!(
            errors
                .iter()
                .all(|d| !d.message.contains("cannot infer generic"))
        );
    }

    // E has no connection to the invalid argument. It still needs a type.
    let out = check_source(
        "test.finch",
        "func build<T, E>(_ input: T) -> E? { nil }\nfunc main() { let _ = build(missing()) }",
    );
    let errors = out.diagnostics.diagnostics();
    assert!(
        errors.iter().any(|d| d.message.contains("missing")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|d| d
            .message
            .contains("cannot infer generic type parameter `E`")),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|d| d
            .message
            .contains("cannot infer generic type parameter `T`")),
        "{errors:?}"
    );
}

#[test]
fn an_invalid_local_only_explains_the_generics_of_its_parameter() {
    let build = "func build<T, E>(_ values: [T]) -> E? { nil }";
    let src = format!("{build}\nfunc main() {{ let values = missing()\n let _ = build(values) }}");
    let out = check_source("test.finch", &src);
    let errors = out.diagnostics.diagnostics();
    assert_eq!(out.diagnostics.error_count(), 2, "{errors:?}");
    assert!(
        errors.iter().any(|d| d.message.contains("missing")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|d| {
            d.message
                .contains("cannot infer generic type parameter `E`")
                && d.primary_span().and_then(|s| out.source_map.snippet(s)) == Some("build(values)")
        }),
        "{errors:?}"
    );
    assert_ok(&format!(
        "{build}\nfunc main() {{ let values = [1, 2]\n let result: Int? = build(values) }}"
    ));
}

#[test]
fn optional_chaining_flattening_and_strict_result_separation() {
    assert_reject(
        "func bad(_ n: Int?) { let unused = n?.0 }",
        "cannot use tuple index `.0` on non-tuple type `Int`",
    );
    assert_reject(
        "func bad(_ pair: (String, Int)?) { let unused = pair?.2 }",
        "tuple index `.2` out of range",
    );
    assert_reject(
        "actor Cashier { let price: Int }\nfunc bad(_ till: Cashier?) -> Int? { till?.price }",
        "isolated to its actor",
    );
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
fn qualified_patterns_resolve_the_declared_enum_and_its_aliases() {
    let source = r#"
enum State<T> { case busy(T); case done }
enum Other { case busy(Int); case done }
typealias Score = State<Int>
typealias Message = State<String>
func read(_ x: State<Int>) -> Int {
    match x {
        case let State.busy(n) if n > 0 => n
        case Score.busy(_) => 0
        case .done => -1
    }
}
"#;
    assert_ok(source);
    for (qualifier, error) in [
        ("Stale", "cannot find type `Stale`"),
        (
            "Other",
            "pattern qualifier `Other` does not match `State<Int>`",
        ),
        (
            "Message",
            "pattern qualifier `Message` does not match `State<Int>`",
        ),
    ] {
        assert_reject(
            &source.replace("State.busy", &format!("{qualifier}.busy")),
            error,
        );
    }
}

#[test]
fn module_qualified_cases_need_a_visible_type() {
    let source = r#"
import endian
func isBig(_ order: endian.Endian) -> Bool {
    match order {
        case endian.Endian.big => true
        case .little => false
    }
}
"#;
    assert_ok(source);
    assert_reject(
        &source.replace("case endian.Endian", "case unknown.Endian"),
        "cannot find module `unknown`",
    );
    assert_reject(
        &source.replace("case endian.Endian", "case endian.Unknown"),
        "module `endian` has no type `Unknown`",
    );
}

#[test]
fn qualified_builtin_cases_check_nested_types_and_partial_alias_bounds() {
    let source = r#"
typealias Status<T> = Result<T, String>
typealias Code<T> = Result<Int, T>
func read(_ value: Result<Int?, String>) -> Int {
    match value {
        case let Status.ok(Optional.some(n)) => n
        case Result.ok(Optional.none) => 0
        case Result.err(_) => -1
    }
}
"#;
    assert_ok(source);
    assert_reject(
        &source.replace("Status.ok", "Code.ok"),
        "pattern qualifier `Code` does not match",
    );
    assert_reject(
        &source.replace("Optional.none", "Result.none"),
        "pattern qualifier `Result` does not match",
    );
    assert_reject(
        r#"
struct Record { let id: Int }
typealias Checked<T: Equatable> = Result<T, String>
func read(_ value: Result<Record, String>) -> Bool {
    match value {
        case Checked.ok(_) => true
        case .err(_) => false
    }
}
"#,
        "required bound `Equatable`",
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
        case let .ok(.some(n)) => f"{n}"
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
fn match_arm_types_only_join_paths_that_fall_through() {
    assert_ok(
        r#"
func unwrap(_ x: Int?) -> Int {
    match x {
        case let .some(value) => { return value }
        case .none => { return 0 }
    }
}
func adjust(_ x: Int?) -> Int {
    let n = match x {
        case .none => { return 0 }
        case let .some(value) => value
    }
    return n + 1
}
func nested(_ x: Int?, _ flag: Bool) -> Int {
    match x {
        case let .some(value) => value
        case .none => {
            if flag { return 1 } else { return 2 }
        }
    }
}
func loopExit(_ flag: Bool) -> Int {
    match flag {
        case true => 1
        case false => {
            while true {
                while true { break }
                for _ in [1] { break }
                return 2
            }
        }
    }
}
"#,
    );

    // A normal exit still contributes Void, even if one path returns a value.
    for body in [
        "print(0)",
        "if flag { return 0 }",
        "guard flag else { return 0 }",
        "while true { break }",
        // This `break` targets the enclosing loop even inside an initializer.
        "while true { let n = match flag { case true => 1 case false => { break } } }",
        // Only the body introduces a new loop target, not its inputs.
        "while true { while (match flag { case true => false case false => { break } }) {} }",
        "while true { for _ in (match flag { case true => [1] case false => { break } }) {} }",
    ] {
        let src = format!(
            "func bad(_ flag: Bool) -> Int {{
                match flag {{
                    case true => 1
                    case false => {{ {body} }}
                }}
            }}"
        );
        let out = check_source("fallthrough.finch", &src);
        assert!(
            out.diagnostics.diagnostics().iter().any(|d| {
                d.code.is_some_and(|code| code.as_str() == "E0371")
                    && d.message.contains("match arm")
                    && d.message.contains("found `Void`")
                    && d.primary_span().is_some()
            }),
            "{body}: {:#?}",
            out.diagnostics.diagnostics()
        );
    }

    assert_reject(
        r#"
func bad(_ flag: Bool) -> Int {
    match flag {
        case true => 1
        case false => { return false }
    }
}
"#,
        "type mismatch in return value",
    );

    assert_reject(
        r#"
func bad(_ flag: Bool) -> Never {
    match flag {
        case true => print(0)
        case false => { while true {} }
    }
}
"#,
        "expected `Never`, found `Void`",
    );
}

#[test]
fn guard_bindings_are_visible_to_later_conditions_and_the_success_path_only() {
    assert_ok(
        r#"
func sum(_ first: Int?, _ second: Int?) -> Int {
    guard let first, first > 0, case let .some(second) = second, second > first else {
        return (first ?? 0) + (second ?? 0)
    }
    return first + second
}
"#,
    );

    assert_reject(
        r#"
func read(_ input: Int?) -> Int {
    guard case let .some(value) = input else { return value }
    return value
}
"#,
        "cannot find value `value` in this scope",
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

/// A compound assignment reads its target and then stores to it. The
/// receiver and the index are evaluated once, so they are checked once.
#[test]
fn an_operand_of_a_compound_assignment_is_checked_once() {
    for (source, marked) in [
        (
            "func bad() { var a = [1, 2]\n let i: Int\n a[i] += 1 }",
            "i",
        ),
        (
            "struct P { var n: Int }\nfunc bad() { var a = [P(n: 1)]\n let j: Int\n a[j].n += 1 }",
            "j",
        ),
    ] {
        assert_eq!(
            only_error(source),
            ("E0327".into(), marked.into()),
            "{source}"
        );
    }
    // A read of the field of `self` that a compound assignment changes.
    let (code, marked) = only_error(
        "struct Tally { var n: Int }\nimpl Tally { init() { self.n += 1\n self.n = 0 } }",
    );
    assert_eq!((code.as_str(), marked.as_str()), ("E0323", "self.n += 1"));
    assert_reject(
        "struct Tally { var n: Int }\nimpl Tally { init() { self.n += 1\n self.n = 0 } }",
        "stored field `self.n` read before initialization",
    );
}

/// The parameters of a closure have a value wherever the closure is written.
#[test]
fn closure_parameters_are_initialized_in_loops_and_nested_closures() {
    let sema = assert_ok(
        r#"
func apply(_ x: Int, _ body: (Int) -> Int) -> Int { body(x) }
func run(_ n: Int) -> Int {
    var total = 0
    var i = 0
    while i < n {
        total = total + apply(i) { x in
            let later: Int
            later = apply(x) { y in y + x }
            return later + x
        }
        i = i + 1
    }
    return total
}
"#,
    );
    assert_fully_inferred(&sema);
}

/// The one error of `source`: its code and the source text it marks.
fn only_error(source: &str) -> (String, String) {
    let out = check_source("builtin.finch", source);
    let diagnostics = out.diagnostics.diagnostics();
    assert_eq!(out.diagnostics.error_count(), 1, "{diagnostics:?}");
    let error = diagnostics.iter().find(|d| d.is_error());
    let code = error.and_then(|d| d.code).map(|c| c.to_string());
    let marked = error
        .and_then(|d| d.primary_span())
        .and_then(|s| source.get(s.range()));
    (
        code.unwrap_or_default(),
        marked.unwrap_or_default().to_string(),
    )
}

#[test]
fn a_call_of_a_built_in_type_name_is_decided_by_the_name() {
    // `Never` has no value, and the name wins over the prelude's enum.
    assert_eq!(
        only_error("func main() { let n = Never() }"),
        ("E0363".to_string(), "Never()".to_string())
    );

    // `Map` is the prelude alias. All of them follow the rule for a declared type.
    let sema = assert_ok(
        "func main() { let m = Map<String, Int>(); let s = Set<Int>(); let t: Set<Int> = Set() }",
    );
    let main = &sema.package.modules[&sema.package.root_module].functions[0];
    let types: Vec<String> = main.locals.iter().map(|l| l.ty.to_string()).collect();
    assert_eq!(types, ["[String: Int]", "Set<Int>", "Set<Int>"]);
    let sema = assert_ok(
        "func main() { let a = Array<Int>(); let b = Dictionary<String, Int>(); let c: [Int] = Array() }",
    );
    let main = &sema.package.modules[&sema.package.root_module].functions[0];
    let types: Vec<String> = main.locals.iter().map(|l| l.ty.to_string()).collect();
    assert_eq!(types, ["[Int]", "[String: Int]", "[Int]"]);
    for call in [
        "Array()",
        "Dictionary()",
        "Dictionary<Int>()",
        "Array<Int, Int>()",
    ] {
        let source = format!("func main() {{ let x = {call} }}");
        assert_eq!(only_error(&source).0, "E0367", "{call}");
    }

    // The module cannot declare a type with one of these names either.
    for (declaration, name) in [
        ("struct Array<T> {}", "Array"),
        ("struct Dictionary<K, V> {}", "Dictionary"),
    ] {
        let source = format!("{declaration}\nfunc main() {{}}");
        assert_eq!(only_error(&source), ("E0209".to_string(), name.to_string()));
    }

    // A conversion takes the bare name of a number type.
    assert_ok("func main() { let a = Int(3.5); let b = Float64(2); let c = UInt8(7) }");
}
