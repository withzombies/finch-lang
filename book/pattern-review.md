# Following a report request

A report screen shows a cached value, refreshes it from a service and
continues to display updates. Two screens can open the same report.
One can close while the other is still waiting. Follow the request
through seven decisions about ownership, concurrency and failure.

The [pattern index](patterns.md#alphabetical-index) describes the
individual techniques. Here each step asks what the next component
can rely on. The examples illustrate separate parts of the application.

## 1. What can a function do with a closure?

| Pattern | What the implementation needs |
| --- | --- |
| [Observer](patterns-behavior.md#observer) | Store a handler after registration returns. |
| [Model View ViewModel](patterns-application.md#model-view-viewmodel) | Read computed properties on a snapshot. Subscribe explicitly for live changes. |
| [Supervisor](patterns-concurrency.md#supervisor) | Let a child outlive the call to `spawn` but keep it inside the owning scope. |
| [Worker Pool](patterns-concurrency.md#worker-pool) | Run multiple invocations concurrently and drain them before returning. |
| [Scatter Gather](patterns-concurrency.md#scatter-gather) | Keep the supplier ID with each outcome in completion order. |

The view registers once. The model stores a weak owner and an
[ordinary closure](closures.md). The subscription stays with the
screen until the screen closes.

```finch
let subscription = model.observe(owner: self) { view, event in
    view.render(event)
}
```

The registration passes the live view into the callback. Capturing
`self` inside it would keep the screen alive. A handler can update
task-local state. A parallel callback has stricter capture rules.

```finch
var total = 0
values.forEach { value in total += value }
values.parEach(limit: 4) { value in total += value }
```

Accept the first update. **Reject** the second because child tasks
could write the same captured slot. Return independent values with
`parMap` and combine them in the parent. The same check applies
through a separately compiled [forwarding helper](closures.md#checking-a-forwarding-helper).

## 2. What may leave a scoped operation?

The report service needs a database session. A query that returns
only data can release its checkout immediately. A transaction or
a saved callback can keep it alive after the helper returns.

| Pattern | What keeps the checkout alive? |
| --- | --- |
| [Loan Pattern](patterns-values.md#loan-pattern) | A local reference or a saved callback using the connection. |
| [Object Pool](patterns-concurrency.md#object-pool) | Every strong alias of the same checkout. |
| [Unit of Work](patterns-application.md#unit-of-work) | The transaction holds its connection while it needs it. |

```finch
let summary = pool.summary(for: reportID)?
let connection = pool.checkout()?
let saved = connection
let details = saved.details(for: reportID)?
```

Assume the report library defines `summary(for:)` on the pool and
`details(for:)` on a connection. The first query returns only data.
The next checkout gives the caller a particular session. Both names
refer to it. Exiting a helper, returning
an error or cancelling a task drops that operation's references.
Only the last release lets the [pool](sync.md#checking-out-a-connection)
reclaim the session. A retained handle can starve other callers. Keep
checkouts short and pass a connection into helpers that need it.

## 3. How do types express relationships?

| Pattern | What to enforce |
| --- | --- |
| [Newtype](patterns-values.md#newtype) | Use one-field structs for distinct IDs and independent conformances. |
| [Abstract Factory](patterns-creation.md#abstract-factory) | Require both renderers to accept the same font type. |

Give a report ID its own one-field struct. Implement a foreign
trait on that [local wrapper](conformance.md#a-foreign-trait-and-a-foreign-type).
Forward only the [methods the caller needs](conformance.md#explicit-method-forwarding).
An upgrade to the wrapped library cannot add methods to the wrapper
by accident.

The renderer needs a different guarantee. The title and the body
may use different renderers, but they must accept the same font.
The [theme example](patterns-creation.md#abstract-factory) states
`T.Title.Font == T.Body.Font` once. Check the equality when calling
`page`. [Merge](merge.md#start-with-two-inputs) uses the same rule
to require matching item types across different feed types.

## 4. What state may be shared?

| Pattern | What to enforce |
| --- | --- |
| [Singleton](patterns-creation.md#singleton) | Use `add(1)` for a new ID. Pass fresh counters for isolated tests. |
| [Monitor](patterns-concurrency.md#monitor) | Return a `Reservation` enum with `.reserved` or `.soldOut`. |
| [Rate Limiter](patterns-reliability.md#rate-limiter) | Refill and consume under one lock. Return `Admission.allowed` or `.rateLimited`. |

Give each deployment its own dependencies. A process-wide request
counter can use [`Atomic<Int>`](state.md#what-should-atomic-addition-return).
`add(1)` returns the new total. `fetchAdd(4)` returns the first
offset of a four-slot reservation. Each call changes the counter once.

A compound decision needs a mutex. [`update`](sync.md#the-mutex-owns-its-data)
returns the previous value. Use `withLock` or `sync.withLocks` when
the caller needs a domain answer. For example, move one unit of
capacity between two queues and report whether it moved.

```finch
import sync

enum Transfer {
    case moved
    case empty
}

func moveOne(_ source: Mutex<Int>, to destination: Mutex<Int>) -> Transfer {
    return sync.withLocks(source, destination) { from, to in
        if from == 0 { return ((from, to), .empty) }
        return ((from - 1, to + 1), .moved)
    }
}
```

With counts 1 and 4, the caller receives `.moved` and the counts
become 0 and 5. A second call returns `.empty` and keeps both counts.
The closure supplies the replacement values in argument order alongside
the enum. Only the enum reaches the caller.

`sync.withLocks` accepts 2–10 distinct mutexes. A closure can suspend
while holding them. Inspect [waiters and owners](sync.md#debugging-a-stalled-task)
when progress stalls. To wait for a future arrival, register a
[waiter with the owner](patterns-concurrency.md#waiting-for-one-item)
and release the locks before parking.

## 5. How do streams end and handle slow consumers?

| Pattern | Library contract |
| --- | --- |
| [Pipes and Filters](patterns-concurrency.md#pipes-and-filters) | Deliver in completion order. Count pending reads, active calls and queued results against the limit. |
| [Fan-in](patterns-concurrency.md#fan-in) | Preserve each source's order and rotate among ready feeds. |
| [Publish Subscribe](patterns-concurrency.md#publish-subscribe) | Coalesce complete snapshots or track a durable offset per subscriber. |
| [Competing Consumers](patterns-reliability.md#competing-consumers) | Give one worker each delivery and tolerate redelivery after a crash. |

The screen can skip intermediate snapshots. The audit subscriber
needs every event. Give them separate subscriptions. A shared queue
would divide work between the consumers.

```finch
import streams

let updates = streams.merge(feeds)
for snapshot in updates.latest() {
    display(snapshot)
}
```

This works only if every snapshot replaces the entire screen and
arrival order is suitable. For per-report updates, coalesce by key.
For an audit trail, read from a durable log and acknowledge only
after persistence. [`buffer(capacity:)`](flows.md#buffering-and-slow-consumers)
limits read-ahead but cannot recover events lost in a crash.

[Merge](merge.md#merging-a-collection) runs all readers concurrently.
An idle reader cannot delay a ready peer. If the consumer needs to
remove exactly one job, [Select](patterns-concurrency.md#select)
requires a common owner or an immediate choice under both locks.
Leaving a `for` loop drains its [traversal scope](iteration.md#where-the-loop-scope-comes-from).

## 6. Who owns shared work?

| Pattern | Library contract |
| --- | --- |
| [Actor](patterns-concurrency.md#actor) | One supervised task creates and owns mutable state. |
| [Request Reply](patterns-reliability.md#request-reply) | A late reply can satisfy only its original request. |
| [Single Flight](patterns-concurrency.md#single-flight) | Cancel only after the last waiter leaves. Isolate replacement fetches by identity. |

Start the cache owner with [`scope.serve`](state.md#one-startup-contract).
A factory that cannot fail returns `Result<Cache, Never>`. Starting
the service can still fail. Once running, each `call` gets its own
[reply slot](sync.md#one-reply-slot-per-service-call).

The service serializes calls even when one parks. Keep registration
short and run the fetch outside that serialized turn. Include the
tenant, permissions and report ID in the key.

| Event | What the service does |
| --- | --- |
| Screen A requests a report | Register A and start a fetch. |
| Screen B requests the same report | Register B on the pending fetch. |
| A closes and withdraws its wait | Keep the fetch running for B. |
| B also leaves | Remove the entry and request cancellation. Keep charging capacity until the fetch exits. |
| A new screen requests that report | Start a fresh fetch when capacity permits. |
| The abandoned fetch completes | Discard the stale reply. Leave the replacement entry intact. |

Closing a subscription stops future notifications. The screen must
also cancel its waiting task to withdraw a pending request. Those
two lifetimes are independent.

## 7. What happens when time or capacity runs out?

| Pattern | Library contract |
| --- | --- |
| [Timeout](patterns-reliability.md#timeout) | Report a local deadline separately from an upstream error. Preserve ancestor cancellation. |
| [Circuit Breaker](patterns-reliability.md#circuit-breaker) | Refuse a second probe and free a cancelled probe's permit. |
| [Bulkhead](patterns-reliability.md#bulkhead) | Preserve interactive capacity while slow exports saturate their pool. |

Give each screen its own deadline. Assume `Reports` is a shareable
service handle. Its `get` method joins the shared fetch and returns
`Result<Report, ReportError>`.

```finch
import tasks

func refresh(_ id: ReportID, using reports: Reports)
    -> Result<Report, TimeoutError<ReportError>> {
    tasks.withTimeout(milliseconds: 250) {
        reports.get(id)
    }
}
```

If A's timer wins while B still waits, A receives `.err(.expired)`
after cleanup. B can still receive the report. If the upstream fails
while both wait, each receives `.err(.operation(reason))`. Cancelling
the screen's parent scope propagates cancellation through the wait.

Count an upstream failure once at the shared fetch. Counting every
waiting screen would exaggerate the breaker's failure rate. Run the
probe under [`tryWithPermit`](sync.md#semaphore-handoff). A busy gate
returns `nil`. A failed probe produces `.some(.err(reason))`.
[Committed handoff](scoped.md#cancelled-after-a-grant-but-before-resuming)
ensures cancellation releases an assigned permit exactly once.

**End-to-end check.** Open two screens, start one fetch and close A.
Deliver a report to B, then close B. Verify one upstream call, one
refresh on B, no refresh on A and no active registrations. Repeat
with both screens closing before delivery and a new screen opening
while the first fetch drains. Only the replacement may update it.
