//! TDD tests for compiler trait synthesis (`Encode`, `Decode`, `Debug`, `Equatable`, `Hashable`),
//! coherence, conditional conformances, local associated-type inference & scaling,
//! `where` equivalence groups, default/static trait methods, object safety, and `Cursor`/`Drop`.

use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package, check_source};

fn assert_ok(src: &str) -> finch_sema::SemaOutput {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
    out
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
            for n in &d.notes {
                s.push(' ');
                s.push_str(n);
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
fn synthesize_encode_debug_equatable_hashable_on_struct_and_enum() {
    let out = assert_ok(
        r#"
struct Point: Encode, Debug, Equatable, Hashable {
    let x: Int
    let y: Int
    var sum: Int { self.x + self.y }
}

enum Lookup: Debug {
    case found(Int)
    case missing
}

func run() {
    let p = Point(x: 3, y: 4)
    let desc = p.debugDescription()
    let l: Lookup = .found(10)
    print(l.debugDescription())
}
"#,
    );
    assert_eq!(out.package.metrics.synthesized_impl_count, 5);
}

#[test]
fn reject_duplicate_synthesized_trait_and_synthesized_plus_handwritten_duplicate() {
    assert_reject(
        r#"
struct Point: Debug, Debug {
    let x: Int
}
"#,
        "duplicate synthesized trait `Debug`",
    );

    // Synthesized + handwritten `impl Debug for Point` in separate files of same module!
    let input =
        PackageInput {
            package_name: "app".to_string(),
            root_module_name: "app".to_string(),
            modules: vec![ModuleInput {
                name: "app".to_string(),
                package_name: None,
                files: vec![
                ("point.finch".to_string(), "struct Point: Debug { let x: Int }\n".to_string()),
                (
                    "debug.finch".to_string(),
                    "impl Debug for Point {\n    func debugDescription() -> String { \"pt\" }\n}\n"
                        .to_string(),
                ),
            ],
            }],
            external_modules: vec![],
            packed_modules: Vec::new(),
        };
    let out = check_package(&input, SemaConfig::default());
    assert!(!out.is_ok());
    assert!(out.diagnostics.diagnostics().iter().any(|d| {
        d.message
            .contains("conflicting implementations of trait `Debug`")
    }));
}

#[test]
fn reject_unsupported_synthesis_local_debug_trait_and_empty_impl() {
    assert_reject(
        r#"
trait Scored {
    func points() -> Int
}
struct Bonus: Scored {
    let amount: Int
}
"#,
        "does not support compiler synthesis",
    );

    // Local trait named `Debug` gets NO compiler synthesis (identity-based)!
    assert_reject(
        r#"
trait Debug {
    func show() -> String
}
struct Item: Debug {
    let id: Int
}
"#,
        "does not support compiler synthesis",
    );

    // Empty `impl Debug for AccessToken {}` never triggers synthesis!
    assert_reject(
        r#"
struct AccessToken {
    let raw: String
}
impl Debug for AccessToken {}
"#,
        "missing required method `debugDescription()`",
    );
}

#[test]
fn reject_synthesized_encode_when_an_enum_payload_lacks_encode() {
    assert_reject(
        r#"
struct Handle { let id: Int }
enum Job: Encode {
    case idle
    case pending(Handle)
}
"#,
        "payload type",
    );
}

#[test]
fn reject_synthesized_encode_when_stored_field_lacks_encode() {
    assert_reject(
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
        "stored field `token`",
    );
}

#[test]
fn decode_record_eligibility_rules() {
    // Private struct with all fields accessible inside module: ACCEPT
    assert_ok(
        r#"
struct SettingsInput: Decode {
    let port: Int
    let label: String?
    let retries: Int = 3
}
"#,
    );

    // Public struct with all pub fields: ACCEPT
    assert_ok(
        r#"
pub struct Point: Decode {
    pub let x: Int
    pub let y: Int
}
"#,
    );

    // Public struct with private field WITH default (`Issue`): REJECT!
    assert_reject(
        r#"
pub struct Issue: Decode {
    pub let title: String
    var revision: Int = 0
}
"#,
        "revision",
    );

    // Public struct with private field WITHOUT default (`Port`): REJECT!
    assert_reject(
        r#"
pub struct Port: Decode {
    let value: Int
}
"#,
        "value",
    );

    // Struct with explicit `init` (`Interval`): REJECT!
    assert_reject(
        r#"
pub struct Interval: Decode {
    pub let low: Int
    pub let high: Int
}
impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }
}
"#,
        "explicit initializer suppresses memberwise construction",
    );
}

#[test]
fn coherence_orphan_rule_forbids_foreign_trait_on_foreign_type_and_alias_but_allows_wrapper() {
    let uuid_mod = ModuleInput {
        name: "Uuid".to_string(),
        package_name: Some("uuid_pkg".to_string()),
        files: vec![(
            "uuid.finch".to_string(),
            "pub struct Id {\n    pub let text: String\n}\n".to_string(),
        )],
    };
    let fmt_mod = ModuleInput {
        name: "Fmt".to_string(),
        package_name: Some("fmt_pkg".to_string()),
        files: vec![(
            "fmt.finch".to_string(),
            "pub trait Serialize {\n    func toText() -> String\n}\n".to_string(),
        )],
    };

    // Foreign trait on foreign type directly: REJECT
    let bad_direct = ModuleInput {
        name: "app".to_string(),
        package_name: Some("app_pkg".to_string()),
        files: vec![(
            "app.finch".to_string(),
            r#"
import Uuid
import Fmt
impl Fmt.Serialize for Uuid.Id {
    func toText() -> String { self.text }
}
"#
            .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app_pkg".to_string(),
            root_module_name: "app".to_string(),
            modules: vec![uuid_mod.clone(), fmt_mod.clone(), bad_direct],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(!out.is_ok());

    // Foreign trait on `typealias` of foreign type: REJECT (alias preserves original owner!)
    let bad_alias = ModuleInput {
        name: "app".to_string(),
        package_name: Some("app_pkg".to_string()),
        files: vec![(
            "app.finch".to_string(),
            r#"
import Uuid
import Fmt
typealias LocalId = Uuid.Id
impl Fmt.Serialize for LocalId {
    func toText() -> String { self.text }
}
"#
            .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app_pkg".to_string(),
            root_module_name: "app".to_string(),
            modules: vec![uuid_mod.clone(), fmt_mod.clone(), bad_alias],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(!out.is_ok());

    // Local one-field wrapper struct implementing foreign trait: ACCEPT!
    let ok_wrapper = ModuleInput {
        name: "app".to_string(),
        package_name: Some("app_pkg".to_string()),
        files: vec![(
            "app.finch".to_string(),
            r#"
import Uuid
import Fmt
pub struct PublicID {
    let raw: Uuid.Id
}
impl Fmt.Serialize for PublicID {
    func toText() -> String { self.raw.text }
}
"#
            .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app_pkg".to_string(),
            root_module_name: "app".to_string(),
            modules: vec![uuid_mod, fmt_mod, ok_wrapper],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        out.is_ok(),
        "unexpected errors: {:#?}",
        out.diagnostics.diagnostics()
    );
}

#[test]
fn conditional_bounds_apply_to_every_way_of_calling_a_method() {
    let declarations = r#"
trait Mark {}
trait Score {
    func score() -> Int
    static func rating() -> Int
}
struct Box<T> { let value: T }
struct Good { let n: Int }
impl Mark for Good {}
impl<T: Mark> Score for Box<T> {
    func score() -> Int { 37 }
    static func rating() -> Int { 5 }
}
func bounded<S: Score>(_ s: S) -> Int { s.score() + S.rating() }
"#;
    for expr in [
        "Box(value: Good(n: 1)).score()",
        "Box<Good>.rating()",
        "bounded(Box(value: Good(n: 1)))",
    ] {
        assert_ok(&format!("{declarations}func main() {{ print({expr}) }}"));
    }
    for (expr, reason) in [
        ("Box(value: 1).score()", "score"),
        ("Box<Int>.rating()", "rating"),
        ("bounded(Box(value: 1))", "Score"),
    ] {
        assert_reject(
            &format!("{declarations}func main() {{ print({expr}) }}"),
            reason,
        );
    }
}

#[test]
fn constraints_on_the_impl_apply_to_method_bodies_calls_and_references() {
    let source = r#"
trait Source {
    associatedtype Value
    func fetch() -> Self.Value
}
struct Reading<T> { let value: T }
impl<T> Source for Reading<T> { func fetch() -> T { self.value } }
struct Wrapper<T> { let item: T }
impl<T: Source> Wrapper<T> where T.Value == Int {
    func measure() -> Int { self.item.fetch() }
    func add(by amount: Int) -> Int { self.item.fetch() + amount }
    static func offset() -> Int { 11 }
}
func main() {
    let packet = Wrapper(item: Reading(value: VALUE))
    CALL
}
"#;
    for call in [
        "print(packet.measure())",
        "let get = packet.measure\nprint(get())",
        "let add = packet.add(by:)\nprint(add(1))",
        "print(Wrapper<Reading<TYPE>>.offset())",
    ] {
        let case = source.replace("CALL", call);
        assert_ok(&case.replace("VALUE", "9").replace("TYPE", "Int"));
        assert_reject(
            &case.replace("VALUE", "\"nine\"").replace("TYPE", "String"),
            "equality constraint not satisfied",
        );
    }
}

#[test]
fn static_calls_bind_the_owner_and_method_independently() {
    let source = r#"
struct Holder<T> { let value: T }
impl<T> Holder<T> {
    static func make(_ value: T) -> Holder<T> { Holder(value: value) }
    func again() -> Holder<T> { Holder<T>.make(self.value) }
    static func amount<U>(_ value: U) -> Int { 11 }
}
func main() {
    print(Holder(value: 42).again().value)
    print(Holder<Int>.amount<Int>(5))
}
"#;
    assert_ok(source);
    assert_reject(
        &source.replace("amount<Int>", "amount<Int, String>"),
        "wrong number of generic arguments",
    );
}

#[test]
fn recursive_generic_calls_can_use_their_own_type_parameter() {
    assert_ok(
        r#"
func repeatValue<T: Equatable>(_ value: T, times: Int) -> T {
    if times == 0 { return value }
    if times == 1 { return repeatValue<T>(value, times: 0) }
    return repeatValue(value, times: times - 1)
}
func main() { print(repeatValue("finch", times: 3)) }
"#,
    );
    // A caller's unrelated T is insufficient when no argument or result
    // supplies the callee's parameter.
    assert_reject(
        r#"
func empty<T>() -> Int { 0 }
func call<T>(_ value: T) -> Int { empty() }
func main() { print(call(1)) }
"#,
        "cannot infer generic type parameter `T`",
    );
}

#[test]
fn a_partial_alias_fixes_one_parameter_and_preserves_the_other() {
    let program = r#"
enum Decision { case allow; case deny }
struct Pair<A, B> { let first: A; let second: B }
typealias Choice<T> = Pair<Decision, T>
typealias Pending<T> = Pair<Decision, T>?
func second<T>(_ pair: Choice<T>) -> T { pair.second }
func main() {
    let full: Pair<Decision, Int> = Choice<Int>(first: .allow, second: 7)
    let short: Choice<String> = Pair(first: Decision.deny, second: "closed")
    let pending: Pending<String> = .some(short)
    let id: Int = second(full)
    let message: String = second(short)
}
"#;
    assert_ok(program);
    assert_reject(
        &program.replace("first: .allow", "first: 7"),
        "expected `Decision`",
    );
    assert_reject(
        &program.replace("second: 7", "second: false"),
        "expected `Int`",
    );
}

#[test]
fn aliases_preserve_owner_arguments_and_bounds_at_static_calls() {
    let program = r#"
trait Mark { func number() -> Int }
struct Tagged { let n: Int }
impl Mark for Tagged { func number() -> Int { self.n } }
struct Pair<A, B> { let first: A; let second: B }
impl<A, B> Pair<A, B> {
    static func make(_ a: A, _ b: B) -> Pair<A, B> { Pair(first: a, second: b) }
}
typealias Concrete = Pair<String, Int>
typealias Reversed<A, B: Mark> = Pair<B, A>
enum Choice<T> { case empty; case found(T) }
typealias IntChoice = Choice<Int>
func main() {
    let direct: Pair<String, Int> = Pair<String, Int>.make("score", 42)
    let copy: Concrete = Concrete.make("score", 42)
    let swapped: Pair<Tagged, String> = Reversed<String, Tagged>.make(Tagged(n: 3), "tag")
    let empty: Choice<Int> = IntChoice.empty
    let found: Choice<Int> = IntChoice.found(42)
    BODY
}
"#;
    assert_ok(&program.replace("BODY", "print(swapped.second)"));
    for (call, message) in [
        ("Concrete.make(1, 2)", "expected `String`"),
        (
            "Concrete<Int>.make(\"n\", 1)",
            "wrong number of generic arguments",
        ),
        (
            "Reversed<String, Int>.make(1, \"n\")",
            "required bound `Mark`",
        ),
        (
            "Reversed<String, Int>(first: 1, second: \"n\")",
            "required bound `Mark`",
        ),
        ("IntChoice.found(\"wrong\")", "expected `Int`"),
        ("IntChoice.found", "requires 1 payload argument"),
        ("IntChoice.found()", "expects 1 argument(s), found 0"),
        ("IntChoice.found(1, 2)", "expects 1 argument(s), found 2"),
        ("IntChoice.found(number: 42)", "unexpected argument label"),
        (
            "IntChoice.found<String>(42)",
            "wrong number of generic arguments",
        ),
        (
            "Choice<Int>.found<String>(42)",
            "wrong number of generic arguments",
        ),
    ] {
        assert_reject(&program.replace("BODY", call), message);
    }
}

#[test]
fn specialized_inherent_methods_match_the_entire_receiver() {
    let source = r#"
struct Pair<L, R> { let left: L; let right: R }
IMPL {
    func tag() -> Int { 1 }
    static func mark() -> Int { 2 }
}
func main() {
    let pair = Pair(left: 1, right: VALUE)
    CALL
}
"#;
    for header in ["impl<T> Pair<T, T>", "impl Pair<Int, Int>"] {
        for call in [
            "print(pair.tag())",
            "let get = pair.tag\nprint(get())",
            "print(Pair<Int, TYPE>.mark())",
        ] {
            let case = source.replace("IMPL", header).replace("CALL", call);
            assert_ok(&case.replace("VALUE", "2").replace("TYPE", "Int"));
            assert_reject(
                &case.replace("VALUE", "\"two\"").replace("TYPE", "String"),
                "receiver does not match the impl type",
            );
        }
    }
}

#[test]
fn conditional_conformance_accepted_and_overlap_rejected() {
    assert_ok(
        r#"
trait Printable {
    func show() -> String
}
struct Tag {
    let s: String
}
impl Printable for Tag {
    func show() -> String { self.s }
}
impl<T: Printable> Printable for Array<T> {
    func show() -> String { "array" }
}
func render<P: Printable>(_ item: P) -> String { item.show() }
func main() {
    let t = render([Tag(s: "a")])
    print(t)
}
"#,
    );

    // Overlapping `Array<T>` and `Array<Tag>` rejected!
    assert_reject(
        r#"
trait Printable {
    func show() -> String
}
struct Tag {
    let s: String
}
impl Printable for Tag {
    func show() -> String { self.s }
}
impl<T: Printable> Printable for Array<T> {
    func show() -> String { "array" }
}
impl Printable for Array<Tag> {
    func show() -> String { "tags" }
}
"#,
        "conflicting implementations",
    );
}

#[test]
fn local_associated_type_inference_and_scaling_cost() {
    // 100 calls to `next()` should still only compute associated-type bindings ONCE per conformance!
    let mut calls = String::new();
    for _ in 0..100 {
        calls.push_str("    let _ = cur.next()\n");
    }
    let src = format!(
        r#"
struct Scores {{
    let values: [Int]
}}

class ScoreCursor {{
    let values: [Int]
    var index: Int
}}

impl Iterable for Scores {{
    func cursor(in scope: Scope) -> ScoreCursor {{
        ScoreCursor(values: self.values, index: 0)
    }}
}}

impl Cursor for ScoreCursor {{
    func next() -> Int? {{
        if self.index >= self.values.count {{ return nil }}
        let v = self.values[self.index]
        self.index += 1
        return .some(v)
    }}
}}

func run(_ cur: ScoreCursor) {{
{calls}
}}
"#
    );
    let out = assert_ok(&src);
    // Exactly 2 conformances (`Iterable for Scores`, `Cursor for ScoreCursor`), so exactly 2 computations!
    assert_eq!(out.package.metrics.assoc_binding_computations, 2);
}

#[test]
fn reject_conflicting_and_missing_associated_type_bindings() {
    // Conflicting evidence: `read() -> Int?` vs `put(_ value: String)`
    assert_reject(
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
        "conflicting inferred types for associated type `Item`",
    );

    // Missing binding: only omitted default method mentions `Item` -> ZERO evidence -> REJECT!
    assert_reject(
        r#"
trait EmptyAssoc {
    associatedtype Item
    func peek() -> Item? { nil }
}
struct Box {}
impl EmptyAssoc for Box {}
"#,
        "could not infer associated type `Item`",
    );
}

#[test]
fn where_clause_equivalence_groups_and_restrictions() {
    // Symmetrical `where` equivalence group in EITHER order!
    assert_ok(
        r#"
func checkMergeA<A: Iterable, B: Iterable>(_ a: A, _ b: B)
    where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send {
    for x in a {
        let _ = x
    }
}

func checkMergeB<A: Iterable, B: Iterable>(_ a: A, _ b: B)
    where B.Iter.Item: Send, A.Iter.Item == B.Iter.Item {
    for y in b {
        let _ = y
    }
}
"#,
    );

    // Reject direct bound in `where` (`where T: Scored`)!
    assert_reject(
        r#"
trait Scored { func points() -> Int }
func f<T>(_ x: T) -> Int where T: Scored { x.points() }
"#,
        "must be written inline",
    );

    // Reject direct parameter equality (`where T == U`)!
    assert_reject(
        r#"
func same<T, U>(_ a: T, _ b: U) where T == U {}
"#,
        "must involve an associated type",
    );

    // Reject contradictory `where` equalities!
    assert_reject(
        r#"
func bad<C: Cursor>(_ c: C) where C.Item == Int, C.Item == String {}
"#,
        "contradictory `where` equality constraints",
    );

    // Reject `drain` with mismatched `Int` vs `String` cursors!
    assert_reject(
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
        "`where` equality constraint not satisfied",
    );
}

#[test]
fn default_trait_methods_and_static_trait_methods() {
    assert_ok(
        r#"
trait Scored {
    func points() -> Int
    func label() -> String {
        f"{self.points()} points"
    }
}
struct Bonus { let amount: Int }
impl Scored for Bonus {
    func points() -> Int { self.amount }
}
struct Medal { let name: String; let value: Int }
impl Scored for Medal {
    func points() -> Int { self.value }
    func label() -> String { self.name }
}
func caption<T: Scored>(_ item: T) -> String { item.label() }
func readVal<T: Decode, D: Decoder>(from reader: D) -> Result<T, DecodeError> {
    T.decode(from: reader)
}
func main() {
    print(caption(Bonus(amount: 21)))
    print(caption(Medal(name: "Gold", value: 50)))
}
"#,
    );

    // Reject accessing concrete field `self.amount` inside trait default method
    assert_reject(
        r#"
trait Scored {
    func points() -> Int
    func label() -> String { f"{self.amount}" }
}
"#,
        "has no member `amount`",
    );

    // Reject `impl` omitting `static` on a `static func` trait requirement!
    assert_reject(
        r#"
trait Parseable {
    static func parse(_ s: String) -> Int
}
struct Num {}
impl Parseable for Num {
    func parse(_ s: String) -> Int { 0 }
}
"#,
        "is `static`, but implementation omits `static`",
    );
}

#[test]
fn erasure_checks_every_bound_before_forgetting_the_type() {
    let declarations = r#"
trait Scored { func points() -> Int }
trait Named { func label() -> String }
class Card { var value: Int }
impl Scored for Card { func points() -> Int { self.value } }
struct Award { let item: any Scored }
"#;
    for (body, code) in [
        ("func invalid() -> any Scored { false }", "E0371"),
        ("func invalid() -> Award { Award(item: false) }", "E0371"),
        (
            "func invalid(_ card: Card) -> any Scored & Named { card }",
            "E0371",
        ),
        (
            "func invalid(_ card: Card) -> any Scored & Send { card }",
            "E0370",
        ),
        (
            "func invalid(_ card: any Scored) -> any Scored & Send { card }",
            "E0370",
        ),
    ] {
        let checked = check_source("invalid.finch", format!("{declarations}\n{body}"));
        let diagnostics = checked.diagnostics.diagnostics();
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == code)),
            "{body}: {diagnostics:?}"
        );
    }
}

#[test]
fn existential_object_safety_and_cursor_drop_special_rules() {
    // Object-safe `any Scored` accepted!
    assert_ok(
        r#"
trait Scored {
    func points() -> Int
}
struct Bonus { let amount: Int }
impl Scored for Bonus {
    func points() -> Int { self.amount }
}
func pointsOf(_ item: any Scored) -> Int { item.points() }
func main() {
    print(pointsOf(Bonus(amount: 42)))
}
"#,
    );

    // Reject `any Cursor.next()` because erasure hides `Item`!
    assert_reject(
        r#"
func step(_ c: any Cursor) {
    let _ = c.next()
}
"#,
        "erasure hides its associated type",
    );

    // Reject erasing non-`Send` class to `any Scored & Send`!
    assert_reject(
        r#"
trait Scored { func points() -> Int }
class LocalScore { var n: Int }
impl Scored for LocalScore { func points() -> Int { self.n } }
func sendScore(_ s: any Scored & Send) -> Int { s.points() }
func main() {
    let _ = sendScore(LocalScore(n: 5))
}
"#,
        "does not conform to `Send`",
    );

    // Reject `struct EmptyCursor` implementing standard `Cursor` (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`)!
    assert_reject(
        r#"
struct EmptyCursor {}
impl Cursor for EmptyCursor {
    func next() -> Int? { nil }
}
"#,
        "only a `class` can implement the standard `Cursor` trait",
    );

    // Reject `impl Drop for Struct` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`)!
    assert_reject(
        r#"
struct Token { let id: Int }
impl Drop for Token {
    func drop() {}
}
"#,
        "only a `class` can implement `Drop`",
    );

    // Reject direct `sub.drop()` call!
    assert_reject(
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
        "only be invoked by the runtime",
    );
}

#[test]
fn enum_payload_labels_are_checked_in_declaration_order() {
    let decl = "enum Event { case ready(id: Int, String, count: Int) }";
    assert_ok(&format!(
        r#"{decl}
func make() -> Event {{ .ready(id: 1, "ok", count: 2) }}
func main() {{ let value = Event.ready(id: 1, "ok", count: 2) }}"#
    ));
    for name in ["Event.ready", ".ready"] {
        for args in [
            r#"1, "ok", count: 2"#,
            r#"count: 1, "ok", id: 2"#,
            r#"id: 1, text: "ok", count: 2"#,
        ] {
            assert_reject(
                &format!("{decl} func make() -> Event {{ {name}({args}) }}"),
                "argument label",
            );
        }
    }
    assert_reject(
        "enum Event { case ready(id: Int, id: String) }",
        "duplicate enum payload key",
    );
    assert_reject(
        "enum Event { case ready(Int, _0: String) }",
        "duplicate enum payload key",
    );
}
