//! Programs behave the same when a function borrows its arguments.
//!
//! Each program runs in both profiles. Where the interpreter can run it too,
//! it compares `Borrow::Off` and `Borrow::All` and checks that nothing is read
//! after its last release and that nothing leaks.

#![allow(clippy::expect_used)]

use std::fs;
use std::process::{Command, Output};

use finch_mir::{Borrow, LowerOptions, lower_typed_package};
use finch_sema::check_source;

#[allow(clippy::panic)]
pub mod common;

const LEVELS: [Borrow; 2] = [Borrow::Off, Borrow::All];

fn finchc() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
    command
        .current_dir(common::workspace_root())
        .env("NO_COLOR", "1");
    command
}

fn output(command: &mut Command, expected: &str) -> Output {
    let out = common::run_bounded(command, common::PROGRAM_LIMIT);
    assert!(out.status.success(), "{command:?}: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected,
        "{command:?}"
    );
    out
}

/// Build and run a program in both debug and release profiles.
fn native(source: &str, expected: &str) {
    let dir = tempfile::tempdir().expect("temporary folder");
    let (input, binary) = (dir.path().join("sample.finch"), dir.path().join("sample"));
    fs::write(&input, source).expect("write the program");
    for release in [false, true] {
        let mut build = finchc();
        build.arg("build").arg(&input).arg("-o").arg(&binary);
        build.arg("--runtime-lib").arg(common::runtime_lib());
        build.args(release.then_some("--release"));
        let built = common::run_bounded(&mut build, common::PROGRAM_LIMIT);
        assert!(built.status.success(), "{built:?}");
        output(&mut Command::new(&binary), expected);
    }
}

#[derive(Debug, Clone, Copy)]
struct Counts {
    allocations: u64,
    retains: u64,
    drops: u64,
    /// The most objects that existed at the same time.
    peak: u64,
}

/// Run the optimized program in the MIR interpreter at `borrow` and count.
fn interpreted(source: &str, expected: &str, borrow: Borrow) -> Counts {
    let sema = check_source("sample.finch", source);
    assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
    let mode = LowerOptions {
        debug_assertions: false,
        optimize: true,
        borrow,
        test_mode: false,
        holds_changes: false,
    };
    let mir = lower_typed_package(&sema.package, &mode).expect("valid MIR");
    let result = finch_interp::run(mir.as_module(), &finch_interp::Options::default());
    assert_eq!(result.status, Ok(0), "{:?}", result.status);
    assert_eq!(result.stdout, expected);
    Counts {
        allocations: result.stats.allocations,
        retains: result.stats.retains,
        drops: result.stats.drops,
        peak: result.stats.peak_live as u64,
    }
}

/// Copying a collection allocates. A program that changes it in place makes
/// the same number of objects in both cases. It has no text literals: a
/// borrowed one exists once, which would hide a copy.
fn stays_in_place(source: &str, expected: &str) {
    let owned = interpreted(source, expected, Borrow::Off);
    let borrowed = interpreted(source, expected, Borrow::All);
    assert_eq!(owned.allocations, borrowed.allocations, "{source}");
    assert!(borrowed.retains <= owned.retains, "{owned:?} {borrowed:?}");
    native(source, expected);
}

#[test]
fn a_fold_that_appends_changes_its_array_in_place() {
    stays_in_place(
        r#"
import ranges
func main() {
    let none: [Int] = []
    let all = ranges.reduce(0..<2_000, none) { (all: [Int], x: Int) -> [Int] in all.appending(x) }
    print(all.count)
}
"#,
        "2000\n",
    );
}

#[test]
fn a_helper_that_appends_changes_its_array_in_place() {
    let source = |keep: &str| {
        format!(
            r#"
struct Page {{ let title: String; let lines: [Int] }}
func add(_ lines: [Int], _ line: Int) -> [Int] {{ lines.appending(line) }}
func through(_ lines: [Int], _ line: Int) -> [Int] {{ add(lines, line) }}
func size(_ lines: [Int]) -> Int {{ lines.count }}
func named(_ page: Page) -> Int {{ page.title.utf8.count + page.lines.count }}
func main() {{
    var lines: [Int] = []
    var kept: [Int] = []
    var total = 0
    for i in 0..<1_000 {{
        {keep}
        lines = through(lines, i)
        total += size(lines) & 1
    }}
    print(lines.count + kept.count)
    print(total)
    print(named(Page(title: "a", lines: lines)))
}}
"#
        )
    };
    let in_place = source("");
    stays_in_place(&in_place, "1000\n500\n1001\n");
    // The count does see a copy, so the comparison above means something.
    let copies = interpreted(&source("kept = lines"), "1999\n500\n1001\n", Borrow::All);
    let without = interpreted(&in_place, "1000\n500\n1001\n", Borrow::All);
    assert!(copies.allocations > without.allocations + 900);
}

#[test]
fn sorting_and_collection_updates_stay_in_place() {
    stays_in_place(
        r#"
func main() {
    var names: [Int] = []
    for i in 0..<300 { names = names.appending(i * 7919 % 301) }
    let sorted = names.sorted { a, b in a < b }
    print(sorted[0] + sorted[299])
}
"#,
        "300\n",
    );
    stays_in_place(
        r#"
func put(_ all: [Int: String], _ key: Int) -> [Int: String] {
    var all = all
    all[key] = f"{key}"
    return all
}
func mark(_ seen: Set<Int>, _ key: Int) -> Set<Int> { seen.inserting(key) }
func set(_ row: [Int], _ at: Int, _ value: Int) -> [Int] {
    var row = row
    row[at] = value
    return row
}
func main() {
    var names: [Int: String] = [:]
    var seen: Set<Int> = Set<Int>()
    var row = [0, 0, 0, 0]
    for i in 0..<400 {
        names = put(names, i % 50)
        seen = mark(seen, i % 40)
        row = set(row, i % 4, i)
    }
    print(names.count)
    print(seen.count)
    print(row[0] + row[3])
}
"#,
        "50\n40\n795\n",
    );
    stays_in_place(
        r#"
class Row { let n: Int; let tags: [Int?] }
func key(_ row: Row) -> (Bool, [Int?], Float64) { (row.n > 9, row.tags, 0.0 - Float64(row.n)) }
func main() {
    var rows: [Row] = []
    for i in 0..<40 { rows += [Row(n: i, tags: [if i % 3 == 0 { nil } else { .some(i % 3) }])] }
    let sorted = rows.sorted(byKey: key)
    print(sorted[0].n * 100 + sorted[39].n)
    let keys = rows.map { row in key(row) }
    print(keys.min() == .some(key(sorted[0])) && keys.max() == .some(key(sorted[39])))
    print(keys.get(9) == keys.min())
    print(key(sorted[3]) < key(sorted[4]) && !(keys[1] < keys[1]))
    print(#{1, 2, 3, 4}.filter { n in n > 1 }.count)
}
"#,
        "911\ntrue\ntrue\ntrue\n3\n",
    );
}

#[test]
fn an_object_outlives_every_call_that_borrows_it() {
    let source = r#"
let dropped = Atomic(0)
let order = Atomic(0)
class Ticket { let n: Int; let name: String }
impl Drop for Ticket {
    func drop() {
        _ = dropped.add(1)
        _ = order.add(order.read() * 9 + self.n)
    }
}
class Holder { var ticket: Ticket }
class Box { let ticket: Ticket }
func ticket(_ n: Int) -> Ticket { Ticket(n: n, name: f"ticket {n}") }
func size(_ t: Ticket) -> Int { t.name.utf8.count }

func replaces(_ t: Ticket, _ holder: Holder) -> Int {
    holder.ticket = ticket(2)
    return size(t)
}
func replacesBehindALocal(_ holder: Holder) -> Int {
    let old = holder.ticket
    let name = old.name
    holder.ticket = ticket(3)
    return size(old) + name.utf8.count
}
func stores(_ t: Ticket) -> Box { Box(ticket: t) }
func returns(_ t: Ticket, _ u: Ticket) -> Ticket { if size(u) > 100 { return u }; return t }
func fails(_ t: Ticket, _ n: Int) -> Result<Int, String> {
    if n > size(t) { return .err(t.name) }
    return .ok(n)
}
func passesOn(_ n: Int) -> Result<Int, String> {
    let first = fails(ticket(4), 1)?
    let second = fails(ticket(5), n)?
    return .ok(first + second)
}
func two(_ a: Ticket, _ b: Ticket) -> Int {
    let mine = ticket(6)
    return size(a) + size(b) + size(mine)
}
func seen(_ step: String) { print(f"{step}: {dropped.read()} {order.read()}"); _ = order.add(-order.read()) }

func main() {
    let holder = Holder(ticket: ticket(1))
    print(replaces(holder.ticket, holder)); seen("replaced")
    print(replacesBehindALocal(holder)); seen("replaced behind a local")
    let box = stores(ticket(7)); seen("stored")
    print(box.ticket.name)
    print(returns(ticket(8), ticket(9)).name); seen("returned")
    print(passesOn(1).unwrapOr(-1)); seen("passed on")
    print(passesOn(50).unwrapOr(-1)); seen("failed")
    print(two(ticket(7), ticket(8))); seen("order")
    let last = ticket(1)
    print(size(last)); seen("a variable lives to the end of its scope")
}
"#;
    let expected = "8
replaced: 1 1
16
replaced behind a local: 2 2
stored: 2 0
ticket 7
ticket 8
returned: 4 98
2
passed on: 6 45
-1
failed: 8 45
24
order: 11 786
8
a variable lives to the end of its scope: 11 0
";
    for level in LEVELS {
        assert_eq!(interpreted(source, expected, level).drops, 14);
    }
    native(source, expected);
}

#[test]
fn a_waiting_failing_or_cancelled_call_releases_what_it_lent_once() {
    let source = r#"
import tasks
import time
let dropped = Atomic(0)
class Ticket { let n: Int; let name: String }
impl Drop for Ticket { func drop() { _ = dropped.add(1) } }
func ticket(_ n: Int) -> Ticket { Ticket(n: n, name: f"ticket {n}") }
func waits(_ t: Ticket, _ ms: Int) -> Int {
    tasks.sleep(time.Duration.milliseconds(ms))
    return t.name.utf8.count
}
func waitsInside(_ t: Ticket, _ ms: Int) -> Int { waits(t, ms) + waits(ticket(2), ms) + t.n }
func spawns(_ t: Ticket) -> Int {
    par let a = waits(t, 1)
    par let b = waits(t, 2)
    return a + b
}
func late(_ n: Int) -> Result<Int, String> {
    tasks.sleep(time.Duration.milliseconds(1))
    return .err(f"no {n}")
}
func cancels(_ t: Ticket) -> Result<Int, String> {
    par let slow = waits(ticket(9), 60_000) + waits(t, 1)
    par let failed = late(t.n)
    let n = failed?
    return .ok(n + slow)
}
func main() {
    print(waitsInside(ticket(1), 1)); print(dropped.read())
    let shared = ticket(3)
    print(spawns(shared)); print(dropped.read())
    print(cancels(shared).unwrapOr(-1)); print(dropped.read())
    withScope { scope in for _ in 0..<20 { scope.spawn { _ = waitsInside(shared, 1) } } }
    print(dropped.read())
    print(shared.name)
}
"#;
    native(source, "17\n2\n16\n2\n-1\n3\n23\nticket 3\n");
}

#[test]
fn traits_closures_and_keys_still_own_their_arguments() {
    let source = r#"
class Named { let name: String }
trait Reader { func read(_ named: Named, _ more: [String]) -> Int }
struct A { let extra: Int }
struct B { let extra: Int }
impl Reader for A { func read(_ named: Named, _ more: [String]) -> Int { named.name.utf8.count + more.count + self.extra } }
impl Reader for B { func read(_ named: Named, _ more: [String]) -> Int { more.appending(named.name).count - self.extra } }
struct Key: Hashable, Equatable { let name: String; let n: Int }
func direct<T: Reader>(_ reader: T, _ named: Named) -> Int { reader.read(named, ["a"]) }
func length(_ named: Named) -> Int { named.name.utf8.count }
func apply(_ body: (Named) -> Int, _ named: Named) -> Int { body(named) + body(named) }
func main() {
    let named = Named(name: "tree")
    let readers: [any Reader] = [A(extra: 1), B(extra: 2)]
    var total = 0
    for reader in readers { total += reader.read(named, ["x", "y"]) }
    print(total + direct(A(extra: 1), named) + direct(B(extra: 2), named))
    print(apply(length, named) + apply({ n in n.name.utf8.count + 1 }, named))
    var counts: [Key: Int] = [:]
    for i in 0..<20 { counts[Key(name: f"k{i % 3}", n: i % 2)] = i }
    print(counts.count)
}
"#;
    for level in LEVELS {
        interpreted(source, "14\n18\n6\n", level);
    }
    native(source, "14\n18\n6\n");
}

#[test]
fn a_closure_can_replace_the_field_that_it_was_called_through() {
    let source = r#"
let dropped = Atomic(0)
class Ticket { let n: Int }
impl Drop for Ticket { func drop() { _ = dropped.add(1) } }
trait Reader { func read(_ k: Int) -> Int }
class Slow { let ticket: Ticket; let owner: Owner }
struct Quick { let n: Int }
impl Reader for Slow {
    func read(_ k: Int) -> Int {
        self.owner.reader = Quick(n: 1)
        self.owner.look = { (x: Int) in x }
        return self.ticket.n + k
    }
}
impl Reader for Quick { func read(_ k: Int) -> Int { self.n + k } }
class Link { weak var owner: Owner? }
class Owner { var reader: any Reader; var look: (Int) -> Int }
func use(_ owner: Owner) -> Int { owner.look(1) + owner.reader.read(2) }
func main() {
    let owner = Owner(reader: Quick(n: 5), look: { (x: Int) in x })
    let ticket = Ticket(n: 40)
    let link = Link(owner: .some(owner))
    owner.look = { (x: Int) in
        if let owner = link.owner { owner.look = { (y: Int) in y } }
        return ticket.n + x
    }
    owner.reader = Slow(ticket: Ticket(n: 30), owner: owner)
    print(use(owner))
    print(dropped.read())
    print(use(owner))
}
"#;
    for level in LEVELS {
        interpreted(source, "73\n1\n4\n", level);
    }
    native(source, "73\n1\n4\n");
}

#[test]
fn the_runtime_releases_what_it_hands_to_a_closure() {
    let source = r#"
import tasks
import time
let dropped = Atomic(0)
class Ticket { let n: Int }
impl Drop for Ticket { func drop() { _ = dropped.add(1) } }
func hold(_ body: (() -> Int) & Send) -> Int { body() + body() }
func main() {
    let nothing = { () in 1 }
    print(nothing() + hold({ () in 2 }))
    for n in 0..<10 {
        let ticket = Ticket(n: n)
        withScope { scope in
            scope.spawn { _ = ticket.n }
            scope.spawn { }
        }
    }
    print(dropped.read())
    let late = Ticket(n: 1)
    let made: Result<Int, tasks.TimeoutError<Never>> = tasks.withTimeout(time.Duration.seconds(5)) { .ok(late.n) }
    print(made.unwrapOr(-1))
    let missed: Result<Int, tasks.TimeoutError<Never>> = tasks.withTimeout(time.Duration.milliseconds(1)) {
        tasks.sleep(time.Duration.minutes(1))
        return .ok(late.n)
    }
    print(missed.unwrapOr(-1))
    let sums = [3, 1, 2].parMap { n in Ticket(n: n).n + late.n }
    print(sums.sorted { a, b in a < b }.count)
    let sorted = [Ticket(n: 5), Ticket(n: 4)].sorted { a, b in a.n < b.n }
    print(sorted[0].n)
    print(dropped.read())
}
"#;
    native(source, "5\n10\n1\n-1\n3\n4\n13\n");
}

#[test]
fn wiping_a_borrowed_secret_leaves_the_callers_bytes() {
    let source = r#"
import mem
func hidden(_ bytes: [UInt8]) -> mem.SecretBytes { mem.SecretBytes.fromBytes(bytes) }
func length(_ secret: mem.SecretBytes) -> Int { secret.len() }
func main() {
    let key: [UInt8] = [1, 2, 3]
    let secret = hidden(key)
    secret.wipe()
    print(length(secret))
    print(f"{secret.isWiped()} {key!r}")
}
"#;
    native(source, "3\ntrue [1, 2, 3]\n");
}

/// A variable that is replaced keeps its old value until the new one is
/// stored. A name for the old value that is still read keeps it longer.
/// `order` gets one digit for each object, in the order in which they end.
const REPLACED: &str = r#"
let order = Atomic(0)
class Held { let id: Int }
impl Drop for Held { func drop() { _ = order.add(order.read() * 9 + self.id) } }

func ended() -> Int {
    let all = order.read()
    _ = order.add(-all)
    return all
}

func next(_ held: Held) -> Held { Held(id: held.id + 1) }
func first(_ items: [Held]) -> Int { items[0].id * 10 + ended() }

func objects() {
    var a = Held(id: 1)
    a = next(a)
    print(f"object {a.id} {ended()}")
    let old = a
    a = next(a)
    print(f"old object {old.id} {a.id} {ended()}")
    for _ in 0..<3 { a = next(a) }
    print(f"loop {a.id} {ended()}")
}

func arrays() {
    var a = [Held(id: 1), Held(id: 2)]
    a = a.map { held in Held(id: held.id + 2) }
    print(f"array {a[0].id} {ended()}")
    let old = a
    a = a.map { held in Held(id: held.id + 2) }
    print(f"old array {first(old)} {a[0].id} {ended()}")
    for _ in 0..<2 { a = a.map { held in Held(id: held.id + 1) } }
    print(f"loop {a[0].id} {ended()}")
}

// Nobody can see the end of these arrays, so their last use can be a move. The
// compiler refuses its own code if the old one ends before the new one is stored.
func numbers(_ all: [Int]) -> Int {
    var a = all
    a = a.filter { n in n > 1 }
    return a.count
}

func optionals(_ held: Held) {
    var a: Held? = .some(held)
    for _ in 0..<2 { a = a.map { held in next(held) } }
    let old = a
    if let kept = a {
        a = nil
        print(f"optional {kept.id} {ended()}")
    }
    print(f"old optional {old.isSome} {ended()}")
}

func main() {
    objects()
    print(f"objects {ended()}")
    arrays()
    print(f"arrays {ended()}")
    print(f"numbers {numbers([1, 2, 3])}")
    optionals(Held(id: 1))
    print(f"optionals {ended()}")
}
"#;

#[test]
fn a_replaced_variable_keeps_its_old_value_until_the_new_one_is_stored() {
    let expected = "\
object 2 1
old object 2 3 0
loop 6 345
objects 26
array 3 21
old array 30 5 0
loop 7 6576
arrays 4387
numbers 2
optional 3 12
old optional true 0
optionals 3
";
    for level in LEVELS {
        interpreted(REPLACED, expected, level);
    }
    native(REPLACED, expected);
}

/// Each function passes its argument on as the last use, and then looks
/// whether the object has ended. A `drop` method shows that, and so does a
/// weak reference. `scripts/test-drop-order.py` found the last two forms.
const FORWARDED: &str = r#"
let order = Atomic(0)
class Ticket { let id: Int }
impl Drop for Ticket { func drop() { _ = order.add(order.read() * 9 + self.id) } }
func use(_ t: Ticket) -> Int { t.id }
trait Desk { func take(_ t: Ticket) -> Int }
trait Own { func gone() -> Int }
struct A { let n: Int }
struct B { let n: Int }
impl Desk for A { func take(_ t: Ticket) -> Int { let id = use(t); return id * 1000 + order.read() } }
impl Desk for B { func take(_ t: Ticket) -> Int { let id = use(t); return id * 2000 + order.read() } }
class C { let t: Ticket }
class D { let t: Ticket }
func look(_ c: C) -> Int { c.t.id }
func lookD(_ c: D) -> Int { c.t.id }
impl Own for C { func gone() -> Int { let n = look(self); return n * 1000 + order.read() } }
impl Own for D { func gone() -> Int { let n = lookD(self); return n * 2000 + order.read() } }
func generic<T: Desk>(_ d: T) -> Int { d.take(Ticket(id: 6)) }
func genericOwn<T: Own>(_ d: T) -> Int { d.gone() }
func pick(_ n: Int) -> any Desk { if n > 0 { return A(n: 1) } else { return B(n: 1) } }
func own(_ n: Int) -> any Own { if n > 0 { return C(t: Ticket(id: 7)) } else { return D(t: Ticket(id: 8)) } }
func two(_ f: (Ticket, Ticket) -> Int) -> Int { f(Ticket(id: 1), Ticket(id: 2)) }

class Seat { let id: Int }
class Watch { weak var seat: Seat? }
impl Watch {
    func fill(_ id: Int) -> Seat {
        let seat = Seat(id: id)
        self.seat = .some(seat)
        return seat
    }
    func taken() -> Bool { self.seat.isSome }
}
trait Usher { func lead(_ w: Watch, _ s: Seat) -> Bool }
struct Left { let n: Int }
struct Right { let n: Int }
func sit(_ s: Seat) -> Int { s.id }
impl Usher for Left { func lead(_ w: Watch, _ s: Seat) -> Bool { _ = sit(s); return w.taken() } }
impl Usher for Right { func lead(_ w: Watch, _ s: Seat) -> Bool { _ = w.taken(); return s.id > 0 && w.taken() } }
func usher(_ n: Int) -> any Usher { if n > 0 { return Left(n: 1) } else { return Right(n: 1) } }

// The value goes into a temporary of the statement, and ends with it.
class Cell { var ticket: Ticket }
func refill(_ c: Cell) -> Int {
    c.ticket = Ticket(id: 5)
    return order.read()
}

// `last` borrows both. One value in both places still ends with the call.
func last(_ a: Ticket, _ b: Ticket) -> Int { a.id + b.id }
func twice(_ t: Ticket) -> Int {
    let other = Ticket(id: 2)
    let sum = last(t, t)
    return sum * 1000 + order.read() + other.id * 0
}

func main() {
    print(f"known {use(Ticket(id: 1))} {order.read()}")
    let f = { (t: Ticket) -> Int in
        let id = use(t)
        return id * 1000 + order.read()
    }
    print(f"closure {f(Ticket(id: 2))} {order.read()}")
    print(f"trait {pick(1).take(Ticket(id: 3))} {order.read()}")
    print(f"trait {pick(0).take(Ticket(id: 4))} {order.read()}")
    print(f"generic {generic(A(n: 1))} {order.read()}")
    print(f"receiver {own(1).gone()} {order.read()}")
    print(f"receiver {own(0).gone()} {order.read()}")
    print(f"generic receiver {genericOwn(C(t: Ticket(id: 9)))} {order.read()}")
    _ = order.add(-order.read())
    print(f"two {two { a, b in use(a) * 100 + order.read() + use(b) }} {order.read()}")
    let names = [Ticket(id: 1), Ticket(id: 2)].map { t in use(t) * 1000 + order.read() }
    print(f"map {names[0]} {names[1]} {order.read()}")
    _ = order.add(-order.read())
    print(f"field {refill(Cell(ticket: Ticket(id: 1)))} {order.read()}")
    _ = order.add(-order.read())
    print(f"twice {twice(Ticket(id: 1))} {order.read()}")
    let w = Watch(seat: nil)
    let g = { (s: Seat) -> Bool in
        _ = sit(s)
        return w.taken()
    }
    print(f"weak closure {g(w.fill(1))} {w.taken()}")
    print(f"weak trait {usher(1).lead(w, w.fill(2))} {w.taken()}")
    print(f"weak trait {usher(0).lead(w, w.fill(3))} {w.taken()}")
}
"#;

#[test]
fn an_object_that_is_passed_on_ends_where_it_would_without_lending() {
    let expected = "\
known 1 1
closure 2012 12
trait 3123 123
trait 9234 1234
generic 18346 12346
receiver 19346 123467
receiver 139467 1234678
generic receiver 12355789 12346789
two 103 12
map 1012 2012 1221
field 15 15
twice 2001 12
weak closure false false
weak trait false false
weak trait true false
";
    for level in LEVELS {
        interpreted(FORWARDED, expected, level);
    }
    native(FORWARDED, expected);
}

/// A second, small function releases the arguments of a call that a deadline
/// stops at its start. It must leave the lent ones to the caller.
#[test]
fn a_recursion_that_stops_releases_its_arguments_once() {
    let source = include_str!("../../../stress/lent_recursion.finch");
    native(source, "ok lent_recursion 569 331 569 1001 228\n");
}

/// Each function hands a list on and then makes another one.
const HANDED_ON: &str = r#"
class Item { let id: Int }
class List { let items: [Item] }
trait Page { func show(_ size: Int) -> Int }
class Sheet { let items: [Item] }
impl Page for Sheet { func show(_ size: Int) -> Int { let n = sheetSize(self); return n + make(size).items.count } }
class Handler { let run: (List) -> Int }
func make(_ size: Int) -> List {
    var items: [Item] = []
    for id in 0..<size { items = items.appending(Item(id: id)) }
    return List(items: items)
}
func listSize(_ list: List) -> Int { list.items.count }
func sheetSize(_ sheet: Sheet) -> Int { sheet.items.count }
func through(_ list: List) -> Int { listSize(list) }
func plain(_ list: List, _ size: Int) -> Int { let n = through(list); return n + make(size).items.count }
func outer(_ list: List, _ size: Int) -> Int { plain(list, size) }
func renamed(_ list: List, _ size: Int) -> Int { let same = list; let n = listSize(same); return n + make(size).items.count }
func method(_ sheet: Sheet, _ size: Int) -> Int { sheet.show(size) }
func main() {
    let size = "one hundred characters are not necessary".utf8.count
    let handler = Handler(run: { list in let n = through(list); return n + make(size).items.count })
    var total = 0
    total = total + outer(make(size), size)
    total = total + renamed(make(size), size)
    total = total + method(Sheet(items: make(size).items), size)
    total = total + handler.run(make(size))
    print(total)
}
"#;

/// While a function works, or waits, it does not hold what it handed on.
#[test]
fn a_function_does_not_hold_what_it_handed_on_while_it_works() {
    let owned = interpreted(HANDED_ON, "320\n", Borrow::Off);
    let borrowed = interpreted(HANDED_ON, "320\n", Borrow::All);
    assert!(borrowed.peak <= owned.peak, "{owned:?} {borrowed:?}");
    assert!(borrowed.retains <= owned.retains, "{owned:?} {borrowed:?}");
    native(HANDED_ON, "320\n");
}

/// The body of a lock gives up the old value while helpers only read it, and
/// stores objects that its caller lent.
const LOCKED: &str = r#"
import sync
import tasks
let ended = Atomic(0)
class Log { let words: Atomic<Int> = Atomic(0) }
class Token { let id: Int
    let log: Log }
impl Drop for Token { func drop() { _ = self.log.words.add(self.id); _ = ended.add(1) } }
class Job { let name: String
    let id: Int }
class Shelf { var last: [Job] }
func size(_ jobs: [Job]) -> Int { jobs.count }
func through(_ jobs: [Job]) -> Int { size(jobs) }
func more(_ jobs: [Job], _ job: Job) -> [Job] { jobs.appending(job) }
func label(_ job: Job) -> Int { job.name.utf8.count }
func add(_ jobs: Mutex<[Job]>, _ job: Job) -> Int {
    jobs.withLock { v in (v.appending(job), through(v)) }
}
func addTwice(_ jobs: Mutex<[Job]>, _ job: Job) -> Int {
    let first = add(jobs, job)
    jobs.withLock { v in
        let same = v
        let n = through(same)
        return (more(v, job), n)
    }
    return first + label(job)
}
func change(_ jobs: Mutex<[Job]>, _ job: Job) { jobs.update { v in v.replacing(at: size(v) - 1, with: job) } }
func swap(_ a: Mutex<[Job]>, _ b: Mutex<[Job]>, _ job: Job) -> Int {
    sync.withLocks(a, b) { x, y in ((more(y, job), x), size(x) * 10 + size(y)) }
}
func names(_ jobs: [Job]) -> String { jobs.map { job in job.name }.join(",") }
func tokenCount(_ tokens: [Token]) -> Int { tokens.count }
func give(_ tokens: Mutex<[Token]>, _ token: Token) -> Int {
    tokens.withLock { v in (v.replacing(at: 0, with: token), tokenCount(v) + ended.read() * 10) }
}
func edits() {
    let jobs = Mutex([Job(name: "a", id: 0)])
    let other = Mutex([Job(name: "z", id: 9)])
    let job = Job(name: "bb", id: 1)
    let shelf = Shelf(last: [])
    print(f"{addTwice(jobs, job)} {names(jobs.read())}")
    let before = jobs.read()
    change(jobs, Job(name: "c", id: 2))
    jobs.withLock { v in
        shelf.last = v
        return (more(v, job), size(shelf.last))
    }
    print(f"{names(before)} {names(shelf.last)} {names(jobs.read())}")
    print(f"{swap(jobs, other, job)} {names(jobs.read())} {names(other.read())} {label(job)}")
}
func drops() {
    let log = Log()
    let tokens = Mutex([Token(id: 1, log: log), Token(id: 2, log: log)])
    let mine = Token(id: 10, log: log)
    print(f"{give(tokens, mine)} {ended.read()} {log.words.read()}")
    print(f"{give(tokens, Token(id: 100, log: log))} {ended.read()} {mine.id}")
    _ = tokens.update { v in v.removingFirst() }
    print(f"{ended.read()} {log.words.read()} {tokenCount(tokens.read())}")
}
func write(_ jobs: Mutex<[Job]>, _ task: Int) -> Int {
    var wrong = 0
    for i in 0..<200 {
        let job = Job(name: f"{task}/{i}", id: i)
        _ = add(jobs, job)
        if label(job) != f"{task}/{i}".utf8.count { wrong += 1 }
        for old in jobs.read().prefix(3) { if label(old) == 0 { wrong += 1 } }
    }
    return wrong
}
func main() {
    edits()
    drops()
    let jobs: Mutex<[Job]> = Mutex([])
    let wrong = Atomic(0)
    withScope { scope in
        for task in 0..<8 { scope.spawn { _ = wrong.add(write(jobs, task)) } }
    }
    print(f"{wrong.read()} {jobs.read().count}")
}
"#;

#[test]
fn a_lock_stores_what_was_lent_and_releases_the_old_value_once() {
    let expected = "3 a,bb,bb\n\
                    a,bb,bb a,bb,c a,bb,c,bb\n\
                    41 z,bb a,bb,c,bb 2\n\
                    2 1 1\n\
                    12 1 10\n\
                    2 101 1\n\
                    0 1600\n";
    native(LOCKED, expected);
}

/// Functions without a result whose last call returns something: a lent
/// argument itself, a part of it, or a new object that holds it.
const UNUSED: &str = r#"
let order = Atomic(0)
let sum = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = sum.add(order.add(1) * self.id) } }
class Pair { let a: Token
    let b: Token }
class Text { let lines: [String] }
class Hook { let run: (Text) -> Void }
trait Sink { func take(_ text: Text) -> Text }
struct Same { let n: Int }
struct Copied { let n: Int }
impl Sink for Same { func take(_ text: Text) -> Text { text } }
impl Sink for Copied { func take(_ text: Text) -> Text { Text(lines: text.lines.appending("x")) } }
func same(_ token: Token) -> Token { token }
func first(_ pair: Pair) -> Token { pair.a }
func pairOf(_ a: Token, _ b: Token) -> Pair { Pair(a: a, b: b) }
func size(_ token: Token) -> Int { token.id }
func lines(_ text: Text) -> [String] { text.lines }
func itself(_ token: Token) { same(token) }
func part(_ pair: Pair) { first(pair) }
func fresh(_ a: Token, _ b: Token) { pairOf(b, a) }
func branch(_ a: Token, _ b: Token) { if size(a) > size(b) { same(a) } else { same(b) } }
func plain(_ text: Text) { lines(text) }
func through(_ text: Text) { plain(text) }
func sink(_ sink: any Sink, _ text: Text) { sink.take(text) }
func seen(_ name: String) { print(f"{name} {order.read()} {sum.read()}") }
func main() {
    let kept = Token(id: 7)
    itself(kept)
    seen("kept")
    itself(Token(id: 1))
    seen("itself")
    part(Pair(a: Token(id: 10), b: Token(id: 20)))
    seen("part")
    fresh(Token(id: 100), Token(id: 200))
    seen("fresh")
    branch(Token(id: 1_000), Token(id: 2_000))
    branch(Token(id: 4_000), Token(id: 3_000))
    seen("branch")
    let text = Text(lines: ["a".repeating(40), "b"])
    let hook = Hook(run: { (text: Text) -> Void in lines(text) })
    let look: (Token) -> Void = { (token: Token) -> Void in same(token) }
    look(Token(id: 10_000))
    for _ in 0..<3 {
        through(text)
        through(Text(lines: ["c".repeating(40)]))
        hook.run(text)
        hook.run(Text(lines: ["d".repeating(40)]))
        sink(if text.lines.count == 2 { Same(n: 1) } else { Copied(n: 1) }, text)
        sink(Copied(n: 1), Text(lines: ["e".repeating(40)]))
    }
    seen("closure")
    print(f"{text.lines.count} {kept.id}")
}
"#;

#[test]
fn an_unused_last_value_ends_once_and_at_the_same_time() {
    let expected = "kept 0 0\n\
                    itself 1 1\n\
                    part 3 71\n\
                    fresh 5 1471\n\
                    branch 9 79471\n\
                    closure 10 179471\n\
                    2 7\n";
    native(UNUSED, expected);
}

/// The code behind a method or a function used as a value gets an environment.
/// It passes on only what is in it, even if the method keeps its receiver.
const BOUND: &str = r#"
class Shelf { var last: [Box] }
class Box { let name: String
    let shelf: Shelf }
impl Box {
    func keep(_ n: Int) -> Int { self.shelf.last = [self]; return n + self.name.utf8.count }
    func me() -> Box { self }
    func goesOn(_ n: Int) -> Int { let s = size(self); return s + size(Box(name: "x", shelf: self.shelf)) + n }
}
func size(_ box: Box) -> Int { box.name.utf8.count }
func put(_ box: Box) -> Box { box }
func apply(_ f: (Int) -> Int) -> Int { f(1) + f(2) }
func main() {
    let shelf = Shelf(last: [])
    let box = Box(name: "tree".repeating(10), shelf: shelf)
    let f = box.keep
    print(apply(f) + apply(box.goesOn))
    let g = box.me
    let h = put
    print(g().name.utf8.count + h(box).name.utf8.count + shelf.last.count)
    shelf.last = []
}
"#;

#[test]
fn a_method_used_as_a_value_can_keep_its_receiver() {
    native(BOUND, "168\n81\n");
}
