//! A caller that knows only a trait checks the conditions that the trait
//! states. So an implementing method may not need more than those, or a value
//! that is not `Send` could reach two tasks.

use finch_sema::check_source;

/// The errors as (code, marked text, message).
fn errors(source: &str) -> Vec<(String, String, String)> {
    let checked = check_source("conditions.finch", source);
    let found = checked.diagnostics.diagnostics();
    let mut out = Vec::new();
    for error in found.iter().filter(|d| d.is_error()) {
        let marked = error.primary_span().and_then(|s| source.get(s.range()));
        out.push((
            error.code.map(|c| c.to_string()).unwrap_or_default(),
            marked.unwrap_or_default().to_owned(),
            error.message.clone(),
        ));
    }
    out
}

const TYPES: &str = "
trait Source { associatedtype Item
    func get() -> Self.Item }
trait Base { func base() -> Int }
trait More: Base { func more() -> Int }
struct Mine {}
struct Pair<A, B> { let a: A
    let b: B }
";

#[test]
fn a_method_may_not_need_what_the_trait_does_not_promise() {
    for (needs, implementation) in [
        (
            "U.Item: Send",
            "trait T { func f<U: Source>(_ x: U) }
             impl T for Mine { func f<U: Source>(_ x: U) where U.Item: Send {} }",
        ),
        (
            "U.Item == Int",
            "trait T { func f<U: Source>(_ x: U) }
             impl T for Mine { func f<U: Source>(_ x: U) where U.Item == Int {} }",
        ),
        (
            "U: More",
            "trait T { func f<U: Base>(_ x: U) }
             impl T for Mine { func f<U: More>(_ x: U) {} }",
        ),
        (
            // The condition is on a parameter of the implementation.
            "A.Item == Int",
            "trait T { func f() }
             impl<A: Source> T for Pair<A, Int> { func f() where A.Item == Int {} }",
        ),
        (
            "U.Item: Debug",
            "trait T { func f<U: Source>(_ x: U) where U.Item: Equatable }
             impl T for Mine { func f<U: Source>(_ x: U) where U.Item: Debug {} }",
        ),
    ] {
        let found = errors(&format!("{TYPES}{implementation}"));
        assert_eq!(found.len(), 1, "{implementation}\n{found:?}");
        let (code, _, message) = &found[0];
        assert_eq!(code, "E0271", "{found:?}");
        assert!(message.contains(&format!("needs `{needs}`")), "{message}");
    }
}

#[test]
fn a_method_may_repeat_or_weaken_what_the_trait_promises() {
    for implementation in [
        "trait T { func f<U: Source>(_ x: U) where U.Item: Send }
         impl T for Mine { func f<V: Source>(_ x: V) where V.Item: Send {} }",
        "trait T { func f<U: Source>(_ x: U) where U.Item: Hashable }
         impl T for Mine { func f<U: Source>(_ x: U) where U.Item: Equatable {} }",
        // A supertrait asks for less.
        "trait T { func f<U: More>(_ x: U) }
         impl T for Mine { func f<U: Base>(_ x: U) {} }",
        "trait T { func f<U: More>(_ x: U) }
         impl T for Mine { func f<U>(_ x: U) {} }",
        "trait T { func f() }
         impl<A: Source> T for Pair<A, Int> where A.Item == Int { func f() where A.Item == Int {} }",
        "trait T { associatedtype Out: Send
             func f<U: Source>(_ x: U) -> Self.Out where U.Item == Self.Out }
         impl T for Mine { func f<U: Source>(_ x: U) -> Int where U.Item == Int { 1 } }",
    ] {
        let source = format!("{TYPES}{implementation}");
        assert_eq!(errors(&source), [], "{implementation}");
    }
}

#[test]
fn implementations_for_tuples_and_functions_may_not_overlap() {
    let types = "trait Q {}\ntrait X { func x() }\n";
    for (first, second) in [
        ("<A: Q, B: Q> X for (A, B)", " X for (Int, Int)"),
        (" X for (Int, Int)", "<A, B> X for (A, B)"),
        ("<A> X for (A, Int)", "<A> X for (Int, A)"),
        ("<A> X for [(A, Int)]", " X for [(Bool, Int)]"),
    ] {
        let source =
            format!("{types}impl{first} {{ func x() {{}} }}\nimpl{second} {{ func x() {{}} }}");
        let found = errors(&source);
        assert_eq!(found.len(), 1, "{source}\n{found:?}");
        assert_eq!(found[0].0, "E0265");
    }
    for (first, second) in [
        (" X for (Int, Int)", " X for (Int, Bool)"),
        ("<A> X for (A, A, A)", "<A, B> X for (A, B)"),
        ("<A> X for (A, Int)", "<A> X for (A, Bool)"),
    ] {
        let source =
            format!("{types}impl{first} {{ func x() {{}} }}\nimpl{second} {{ func x() {{}} }}");
        assert_eq!(errors(&source), [], "{source}");
    }
}
