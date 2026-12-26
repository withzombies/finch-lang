//! A trait can require a property. A stored field, a computed property, a
//! native property or `var` in the `impl` satisfies it.

use finch_sema::{ModuleInput, PackageInput, SemaConfig, check_package, check_source};

const TRAITS: &str = "
trait Sized { var count: Int
    var isEmpty: Bool { self.count == 0 } }
trait Named { var name: String }
trait Both: Sized & Named {}
trait Firsts { associatedtype Item
    var first: Self.Item? }
struct Shelf { let count: Int }
class Tally { var count: Int }
";

type Found = Vec<(String, String, Vec<String>)>;

fn errors(source: &str) -> Found {
    let source = format!("{TRAITS}{source}");
    let checked = check_source("properties.finch", &source);
    let found = checked.diagnostics.diagnostics().iter();
    let found = found.filter(|d| d.is_error()).map(|d| {
        let code = d.code.map(|c| c.to_string()).unwrap_or_default();
        let label = d.labels.first().and_then(|l| l.message.clone());
        let help = d.suggestions.iter().map(|s| s.message.clone());
        let text = format!("{}\n{}", d.message, label.unwrap_or_default());
        (code, text, help.collect())
    });
    found.collect()
}

#[test]
fn every_kind_of_property_satisfies_the_trait() {
    for source in [
        "impl Sized for Shelf {}\nfunc f(_ s: Shelf) -> Bool { s.isEmpty && s.count == 1 }",
        "impl Sized for Tally {}",
        "struct Row { let cells: [Int]
            var count: Int { self.cells.count } }
         impl Sized for Row {}",
        "impl<T> Sized for [T] {}\nimpl<K: Hashable, V> Sized for [K: V] {}
         impl<T: Hashable> Sized for Set<T> {}\nimpl Sized for String {}",
        // The property has the type of the parameter.
        "impl<T> Firsts for [T] {}\nfunc f<S: Firsts>(_ s: S) -> S.Item? { s.first }
         func g() -> Int? { f([1]) }",
        // An enum has no properties of its own.
        "enum Coin { case heads
            case tails }
         impl Sized for Coin { var count: Int { 2 } }
         func f(_ c: Coin) -> Int { c.count }",
        // Through a supertrait, an optional and an associated type.
        "func f<B: Both>(_ b: B) -> String { b.name + f\"{b.count}\" }",
        "func f(_ b: (any Both)?) -> Int { b?.count ?? 0 }",
        "trait Maker { associatedtype Made: Sized\n func make() -> Self.Made }
         func f<M: Maker>(_ m: M) -> Int { m.make().count }",
        // One block for both traits.
        "impl Both for Shelf { var name: String { \"shelf\" } }\nimpl Sized for Shelf {}",
        // A property can hold a function.
        "trait Runs { var run: () -> Int }\nstruct Job { let run: () -> Int }\nimpl Runs for Job {}
         func f<R: Runs>(_ r: R) -> Int { r.run() }",
        // A blanket reads what its bound promises.
        "impl<T: Sized> Named for T { var name: String { f\"{self.count}\" } }
         func f<T: Sized>(_ t: T) -> String { t.name }",
        // A method and a property are two names.
        "trait Counts { func count() -> Int }
         func f<T: Sized & Counts>(_ t: T) -> Int { t.count() + t.count }",
        "actor Desk { var count: Int }\nimpl Sized for Desk {}
         func f(_ d: Desk) -> Bool { d.isEmpty }",
    ] {
        assert_eq!(errors(source), [], "{source}");
    }
}

fn refused(source: &str, code: &str, text: &str, advice: &str) {
    let found = errors(source);
    assert!(
        found.len() == 1
            && found[0].0 == code
            && found[0].1.contains(text)
            && found[0].2.join("\n").contains(advice),
        "{source}\n{found:#?}"
    );
}

#[test]
fn a_missing_or_different_property_is_an_error() {
    refused(
        "struct S {}\nimpl Sized for S {}",
        "E0274",
        "missing required property `count` in `impl Sized for S`",
        "give `S` a property `count`, or write `var count: Int { ... }` here",
    );
    refused(
        "struct S { let count: String }\nimpl Sized for S {}",
        "E0273",
        "type of `count` is `String`, expected `Int`",
        "",
    );
    refused(
        "struct S {}\nimpl Sized for S { func count() -> Int { 1 } }",
        "E0275",
        "`count` is a property of trait `Sized`, and this is a method",
        "",
    );
    refused(
        "trait Counts { func count() -> Int }\nimpl Counts for Shelf { var count: Int { 1 } }",
        "E0275",
        "`count` is a method of trait `Counts`, and this is a property",
        "",
    );
    refused(
        "impl Sized for Shelf { var size: Int { 1 } }",
        "E0275",
        "property `size` is not a member of trait `Sized`",
        "",
    );
    refused(
        "impl Named for Shelf { var name: String { 1 } }",
        "E0371",
        "",
        "",
    );
    refused(
        "impl Both for Shelf { var name: String { \"\" } }",
        "E0266",
        "`Sized`",
        "impl Sized for Shelf",
    );
}

#[test]
fn a_property_is_only_read() {
    refused(
        "func f<T: Sized>(_ t: T) -> Int { t.count() }",
        "E0358",
        "`count` is a property of `T`, not a method",
        "",
    );
    for write in [
        "func f<T: Sized>(_ t: T) { t.count = 1 }",
        "func f(_ t: any Sized) { t.count += 1 }",
    ] {
        assert_eq!(errors(write).len(), 1, "{:#?}", errors(write));
    }
    refused(
        "trait Copied { var twin: Self }\nfunc f(_ t: any Copied) { _ = t.twin }",
        "E0277",
        "",
        "",
    );
}

#[test]
fn two_traits_with_one_property_need_a_choice() {
    refused(
        "trait Long { var count: Int }
         enum Coin { case heads }
         impl Sized for Coin { var count: Int { 1 } }
         impl Long for Coin { var count: Int { 2 } }
         func f(_ c: Coin) -> Int { c.count }",
        "E0278",
        "ambiguous read of trait property `count`",
        "let value: any Long",
    );
    // The property of the type itself comes first.
    let source = "trait Long { var count: Int }\nimpl Long for Shelf {}\nimpl Sized for Shelf {}
        func f(_ s: Shelf) -> Int { s.count }";
    assert_eq!(errors(source), []);
}

#[test]
fn the_declaration_has_one_form() {
    for (source, code, advice) in [
        (
            "trait A { var n: Int { get } }",
            "E0123",
            "write `var n: Int`",
        ),
        (
            "trait A { var n: Int { get set } }",
            "E0123",
            "Use a method for a change",
        ),
        ("trait A { var n: Int = 3 }", "E0123", "write a default as"),
        ("trait A { let n: Int }", "E0100", "write `var`"),
        (
            "trait A { static var n: Int }",
            "E0100",
            "write `static func`",
        ),
        (
            "impl Sized for Shelf { var count: Int }",
            "E0123",
            "satisfies the trait without this line",
        ),
    ] {
        let found = errors(source);
        assert!(
            found.len() == 1 && found[0].0 == code && found[0].2.join(" ").contains(advice),
            "{source}\n{found:#?}"
        );
    }
}

/// The field is private, so the module of the trait cannot pass it on.
#[test]
fn a_private_field_of_another_module_does_not_count() {
    let mut input = PackageInput::single_file(
        "src/app.finch",
        "import shop
         trait Sized { var count: Int }
         impl Sized for shop.Cart {}",
    );
    let source = "pub struct Cart { let count: Int }";
    input.modules.push(ModuleInput {
        name: "shop".into(),
        package_name: None,
        files: vec![("src/shop.finch".into(), source.into())],
    });
    let out = check_package(&input, SemaConfig::default());
    let found = format!("{:?}", out.diagnostics);
    assert!(found.contains("E0274"), "{found}");
    assert!(found.contains("make `count` of `Cart` public"), "{found}");
}
