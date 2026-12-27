//! The `where` clause of a struct, class, actor or enum holds for each use of the type.

#![allow(clippy::expect_used)]

use finch_diagnostics::render_plain;
use finch_sema::{
    ModuleInput, ModuleSummary, PackageInput, SemaConfig, SupportedTarget, check_package,
    check_source,
};

const TYPES: &str = "
trait Named { func name() -> String }
trait Source { associatedtype Item
    associatedtype Failure
    func get() -> Self.Item
    func failure() -> Self.Failure }
struct Bird {}
impl Named for Bird { func name() -> String { \"wren\" } }
struct Birds {}
impl Source for Birds { func get() -> Bird { Bird() }
    func failure() -> String { \"\" } }
struct Numbers {}
impl Source for Numbers { func get() -> Int { 1 }
    func failure() -> String { \"\" } }
struct Odd {}
impl Source for Odd { func get() -> Bird { Bird() }
    func failure() -> Int { 1 } }
struct Shelf<S: Source> where S.Item: Named, S.Failure == String { let source: S }
class Crate<S: Source> where S.Item: Named { let source: S }
actor Desk<S: Source & Send> where S.Item: Named { let source: S }
enum Choice<S: Source> where S.Item: Named { case one(S)
    case none }
";

/// Code and first message of each error, with the line in `source`.
fn errors(source: &str) -> Vec<String> {
    let checked = check_source("conditions.finch", format!("{TYPES}{source}"));
    let first = TYPES.lines().count() as i64;
    let texts = checked.diagnostics.diagnostics().iter().map(|error| {
        let text = render_plain(&checked.source_map, error);
        let place = text.split("conditions.finch:").nth(1).unwrap_or("0:0");
        let line: i64 = place.split(':').next().unwrap_or("0").parse().unwrap_or(0);
        let message = text.lines().next().unwrap_or_default();
        format!("{} {message}", line - first)
    });
    texts.collect()
}

fn accepted(source: &str) {
    assert_eq!(errors(source), [] as [&str; 0], "{source}");
}

fn refused(source: &str, wanted: &[&str]) {
    assert_eq!(errors(source), wanted, "{source}");
}

const UNNAMED: &str =
    "error[E0368]: type `Int` does not satisfy required bound `Named` for `S.Item` of";

#[test]
fn an_unmet_bound_is_refused_for_every_kind_of_type() {
    refused(
        "func f() { let a = Shelf(source: Numbers()) }",
        &[&format!("1 {UNNAMED} `Shelf`")],
    );
    refused(
        "func f() { let a = Crate(source: Numbers()) }",
        &[&format!("1 {UNNAMED} `Crate`")],
    );
    refused(
        "func f() { let a = Desk(source: Numbers()) }",
        &[&format!("1 {UNNAMED} `Desk`")],
    );
    refused(
        "func f() { let a = Choice.one(Numbers()) }",
        &[&format!("1 {UNNAMED} `Choice`")],
    );
    accepted(
        "func f() {
    let a = Shelf(source: Birds())
    let b = Crate(source: Birds())
    let c = Desk(source: Birds())
    let d = Choice.one(Birds())
    let e: Choice<Birds> = .none
    let f = Crate(source: Odd())
}",
    );
}

#[test]
fn an_unmet_equality_is_refused() {
    refused(
        "func f() { let a = Shelf(source: Odd()) }",
        &["1 error[E0368]: `S.Failure` is `Int`, but `Shelf` needs `S.Failure == String`"],
    );
}

#[test]
fn a_type_that_is_only_named_is_checked_too() {
    let wrong = |line: usize| format!("{line} {UNNAMED} `Crate`");
    refused("func f(_ a: Crate<Numbers>) {}", &[&wrong(1)]);
    refused("func f() -> Crate<Numbers>? { nil }", &[&wrong(1)]);
    refused("func f(_ a: [String: [Crate<Numbers>?]]) {}", &[&wrong(1)]);
    refused("struct Box { let a: Crate<Numbers>? }", &[&wrong(1)]);
    refused("class Box { let a: Crate<Numbers>? = nil }", &[&wrong(1)]);
    refused("enum Box { case a((Int, Crate<Numbers>)) }", &[&wrong(1)]);
    refused("typealias Box = Crate<Numbers>", &[&wrong(1)]);
    refused(
        "func f() {\n    let a: [Crate<Numbers>] = []\n}",
        &[&wrong(2)],
    );
    refused(
        "struct Of<T> { let value: T }\nfunc f(_ a: Of<Of<Crate<Numbers>>>) {}",
        &[&wrong(2)],
    );
}

#[test]
fn generic_code_passes_the_condition_on() {
    let open = "error[E0368]: type `T.Item` does not satisfy required bound `Named` for `S.Item` of `Crate`";
    refused(
        "func f<T: Source>(_ a: Crate<T>) {}",
        &[&format!("1 {open}")],
    );
    refused(
        "struct Pair<T: Source> { let left: Crate<T> }",
        &[&format!("1 {open}")],
    );
    refused(
        "func f<T: Source>(_ source: T) {\n    let a = Crate(source: source)\n}",
        &[&format!("2 {open}")],
    );
    refused(
        "impl<T: Source> Crate<T> { func f() {} }",
        &[&format!("1 {open}")],
    );
    accepted(
        "func f<T: Source>(_ a: Crate<T>) -> T.Item where T.Item: Named { a.source.get() }
struct Pair<T: Source> where T.Item: Named { let left: Crate<T>
    var right: Crate<T> { self.left } }
enum Either<T: Source> where T.Item: Named { case left(Crate<T>) }
class Late<T: Source> where T.Item: Named { let left: Crate<T>? = nil }
impl<T: Source> Crate<T> where T.Item: Named { func label() -> String { self.source.get().name() } }
func g(_ a: Crate<Birds>) -> String { a.label() + f(a).name() }
func h() { let a = Pair(left: Crate(source: Birds())).right }",
    );
}

/// An alias has no `where` clause of its own. Each use is checked as the type behind it.
#[test]
fn an_alias_stays_open_and_its_uses_are_checked() {
    accepted("typealias Box<T: Source> = Crate<T>\nfunc f(_ a: Box<Birds>) {}");
    refused(
        "typealias Box<T: Source> = Crate<T>\nfunc f(_ a: Box<Numbers>) {}",
        &[&format!("2 {UNNAMED} `Crate`")],
    );
}

#[test]
fn a_synthesized_implementation_has_the_condition_of_its_type() {
    accepted(
        "struct Tag<S: Source>: Equatable, Debug where S.Item: Equatable & Debug { let value: S.Item }
enum Mark<S: Source>: Equatable, Encode where S.Item: Equatable & Encode { case one(S.Item) }
func same<S: Source>(_ a: Tag<S>, _ b: Tag<S>) -> Bool where S.Item: Equatable & Debug { a == b }
func f() -> Bool { let a: Tag<Numbers> = Tag(value: 1)\n    return a == a.copy(value: 2) }
func g() -> Bool { let a: Mark<Numbers> = .one(1)\n    return a == .one(2) }",
    );
}

/// The same rule as for a function: a bound on the parameter itself stands inline.
#[test]
fn a_direct_bound_in_the_clause_belongs_inline() {
    for (declared, name) in [
        ("struct Tag<T> where T: Named { let value: T }", "a struct"),
        ("class Tag<T> where T: Named { let value: T }", "a class"),
        ("enum Tag<T> where T: Named { case one(T) }", "an enum"),
    ] {
        refused(
            declared,
            &[
                "1 error[E0242]: direct bound on `T` must be written inline on the generic parameter, not in a `where` clause",
            ],
        );
        let missing = declared.replace("T: Named", "T: Missing");
        assert!(!errors(&missing).is_empty(), "{name}");
    }
}

/// The compiled summary of another package keeps the condition.
#[test]
fn the_condition_of_an_imported_type_holds() {
    let package = |name: &str, source: &str| PackageInput {
        package_name: name.into(),
        root_module_name: name.into(),
        modules: vec![ModuleInput {
            name: name.into(),
            package_name: Some(name.into()),
            files: vec![(format!("{name}.finch"), source.into())],
        }],
        external_modules: Vec::new(),
        packed_modules: Vec::new(),
    };
    let shelves = check_package(
        &package(
            "shelves",
            "pub struct Shelf<S: Sequence> where S.Item: Comparable { pub let items: S }",
        ),
        SemaConfig::default(),
    );
    let target = SupportedTarget::MacOsArm64;
    let summary = shelves.emit_module_summary(shelves.package.root_module, target);
    let json = summary.expect("a summary").to_json().expect("its text");
    let summary = ModuleSummary::from_json(&json).expect("the same summary");
    for (item, wanted) in [("Int", 0), ("Set<Int>", 1)] {
        let mut app = package(
            "app",
            &format!("import shelves\nfunc f(_ a: shelves.Shelf<[{item}]>) {{}}"),
        );
        app.external_modules
            .push(summary.to_external_module_summary());
        let checked = check_package(&app, SemaConfig::default());
        let errors = checked.diagnostics.diagnostics().iter();
        let errors: Vec<_> = errors.map(|error| error.message.as_str()).collect();
        assert_eq!(errors.len(), wanted, "{errors:#?}");
        if let Some(error) = errors.first() {
            assert_eq!(
                *error,
                "type `Set<Int>` does not satisfy required bound `Comparable` for `S.Iter.Item` of `Shelf`"
            );
        }
    }
}

#[test]
fn a_default_of_a_field_can_rely_on_the_bounds_of_the_type() {
    let few = "struct Few<K: Hashable> { let keys: [K: Int] = [:] }\n";
    accepted(&format!(
        "{few}struct Pair<T: Hashable> {{ let few: Few<T> = Few() }}"
    ));
    accepted(&format!(
        "{few}struct Pair<T: Hashable> {{ let few: Few<T> = Few<T>() }}"
    ));
    // Without the bound the default is refused, as it is anywhere else.
    let unmet = errors(&format!(
        "{few}struct Pair<T> {{ let few: Few<Int> = Few<T>() }}"
    ));
    assert_eq!(
        unmet.first().map(String::as_str),
        Some(
            "2 error[E0368]: type `T` does not satisfy required bound `Hashable` for parameter `K` of `Few`"
        ),
    );
}

/// A parameter's bounds live in its group of equal types. The group keeps
/// them, with their supertraits, when a `where` equality adds a member.
#[test]
fn a_bound_and_its_supertraits_survive_an_equality_on_the_parameter() {
    accepted(
        "trait Base { func base() -> Int }
trait Derived: Base { func more() -> Int }
func total<T: Derived, S: Source>(_ item: T, _ source: S) -> Int where S.Item == T {
    item.base() + item.more() + source.get().base() + source.get().more()
}
func other<T: Derived, S: Source>(_ item: T, _ source: S) -> Int where T == S.Item {
    item.base() + source.get().more()
}",
    );
}
