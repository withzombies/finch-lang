//! Release timing, evaluation order and typed payloads must agree in both
//! native profiles. In particular no optional reader may retain its input
//! after securing an independent claim on its result.

use std::path::PathBuf;
use std::process::Command;

#[allow(clippy::expect_used, clippy::panic)]
pub mod common;

fn check_both(name: &str, source: &str, expected: &str) {
    check_runs(name, source, expected, Command::new);
}

fn check_runs(name: &str, source: &str, expected: &str, command: impl Fn(PathBuf) -> Command) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut command(binary), common::PROGRAM_LIMIT);
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{name} release={release}: {out:?}"
        );
        assert_eq!(out.stdout, expected.as_bytes(), "{name} release={release}");
    }
}

#[test]
fn unscoped_files_close_when_the_last_file_or_reader_is_released() {
    // Each iteration opens several files without explicit close. Limit only
    // the child, so leaking even one descriptor per loop makes this fail.
    let source = r#"
import io

func openReader() -> Result<Reader, IOError> {
    let file = io.File.openReadOnly("lines")?
    return file.reader()
}

func readPair() -> Result<(String, String), IOError> {
    let file = io.File.open("lines")?
    let alias = file
    let first = file.readLine()?
    return .ok((first, alias.readLine()?))
}

func stopEarly() -> Result<String, IOError> {
    let file = io.File.open("lines")?
    let reader = file.reader()?
    let _ = reader.readLine()?
    let _ = io.File.open("missing")?
    return file.readLine()
}

func main() -> Result<Void, IOError> {
    for _ in 0..<256 {
        precondition(readPair() == .ok(("one", "two")))
        precondition(stopEarly() == .err(.notFound))
        let reader = openReader()?
        precondition(reader.readLine() == .ok("one"))
        precondition(reader.readLine() == .ok("two"))
    }
    print("ok")
    return .ok(())
}
"#;
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile("file_lifetime", source, release);
        std::fs::write(dir.path().join("lines"), "one\ntwo\n").expect("write fixture");
        let output = common::run_bounded(
            Command::new("/bin/sh")
                .args(["-c", r#"ulimit -n 64 && exec "$1""#, "file_lifetime"])
                .arg(binary)
                .current_dir(dir.path()),
            common::PROGRAM_LIMIT,
        );
        assert!(output.status.success(), "release={release}: {output:?}");
        assert_eq!(output.stdout, b"ok\n");
    }
}

#[test]
fn optional_projection_evaluates_only_the_present_member_once() {
    let src = r#"
class Counter {
    var calls: Int = 0
}

impl Counter {
    func tick() -> Int {
        self.calls += 1
        return self.calls
    }
}

struct Label {
    let count: Counter
    let id: Int
    let handle: (Int) -> Int
    var serial: Int { self.id + self.count.tick() }
    var title: String? {
        if self.id == 0 { return nil }
        return .some("item")
    }
}

func wrap<T>(_ value: T) -> T? {
    let box: Box<T>? = .some(Box(value: value))
    return box?.value
}

struct Box<T> {
    let value: T
}

func optionalLabel(_ counter: Counter, _ id: Int) -> Label? {
    _ = counter.tick()
    if id < 0 { return nil }
    return .some(Label(count: counter, id: id, handle: { i in i + 10 }))
}

func main() {
    let c = Counter()
    let first = optionalLabel(c, 4)?.copy(id: c.tick())
    precondition(c.calls == 2)
    precondition(first?.serial == .some(5))
    precondition(first?.title?.count == .some(4))
    precondition(first?.handle(c.tick()) == .some(14))
    let second = optionalLabel(c, -1)?.copy(id: c.tick())
    precondition(second?.serial == nil)
    precondition(second?.title?.count == nil)
    precondition(second?.handle(c.tick()) == nil)
    precondition(c.calls == 5)
    let afterWork = { () -> Int in
        let total = c.calls + 7
        total * 2
    }
    precondition(afterWork() == 24)
    let third = optionalLabel(c, 0)
    precondition(third?.title == nil)
    let numbers: [Int]? = .some([3, 4])
    precondition(numbers?.count == .some(2))
    precondition(numbers?.first == .some(3))
    precondition(numbers?.last == .some(4))
    let pair: (Int, String?)? = .some((7, .some("bird")))
    precondition(pair?.0 == .some(7))
    precondition(pair?.1?.count == .some(4))
    let text: String? = .some("A😀")
    precondition(text?.count == .some(2))
    precondition(text?.utf8?.count == .some(5))
    precondition(text?.utf16?.count == .some(3))
    precondition(text?.scalars?.count == .some(2))
    let someNil: Int? = nil
    let layer: Int?? = wrap(someNil)
    precondition(layer.isSome)
    print(f"ok projection calls={c.calls}")
}
"#;
    check_both("optional_chain", src, "ok projection calls=6\n");
}

#[test]
fn member_read_does_not_extend_a_weak_target_lifetime() {
    let src = r#"
class Audit {
    var drops: Int = 0
}
class Parcel {
    let audit: Audit
    let id: Int
}
impl Drop for Parcel {
    func drop() { self.audit.drops += 1 }
}
class Holder {
    weak var parcel: Parcel? = nil
}
func save(_ holder: Holder?, _ audit: Audit) -> Parcel? {
    let item = Parcel(audit: audit, id: 7)
    if let holder { holder.parcel = .some(item) }
    return holder?.parcel
}
func main() {
    let audit = Audit()
    let holder: Holder? = .some(Holder())
    var held = save(holder, audit)
    precondition(held?.id == .some(7))
    held = nil
    precondition(held.isNone && holder?.parcel == nil)
    precondition(audit.drops == 1)
    print("ok")
}
"#;
    check_both("optional_weak", src, "ok\n");
}

#[test]
fn selecting_an_array_element_releases_only_the_unselected_sibling() {
    let src = r#"
class Ledger { var closed: Int = 0 }
class Item {
    let log: Ledger
    let id: Int
}
impl Drop for Item {
    func drop() { self.log.closed = self.log.closed * 10 + self.id }
}
func rows(_ log: Ledger) -> [Item]? {
    .some([Item(log: log, id: 1), Item(log: log, id: 2)])
}
func select(_ log: Ledger, _ last: Bool) {
    let keep = if last { rows(log)?.last } else { rows(log)?.first }
    let id = if last { 2 } else { 1 }
    precondition(log.closed == 3 - id)
    precondition(keep?.id == .some(id))
}
func main() {
    let a = Ledger()
    select(a, false)
    precondition(a.closed == 21)
    let b = Ledger()
    select(b, true)
    precondition(b.closed == 12)
    let empty: [Item]? = .some([])
    precondition(empty?.first == nil && empty?.last == nil)
    print("ok")
}
"#;
    check_both("array_element_lifetime", src, "ok\n");
}

#[test]
fn nested_writes_preserve_aliases_and_install_before_drop() {
    let src = r#"
class Ledger {
    var rows: [[Int]]
    var tickets: [[Ticket]] = []
    var seen: Int = 0
}

class Ticket {
    let id: Int
    weak var holder: Ledger? = nil
}

impl Drop for Ticket {
    func drop() {
        if let owner = self.holder {
            owner.seen = owner.tickets[0][0].id
        }
    }
}

func replaceRow(_ ledger: Ledger) -> Int {
    precondition(ledger.rows[0][0] == 11)
    ledger.rows[0] = [90, 91]
    return 2
}

func watching(_ ledger: Ledger) -> Ticket {
    let ticket = Ticket(id: 1)
    ticket.holder = .some(ledger)
    return ticket
}

func main() {
    let row = [10, 20]
    let ledger = Ledger(rows: [row, row])
    let old = ledger.rows
    ledger.rows[0][0] += 1
    ledger.rows[0][0] += replaceRow(ledger)
    precondition(ledger.rows[0] == [13, 91])
    precondition(ledger.rows[1] == [10, 20])
    precondition(row == [10, 20] && old == [row, row])
    ledger.tickets = [[watching(ledger)]]
    ledger.tickets[0][0] = Ticket(id: 7)
    precondition(ledger.seen == 7)
    print("ok")
}
"#;
    check_both("saved_rows", src, "ok\n");
}

#[test]
fn assignment_holds_the_original_receiver_through_the_last_write() {
    let src = r#"
class Audit {
    weak var item: Record? = nil
    var closed: Int = 0
    var last: Int = 0
}
class Record {
    let audit: Audit
    var price: Int = 0
    weak var link: Record? = nil
    var matrix: [[Int]] = [[0]]
    var lookup: [String: Int] = [:]
}
impl Drop for Record {
    func drop() {
        self.audit.last = self.price
        self.audit.closed += 1
    }
}
class Slot { var owner: Record }
func replace(_ slot: Slot, _ log: Audit) -> Int {
    slot.owner = Record(audit: log)
    precondition(log.closed == 0 && log.item.isSome)
    return 7
}
func main() {
    let log = Audit()
    let slot = Slot(owner: Record(audit: log))
    log.item = .some(slot.owner)
    slot.owner.link = .some(slot.owner)
    slot.owner.matrix[0][0] += 11
    slot.owner.lookup["x"] = 4
    precondition(slot.owner.matrix[0][0] == 11)
    precondition(slot.owner.lookup["x"] == .some(4))
    slot.owner.price = replace(slot, log)
    precondition(log.closed == 1 && log.item.isNone)
    precondition(log.last == 7 && slot.owner.price == 0)
    print("ok")
}
"#;
    check_both("saved_receiver", src, "ok\n");
}

#[test]
fn self_replacement_keeps_the_old_claim_until_installation() {
    let src = r#"
struct Request {
    let route: String
    let limit: Int
}

func main() {
    var current = Request(route: "start", limit: 8)
    for i in 0..<8 {
        current = current.copy(route: "next")
        current = Request(route: current.route, limit: current.limit - 1)
        precondition(current.limit == 7 - i && current.route == "next")
    }
    print("ok")
}
"#;
    check_both("self_copy", src, "ok\n");
}

#[test]
fn conditional_arguments_are_evaluated_in_order_and_only_when_present() {
    let src = r#"
import ranges

class Audit {
    var calls: Int = 0
    var trace: Int = 0
}

func input(_ log: Audit, _ make: Bool) -> [Int]? {
    log.calls += 1
    if make { return .some([3, 1, 9]) }
    return nil
}

func limit(_ log: Audit) -> Int {
    log.trace = log.trace * 10 + 8
    return 2
}

func firstMatch(_ log: Audit, _ make: Bool, _ target: Int) -> Int? {
    let page = input(log, make)?.view()?.take(limit(log))
    return page?.first(where: { x in
        log.trace = log.trace * 10 + x
        return x == target
    })
}

func main() {
    let audit = Audit()
    precondition(firstMatch(audit, false, 3) == nil)
    precondition(audit.calls == 1 && audit.trace == 0)
    precondition(firstMatch(audit, true, 3) == .some(3))
    precondition(audit.calls == 2 && audit.trace == 83)
    precondition(firstMatch(audit, true, 9) == nil)
    precondition(audit.calls == 3 && audit.trace == 83831)
    let values: [Int]? = .some([1, 2, 3])
    let empty: [Int]? = nil
    let take = values?.view()?.take(2)?.toArray()
    let none = empty?.view()?.take(2)?.toArray()
    precondition((take ?? []).count == 2)
    precondition(none.isNone)
    print("ok")
}
"#;
    check_both("range_chain", src, "ok\n");
}

#[test]
fn generic_calls_select_the_concrete_payload_layout() {
    let src = r#"
struct Box {}

enum Wrap<T> { case item(T) }

impl Box {
    func echo<T>(_ value: T) -> T { value }
    func maybe<T>(_ value: T) -> T? { .some(value) }
    func run<T>(_ body: () -> T) -> T { body() }
    func head<T>(_ items: [T]) -> T { items[0] }
    func unpack<T>(_ value: Wrap<T>) -> T {
        match value { case let .item(payload) => payload }
    }
}

func check(_ box: Box?, _ yes: Bool) {
    let a: UInt8? = box?.echo(9)
    let b: UInt8? = box?.maybe(8)
    let c: UInt8? = box?.echo(.some(3))
    let d: UInt8? = box?.run { .some(7) }
    let e: UInt8? = box?.head([nil])
    let f: UInt8? = box?.echo(if yes { nil } else { .some(42) })
    let g: UInt8? = box?.unpack(.item(.some(99)))
    if box.isSome {
        precondition(a == .some(9) && b == .some(8) && c == .some(3))
        precondition(d == .some(7) && e == nil && g == .some(99))
        precondition(yes == f.isNone)
        if !yes { precondition(f == .some(42)) }
    } else {
        precondition(a == nil && b == nil && c == nil)
        precondition(d == nil && e == nil && f == nil && g == nil)
    }
}

func main() {
    check(nil, false)
    check(.some(Box()), true)
    check(.some(Box()), false)
    print("ok")
}
"#;
    check_both("chain_payload", src, "ok\n");
}

#[test]
fn later_guard_conditions_see_bindings_but_the_failure_arm_sees_the_originals() {
    let src = r#"
func sum(_ first: Int?, _ second: Int?) -> Int {
    guard let first, first > 0, case let .some(second) = second, second > first else {
        return (first ?? 0) + (second ?? 0)
    }
    return first * second
}
func main() {
    precondition(sum(nil, .some(4)) == 4)
    precondition(sum(.some(-1), .some(4)) == 3)
    precondition(sum(.some(2), nil) == 2)
    precondition(sum(.some(3), .some(2)) == 5)
    precondition(sum(.some(2), .some(3)) == 6)
    print("ok")
}
"#;
    check_both("guard_paths", src, "ok\n");
}

#[test]
fn parallel_bindings_release_read_and_unread_replies_at_the_end_of_each_iteration() {
    let src = r#"
import sync

let drops = Atomic(0)
class Ticket { let number: Int }
impl Drop for Ticket {
    func drop() { _ = drops.add(1) }
}

func deliver(_ ticket: Ticket) -> Ticket { ticket }
func main() {
    var sent = 0
    for i in 0..<12 {
        precondition(drops.read() == sent)
        if i % 3 == 0 { continue }
        let ticket = Ticket(number: i)
        par let handed = deliver(move ticket)
        sent += 1
        if i % 3 == 1 { continue }
        precondition(handed.number == i)
    }
    precondition(drops.read() == 8)
    print("ok")
}
"#;
    check_both("scoped_par", src, "ok\n");
}

#[test]
fn a_class_without_drop_can_still_be_observed_through_a_weak_field() {
    let src = r#"
class Owner {
    weak var current: Token? = nil
}
class Token {
    let id: Int
    let owner: Owner
}
func open(_ owner: Owner) -> [Token] {
    let value = Token(id: 7, owner: owner)
    owner.current = .some(value)
    return [value]
}
func main() {
    let owner = Owner()
    var holds = open(owner)
    precondition(holds[0].id == 7)
    precondition(owner.current?.id == .some(7))
    holds = []
    precondition(owner.current.isNone && holds.isEmpty)
    print("ok")
}
"#;
    check_both("weak_plain", src, "ok\n");
}

#[test]
fn function_values_work_through_tuple_labels_and_optional_generic_method_references() {
    let src = r#"
struct Box {}
impl Box {
    func echo<T>(_ value: T) -> T { value }
}

func check(_ box: Box?) {
    let f: ((UInt8) -> UInt8)? = box?.echo
    if let f {
        precondition(f(5) == 5 && box.isSome)
    } else {
        precondition(box == nil)
    }
}

func main() {
    check(nil)
    check(.some(Box()))
    let calls: (run: (Int) -> Int, index: Int) = (run: { n in n + 2 }, index: 4)
    let queued: (run: (Int) -> Int, index: Int)? = .some(calls)
    let absent: (run: (Int) -> Int, index: Int)? = nil
    precondition(calls.run(4) == 6)
    precondition(queued?.run(4) == .some(6))
    precondition(absent?.run(4) == nil)
    print("ok")
}
"#;
    check_both("callable_members", src, "ok\n");
}

#[test]
fn drop_hooks_follow_the_instantiated_owner_and_conditional_bounds() {
    let src = r#"
import sync

let drops = Atomic(0)

class Ticket<T> { let number: Int }
impl Drop for Ticket<Int> {
    func drop() { _ = drops.add(self.number) }
}
impl Drop for Ticket<Bool> {
    func drop() { _ = drops.add(self.number * 10) }
}

class Label<T> { let number: Int }
impl<T: Hashable> Drop for Label<T> {
    func drop() { _ = drops.add(self.number) }
}

trait Source { associatedtype Item
    func get() -> Self.Item
}
struct Reading<T> { let value: T }
impl<T> Source for Reading<T> {
    func get() -> T { self.value }
}

class Packet<S: Source> { let number: Int }
impl<S: Source> Drop for Packet<S> where S.Item == Int {
    func drop() { _ = drops.add(self.number) }
}

struct Bundle<T> { let tickets: [Ticket<T>] }
class Crate<T> { let bundle: Bundle<T> }

func retire<T>(_ ticket: Ticket<T>) {
    let outer = Crate(bundle: Bundle(tickets: [ticket]))
    precondition(outer.bundle.tickets.count == 1)
}

func main() {
    retire(Ticket<String>(number: 999))
    precondition(drops.read() == 0)
    retire(Ticket<Int>(number: 1))
    precondition(drops.read() == 1)
    retire(Ticket<Bool>(number: 1))
    precondition(drops.read() == 11)

    _ = Label<Ticket<String>>(number: 999)
    precondition(drops.read() == 11)
    _ = Label<[String]>(number: 100)
    precondition(drops.read() == 111)

    _ = Packet<Reading<String>>(number: 999)
    precondition(drops.read() == 111)
    _ = Packet<Reading<Int>>(number: 1_000)
    precondition(drops.read() == 1111)
    print("ok")
}
"#;
    check_both("drop_combo", src, "ok\n");
}

#[test]
fn cursor_alias_survives_each_side_of_the_old_projection_limit() {
    let mut program = String::from(
        r#"
struct Relay<S> { let source: S }
impl<S: Sequence> Sequence for Relay<S> {
    func iter() -> S.Iter { self.source.iter() }
}
func relay<S: Sequence>(_ s: S) -> Relay<S> { Relay(source: s) }
func main() {
"#,
    );
    let mut expected = String::new();
    for depth in [0, 1, 15, 16, 17, 18, 24] {
        // Observe the shared position through both names. A fresh cursor
        // could have the right type and still return the first item twice.
        let open = "relay(".repeat(depth);
        let close = ")".repeat(depth);
        program.push_str(&format!(
            r#"
    let original{depth} = [1, 2].iter()
    let alias{depth} = {open}original{depth}{close}.iter()
    print(alias{depth}.next().unwrapOr(-1))
    print(original{depth}.next().unwrapOr(-1))
    precondition(alias{depth}.next().isNone)
"#
        ));
        expected.push_str("1\n2\n");
    }
    program.push_str("}\n");
    check_both("cursor_alias_depths", &program, &expected);
}

#[test]
fn forwarded_associated_type_survives_storage_inside_a_generic_result() {
    let layers = 24;
    let source = format!(
        r#"
trait Reader {{
    associatedtype Item
    func read() -> Self.Item
}}
class Marker {{ let number: Int }}
struct Source {{ let marker: Marker }}
impl Reader for Source {{
    func read() -> Marker {{ self.marker }}
}}
struct Relay<S> {{ let source: S }}
impl<S: Reader> Reader for Relay<S> {{
    func read() -> S.Item {{ self.source.read() }}
}}
struct Saved<T> {{ let value: T }}
func save<S: Reader>(_ source: S) -> Saved<S.Item> {{ Saved(value: source.read()) }}
func main() {{
    let input = Source(marker: Marker(number: 77))
    let nested = {}input{}
    let saved = save(nested)
    print(saved.value.number)
}}
"#,
        "Relay(source: ".repeat(layers),
        ")".repeat(layers)
    );
    check_both("nested_associated_result", &source, "77\n");
}

#[test]
fn conditional_drop_checks_erased_trait_requirements() {
    let src = r#"
import sync
let drops = Atomic(0)

trait Reader { func get() -> Int }
trait Matcher { func same(_ other: Self) -> Bool }

class Label<T> { let number: Int }
impl<T: Reader> Drop for Label<T> {
    func drop() { _ = drops.add(self.number) }
}

class Key<T> { let number: Int }
impl<T: Matcher> Drop for Key<T> {
    func drop() { _ = drops.add(self.number) }
}

class Order<T> { let number: Int }
impl<T: Equatable> Drop for Order<T> {
    func drop() { _ = drops.add(self.number) }
}

func main() {
    _ = Label<any Reader>(number: 1)
    precondition(drops.read() == 1)
    _ = Key<any Matcher>(number: 10)
    precondition(drops.read() == 1)
    _ = Order<any Equatable>(number: 100)
    precondition(drops.read() == 1)
    print("ok")
}
"#;
    check_both("drop_erased", src, "ok\n");
}

/// The field gives up its reference during these updates, so a large
/// collection is not copied. Older copies, changed fields, early exits and
/// cancellation must behave as if it had never been empty.
#[test]
fn field_updates_reuse_storage_without_exposing_an_empty_field() {
    let source = r#"import sync
import tasks
import time

let partial = Atomic(0)

class Token { let owner: Bag
    let id: Int }

class Bag {
    var items: [Int] = [1, 2, 3]
    var names: [String: [String]] = [:]
    var seen: Set<String> = Set()
    var tokens: [Token] = []
}

func fails(_ fail: Bool) -> Result<Int, String> { if fail { .err("no") } else { .ok(9) } }

impl Bag {
    func snapshots() {
        let before = self.items
        self.items = self.items.replacing(at: 0, with: 8)
        self.items = self.items.appending(contentsOf: self.items)
        assert(before == [1, 2, 3] && self.items == [8, 2, 3, 8, 2, 3])
        self.names = self.names.inserting(["x"], forKey: "a")
        let names = self.names
        self.names = self.names.inserting(["y"], forKey: "a").inserting(["z"], forKey: "b")
        self.names = self.names.removing("a")
        assert(names == ["a": ["x"]] && self.names == ["b": ["z"]])
        self.seen = self.seen.inserting("s")
        let seen = self.seen
        self.seen = self.seen.removing("s")
        assert(seen.contains("s") && self.seen.isEmpty)
    }
    func reset() -> Int { self.items = [0]
        return 5 }
    func replacedByArgument() {
        self.items = [1, 2]
        self.items = self.items.replacing(at: 1, with: self.reset())
        assert(self.items == [1, 5])
        self.items = self.items.appending(contentsOf: [self.reset(), self.items.count])
        assert(self.items == [1, 5, 5, 1])
    }
    func early(_ fail: Bool) -> Result<Void, String> {
        self.items = self.items.replacing(at: 0, with: fails(fail)?)
        self.names = self.names.inserting([f"{fails(fail)?}"], forKey: "e")
        return .ok(())
    }
    func fromOther(_ other: Bag) {
        self.items = other.items.replacing(at: 0, with: 77)
        assert(self.items[0] == 77 && other.items[0] != 77)
    }
    func observed() {
        self.tokens = [Token(owner: self, id: 1), Token(owner: self, id: 2)]
        self.tokens = self.tokens.replacing(at: 0, with: Token(owner: self, id: 3))
        self.tokens = self.tokens.appending(contentsOf: self.tokens)
        assert(self.tokens.map { token in token.id } == [3, 2, 3, 2])
        self.tokens = []
    }
}

// Stop in the middle of large appends. The field must keep its first three
// numbers and only whole copies of the added array. A timeout may also fire
// before the loop starts, so count only damaged fields.
func cancelled() -> Int {
    let more = (0..<300_000).stream().map { _ in 1 }.toArray()
    var stopped = 0
    for delay in 1..<7 {
        let bag = Bag()
        let result = tasks.withTimeout(time.Duration.milliseconds(delay)) { () -> Result<Int, Never> in
            scoped {
                for _ in 0..<200 { bag.items = bag.items.appending(contentsOf: more) }
                return .ok(bag.items.count)
            } onExit: { if bag.items.count % 300_000 != 3 { _ = partial.add(1) } }
        }
        if result.isErr { stopped += 1 }
    }
    return stopped
}

func main() {
    let bag = Bag()
    bag.snapshots()
    bag.replacedByArgument()
    let before = bag.items
    assert(bag.early(true) == .err("no") && bag.items == before)
    assert(bag.early(false) == .ok(()) && bag.items[0] == 9)
    bag.fromOther(Bag())
    bag.observed()
    var local = ["a": 1]
    let old = local
    let edit = { local = local.inserting(2, forKey: "a") }
    edit()
    assert(old == ["a": 1] && local == ["a": 2])
    let stopped = cancelled()
    print(f"{stopped > 0} {partial.read()}")
}
"#;
    check_both("field_updates", source, "true 0\n");
}

/// An update in the result of `withLock` takes the guarded value, so nothing
/// may see the mutex without one. Early exits, cancellation and copies held
/// elsewhere keep the old value.
#[test]
fn locked_updates_reuse_storage_and_keep_the_old_value_on_other_exits() {
    let source = r#"import sync
import tasks
import time

let drops = Atomic(0)

class Token { let id: Int }
impl Drop for Token {
    func drop() { _ = drops.add(self.id) }
}

struct Loose { let n: Int }
impl Equatable for Loose { func equals(_ other: Loose) -> Bool { self.n % 10 == other.n % 10 } }
impl Hashable for Loose { func hash(into hasher: Hasher) { hasher.combine(self.n % 10) } }

struct Shelf {
    let items: [Int]
    let names: [String: Int]
}
impl Shelf {
    func adding(_ item: Int) -> Shelf { self.copy(items: self.items.appending(item)) }
}

func price(_ fail: Bool) -> Result<Int, String> { if fail { .err("no") } else { .ok(4) } }

func add(_ m: Mutex<[Int]>, _ fail: Bool) -> Result<Int, String> {
    m.withLock { items in
        let item = price(fail)
        guard case let .ok(n) = item else { return (items, item) }
        return (items.appending(n), .ok(items.count))
    }
}

func late(_ n: Int) -> Int {
    tasks.sleep(time.Duration.seconds(10))
    return n
}

func cancelled(_ m: Mutex<[Int]>) -> Bool {
    let result = tasks.withTimeout(time.Duration.milliseconds(5)) { () -> Result<Int, Never> in
        .ok(m.withLock { items in (items.appending(late(7)), 1) })
    }
    return result.isErr
}

func main() {
    let m = Mutex([1, 2])
    let before = m.read()
    precondition(add(m, true) == .err("no") && m.read() == before)
    precondition(add(m, false) == .ok(2) && m.read() == [1, 2, 4] && before == [1, 2])
    precondition(cancelled(m) && m.read() == [1, 2, 4])
    // A longer chain, a closure of the caller and a value read twice.
    let more = [9]
    let last = m.withLock { v in (v.appending(contentsOf: more).removingFirst().appending(v.count), v.last) }
    precondition(last == .some(4) && m.read() == [2, 4, 9, 3])
    let old = m.update { v in v.appending(5) }
    precondition(old == [2, 4, 9, 3] && m.read() == [2, 4, 9, 3, 5])
    let named = { (v: [Int]) -> ([Int], Int) in (v.removingLast(), v.count) }
    precondition(m.withLock(named) == 5 && m.read().count == 4)

    let shelf = Mutex(Shelf(items: [1], names: ["a": 1]))
    let kept = shelf.read()
    shelf.withLock { s in (s.adding(2).copy(names: s.names.inserting(2, forKey: "b")), ()) }
    shelf.withLock { s in (s.adding(3), ()) }
    precondition(shelf.read().items == [1, 2, 3] && shelf.read().names.count == 2)
    precondition(kept.items == [1] && kept.names == ["a": 1])

    // Each token is dropped once, when nothing holds it.
    let tokens = Mutex([Token(id: 1), Token(id: 10), Token(id: 100)])
    let snapshot = tokens.read()
    tokens.withLock { t in (t.removingFirst(), ()) }
    precondition(drops.read() == 0 && snapshot.count == 3)
    let first = tokens.withLock { t in (t.removingFirst(), t.first) }
    precondition(first?.id == .some(10) && snapshot[2].id == 100)
    tokens.withLock { t in (t.replacing(at: 0, with: Token(id: 1000)), ()) }
    tokens.withLock { t in (t.replacing(at: 0, with: Token(id: 5000)), ()) }
    precondition(drops.read() == 1000)

    let loose: Mutex<[Loose: Int]> = Mutex([:])
    for i in 0..<30 { loose.withLock { d in (d.inserting(i, forKey: Loose(n: i)), ()) } }
    precondition(loose.read().count == 10 && loose.read()[Loose(n: 3)] == .some(23))

    let left = Mutex([1])
    let right = Mutex(["x"])
    let counts = sync.withLocks(left, right) { l, r in
        ((l.appending(r.count), r.appending(f"{l.count}")), l.count + r.count)
    }
    precondition(counts == 2 && left.read() == [1, 1] && right.read() == ["x", "1"])

    // Readers hold snapshots while other tasks update the same arrays.
    let shared: Mutex<[Int]> = Mutex([])
    withScope { scope in
        for _ in 0..<4 {
            scope.spawn { for i in 0..<2000 { shared.withLock { v in (v.appending(i), ()) } } }
            scope.spawn {
                for _ in 0..<500 {
                    let seen = shared.read()
                    let count = seen.count
                    tasks.yieldNow()
                    precondition(seen.count == count && seen.appending(1).count == count + 1)
                }
            }
        }
    }
    precondition(shared.read().count == 8000)
    print("ok")
}
"#;
    check_both("locked_updates", source, "ok\n");
}

/// The same updates with values that run user code when they are dropped,
/// keys with generated and handwritten hashing, and shifted elements. Each
/// `drop` must see the finished collection, never an empty field.
#[test]
fn displaced_values_are_dropped_after_the_update_is_stored() {
    let source = r##"import sync

let drops = Atomic(0)
let seen = Atomic(0)

class Token {
    let id: Int
    weak var bag: Bag?
}
impl Drop for Token {
    func drop() {
        _ = drops.add(1)
        // The field must already hold the finished collection.
        if let bag = self.bag { _ = seen.add(bag.tokens.count + bag.byId.count + bag.rows.count) }
    }
}
struct Loose { let n: Int }
impl Equatable for Loose { func equals(_ other: Loose) -> Bool { self.n % 10 == other.n % 10 } }
impl Hashable for Loose { func hash(into hasher: Hasher) { hasher.combine(self.n % 10) } }
struct Name: Equatable, Hashable { let parts: [String]
    let tag: Tag? }
enum Tag: Equatable, Hashable { case none
    case number(Int) }
struct Wrap: Equatable, Hashable { let inner: Loose }
class Bag {
    var tokens: [Token] = []
    var byId: [Int: Token] = [:]
    var rows: [[Token]] = []
    var ints: [Int] = [1, 2, 3]
    var names: [Name: Int] = [:]
    var loose: [Loose: Int] = [:]
    var wraps: Set<Wrap> = Set()
    var maps: [[String: [Int]]] = [[:]]
}
func check(_ what: String, _ dropped: Int, _ held: Int) {
    let d = drops.read()
    let s = seen.read()
    if d != dropped || s != held { print(f"{what}: {d} drops, {s} seen, expected {dropped} {held}") }
    _ = drops.add(-d)
    _ = seen.add(-s)
}
impl Bag {
    func t(_ id: Int) -> Token { Token(id: id, bag: .some(self)) }
    func fill() { self.tokens = [self.t(1), self.t(2), self.t(3)] }
    func ids() -> [Int] { self.tokens.map { token in token.id } }
    func reset() -> Int { self.ints = [7]
        return 1 }
}
func fails(_ fail: Bool) -> Result<Int, String> { if fail { .err("no") } else { .ok(0) } }
func early(_ bag: Bag, _ fail: Bool) -> Result<Void, String> {
    bag.ints = bag.ints.inserting(fails(fail)?, at: 0)
    bag.ints = bag.ints.removing(at: fails(fail)?)
    return .ok(())
}
func main() {
    let bag = Bag()
    bag.fill()
    bag.tokens = bag.tokens.inserting(bag.t(4), at: 1).inserting(bag.t(5), at: -9)
    assert(bag.ids() == [5, 1, 4, 2, 3])
    check("insert", 0, 0)
    bag.tokens = bag.tokens.inserting(bag.t(6), at: 99)
    bag.tokens = bag.tokens.removing(at: 1)
    assert(bag.ids() == [5, 4, 2, 3, 6])
    check("remove", 1, 5)
    bag.tokens = bag.tokens.removingFirst()
    check("first", 1, 4)
    bag.tokens = bag.tokens.removingLast()
    check("last", 1, 3)
    bag.tokens = bag.tokens.removing(at: 3)
    bag.tokens = bag.tokens.removing(at: -1)
    assert(bag.ids() == [4, 2, 3])
    check("outside", 0, 0)
    let old = bag.tokens
    bag.tokens = bag.tokens.replacing(at: 0, with: bag.t(9))
    bag.tokens = bag.tokens.removing(at: 1)
    assert(bag.ids() == [9, 3] && old.map { t in t.id } == [4, 2, 3])
    check("snapshot", 0, 0)
    bag.tokens = bag.tokens.replacing(at: 0, with: bag.t(8))
    check("replace", 1, 2)
    bag.byId[1] = bag.t(1)
    bag.byId[1] = bag.t(2)
    check("subscript", 1, 3)
    bag.byId = bag.byId.inserting(bag.t(3), forKey: 1)
    check("dict insert", 1, 3)
    bag.byId = bag.byId.removing(5)
    check("dict miss", 0, 0)
    bag.byId = bag.byId.removing(1)
    check("dict remove", 1, 2)
    bag.rows = [[bag.t(1), bag.t(2)], []]
    bag.rows[0][1] = bag.t(3)
    check("row", 1, 4)
    let saved = bag.rows
    bag.rows[0][0] = bag.t(4)
    assert(saved[0][0].id == 1 && bag.rows[0][0].id == 4)
    check("shared row", 0, 0)
    assert(bag.ints.inserting(0, at: 0) == [0, 1, 2, 3] && bag.ints == [1, 2, 3])
    bag.ints = bag.ints.removing(at: bag.reset())
    assert(bag.ints == [1, 3])
    bag.ints = [1, 2]
    assert(early(bag, true).isErr && bag.ints == [1, 2])
    assert(early(bag, false).isOk && bag.ints == [1, 2])
    bag.ints = bag.ints.removingLast().removingLast().removingLast().removingFirst()
    assert(bag.ints.isEmpty && bag.ints == [])
    bag.ints = bag.ints.inserting(4, at: 7)
    assert(bag.ints == [4])
    for i in 0..<20 {
        bag.names[Name(parts: [f"{i}"], tag: .some(.number(i)))] = i
        bag.names = bag.names.inserting(i, forKey: Name(parts: [f"{i}"], tag: nil))
        bag.loose[Loose(n: i)] = i
        bag.loose = bag.loose.inserting(i + 100, forKey: Loose(n: i))
        bag.wraps = bag.wraps.inserting(Wrap(inner: Loose(n: i)))
        bag.maps[0][f"{i % 5}"] = [i]
    }
    bag.names = bag.names.removing(Name(parts: ["3"], tag: nil))
    assert(bag.names.count == 39 && bag.loose.count == 10 && bag.wraps.count == 10)
    assert(bag.loose[Loose(n: 3)] == .some(113) && bag.maps[0]["4"] == .some([19]) && bag.maps[0].count == 5)
    bag.byId = [1: bag.t(1), 2: bag.t(2)]
    check("fill", 0, 0)
    // Nothing is dropped before the merged dictionary is stored.
    bag.byId = bag.byId.merging([1: bag.t(3), 5: bag.t(5)])
    check("merge", 1, bag.tokens.count + 3 + bag.rows.count)
    var local = [bag.t(1), bag.t(2)]
    local = local.replacing(at: 0, with: bag.t(3))
    local = local.removingLast()
    local = local.inserting(bag.t(5), at: 0)
    assert(local.map { t in t.id } == [5, 3])
    print("ok")
}
"##;
    check_both("displaced_values", source, "ok\n");
}

/// Copying on every call would take minutes for these shapes.
#[test]
fn repeated_updates_of_class_instances_and_struct_keys_stay_in_place() {
    let source = r#"
class Node { let id: Int }

struct Key: Equatable, Hashable {
    let id: Int
    let name: String
}

class Box {
    var nodes: [Node] = []
    var byId: [Int: Node] = [:]
    var keyed: [Key: Int] = [:]
    var rows: [[Node]] = [[]]
    var maps: [[Int: Int]] = [[:]]
}

func main() {
    let count = 20_000
    let box = Box()
    var local: [Int: Node] = [:]
    for i in 0..<count {
        box.nodes = box.nodes.inserting(Node(id: i), at: i)
        box.nodes = box.nodes.replacing(at: i, with: Node(id: i + 1))
        box.byId = box.byId.inserting(Node(id: i), forKey: i)
        box.byId[i] = Node(id: i + 2)
        box.keyed = box.keyed.inserting(i, forKey: Key(id: i, name: "k"))
        box.maps[0][i] = i
        local[i] = Node(id: i)
    }
    box.rows = [box.nodes]
    for i in 0..<count { box.rows[0][i] = Node(id: i) }
    print(f"{box.nodes[count - 1].id} {box.byId.count} {box.keyed.count} {box.maps[0].count} {local.count}")
    for i in 0..<count {
        box.nodes = box.nodes.removingLast()
        box.byId = box.byId.removing(i)
        box.keyed = box.keyed.removing(Key(id: i, name: "k"))
    }
    print(f"{box.nodes.count} {box.byId.count} {box.keyed.count} {box.rows[0].count}")
}
"#;
    check_both(
        "element_growth",
        source,
        "20000 20000 20000 20000 20000\n0 0 0 20000\n",
    );
}

/// Replacing a struct gives up the old one's collections, also through a
/// method, a nested struct or a generic one. Every other reader must still
/// see the old value, and a failed, stopped or trapped update changes nothing.
#[test]
fn struct_updates_reuse_collections_without_changing_other_copies() {
    let source = r##"import sync
import tasks
import time

let drops = Atomic(0)
let seen = Atomic(0)
let partial = Atomic(0)

class Token {
    let id: Int
    weak var shop: Shop?
}
impl Drop for Token {
    func drop() {
        _ = drops.add(1)
        if let shop = self.shop { _ = seen.add(shop.order.tokens.count * 10 + shop.order.items.count) }
    }
}

struct Loose { let n: Int }
impl Equatable for Loose { func equals(_ other: Loose) -> Bool { self.n % 3 == other.n % 3 } }
impl Hashable for Loose { func hash(into hasher: Hasher) { hasher.combine(self.n % 3) } }

struct Line: Equatable { let name: String
    let sizes: [Int] }
struct Order {
    let id: Int
    let items: [Int]
    let line: Line
    let tokens: [Token]
    let index: [String: Int]
    let loose: [Loose: Int]
}
struct Stack<T: Send> { let values: [T]
    let pushes: Int }

impl Line {
    func sized(_ size: Int) -> Line { self.copy(sizes: self.sizes.appending(size)) }
}
impl Order {
    func adding(_ x: Int) -> Order { self.copy(items: self.items.appending(x)) }
    func twice(_ x: Int) -> Order { return self.copy(id: self.id + self.items.count, items: self.items.appending(x).appending(x + 1)) }
    func sized(_ size: Int) -> Order { self.copy(line: self.line.sized(size).sized(size * 2)) }
    func renamed(_ name: String) -> Order { self.copy(line: self.line.copy(name: name, sizes: self.line.sizes.removingFirst())) }
    func holding(_ token: Token) -> Order { self.copy(tokens: self.tokens.appending(token)) }
    func swapping(_ token: Token, at index: Int) -> Order { self.copy(tokens: self.tokens.replacing(at: index, with: token)) }
    func keyed(_ key: String) -> Order { self.copy(index: self.index.inserting(self.items.count, forKey: key), loose: self.loose.inserting(1, forKey: Loose(n: self.items.count))) }
    func both() -> Order { self.copy(items: self.items.appending(1), line: Line(name: f"{self.items.count}", sizes: self.items.appending(2))) }
    func checked(_ x: Int) -> Result<Order, String> {
        if x < 0 { return .err("negative") }
        return .ok(self.copy(items: self.items.appending(x)))
    }
}
impl<T: Send> Stack<T> {
    static func pushed(_ stack: Stack<T>, _ value: T) -> Stack<T> { stack.pushing(value) }
    func pushing(_ value: T) -> Stack<T> { self.copy(values: self.values.appending(value), pushes: self.pushes + 1) }
    func popping() -> Stack<T> { self.copy(values: self.values.removingLast()) }
}

func blank() -> Order { Order(id: 1, items: [1], line: Line(name: "l", sizes: [1]), tokens: [], index: [:], loose: [:]) }

class Shop {
    var order: Order = blank()
    var stack: Stack<String> = Stack(values: [], pushes: 0)
}
func check(_ what: String, _ dropped: Int, _ held: Int) {
    let d = drops.read()
    let s = seen.read()
    if d != dropped || s != held { print(f"{what}: {d} drops, {s} seen, expected {dropped} {held}") }
    _ = drops.add(-d)
    _ = seen.add(-s)
}
impl Shop {
    func reset() -> Int { self.order = blank().copy(id: 50)
        return 9 }
    func token(_ id: Int) -> Token { Token(id: id, shop: .some(self)) }
    func early(_ x: Int) -> Result<Void, String> {
        self.order = self.order.copy(id: 7, items: self.order.items.appending((self.order.checked(x)?).id))
        return .ok(())
    }
}
func used(_ order: Order) -> Int {
    let next = order.adding(5)
    let again = order.copy(items: order.items.appending(6))
    return order.items.count * 100 + next.items.count * 10 + again.items[again.items.count - 1]
}
func last(_ order: Order) -> Order { order.copy(items: order.items.appending(order.items.count)) }

func cancelled() -> Int {
    let more = (0..<300_000).stream().map { _ in 1 }.toArray()
    var stopped = 0
    for delay in 1..<7 {
        let shop = Shop()
        let result = tasks.withTimeout(time.Duration.milliseconds(delay)) { () -> Result<Int, Never> in
            scoped {
                for _ in 0..<200 { shop.order = shop.order.copy(items: shop.order.items.appending(contentsOf: more)) }
                return .ok(shop.order.items.count)
            } onExit: { if shop.order.items.count % 300_000 != 1 { _ = partial.add(1) } }
        }
        if result.isErr { stopped += 1 }
    }
    return stopped
}

func main() {
    let shop = Shop()
    let first = shop.order
    shop.order = shop.order.adding(2)
    shop.order = shop.order.twice(3)
    assert(first.items == [1] && shop.order.items == [1, 2, 3, 4] && shop.order.id == 3)
    let kept = shop.order
    shop.order = shop.order.sized(4)
    shop.order = shop.order.renamed("n")
    assert(kept.line == Line(name: "l", sizes: [1]) && shop.order.line == Line(name: "n", sizes: [4, 8]))
    shop.order = shop.order.both()
    assert(shop.order.items == [1, 2, 3, 4, 1] && shop.order.line == Line(name: "4", sizes: [1, 2, 3, 4, 2]))
    for i in 0..<5 { shop.order = shop.order.keyed(f"{i}") }
    assert(shop.order.index.count == 5 && shop.order.loose.count == 1 && kept.index.isEmpty)
    shop.order = shop.order.copy(items: shop.order.items.replacing(at: 0, with: shop.reset()))
    assert(shop.order.items == [9, 2, 3, 4, 1] && shop.order.id == 3)
    assert(shop.early(-1) == .err("negative") && shop.order.items.count == 5)
    assert(shop.early(1) == .ok(()) && shop.order.items == [9, 2, 3, 4, 1, 3] && shop.order.id == 7)

    shop.order = shop.order.holding(shop.token(1))
    shop.order = shop.order.holding(shop.token(2))
    check("hold", 0, 0)
    shop.order = shop.order.swapping(shop.token(3), at: 0)
    check("swap", 1, 26)
    let old = shop.order
    shop.order = shop.order.swapping(shop.token(4), at: 1)
    assert(old.tokens[1].id == 2 && shop.order.tokens[1].id == 4)
    check("shared swap", 0, 0)
    shop.order = shop.order.copy(items: shop.order.items.removingLast(), tokens: shop.order.tokens.removingFirst())
    assert(shop.order.tokens.count == 1 && old.tokens.count == 2)
    check("shared drop", 0, 0)
    shop.order = shop.order.copy(tokens: [])
    check("clear", 1, 5)

    shop.stack = shop.stack.pushing("a").pushing("b")
    shop.stack = Stack<String>.pushed(shop.stack, "c").popping()
    assert(shop.stack.values == ["a", "b"] && shop.stack.pushes == 3)
    var stack: Stack<Int>
    let other = Stack(values: [1], pushes: 1)
    stack = other.pushing(2)
    stack = stack.pushing(3)
    assert(stack.values == [1, 2, 3] && other.values == [1])
    var boxed = stack
    let edit = { boxed = boxed.pushing(4)
        boxed = boxed.copy(values: boxed.values.appending(boxed.pushes)) }
    edit()
    assert(boxed.values == [1, 2, 3, 4, 4] && stack.values == [1, 2, 3])
    var pair = (blank(), 1)
    pair = (pair.0.adding(2), 2)
    assert(pair.0.items == [1, 2])
    var orders = [blank(), blank()]
    let saved = orders
    orders[0] = orders[0].adding(3)
    assert(orders[0].items == [1, 3] && saved[0].items == [1])
    assert(used(blank()) == 126 && last(last(blank())).items == [1, 1, 2])
    let base = blank()
    let counts = [1, 2].map { x in base.copy(items: base.items.appending(contentsOf: [x, base.items.count])).items.count }
    assert(counts == [3, 3] && base.items == [1])
    print(f"{cancelled() > 0} {partial.read()}")
}
"##;
    // A stopped loop keeps one element beyond whole appends. A timeout may
    // also fire before its loop starts, so count only damaged fields.
    check_both("struct_updates", source, "true 0\n");
}

/// Array elements give up and take back whole values.
#[test]
fn element_updates_reuse_the_collections_inside_them() {
    let source = r##"import sync
let drops = Atomic(0)
let seen = Atomic(0)
class Tok { let id: Int
    weak var bag: Bag? }
impl Drop for Tok { func drop() { _ = drops.add(1)
    if let bag = self.bag { _ = seen.add(bag.rows[0].count * 10 + bag.parts[1].toks.count) } } }
struct Part { let name: String
    let toks: [Tok]
    let nums: [Int] }
class Bag { var rows: [[Tok]] = [[], []]
    var parts: [Part] = [] }
impl Part { func adding(_ t: Tok) -> Part { self.copy(toks: self.toks.appending(t), nums: self.nums.appending(t.id)) } }
func fails(_ x: Int) -> Result<Int, String> { if x < 0 { .err("neg") } else { .ok(x) } }
func early(_ bag: Bag, _ x: Int) -> Result<Void, String> {
    bag.parts[1] = bag.parts[1].copy(nums: bag.parts[1].nums.appending(fails(x)?))
    return .ok(())
}
func main() {
    let bag = Bag()
    let tok = { (id: Int) -> Tok in Tok(id: id, bag: .some(bag)) }
    bag.rows[0] = bag.rows[0].appending(tok(1)).appending(tok(2))
    bag.parts = [Part(name: "a", toks: [], nums: []), Part(name: "b", toks: [], nums: [])]
    bag.rows[0] = bag.rows[0].replacing(at: 0, with: tok(3))
    print(f"{drops.read()} {seen.read()}")
    let old = bag.rows
    bag.rows[0] = bag.rows[0].removingLast()
    print(f"{old[0].count} {bag.rows[0].count} {drops.read()} {seen.read()}")
    let parts = bag.parts
    bag.parts[1] = bag.parts[1].adding(tok(7)).adding(tok(8))
    bag.parts[1] = bag.parts[0].copy(name: "c", toks: bag.parts[1].toks.removingFirst())
    print(f"{parts[1].toks.count} {bag.parts[1].toks[0].id} {bag.parts[1].nums.count} {bag.parts[0].name} {bag.parts[1].name} {drops.read()} {seen.read()}")
    assert(early(bag, -1).isErr && bag.parts[1].nums.isEmpty)
    assert(early(bag, 5).isOk && bag.parts[1].nums == [5])
    var grid = [[1], [2]]
    let kept = grid
    grid[1] = grid[0].appending(9)
    grid[0] = grid[0].appending(3)
    var cube = [[[1]]]
    cube[0][0] = cube[0][0].appending(2)
    print(f"{grid!r} {kept!r} {cube!r}")
}
"##;
    check_both(
        "element_updates",
        source,
        "1 20\n2 1 1 20\n0 8 0 a c 2 31\n[[1, 3], [1, 9]] [[1], [2]] [[[1, 2]]]\n",
    );
}

/// Places that hold a collection: the setup, the old value, one round of the
/// loop and the final value. `EXPR` stands for the update of the old value.
const PLACES: &[[&str; 4]] = &[
    ["var a = big", "a", "a = EXPR", "a"],
    ["let h = Field(v: big)", "h.v", "h.v = EXPR", "h.v"],
    [
        "var a = big\n    let step = { (i: Int) -> Void in a = EXPR }",
        "a",
        "step(i)",
        "a",
    ],
    [
        "let h = Holder(part: Part(id: 1, v: big))",
        "h.part.v",
        "h.part = h.part.copy(v: EXPR)",
        "h.part.v",
    ],
    [
        "let h = Holder(part: Part(id: 1, v: big))",
        "h.part.v",
        "h.part = Part(id: h.part.id + 1, v: EXPR)",
        "h.part.v",
    ],
    [
        "let h = Holder(part: Part(id: 1, v: big))",
        "self.v",
        "h.part = h.part.METHOD(i)",
        "h.part.v",
    ],
    [
        "let h = Field(v: big)",
        "v",
        "h.v = FUNCTION(h.v, i)",
        "h.v",
    ],
    [
        "let h = Field(v: big)",
        "v",
        "h.v = Part.FUNCTION(h.v, i)",
        "h.v",
    ],
    [
        "let h = Field(v: big)",
        "v",
        "h.v = Side.left.FUNCTION(h.v, i)",
        "h.v",
    ],
    [
        "let h = Field(v: big)",
        "self.v",
        "h.v = h.METHOD(i)",
        "h.v",
    ],
    [
        "let h = Nest(outer: Outer(part: Part(id: 1, v: big)))",
        "h.outer.part.v",
        "h.outer = h.outer.copy(part: h.outer.part.copy(v: EXPR))",
        "h.outer.part.v",
    ],
    [
        "let h = Holder(part: Part(id: 1, v: big))",
        "self.v",
        "h.part = h.part.METHOD(i).copy(id: i)",
        "h.part.v",
    ],
    [
        "var a = Part(id: 1, v: big)",
        "self.v",
        "a = a.STATEMENTS(i)",
        "a.v",
    ],
    [
        "var a = [Part(id: 1, v: big)]",
        "self.v",
        "a[0] = a[0].METHOD(i)",
        "a[0].v",
    ],
    ["var a = (1, big)", "a.1", "a = (a.0 + 1, EXPR)", "a.1"],
    [
        "var a: V? = .some(big)",
        "v",
        "if let v = a { a = .some(EXPR) }",
        "(a ?? EMPTY)",
    ],
    ["var a = [big]", "a[0]", "a[0] = EXPR", "a[0]"],
    ["var a = [[big]]", "a[0][0]", "a[0][0] = EXPR", "a[0][0]"],
    [
        "var a = [Part(id: 1, v: big)]",
        "a[0].v",
        "a[0] = a[0].copy(v: EXPR)",
        "a[0].v",
    ],
    [
        "var m = [1: big]",
        "m.get(1, default: EMPTY)",
        "m[1] = EXPR",
        "(m[1] ?? EMPTY)",
    ],
    [
        "var m = [1: big]",
        "(m[1] ?? EMPTY)",
        "m[1] = EXPR",
        "(m[1] ?? EMPTY)",
    ],
    [
        "var m = [1: big]",
        "v",
        "if let v = m[1] { m[1] = EXPR }",
        "(m[1] ?? EMPTY)",
    ],
    [
        "let m = Mutex(big)",
        "v",
        "_ = m.withLock { v in (EXPR, i) }",
        "m.read()",
    ],
    [
        "let m = Mutex(Part(id: 1, v: big))",
        "p.v",
        "m.withLock { p in\n        if i < 0 { return (p, ()) }\n        \
         return (p.copy(v: EXPR), ())\n    }",
        "m.read().v",
    ],
    [
        "let n = Mutex(1)\n    let m = Mutex(big)",
        "v",
        "sync.withLocks(n, m) { c, v in ((c + 1, EXPR), ()) }",
        "m.read()",
    ],
    [
        "let m = Mutex(Part(id: 1, v: big))",
        "p.v",
        "_ = m.withLock { p in if i < 0 { (p, 0) } else { (p.copy(v: EXPR), p.id) } }",
        "m.read().v",
    ],
    [
        "let m = Mutex(big)",
        "v",
        "_ = m.withLock { v in\n        match i {\n            case -1 => (v, true)\n            \
         case _ => { (EXPR, v.isEmpty) }\n        }\n    }",
        "m.read()",
    ],
    [
        "let n: Mutex<V> = Mutex(EMPTY)\n    let m = Mutex(big)",
        "from",
        "if i % 2 == 0 {\n        sync.withLocks(n, m) { to, from in ((EXPR, to), ()) }\n    } else {\n        \
         sync.withLocks(m, n) { to, from in ((EXPR, to), ()) }\n    }",
        "m.read()",
    ],
    [
        "let m = Mutex(big)",
        "v",
        "m.update { v in EXPR }",
        "m.read()",
    ],
    [
        "let m = Mutex(big)",
        "v",
        "if i >= 0 { _ = m.update { v in if i < 0 { v } else { EXPR } } }",
        "m.read()",
    ],
    [
        "let a = Field(v: big)",
        "a.v",
        "a.v = if i < 0 { a.v } else { EXPR }",
        "a.v",
    ],
    [
        "var m = [1: big]",
        "v",
        "m[1] = match m[1] {\n        case .some(v) => EXPR\n        case .none => EMPTY\n    }",
        "(m[1] ?? EMPTY)",
    ],
];

/// Repeat each update in each place. `updates` pairs an expression on `OLD`
/// with the number of elements that one round adds. `seed` adds elements to
/// `v` until it has `size` of them. `size` and `rounds` are
/// large enough for a single form that copies to exceed the limit. The limit is
/// processor time, because a busy machine makes a correct program wait.
fn check_growth(ty: &str, seed: &str, (size, rounds): (i64, i64), updates: &[(&str, i64)]) {
    let empty = match ty {
        "[Int]" | "[Item]" => "[]",
        "[Int: Int]" | "[Int: Item]" => "[:]",
        "String" => "\"\"",
        _ => "Set()",
    };
    // Counting the characters of a long string is slow.
    let count = if ty == "String" {
        "utf8.count"
    } else {
        "count"
    };
    let mut functions = String::new();
    let mut calls = String::new();
    let mut expected = String::new();
    for (update, (expr, added)) in updates.iter().enumerate() {
        functions += &format!(
            "func updated{update}(_ v: V, _ i: Int) -> V {{ {on_v} }}\n\
             impl Side {{ func updated{update}(_ v: V, _ i: Int) -> V {{ {on_v} }} }}\n\
             impl Field {{ func with{update}(_ i: Int) -> V {{ {on_self} }} }}\n\
             impl Part {{\n    static func updated{update}(_ v: V, _ i: Int) -> V {{ {on_v} }}\n    \
             func with{update}(_ i: Int) -> Part {{ self.copy(v: {on_self}) }}\n    \
             func stepped{update}(_ i: Int) -> Part {{\n        if i < 0 {{ print(i) }}\n        \
             return self.copy(v: {on_self})\n    }}\n}}\n",
            on_v = expr.replace("OLD", "v"),
            on_self = expr.replace("OLD", "self.v"),
        );
        for (place, template) in PLACES.iter().enumerate() {
            // The entry still holds the value that the `match` inspects.
            if ty.contains("Item") && template[2].contains(".some(v)") {
                continue;
            }
            let [setup, _, step, result] = template.map(|text| {
                text.replace("EXPR", &expr.replace("OLD", template[1]))
                    .replace("METHOD", &format!("with{update}"))
                    .replace("STATEMENTS", &format!("stepped{update}"))
                    .replace("FUNCTION", &format!("updated{update}"))
            });
            functions += &format!(
                "func t{update}x{place}(_ big: V) -> Int {{\n    {setup}\n    \
                 for i in 0..<{rounds} {{ {step} }}\n    return {result}.{count}\n}}\n"
            );
            calls += &format!("    print(t{update}x{place}(big) - {size})\n");
            expected += &format!("{}\n", added * rounds);
        }
    }
    let source = format!(
        "import sync\nclass Item {{ let n: Int }}\ntypealias V = {ty}\n\
         func sum(_ a: Int, _ b: Int) -> Int {{ a + b }}\n\
         class Field {{ var v: V }}\n\
         struct Part {{ let id: Int\n    let v: V }}\n\
         class Holder {{ var part: Part }}\n\
         struct Outer {{ let part: Part }}\n\
         class Nest {{ var outer: Outer }}\n\
         enum Side {{ case left }}\n\
         {functions}\
         func main() {{\n    var v: V = EMPTY\n    {seed}\n    let big = v\n{calls}}}\n"
    )
    .replace("SIZE", &size.to_string())
    .replace("EMPTY", empty);
    check_runs("growth", &source, &expected, |binary| {
        let mut limited = Command::new("sh");
        limited
            .args(["-c", "ulimit -t 15 && exec \"$0\""])
            .arg(binary);
        limited
    });
}

#[test]
fn array_updates_do_not_copy_in_any_place() {
    check_growth(
        "[Int]",
        "for i in 0..<SIZE { v = v.appending(i) }",
        (2_000_000, 10_000),
        &[
            ("OLD.appending(i)", 1),
            ("OLD.appending(contentsOf: [i, i])", 2),
            ("OLD.replacing(at: i, with: i)", 0),
            ("OLD.inserting(i, at: OLD.count)", 1),
            ("OLD.removing(at: OLD.count - 1)", -1),
            ("OLD.removingLast()", -1),
        ],
    );
}

#[test]
fn dictionary_updates_do_not_copy_in_any_place() {
    check_growth(
        "[Int: Int]",
        "for i in 0..<SIZE { v[i] = i }",
        (100_000, 10_000),
        &[
            ("OLD.inserting(i, forKey: i + SIZE)", 1),
            ("OLD.removing(i)", -1),
            ("OLD.merging([i + SIZE: 1])", 1),
            ("OLD.merging([i + SIZE: 1, i: 2], sum)", 1),
        ],
    );
}

#[test]
fn updates_of_collections_of_objects_do_not_copy() {
    check_growth(
        "[Item]",
        "for i in 0..<SIZE { v = v.appending(Item(n: i)) }",
        (400_000, 5_000),
        &[
            ("OLD.appending(Item(n: i))", 1),
            ("OLD.replacing(at: i, with: Item(n: i))", 0),
            ("OLD.removingLast()", -1),
        ],
    );
    check_growth(
        "[Int: Item]",
        "for i in 0..<SIZE { v[i] = Item(n: i) }",
        (100_000, 5_000),
        &[
            ("OLD.inserting(Item(n: i), forKey: i + SIZE)", 1),
            ("OLD.removing(i)", -1),
        ],
    );
}

#[test]
fn set_updates_do_not_copy_in_any_place() {
    check_growth(
        "Set<Int>",
        "for i in 0..<SIZE { v = v.inserting(i) }",
        (100_000, 10_000),
        &[
            ("OLD.inserting(i + SIZE)", 1),
            ("OLD.removing(i)", -1),
            ("OLD.union(Set.from([i + SIZE]))", 1),
            ("OLD.subtracting(Set.from([i]))", -1),
            ("OLD.symmetricDifference(Set.from([i]))", -1),
        ],
    );
}

#[test]
fn text_updates_do_not_copy_in_any_place() {
    check_growth(
        "String",
        "v = \"x\"\n    while v.utf8.count < SIZE { v = v + v }",
        (1 << 25, 40_000),
        &[("OLD + \"x\"", 1), ("f\"{OLD}{i % 10}!\"", 2)],
    );
}

/// Each branch of an `if` or a `match` can reuse the storage of the field it
/// updates. Older copies, early exits and values that a branch or an update
/// drops must behave as if the whole expression ran before the store.
#[test]
fn branches_update_a_field_without_exposing_an_empty_one() {
    let source = r##"class Log { var seen: [Int] = [] }
class Token {
    let id: Int
    let log: Log
    weak var cart: Cart?
}
impl Drop for Token {
    func drop() {
        let held = if let cart = self.cart { cart.tokens.count + 100 * cart.items.count } else { -1 }
        self.log.seen = self.log.seen.appending(self.id).appending(held)
    }
}

struct Bag {
    let items: [Int]
    let tokens: [Token]
}

class Cart {
    var items: [Int] = []
    var tokens: [Token] = []
    var names: [String: [Int]] = [:]
    var text: String = ""
    let log: Log = Log()
    var bag: Bag = Bag(items: [], tokens: [])
}

impl Cart { func token(_ n: Int) -> Token { Token(id: n, log: self.log, cart: .some(self)) } }

enum Step {
    case add(Int)
    case addAll([Int])
    case skip
    case last
}

func fails(_ n: Int) -> Result<Int, String> {
    if n % 5 == 0 { .err("five") } else { .ok(n) }
}

func apply(_ cart: Cart, _ step: Step) {
    cart.items = match step {
        case .add(n) if n > 100 => cart.items.appending(0)
        case .add(n) => cart.items.appending(n)
        case .addAll(more) => cart.items.appending(contentsOf: more)
        case .skip => cart.items
        case .last => cart.items.removingLast()
    }
}

func tryAdd(_ cart: Cart, _ n: Int) -> Result<Int, String> {
    cart.items = if n > 2 { cart.items.appending(fails(n)?) } else { cart.items.appending(-n) }
    return .ok(cart.items.count)
}

func tokens(_ cart: Cart, _ n: Int) {
    cart.tokens = if n % 2 == 0 {
        let fresh = cart.token(n)
        cart.tokens.appending(fresh)
    } else if cart.tokens.count > 1 {
        cart.tokens.removing(at: 0)
    } else {
        cart.tokens
    }
    print(f"tokens {cart.tokens.count}")
}

func nested(_ cart: Cart, _ a: Bool, _ b: Bool) {
    cart.bag = if a {
        let extra = [1, 2, 3]
        if b { cart.bag.copy(items: cart.bag.items.appending(contentsOf: extra)) } else {
            cart.bag.copy(tokens: cart.bag.tokens.appending(cart.token(90)))
        }
    } else { Bag(items: [], tokens: []) }
}

func group(_ cart: Cart, _ key: String, _ n: Int) {
    cart.names[key] = if let old = cart.names[key] { old.appending(n) } else { [n] }
}

// Ending `held` runs a user method, which must find the old array.
func choices(_ cart: Cart) {
    for n in 0..<4 {
        cart.items = if n % 2 == 0 {
            let held = cart.token(200 + n)
            cart.items.appending(held.id)
        } else { cart.items.appending(n) }
        cart.items = match Optional<Token>.some(cart.token(300 + n)) {
            case .some(held) => cart.items.appending(held.id)
            case .none => cart.items
        }
    }
    let twice = [cart.items.count, 5]
    cart.items = if twice[0] > 2 { cart.items.appending(contentsOf: cart.items) } else { twice }
}

// The removed token goes before the one in the old bag.
func removed(_ cart: Cart) {
    cart.bag = Bag(items: [1], tokens: [cart.token(60)])
    cart.bag = if cart.bag.items.isEmpty { cart.bag } else {
        Bag(items: cart.bag.items.appending(2), tokens: [cart.token(61), cart.token(62)].removing(at: 0))
    }
}

func main() {
    let cart = Cart()
    cart.tokens = [cart.token(70)]
    for step in [Step.add(1), .add(500), .addAll([7, 8]), .skip, .last] { apply(cart, step) }
    let alias = cart.items
    apply(cart, .add(3))
    print(f"{alias!r} {cart.items!r}")
    for n in 0..<8 {
        match tryAdd(cart, n) {
            case .ok(c) => print(f"ok {c}")
            case .err(e) => print(e)
        }
    }
    print(f"{cart.items!r}")
    for n in 0..<7 { tokens(cart, n) }
    for (a, b) in [(true, true), (true, false), (true, true), (false, true)] { nested(cart, a, b); print(f"bag {cart.bag.items!r} {cart.bag.tokens.count}") }
    for n in 0..<9 { group(cart, f"k{n % 3}", n) }
    print(f"{cart.names["k0"]!r} {cart.names["k2"]!r}")
    cart.text = if cart.items.isEmpty { "" } else { cart.text + "x" }
    cart.text = if cart.items.isEmpty { "" } else { f"{cart.text}y{cart.items.count}" }
    print(cart.text)
    var rows = [[1], [2, 3]]
    rows[1] = if rows[0].count == 1 { rows[1].appending(4) } else { rows[1] }
    print(f"{rows!r}")
    var captured: [Int] = []
    [1, 2, 3].forEach { n in captured = if n == 2 { captured } else { captured.appending(n) } }
    print(f"{captured!r}")
    choices(cart)
    removed(cart)
    print(f"{cart.log.seen!r}")
}
"##;
    let expected = "\
[1, 0, 7] [1, 0, 7, 3]
ok 5
ok 6
ok 7
ok 8
ok 9
five
ok 10
ok 11
[1, 0, 7, 3, 0, -1, -2, 3, 4, 6, 7]
tokens 2
tokens 1
tokens 2
tokens 1
tokens 2
tokens 1
tokens 2
bag [1, 2, 3] 0
bag [1, 2, 3] 1
bag [1, 2, 3, 1, 2, 3] 1
bag [] 0
some([0, 3, 6]) some([2, 5, 8])
xy11
[[1], [2, 3, 4]]
[1, 3]
[70, 1101, 0, 1101, 2, 1101, 90, 1102, 200, 1102, 300, 1202, 301, 1402, 202, 1502, 302, 1602, 303, 1802, 61, 3802, 60, 3802]
";
    check_both("branch_updates", source, expected);
}

/// Reading an optional, an element or a size leaves the value in its field.
/// Replacing that field afterwards, and the last use of a variable, must drop
/// everything at the same time as before.
#[test]
fn reads_inside_a_stored_value_keep_the_drop_order() {
    let source = r##"class Log { var seen: [Int] = [] }
class Token {
    let id: Int
    let log: Log
}
impl Drop for Token {
    func drop() { self.log.seen = self.log.seen.appending(self.id) }
}
struct Holder {
    let token: Token?
    let result: Result<Token, String>
    let tokens: [Token]
    let range: Range<Int>
    let text: String
}
class Node {
    var next: Node? = nil
    var token: Token? = nil
    var items: [[Int]] = []
    var names: [String: Token] = [:]
    var text: String = ""
    let id: Int
}
func first(_ log: Log) -> Int {
    let tokens = [Token(id: 1, log: log), Token(id: 2, log: log)]
    let last = tokens.last
    log.seen = log.seen.appending(1000)
    return last?.id ?? 0
}
func some(_ log: Log) -> Bool {
    let token: Token? = .some(Token(id: 3, log: log))
    let found = token.isSome
    log.seen = log.seen.appending(1001)
    return found
}
func dict(_ log: Log) -> Int {
    let all = [1: Token(id: 4, log: log)]
    let one = all[1]
    log.seen = log.seen.appending(1002)
    return one!.id
}
func walk(_ node: Node) -> Int {
    if let next = node.next {
        node.next = nil
        return node.id + walk(next)
    }
    return node.id
}
func replace(_ node: Node, _ log: Log) {
    if let old = node.token {
        node.token = .some(Token(id: old.id + 1, log: log))
        log.seen = log.seen.appending(old.id * 100)
    }
    let id = (node.token ?? Token(id: -1, log: log)).id
    node.token = nil
    log.seen = log.seen.appending(id * 1000)
}
func main() {
    let log = Log()
    print(f"{first(log)} {some(log)} {dict(log)}")
    let node = Node(next: .some(Node(next: .some(Node(id: 3)), id: 2)), token: .some(Token(id: 20, log: log)), items: [[1], [2, 3]], names: ["a": Token(id: 30, log: log)], text: "héllo", id: 1)
    print(walk(node))
    replace(node, log)
    let n = 0
    print(f"{node.items[n + 1].count} {node.items[node.items.count - 1][n]} {node.items.first!.count} {node.items.last!.count}")
    node.items[1] = node.items[n + 1].appending(4)
    let was = node.items
    node.items[0] = (node.items.first ?? []).appending(9)
    print(f"{was!r} {node.items!r}")
    print(f"{node.names["a"]!.id} {node.names["b"].isNone} {node.text.utf8.count} {node.text.utf16.count} {node.text.scalars.count} {node.text.utf8.isEmpty} {node.text.utf8[n + 1]}")
    let holder = Holder(token: nil, result: .ok(Token(id: 40, log: log)), tokens: [], range: 3..<3, text: "x")
    print(f"{holder.token.isNone} {holder.result.isOk} {holder.tokens.first.isNone} {holder.range.isEmpty} {holder.text.utf8.count}")
    let view = holder.text.utf8
    print(f"{view.count} {view[0]} {view.isEmpty}")
    print(f"{log.seen!r}")
}
"##;
    let expected = "\
2 true 4
6
2 2 1 2
[[1], [2, 3, 4]] [[1, 9], [2, 3, 4]]
30 true 6 5 5 false 195
true true true true 1
1 120 false
[1000, 2, 1, 1001, 3, 1002, 4, 2000, 20, 21, 21000]
";
    check_both("stored_reads", source, expected);
}

/// Values that a nested update displaces are dropped once the whole new value
/// is stored. Stopping early keeps every element.
#[test]
fn nested_updates_store_before_drop_and_survive_cancellation() {
    let source = r##"import sync
import tasks
import time

let drops = Atomic(0)
let seen = Atomic(0)
let partial = Atomic(0)

class Token {
    let id: Int
    weak var bag: Bag?
}
impl Drop for Token {
    func drop() {
        _ = drops.add(1)
        if let bag = self.bag { _ = seen.add(bag.total()) }
    }
}
struct Part { let id: Int
    let tokens: [Token] }
class Bag {
    var byName: [String: [Token]] = [:]
    var maybe: [Token]? = nil
    var pair: (Int, [Token]) = (0, [])
    var part: Part = Part(id: 0, tokens: [])
    var grid: [[[Token]]] = [[[]]]
    var numbers: [Int: [Int]] = [:]
}
impl Bag {
    func total() -> Int {
        self.byName.get("a", default: []).count + (self.maybe ?? []).count + self.pair.1.count +
            self.part.tokens.count + self.grid[0][0].count
    }
}
actor Log { var lines: [Int: [String]] = [:] }
impl Log {
    func add(_ line: String) -> Int {
        self.lines[0] = self.lines.get(0, default: []).appending(line)
        return self.lines.get(0, default: []).count
    }
}
func swapped(_ tokens: [Token], _ next: Token) -> [Token] { tokens.replacing(at: 0, with: next) }
func check(_ what: String, _ dropped: Int, _ held: Int) {
    let d = drops.read()
    let s = seen.read()
    if d != dropped || s != held { print(f"{what}: {d} drops, {s} seen, expected {dropped} {held}") }
    _ = drops.add(-d)
    _ = seen.add(-s)
}
func cancelled() -> Int {
    let more = (0..<300_000).stream().map { _ in 1 }.toArray()
    var stopped = 0
    for delay in 1..<7 {
        let bag = Bag()
        let result = tasks.withTimeout(time.Duration.milliseconds(delay)) { () -> Result<Int, Never> in
            scoped {
                for _ in 0..<200 {
                    bag.numbers[1] = bag.numbers.get(1, default: []).appending(contentsOf: more)
                }
                return .ok(1)
            } onExit: { _ = partial.add(bag.numbers.get(1, default: []).count % 300_000) }
        }
        if result.isErr { stopped += 1 }
    }
    return stopped
}
func main() {
    let bag = Bag()
    let token = { (id: Int) -> Token in Token(id: id, bag: .some(bag)) }
    bag.byName["a"] = bag.byName.get("a", default: []).appending(token(1))
    bag.maybe = .some([token(2)])
    bag.pair = (1, [token(3)])
    bag.part = Part(id: 1, tokens: [token(4)])
    bag.grid[0][0] = [token(5)]
    check("fill", 0, 0)
    bag.byName["a"] = (bag.byName["a"] ?? []).replacing(at: 0, with: token(6))
    check("dictionary", 1, 5)
    if let held = bag.maybe { bag.maybe = .some(held.replacing(at: 0, with: token(7))) }
    check("optional", 1, 5)
    bag.pair = (2, bag.pair.1.replacing(at: 0, with: token(8)))
    check("tuple", 1, 5)
    bag.part = Part(id: 2, tokens: bag.part.tokens.replacing(at: 0, with: token(9)))
    check("constructor", 1, 5)
    bag.grid[0][0] = bag.grid[0][0].replacing(at: 0, with: token(10))
    check("nested", 1, 5)
    bag.maybe = .some(swapped(bag.maybe ?? [], token(11)))
    check("function", 1, 5)
    bag.byName["a"] = bag.byName.get("a", default: []).removingLast()
    check("remove", 1, 4)
    let log = Log()
    _ = log.add("x")
    print(f"{cancelled() > 0} {partial.read()} {log.add("y")}")
}
"##;
    check_both("nested_drops", source, "true 0 2\n");
}

/// A write through a struct in an array keeps the other fields and copies.
/// Copying the large collections in every round would exceed the time limit.
#[test]
fn subscripts_through_array_elements_write_in_place() {
    let source = r#"
struct Part { var name: String
    var items: [Int]
    var map: [Int: Int]
    var rows: [[Int]] }
class Bag { var parts: [Part] }
func main() {
    let size = 1_000_000
    let big = (0..<size).stream().toArray()
    let bag = Bag(parts: [Part(name: "a", items: big, map: [:], rows: [big])])
    let before = bag.parts
    for i in 0..<20_000 {
        bag.parts[0].items[i] = -1
        bag.parts[0].rows[0][i] = -2
        bag.parts[0].map[i] = i
    }
    let part = bag.parts[0]
    print(f"{part.name} {part.items[19_999]} {part.items[20_000]} {part.rows[0][19_999]} {part.map.count}")
    let old = before[0]
    print(f"{old.name} {old.items[19_999]} {old.rows[0][19_999]} {old.map.count} {big[0]}")
}
"#;
    check_both(
        "element_subscripts",
        source,
        "a -1 20000 -2 20000\na 19999 19999 0 0\n",
    );
}

/// The array ends after the value of the round that leaves the loop, with and
/// without optimization.
#[test]
fn an_array_outlives_the_value_of_the_loop_that_reads_it() {
    let source = r#"import sync

let log = Atomic(0)

class Token { let id: Int }
impl Drop for Token {
    func drop() { _ = log.add(log.read() * 9 + self.id) }
}

func tokens() -> [Token] { [Token(id: 1), Token(id: 2), Token(id: 3)] }
func seen() -> Int {
    let value = log.read()
    _ = log.add(-value)
    return value
}
func find(_ id: Int) -> Int {
    for token in tokens() { if token.id == id { return token.id } }
    return 0
}
func check(_ id: Int) -> Result<Int, String> { if id == 2 { .err("two") } else { .ok(id) } }
func checked() -> Result<Void, String> {
    for token in tokens() { _ = check(token.id)? }
    return .ok(())
}

func main() {
    print(f"{find(2)} {seen()}")
    print(f"{find(9)} {seen()}")
    print(f"{checked()!r} {seen()}")
    var last: Token? = nil
    for token in tokens() {
        if token.id == 2 { continue }
        last = .some(token)
    }
    print(f"{seen()}")
    last = nil
    print(f"{seen()}")
    let cursor = tokens().iter()
    for token in cursor { if token.id == 1 { break } }
    for token in cursor { print(f"{token.id}") }
    let optional: [Int?] = [.some(4), nil]
    for value in optional { print(f"{value!r}") }
    for value in (Int.max - 1)...Int.max { print(f"{value == Int.max}") }
}
"#;
    check_both(
        "loop_drops",
        source,
        "2 321\n0 321\nerr(\"two\") 321\n21\n3\n2\n3\nsome(4)\nnil\nfalse\ntrue\n",
    );
}

/// A function or closure without a result can end with a call that returns
/// something. Nobody gets that value, so it ends there, as in a statement.
#[test]
fn the_last_value_of_a_body_without_a_result_is_released() {
    let source = r#"import sync
class T { let id: Int }
let n = Atomic(0)
impl Drop for T { func drop() { _ = n.add(1) } }
trait Shape { func make() -> [T] func go() { self.make() } }
struct S { let id: Int }
impl Shape for S { func make() -> [T] { [T(id: self.id)] } }
actor A { var v: [T] = [] }
impl A {
    func swap() -> [T] { let old = self.v
        self.v = [T(id: 1)]
        return old }
    func add() { self.swap() }
}
func fails(_ i: Int) -> Result<[T], String> { if i > 5 { return .err("no") }
    return .ok([T(id: i)]) }
func tried(_ i: Int) { fails(i) }
func later(_ i: Int) { par let x = fails(i)
    fails(i + 1) }
func grow(_ m: Mutex<[T]>) { m.update { v in v.appending(T(id: 1)) } }
func branches(_ i: Int) { if i > 5 { [T(id: i)] } else { match i { case 1 => [T(id: 1), T(id: 2)] case _ => { [T(id: i)] } } } }
func order() { let before = n.read()
    { () -> Void in S(id: 1).make() }()
    print(n.read() - before) }
func main() {
    let a = A()
    for i in 0..<10 { let m = Mutex([T(id: 0)])
        grow(m)
        a.add()
        S(id: i).go()
        tried(i)
        later(i)
        branches(i)
    }
    order()
    print(n.read())
}
"#;
    // 20 + 9 + 10 + 6 + 11 + 11 in the loop, and 1 in `order`.
    check_both("unused_tail", source, "1\n68\n");
}

/// A closure that decides between two values runs before the dictionary gives
/// up its storage. A copy in every round would exceed the time limit.
#[test]
fn merging_with_a_rule_updates_in_place() {
    let source = r#"
class Totals {
    var counts: [Int: Int] = [:]
    var parts: [[Int: Int]] = []
    var byName: [String: [Int: Int]] = [:]
}
func main() {
    var big: [Int: Int] = [:]
    for i in 0..<100_000 { big[i] = i }
    let totals = Totals(counts: big, parts: [big], byName: ["a": big])
    var local = big
    var calls = 0
    for i in 0..<10_000 {
        let more = [i: 1, i + 100_000: 2]
        totals.counts = totals.counts.merging(more) { old, new in
            calls += 1
            return old + new
        }
        totals.parts[0] = totals.parts[0].merging(more) { old, new in old - new }
        totals.byName["a"] = (totals.byName["a"] ?? [:]).merging(more) { old, new in old * new }
        local = local.merging(more) { _, new in new }
    }
    print(f"{calls} {totals.counts.count} {totals.counts[9]!r} {totals.parts[0][9]!r}")
    print(f"{(totals.byName["a"] ?? [:]).count} {local[9]!r} {big[9]!r} {big.count}")
}
"#;
    let expected = "10000 110000 some(10) some(8)\n110000 some(1) some(9) 100000\n";
    check_runs("merge_growth", source, expected, |binary| {
        let mut limited = Command::new("sh");
        limited
            .args(["-c", "ulimit -t 10 && exec \"$0\""])
            .arg(binary);
        limited
    });
}

/// Every closure sees the old value complete. One that is stopped stores
/// nothing, and each object is released once.
#[test]
fn stopped_closures_of_collection_methods_leave_everything_as_it_was() {
    let source = r#"
import sync
import tasks
import time
let made = Atomic(0)
let dropped = Atomic(0)
class Token { let n: Int }
impl Drop for Token { func drop() { _ = dropped.add(1) } }
func token(_ n: Int) -> Token {
    _ = made.add(1)
    return Token(n: n)
}
class Shop {
    var stock: [String: Token] = [:]
    var lists: [String: [Int]] = [:]
}
func pausing(_ calls: Atomic<Int>) {
    if calls.add(1) == 2 { tasks.sleep(time.Duration.seconds(60)) }
}
func stopped(_ body: (Atomic<Int>) -> Int) -> Bool {
    let calls = Atomic(0)
    let result = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in .ok(body(calls)) }
    return result.isErr && calls.read() == 2
}
func run() {
    let shop = Shop()
    for name in ["a", "b", "c"] {
        shop.stock[name] = token(1)
        shop.lists[name] = [1]
    }
    let names = Set.from(["a", "b", "c"])
    let tokens = [token(3), token(1), token(2)]
    print(stopped { calls in
        shop.stock = shop.stock.merging(["a": token(2), "b": token(2), "c": token(2)]) { old, new in
            precondition(shop.stock.count == 3)
            pausing(calls)
            return if old.n > new.n { old } else { token(old.n + new.n) }
        }
        return 1
    })
    print(stopped { calls in
        shop.lists = shop.lists.merging(["a": [2], "b": [2], "c": [2]]) { old, new in
            pausing(calls)
            return old + new
        }
        return 1
    })
    print(stopped { calls in names.filter { _ in
        pausing(calls)
        return true
    }.count })
    print(stopped { calls in tokens.sorted(byKey: { token in
        pausing(calls)
        return token.n
    }).count })
    print(shop.stock.values().allSatisfy { token in token.n == 1 })
    print(shop.lists.values() == [[1], [1], [1]])
    shop.stock = shop.stock.merging(["a": token(5), "z": token(6)]) { old, new in token(old.n + new.n) }
    print(shop.stock.values().map { token in token.n }.sorted().map { n in f"{n}" }.join(" "))
    print(tokens.sorted(byKey: { token in (token.n > 1, 0 - token.n) }).map { token in f"{token.n}" }.join(" "))
}
func main() {
    run()
    print(made.read() - dropped.read())
}
"#;
    let expected = "true\ntrue\ntrue\ntrue\ntrue\ntrue\n1 1 6 6\n1 3 2\n0\n";
    check_both("stopped_closures", source, expected);
}

/// The order of nested values calls `compare(to:)` for the parts, which can
/// be stopped, and compares no part after the first difference.
#[test]
fn an_order_of_parts_stops_at_the_first_difference() {
    let source = r#"
import sync
import tasks
import time
let compared = Atomic(0)
class Grade { let n: Int }
impl Equatable for Grade { func equals(_ other: Grade) -> Bool { self.n == other.n } }
impl Comparable for Grade {
    func compare(to other: Grade) -> Ordering {
        if compared.add(1) == 1_000 { tasks.sleep(time.Duration.seconds(60)) }
        return self.n.compare(to: other.n)
    }
}
func calls(_ body: () -> Bool) {
    let before = compared.read()
    let result = body()
    print(f"{result} {compared.read() - before}")
}
func main() {
    let (low, high) = (Grade(n: 1), Grade(n: 2))
    calls { (low, high) < (high, low) }
    calls { (low, high) > (low, low) }
    calls { [low, low, low] <= [low, low] }
    calls { ("a", low) < ("b", low) }
    let some: Grade? = .some(low)
    let none: Grade? = nil
    calls { none < some }
    calls { some >= .some(low) }
    let rows = (0..<600).stream().map { n in (Grade(n: 0), [Grade(n: 600 - n)]) }.toArray()
    let result = tasks.withTimeout(time.Duration.milliseconds(200)) { () -> Result<Int, Never> in
        .ok(rows.sorted().count)
    }
    print(result.isErr && compared.read() == 1_000)
}
"#;
    let expected = "true 1\ntrue 2\nfalse 2\ntrue 0\ntrue 0\ntrue 1\ntrue\n";
    check_both("nested_order", source, expected);
}

/// A name, a tuple and a written case take the content out of an optional in
/// the same way. The content outlives a change of the field it came from.
#[test]
fn every_binding_condition_takes_its_own_claim() {
    check_both(
        "binding_conditions",
        r#"
import sync

let ended = Atomic(0)

trait Shape { func area() -> Int }
struct Square { let side: Int }
impl Shape for Square { func area() -> Int { self.side * self.side } }

class Token { let n: Int }
impl Drop for Token { func drop() { _ = ended.add(self.n) } }

class Shelf { var one: Token?  var two: (Token, Token)?  var last: Result<Token, String> }

func square(_ side: Int) -> Square? { if side > 0 { .some(Square(side: side)) } else { nil } }
func labeled(_ side: Int) -> (any Shape, Int)? { .some((Square(side: side), side)) }

func main() {
    let shelf = Shelf(
        one: .some(Token(n: 1)), two: .some((Token(n: 2), Token(n: 3))), last: .ok(Token(n: 4)))
    if let a = shelf.one {
        shelf.one = nil
        print(f"one {a.n} {ended.read()}")
    }
    if let (_, b) = shelf.two {
        shelf.two = nil
        print(f"two {b.n} {ended.read()}")
    }
    if case .ok(let c) = shelf.last {
        shelf.last = .err("gone")
        print(f"last {c.n} {ended.read()}")
    }
    if case .ok(_) = shelf.last { print("wrong") } else { print(f"gone {ended.read()}") }
    if let shape: any Shape = square(3) { print(shape.area()) }
    if let (shape, side): (any Shape, Int) = labeled(4) { print(shape.area() + side) }
}
"#,
        // The token beside the bound one ends with the field.
        "one 1 0\ntwo 3 3\nlast 4 6\ngone 10\n9\n20\n",
    );
}

/// The type that a condition writes is known to the call, as in a `let`
/// statement. `any Shape` holds a value of the type that the call decides.
#[test]
fn a_condition_tells_its_type_to_the_call() {
    check_both(
        "typed_conditions",
        r##"
import json
trait Shape { func area() -> Int }
struct Circle { let r: Int }
impl Shape for Circle { func area() -> Int { self.r } }
func firstOf<T>(_ items: [T]) -> T? { items.first }
struct Source { let text: String }
impl Source {
    func next<T: Decode>() -> Result<T?, String> {
        let read: Result<T?, JsonError> = json.decode(self.text)
        return read.mapError { e in f"{e}" }
    }
    func get<T: Decode>() -> T? { 
        let read: Result<T?, String> = self.next()
        return read.unwrapOr(nil)
     }
}
func a(s: Source) -> Result<Int, String> {
    guard let x: Int = s.next()? else { return .ok(-1) }
    return .ok(x)
}
func b(s: Source) -> Int {
    var n = 0
    if let x: Int = s.get() { n = n + x }
    while let x: Int = s.get() {
        n = n + x
        if n > 20 { break }
    }
    if let (l, r): (Int, String) = firstOf([(1, "a")]) { n = n + l + r.count }
    if let nested: Int? = s.get() { n = n + (nested ?? 100) }
    return n
}
func c(shapes: [Circle], one: Circle?) -> Int {
    guard let s: any Shape = one, let t: any Shape = firstOf(shapes), let n: UInt8 = firstOf([7]) else { return 0 }
    return s.area() + t.area() + Int(n)
}
func main() {
    print(f"{a(s: Source(text: "8"))!r} {a(s: Source(text: "null"))!r} {a(s: Source(text: "true"))!r} {b(s: Source(text: "8"))}")
    print(f"{c(shapes: [Circle(r: 2)], one: .some(Circle(r: 3)))}")
}
"##,
        "ok(8) ok(-1) err(\"invalid JSON value: Int\") 34\n12\n",
    );
}
