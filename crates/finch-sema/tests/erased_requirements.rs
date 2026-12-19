//! An existential can expose individual methods without satisfying every
//! requirement available to a generic parameter.

use finch_sema::check_source;

fn reject(source: &str, code: &str) {
    let result = check_source("erased.finch", source);
    let diagnostics = result.diagnostics.diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code.is_some_and(|c| c.as_str() == code) && !d.labels.is_empty()),
        "expected {code} with a location for {source}, got {diagnostics:?}"
    );
}

#[test]
fn implicit_comparisons_require_a_common_concrete_type() {
    for (body, code) in [
        ("_ = a == b", "E0356"),
        ("_ = a != b", "E0356"),
        ("_ = a.equals(b)", "E0277"),
        ("_ = x < y", "E0356"),
        ("_ = x.compare(to: y)", "E0277"),
        ("_ = [a] == [b]", "E0356"),
        ("_ = [a].contains(b)", "E0371"),
        ("_ = [x, y].sorted()", "E0371"),
        ("_ = maybe == .some(a)", "E0356"),
        ("_ = same(a, b)", "E0368"),
    ] {
        reject(
            &format!(
                r#"
func same<T: Equatable>(_ a: T, _ b: T) -> Bool {{ a == b }}
func check(_ a: any Equatable, _ b: any Equatable, _ x: any Comparable,
           _ y: any Comparable, _ maybe: (any Equatable)?) {{
    {body}
}}
"#
            ),
            code,
        );
    }
    reject("struct Box: Equatable { let item: any Equatable }", "E0255");
}

#[test]
fn generic_bounds_include_inherited_and_nested_self_requirements() {
    reject(
        r#"
trait Ranked: Equatable { func rank() -> Int }
trait Medal: Ranked { func title() -> String }
func same<T: Medal>(_ a: T, _ b: T) -> Bool { a == b }
func check(_ a: any Medal) -> Bool { same(a, a) }
"#,
        "E0368",
    );
    reject(
        r#"
func digest<T: Hashable>(_ value: T) { Hasher().combine(value) }
func check(_ key: any Hashable) { digest(key) }
"#,
        "E0368",
    );
    reject(
        r#"
trait Peer { func matches(_ others: [Self?]) -> Bool }
func same<T: Peer>(_ a: T) -> Bool { a.matches([.some(a)]) }
func check(_ a: any Peer) -> Bool { same(a) }
"#,
        "E0368",
    );
}

#[test]
fn generic_bounds_cannot_recover_hidden_dispatch_requirements() {
    for requirement in [
        "static func make() -> Int",
        "func inspect<T>(_ value: T) -> Int",
        "associatedtype Item; func next() -> Self.Item?",
        "func duplicate() -> Self",
    ] {
        reject(
            &format!(
                r#"
trait Source {{ {requirement} }}
func accept<T: Source>(_ source: T) {{}}
func check(_ source: any Source) {{ accept(source) }}
"#
            ),
            "E0368",
        );
    }
}

#[test]
fn erased_values_keep_available_methods_and_optional_presence_checks() {
    let result = check_source(
        "supported.finch",
        r#"
trait Named { func name() -> String }
trait Ranked: Equatable { func rank() -> Int }
trait Peer { func label() -> String; func matches(_ other: Self) -> Bool }
func name<T: Named>(_ value: T) -> String { value.name() }
func check(_ item: any Named & Ranked, _ peer: any Peer, _ maybe: (any Equatable)?) {
    let narrowed: any Ranked = item
    _ = narrowed.rank()
    _ = name(item)
    _ = peer.label()
    _ = maybe != nil
    _ = nil == maybe
}
"#,
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics.diagnostics());
}
