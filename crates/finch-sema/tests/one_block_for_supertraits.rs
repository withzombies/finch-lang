//! One `impl` block can hold the methods of the supertraits.

use finch_sema::check_source;

const TRAITS: &str = "
trait Addable { func adding(_ other: Self) -> Self }
trait Named { func name() -> String { \"thing\" } }
trait Doubling: Addable & Named { func doubled() -> Self }
trait Deep: Doubling { func deep() }
struct Meters { let n: Int }
struct Box<T> { let value: T }
";

/// Each error as its code, the marked text and everything that it says.
fn errors(source: &str) -> Vec<(String, String, String)> {
    let source = format!("{TRAITS}{source}");
    let checked = check_source("blocks.finch", &source);
    let found = checked.diagnostics.diagnostics();
    let errors = found.iter().filter(|d| d.is_error());
    errors
        .map(|error| {
            let marked = error.primary_span().and_then(|s| source.get(s.range()));
            let labels = error
                .labels
                .iter()
                .map(|l| l.message.clone().unwrap_or_default());
            let labels: Vec<_> = labels.collect();
            let help = error.suggestions.iter().map(|s| s.message.clone());
            let help: Vec<_> = help.collect();
            (
                error.code.map(|c| c.to_string()).unwrap_or_default(),
                marked.unwrap_or_default().to_owned(),
                format!(
                    "{}\n{}\n{}",
                    error.message,
                    labels.join("\n"),
                    help.join("\n")
                ),
            )
        })
        .collect()
}

fn one(source: &str, code: &str, marked: &str, says: &[&str]) {
    let found = errors(source);
    assert_eq!(found.len(), 1, "{source}\n{found:#?}");
    assert_eq!(found[0].0, code, "{found:#?}");
    assert!(found[0].1.starts_with(marked), "{found:#?}");
    for part in says {
        assert!(found[0].2.contains(part), "{part}\n{found:#?}");
    }
}

const ADDING: &str = "func adding(_ other: Meters) -> Meters { Meters(n: self.n + other.n) }";
const DOUBLED: &str = "func doubled() -> Meters { self.adding(self) }";

#[test]
fn a_supertrait_without_a_method_in_the_block_is_not_implemented() {
    // `Named` has only defaults. The block does not claim it.
    one(
        &format!("impl Doubling for Meters {{ {ADDING} {DOUBLED} }}"),
        "E0266",
        "impl Doubling for Meters",
        &[
            "`Meters` implements `Doubling` and not its supertrait `Named`",
            "write `impl Named for Meters {}`",
        ],
    );
    assert_eq!(
        errors(&format!(
            "impl Doubling for Meters {{ {ADDING} {DOUBLED} }}\nimpl Named for Meters {{}}"
        )),
        []
    );
}

#[test]
fn every_missing_supertrait_is_in_one_error() {
    one(
        "impl Deep for Meters { func deep() {} }",
        "E0266",
        "impl Deep for Meters",
        &[
            "not its supertraits `Doubling`, `Addable` and `Named`",
            "put `doubled()` of `Doubling` into this block, or write `impl Doubling for Meters`",
            "put `adding(_:)` of `Addable` into this block",
            "write `impl Named for Meters {}`",
        ],
    );
    // `Doubling` reports its own.
    one(
        "impl Deep for Meters { func deep() {} }
         impl Doubling for Meters { func doubled() -> Meters { self } }
         impl Named for Meters {}",
        "E0266",
        "impl Doubling for Meters",
        &["not its supertrait `Addable`"],
    );
    one(
        "struct Key: Hashable { let n: Int }",
        "E0266",
        "Hashable",
        &["name `Equatable` beside `Hashable`, or write `impl Equatable for Key`"],
    );
}

#[test]
fn a_method_of_no_supertrait_is_refused() {
    one(
        &format!(
            "impl Named for Meters {{}}\nimpl Doubling for Meters {{ {ADDING} {DOUBLED} func other() {{}} }}"
        ),
        "E0275",
        "func other()",
        &["`other()` is not a member of trait `Doubling` or of its supertraits"],
    );
}

#[test]
fn a_name_in_two_supertraits_needs_two_blocks() {
    let source = "trait Second { func name() -> String { \"second\" } }
        trait Both: Named & Second {}
        impl Both for Meters { func name() -> String { \"m\" } }";
    // `Named` and `Second` are still missing, and that error comes first.
    let found = errors(source).split_off(1);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0275", "{found:#?}");
    assert!(found[0].1.starts_with("func name()"), "{found:#?}");
    assert!(
        found[0]
            .2
            .contains("write a separate `impl` for `Named` and for `Second`"),
        "{found:#?}"
    );
    assert_eq!(
        errors(
            "trait Second { func name() -> String { \"second\" } }
             trait Both: Named & Second {}
             impl Both for Meters {}
             impl Named for Meters { func name() -> String { \"m\" } }
             impl Second for Meters { func name() -> String { \"m\" } }"
        ),
        []
    );
}

#[test]
fn a_second_implementation_is_reported_with_both_places() {
    let named = "impl Named for Meters {}";
    let block = format!("impl Doubling for Meters {{ {ADDING} {DOUBLED} }}");
    let other = format!("impl Addable for Meters {{ {ADDING} }}");
    for source in [
        format!("{named}\n{block}\n{other}"),
        format!("{named}\n{other}\n{block}"),
        "struct Id: Equatable { let n: Int }
         impl Hashable for Id { func hash(into hasher: Hasher) {}
            func equals(_ other: Id) -> Bool { true } }"
            .to_owned(),
    ] {
        let checked = check_source("blocks.finch", format!("{TRAITS}{source}"));
        let found = checked.diagnostics.diagnostics();
        assert_eq!(found.len(), 1, "{source}\n{found:#?}");
        assert_eq!(
            found[0].code.map(|c| c.to_string()).as_deref(),
            Some("E0265")
        );
        assert_eq!(found[0].labels.len(), 2, "{found:#?}");
    }
}

#[test]
fn the_conditions_of_the_block_hold_for_each_part() {
    let block = "impl<T: Debug> Doubling for Box<T> {
            func adding(_ other: Box<T>) -> Box<T> { self }
            func doubled() -> Box<T> { self } }
         impl<T> Named for Box<T> {}
         class Plain { let n: Int }
         func add<A: Addable>(_ a: A) -> A { a.adding(a) }";
    assert_eq!(
        errors(&format!("{block}\nfunc use() {{ _ = add(Box(value: 1)) }}")),
        []
    );
    let found = errors(&format!(
        "{block}\nfunc use() {{ _ = add(Box(value: Plain(n: 1))) }}"
    ));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0368", "{found:#?}");
}

#[test]
fn a_part_follows_the_rules_of_its_trait() {
    // Only a class can be a cursor, and only a struct has operators.
    one(
        "trait Peeking: Cursor { func peek() -> Self.Item? }
         impl Peeking for Meters { func peek() -> Int? { nil }
            func next() -> Int? { nil } }",
        "E0261",
        "func next()",
        &["only a `class` can implement"],
    );
}
