//! `withLock`, `sync.withLocks` and `update` edit a collection in place if
//! nobody else holds it. No task may be able to tell the difference. The
//! forms that must not copy are in `PLACES` in `expression_ownership.rs`.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;

#[allow(dead_code)]
mod common;

fn check_both(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(binary), common::PROGRAM_LIMIT);
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{name} release={release}: {out:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name} release={release}"
        );
    }
}

fn release_mir(source: &str) -> String {
    let directory = tempfile::tempdir().expect("directory");
    let path = directory.path().join("main.finch");
    std::fs::write(&path, source).expect("source");
    let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .arg("dump-mir")
        .arg(&path)
        .arg("--release")
        .output()
        .expect("finchc");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn every_result_of_the_body_is_stored_as_written() {
    let source = r#"import sync
struct State { let id: Int
    let items: [String]
    let more: [Int] }
impl State { func adding(_ s: String) -> State { self.copy(id: self.id + 1, items: self.items.appending(s)) } }
func plus(_ v: [Int]) -> ([Int], Int) { (v.appending(0), v.count) }
func push(_ m: Mutex<[Int]>) { m.update { v in v.appending(6) } }
func main() {
    let m = Mutex([1, 2])
    // The reply holds the old value, so it has to stay as it was.
    let old = m.withLock { v in (v.appending(3), v) }
    let part = m.withLock { v in (v.replacing(at: 0, with: 9), (v, v.count)) }
    print(f"{old!r} {part.0!r} {m.read()!r}")
    let same = m.withLock { v in (v, v) }
    let both = m.withLock { v in (v.appending(4), v.appending(5)) }
    print(f"{same!r} {both!r} {m.read()!r}")
    // A copy that is taken out through a captured variable.
    var kept: [Int] = []
    m.withLock { v in
        kept = v
        return (v.appending(7), ())
    }
    print(f"{kept!r} {m.read()!r}")
    // Each branch stores its own result.
    for limit in [0, 5, 100] {
        let word = m.withLock { v in
            if v.count > limit + 1 { return (v.removingFirst(), "first") }
            guard limit == 100 else { return (v, "same") }
            match v.first {
                case let .some(x) if x < 0 => ([], "none")
                case .some(_) => (v.inserting(-1, at: 0).removingLast(), "moved")
                case .none => (v, "empty")
            }
        }
        print(f"{word} {m.read()!r}")
    }
    print(f"{m.withLock { v in plus(v) }} {m.read()!r}")
    push(m)
    let before = m.update { v in v.appending(8) }
    print(f"{before!r} {m.read()!r}")
    let step = { (v: [Int]) -> ([Int], Int) in (v.removingLast(), 1) }
    print(f"{m.withLock(step)} {m.read()!r}")
    let s = Mutex(State(id: 1, items: ["a"], more: [1]))
    s.withLock { v in (v.adding("b"), ()) }
    let was = s.read()
    let id = s.withLock { v in (v.copy(id: v.id + 1, more: v.more.appending(v.id)), v.id) }
    print(f"{id} {was.items!r} {was.more!r} {s.read().id} {s.read().items!r} {s.read().more!r}")
    let map = Mutex(["k": [1]])
    map.withLock { v in (v.inserting((v["k"] ?? []).appending(2), forKey: "k").inserting([], forKey: "e").removing("e"), ()) }
    let text = Mutex("x")
    text.withLock { v in (v + "yz" + v, ()) }
    text.withLock { v in (f"{v}-{v.count}", ()) }
    let maybe: Mutex<[Int]?> = Mutex(nil)
    for _ in 0..<2 {
        _ = maybe.update { v in
            guard let items = v else { return .some([1]) }
            return .some(items.appending(2))
        }
    }
    print(f"{map.read()!r} {text.read()} {(maybe.read() ?? [])!r}")
}
"#;
    check_both(
        "mutex_results",
        source,
        "[1, 2] [1, 2, 3] [9, 2, 3]\n\
         [9, 2, 3] [9, 2, 3, 5] [9, 2, 3, 4]\n\
         [9, 2, 3, 4] [9, 2, 3, 4, 7]\n\
         first [2, 3, 4, 7]\n\
         same [2, 3, 4, 7]\n\
         moved [-1, 2, 3, 4]\n\
         4 [-1, 2, 3, 4, 0]\n\
         [-1, 2, 3, 4, 0, 6] [-1, 2, 3, 4, 0, 6, 8]\n\
         1 [-1, 2, 3, 4, 0, 6]\n\
         2 [\"a\", \"b\"] [1] 3 [\"a\", \"b\"] [1, 2]\n\
         [\"k\": [1, 2]] xyzx-4 [1, 2]\n",
    );
}

/// The old value of one mutex can become the new value of the other.
#[test]
fn values_move_between_mutexes() {
    let source = r#"import sync
func show(_ a: Mutex<[Int]>, _ b: Mutex<[Int]>) { print(f"{a.read()!r} {b.read()!r}") }
func main() {
    let a = Mutex([1])
    let b = Mutex([2])
    let n = Mutex(5)
    sync.withLocks(a, b) { x, y in ((y, x), ()) }
    show(a, b)
    let old = sync.withLocks(a, b) { x, y in ((x.appending(3), x), y) }
    show(a, b)
    sync.withLocks(b, a) { y, x in ((x.appending(4), y.appending(5)), ()) }
    show(a, b)
    sync.withLocks(a, b) { x, y in ((x, x), y.count) }
    show(a, b)
    sync.withLocks(a, b) { x, y in ((x.appending(6), y.appending(7)), ()) }
    show(a, b)
    sync.withLocks(a, n) { x, k in ((x.appending(k), k + 1), ()) }
    print(f"{old!r} {a.read()!r} {n.read()}")
}
"#;
    check_both(
        "mutex_pairs",
        source,
        "[2] [1]\n[2, 3] [2]\n[2, 5] [2, 3, 4]\n[2, 5] [2, 5]\n\
         [2, 5, 6] [2, 5, 7]\n[1] [2, 5, 6, 5] 6\n",
    );
}

/// The body reads the value and then waits. If it is cancelled there, the
/// mutex keeps the old value and is free again.
#[test]
fn a_cancelled_body_leaves_the_old_value() {
    let source = r#"import sync
import tasks
import time
func slow(_ n: Int) -> Int {
    tasks.sleep(time.Duration.minutes(1))
    return n
}
func main() {
    let m = Mutex([1, 2])
    let k = Mutex([3])
    let stopped = [
        tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
            .ok(m.withLock { v in (v.appending(slow(1)), v.count) })
        }.isErr,
        tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
            .ok(m.withLock { v in
                let next = v.appending(5)
                tasks.sleep(time.Duration.minutes(1))
                return (next.appending(6), next.count)
            })
        }.isErr,
        tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
            _ = m.update { v in v.appending(slow(2)) }
            return .ok(0)
        }.isErr,
        tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
            .ok(sync.withLocks(m, k) { v, w in ((v.appending(4), w.appending(slow(3))), 0) })
        }.isErr,
        // The child has to finish before anything is stored.
        tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
            .ok(m.withLock { v in
                par let late = slow(4)
                if v.isEmpty { return (v, late) }
                return (v.appending(7), 1)
            })
        }.isErr
    ]
    print(f"{stopped!r} {m.read()!r} {k.read()!r}")
    m.withLock { v in (v.appending(9), ()) }
    let sum = m.withLock { v in
        par let one = 1 + v.count
        return (v.appending(one), one)
    }
    print(f"{sum} {m.read()!r}")
}
"#;
    check_both(
        "mutex_cancel",
        source,
        "[true, true, true, true, true] [1, 2] [3]\n4 [1, 2, 9, 4]\n",
    );
}

/// Readers keep whole versions while writers edit. An edit neither
/// copies the elements nor visits them, even if they are objects.
#[test]
fn readers_keep_their_version_while_writers_edit() {
    let source = r#"import sync
import tasks
class Job { let name: String
    let id: Int }
class Shared {
    let jobs: Mutex<[Job]> = Mutex([])
    let names: Mutex<[String: [String]]> = Mutex([:])
}
func write(_ s: Shared, _ task: Int) {
    for i in 0..<150 {
        s.jobs.withLock { v in (v.appending(Job(name: f"{task}/{i}", id: v.count)), ()) }
        s.names.withLock { v in (v.inserting([f"{i}"], forKey: f"{task}/{i}"), ()) }
        if i % 3 == 0 { s.jobs.withLock { v in (v.appending(contentsOf: [Job(name: "x", id: v.count)]), ()) } }
    }
}
func watch(_ s: Shared) -> Int {
    var wrong = 0
    for _ in 0..<30 {
        let jobs = s.jobs.read()
        tasks.yieldNow()
        for (i, job) in jobs.enumerated() { if job.id != i || job.name.isEmpty { wrong += 1 } }
        for (key, value) in s.names.read() { if !key.hasSuffix(value[0]) { wrong += 1 } }
    }
    return wrong
}
func main() {
    let s = Shared()
    let wrong = Atomic(0)
    withScope { scope in
        for task in 0..<8 { scope.spawn { write(s, task) } }
        for _ in 0..<4 { scope.spawn { _ = wrong.add(watch(s)) } }
    }
    print(f"{wrong.read()} {s.jobs.read().count} {s.names.read().count}")
    let lines = Mutex((0..<100_000).stream().map { i in f"line {i}" }.toArray())
    for i in 0..<5_000 { lines.withLock { v in (v.appending(f"more {i}"), ()) } }
    print(f"{lines.read().count} {lines.read().last ?? ""}")
}
"#;
    check_both("mutex_readers", source, "0 1600 1200\n105000 more 4999\n");
}

/// A value that an edit displaces is released after the new value is stored.
/// The old value of a discarded `update` is released after the unlock, where
/// its `drop` method can use the mutex again.
#[test]
fn displaced_values_are_released_in_the_same_place_as_before() {
    let source = r#"import sync
let drops = Atomic(0)
class Token { let id: Int
    let log: Log }
class Log { let count: Mutex<Int> = Mutex(0)
    let words: Atomic<Int> = Atomic(0) }
impl Drop for Token {
    func drop() { _ = self.log.words.add(self.id)
        _ = drops.add(1) }
}
func main() {
    let log = Log()
    let t = { (id: Int) -> Token in Token(id: id, log: log) }
    let m = Mutex([t(1), t(2), t(3)])
    m.withLock { v in (v.removingFirst(), ()) }
    print(f"{drops.read()} {log.words.read()} {m.read().count}")
    let taken = m.withLock { v in (v.removing(at: 0), v.first) }
    print(f"{drops.read()} {taken.map { x in x.id } ?? 0}")
    _ = m.update { v in v.replacing(at: 0, with: t(10)) }
    print(f"{drops.read()} {log.words.read()}")
    m.withLock { v in
        let local = t(100)
        return (v.removingLast().appending(t(local.id + 1)), ())
    }
    print(f"{drops.read()} {log.words.read()} {m.read()[0].id}")
}
"#;
    check_both("mutex_drops", source, "1 1 2\n1 2\n2 4\n4 114 101\n");
}

/// Objects without a `drop` method let an `update` or a branch edit in place.
/// One inside of such an object, an older copy and a weak reference must not
/// notice that.
#[test]
fn edits_beside_objects_keep_older_copies_and_the_time_of_drop() {
    let source = r#"import sync
class Box { let n: Int }
class Loud { let n: Int
    let log: Log }
impl Drop for Loud { func drop() { _ = self.log.seen.add(self.n) } }
class Holder { let loud: Loud }
class Watch { weak var box: Box? }
class Shop { var boxes: [Box]
    var louds: [Holder] }
class Log { let seen: Atomic<Int> = Atomic(0) }
func main() {
    let log = Log()
    let loud = { (n: Int) -> Holder in Holder(loud: Loud(n: n, log: log)) }
    let m = Mutex([loud(1)])
    m.update { v in v.removingFirst() }
    m.update { v in [loud(20)] }
    m.update { v in
        let next = v.removingFirst()
        return if log.seen.read() == 1 { next } else { v }
    }
    print(f"{log.seen.read()} {m.read().count}")
    let shop = Shop(boxes: [Box(n: 1), Box(n: 2)], louds: [loud(300)])
    let watch = Watch(box: .some(shop.boxes[0]))
    let before = shop.boxes
    shop.boxes = if before.count == 2 { shop.boxes.removingFirst() } else { [] }
    print(f"{before.count} {shop.boxes.count} {watch.box.isSome}")
    watch.box = .some(shop.boxes[0])
    shop.boxes = if watch.box.isSome { shop.boxes.removingFirst() } else { shop.boxes }
    print(f"{shop.boxes.count} {before[1].n} {watch.box.isSome}")
    shop.louds = if shop.boxes.isEmpty { shop.louds.removingFirst() } else { shop.louds }
    print(log.seen.read())
    var local = [Box(n: 5), Box(n: 6)]
    let kept = local
    for i in 0..<3 { local = if i < 2 { local.appending(Box(n: i)) } else { local.removingFirst() } }
    print(f"{kept.map { b in b.n }!r} {local.map { b in b.n }!r}")
    let boxes = Mutex([1: Box(n: 1)])
    let snapshot = boxes.read()
    boxes.update { v in v.inserting(Box(n: 7), forKey: 1).inserting(Box(n: 8), forKey: 2) }
    print(f"{snapshot[1]?.n ?? 0} {boxes.read()[1]?.n ?? 0} {boxes.read().count}")
}
"#;
    check_both(
        "edits_beside_objects",
        source,
        "21 0\n2 1 true\n0 2 true\n321\n[5, 6] [6, 0, 1]\n1 7 2\n",
    );
}

/// A handwritten `==` or `hash` runs while the value under the lock is being
/// edited. Nothing it can reach reads that value, and a cancellation from
/// outside waits for it. So the edit neither copies nor loses anything.
#[test]
fn keys_with_their_own_methods_let_an_edit_happen_in_place() {
    let source = r#"import sync
import tasks
let started = Atomic(0)
class Row { let n: Int }
struct Key { let n: Int
    let waits: Bool }
impl Equatable for Key {
    func equals(_ other: Key) -> Bool {
        if self.waits && other.waits { pause() }
        return self.n == other.n
    }
}
impl Hashable for Key { func hash(into hasher: Hasher) { hasher.combine(self.n) } }
func pause() {
    _ = started.add(1)
    for _ in 0..<20 { tasks.yieldNow() }
}
func key(_ n: Int) -> Key { Key(n: n, waits: false) }
struct State { let rows: [Key: Row]
    let seen: Set<Key>
    let edits: Int }
func main() {
    let m = Mutex(State(rows: [:], seen: Set(), edits: 0))
    for i in 0..<100_000 {
        m.withLock { s in
            (s.copy(rows: s.rows.inserting(Row(n: i), forKey: key(i)), seen: s.seen.inserting(key(i))), ())
        }
    }
    let old = m.read()
    for i in 0..<10_000 {
        m.withLock { s in
            if i % 2 == 0 { return (s.copy(rows: s.rows.removing(key(i)), edits: s.edits + 1), ()) }
            return (State(rows: s.rows.inserting(Row(n: -i), forKey: key(i)),
                seen: s.seen.removing(key(i)), edits: s.edits + 1), ())
        }
    }
    let now = m.read()
    print(f"{old.rows.count} {old.seen.count} {now.rows.count} {now.seen.count} {now.edits} {now.rows[key(7)]?.n ?? 0}")
    // The limit ends while `==` waits, in the middle of the edit.
    let slow = Key(n: 1, waits: true)
    let small = Mutex([slow: 1, key(2): 2])
    let stop = tasks.Cancellation()
    withScope { scope in
        scope.spawn {
            let _: Result<Void, CancellationError<Never>> = tasks.withCancellation(stop) {
                small.withLock { s in (s.inserting(10, forKey: slow).removing(key(2)), ()) }
                return .ok(())
            }
        }
        while started.read() == 0 { tasks.yieldNow() }
        stop.cancel()
    }
    let after = small.read()
    print(f"{started.read() > 0} {after[slow] ?? 0} {(after[key(2)] ?? 0) + after.count}")
}
"#;
    check_both(
        "mutex_own_keys",
        source,
        "100000 100000 95000 95000 10000 -7\ntrue 10 1\n",
    );
}

/// The value leaves its stripe for an update, so each one costs the same. With
/// a copy for each record this would take many minutes.
#[test]
fn an_update_of_a_combinable_does_not_copy() {
    let source = r#"import tasks
class Row { let n: Int }
func main() {
    let list: tasks.Combinable<[Row]> = tasks.Combinable.of([])
    let rows: tasks.Combinable<[String: Row]> = tasks.Combinable.of([:])
    for i in 0..<100_000 {
        list.recordAt(0) { v in v.appending(Row(n: i)) }
        rows.recordAt(0) { v in v.inserting(Row(n: i), forKey: f"{i}") }
    }
    print(f"{list.values()[0].count} {rows.values()[0].count}")
}
"#;
    check_both("combinable_in_place", source, "100000 100000\n");
}

/// A closure written at the call is a function that takes its captures, and
/// needs no object. The two others are one that the block returns, and one
/// that has to be empty after it has given its capture away.
#[test]
fn a_body_written_in_place_needs_no_object() {
    let source = r#"class Note { var text: String }
class Desk { let papers: Mutex<[String]> = Mutex([])
    let name: String }
impl Desk {
    // `self` is a capture.
    func add(_ s: String) -> Int { self.papers.withLock { p in (p.appending(f"{self.name}:{s}"), p.count) } }
}
enum Refused: Equatable, Debug { case full }
impl Display for Refused { func description() -> String { "full" } }

func guarded(_ m: Mutex<Int>, _ limit: Int, _ why: String) -> Result<String, Refused> {
    let now = m.withLock { n in
        if n >= limit { return (n, Result<Int, Refused>.err(.full)) }
        return (n + 1, .ok(n + 1))
    }?
    return .ok(f"{why} {now}")
}

func deep(_ permits: Semaphore, _ n: Int) -> Int {
    if n == 0 { return 0 }
    let below = deep(permits, n - 1)
    return permits.withPermit { below + n }
}

func shout(_ note: Note) -> String { note.text + "!" }
func finish(_ note: Note) -> String {
    par let text = shout(move note)
    return text
}

func main() {
    let desk = Desk(name: "ada")
    print(f"{desk.add("one")} {desk.add("two")} {desk.papers.read()!r}")
    // Variables that the block changes, plain and counted.
    let m = Mutex(1)
    var sum = 0
    var words: [String] = []
    for i in 0..<3 {
        m.withLock { n in
            sum += n * i
            words = words.appending(f"w{i}")
            return (n + sum, ())
        }
    }
    print(f"{sum} {words!r} {m.read()}")
    // A closure inside the block takes a capture further.
    let names = ["a", "b"]
    let made = m.withLock { n in (n, { () -> String in f"{names.join("+")}{n}" }) }
    print(made())
    print(f"{names.count}")
    // `par let` ends before the lock is taken.
    par let slow = [1, 2, 3].count
    print(f"{m.update { n in n + slow }} {m.read()}")
    let full = Mutex(4)
    print(f"{guarded(full, 5, "now")!r} {guarded(full, 5, "now")!r}")
    let permits = Semaphore(1)
    print(f"{deep(permits, 5)}")
    let note = Note(text: "gone")
    print(permits.withPermit { finish(move note) })
}
"#;
    check_both(
        "in_place",
        source,
        r#"0 1 ["ada:one", "ada:two"]
5 ["w0", "w1", "w2"] 7
a+b7
2
7 10
ok("now 5") err(Refused.full)
15
gone!
"#,
    );
    let mir = release_mir(source);
    assert_eq!(mir.matches("AllocClosure").count(), 2, "{mir}");
}

/// A body whose results all hold the value as it was returns only its reply.
/// One other result, or another variable of the same name, and it stores.
#[test]
fn a_body_that_only_reads_stores_nothing() {
    let source = r#"import sync

class Name { let text: String }

func look(_ m: Mutex<[Int]>, _ k: Int) -> String {
    m.withLock { v in
        if k < 0 { return (v, "low") }
        for x in v { if x == k { return (v, f"has {x}") } }
        guard k < 100 else { return (v, "high") }
        match v.first {
            case let .some(x) if x > 50 => (v, f"first {x}")
            case .some(_) => { let n = v.count
                (v, f"count {n}") }
            case .none => (v, "empty")
        }
    }
}

func main() {
    let m = Mutex([1, 2, 3])
    for k in [-1, 2, 50, 100] { print(look(m, k)) }
    // The reply can be the value itself, or a part of it.
    let same = m.withLock { v in (v, v) }
    m.withLock { v in (v.appending(4), ()) }
    print(f"{same!r} {m.read()!r}")
    let names = Mutex([Name(text: "a"), Name(text: "b")])
    let first = names.withLock { v in (v, v.first) }
    names.withLock { v in ([], ()) }
    print(f"{first?.text!r} {names.read().count}")
    // Edits of a copy stay out of the lock.
    let sum = m.withLock { v in
        var copy = v
        copy[0] = 90
        return (v, copy)
    }
    print(f"{sum!r} {m.read()!r}")
    // These change something in one of their results.
    let mixed = m.withLock { v in if v.count > 3 { return ([7], "cut") }
        return (v, "kept") }
    let again = m.withLock { v in if v.count > 3 { return ([7], "cut") }
        return (v, "kept") }
    print(f"{mixed} {again} {m.read()!r}")
    let other = [8, 8]
    print(f"{m.withLock { v in (other, v.count) }} {m.read()!r}")
    let shadow = m.withLock { v in
        let v = v.appending(9)
        return (v, v.count)
    }
    print(f"{shadow} {m.read()!r}")
    // Two locks, kept in order and swapped.
    let a = Mutex(1)
    let b = Mutex(2)
    let kept = sync.withLocks(a, b) { x, y in ((x, y), x * 10 + y) }
    let swapped = sync.withLocks(a, b) { x, y in ((y, x), x * 10 + y) }
    print(f"{kept} {swapped} {a.read()} {b.read()}")
    // No reply, and a return that belongs to another closure.
    var seen = 0
    m.withLock { v in
        let twice = { (n: Int) -> (Int, Int) in return (n, n * 2) }
        seen = twice(v.count).1
        return (v, ())
    }
    print(f"{seen} {m.withLock { v in (v, { (n: Int) -> Int in n + v.count }) }(1)}")
    let nested = a.withLock { x in (x, b.withLock { y in (y + 1, y) } + x) }
    print(f"{nested} {a.read()} {b.read()}")
}
"#;
    check_both(
        "only_reads",
        source,
        r#"low
has 2
count 3
high
[1, 2, 3] [1, 2, 3, 4]
some("a") 0
[90, 2, 3, 4] [1, 2, 3, 4]
cut kept [7]
1 [8, 8]
3 [8, 8, 9]
12 12 2 1
6 4
3 2 2
"#,
    );
    let stores = |body: &str| {
        let mir = release_mir(&format!(
            "func work(_ m: Mutex<[Int]>) -> Int {{ m.withLock {{ v in {body} }} }}\n\
             func main() {{ print(work(Mutex([1]))) }}\n"
        ));
        let work = mir.split("fn work").nth(1).expect("work");
        let work = work.split("\n  }").next().expect("body");
        work.contains("MakeShared")
    };
    for body in [
        "(v, v.count)",
        "{ if v.isEmpty { return (v, 0) }\n return (v, 1) }()",
        "if v.isEmpty { (v, 0) } else { (v, v[0]) }",
    ] {
        let reads = !body.starts_with('{');
        assert_eq!(stores(body), !reads, "{body}");
    }
    assert!(stores("(v.appending(2), 1)"));
    assert!(stores("if v.isEmpty { (v, 0) } else { ([], 1) }"));
}
