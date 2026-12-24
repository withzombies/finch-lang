# Structured Concurrency (`tasks`)

[API reference](../api/index.md) · [`tasks`](../api/tasks.md) · [`prelude`](../api/prelude.md)

```finch
import tasks

func main() {
    let request = tasks.Scoped<String>(default: "idle")
    request.withValue("GET /birds") {
        par let child = request.value()
        precondition(child == "GET /birds")
    }
    precondition(request.value() == "idle")
}
```

Finch schedules green threads across an M:N pool of OS threads. Ordinary functions can suspend transparently on I/O, timers, locks, and service calls—there is no `async` or `await` syntax, and no detached background tasks. Every concurrent child belongs to a structured scope and is drained before that scope exits.

> **Guide:** See [Green Threads, `par let`, and Scoped Tasks](../green-threads.md) and [Task isolation and `move`](../isolation-and-sending.md) for guided concurrency walkthroughs.

---

## `par let` — Fixed Parallel Bindings

Use `par let` when a fixed set of independent operations should run concurrently:

```finch
# struct Profile { let id: Int }
# struct Metrics { let count: Int }
# struct Dashboard { let profile: Profile; let metrics: Metrics }
# enum AppError { case offline }
# func fetchProfile(_ id: Int) -> Result<Profile, AppError> { .ok(Profile(id: id)) }
# func fetchMetrics(_ id: Int) -> Result<Metrics, AppError> { .ok(Metrics(count: id)) }
func loadDashboard(_ id: Int) -> Result<Dashboard, AppError> {
    par let profile = fetchProfile(id)?
    par let metrics = fetchMetrics(id)?
    return .ok(Dashboard(profile: profile, metrics: metrics))
}
```

- **With postfix `?`**: If either branch returns `.err(e)`, the runtime immediately requests cancellation of its sibling tasks and wakes the parent, even if the binding is never read. Siblings are drained before returning `.err(e)`.
- **Without `?`**: The `Result<T, E>` stays ordinary data; both tasks run to completion and you inspect each result explicitly.
- **Isolation**: Captures and returned values crossing into or out of a `par let` child must be `Send` (or transferred with `move`).

---

## `Scope` and `withScope`

`Scope` is the task-local handle passed to the closure of [`withScope`](prelude.md#withscope). It cannot conform to `Send` and cannot escape its `withScope` block.

### Methods on `Scope`

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `spawn` | `func spawn(_ work: () -> Void)` | No (spawns) | Starts a dynamic child green thread owned by `scope`. Captures must be `Send`. If no worker has started the child when the parent waits, it [may run on the parent's stack](../green-threads.md#when-a-child-shares-its-parents-stack). |
| `serve` | `func serve<State, E: Send>(_ service: Service<State>, _ makeState: () -> Result<State, E>) -> Result<Void, StartupError<E>>` | No (spawns/parks) | Starts a [`Service<State>`](sync.md#servicestate-structured-actors) owner task inside `scope`, runs `makeState` on the owner task, and waits for startup readiness. |

### Draining Guarantees

A `withScope` body can finish before its children. Finch signals service
owners to shut down and waits for every child to finish cleanup. Only
then can the caller use the body's result.

Cancellation can arrive during that wait. Finch cancels the unfinished
children, waits for their cleanup and discards the body's saved result.
The next statement inside the cancelled operation does not run. The
same rule applies to a function returning with unread `par let` children.

```finch
let hits = Atomic(0)
withScope { scope in
    for _ in 0..<8 {
        scope.spawn {
            let _ = hits.add(1)
        }
    }
}
assert(hits.read() == 8)
```

Here the child cancels its parent's operation. The child may run before
or after the body produces `42`. In both orders the enclosing boundary
reports cancellation and the cleanup has run exactly once.

```finch
import tasks

func main() {
    let stop = tasks.Cancellation()
    let cleaned = Atomic(0)
    let result = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        let answer = withScope { scope in
            scope.spawn {
                scoped { stop.cancel() } onExit: {
                    _ = cleaned.add(1)
                }
            }
            return 42
        }
        precondition(false) // The cancelled operation cannot use answer.
        return .ok(answer)
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    precondition(cleaned.read() == 1)
}
```

### Starting children inside a child

Each batch below owns its own group of items. The batch waits for those
items. The task running `main` waits for both batches, so it can read the
final count immediately after the outer block.

```finch
func processBatch(size: Int, finished: Atomic<Int>) {
    withScope { items in
        for _ in 0..<size {
            items.spawn { _ = finished.add(1) }
        }
    }
}

func main() {
    let finished = Atomic(0)
    withScope { batches in
        for size in [2, 3] {
            batches.spawn { processBatch(size: size, finished: finished) }
        }
    }
    precondition(finished.read() == 5)
}
```

**Reject** the second use of `batches` below. The batch task can share
the counter, but the scope belongs to its parent. Finch points to the
captured name with `E0420`. Open a new scope in that task as shown above.

```finch,compile_fail
func main() {
    withScope { batches in
        batches.spawn {
            batches.spawn { print("finished") }
        }
    }
}
```

---

## `Cancellation` and `CancellationError<E>`

Share one `Cancellation` token across tasks to stop related work together.
Copies refer to the same token. Any holder can call `cancel()`. Repeated
calls are harmless and cancellation is permanent. Create a fresh token
for the next request.

```finch
# import tasks
let stop = tasks.Cancellation() // or Cancellation()
```

### Methods on `Cancellation`

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `cancel` | `func cancel() -> Void` | **Yes** | Latches the token into the cancelled state and wakes waiting boundaries. |
| `isCancelled` | `func isCancelled() -> Bool` | **Yes** | Returns `true` if `cancel()` has been called. |

### `CancellationError<E>`

```finch
pub enum CancellationError<E> {
    case cancelled
    case operation(E)
}
```

Distinguishes cancellation of the boundary (`.cancelled`) from a domain failure returned by the inner operation (`.operation(e)`). Derived `Send` when `E: Send`.

### `tasks.withCancellation`

```finch,ignore
pub func withCancellation<T, E>(
    _ stop: Cancellation,
    _ body: () -> Result<T, E>
) -> Result<T, CancellationError<E>>
```

`withCancellation` runs `body` on the calling task. If `stop` is already
cancelled, it skips the body and returns `.err(.cancelled)`.

Calling `stop.cancel()` requests a stop. A task can still finish the
current calculation. Finch checks for cancellation at waits, at
`tasks.yieldNow()`, when starting a `par let` or `scope.spawn` child
and before a `while` or `for` loop goes back for another iteration.
A function that can call itself, directly or through others, also
checks when it starts.
A blocking native call may have to finish first.
Finch waits for children to finish and for armed `onExit` actions to
run before returning to the caller.

Searches check for cancellation between calls to a predicate or custom
equality function. A search that only compares primitive values can
check a block at a time. Here the predicate returns `false` after
cancelling its own request. The search would normally try the next
element. Finch stops at the first one.

```finch
import tasks

func main() {
    let stop = tasks.Cancellation()
    let calls = Atomic(0)
    let result = tasks.withCancellation(stop) { () -> Result<Int?, Never> in
        let index = [4, 5, 6].firstIndex(where: { value in
            _ = calls.add(1)
            stop.cancel()
            return value == 6
        })
        return .ok(index)
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    precondition(calls.read() == 1)
}
```

If the request wins the race with publishing the body's result, the
caller gets `.err(.cancelled)`. Once published, `.ok(v)` stays `.ok(v)`
and `.err(e)` becomes `.err(.operation(e))`. Cancelling an enclosing
operation still stops the whole operation. For example, if two
[nested calls](../green-threads.md#nested-cancellation-and-timeouts)
use the same token and both are cancelled, only the outer caller
resumes with `.err(.cancelled)`.

```finch
import tasks
import time

func main() {
    let stop = tasks.Cancellation()
    let outcome = withScope { scope in
        _ = scope.spawn {
            tasks.sleep(time.Duration.milliseconds(25))
            stop.cancel()
        }
        return tasks.withCancellation(stop) { () -> Result<Int, String> in
            tasks.sleep(time.Duration.seconds(5))
            return .ok(123)
        }
    }
    assert(stop.isCancelled())
    match outcome {
        case .err(.cancelled) => {}
        case _ => assert(false)
    }
}
```

---

## Timeouts (`tasks.withTimeout` & `TimeoutError<E>`)

### `TimeoutError<E>`

```finch
pub enum TimeoutError<E> {
    case expired
    case operation(E)
}
```

Derived `Send` when `E: Send`. `error.flattened(expired:)` turns it into an `E`,
as [shown below](#taskswithtimeout).

### `tasks.withTimeout`

```finch,ignore
pub func withTimeout<T, E>(
    _ limit: time.Duration,
    _ work: () -> Result<T, E>
) -> Result<T, TimeoutError<E>>
```

`work` runs where you wrote it, on the calling task. It can change a captured
`var` and use an open file or a plain class from the code around it.

```finch
import tasks
import time

class Report { var lines: Int = 0 }

func main() {
    let report = Report()
    var steps = 0
    let result = tasks.withTimeout(time.Duration.seconds(1)) { () -> Result<Int, Never> in
        report.lines += 1
        steps += 1
        return .ok(report.lines)
    }
    precondition(result == .ok(1) && steps == 1)
}
```

#### What you can rely on

- The block runs on the calling task. Its captures, its result and its error
  need not be `Send`. That also holds if the block goes through your own
  function, a trait method or a stored closure first.
- The block runs at most once. A limit of zero or less skips it, so you can
  pass what is left of a budget without checking its sign.
- The block stops at its next wait or loop iteration, or when a function that
  can call itself is called again.
- `onExit` and `Drop` run and all children finish before the call returns.
  Nothing keeps running.
- A block that returns before the deadline keeps its result. You get `.ok(v)`,
  or `.err(.operation(e))` for its own error.
- A result that is ready after the deadline is dropped once, and you get
  `.err(.expired)`.
- Children inherit the deadline. A nested limit can shorten the time and never
  extend it.
- If an outer limit ends first, the code after the inner call does not run.
- A blocking library call does not start after the deadline.

#### What a timeout cannot do

- **Return at an exact time.** Cleanup counts, and a *native call*, such as a
  password hash or reading a large file at once, has to return first. If it can
  take long, give it its own limit or use a [child process](process.md).
- **Undo an effect.** A file written before the deadline stays, although you
  get `.expired`. A remote server may go on with a request that you no longer
  wait for.
- **Report a late error.** After the deadline an error is usually a consequence
  of it, such as a closed socket. Finch cannot tell the two apart, so the error
  is dropped and `.expired` carries no value.

A block that wants its own late error can record it:

```finch
import crypto
import tasks
import time

enum LoadError: Equatable { case unreadable }

func load(_ password: String) -> Result<Int, LoadError> {
    // Hashing a password cannot stop in the middle.
    let slow = crypto.Argon2Params(mCostKib: 65536, tCost: 4, pCost: 1)
    _ = crypto.hashPassword(password, params: slow)
    return .err(.unreadable)
}

func main() {
    var failure: LoadError? = nil
    let result = tasks.withTimeout(time.Duration.milliseconds(20)) {
        load("wren").mapError { e in
            failure = .some(e)
            return e
        }
    }
    precondition(result == .err(.expired) && failure == .some(.unreadable))
}
```

`withTimeout` can suspend, so you cannot use it in `onExit` or `Drop.drop()`.
Its time starts when you call it.

A slow `==` or `hash` delays a time limit. A dictionary, a set, a
`ConcurrentMap` or a worklist cannot stop in the middle of a comparison, so a
timeout or a cancellation waits until the comparison returns. A scope or a time
limit that starts inside of the `==` works as usual. An `==` that waits for the
network should therefore set a limit of its own:

```finch
import tasks
import time

struct Page { let address: String }

// Two addresses can lead to the same page.
impl Equatable for Page {
    func equals(_ other: Page) -> Bool {
        let same = tasks.withTimeout(time.Duration.milliseconds(50)) { () -> Result<Bool, Never> in
            .ok(resolve(self.address) == resolve(other.address))
        }
        return same.unwrapOr(false)
    }
}

impl Hashable for Page {
    func hash(into hasher: Hasher) { hasher.combine(1) }
}

func resolve(_ address: String) -> String {
    tasks.sleep(time.Duration.milliseconds(5))
    return address.lowercased()
}

func main() {
    let pages = Set<Page>().inserting(Page(address: "/a")).inserting(Page(address: "/A"))
    precondition(pages.count == 1)
}
```

Handle the three outcomes with a `match`:

```finch,no_run
import tasks
import time

# enum ConfigError { case missing }
# func fetchRemoteConfig() -> Result<String, ConfigError> { .ok("ok") }
# func useConfig(_ cfg: String) { let _ = cfg }
# func handleError(_ err: ConfigError) { let _ = err }
let result = tasks.withTimeout(time.Duration.milliseconds(500)) {
    fetchRemoteConfig()
}
match result {
    case let .ok(cfg) => useConfig(cfg)
    case .err(.expired) => print("timed out")
    case let .err(.operation(err)) => handleError(err)
}
```

Often a timeout is just one more case of your own error. `flattened` says which
one, and leaves the operation's own error as it is:

```finch
import tasks
import time

enum FetchError: Equatable {
    case tooSlow
    case offline
}

func fetch(_ ms: Int) -> Result<Int, FetchError> {
    if ms < 0 { return .err(.offline) }
    tasks.sleep(time.Duration.milliseconds(ms))
    return .ok(ms)
}

func bounded(_ ms: Int) -> Result<Int, FetchError> {
    tasks.withTimeout(time.Duration.milliseconds(250)) { fetch(ms) }
        .mapError { e in e.flattened(expired: .tooSlow) }
}

func main() {
    precondition(bounded(0) == .ok(0))
    precondition(bounded(5000) == .err(.tooSlow))
    precondition(bounded(-1) == .err(.offline))
}
```

If the block fails with a different type, map that error inside the block first.

Each timeout gives the task a deadline on a monotonic clock. Its children,
including stream workers, inherit the deadline at launch. A nested timeout
can shorten the budget. It cannot extend the outer deadline. After 350 ms of
a 500 ms request, a database call with its own two-second timeout has at most
150 ms left. Retries spend the same budget.

`tasks.remainingTime()` returns `nil` outside a deadline, zero after
expiry, or the remaining duration rounded up to the next millisecond.
Finch checks the budget after evaluating the arguments to a blocking
standard library operation. If computing the text passed to `fs.write`
uses up the last millisecond, the write never starts.
In the `==` or `hash` of a key it returns `nil` unless a deadline started there.

```finch
import tasks
import time

func main() {
    assert(tasks.remainingTime() == nil)
    let result = tasks.withTimeout(time.Duration.seconds(10)) { () -> Result<time.Duration, String> in
        par let child = tasks.remainingTime()
        return .ok(child ?? time.Duration.zero)
    }
    let remaining = result.unwrapOr(time.Duration.zero)
    assert(!remaining.isZero() && remaining.asSeconds() <= 10)
    assert(tasks.remainingTime() == nil)
}
```

## Task-scoped values

Create a `tasks.Scoped<T>` key with a default. `withValue` binds one value
for the dynamic extent of a call. Each child inherits the binding at launch,
even if it runs on another worker. Nested calls restore the previous value
on return, error or cancellation. Two keys with the same default are distinct.

```finch
import tasks

func main() {
    let traceID = tasks.Scoped<String>(default: "outside")
    traceID.withValue("request-7") {
        par let child = traceID.value()
        traceID.withValue("nested") {
            assert(traceID.value() == "nested")
        }
        assert(child == "request-7")
        assert(traceID.value() == "request-7")
    }
    assert(traceID.value() == "outside")
}
```

The binding is immutable. A shareable value can still have synchronized
internal state. See [logging and tracing](observability.md) for a logger
that reads the current attributes at each call.

**Reject** a task-local file. Children could otherwise read the same
mutable handle concurrently. The compiler reports that `File` does not
satisfy the required `Send` bound.

```finch,compile_fail
import io
import tasks

func main() {
    guard let file = io.File.open("input").ok() else { return }
    let key = tasks.Scoped<File>(default: file)
}
```

---

## Shared Worker Pools (`tasks.Pool` & `tasks.withPool`)

`tasks.Pool` represents a shared concurrency quota across nested `par let` bindings, `Array.parMap`/`parMapOrdered`/`parReduce`, and `streams` pipeline stages (`worklist`, `parMap`, `parMapOrdered`, `parReduce`).

- **`Send`**: `Pool` is `Send` and cheap to share across green threads.
- **Downstream-first priority**: When multiple stages compete for slots in the same pool, downstream stages are prioritized so completed items drain before new upstream items are fetched.
- **When the pool is full**, a worker that already holds a slot runs nested `par let` work inline on that slot. A caller without a slot waits for one. Entering `withPool` alone does not claim a slot.
- **Cancelling a wait** skips the initializer. Finch releases its captures, runs the caller's cleanup and returns any slot granted during cancellation. Other requests using the same pool can continue.
- **Local captures in `withPool`**: The outer `body` closure of `tasks.withPool` executes synchronously on the calling task and does not escape, so it may freely capture non-`Send` local variables (while parallel tasks spawned inside it still enforce `Send`).

Suppose a parent starts three `par let` socket reads in a fresh pool
and then writes to the peer. With two slots, the first two readers can
wait for data while the parent waits for a slot to launch the third.
The parent never reaches the write. Give the three readers a dedicated
pool of at least three slots, or start the writer independently.

For a [recursive divide-and-conquer call](../green-threads.md#recursive-calls-and-task-count),
open the pool once outside the recursion. Creating a new pool in
each branch gives each one a separate quota.

| Item | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `Pool(limit:)` | `pub func Pool(limit: Int) -> Pool` | **Yes** | Creates a pool handle capped at `limit` concurrent workers (`limit <= 0` means unbounded). The `limit:` label is required. |
| `pool.limit()` | `pub func limit() -> Int` | **Yes** | Returns the configured concurrency limit of `pool`. |
| `tasks.withPool(limit:)` | `pub func withPool<R>(limit: Int, _ body: () -> R) -> R` | No (spawns) | Creates a temporary pool with `limit` and runs `body` scoped to it. |
| `tasks.withPool(_:)` | `pub func withPool<R>(_ pool: Pool, _ body: () -> R) -> R` | No (spawns) | Runs `body` scoped to an existing `Pool` handle so multiple regions share one quota. |

```finch
import tasks

func main() {
    let pool = tasks.Pool(limit: 1)
    assert(pool.limit() == 1)

    let single = tasks.withPool(pool) {
        (1...6).stream()
            .parMap { n in
                par let a = n + 1
                par let b = n * 2
                return a + b
            }
            .parReduce(identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })
    }

    let parallel = tasks.withPool(limit: 4) {
        par let left = 19
        par let right = 23
        return left + right
    }

    assert(single == 69)
    assert(parallel == 42)
}
```

**Reject:** Calling `tasks.withPool` inside `onExit` (or `Drop.drop()`) is rejected at compile time because a pool scope may spawn worker tasks, violating the non-spawning exit-action contract. Likewise, omitting the `limit:` label on `tasks.Pool(4)` is rejected:

```finch,compile_fail
import tasks

func bad() {
    scoped {
        ()
    } onExit: {
        let _ = tasks.withPool(limit: 4) { 1 }
    }
}
```

---

## Racing, Sleeping & Yielding

### `tasks.parRace`

```finch,ignore
pub func parRace<T: Send>(_ first: () -> T, _ second: () -> T) -> T
```

Runs `first` and `second` concurrently as sibling child tasks. As soon as either finishes, requests cancellation of the loser, wakes it promptly if sleeping or suspended, drains it cleanly, and returns the winner's value.

- **`onExit` safety**: **Not allowed** (spawns and parks).

```finch
import tasks
import time

func main() {
    let winner = tasks.parRace(
        {
            tasks.sleep(time.Duration.seconds(5))
            return 999
        },
        {
            tasks.sleep(time.Duration.milliseconds(15))
            return 7
        }
    )
    assert(winner == 7)
}
```

### `tasks.sleep`

```finch,ignore
pub func sleep(_ pause: time.Duration) -> Void
```

Suspends the current green thread for at least `pause` without blocking its OS worker thread. Responds promptly to task cancellation.

- **`onExit` safety**: **Not allowed** (parks).

### `tasks.yieldNow`

```finch,ignore
pub func yieldNow() -> Void
```

Yields the current green thread back to the scheduler run queue so other ready green threads can make progress.

- **`onExit` safety**: **Not allowed** (parks).

---

## Low-Contention Parallel Accumulators (`tasks.Combinable<T>`)

`Combinable<T: Send>` splits a parallel reduction across 32 independently
locked slots called stripes. Each stripe starts with `initial` on its
first write. For a sum, choose zero so that touching more stripes leaves
the answer unchanged. `combine` skips untouched stripes and returns
`initial` if all are empty.

`record` and `recordAt` give the update its stripe for itself. The partial
value changes in place, so adding one element to a list or a dictionary does
not copy the others.

An update that has begun runs to its end, even if its task is cancelled or a
time limit passes. The cancellation acts right after it. A task that still
waits for its stripe has not begun and leaves. So do slow work before
`record` and only add its result in the update:

```finch
import tasks
import time

func fetch(_ id: Int) -> String {
    tasks.sleep(time.Duration.milliseconds(1))
    return f"page {id}"
}

func main() {
    let pages: tasks.Combinable<[Int: String]> = tasks.Combinable.of([:])
    withScope { scope in
        for id in 1...4 {
            scope.spawn {
                let page = fetch(id)
                pages.record { found in found.inserting(page, forKey: id) }
            }
        }
    }
    let count = pages.values().map { part in part.count }.reduce(0) { a, b in a + b }
    assert(count == 4)
}
```

Scopes and time limits inside the update work as usual. Two tasks that update
two accumulators inside each other in opposite orders wait for each other.
Nothing outside can end that, so the program stops with a
[deadlock report](../actors-locks-and-cleanup.md#when-tasks-wait-for-each-other).

Use the partial value passed to the callback. The callback must not use the
same accumulator, and neither may a child task that it starts. Such a call
could wait for its own update, so it stops the program:

```text
a tasks.Combinable was used inside its own update. Use the value that the update receives
```

Finish the writers before reading a final total, since `combine` reads
one stripe at a time.

- **`Send`**: `Send` (requires `T: Send`).
- **Construction**: `tasks.Combinable.of(initial)` or `tasks.makeCombinable(initial)`.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `Combinable.of` | `pub static func of(_ initial: T) -> Combinable<T>` | Creates a 32-slot `Combinable<T>` starting from `initial`. |
| `makeCombinable` | `pub func makeCombinable<T: Send>(_ initial: T) -> Combinable<T>` | Free-function constructor equivalent to `Combinable.of(initial)`. |
| `record` | `pub func record(_ transform: (T) -> T)` | Selects a stripe via a round-robin atomic cursor and updates it with `transform`, which runs to its end. |
| `recordAt` | `pub func recordAt(_ stripe: Int, _ transform: (T) -> T)` | Updates stripe `stripe & 31` directly with zero atomic cursor traffic. `transform` runs to its end. |
| `values` | `pub func values() -> [T]` | Returns a snapshot of all initialized stripe values (unordered). |
| `combine` | `pub func combine(_ merge: (T, T) -> T) -> T` | Folds all initialized stripe values with `merge`, returning `initial` if empty. |
| `reset` | `pub func reset()` | Clears all 32 stripes back to the uninitialized state. |

```finch
import tasks

func main() {
    let totals: tasks.Combinable<Int> = tasks.Combinable.of(0)
    withScope { scope in
        for i in 1...16 {
            let value = i
            scope.spawn {
                totals.record { (acc: Int) in acc + value }
            }
        }
    }
    assert(totals.values().count == 16)
    assert(totals.combine { (a: Int, b: Int) in a + b } == 136)

    totals.reset()
    totals.recordAt(0, { (acc: Int) in acc + 5 })
    assert(totals.combine { (a: Int, b: Int) in a + b } == 5)
}
```

---

## Retries & Fallible Parallel Combinators

The `tasks` module also includes bounded retry policies and fallible parallel collection helpers:

### `RetryPolicy`

```finch
# import time
pub struct RetryPolicy: Equatable, Debug, Encode, Decode {
    pub let maxAttempts: Int
    pub let delay: time.Duration
}
```

Value `struct` (`Send`) describing bounded retry behavior:

| Member | Signature | Description |
| :--- | :--- | :--- |
| `immediate` | `pub static func immediate(attempts: Int) -> RetryPolicy` | Creates a policy that retries at once. |
| `fixed` | `pub static func fixed(attempts: Int, delay: time.Duration) -> RetryPolicy` | Creates a policy with a fixed delay between retries. |
| `isValid` | `pub func isValid() -> Bool` | `true` when `maxAttempts > 0`. |

### Helper Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `retry` | `pub func retry<T, E>(attempts: Int, delay: time.Duration, operation: () -> Result<T, E>) -> Result<T, E>` | Runs `operation` up to `attempts` times, sleeping `delay` between failed attempts; returns the first `.ok` or the final `.err`. |
| `retryWithPolicy` | `pub func retryWithPolicy<T, E>(_ policy: RetryPolicy, operation: () -> Result<T, E>) -> Result<T, E>` | Executes `operation` using `policy.maxAttempts` and `policy.delay`. |
| `parMapFallible` | `pub func parMapFallible<T: Send, U: Send, E: Send>(_ items: [T], limit: Int, transform: (T) -> Result<U, E>) -> Result<[U], E>` | Waits for every transform. Returns the first error in completion order or the successful values in completion order. |
| `parFilter` | `pub func parFilter<T: Send>(_ items: [T], limit: Int, predicate: (T) -> Bool) -> [T]` | Evaluates `predicate` concurrently across `items` (bounded by `limit`) and returns matches in input order. |

### Cancelling retries

Even with no delay between attempts, `retry` checks for cancellation
before trying again. Here the first attempt cancels the request. The
caller sees the cancellation and the other two attempts never start.

```finch
import tasks
import time

func main() {
    let stop = tasks.Cancellation()
    let calls = Atomic(0)
    let result = tasks.withCancellation(stop) { () -> Result<Int, Int> in
        tasks.retry(attempts: 3, delay: time.Duration.zero) { () -> Result<Int, Int> in
            let attempt = calls.add(1)
            stop.cancel()
            return .err(attempt)
        }
    }
    precondition(result == .err(.cancelled))
    precondition(calls.read() == 1)
}
```

### Deciding how much work to finish after an error

`tasks.parMapFallible` first calls [`Array.parMap`](collections.md) to
collect every result. An `.err` is a value at this point, so every input
gets a turn. The helper then checks those results in completion order.
If several transforms fail, the reported error can vary across runs.

Use a [stream](streams.md) when you want to stop pulling values as soon
as you see a failure. In the example below the negative input is second.
The array runs four checks. The sequential stream runs just two.

```finch
import tasks
import streams

func checked(_ n: Int) -> Result<Int, String> {
    if n < 0 { return .err("negative") }
    return .ok(n * 2)
}

func main() {
    let items = [1, -1, 3, 4]
    let attempts = Atomic(0)
    let eager = tasks.parMapFallible(items, limit: 2, transform: { n in
        _ = attempts.add(1)
        return checked(n)
    })
    precondition(eager.isErr && attempts.read() == 4)

    var reads = 0
    let lazy = items.stream().map { n in
        reads += 1
        return checked(n)
    }
    let stopped = streams.collectFallibleStream(lazy)
    precondition(stopped.isErr && reads == 2)

    let parallel = items.stream().parMap(limit: 2, maxInFlight: 2) { n in checked(n) }
    precondition(streams.collectFallibleStream(parallel).isErr)
}
```

The last example keeps at most two transformations in flight. When
`collectFallibleStream` receives an error, it stops reading, cancels
the upstream workers and waits for them to finish. Another worker may
already have processed a later item. Choose sequential `map` when even
starting that later work would be a problem.
