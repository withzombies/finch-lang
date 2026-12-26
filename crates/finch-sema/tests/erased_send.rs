//! `any Clock` can go to another task if `Clock` needs `Send`. Every way to
//! make such a value checks that.

use finch_sema::check_source;

const TRAITS: &str = "
import tasks
trait Timed: Send { func now() -> Int }
trait Paced: Timed { func pace() -> Int }
trait Steady: Shown & Paced {}
trait Shown { func shown() -> Int }
struct Wall {}
impl Timed for Wall { func now() -> Int { 1 } }
impl Paced for Wall { func pace() -> Int { 2 } }
impl Shown for Wall { func shown() -> Int { 3 } }
impl Steady for Wall {}
class Count { var n: Int }
impl Shown for Count { func shown() -> Int { self.n } }
struct Held { let clock: any Timed }
struct Pair<T> { let value: T }
enum Kept { case some(any Steady)
    case none }
typealias Clocks = [any Paced]
func crosses<T: Send>(_ t: T) -> T { t }
func share(_ f: (() -> Int) & Send) -> Int { f() }
";

fn errors(source: &str) -> Vec<(String, String)> {
    let source = format!("{TRAITS}{source}");
    let checked = check_source("send.finch", &source);
    let found = checked.diagnostics.diagnostics().iter();
    let found = found.filter(|d| d.is_error()).map(|d| {
        let code = d.code.map(|c| c.to_string()).unwrap_or_default();
        let label = d.labels.first().and_then(|l| l.message.clone());
        (
            code,
            format!("{}\n{}", d.message, label.unwrap_or_default()),
        )
    });
    found.collect()
}

#[test]
fn a_value_of_a_sendable_trait_can_cross() {
    for source in [
        "func f(_ c: any Timed) { _ = crosses(c) }",
        "func f(_ c: any Paced) { _ = crosses(c) }",
        "func f(_ c: any Steady) { _ = crosses([1: [c]]) }",
        "func f(_ c: any Shown & Timed) { _ = crosses(c) }",
        "func f(_ c: Held) { _ = crosses(c) }",
        "func f(_ c: Kept) { _ = crosses(Pair(value: c)) }",
        "func f(_ c: Clocks) { _ = crosses(c) }",
        "func f(_ c: any Paced) -> Int { share({ c.pace() + c.now() }) }",
        "func f(_ c: any Paced) -> Int { par let a = c.pace()
            par let b = c.now()
            return a + b }",
        // Both spellings are one type.
        "func f(_ c: [any Timed & Send]) -> [any Timed] { c }
         func g(_ c: [any Timed]) -> [any Timed & Send] { c }",
        "func f(_ c: any Steady) -> any Shown & Send { c }",
        "func f<T: Paced>(_ c: T) -> any Timed { c }",
        "actor Keeper { var clock: any Timed }
         impl Keeper { func swap(_ next: any Timed) -> any Timed { let old = self.clock
            self.clock = next
            return old } }",
    ] {
        assert_eq!(errors(source), [], "{source}");
    }
}

#[test]
fn a_value_that_cannot_cross_never_gets_the_type() {
    for (source, code) in [
        // The trait itself is refused.
        (
            "impl Timed for Count { func now() -> Int { self.n } }",
            "E0266",
        ),
        (
            "impl<T> Timed for Pair<T> { func now() -> Int { 1 } }",
            "E0266",
        ),
        (
            "struct Late { let run: () -> Int }
          impl Timed for Late { func now() -> Int { self.run() } }",
            "E0266",
        ),
        (
            "trait Own: Send { func own() -> Int }\nimpl<T: Shown> Own for T { func own() -> Int { 1 } }",
            "E0266",
        ),
        // The condition of the implementation fails for this argument.
        (
            "impl<T: Send> Timed for Pair<T> { func now() -> Int { 1 } }
          func f(_ c: Count) -> any Timed { Pair(value: c) }",
            "E0371",
        ),
        // From a box that promises less.
        ("func f(_ c: any Shown) -> any Shown & Send { c }", "E0370"),
        ("func f(_ c: any Shown) -> any Timed { c }", "E0371"),
        (
            "func f(_ c: any Steady) -> any Shown { c }
          func g(_ c: any Steady) { _ = crosses(f(c)) }",
            "E0368",
        ),
        // A box in a container has the type of its elements.
        (
            "func f(_ c: [any Shown]) -> [any Shown & Send] { c }",
            "E0371",
        ),
        ("func f(_ c: any Shown) { _ = crosses(c) }", "E0368"),
    ] {
        let found = errors(source);
        assert!(
            found.len() == 1 && found[0].0 == code,
            "{source}\nexpected {code}: {found:#?}"
        );
    }
}

/// A message shows the type as it is written.
#[test]
fn the_name_leaves_out_an_implied_send() {
    let found =
        errors("func f(_ c: any Paced) -> Int { c }\nfunc g(_ c: any Shown & Send) -> Int { c }");
    assert!(found[0].1.contains("found `any Paced`"), "{found:#?}");
    assert!(
        found[1].1.contains("found `any Shown & Send`"),
        "{found:#?}"
    );
}
