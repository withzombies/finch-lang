//! Implementations for every type that need each other can never be used. The
//! compiler says so and does not search for ever.

use finch_sema::check_source;

fn errors(source: &str) -> Vec<(String, String)> {
    let checked = check_source("cycles.finch", source);
    let found = checked.diagnostics.diagnostics().iter();
    let found = found.filter(|d| d.is_error()).map(|d| {
        let at = checked.source_map.snippet(d.labels[0].span);
        let code = d.code.map(|c| c.to_string()).unwrap_or_default();
        (code, format!("{}\n{}", d.message, at.unwrap_or_default()))
    });
    found.collect()
}

const USE: &str = "
struct S {}
func f<T: A>(_ t: T) -> String { t.a() }
func main() { print(f(S())) }";

#[test]
fn a_ring_is_refused_where_it_is_declared() {
    for (source, text) in [
        (
            "trait A { func a() -> String { \"a\" } }\nimpl<T: A> A for T {}",
            "this implementation of `A` needs `A` itself\nimpl<T: A> A for T {}",
        ),
        (
            "trait A { func a() -> String }
             trait B { func b() -> String }
             impl<T: B> A for T { func a() -> String { \"a\" } }
             impl<T: A> B for T { func b() -> String { \"b\" } }",
            "` for every type need each other\nimpl<T: ",
        ),
    ] {
        let found = errors(&format!("{source}{USE}"));
        let rings: Vec<_> = found.iter().filter(|e| e.0 == "E0376").collect();
        assert!(
            rings.len() == 1 && rings[0].1.contains(text),
            "{source}\n{found:#?}"
        );
        // The call has its own error, because `S` really has no `A`.
        assert!(
            found.len() == 2 && found.iter().any(|e| e.0 == "E0368"),
            "{found:#?}"
        );
    }
}

#[test]
fn a_condition_that_ends_is_no_ring() {
    for source in [
        // Each step looks at a smaller type.
        "trait A { func a() -> String }
         impl A for Int { func a() -> String { \"i\" } }
         impl<T: A> A for [T] { func a() -> String { \"a\" } }
         func f() -> String { [[[1]]].a() }",
        "trait Has { associatedtype Item\n func item() -> Self.Item }
         trait A { func a() -> String }
         struct End {}
         struct Box<T> { let value: T }
         impl<T> Has for Box<T> { func item() -> T { self.value } }
         impl<T: Has> A for T where T.Item: Display { func a() -> String { f\"{self.item()}\" } }
         func f() -> String { Box(value: 1).a() }",
        // The lower trait has no implementation for every type.
        "trait A { func a() -> String }
         trait B: A { func b() -> String }
         impl<T: B> A for T { func a() -> String { self.b() } }
         struct S {}
         impl B for S { func b() -> String { \"b\" } }
         func f() -> String { S().a() }",
    ] {
        assert_eq!(errors(source), [], "{source}");
    }
}

/// The associated type of a type can be that type again. Then no step is
/// smaller, and the search has to stop by itself.
#[test]
fn a_search_without_an_end_stops() {
    let found = errors(
        "trait Has { associatedtype Item\n func item() -> Self.Item }
         trait A { func a() -> String }
         struct S {}
         impl Has for S { func item() -> S { self } }
         impl<T: Has> A for T where T.Item: A { func a() -> String { \"\" } }
         func f() -> String { S().a() }",
    );
    assert!(found.len() == 1 && found[0].0 == "E0358", "{found:#?}");
}
