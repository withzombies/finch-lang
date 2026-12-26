//! Small traits that build on each other (`guide/src/traits-and-generics.md`).
//! Every program runs in both profiles and in the interpreter.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

/// The same output from both profiles and from the interpreter.
fn output(source: &str) -> String {
    output_with(source, &[&["run"], &["run", "--release"], &["interpret"]])
}

fn output_with(source: &str, modes: &[&[&str]]) -> String {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("traits.finch");
    std::fs::write(&input, source).expect("write testcase");
    let mut shown = Vec::new();
    for args in modes {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(*args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{source}\n{error}");
        shown.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    for (args, other) in modes.iter().zip(&shown) {
        assert_eq!(shown[0], *other, "{:?} and {args:?}", modes[0]);
    }
    shown.remove(0)
}

/// A supertrait's associated type in required and replaced methods, for a
/// plain, a generic and a native type, and through a blanket.
#[test]
fn a_lower_trait_names_the_associated_types_of_its_supertraits() {
    let shown = output(
        r#"
trait Lookup {
    associatedtype Key
    associatedtype Value
    func get(_ key: Self.Key) -> Self.Value?
}
trait Keyed: Lookup {
    func inserting(_ value: Self.Value, forKey key: Self.Key) -> Self
    func getOr(_ key: Self.Key, _ other: Self.Value) -> Self.Value { self.get(key) ?? other }
}
trait Bag: Sequence {
    func has(_ x: Self.Item) -> Bool where Self.Item: Equatable {
        for item in self { if item == x { return true } }
        return false
    }
    func plus(_ x: Self.Item) -> Self
}

// A generic type, with two parameters of its own in each block.
struct Table<K: Hashable, V> { let cells: [K: V] }
impl<K: Hashable, V> Lookup for Table<K, V> { func get(_ key: K) -> V? { self.cells[key] } }
impl<A: Hashable, B> Keyed for Table<A, B> {
    func inserting(_ value: B, forKey key: A) -> Table<A, B> {
        Table(cells: self.cells.inserting(value, forKey: key))
    }
}
// Native types.
impl<K: Hashable, V> Lookup for [K: V] { func get(_ key: K) -> V? { self[key] } }
impl<K: Hashable, V> Keyed for [K: V] {
    func inserting(_ value: V, forKey key: K) -> [K: V] { self.inserting(value, forKey: key) }
    func getOr(_ key: K, _ other: V) -> V { other }
}
impl<T> Bag for [T] { func plus(_ x: T) -> [T] { self.appending(x) } }
// A plain type whose items come from its cursor. It replaces `has`.
class Steps { let end: Int
    var n: Int }
impl Cursor for Steps {
    func next() -> Int? {
        if self.n >= self.end { return nil }
        self.n += 1
        return .some(self.n)
    }
}
struct Upto { let end: Int }
impl Sequence for Upto { func iter() -> Steps { Steps(end: self.end, n: 0) } }
impl Bag for Upto {
    func has(_ x: Int) -> Bool { x > 0 && x <= self.end }
    func plus(_ x: Int) -> Upto { Upto(end: self.end + x) }
}
// The supertrait comes from a blanket, and so does the lower trait.
trait Named { func name() -> String }
trait Calls { associatedtype Call
    func call(_ n: Int) -> Self.Call }
impl<T: Named> Calls for T { func call(_ n: Int) -> String { f"{self.name()}{n}" } }
trait Shout: Calls { func shout(_ call: Self.Call) -> Self.Call }
impl<T: Named> Shout for T { func shout(_ call: String) -> String { f"{call} {self.call(2)}!" } }
trait Reply: Shout { func reply(_ call: Self.Call) -> [Self.Call] }
struct Owl {}
impl Reply for Owl { func reply(_ call: String) -> [String] { [self.shout(call), "hoo"] } }
impl Named for Owl { func name() -> String { "owl" } }

func grow<C: Keyed>(_ c: C, _ k: C.Key, _ v: C.Value) -> C.Value { c.inserting(v, forKey: k).getOr(k, v) }
func bagged<B: Bag>(_ b: B, _ x: B.Item) -> Bool where B.Item: Equatable { b.has(x) || b.plus(x).has(x) }

func main() {
    let table = Table(cells: ["a": 1])
    print(f"{table.inserting(2, forKey: "b").getOr("b", 0)} {table.getOr("z", 9)} {grow(table, "c", 5)}")
    print(f"{["a": 1].inserting(2, forKey: "b").getOr("b", 7)} {grow([1: "x"], 2, "y")}")
    print(f"{["p"].has("p")} {[1].plus(3)!r} {bagged([1, 2], 3)} {Upto(end: 3).has(4)} {bagged(Upto(end: 3), 4)}")
    print(Owl().reply("hi").join(" "))
}
"#,
    );
    assert_eq!(
        shown,
        "2 9 5\n7 y\ntrue [1, 3] true false true\nhi owl2! hoo\n"
    );
}

/// `Self.Item` in an `impl`, also in the condition of a replaced default.
#[test]
fn an_implementation_can_name_its_own_associated_types() {
    let shown = output(
        r#"
trait Source {
    associatedtype Item
    func pair() -> (Self.Item, Self.Item)
    func get() -> Self.Item
    func same(_ x: Self.Item) -> Bool where Self.Item: Equatable { self.get() == x }
}
struct Cell<T> { let value: T }
impl<T> Source for Cell<T> {
    func pair() -> (Self.Item, Self.Item) { (self.get(), self.get()) }
    func get() -> T { self.value }
    func same(_ x: Self.Item) -> Bool where Self.Item: Equatable { !(self.value == x) }
}
impl<T> Cell<T> { func again() -> Self.Item { self.value } }
class Plain { let n: Int }
struct Walk { let cells: [Cell<Int>]
    let first: Walk.Item }
impl Sequence for Walk { func iter() -> iter.PullSource<Cell<Int>> { iter.pullFromArray(self.cells) } }

func same<S: Source>(_ s: S) -> Bool where S.Item: Equatable { s.same(s.get()) }
func main() {
    let (a, b) = Cell(value: "x").pair()
    print(f"{a}{b} {same(Cell(value: 1))} {Cell(value: 2).same(3)} {Cell(value: 4).again()}")
    print(Cell(value: Plain(n: 5)).get().n)
    print(Walk(cells: [], first: Cell(value: 6)).first.value)
}
"#
        .replacen('\n', "\nimport iter\n", 1)
        .as_str(),
    );
    assert_eq!(shown, "xx false true 4\n5\n6\n");
}
