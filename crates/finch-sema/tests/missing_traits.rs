//! A failed bound names the small trait that is missing and the way to it.

use finch_sema::check_source;

const TRAITS: &str = "
trait Eq { func same(_ other: Self) -> Bool }
trait Ord: Eq { func below(_ other: Self) -> Bool }
trait Shown { func shown() -> String }
trait Both: Ord & Shown {}
impl<T: Ord & Shown> Both for T {}
struct S {}
struct Seen {}
impl Shown for Seen { func shown() -> String { \"seen\" } }
struct Box<T> { let value: T }
impl<T: Eq> Eq for Box<T> { func same(_ other: Box<T>) -> Bool { true } }
trait Source { associatedtype Item
    func get() -> Self.Item }
impl Source for Seen { func get() -> Int { 1 } }
trait Texts {}
struct Wrap<T> { let value: T }
impl<T: Source> Texts for Wrap<T> where T.Item == String {}
";

/// The only error: its label, notes and help.
fn explained(source: &str) -> (String, Vec<String>, Vec<String>) {
    let source = format!("{TRAITS}{source}");
    let checked = check_source("missing.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = &errors[0];
    let help = error.suggestions.iter().map(|s| s.message.clone());
    (
        error.labels[0].message.clone().unwrap_or_default(),
        error.notes.clone(),
        help.collect(),
    )
}

#[test]
fn the_label_names_the_missing_supertrait() {
    let (label, notes, _) = explained("func f<T: Ord>(_ t: T) {}\nfunc use() { f(S()) }");
    assert_eq!(
        label,
        "`S` does not conform to `Ord`: it has no `Eq`, which `Ord` needs"
    );
    assert_eq!(notes, [] as [&str; 0]);
    // The supertrait is there. Only `Ord` itself is missing.
    let (label, ..) = explained(
        "impl Eq for S { func same(_ other: S) -> Bool { true } }
         func f<T: Ord>(_ t: T) {}\nfunc use() { f(S()) }",
    );
    assert_eq!(label, "`S` does not conform to `Ord`");
}

#[test]
fn the_notes_lead_through_every_step() {
    let (label, notes, _) = explained("func f<T: Both>(_ t: T) {}\nfunc use() { f(Seen()) }");
    assert_eq!(
        label,
        "`Seen` does not conform to `Both`: it has no `Ord`, which `Both` needs"
    );
    assert_eq!(notes, ["`Seen` has no `Eq`, which `Ord` needs"]);
}

#[test]
fn a_part_of_the_type_can_be_the_reason() {
    let (label, notes, _) =
        explained("func f<T: Eq>(_ t: T) {}\nfunc use() { f(Box(value: Box(value: S()))) }");
    assert_eq!(
        label,
        "`Box<Box<S>>` does not conform to `Eq`: `Box<Box<S>>` conforms to `Eq` only if `Box<S>` does"
    );
    assert_eq!(notes, ["`Box<S>` conforms to `Eq` only if `S` does"]);
    let (label, ..) = explained("func f<T: Equatable>(_ t: T) {}\nfunc use() { f([[S()]]) }");
    assert!(label.ends_with("only if `[S]` does"), "{label}");
    let (label, ..) = explained("func f(_ t: [[S]: Int]) {}");
    assert!(label.contains("`Hashable` only if `S` does"), "{label}");
    // The condition is an equality.
    let (label, ..) =
        explained("func f<T: Texts>(_ t: T) {}\nfunc use() { f(Wrap(value: Seen())) }");
    assert!(
        label.ends_with("only if `T.Item == String`, and `T.Item` is `Int`"),
        "{label}"
    );
}

#[test]
fn a_type_parameter_needs_a_bound() {
    let (label, _, help) = explained("func f<T: Ord>(_ t: T) {}\nfunc use<U: Eq>(_ u: U) { f(u) }");
    assert_eq!(label, "`U` does not conform to `Ord`");
    assert_eq!(
        help,
        ["add the bound where `U` is declared, as in `<U: Ord>`"]
    );
    let (_, _, help) = explained(
        "func f<T: Source>(_ t: T) where T.Item: Eq {}\nfunc use<U: Source>(_ u: U) { f(u) }",
    );
    assert_eq!(help, ["add the condition `where U.Item: Eq`"]);
}

#[test]
fn other_places_explain_it_too() {
    let reason = "it has no `Eq`, which `Ord` needs";
    for source in [
        "func f(_ o: any Ord) {}\nfunc use() { f(S()) }",
        "struct Held<T: Ord> { let t: T }\nfunc f(_ h: Held<S>) {}",
        "trait Maker { associatedtype Made: Ord\n func make() -> Self.Made }
         impl Maker for S { func make() -> S { self } }",
        "func f<T: Source>(_ t: T) where T.Item: Ord {}
         impl Source for S { func get() -> S { self } }
         func use() { f(S()) }",
    ] {
        let (label, ..) = explained(source);
        assert!(label.contains(reason), "{source}\n{label}");
    }
}

/// The declarations have their own error. The call names each trait once.
#[test]
fn a_ring_is_explained_once() {
    let source = "trait A { func a() }
        trait B { func b() }
        impl<T: B> A for T { func a() {} }
        impl<T: A> B for T { func b() {} }
        struct S {}
        func f<T: A>(_ t: T) {}
        func use() { f(S()) }";
    let checked = check_source("ring.finch", source);
    let errors = checked.diagnostics.diagnostics();
    let code = |d: &finch_sema::Diagnostic| d.code.map(|c| c.to_string());
    let call = errors.iter().find(|d| code(d).as_deref() == Some("E0368"));
    let notes = call.map(|d| d.notes.clone()).unwrap_or_default();
    assert_eq!(notes, ["`S` has no `A`, which `B` needs"], "{errors:#?}");
}
