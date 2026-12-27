# Streams & Pull Iteration (`streams`)

[API reference](../api/index.md) · [`streams`](../api/streams.md) · [`prelude`](../api/prelude.md)

```finch
import streams

func main() {
    let squares = [1, 2, 3, 4].stream().map { n in n * n }
    precondition(streams.takeStream(squares, count: 2) == [1, 4])
}
```

Finch models iteration and streaming uniformly around **pull-based `Iterable` / `Cursor`** traversal. There are no public manual channels in the standard library: pipelines compose lazily by default, add explicit buffering only where requested, avoid head-of-line blocking across independent sources, and drain producer tasks deterministically when a consumer exits early.

> **Guide:** See [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](../actors-locks-and-cleanup.md) for stream pipeline examples.

---

[Ranges and lazy views](ranges.md) covers sequential operations such as
`take`, `drop`, `stepBy`, `chunked` and `windows` on streams and sequences.

## The Pull Model (`Iterable.cursor(in:)`)

A `for` loop can read any [`Iterable`](prelude.md#iterable-and-cursor).
Pass a collection to start at the beginning, or pass a cursor to resume.
Arrays, sets, dictionaries, strings, UTF-8 views, scalar views, ranges,
queues, stacks and ring buffers are all `Sequence` types. Their `iter()`
methods open independent cursors. An array cursor keeps its original
snapshot if you later assign a different array to the variable.

```finch
func first<S: Iterable>(_ source: S) -> S.Item? {
    for item in source { return .some(item) }
    return nil
}

func main() {
    let values = [10, 20, 30, 40]
    let it = values.iter()
    let alias = it.iter()
    assert(it.next() == .some(10))
    for n in alias {
        assert(n == 20)
        break
    }
    assert(first(it) == .some(30))
    assert(alias.next() == .some(40))
    assert(it.next().isNone && alias.next().isNone)
    assert(first(values) == .some(10))
}
```

The two cursor names share one position. Neither the loop's `break` nor
the helper's `return` closes or rewinds it. Calling `first(values)` starts
a separate traversal.

To see how the compiler can remove the allocation while preserving
that position, try [the interpreter comparison](../testing-formatting-and-editors.md#checking-execution-with-finch-interpret).

### Manual reads and cleanup

A `Stream<T>` may start workers when opened. `withCursor` opens one
traversal and lends its cursor to the body, which can suspend during a
read. The body may call helpers and run several loops over that cursor.

```finch
func main() {
    let buffered = [10, 20, 30, 40].stream().buffer(capacity: 1)
    let second = buffered.withCursor { it in
        for value in it {
            assert(value == 10)
            break
        }
        return it.next()
    }
    assert(second == .some(20))
}
```

The inner loop leaves the producer running. The enclosing `withCursor`
stops and drains it on exit. A `for` loop that opens the stream itself
has the same responsibility on exhaustion, `break`, `return`, `?` and
cancellation. Code that already owns a scope can use
`source.cursor(in: scope)` explicitly.

```finch,compile_fail
func main() {
    let stream = [1, 2].stream()
    let saved = stream.withCursor { it in it.iter() }
    print(saved.next().unwrapOr(0))
}
```

**Reject** returning a borrowed cursor. The producer belongs to the
traversal and may have stopped by the time the caller reads it. Returning
an independent item is fine. **Reject** `stream.iter()` for the same
reason. Use `for` or `withCursor` to bound the traversal.

The same rule applies inside a generic type. You can keep a value that
you read, even when you wrap it several times. Here the boxes hold
an optional integer, so the caller can open them after the traversal.

```finch
struct Box<T> { let value: T }

func main() {
    let saved = [7].withCursor { it in Box(value: Box(value: it.next())) }
    precondition(saved.value.value == .some(7))
}
```

```finch,compile_fail
struct Box<T> { let value: T }

func main() {
    let saved = [7].withCursor { it in Box(value: Box(value: it)) }
    print(saved.value.value.next().unwrapOr(0))
}
```

**Reject** the outer `Box(...)` expression with `E0444`. Its inner box
would carry `it` past the end of `withCursor`. An error enum containing
only text is safe to keep, even if a helper read from the cursor to
produce that error.

### Closure-backed cursors

`iter.pullFromArray` opens a `PullSource<T>` that implements `Cursor`.
`iter.lazyIterable` creates a `PullIterable<T>` sequence from a factory.
Here the first cursor resumes, and the factory supplies another that
starts over.

```finch
import iter

func main() {
    let source = iter.lazyIterable { iter.pullFromArray(["a", "b"]) }
    let it = source.iter()
    assert(it.next() == .some("a"))
    for word in it { assert(word == "b") }
    assert(it.next().isNone)
    assert(source.iter().next() == .some("a"))
}
```

---

## `Stream<T>`

A `Stream<T>` describes how to produce values of type `T`. It is `Send`
when `T` is `Send`. Each traversal has its own position.

The consumer runs `map`, `filter`, `streams.chain`, `streams.zip` and
`batched(size:)` on demand. You can add these stages in a loop. Finch
keeps the traversal state in memory without adding a native call frame
for each stage. Two streams can share a prefix. Dropping one releases
only the stages and captures that no other owner needs.

An input can still start workers or wait for data. `buffer`, `latest`,
the parallel operations, `streams.worklist` and `streams.merge` use
scoped tasks. `flushAfter:` also gives `batched` a producer
so a deadline can flush a partial batch while the next read waits.
[Their elements must be `Send`](#elements-that-cross-to-another-task).
Keep these operations out of `onExit` and `Drop.drop()`. `toArray()` waits
for its source, so it does not belong there either.

### Creating Streams with `.stream()`

`Array<T>`, `Set<T>`, ranges of integers, and `Stream<T>` itself expose an **exit-safe** `.stream()` method that lazily bridges into a `Stream<T>` without spawning a task or allocating a buffer:

```finch
func main() {
    let fromArray = [1, 2, 3].stream().toArray()
    let fromSet = Set.from([10, 20]).stream().toArray()
    let fromRange = (0..<4).stream().toArray()
    let fromClosed = (1...3).stream().toArray()
    assert(fromArray == [1, 2, 3])
    assert(fromSet.count == 2)
    assert(fromRange == [0, 1, 2, 3])
    assert(fromClosed == [1, 2, 3])
}
```

### Methods on `Stream<T>`

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `stream` | `func stream() -> Stream<T>` | **Yes** | Returns the stream itself as a lazy bridge. |
| `map` | `func map<U>(_ transform: (T) -> U) -> Stream<U>` | Yes | Lazily transforms each pulled item on the consumer's task. |
| `filter` | `func filter(_ predicate: (T) -> Bool) -> Stream<T>` | Yes | Lazily yields only items where `predicate` returns `true`. |
| `buffer` | `func buffer(capacity: Int) -> Stream<T>` | No (spawns) | Decouples producer and consumer with a bounded queue of `capacity` items; the producer parks when full (bounded backpressure). Requires `T: Send`. |
| `latest` | `func latest() -> Stream<T>` | No (spawns) | Keeps only the single most recent snapshot; a fast producer overwrites unread older values instead of blocking. Requires `T: Send`. |
| `parMap` | `func parMap<U: Send>(limit: Int = 0, maxInFlight: Int = 0, _ transform: (T) -> U) -> Stream<U>` | No (spawns) | Applies `transform` concurrently (bounded by `limit`, `maxInFlight`, and any enclosing [`tasks.Pool`](tasks.md#shared-worker-pools-taskspool--taskswithpool)), yielding results in **completion order** to avoid head-of-line blocking. Requires `T: Send`. |
| `parMapOrdered` | `func parMapOrdered<U: Send>(limit: Int = 0, maxInFlight: Int = 0, _ transform: (T) -> U) -> Stream<U>` | No (spawns) | Applies `transform` concurrently and reorders results through a bounded sliding window so items are yielded in **exact input order**. Requires `T: Send`. |
| `tryMap` | `func tryMap<U, Ok, E>(_ transform: (Ok) -> Result<U, E>) -> Stream<Result<U, E>>` *(on `Stream<Result<Ok, E>>`)* | Yes | Lazily transforms `.ok(value)` items with `transform` on the consumer's task; passes `.err(e)` items through unchanged without calling `transform`. |
| `tryParMap` | `func tryParMap<U: Send, Ok: Send, E: Send>(limit: Int = 0, maxInFlight: Int = 0, _ transform: (Ok) -> Result<U, E>) -> Stream<Result<U, E>>` *(on `Stream<Result<Ok, E>>`)* | No (spawns) | Concurrent, completion-ordered fallible map: invokes `transform` only for `.ok(value)` and forwards upstream `.err(e)` unchanged. |
| `tryParMapOrdered` | `func tryParMapOrdered<U: Send, Ok: Send, E: Send>(limit: Int = 0, maxInFlight: Int = 0, _ transform: (Ok) -> Result<U, E>) -> Stream<Result<U, E>>` *(on `Stream<Result<Ok, E>>`)* | No (spawns) | Concurrent, input-ordered fallible map: preserves exact input order across both `.ok` and `.err` items. |
| `parReduce` | `func parReduce<Acc: Send>(limit: Int = 0, identity: () -> Acc, fold: (Acc, T) -> Acc, merge: (Acc, Acc) -> Acc) -> Acc` | No (spawns) | Consumes the stream concurrently across worker partitions initialized with `identity()`, folded with `fold`, and combined via `merge`. Requires `T: Send`. |
| `parEach` | `func parEach(limit: Int = 0, _ body: (T) -> Void)` | No (spawns) | Consumes the entire stream concurrently across up to `limit` workers, draining all workers before returning. Requires `T: Send`. |
| `batched` | `func batched(size: Int) -> Stream<[T]>` | No (parks) | Groups incoming items into arrays of up to `size` on the consumer's task. Flushes any remaining partial batch at end of stream. |
| `batched` | `func batched(size: Int, flushAfter: time.Duration) -> Stream<[T]>` | No (spawns) | Also flushes a non-empty partial batch if `flushAfter` passes before it reaches `size`. Zero never waits for another item. Without this argument there is no time limit. Requires `T: Send`, whatever the time. |
| `toArray` | `func toArray() -> [T]` | No (parks) | Drains the stream into an `[T]` array. It may wait for the source. |

> **Collection bridges**: `Array<T>` also exposes `.buffer(capacity:)` and `.latest()` directly alongside `.stream()`.

### Elements that cross to another task

`buffer`, `latest`, `parMap`, `parMapOrdered`, `tryParMap`,
`tryParMapOrdered`, `parEach`, `parReduce`, `streams.merge`,
`streams.worklist` and `batched` with `flushAfter:` give each element
to another task. You may still hold the same element at that moment, so
its type must be [`Send`](../isolation-and-sending.md#value-sharing-with-send).
The same rule applies to the source and to every earlier closure, because
the new task runs those too.

**Reject:** `Draft` has a mutable field. A worker could change it while
the caller reads it.

```finch,compile_fail
class Draft { var text: String }

func main() {
    let draft = Draft(text: "first")
    let drafts = [draft, draft]
    drafts.parEach { d in d.text = "changed" }
    print(draft.text)
}
```

The compiler reports E0369 at the call and points at `text`. Declare the
field with `let`, keep the shared state in an actor or a `Mutex`, or do
the work in the calling task:

```finch
class Draft { var text: String }

func main() {
    let draft = Draft(text: "first")
    let drafts = [draft, draft]
    drafts.forEach { d in d.text = "changed" }
    for pair in drafts.stream().batched(size: 2) {
        assert(pair.count == 2)
    }
    assert(draft.text == "changed")
}
```

A generic function states the same bound for its callers, as in
`func sendAll<T: Send>(_ items: [T])`.

### Ordered vs. Unordered `parMap`, `parReduce`, and `batched`

A positive `limit` caps the number of concurrent callbacks. Parallel
stages start workers as input arrives and reuse them for later items.
An enclosing pool can lower that ceiling. For a parallel map,
`maxInFlight` also counts finished results that the consumer has yet to
receive, including results waiting for an earlier item in an ordered map.

```finch
import tasks
import time

func main() {
    let items = [0, 1, 2, 3]

    // Exact input order even though item 3 finishes first.
    let ordered = items.stream().parMapOrdered(limit: 4, maxInFlight: 8) { x in
        tasks.sleep(time.Duration.milliseconds((3 - x) * 15))
        return x * 10
    }.toArray()
    assert(ordered == [0, 10, 20, 30])

    // Completion order avoids head-of-line blocking when input order is not needed.
    let unordered = items.stream().parMap(limit: 4) { x in
        tasks.sleep(time.Duration.milliseconds((3 - x) * 15))
        return x
    }.toArray()
    assert(unordered.count == 4 && unordered[0] != 0)

    // Parallel reduction over a closed-range stream.
    let total = (1...10).stream().parReduce(
        limit: 4,
        identity: { 0 },
        fold: { acc, x in acc + x },
        merge: { a, b in a + b }
    )
    assert(total == 55)

    // Size-bounded batching (and optional timeout flushing via flushAfter:).
    let chunks = (0..<7).stream().batched(size: 3, flushAfter: time.Duration.milliseconds(100)).toArray()
    assert(chunks.count == 3 && chunks[0].count == 3 && chunks[2].count == 1)
}
```

### Fallible Pipelines: `.tryMap`, `.tryParMap`, and `.tryParMapOrdered`

When a stream already yields `Result<T, E>`, `.tryMap`, `.tryParMap`, and `.tryParMapOrdered` unwrap `.ok` values before invoking your closure and forward `.err` values straight downstream without boilerplate `let item = res?`:

```finch
func main() {
    let inputs: [Result<Int, String>] = [.ok(2), .err("bad"), .ok(5), .ok(0)]

    // Sequential lazy tryMap: .err passes through untouched.
    let seq = inputs.stream()
        .tryMap { n -> Result<Int, String> in
            if n == 0 {
                return .err("zero")
            }
            return .ok(n * 10)
        }
        .toArray()
    assert(seq == [.ok(20), .err("bad"), .ok(50), .err("zero")])

    // Concurrent input-ordered tryParMapOrdered: preserves order of .ok and .err.
    let ordered = inputs.stream()
        .tryParMapOrdered(limit: 4) { n -> Result<Int, String> in
            return .ok(n + 1)
        }
        .toArray()
    assert(ordered == [.ok(3), .err("bad"), .ok(6), .ok(1)])

    // Concurrent completion-ordered tryParMap: avoids head-of-line blocking.
    let unordered = inputs.stream()
        .tryParMap(limit: 2, maxInFlight: 8) { n -> Result<Int, String> in
            return .ok(n * 2)
        }
        .toArray()
    assert(unordered.count == 4)
}
```

**Reject:** Calling `.tryMap`, `.tryParMap`, or `.tryParMapOrdered` on a non-`Result` stream (such as `Stream<Int>`) is rejected at compile time because the receiver must be `Stream<Result<T, E>>`:

```finch,compile_fail
import streams

func main() {
    let _ = [1, 2, 3].stream().tryMap { x -> Result<Int, String> in .ok(x) }
}
```

---

## Module Functions (`streams`)

### `streams.worklist` and `Feeder<T>`

Use `streams.worklist` when workers dynamically discover more work while processing items (such as graph traversal or web crawling). The stream terminates automatically once the frontier is empty and all in-flight workers finish (or when a worker calls `feeder.close()` and active items drain).

```finch,ignore
pub func worklist<T: Send, U: Send>(
    seeds: [T],
    limit: Int = 0,
    maxInFlight: Int = 0,
    _ worker: (T, Feeder<T>) -> U
) -> Stream<U>

pub func worklist<T: Send, K: Hashable & Send, U: Send>(
    seeds: [T],
    dedupBy: (T) -> K,
    limit: Int = 0,
    maxInFlight: Int = 0,
    _ worker: (T, Feeder<T>) -> U
) -> Stream<U>
```

- **Deduplication (`dedupBy:`)**: When provided, `seeds` and every item pushed through `feeder` are deduplicated by `dedupBy(item)` before scheduling; duplicates are skipped automatically. The `==` and `hash` of the key run without a lock. They can wait, and only the push of that one item waits with them.
- **Pool integration**: Honors `limit:`, `maxInFlight:`, and any enclosing `tasks.withPool(limit:)` quota (with downstream-first priority).
- **`onExit` safety**: **Not allowed** (spawns worker tasks).

#### `Feeder<T>`

Handle passed to each `worklist` worker for enqueueing newly discovered items. `Feeder<T>` is `Send` when `T: Send`.

| Method | Signature | Description |
| :--- | :--- | :--- |
| `push` | `func push(_ item: T) -> Bool` | Enqueues `item` if the worklist is still open (and `item`'s key has not been seen when `dedupBy:` is used); returns `true` if accepted. |
| `pushAll` | `func pushAll(_ items: [T])` | Enqueues every item in `items` in order, skipping duplicates or closed-worklist rejections. |
| `close` | `func close()` | Stops accepting newly pushed items so the worklist finishes after draining queued and active items. |

A push can wait while `dedupBy:` or the comparison of a key runs. So an
[exit action](../actors-locks-and-cleanup.md#static-checks-on-onexit) or a
`drop()` cannot push. It can close the feeder, which never waits.

```finch
import streams

func main() {
    let nodes = streams.worklist(
        seeds: [1, 1],
        dedupBy: { n in n },
        limit: 4,
        maxInFlight: 8
    ) { item, feeder in
        if item < 4 {
            feeder.pushAll([item + 1, item + 2])
        } else {
            let accepted = feeder.push(1)
            assert(!accepted)
        }
        return item
    }.toArray()

    // Unique nodes visited: 1, 2, 3, 4, 5
    assert(nodes.count == 5)
    assert(nodes.sum() == 15)
}
```

**Reject:** `streams.worklist` requires `T: Send` and shareable (`Send`) captures in both `worker` and `dedupBy`, and cannot be called inside `onExit` because it spawns worker tasks:

```finch,compile_fail
import streams

class LocalState { var count: Int }

func bad() {
    let state = LocalState(count: 0)
    let _ = streams.worklist(seeds: [1]) { item, _ in
        item + state.count
    }
}
```

### What `chain`, `zip` and `merge` accept

They accept everything that a `for` loop accepts: collections, strings and
their views, ranges, cursors, streams and your own `Iterable` types. A
cursor keeps its position, so the joined stream continues where the cursor is.
`merge` reads its sources in other tasks. They must be `Send`, and a cursor is not.

```finch
import streams

func main() {
    let letters = "ab".iter()
    _ = letters.next()
    precondition(streams.chain(letters, ["c"]).toArray() == ["b", "c"])
    let pairs = streams.zip("ab", 1...2).map { pair in f"{pair.0}{pair.1}" }
    precondition(pairs.toArray() == ["a1", "b2"])
    precondition(streams.merge("ab", "cd").toArray().count == 4)
}
```

**Reject** a cursor in a function that reads its argument in another task,
even if the function is generic. The error names the argument of the call:

```finch,compile_fail
import streams

func total<S: Iterable>(_ source: S) -> Int where S.Item == Int {
    streams.chain(source, [3]).parMap { n in n * 2 }.toArray().count
}

func main() {
    print(total([1, 2]))
    // E0445: a source that belongs to one task cannot be read on another task
    print(total([1, 2].iter()))
}
```

### `streams.chain`

```finch,ignore
pub func chain<A: Iterable, B: Iterable>(_ first: A, _ second: B) -> Stream<A.Iter.Item>
    where A.Iter.Item == B.Iter.Item
```

Finch opens the second stream only when the first runs out. In this
example the first loop stops before the buffered producer starts.
The second loop opens a fresh traversal and reads both streams.

```finch
import streams

func main() {
    let first = [10, 20].stream()
    let rest = [30, 40].stream().buffer(capacity: 1)
    let all = streams.chain(first, rest)
    for number in all {
        precondition(number == 10)
        break
    }
    precondition(all.toArray() == [10, 20, 30, 40])
}
```

### `streams.zip`

```finch,ignore
pub func zip<A: Iterable, B: Iterable>(_ first: A, _ second: B) -> Stream<(A.Iter.Item, B.Iter.Item)>
```

Finch opens both inputs and reads the left side first for each pair.
If the left side ends, Finch skips the right read. If the right side
ends, Finch releases the unpaired left item. Put the shorter input
first when an extra read would be expensive or have a side effect.

### `streams.merge` (2-Way & Collection Fan-In)

```finch,ignore
pub func merge<A: Iterable & Send, B: Iterable & Send>(_ first: A, _ second: B) -> Stream<A.Iter.Item>
    where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send

pub func merge<S: Iterable & Send>(_ sources: [S]) -> Stream<S.Iter.Item>
    where S.Iter.Item: Send
```

Merges multiple independent sources concurrently:

- **One pending item per source**: Each source runs in a scoped producer task with bounded backpressure (one pending read or item per source).
- **No head-of-line blocking**: Ready items (and ready `.err` results in `Stream<Result<T, E>>`) are delivered immediately on demand. When multiple sources are ready simultaneously, the merger rotates fairly among ready sources.
- **Heterogeneous feeds**: Map distinct sources into a shared enum before merging:

```finch
import streams

enum FeedItem {
    case price(Int)
    case alert(String)
}

func combineFeeds(_ prices: Stream<Int>, _ alerts: Stream<String>) -> [FeedItem] {
    let left = prices.map { p in FeedItem.price(p) }
    let right = alerts.map { a in FeedItem.alert(a) }
    return streams.merge(left, right).toArray()
}
```

---

## Buffering and Backpressure

Choose the buffering policy explicitly based on how a fast producer should treat a slow consumer:

| Stage | Policy | Use Case |
| :--- | :--- | :--- |
| Default pull | Synchronous pull (0 buffer) | Transformations, file/collection traversal, tight backpressure. |
| `.buffer(capacity: n)` | Bounded FIFO queue; producer waits when full | Smoothing bursty producers (network reads, disk batches) without unbounded memory growth. |
| `.latest()` | Single-slot overwrite; newest snapshot wins | Telemetry, UI state, prices, or heartbeats where stale updates should be dropped. |

---

## Early-Exit Producer Draining

One request for a value can visit many inputs. For example, a filter
that rejects every item never enters the caller's `for` body. Finch
checks for cancellation between inputs, including while filling a batch.
The caller can stop the traversal without waiting for a matching item.
The stream retains its predicate, so the example captures a shareable
class that owns the counter and cancellation token.

```finch
import tasks

class Search {
    let visits: Atomic<Int> = Atomic(0)
    let stop: Cancellation = tasks.Cancellation()
}

func main() {
    let search = Search()
    let result = tasks.withCancellation(search.stop) { () -> Result<[Int], Never> in
        let matches = (0..<1_000).stream().filter { value in
            if search.visits.add(1) == 3 { search.stop.cancel() }
            return value < 0
        }
        return .ok(matches.toArray())
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    precondition(search.visits.read() == 3)
}
```

This exact count applies to the sequential filter above. With a buffer
or parallel stage, other workers may already have started more items.
Finch waits for their cleanup before returning from the traversal.

Breaking out of a `for` loop (or returning early via `?`) cancels every upstream producer started in the loop's traversal scope and waits for all producers to finish before execution continues after the loop:

```finch
import streams

func firstMatch(_ a: [Int], _ b: [Int]) -> Int? {
    for value in streams.merge(a, b) {
        if value > 100 {
            return .some(value)
        }
    }
    return nil
}
```

---

## Stream Slicing, Folding & Reducers

The `streams` module also provides eager and bounded stream consumers over `Stream<T>`:

| Function | Signature | Description |
| :--- | :--- | :--- |
| `takeStream` | `pub func takeStream<T>(_ source: Stream<T>, count: Int) -> [T]` | Collects at most `count` items from `source`, then exits early and drains upstream producers. |
| `dropStream` | `pub func dropStream<T>(_ source: Stream<T>, count: Int) -> [T]` | Skips the first `count` items and collects the rest. |
| `foldStream` | `pub func foldStream<T, Acc>(_ source: Stream<T>, initial: Acc, combine: (Acc, T) -> Acc) -> Acc` | Reduces all items in `source` into a single accumulator. |
| `countStream` | `pub func countStream<T>(_ source: Stream<T>) -> Int` | Counts total items yielded by `source`. |
| `anyStream` | `pub func anyStream<T>(_ source: Stream<T>, where predicate: (T) -> Bool) -> Bool` | Short-circuits `true` on the first item satisfying `predicate` (draining producers). |
| `allStream` | `pub func allStream<T>(_ source: Stream<T>, where predicate: (T) -> Bool) -> Bool` | Short-circuits `false` on the first item failing `predicate`. |
| `collectFallibleStream` | `pub func collectFallibleStream<T, E>(_ source: Stream<Result<T, E>>) -> Result<[T], E>` | Collects `.ok` items and returns immediately on the first `.err` (draining producers). |
