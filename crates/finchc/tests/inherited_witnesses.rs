//! Witness layout must agree at boxing, generic specialization, method
//! calls and narrowing, in both native build profiles.

#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

fn run_profiles(name: &str, source: &str, expected: &[u8]) {
    for release in [false, true] {
        let (_dir, bin) = common::build_finch_profile(name, source, release);
        let output = common::run_bounded(&mut Command::new(bin), Duration::from_secs(15));
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{name} (release={release}) {output:?}"
        );
        assert_eq!(output.stdout, expected, "{name} (release={release})");
    }
}

#[test]
fn diamond_inheritance_and_reordered_witnesses() {
    run_profiles(
        "inherit",
        r#"
trait Root {
    func id() -> Int
    func title() -> String { "base" }
}
trait First: Root { func times(_ factor: Int) -> Int }
trait Second: Root { func plus(_ offset: Int) -> Int }
trait Child: First & Second { func code() -> Int }
trait Extra { func extra() -> String }

struct Card { let number: Int }
impl Root for Card {
    func id() -> Int { self.number }
}
impl First for Card { func times(_ factor: Int) -> Int { self.number * factor } }
impl Second for Card { func plus(_ offset: Int) -> Int { self.number + offset } }
impl Child for Card { func code() -> Int { self.number + 100 } }
impl Extra for Card { func extra() -> String { "extra" } }

func read<T: Root>(_ item: T) -> Int { item.id() }
func fromChild<T: Child>(_ item: T) -> Int {
    item.times(2) + item.plus(3) + item.id() + item.code()
}
func narrow(_ item: any Child) -> any Root { item }
func inspect(_ item: any Child & Extra) {
    precondition(item.id() == 7 && item.title() == "base")
    precondition(item.times(3) == 21 && item.plus(40) == 47)
    precondition(item.code() == 107 && item.extra() == "extra")
    precondition(read(item) == 7 && fromChild(item) == 138)
    let explicit: any Child & Root & Extra = item
    precondition(explicit.id() == 7 && explicit.extra() == "extra")
    let prefix: any Child = item
    precondition(fromChild(prefix) == 138)
    let root = narrow(prefix)
    precondition(root.id() == 7 && root.title() == "base")
    let reordered: any Extra & Second = item
    precondition(reordered.extra() == "extra" && reordered.plus(9) == 16)
    precondition(reordered.title() == "base" && read(reordered) == 7)
}

func main() {
    let card = Card(number: 7)
    precondition(read(card) == 7 && fromChild(card) == 138)
    let child: any Child = card
    precondition(fromChild(child) == 138)
    inspect(card)
    print("inherited ok")
}
"#,
        b"inherited ok\n",
    );
}

#[test]
fn erased_hashes_match_the_generic_and_concrete_methods() {
    run_profiles(
        "hash",
        r#"
trait Badge: Hashable { func code() -> Int }
struct Key: Equatable, Hashable { let name: String; let rank: Int }
impl Badge for Key { func code() -> Int { self.rank } }
struct Custom: Equatable { let value: Int }
impl Hashable for Custom {
    func hash(into hasher: Hasher) { hasher.combine(self.value + 1) }
}
func direct<T: Hashable>(_ value: T) -> Int {
    let h = Hasher()
    value.hash(into: h)
    return h.finish()
}
func erased(_ value: any Hashable) -> Int {
    let h = Hasher()
    value.hash(into: h)
    return h.finish()
}
func inherited(_ value: any Badge) -> Int {
    let h = Hasher()
    value.hash(into: h)
    precondition(value.code() == 12)
    precondition(erased(value) == h.finish())
    return h.finish()
}
func check<T: Hashable>(_ value: T) {
    let h = Hasher()
    h.combine(value)
    let expected = h.finish()
    let box: any Hashable = value
    precondition(direct(value) == expected)
    precondition(erased(box) == expected)
}
func both(_ item: any Debug & Hashable) {
    precondition(item.debugDescription() == "42")
    let key: any Hashable = item
    precondition(erased(key) == direct(42))
    let reverse: any Hashable & Debug = item
    precondition(reverse.debugDescription() == "42")
    precondition(erased(reverse) == direct(42))
}
func main() {
    check(42)
    check("swift")
    check(true)
    let key = Key(name: "k", rank: 12)
    check(key)
    precondition(inherited(key) == direct(key))
    check(Custom(value: 25))
    check([Custom(value: 1), Custom(value: 2)])
    let missing: String? = nil
    check(missing)
    let present: String? = .some("text")
    check(present)
    check(())
    check(Set.from([3, 2, 1]))
    check((1, "a"))
    check((Custom(value: 1), missing, (true, 2)))
    check(1.5)
    precondition(erased((1, "a")) != erased((2, "a")))
    precondition(erased(0.0) == erased(-0.0))
    precondition(erased(1) != erased(2))
    precondition(erased(Custom(value: 2)) == direct(3))
    both(42)
    print("hash ok")
}
"#,
        b"hash ok\n",
    );
}

#[test]
fn values_that_hold_boxed_text_print_the_boxed_value() {
    run_profiles(
        "boxed_text",
        r#"
func show(_ value: any Debug) -> String { value.debugDescription() }
func main() {
    let debug: any Debug = "x"
    let late: TimeoutError<any Debug> = .operation(debug)
    print(f"{late!r}")
    print(show(late))
    print(show([debug]))
    print(show(["k": debug]))
    let display: any Display = "y"
    let shown: TimeoutError<any Display> = .operation(display)
    print(f"{shown}")
}
"#,
        b"TimeoutError.operation(\"x\")\nTimeoutError.operation(\"x\")\n[\"x\"]\n[\"k\": \"x\"]\ny\n",
    );
}
