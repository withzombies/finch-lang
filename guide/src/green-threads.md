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

A task stays on the worker where it first runs. So Finch looks at how many
tasks each worker has when a new one starts, and how many of them ran in the
last moments. If a worker already has more than its share, it leaves the new
task to a free worker with fewer. A server that starts a task for each
connection therefore uses every core, even if the connections arrive one by one
and thousands of other tasks wait most of the time. You do not have to deal them
out yourself.

An [imported Rust `async fn`](rust-futures.md) works the same way for the
Finch caller. When Rust returns `Pending`, Finch can park just that task.
A synchronous Rust call that waits for a file or a device can tie up
the worker. [Choose where to run it](rust-futures.md#where-should-a-slow-operation-run)
when you write the binding.

If every task is waiting, idle workers sleep until work arrives. A separate
monitor checks running tasks for fairness and detects workers stuck in
native calls. It sleeps too when no task needs either check. For example,
one thousand tasks waiting for the same timer do not need one thousand
threads waking up to check the clock. The I/O thread sleeps until the OS
reports an event or a timer expires. While a process signal listener is
active, it also checks for signals every 50 milliseconds so that the
signal handler only needs to update atomic counters.

## Deep inputs and the call stack

A green thread starts with **64 KiB of usable address space** and one
inaccessible guard page. The operating system supplies physical memory
as the task touches those pages. For example, 5,000 new tasks reserve
about 313 MiB of usable stack space in total. The guard pages, task
records and OS workers are separate.

A call needs space for arguments, saved registers and local variables.
The compiler measures native frames after register allocation. It can
check a short chain of calls together. When a call needs more room,
Finch links a new guarded segment to the current one. All earlier frames
stay at the same addresses, even when a task parks.

```finch
func sum(_ n: Int) -> Int {
    if n == 0 { return 0 }
    return n + sum(n - 1)
}

func main() {
    par let total = sum(100_000)
    precondition(total == 5_000_050_000)
}
```

Each call to `sum` keeps its own `n` until the next call returns. As
calls finish, Finch resumes the callers on their original segments.
A worker can keep two empty 128 KiB segments for reuse. Repeated calls
across a boundary still pay for a stack switch, but can skip allocating
and freeing memory each time. A very large frame gets a segment sized
for that call, which the runtime releases when it empties.

Short-lived tasks can also reuse their starting stacks. After a task
finishes and its worker switches back to the scheduler, the runtime
can keep its empty 64 KiB stack for the next task. It keeps at most two
of these across all workers. Parked tasks keep their own stacks.

These checks cover Finch calls. Native Rust code has its own stack
requirements. For example, Finch runs compression on a separate stack
shared by successive calls on the same OS worker. A thousand tasks can
each compress a short message and wait for a reply without keeping a
thousand copies of the compression library's temporary frames.
Finch also uses that native stack to start processes, pipe monitors
and blocking workers. Once startup finishes, a green task that waits
for a pipe or file can park on its own stack as usual.

Deep recursion still uses memory. A task whose stack passes 1 GiB stops the
program with `stack overflow` and the line of the function that asked for
more. Unchecked native recursion can overflow a stack sooner. For input of
unknown depth, prefer a loop. When a traversal needs to remember unfinished
work, store it on the heap. If all you need is the next link, a single local
suffices.

```finch
class Link {
    let next: Link?
}

func length(_ start: Link?) -> Int {
    var count = 0
    var current = start
    while let link = current {
        count += 1
        current = link.next
    }
    return count
}

func main() {
    var head: Link? = nil
    for _ in 0..<10_000 { head = .some(Link(next: head)) }
    par let size = length(head)
    precondition(size == 10_000)
}
```

Finch also releases a chain like this using a work list. The
[TOML and ASN.1 readers](stdlib/codecs.md) and the
[Redis parser](stdlib/sql-and-redis.md) keep unfinished containers
on the heap. Code you write to visit the resulting tree still needs
to manage its own traversal. When accepting outside data, choose an
input size appropriate for your application's memory budget.

## Choosing a concurrency construct

Finch gives you four composable tiers of structured concurrency, from fixed fan-out to dynamic multi-stage pipelines:

| Construct | Best For | Ordering / Bounding |
| :--- | :--- | :--- |
| `par let` | Fixed, heterogeneous branches (`flight` + `hotel`, `sha256` + `gzip`) | Awaited by binding name; `?` cancels siblings immediately |
| `Array.parMap` / `parMapOrdered` / `parReduce` | Parallel transforms and reductions over an in-memory collection | `parMap` returns completion order; `parMapOrdered` preserves input order; optional `limit:` |
| `Stream` pipelines & `streams.worklist` | Multi-stage streaming (`parMap`, `tryParMap`, `parMapOrdered`, `parReduce`, `batched`) and self-feeding dynamic work (crawlers, graph traversal) | Explicit backpressure (`maxInFlight:`, `buffer(capacity:)`, `latest()`); drains upstream on early exit |
| `tasks.Pool` & `tasks.withPool(limit:)` | One shared worker quota across pipeline stages and nested `par let` | Downstream-first priority and [slot rules for nested calls](stdlib/tasks.md#shared-worker-pools-taskspool--taskswithpool) |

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

1. **Launch at the binding:** Finch submits both calls before reading either answer. A [shared pool](stdlib/tasks.md#shared-worker-pools-taskspool--taskswithpool) can limit when each starts.
2. **Await on first read:** Reading `air` or `room` waits for that child task to produce its value.
3. **Structured lifetime:** Every `par let` child is guaranteed to finish before `quote(for:)` returns. There are no orphaned background tasks.

A closure copies what it captures, and that is a read too. **So a closure that
names a `par let` value waits for it when you create the closure**, not when you
call it:

```finch
import tasks
import time

func answer(_ isDone: Atomic<Int>) -> Int {
    tasks.sleep(time.Duration.milliseconds(20))
    _ = isDone.add(1)
    return 42
}

func main() {
    let isDone = Atomic(0)
    par let value = answer(isDone)
    let show = { value }
    precondition(isDone.read() == 1)
    precondition(show() == 42)
}
```

A block that you pass to a function is a closure as well. If the child waits
for something that the block does, neither goes on. Read such a value outside
of the block.

### Recursive calls and task count

Consider a child that only passes its answer back up the chain.

```finch
func sum(_ n: Int, _ total: Int) -> Int {
    if n == 0 { return total }
    par let rest = sum(n - 1, total + n)
    return rest
}

func main() {
    precondition(sum(1_024, 0) == 524_800)
}
```

There is no work for the parent to do while `rest` runs. The compiler
keeps the first child, including admission to a pool and the join.
That child updates `n` and `total` in a loop, checking for cancellation
on each turn. It computes both new arguments from the old values.
For `par let` this covers a nongeneric free function with scalar
arguments, simple tests and arithmetic.

Writing `return sum(n - 1, total + n)` gives the same loop in the
current task and is simpler here. Ordinary calls qualify more often.
The function can be generic or a method, take any argument type and do
other work before the call. The call can sit inside `else` or `match`.
Taking a `Result` apart and rebuilding it unchanged also counts:

```finch
func countdown(_ n: Int, _ label: String) -> Result<String, String> {
    if n < 0 { return .err("negative") }
    if n == 0 { return .ok(label) }
    let result = countdown(n - 1, label)?
    return .ok(result)
}

func main() {
    guard case .ok("done") = countdown(1_000_000, "done") else {
        precondition(false)
        return
    }
}
```

The call stays a call if the function has cleanup to run, holds a closure
or a value with a `Drop` hook, or changes the answer on the way back.
Functions that call each other also keep their calls.

### When a child shares its parent's stack

Often the parent has work left but can do nothing until the child answers.
Here it adds one:

```finch
func depth(_ n: Int) -> Int {
    if n == 0 { return 0 }
    par let rest = depth(n - 1)
    return rest + 1
}

func main() { precondition(depth(20_000) == 20_000) }
```

Finch runs the child on the parent's stack in three cases:

- The child is the last `par let` before the parent reads an answer.
  Earlier siblings still go to other workers. A read on the right of `&&`,
  `||` or `??` does not count, because the parent may skip it and go on.
- The child's `scope.spawn` is the last thing that `withScope` does. It can
  be inside an `if` or `match`, but not in a loop.
- The parent starts waiting and a child has not begun.

The child keeps its own result, failure and cancellation. Endless recursion
of the first two kinds stops with a stack overflow message and a source line.

Do not rely on this to bound memory. In the third case a free worker can
take the child first and give it a new stack. A function that starts two children at every
level can queue tasks faster than they finish. Finch has no limit on the
number of tasks. If input controls the depth, limit it or use a loop with a
worklist.

`finch lint` warns with `L0028` when every path through a function calls or
starts it again. It cannot see a loop in the data, such as two folders that
contain each other. If tasks are nested 100,000 deep, the running program
prints one warning with the line that starts them, and continues:

```text
finch runtime warning: tasks are nested 100000 deep, probably endless recursion, in a task started at main.finch:6:13
```

Now both answers matter. At depth ten this tree has 1,024 leaves.
Give the whole tree one pool so its branches share the same limit.

```finch
import tasks

func leaves(_ depth: Int) -> Int {
    if depth == 0 { return 1 }
    par let left = leaves(depth - 1)
    par let right = leaves(depth - 1)
    return left + right
}

func main() {
    let count = tasks.withPool(limit: 4) { leaves(10) }
    precondition(count == 1_024)
}
```

When all four slots are busy, a child that already holds a slot can
compute its next branch inline. Each inline call still needs a frame.
The pool bounds concurrency. The number of calls still doubles with
each level, so real divide-and-conquer code should switch to a
sequential algorithm for small pieces.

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

A child can be waiting for its own children when a sibling fails.
Finch forwards cancellation into that nested scope and waits for its
cleanup. If an actor method started the work, the actor keeps its turn
until the children have finished. A cancelled child waiting to enter
that actor can withdraw from the queue without taking a turn.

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

Each turn of a loop makes its own objects. A child can take one over with
`move` while the children of earlier turns still run:

```finch
class Parcel { var count: Int }

func ship(_ parcel: Parcel) { parcel.count += 1 }

func main() {
    withScope { scope in
        for i in 0..<3 {
            let parcel = Parcel(count: i)
            scope.spawn { ship(move parcel) }
        }
    }
}
```

**Reject** `let parcel` before the loop. All turns would move the same
object. `E0410` and `E0412` point to the second move.

`withScope` is in the Finch prelude. It waits for its children, including
any work those children must finish before they can return. The scope
itself stays in the task that opened it. A child that needs to start more
work can open its own `withScope`.

### Which scope waits for a child?

Look at the scope that receives `.spawn`. Here `submit` borrows a scope
and a counter. When `submit` returns, the update may still be running.
The caller passes `inner`, so the inner block waits for the update. We can then
[move the counter](stdlib/sync.md#owning-and-borrowing-synchronization-storage)
into `Totals`, even if the outer task is still printing.

```finch
class Totals { let count: Atomic<Int> }

func submit(_ count: Atomic<Int>, on group: Scope) {
    group.spawn { _ = count.add(1) }
}

func main() {
    let count = Atomic(0)
    withScope { outer in
        withScope { inner in
            outer.spawn { print("processing") }
            submit(count, on: inner)
        }
        let totals = Totals(count: move count)
        precondition(totals.count.read() == 1)
    }
}
```

**Reject** the move below. This time we give `submit` the outer scope.
Closing `inner` leaves that child free to use `count`. Finch
reports `E0412` at `move` and names the scope you must wait for.
Move the counter after the outer block or start the update on `inner`.

```finch,compile_fail
# class Totals { let count: Atomic<Int> }
# func submit(_ count: Atomic<Int>, on group: Scope) { group.spawn { _ = count.add(1) } }
# func main() {
let count = Atomic(0)
withScope { outer in
    withScope { inner in
        submit(count, on: outer)
    }
    let totals = Totals(count: move count)
    print(totals.count.read())
}
# }
```

The rule follows a helper through another call or an imported module.
A method value such as `let submit = counter.submit` also keeps its
receiver. When you call it with a scope, Finch assumes a child may
borrow that receiver until the scope finishes.

## Cancellation boundaries with `tasks.Cancellation`

Import `tasks` for cancellation tokens, timeouts, races and timers.
Two names for a token observe the same cancellation request.

```finch
import tasks

func main() {
    let stop = tasks.Cancellation()
    let observer = stop
    precondition(!observer.isCancelled())
    stop.cancel()
    precondition(observer.isCancelled())
}
```

Create a cancellation handle with `tasks.Cancellation()` and attach work to it with `tasks.withCancellation`:

```finch
import tasks

enum FetchError: Equatable, Debug {
    case cancelled
    case offline
}

# func fetchRemoteRecord(_ id: Int) -> Result<String, FetchError> { .ok(f"record-{id}") }
func fetchWithStop(_ id: Int, stop: Cancellation) -> Result<String, CancellationError<FetchError>> {
    tasks.withCancellation(stop) {
        fetchRemoteRecord(id)
    }
}
```

`stop.cancel()` requests cancellation of every operation attached to that
token. A task waiting in `tasks.sleep` wakes up. A task computing in a
`while` or `for` loop checks for cancellation before the next iteration,
even if it never sleeps or yields explicitly. Finch also checks before
starting a child with `scope.spawn` or `par let`. If a request is
already cancelled, Finch releases the child's captures and runs the
parent's cleanup. The child never starts.

Here the parent cancels its request just before submitting more work.
The next request can still use a fresh scope.

```finch
import tasks

func main() {
    let stop = tasks.Cancellation()
    let started = Atomic(0)
    let result = tasks.withCancellation(stop) { () -> Result<Void, Never> in
        withScope { scope in
            stop.cancel()
            scope.spawn { _ = started.add(1) }
        }
        return .ok(())
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    precondition(started.read() == 0)
    withScope { scope in scope.spawn { _ = started.add(1) } }
    precondition(started.read() == 1)
}
```

You can also ask `stop.isCancelled()` before doing more work yourself. See
[when cancellation takes effect](stdlib/tasks.md#taskswithcancellation).

Notice how `CancellationError<E>` keeps boundary cancellation distinct from domain errors:

- `.cancelled` — the `Cancellation` handle cancelled the boundary.
- `.operation(E)` — the operation itself returned `.err(e)` (even if `E` has its own `.cancelled` case, it arrives cleanly wrapped as `.operation(.cancelled)`).

## Deadlines with `tasks.withTimeout`

Bound any operation by wall-clock time using `tasks.withTimeout(_:)`:

```finch
import tasks
import time

# enum FetchError { case offline }
# func fetchRemoteRecord(_ id: Int) -> Result<String, FetchError> { .ok(f"record-{id}") }
func fetchBounded(_ id: Int) -> Result<String, TimeoutError<FetchError>> {
    tasks.withTimeout(time.Duration.milliseconds(250)) {
        fetchRemoteRecord(id)
    }
}
```

`TimeoutError<E>` mirrors `CancellationError<E>`:

- `.expired` — the timeout elapsed and the inner task was cancelled and drained.
- `.operation(E)` — the operation returned its own domain error before the deadline.

The block runs on your task, so its captures need not be `Send`. To turn a timeout into
one case of your own error, write `.mapError { e in e.flattened(expired: .tooSlow) }`. The
[`tasks` chapter](stdlib/tasks.md#taskswithtimeout) lists what a timeout promises.

When wrapping an infallible operation, return `.ok(value)` inside the block and use `TimeoutError<Never>` (or `CancellationError<Never>`), so exhaustive `match` only needs `.ok` and `.expired` (or `.cancelled`).

### Nested cancellation and timeouts

An inner timeout cannot extend an outer deadline. Only the operation
whose own timeout elapsed reports `.expired`. When an enclosing operation
is cancelled, Finch drains its children and returns through that enclosing
boundary. Code after the inner call does not resume, even if the inner
operation had a value ready. The same rule applies while `parRace` waits
for the losing task to clean up.

```finch
import tasks
import time

func main() {
    let stop = tasks.Cancellation()
    let result = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        _ = tasks.withTimeout(time.Duration.minutes(1)) { () -> Result<Int, Never> in
            stop.cancel()
            return .ok(7)
        }
        precondition(false)
        return .ok(1)
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
}
```

The example cancels the outer operation immediately. There is no wait
for the one-minute deadline. Library operations like `withPermit`,
`io.withFile` and `socket.use` clean up on cancellation. For your own
cleanup rules see [`scoped`](actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit).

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

For testing or polite cooperative loops, `tasks.sleep(time.Duration.milliseconds(50))` parks the current green thread without blocking its OS worker thread, and `tasks.yieldNow()` yields to other ready green threads.

## Collection parallelism: `parMap`, `parMapOrdered`, and `parReduce`

To process a collection concurrently while capping maximum concurrency (so you don't overwhelm a database or remote API), use `Array.parMap(limit:)`, `Array.parMapOrdered(limit:)`, or `Array.parReduce(...)`:

- **`parMap(limit:)`** runs at most `limit` worker green threads at a time and delivers results in **completion order** (remember [explicit ordering](strings-and-collections.md#make-ordering-explicit)).
- **`parMapOrdered(limit:)`** runs work concurrently while preserving exact **input index order**.
- **`parReduce(limit:identity:fold:merge:)`** folds partitions concurrently and combines partial accumulators with `merge`.

These operations and `parEach` need elements that are `Send`, because a
worker can use an element while the caller still holds it. A class with a
mutable field is not `Send`. [The streams chapter](stdlib/streams.md#elements-that-cross-to-another-task)
shows the error and what to do.

```finch
func main() {
    let nums = [1, 2, 3, 4]
    let unordered = nums.parMap(limit: 4) { n in n * 2 }
    assert(unordered.count == 4)

    let ordered = nums.parMapOrdered(limit: 4) { n in n * 10 }
    assert(ordered == [10, 20, 30, 40])

    let total = nums.parReduce(
        limit: 2,
        identity: { 0 },
        fold: { acc, n in acc + n },
        merge: { a, b in a + b }
    )
    assert(total == 10)
}
```

## Shared worker pools and multi-stage pipelines

When a multi-stage `Stream` pipeline feeds a `streams.worklist` into `.parMap` and nested `par let` calls, capping each stage with its own separate limit can either oversubscribe workers or deadlock when upstream workers fill the quota while waiting for downstream consumers to drain.

Wrap the pipeline in **`tasks.withPool(limit:)`** or reuse a **`tasks.Pool(limit:)`** handle via `tasks.withPool(pool)` to share one worker quota across every stage and nested `par let`. The pool prioritizes **downstream** stages to drain work in progress. A worker that already holds a slot can run nested work inline. That lets the following pipeline finish even at `limit: 1`.

```finch
import streams
import tasks

func runPipeline(limit: Int) -> Int {
    let pool = tasks.Pool(limit: limit)
    return tasks.withPool(pool) {
        let discovered = streams.worklist(seeds: [1], dedupBy: { x in x }) { n, feeder in
            if n * 2 <= 7 {
                _ = feeder.push(n * 2)
            }
            if n * 2 + 1 <= 7 {
                _ = feeder.push(n * 2 + 1)
            }
            par let a = n + 1
            par let b = n * 2
            return a + b
        }
        return discovered
            .parMap(maxInFlight: 8) { x in x * 10 }
            .parReduce(identity: { 0 }, fold: { acc, x in acc + x }, merge: { a, b in a + b })
    }
}

func main() {
    let single = runPipeline(limit: 1)
    let parallel = runPipeline(limit: 4)
    assert(single == parallel && single == 910)
}
```

For the full `tasks`, `streams`, and `Duration` APIs (including `Combinable`, `worklist`, `parMapOrdered`, `batched`, retry helpers, and deadlines), see [Structured Concurrency (`tasks`)](stdlib/tasks.md), [Streams & Pull Iteration (`streams`)](stdlib/streams.md), and [Time & Duration](stdlib/time.md).

What types are allowed to cross into a `par let`, `scope.spawn`, or `parMap` task? That is the job of Finch's static isolation rules — covered next in [Task isolation and `move`](isolation-and-sending.md).
