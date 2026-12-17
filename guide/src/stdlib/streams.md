# Streams & Pull Iteration (`streams`)

```finch
import streams
```

Finch models iteration and streaming uniformly around **pull-based `Iterable` / `Cursor`** traversal. There are no public manual channels in the standard library: pipelines compose lazily by default, add explicit buffering only where requested, avoid head-of-line blocking across independent sources, and drain producer tasks deterministically when a consumer exits early.

> **Guide:** See [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](../actors-locks-and-cleanup.md) for stream pipeline examples.

---

## The Pull Model (`Iterable.cursor(in:)`)

Every built-in collection (`[T]`, `[K: V]`, `Set<T>`, `String`, `Range<T>`, `ClosedRange<T>`, `Utf8View`, `ScalarView`) and every `Stream<T>` conforms to [`Iterable`](prelude.md#iterable-and-cursor):

- **`for item in source`** creates an implicit traversal `Scope`, calls `source.cursor(in: scope)`, pulls items with `cursor.next()`, and **cancels and drains** all producer tasks on normal exit, `break`, `return`, `?`, or cancellation.
- **Manual traversal** uses `withScope { scope in let c = source.cursor(in: scope) ... }` so the compiler guarantees the cursor and its producers never outlive `scope`.
- Cursors are task-local `class` instances and never `Send`.

---

## `Stream<T>`

`Stream<T>` is a lazy `Iterable` handle yielding `T`.

- **`Send`**: `Stream<T>` is `Send` when `T: Send`.
- **Lazy by default**: Pure combinators (`map`, `filter`, `streams.chain`, `streams.zip`) do not spawn tasks; work runs on demand when the consumer pulls.
- **Explicit concurrency & buffering**: `buffer(capacity:)`, `latest()`, `parMap(limit:)`, `parEach(limit:)`, and `streams.merge` start scoped producer/worker tasks inside the traversal scope and are **not allowed** inside `onExit` or `Drop.drop()`.

### Methods on `Stream<T>`

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `map` | `func map<U>(_ transform: (T) -> U) -> Stream<U>` | Yes | Lazily transforms each pulled item on the consumer's task. |
| `filter` | `func filter(_ predicate: (T) -> Bool) -> Stream<T>` | Yes | Lazily yields only items where `predicate` returns `true`. |
| `buffer` | `func buffer(capacity: Int) -> Stream<T>` | No (spawns) | Decouples producer and consumer with a bounded queue of `capacity` items; the producer parks when full (bounded backpressure). |
| `latest` | `func latest() -> Stream<T>` | No (spawns) | Keeps only the single most recent snapshot; a fast producer overwrites unread older values instead of blocking. |
| `parMap` | `func parMap<U: Send>(limit: Int = 0, _ transform: (T) -> U) -> Stream<U>` | No (spawns) | Applies `transform` concurrently (bounded by `limit` when `> 0`), yielding results in **completion order** to avoid head-of-line blocking. |
| `parEach` | `func parEach(limit: Int = 0, _ body: (T) -> Void)` | No (spawns) | Consumes the entire stream concurrently across up to `limit` workers, draining all workers before returning. |
| `toArray` | `func toArray() -> [T]` | Yes | Drains the stream into an `[T]` array. |

> **Collection bridges**: `Array<T>` also exposes `.buffer(capacity:)` and `.latest()` directly to enter a `Stream<T>` pipeline without an intermediate wrapper.

---

## Module Functions (`streams`)

### `streams.chain`

```finch
pub func chain<A: Iterable, B: Iterable>(_ first: A, _ second: B) -> Stream<A.Iter.Item>
    where A.Iter.Item == B.Iter.Item
```

Pulls all items from `first`, then pulls all items from `second`. Runs strictly sequentially on the consumer's task (no child tasks spawned).

### `streams.zip`

```finch
pub func zip<A: Iterable, B: Iterable>(_ first: A, _ second: B) -> Stream<(A.Iter.Item, B.Iter.Item)>
```

Pulls one item from `first` and one from `second` per step, yielding `(a, b)` pairs and stopping as soon as either source finishes.

### `streams.merge` (2-Way & Collection Fan-In)

```finch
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

Breaking out of a `for` loop (or returning early via `?`) cancels every upstream producer started in the loop's traversal scope and waits for all producers to finish before execution continues after the loop:

```finch
import streams

func firstMatch(_ a: [Int], _ b: [Int]) -> Int? {
    for value in streams.merge(a, b) {
        if value > 100 {
            return value
        }
    }
    return nil
}
```

---

## Pure-Finch Stream Reducers (`stdlib/streams/streams.finch`)

`stdlib/streams/streams.finch` provides eager and bounded stream consumers built directly over `Stream<T>`:

| Function | Signature | Description |
| :--- | :--- | :--- |
| `takeStream` | `pub func takeStream<T>(_ source: Stream<T>, count: Int) -> [T]` | Collects at most `count` items from `source`, then exits early and drains upstream producers. |
| `dropStream` | `pub func dropStream<T>(_ source: Stream<T>, count: Int) -> [T]` | Skips the first `count` items and collects the rest. |
| `foldStream` | `pub func foldStream<T, Acc>(_ source: Stream<T>, initial: Acc, combine: (Acc, T) -> Acc) -> Acc` | Reduces all items in `source` into a single accumulator. |
| `countStream` | `pub func countStream<T>(_ source: Stream<T>) -> Int` | Counts total items yielded by `source`. |
| `anyStream` | `pub func anyStream<T>(_ source: Stream<T>, where predicate: (T) -> Bool) -> Bool` | Short-circuits `true` on the first item satisfying `predicate` (draining producers). |
| `allStream` | `pub func allStream<T>(_ source: Stream<T>, where predicate: (T) -> Bool) -> Bool` | Short-circuits `false` on the first item failing `predicate`. |
| `collectFallibleStream` | `pub func collectFallibleStream<T, E>(_ source: Stream<Result<T, E>>) -> Result<[T], E>` | Collects `.ok` items and returns immediately on the first `.err` (draining producers). |
