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

/// The same output from both profiles. The interpreter has no tasks and actors.
fn compiled(source: &str) -> String {
    output_with(source, &[&["run"], &["run", "--release"]])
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

/// One block holds the methods of a trait and of its supertraits, at any depth.
#[test]
fn one_block_implements_a_trait_and_its_supertraits() {
    let shown = output(
        r#"
trait Lookup { associatedtype Key
    associatedtype Value
    func get(_ key: Self.Key) -> Self.Value?
    func has(_ key: Self.Key) -> Bool { self.get(key) != nil } }
trait Sized { func size() -> Int }
trait Emptied: Sized { func isBlank() -> Bool { self.size() == 0 } }
trait Keyed: Lookup & Emptied { func inserting(_ value: Self.Value, forKey key: Self.Key) -> Self
    static func blank() -> Self }

struct Table<K: Hashable, V: Debug> { let cells: [K: V] }
impl<K: Hashable, V: Debug> Keyed for Table<K, V> {
    func isBlank() -> Bool { self.cells.isEmpty }
    func inserting(_ value: V, forKey key: K) -> Table<K, V> {
        Table(cells: self.cells.inserting(value, forKey: key))
    }
    func size() -> Int { self.cells.count }
    static func blank() -> Table<K, V> { Table(cells: [:]) }
    func get(_ key: K) -> V? { self.cells[key] }
}
impl Keyed for [String] {
    func inserting(_ value: Int, forKey key: String) -> [String] { self.appending(key) }
    func size() -> Int { self.count }
    static func blank() -> [String] { [] }
    func isBlank() -> Bool { false }
    func get(_ key: String) -> Int? { self.firstIndex(of: key) }
}

// Standard traits, one written out and one made by the compiler.
struct Version: Debug { let major: Int
    let note: String }
impl Comparable for Version {
    func equals(_ other: Version) -> Bool { self.major == other.major }
    func compare(to other: Version) -> Ordering { self.major.compare(to: other.major) }
}
impl Hashable for Version { func hash(into hasher: Hasher) { self.major.hash(into: hasher) } }
struct Point: Equatable { let x: Int }
impl Comparable for Point { func compare(to other: Point) -> Ordering { self.x.compare(to: other.x) } }

// A cursor with one more ability.
trait Peeking: Cursor { func peek() -> Self.Item? }
class Digits { var next: Int }
impl Peeking for Digits {
    func peek() -> Int? { if self.next < 3 { .some(self.next) } else { nil } }
    func next() -> Int? { let now = self.peek()
        self.next += 1
        return now }
}

func fill<T: Keyed>(_ kind: T, _ key: T.Key, _ value: T.Value) -> (Bool, Int, Bool) {
    let filled = T.blank().inserting(value, forKey: key)
    return (T.blank().isBlank(), filled.size(), filled.has(key))
}
func sizes(_ all: [any Emptied]) -> String { all.map { one in f"{one.size()}{one.isBlank()}" }.join(" ") }

func main() {
    let table = fill(Table(cells: ["b": 7]), "a", 1)
    let list = fill([""], "a", 1)
    print(f"{table.0} {table.1} {table.2} {list.0} {list.1} {list.2}")
    print(Table(cells: ["a": 1]).inserting(2, forKey: "b").get("b") ?? 0)
    print(sizes([Table(cells: [1: 2]), ["x", "y"], Table<Int, Int>.blank()]))
    let versions = [Version(major: 3, note: "c"), Version(major: 1, note: "a"), Version(major: 3, note: "d")]
    print(f"{versions.sorted().map { v in v.note }.join("")} {Set.from(versions).count} {versions[0] == versions[2]}")
    print(f"{Point(x: 1) < Point(x: 2)} {Point(x: 1) == Point(x: 1)}")
    let digits = Digits(next: 0)
    print(digits.peek() ?? 9)
    for digit in digits { print(digit) }
}
"#,
    );
    assert_eq!(
        shown,
        "true 1 true false 1 true\n2\n1false 2false 0true\nacd 2 true\ntrue true\n0\n0\n1\n2\n"
    );
}

#[test]
fn one_block_for_an_actor() {
    let shown = compiled(
        r#"
trait Reading { func total() -> Int }
trait Counting: Reading { func add(_ n: Int) }
actor Tally { var n: Int }
impl Counting for Tally { func add(_ n: Int) { self.n += n }
    func total() -> Int { self.n } }
func main() {
    let tally = Tally(n: 1)
    let seen: any Counting = tally
    seen.add(4)
    print(tally.total() + seen.total())
}
"#,
    );
    assert_eq!(shown, "10\n");
}

/// `any Clock` needs no `& Send` when the trait asks for it. The value crosses
/// tasks from a field, a closure, an actor and a module of its own.
#[test]
fn an_erased_value_of_a_sendable_trait_crosses_tasks() {
    let shown = compiled(
        r#"
trait Clock: Send { func now() -> Int }
trait Named { func name() -> String }
trait Zone: Named & Clock { func offset() -> Int }

struct Fixed { let at: Int
    let label: String }
impl Zone for Fixed {
    func now() -> Int { self.at }
    func name() -> String { self.label + "!" }
    func offset() -> Int { 2 }
}
struct Step { let by: any Zone }
impl Clock for Step { func now() -> Int { self.by.now() + self.by.offset() } }

struct Rota { let clocks: [any Clock]
    let zone: any Zone }
actor Keeper { var clock: any Clock }
impl Keeper {
    func swap(_ next: any Clock) -> Int { let old = self.clock.now()
        self.clock = next
        return old }
}
func ask(_ run: (() -> String) & Send) -> String { par let a = run()
    par let b = run()
    return a + b }

func main() {
    let zone: any Zone = Fixed(at: 40, label: "x" + "y")
    let rota = Rota(clocks: [zone, Step(by: zone)], zone: zone)
    par let first = rota.clocks.map { clock in clock.now() }
    par let second = f"{rota.zone.name()} {rota.zone.now()}"
    print(f"{first!r} {second}")
    print(ask({ zone.name() }))
    let keeper = Keeper(clock: zone)
    par let one = keeper.swap(Step(by: zone))
    print(f"{one} {keeper.swap(zone) > 39}")
    let shared: any Named & Send = zone
    par let last = shared.name()
    print(last)
}
"#,
    );
    assert_eq!(shown, "[40, 42] xy! 40\nxy!xy!\n40 true\nxy!\n");
}

/// A trait asks for a property. Generic code, a default, a blanket and an
/// erased value read it from a field, a getter, a native type and an `impl`.
#[test]
fn a_trait_requires_a_property() {
    let shown = output(
        r#"
trait Sized {
    var count: Int
    var isEmpty: Bool { self.count == 0 }
    func shown() -> String { f"{self.count}{if self.isEmpty { "-" } else { "+" }}" }
}
trait Named { var name: String }
trait Listed: Sized & Named { var line: String { f"{self.name}={self.shown()}" } }
trait Ends { associatedtype Item
    var first: Self.Item?
    var last: Self.Item? }

struct Shelf { let count: Int
    let name: String }
impl Listed for Shelf {}
impl Sized for Shelf {}
impl Named for Shelf {}
class Pile<T> { var items: [T]
    var count: Int { self.items.count }
    var first: T? { self.items.first } }
impl<T> Sized for Pile<T> { var isEmpty: Bool { false } }
impl<T> Ends for Pile<T> { var last: T? { self.items.last } }
enum Coin { case heads
    case tails }
impl Listed for Coin { var name: String { match self { case .heads => "h"
    case .tails => "t" } }
    var count: Int { 2 } }
impl<T> Sized for [T] {}
impl<T> Ends for [T] {}
impl<K: Hashable, V> Sized for [K: V] {}
impl<T: Hashable> Sized for Set<T> {}
impl Sized for String {}
trait Twice { var twice: Int }
impl<T: Sized> Twice for T { var twice: Int { self.count * 2 } }
trait Runs { var run: (Int) -> Int }
struct Job { let run: (Int) -> Int }
impl Runs for Job {}

func size<S: Sized>(_ s: S) -> String { f"{s.count}{s.isEmpty} {s.shown()} {s.twice}" }
func erased(_ s: any Sized) -> String { f"{s.count}{s.isEmpty} {s.shown()}" }
func ends<E: Ends>(_ e: E, _ other: E.Item) -> E.Item { e.first ?? e.last ?? other }
func runs<R: Runs>(_ r: R) -> Int { r.run(20) + 1 }

func main() {
    let shelf = Shelf(count: 3, name: "oak")
    print(f"{shelf.line} {Coin.tails.line} {Coin.heads.count}")
    print(size(shelf)); print(size(Pile(items: [1]))); print(size([1, 2])); print(size(["a": 1]))
    print(size(Set.from([7]))); print(size("")); print("four".twice)
    print(erased(shelf)); print(erased(["x"])); print(erased("")); print(erased(Pile(items: [0])))
    let listed: any Listed = Coin.heads
    print(f"{listed.line} {erased(listed)}")
    let maybe: (any Named)? = .some(shelf)
    print(maybe?.name ?? "none")
    print(f"{ends([4, 5], 0)} {ends(Pile(items: ["z"]), "")}")
    print(runs(Job(run: { n in n + n })))
    let pile = Pile(items: [1])
    let kept: any Sized = pile
    pile.items = [1, 2, 3]
    print(f"{kept.count}")
}
"#,
    );
    assert_eq!(
        shown,
        "oak=3+ t=2+ 2\n3false 3+ 6\n1false 1+ 2\n2false 2+ 4\n1false 1+ 2\n\
         1false 1+ 2\n0true 0- 0\n8\n3false 3+\n1false 1+\n0true 0-\n1false 1+\n\
         h=2+ 2false 2+\noak\n4 z\n41\n3\n"
    );
}

/// An erased value has the methods of an implementation for every `T: A`, and
/// of one for `any A`. The box is the receiver.
#[test]
fn a_blanket_covers_an_erased_value() {
    let shown = output(
        r#"
trait A { func a() -> Int }
trait B { func b() -> Int }
trait AB: A & B { func ab() -> Int { self.a() * 10 + self.b() } }
impl<T: A & B> AB for T {}
trait Shown { func shown() -> String { "default" }
    var size: Int { 0 } }
impl Shown for any A { func shown() -> String { f"any {self.a()}" }
    var size: Int { self.a() + 1 } }
trait Paired { func pair() -> String }
impl<T: A> Paired for T { func pair() -> String { f"<{self.a()}>" } }

struct S { let n: Int }
impl A for S { func a() -> Int { self.n } }
impl B for S { func b() -> Int { 2 } }

func lower<T: AB>(_ t: T) -> Int { t.ab() }
func shown<T: Shown>(_ t: T) -> String { f"{t.shown()} {t.size}" }

func main() {
    let both: any A & B = S(n: 1)
    print(f"{both.ab()} {lower(both)} {both.pair()}")
    let one: any A = both
    print(f"{one.shown()} {one.size} {shown(one)} {one.pair()}")
    print([one, S(n: 7)].map { item in item.pair() }.join(" "))
    let boxed: any AB = both
    print(f"{boxed.ab()} {boxed.a()}")
}
"#,
    );
    assert_eq!(shown, "12 12 <1>\nany 1 2 any 1 2 <1>\n<1> <7>\n12 1\n");
}

/// The `where` clause of a struct, class and enum is there for their fields, methods,
/// derived implementations and for other types that hold them.
#[test]
fn a_type_with_a_condition_uses_what_it_promises() {
    let shown = output(
        r#"
trait Named { func name() -> String }
trait Source { associatedtype Item
    func first() -> Self.Item }
struct Bird: Equatable, Debug { let kind: String }
impl Named for Bird { func name() -> String { self.kind } }
struct Aviary: Equatable { let kind: String }
impl Source for Aviary { func first() -> Bird { Bird(kind: self.kind) } }

struct Shelf<S: Source> where S.Item: Named {
    let source: S
    var label: String { self.source.first().name() }
}
class Room<S: Source> where S.Item: Named { let shelf: Shelf<S>
    var next: Room<S>? = nil }
impl<S: Source> Room<S> where S.Item: Named {
    func labels() -> [String] { [self.shelf.label] + (self.next?.labels() ?? []) }
}
enum Found<S: Source>: Equatable, Debug where S.Item: Equatable & Debug {
    case item(S.Item)
    case nothing
}
func find<S: Source>(_ source: S) -> Found<S> where S.Item: Equatable & Debug { .item(source.first()) }

func main() {
    let room = Room(shelf: Shelf(source: Aviary(kind: "wren")))
    room.next = .some(Room(shelf: Shelf(source: Aviary(kind: "owl"))))
    print(room.labels().join(" "))
    let found = find(Aviary(kind: "owl"))
    print(f"{found!r} {found == .item(Bird(kind: "owl"))} {found == .nothing}")
}
"#,
    );
    assert_eq!(
        shown,
        "wren owl\nFound.item(Bird(kind: \"owl\")) true false\n"
    );
}
