//! End-to-end native execution tests for the TBB-inspired pool, stream, worklist,
//! parallel array, `parRace`, `Cancellation`, `Listener.connections()`, `Result.ok/err`,
//! `Hasher`, and generic `impl<T>` `static func` lowering.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::process::Command;
use std::time::{Duration, Instant};

pub mod common;
use common::{PROGRAM_LIMIT, build_finch_profile, run_bounded};

fn run_finch(name: &str, src: &str) -> (Vec<String>, Duration) {
    let (_dir, binary) = build_finch_profile(name, src, false);
    let t0 = Instant::now();
    let out = run_bounded(&mut Command::new(binary), PROGRAM_LIMIT);
    let elapsed = t0.elapsed();
    assert!(
        out.status.success(),
        "{name} exited with {:?} after {elapsed:?}:\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    (lines, elapsed)
}

#[test]
fn stopping_an_open_ended_pipeline_drains_even_in_a_one_slot_pool() {
    let src = r#"import streams
import tasks

func checkPrefix() {
    let numbers = (0..<Int.max).stream().filter { value in value % 2 == 0 }
    let ordered = numbers.parMapOrdered(limit: Int.max, maxInFlight: 3) { n in n + 1 }
    precondition(streams.takeStream(ordered, count: 4) == [1, 3, 5, 7])
    let chain = streams.worklist(seeds: [0], limit: Int.max, maxInFlight: 2) { n, feeder in
        let _ = feeder.push(n + 1)
        return n
    }
    let next = chain.parMapOrdered(limit: Int.max, maxInFlight: 3) { n in n + 1 }
    let prefix = streams.takeStream(next, count: 12)
    precondition(prefix.count == 12)
    precondition(prefix.reduce(0) { sum, value in sum + value } == 78)
}

func main() {
    for _ in 0..<20 {
        tasks.withPool(limit: 1) { checkPrefix() }
    }
    print("bounded prefixes drained")
}
"#;
    let (lines, _) = run_finch("bounded_prefix", src);
    assert_eq!(lines, ["bounded prefixes drained"]);
}

/// Zero is no time to wait. Leaving the argument out is no limit.
#[test]
fn a_batch_flushed_after_zero_holds_no_item_back() {
    let src = r#"
import tasks
import time

func slowly() -> Stream<Int> {
    (0..<4).stream().map { n in
        tasks.sleep(time.Duration.milliseconds(40))
        return n
    }
}

func main() {
    print(slowly().batched(size: 100, flushAfter: time.Duration.zero()).toArray().count)
    print(slowly().batched(size: 100).toArray().count)
}
"#;
    let (lines, _) = run_finch("flushed_at_once", src);
    assert_eq!(lines, ["4", "1"]);
}

#[test]
fn a_batch_size_is_a_ceiling_even_for_elements_that_can_hold_cycles() {
    let src = r#"
import time

class Link {
    let number: Int
    let tail: Link? = nil
}

func main() {
    let first = Link(number: 1)
    let values = [first, Link(number: 2, tail: .some(first))]
    let untimed = values.stream().batched(size: Int.max).toArray()
    let timed = values.stream().batched(size: Int.max, flushAfter: time.Duration.seconds(10)).toArray()
    for batches in [untimed, timed] {
        precondition(batches.count == 1)
        precondition(batches[0].count == 2)
        precondition(batches[0][1].tail?.number == .some(1))
    }
    print("bounded batches")
}
"#;
    let (lines, _) = run_finch("bounded_batches", src);
    assert_eq!(lines, ["bounded batches"]);
}

#[test]
fn pool_limit_1_and_4_three_stage_worklist_and_nested_par_let() {
    let src = r#"
import streams
import tasks

func runStage(_ limit: Int) -> Int {
    let pool = tasks.Pool(limit: limit)
    assert(pool.limit() == limit)
    return tasks.withPool(pool) {
        let wl = streams.worklist(seeds: [1, 1], dedupBy: { x in x }) { item, feeder in
            let left = item * 2
            let right = item * 2 + 1
            if left <= 31 {
                _ = feeder.push(left)
            }
            if right <= 31 {
                _ = feeder.push(right)
            }
            _ = feeder.push(item)
            par let a = item + 1
            par let b = item * 2
            return a + b
        }
        let s2 = wl.parMap { x in x * 10 }
        let s3 = s2.parMap(limit: 4, maxInFlight: 8) { x in x + 1 }
        var total = 0
        for v in s3 {
            total += v
        }
        return total
    }
}

func main() {
    let r1 = runStage(1)
    let r4 = runStage(4)
    print(r1)
    print(r1 == r4)
    // Also exercise tasks.withPool(limit:) shorthand.
    let r2 = tasks.withPool(limit: 2) {
        par let x = 19
        par let y = 23
        return x + y
    }
    print(r2)
}
"#;
    // sum_{i=1..=31} ((3i + 1)*10 + 1) = sum(30i + 11) = 30*(31*32/2) + 31*11 = 14880 + 341 = 15221
    let (lines, _) = run_finch("pool_worklist", src);
    assert_eq!(lines, vec!["15221", "true", "42"]);
}

#[test]
fn par_map_ordered_vs_unordered_and_early_break() {
    let src = r#"
import streams
import tasks
import time

func main() {
    let items = [0, 1, 2, 3, 4, 5, 6, 7]
    let ordered = items.stream().parMapOrdered(limit: 8) { x in
        tasks.sleep(time.Duration.milliseconds((7 - x) * 15))
        return x * 10
    }.toArray()
    print(ordered.map { x in f"{x}" }.join(","))

    let arrOrdered = items.parMapOrdered(limit: 8) { x in
        tasks.sleep(time.Duration.milliseconds((7 - x) * 10))
        return x + 1
    }
    print(arrOrdered.map { x in f"{x}" }.join(","))

    // Unordered completion order: item 7 finishes first (0ms) vs item 0 (140ms).
    let unordered = items.stream().parMap(limit: 8) { x in
        tasks.sleep(time.Duration.milliseconds((7 - x) * 20))
        return x
    }.toArray()
    var sum = 0
    for v in unordered {
        sum += v
    }
    print(sum)
    print(unordered[0] != 0)

    // Early break closes cursor & drains producer promptly.
    var taken = 0
    for x in (0..<100000).stream().buffer(capacity: 4) {
        _ = x
        taken += 1
        if taken == 3 {
            break
        }
    }
    print(taken)
}
"#;
    let (lines, _) = run_finch("par_map_order", src);
    assert_eq!(
        lines,
        vec![
            "0,10,20,30,40,50,60,70",
            "1,2,3,4,5,6,7,8",
            "28",
            "true",
            "3"
        ]
    );
}

#[test]
fn batched_latest_merge_fairness_and_par_reduce() {
    let src = r#"
import streams
import tasks
import time

func main() {
    // Batched by size.
    let batches = (0..<7).stream().batched(size: 3).toArray()
    print(batches.count)
    print(batches[0].count)
    print(batches[2].count)

    // Batched with `flushAfter:` flushes partial chunks before size is reached.
    let slowBatchSrc = (0..<4).stream().map { x in
        tasks.sleep(time.Duration.milliseconds(35))
        return x
    }
    let timedBatches = slowBatchSrc.batched(size: 100, flushAfter: time.Duration.milliseconds(45)).toArray()
    print(timedBatches.count >= 2)

    // Fair merge: fast stream finishes before slow stream.
    let slow = [1000, 1001].stream().map { x in
        tasks.sleep(time.Duration.milliseconds(120))
        return x
    }
    let fast = [1, 2, 3, 4, 5].stream()
    var fastFirst = true
    var seenFast = 0
    for v in streams.merge(slow, fast) {
        if v < 100 {
            seenFast += 1
        } else if seenFast < 5 {
            fastFirst = false
        }
    }
    print(fastFirst)

    // Array & Stream parReduce.
    let nums = (1...100).stream().toArray()
    let s1 = nums.parReduce(
        limit: 4,
        identity: { 0 },
        fold: { a, b in a + b },
        merge: { a, b in a + b }
    )
    let s2 = (1...100).stream().parReduce(
        identity: { 0 },
        fold: { a, b in a + b },
        merge: { a, b in a + b }
    )
    print(s1)
    print(s2)

    // Set.stream() + parEach.
    let s = Set.from([10, 20, 30])
    let acc = Atomic(0)
    s.stream().parEach(limit: 2) { x in
        _ = acc.add(x)
    }
    print(acc.read())
}
"#;
    let (lines, _) = run_finch("batched_merge_reduce", src);
    assert_eq!(
        lines,
        vec!["3", "3", "1", "true", "true", "5050", "5050", "60"]
    );
}

#[test]
fn par_race_cancellation_listener_connections_result_ok_err_and_hasher() {
    let src = r#"
import io
import streams
import sync
import tasks
import time

struct Pair: Hashable, Equatable {
    let a: Int
    let b: String
}

func main() {
    // 1. parRace cancels slow branch and returns winner immediately.
    let loserCancelled = Atomic(0)
    let winner = tasks.parRace(
        {
            var i = 0
            while i < 100 {
                tasks.sleep(time.Duration.milliseconds(50))
                i += 1
            }
            return 999
        },
        {
            tasks.sleep(time.Duration.milliseconds(20))
            return 7
        }
    )
    print(winner)

    // 2. tasks.withCancellation wakes a sleeping task mid-flight.
    let token = tasks.Cancellation()
    assert(!token.isCancelled())
    let outcome = withScope { scope in
        _ = scope.spawn {
            tasks.sleep(time.Duration.milliseconds(40))
            token.cancel()
        }
        return tasks.withCancellation(token) { () -> Result<Int, String> in
            tasks.sleep(time.Duration.seconds(5))
            return .ok(123)
        }
    }
    print(token.isCancelled())
    match outcome {
        case .err(.cancelled) => print("cancelled")
        case _ => print("unexpected")
    }

    // 3. Result.ok() and Result.err().
    let okRes: Result<Int, String> = .ok(42)
    let errRes: Result<Int, String> = .err("boom")
    print(okRes.ok().unwrapOr(0))
    print(okRes.err().unwrapOr("none"))
    print(errRes.ok().unwrapOr(-1))
    print(errRes.err().unwrapOr("none"))

    // 4. Hasher + Hashable synthesis + 32-shard distribution.
    let h1 = Hasher()
    h1.combine(1)
    let h2 = Hasher()
    h2.combine(2)
    print(h1.finish() != h2.finish())
    let p1 = Pair(a: 1, b: "alpha")
    let p2 = Pair(a: 1, b: "beta")
    let hp1 = Hasher()
    p1.hash(into: hp1)
    let hp2 = Hasher()
    p2.hash(into: hp2)
    print(hp1.finish() != hp2.finish())
    var seenBuckets: Set<Int> = Set()
    for i in 0..<256 {
        let hi = Hasher()
        hi.combine(i)
        seenBuckets = seenBuckets.inserting(hi.finish() & 31)
    }
    print(seenBuckets.count == 32)

    // 5. Generic impl<T> static func (ConcurrentSet.from, ConcurrentMap.from, Combinable.of).
    let cs: sync.ConcurrentSet<Int> = sync.ConcurrentSet.from([1, 2, 3, 4])
    print(cs.count())
    let cm: sync.ConcurrentMap<String, Int> = sync.ConcurrentMap.from([("a", 10), ("b", 20)])
    print(cm.count())
    let comb: tasks.Combinable<Int> = tasks.Combinable.of(0)
    comb.record { x in x + 5 }
    print(comb.combine { a, b in a + b })

    // 6. Listener.connections() live TCP socket accept.
    match io.Listener.bind("127.0.0.1:0") {
        case let .ok(listener) => {
            let port = listener.localPort()
            let addr = f"127.0.0.1:{port}"
            withScope { scope in
                _ = scope.spawn {
                    tasks.sleep(time.Duration.milliseconds(20))
                    match io.Socket.connect(addr) {
                        case let .ok(sock) => {
                            _ = sock.writeAll("hi")
                            sock.close()
                        }
                        case .err(_) => {}
                    }
                }
                for conn in listener.connections() {
                    conn.close()
                    print("accepted")
                    break
                }
            }
            listener.close()
        }
        case .err(_) => print("bind_err")
    }
    _ = loserCancelled
}
"#;
    let (lines, elapsed) = run_finch("race_cancel_conn_hash", src);
    assert!(
        elapsed < Duration::from_secs(4),
        "parRace/withCancellation did not cancel promptly ({elapsed:?})"
    );
    assert_eq!(
        lines,
        vec![
            "7",
            "true",
            "cancelled",
            "42",
            "none",
            "-1",
            "boom",
            "true",
            "true",
            "true",
            "4",
            "2",
            "5",
            "accepted"
        ]
    );
}

/// Keys whose comparison waits. All of them have the same hash.
#[test]
fn a_worklist_key_can_wait_in_its_comparison() {
    let src = r#"import streams
import tasks
import time

struct SlowKey { let n: Int }

impl Equatable for SlowKey {
    func equals(_ other: SlowKey) -> Bool {
        tasks.sleep(time.Duration.milliseconds(1))
        return self.n == other.n
    }
}

impl Hashable for SlowKey {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func main() {
    let all = streams.worklist(seeds: [0, 1, 2, 3], dedupBy: { (n: Int) in SlowKey(n: n % 30) }, limit: 16) { n, feeder in
        feeder.pushAll([n + 7, n + 11])
        return n % 30
    }.toArray()
    var expected: [Int] = []
    for n in 0..<30 { expected = expected.appending(n) }
    print(all.sorted() == expected)

    // Without the limit this one never ends.
    let cut = tasks.withTimeout(time.Duration.milliseconds(100)) { () -> Result<Int, String> in
        .ok(streams.worklist(seeds: [0], dedupBy: { (n: Int) in SlowKey(n: n) }, limit: 8) { n, feeder in
            feeder.pushAll([n + 1, n + 2])
            return n
        }.toArray().count)
    }
    print(cut == .err(.expired))
}
"#;
    let (lines, _) = run_finch("slow_worklist_key", src);
    assert_eq!(lines, ["true", "true"]);
}

/// The comparison of a key cannot be interrupted. The time limit used to stop
/// the whole program there with an illegal instruction.
#[test]
fn a_time_limit_during_a_key_comparison_ends_the_block() {
    let src = r#"import tasks
import time

struct SlowKey { let n: Int }

impl Equatable for SlowKey {
    func equals(_ other: SlowKey) -> Bool {
        tasks.sleep(time.Duration.milliseconds(1))
        return self.n == other.n
    }
}

impl Hashable for SlowKey {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func main() {
    let cut = tasks.withTimeout(time.Duration.milliseconds(40)) { () -> Result<Int, String> in
        var seen: Set<SlowKey> = Set()
        for n in 0..<1000 { seen = seen.inserting(SlowKey(n: n)) }
        return .ok(seen.count)
    }
    print(cut == .err(.expired))
}
"#;
    let (lines, _) = run_finch("slow_set_key", src);
    assert_eq!(lines, ["true"]);
}

/// The slow items lie next to each other, in one or two chunks. Each waits for
/// seven others that run at the same time, so all eight workers have to help.
#[test]
fn idle_workers_of_an_array_call_take_over_slow_neighbors() {
    let src = r#"import process
import tasks
import time

class Seen {
    let now: Atomic<Int> = Atomic(0)
    let most: Mutex<Int> = Mutex(0)
}

func work(_ item: Int, _ slow: Range<Int>, _ seen: Seen) -> Int {
    if !slow.contains(item) { return item }
    let running = seen.now.add(1)
    seen.most.withLock { most in (most.max(running), ()) }
    let end = tasks.withTimeout(time.Duration.seconds(1)) { () -> Result<Void, Never> in
        while seen.most.read() < 8 { tasks.yieldNow() }
        return .ok(())
    }
    _ = seen.now.add(-1)
    return if end.isOk { item } else { -1 }
}

func main() {
    let items = (0..<2_000).stream().toArray()
    for slow in [0..<40, 700..<740, 1_960..<2_000] {
        let a = Seen()
        precondition(items.parMapOrdered(limit: 8) { i in work(i, slow, a) } == items)
        let b = Seen()
        precondition(items.parMap(limit: 8) { i in work(i, slow, b) }.sorted() == items)
        let c = Seen()
        let sum = Atomic(0)
        items.parEach(limit: 8) { i in _ = sum.add(work(i, slow, c)) }
        let d = Seen()
        let total = items.parReduce(
            limit: 8, identity: { 0 }, fold: { s, i in s + work(i, slow, d) }, merge: { x, y in x + y })
        precondition(sum.read() == 1_999_000 && total == 1_999_000)
        print(f"{a.most.read()} {b.most.read()} {c.most.read()} {d.most.read()}")
    }
    // A time limit ends the call, and no item starts after it has returned.
    let begun = Atomic(0)
    let cut = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<[Int], Never> in
        .ok(items.parMap(limit: 8) { i in
            _ = begun.add(1)
            if i >= 1_900 { tasks.sleep(time.Duration.minutes(1)) }
            return i
        })
    }
    let before = begun.read()
    tasks.sleep(time.Duration.milliseconds(5))
    print(f"{cut.isErr} {begun.read() == before}")
}
"#;
    let (lines, _) = run_finch("array_takeover", src);
    assert_eq!(lines, ["8 8 8 8", "8 8 8 8", "8 8 8 8", "true true"]);
}
