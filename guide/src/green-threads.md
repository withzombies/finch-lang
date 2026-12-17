# Green Threads, `par let`, and Scoped Tasks

Finch schedules lightweight green threads across a pool of OS threads (M:N scheduling). Every ordinary function can wait on I/O, timers, locks, or service calls without `async` or `await`.

## No function coloring

Suppose `loadProfile(id)` starts out as an in-memory map lookup and later becomes a database query over TCP. In Finch, neither the signature nor any caller changes:

```finch
# struct Profile { let id: Int }
# enum StoreError { case notFound }
# func lookupProfile(_ id: Int) -> Result<Profile, StoreError> { .ok(Profile(id: id)) }
func loadProfile(_ id: Int) -> Result<Profile, StoreError> {
    // May read memory, disk, or a remote TCP service.
    // While waiting on I/O, the OS worker thread runs other green threads.
    return lookupProfile(id)
}
```

When a green thread waits on a socket, timer, mutex, or child task, it parks cooperatively and lets other ready green threads run on the same worker thread.

## Structured parallelism with `par let`

When two calls do not depend on each other, prefix their `let` bindings with `par` to run them concurrently as child tasks of the current scope:

```finch
# struct Trip { let city: String }
# enum CostError { case unavailable }
# func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(320) }
# func hotel(_ trip: Trip) -> Result<Int, CostError> { .ok(180) }
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

How `par let` behaves:

1. **Immediate launch:** Both `flight(trip)` and `hotel(trip)` start running concurrently right away.
2. **Await on first read:** Reading `air` or `room` waits for that child task to produce its value.
3. **Structured lifetime:** Every `par let` child is guaranteed to finish before `quote(for:)` returns. There are no orphaned background tasks.

### Failure propagation and immediate sibling cancellation

Look closely at the `?` on `par let air = flight(trip)?` and `par let room = hotel(trip)?`:

- **With `?`:** If `hotel(trip)` returns `.err(...)` while `flight(trip)` is still waiting on the network, Finch **immediately** requests cancellation of `flight(trip)` and wakes the parent — even though `air + room` mentions `air` first. Both children run their cleanup (`scoped` / `onExit` / `Drop`) and drain before `quote(for:)` returns the error.
- **Without `?`:** The `Result` stays ordinary data so you can inspect both outcomes yourself:

```finch
# struct Trip { let city: String }
# enum CostError { case unavailable }
# func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(320) }
# func hotel(_ trip: Trip) -> Result<Int, CostError> { .ok(180) }
func tryBoth(_ trip: Trip) -> (Result<Int, CostError>, Result<Int, CostError>) {
    par let airResult = flight(trip)
    par let roomResult = hotel(trip)
    return (airResult, roomResult)
}
```

## Dynamic child tasks with `withScope`

Use `par let` when you know the number of concurrent calls at compile time. When the number of tasks is dynamic (such as iterating over a slice of jobs or accepting incoming network connections), use `withScope` and `scope.spawn`:

```finch
# struct Job { let id: Int }
# func runJob(_ job: Job) { let _ = job }
func fanOut(_ jobs: [Job]) -> Int {
    let completed = Atomic(0)

    withScope { scope in
        for job in jobs {
            scope.spawn {
                runJob(job)
                _ = completed.add(1)
            }
        }
    }

    // Guaranteed: every spawned child has finished here.
    return completed.read()
}
```

`withScope` is in the Finch prelude. All children spawned on `scope` must complete before `withScope` returns, and `scope` itself cannot escape its block — so you can never accidentally leak a detached goroutine or dangling task.

## Cancellation boundaries with `tasks.Cancellation`

Import `tasks` when you want explicit cancellation tokens, timeouts, races, or sleep/yield helpers:

```finch
import tasks
```

Create a cancellation handle with `tasks.Cancellation()` and attach work to it with `tasks.withCancellation`:

```finch
import tasks

enum FetchError: Equatable, Debug {
    case cancelled
    case offline
}

# func fetchRemoteRecord(_ id: Int) -> Result<String, FetchError> { .ok("record-\(id)") }
func fetchWithStop(_ id: Int, stop: Cancellation) -> Result<String, CancellationError<FetchError>> {
    tasks.withCancellation(stop) {
        fetchRemoteRecord(id)
    }
}
```

`Cancellation` handles are copyable references to the same cancellation state: calling `stop.cancel()` cancels every active `withCancellation(stop)` boundary attached to it (and any alias of `stop`), and `stop.isCancelled()` lets cooperative loops check whether cancellation has been requested.

Notice how `CancellationError<E>` keeps boundary cancellation distinct from domain errors:

- `.cancelled` — the `Cancellation` handle cancelled the boundary.
- `.operation(E)` — the operation itself returned `.err(e)` (even if `E` has its own `.cancelled` case, it arrives cleanly wrapped as `.operation(.cancelled)`).

## Deadlines with `tasks.withTimeout`

Bound any operation by wall-clock time using `tasks.withTimeout(milliseconds:)`:

```finch
import tasks

# enum FetchError { case offline }
# func fetchRemoteRecord(_ id: Int) -> Result<String, FetchError> { .ok("record-\(id)") }
func fetchBounded(_ id: Int) -> Result<String, TimeoutError<FetchError>> {
    tasks.withTimeout(milliseconds: 250) {
        fetchRemoteRecord(id)
    }
}
```

`TimeoutError<E>` mirrors `CancellationError<E>`:

- `.expired` — the timeout elapsed and the inner task was cancelled and drained.
- `.operation(E)` — the operation returned its own domain error before the deadline.

When wrapping an infallible operation, return `.ok(value)` inside the block and use `TimeoutError<Never>` (or `CancellationError<Never>`), so exhaustive `match` only needs `.ok` and `.expired` (or `.cancelled`).

## Racing tasks with `tasks.parRace`

When you want the first result from two competing computations (for example, querying a primary and a replica) and want the slower one cancelled automatically, use `tasks.parRace`:

```finch
import tasks

# func queryMirrorA() -> Int { 10 }
# func queryMirrorB() -> Int { 20 }
func fastestMirror() -> Int {
    tasks.parRace(
        { queryMirrorA() },
        { queryMirrorB() }
    )
}
```

As soon as either closure returns, the sibling is cancelled and drained before `parRace` returns the winning value.

For testing or polite cooperative loops, `tasks.sleep(milliseconds: 50)` parks the current green thread without blocking its OS worker thread, and `tasks.yieldNow()` yields to other ready green threads.

## Bounded parallel mapping with `parMap`

To process a collection concurrently while capping maximum concurrency (so you don't overwhelm a database or remote API), use `Array.parMap(limit:)`:

```finch
# func computeExpensiveHash(_ item: String) -> Int { item.count }
func hashAll(_ payloads: [String]) -> [Int] {
    payloads.parMap(limit: 8) { item in
        computeExpensiveHash(item)
    }
}
```

`parMap(limit:)` runs at most `limit` worker green threads at a time and delivers results as they complete (completion order — remember [explicit ordering](strings-and-collections.md#make-ordering-explicit); sort or attach an index if you need input order).

For the full `tasks` and `Duration` APIs (including retry/backoff helpers, deadlines, and cancellation tokens), see [Structured Concurrency (`tasks`)](stdlib/tasks.md) and [Time & Duration](stdlib/time.md).

What types are allowed to cross into a `par let`, `scope.spawn`, or `parMap` task? That is the job of Finch's static isolation rules — covered next in [Task Isolation and `sending` Transfers](isolation-and-sending.md).
