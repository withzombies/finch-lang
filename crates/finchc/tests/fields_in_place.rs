//! A collection in a field of a class or an actor changes in place, like one in
//! a local variable (step 5 of `docs/rfcs/0046-library-updates-in-place.md`).
//!
//! The first tests end the program if a listed form copies 40 items. The others
//! look at a field from everywhere while a method has its value.
#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use common::check_both;

const ITEMS: &[(&str, &str)] = &[
    ("Int", "7"),
    ("String", "f\"value {7}\""),
    ("Plain", "Plain(id: 7)"),
    ("Noisy", "Noisy(id: 7)"),
];

/// What every program of the first tests declares for one type of item.
const TYPES: &str = r#"
struct Bag { var items: [ITEM] = []; let tag: Int = 0 }
impl Bag {
    func adding(_ item: ITEM) -> Bag { let items = self.items.appending(item); return self.copy(items: items) }
    func with(_ change: ([ITEM]) -> [ITEM]) -> Bag { let items = change(self.items); return self.copy(items: items) }
    // The caller applies this itself, so the wait is over before the change.
    func short(_ item: ITEM) -> Bag { self.copy(items: self.items.appending(late(item))) }
}
func late(_ item: ITEM) -> ITEM { tasks.yieldNow(); return item }
func pushed(_ items: [ITEM], _ item: ITEM) -> [ITEM] { items.appending(late(item)) }
impl Addable for Bag {
    func adding(_ other: Bag) -> Bag { let items = self.items.appending(contentsOf: other.items); return self.copy(items: items) }
}
struct Room { var bag: Bag; let tag: Int = 0 }
class Shop {
    var bag: Bag = Bag(items: long())
    var maybe: Bag? = .some(Bag(items: long()))
    var room: Room = Room(bag: Bag(items: long()))
    var list: [Bag] = [Bag(items: long())]
    var map: [String: Bag] = ["a": Bag(items: long())]
    var items: [ITEM] = long()
    var lists: [String: [ITEM]] = ["a": long()]
    var pairs: ([ITEM], Int) = (long(), 1)
    var ordered: collections.OrderedDict<String, [ITEM]> = ["a": long()]
    var orderedBags: collections.OrderedDict<String, Bag> = ["a": Bag(items: long())]
    var filled: collections.DefaultDict<String, [ITEM]> = collections.DefaultDict<String, [ITEM]>(fallback: []).inserting(long(), forKey: "a")
    var queue: collections.Deque<ITEM> = collections.Deque<ITEM>().appending(contentsOf: long())
    var bags: collections.Deque<Bag> = [Bag(items: long())]
    var names: collections.OrderedSet<Int> = collections.OrderedSet.from(numbers())
    var next: collections.PriorityQueue<Int> = many()
    var n: Int = 0
}
impl Shop {
    func tick() -> Int { self.n += 1; return self.n }
    func inside(_ i: Int) { SELF }
}
actor Desk {
    var bag: Bag = Bag(items: long())
    var lists: [String: [ITEM]] = ["a": long()]
    var ordered: collections.OrderedDict<String, [ITEM]> = ["a": long()]
    var counts: collections.DefaultDict<String, Int> = collections.DefaultDict(fallback: 0)
    var queue: collections.Deque<ITEM> = collections.Deque<ITEM>().appending(contentsOf: long())
}
impl Desk {
    func add(_ item: ITEM, _ i: Int) {
        self.bag = self.bag.adding(item)
        self.bag = self.bag.with { items in items.appending(item) }
        self.lists["a"] = (self.lists["a"] ?? []) + [item]
        self.lists = self.lists.updating("a") { old in (old ?? []) + [item] }
        self.ordered["a"] = (self.ordered["a"] ?? []) + [item]
        self.counts["a"] = (self.counts["a"] ?? 0) + i
        self.counts = self.counts.updating("b") { old in old + 1 }
        self.queue = self.queue.appending(item)
        self.queue = self.queue.removingFirst()
    }
}
func long() -> [ITEM] { var items: [ITEM] = []; for _ in 0..<40 { items = items.appending(VALUE) }; return items }
func many() -> collections.PriorityQueue<Int> { var all: collections.PriorityQueue<Int> = collections.PriorityQueue(); for i in 0..<40 { all = all.adding(i) }; return all }
func numbers() -> [Int] { var items: [Int] = []; for i in 0..<40 { items = items.appending(i) }; return items }
"#;

/// `s` is a parameter, so other names can hold the same object.
const FORMS: &[&str] = &[
    "s.bag = s.bag.adding(VALUE)",
    "s.bag = s.bag + Bag(items: [VALUE])",
    "s.bag += Bag(items: [VALUE])",
    "s.bag = s.bag.adding(VALUE).adding(VALUE)",
    "s.bag = s.bag.with { items in items.appending(VALUE) }",
    "s.bag = s.bag.with { items in s.n += 1; return items.appending(VALUE) }",
    "s.bag = s.bag.short(VALUE)",
    "s.items = pushed(s.items, VALUE)",
    "s.room.bag = s.room.bag.short(VALUE)",
    "s.bag.items = s.bag.items.appending(VALUE)",
    "s.bag.items[1] = VALUE",
    "s.maybe = s.maybe.map { bag in bag.adding(VALUE) }",
    "s.room.bag = s.room.bag.adding(VALUE)",
    "s.list[0] = s.list[0].adding(VALUE)",
    "s.map[\"a\"] = (s.map[\"a\"] ?? Bag()).adding(VALUE)",
    "s.items = s.items.appending(VALUE)",
    "s.items += [VALUE]",
    "s.lists[\"a\"] = (s.lists[\"a\"] ?? []) + [VALUE]",
    "s.lists = s.lists.updating(\"a\") { old in (old ?? []) + [VALUE] }",
    "s.ordered[\"a\"] = (s.ordered[\"a\"] ?? []) + [VALUE]",
    "s.ordered[f\"{i}\"] = [VALUE]",
    "s.ordered = s.ordered.updating(\"a\") { old in (old ?? []) + [VALUE] }",
    "s.orderedBags[\"a\"] = (s.orderedBags[\"a\"] ?? Bag()).adding(VALUE)",
    "s.orderedBags[f\"{s.tick()}\"] = Bag().adding(VALUE)",
    "s.filled[\"a\"] = (s.filled[\"a\"] ?? []) + [VALUE]",
    "s.filled = s.filled.updating(\"a\") { old in old + [VALUE] }",
    "s.queue = s.queue.appending(VALUE)",
    "s.queue = s.queue.appending(VALUE).removingFirst()",
    "s.queue = s.queue.appending(VALUE).dropFirst(1)",
    "s.queue = s.queue.appending(VALUE).dropLast()",
    "s.queue = s.queue.prefix(99)",
    "s.queue = s.queue.appending(VALUE); s.queue = s.queue.slice(1..<s.queue.count)",
    "s.queue[1] = VALUE",
    "s.bags[0] = s.bags[0].adding(VALUE)",
    "s.names = s.names.inserting(i + 100)",
    "s.next = s.next.adding(100 - i)",
];

/// The same forms in a method of the class.
fn own_forms() -> Vec<String> {
    let object = |form: &&str| {
        let mut own = String::new();
        let mut before = ' ';
        let mut rest = form.chars().peekable();
        while let Some(c) = rest.next() {
            let is_shop = c == 's' && rest.peek() == Some(&'.') && !before.is_alphanumeric();
            own.push_str(if is_shop { "self" } else { "" });
            if !is_shop {
                own.push(c);
            }
            before = c;
        }
        own
    };
    FORMS.iter().map(object).collect()
}

#[test]
fn a_field_of_an_object_changes_in_place() {
    for (item, value) in ITEMS {
        let mut functions = String::new();
        let mut calls = String::new();
        for (number, form) in FORMS.iter().enumerate() {
            functions.push_str(&format!(
                "func form{number}(_ s: Shop) {{
    testing.expectInPlace {{ for i in 0..<6 {{ {form} }} }}
}}\n"
            ));
            calls.push_str(&format!("    form{number}(Shop())\n"));
        }
        let own = own_forms().join("\n        ");
        let source = format!(
            "import collections
import tasks
import testing
class Plain {{ let id: Int }}
let ended = Atomic(0)
class Noisy {{ let id: Int }}
impl Drop for Noisy {{ func drop() {{ _ = ended.add(1) }} }}
{types}{functions}
func main() {{
{calls}    let (shop, desk) = (Shop(), Desk())
    testing.expectInPlace {{ for i in 0..<6 {{ shop.inside(i) }} }}
    testing.expectInPlace {{ for i in 0..<6 {{ desk.add(VALUE, i) }} }}
    print(\"in place\")
}}\n",
            types = TYPES.replace("SELF", &own),
        );
        let source = source.replace("ITEM", item).replace("VALUE", value);
        check_both(item, &source, "in place\n");
    }
}

/// A variable that a closure changes, and a value under a lock.
#[test]
fn captured_variables_and_locks_change_in_place_with_closures() {
    let source = r#"
import collections
import testing
struct Bag { let items: [Int] = [] }
impl Bag {
    func adding(_ n: Int) -> Bag { let items = self.items.appending(n); return self.copy(items: items) }
    func each(_ change: (Int) -> Int) -> Bag {
        var items = self.items
        for i in 0..<items.count { items[i] = change(items[i]) }
        return self.copy(items: items)
    }
}
func long() -> Bag { var bag = Bag(); for i in 0..<40 { bag = bag.adding(i) }; return bag }
func twice(_ body: () -> Void) { body(); body() }
func main() {
    testing.expectInPlace {
        var bag = long()
        var counts: collections.OrderedDict<Int, [Int]> = [1: long().items]
        twice { bag = bag.adding(1); counts[1] = (counts[1] ?? []) + [2] }
        twice { bag = bag.each { n in n + 1 } }
        let lock = Mutex(long())
        let table = Mutex(collections.OrderedDict<Int, [Int]>())
        for i in 0..<3 {
            lock.withLock { value in (value.each { n in n * 2 + i }, ()) }
            table.withLock { value in (value.updating(1) { old in (old ?? long().items) + [i] }, ()) }
        }
        print(f"{bag.items.count} {bag.items[1]} {(counts[1] ?? []).count} {lock.read().items[1]} {(table.read()[1] ?? []).count}")
    }
}
"#;
    check_both("captured", source, "42 3 42 12 43\n");
}

/// Everything that can still look at the field gets the old value there.
const LOOKS: &str = r#"
import collections
import tasks
struct Bag { let items: [Int] = [] }
impl Bag {
    func adding(_ n: Int) -> Bag { let items = self.items.appending(n); return self.copy(items: items) }
    func seeing(_ s: Shop) -> Bag { let n = s.bag.items.count; return self.adding(n * 10) }
    func with(_ make: () -> Int) -> Bag { let n = make(); return self.adding(n) }
    func waiting(_ n: Int) -> Bag { tasks.yieldNow(); return self.adding(n) }
    func dropping() -> Bag { let items = self.items.dropFirst(1); return self.copy(items: items) }
    func failing(_ n: Int) -> Result<Bag, String> {
        let bag = self.adding(n)
        return if n > 5 { .err("too much") } else { .ok(bag) }
    }
}
class Shop { var bag: Bag = Bag(items: [1]); var crew: Crew = Crew(); var n: Int = 0
    var seats: collections.OrderedDict<Int, Bag> = [1: Bag(items: [1])] }
struct Crew { let guests: [Guest] = []; let names: [String] = [] }
impl Crew {
    func leaving() -> Crew { let guests = self.guests.dropFirst(1); return self.copy(guests: guests) }
}
class Log { var lines: [Int] = [] }
class Guest { weak var shop: Shop? = nil; let log: Log }
impl Drop for Guest {
    func drop() { if let shop = self.shop { self.log.lines += [shop.crew.guests.count] } }
}
impl Shop {
    func look() -> Int { self.bag.items.count }
    func spoil() -> Int { self.seats[1] = Bag(items: [5, 5]); return 9 }
}
func through(_ s: Shop, _ f: () -> Int) { s.bag = s.bag.with(f) }
func fails(_ s: Shop, _ n: Int) -> Result<Int, String> { s.bag = s.bag.failing(n)?; return .ok(n) }
func chain(_ s: Shop) { s.bag = s.bag.adding(2).seeing(s) }
actor Desk { var bag: Bag = Bag(items: [1]); var n: Int = 0 }
impl Desk {
    func add(_ n: Int) { self.bag = self.bag.waiting(n) }
    func quick(_ n: Int) { self.bag = self.bag.with { self.n += n; return self.n } }
    func items() -> [Int] { self.bag.items }
}
func main() {
    let s = Shop()
    let same = s
    s.bag = s.bag.seeing(same)
    through(s) { same.look() }
    s.bag = s.bag.with { same.bag.items.count * 100 }
    chain(s)
    s.bag = same.bag.adding(3)
    print(f"{s.bag.items!r}")
    print(f"{fails(s, 1)!r} {fails(s, 9)!r} {s.bag.items!r}")
    let log = Log()
    s.crew = Crew(guests: [Guest(shop: .some(s), log: log), Guest(shop: .some(s), log: log)])
    s.crew = s.crew.leaving()
    s.crew = s.crew.leaving()
    print(f"{log.lines!r}")
    s.seats[1] = (s.seats[1] ?? Bag()).adding(s.spoil())
    s.seats[1] = (s.seats[1] ?? Bag()).with { s.seats.count + s.look() }
    print(f"{(s.seats[1] ?? Bag()).items!r}")
    let desk = Desk()
    withScope { scope in
        for i in 0..<8 { scope.spawn { desk.add(i); desk.quick(i) } }
        for _ in 0..<8 { scope.spawn { precondition(desk.items().count > 0) } }
    }
    print(f"{desk.items().count} {desk.items().filter { n in n > 7 }.count > 0}")
}
"#;

#[test]
fn whoever_looks_at_the_field_sees_the_old_value() {
    let printed = "[1, 10, 2, 300, 2, 40, 3]
ok(1) err(\"too much\") [1, 10, 2, 300, 2, 40, 3, 1]
[1, 0]
[1, 9, 9]
17 true
";
    check_both("looks", LOOKS, printed);
}

/// A cancellation waits until a method that does not wait itself has filled the
/// field again. A method that waits stops, and the field keeps the old value.
const CANCELLED: &str = r#"
import collections
import tasks
import time

let ended = Atomic(0)
let going = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
struct Bag { let items: [Token] = [] }
impl Bag {
    func adding(_ count: Int) -> Bag {
        var items = self.items
        for id in 0..<count { items = items.appending(Token(id: id)) }
        return Bag(items: items)
    }
    // Runs until somebody has asked it to stop, and does not wait.
    func working() -> Bag {
        let items = self.items.removingFirst()
        _ = going.add(1)
        while going.read() < 2 {}
        return Bag(items: items).adding(3)
    }
    func waiting() -> Bag {
        let items = self.items.removingFirst()
        _ = going.add(1)
        tasks.sleep(time.Duration.minutes(1))
        return Bag(items: items)
    }
    func with(_ change: (Bag) -> Bag) -> Bag { let bag = change(self); return bag.adding(1) }
}
actor Desk {
    var bag: Bag = Bag().adding(4)
    var bags: collections.OrderedDict<Int, Bag> = [1: Bag().adding(4)]
}
impl Desk {
    func work() { self.bag = self.bag.working() }
    func wait() { self.bag = self.bag.waiting() }
    func closure() { self.bag = self.bag.with { bag in bag.working() } }
    func entry() { self.bags[1] = (self.bags[1] ?? Bag()).working() }
    func slowEntry() { self.bags[1] = (self.bags[1] ?? Bag()).waiting() }
    func count() -> Int { self.bag.items.count }
    func entries() -> Int { (self.bags[1] ?? Bag()).items.count }
}
class Shop { var bag: Bag = Bag().adding(4) }
func cancelled(_ name: String, _ work: () -> Void) {
    let stop = tasks.Cancellation()
    _ = going.add(-going.read())
    _ = ended.add(-ended.read())
    withScope { scope in
        scope.spawn {
            while going.read() == 0 { tasks.yieldNow() }
            stop.cancel()
            _ = going.add(1)
        }
        let done = tasks.withCancellation(stop) { () -> Result<Void, Never> in
            work()
            return .ok(())
        }
        print(f"{name} {match done { case .ok(_) => "finished"; case .err(_) => "cancelled" }}, {ended.read()} ended")
    }
}
func main() {
    let desk = Desk()
    cancelled("work") { desk.work() }
    print(desk.count())
    cancelled("wait") { desk.wait() }
    print(desk.count())
    cancelled("closure") { desk.closure() }
    print(desk.count())
    cancelled("entry") { desk.entry() }
    print(desk.entries())
    cancelled("slow entry") { desk.slowEntry() }
    print(desk.entries())
    cancelled("object") {
        let shop = Shop()
        scoped {
            shop.bag = shop.bag.working()
            tasks.yieldNow()
            shop.bag = shop.bag.adding(100)
        } onExit: { _ = ended.add(1000 * shop.bag.items.count) }
    }
}
"#;

#[test]
fn a_cancellation_finds_a_value_in_each_field() {
    let expected = "work cancelled, 1 ended
6
wait cancelled, 0 ended
6
closure cancelled, 1 ended
9
entry cancelled, 1 ended
6
slow entry cancelled, 0 ended
6
object cancelled, 6007 ended
";
    check_both("cancelled_fields", CANCELLED, expected);
}

/// The type may call the function twice, so nothing that is moved goes into it.
const MOVED: &str = r#"import collections
class Item { var n: Int = 0 }
struct Page { let items: [Int] = [] }
impl Page {
    func adding(_ n: Int) -> Page { let items = self.items.appending(n); return self.copy(items: items) }
    func same() -> Page { self }
}
func consume(_ i: Item) -> Int { i.n += 1; return i.n }
/// Calls the function twice, which is allowed.
struct Twice { let page: Page = Page() }
impl Keyed for Twice {
    func get(_ key: Int) -> Page? { .some(self.page) }
    func updating(_ key: Int, _ change: (Page?) -> Page) -> Twice { _ = change(.some(self.page)); return Twice(page: change(.some(self.page))) }
    func removing(_ key: Int) -> Twice { Twice() }
}
class Shop { var pages: Twice = Twice() }
func main() {
    var pages = Twice()
    let i = Item(n: 1)
    pages[1] = (pages[1] ?? Page()).same().adding(consume(move i))
    let s = Shop()
    let j = Item(n: 2)
    s.pages[1] = (s.pages[1] ?? Page()).same().adding(consume(move j))
    print(f"{(pages[1] ?? Page()).items!r} {(s.pages[1] ?? Page()).items!r}")
}
"#;

#[test]
fn an_argument_moves_once_when_the_type_calls_the_function_twice() {
    check_both("moved", MOVED, "[2] [3]\n");
}

/// `finch lint` asks the source what the compiler asks the finished program.
/// Both must find the same lines.
#[test]
fn the_warning_and_the_compiler_agree() {
    let source = include_str!("../../finch-lint/tests/fixtures/field_copies.finch");
    let checked = finch_sema::check_source("shop.finch", source);
    assert!(checked.is_ok(), "{:?}", checked.diagnostics);
    let module =
        finch_mir::lower_typed_package(&checked.package, &finch_mir::LowerOptions::default())
            .expect("MIR")
            .into_module();
    let line = |span: finch_diagnostics::Span| {
        let file = checked.source_map.get(span.file)?;
        (file.name() == "shop.finch").then(|| source[..span.start.to_usize()].lines().count())
    };
    let kept: std::collections::BTreeSet<_> = module
        .kept_values
        .iter()
        .filter_map(|kept| line(kept.span))
        .collect();
    let wanted: std::collections::BTreeSet<_> = source
        .lines()
        .zip(1..)
        .filter(|(line, _)| line.contains("// copies") || line.contains("// keeps"))
        .map(|(_, number)| number)
        .collect();
    assert_eq!(kept, wanted, "{:?}", module.kept_values);
}
