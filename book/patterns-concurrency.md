# Concurrency and coordination

When a dashboard needs two independent reads, use [Fork Join](#fork-join).
When hundreds of dashboards ask for the same profile, use
[Single Flight](#single-flight). One request owns the child tasks in
the first case. A service owns the shared fetch in the second.

For streams, choose by what the consumer needs. [Fan-in](#fan-in)
can read ahead on every feed. [Select](#select) leaves the unchosen
job in its queue.

## Fork Join

Overlap two independent reads, then build one reply.

```finch
func dashboard(_ id: Int) -> Result<Dashboard, LoadError> {
    par let user = fetchUser(id)?
    par let orders = fetchOrders(id)?
    return .ok(Dashboard(user: user, orders: orders))
}
```

Suppose `fetchOrders` fails while `fetchUser` waits for a socket.
The second `?` [signals the scope immediately](parallel.md#scope-exit-and-failure),
even though the constructor reads `user` first. The scope cancels and
drains the sibling before returning the error. Both success values
and the common error must be safe to hand off.

## Future

Start a calculation before doing independent work.

```finch
par let total = calculateTotal(items)
let header = renderHeader(title)
let output = renderInvoice(header: header, total: total)
```

The first read of `total` waits if needed. This covers a local future.
Returning the binding returns its resolved value. There is no escaping
task handle that a caller could abandon or resolve manually.

## Supervisor

Keep a metrics flusher alive for the duration of a server.

```finch
withScope { service in
    service.spawn { flushPeriodically(metrics) }
    serve(listener)
}
```

The [scope](tasks.md) requests cancellation when `serve` returns.
It waits for the flusher to exit, so a flusher parked on a timer must
wake on cancellation. The application owns any restart policy.

## Worker Pool

Split jobs among at most eight active handlers.

```finch
jobs.parEach(limit: 8) { job in
    handle(job)
}
```

Reserve a permit before pulling a job. If eight handlers stall, job
nine stays upstream. Exhaustion waits for the last handlers to finish.
Cancellation stops admission, wakes parked handlers and drains them.
The limit counts admitted jobs across all OS workers.

**Reject** a handler that increments a captured local variable.
The compiler [infers parallel use](closures.md#checking-a-forwarding-helper)
even through forwarding helpers. For shared metrics, pass an
[atomic counter](state.md#what-should-atomic-addition-return).

## Scatter Gather

Request prices and preserve partial failures.

```finch
let quotes = suppliers.parMap(limit: 4) { supplier in
    (supplier.id, supplier.quote(item))
}

for quote in quotes {
    recordOutcome(quote)
}
```

Assume shareable supplier handles and `Result<Quote, QuoteError>`
outcomes. Each supplier ID travels with its result. If B publishes
before A, the array holds B's pair first. A failed quote remains
data and leaves the other requests running.

The [batch](flows.md#a-bounded-batch) returns only after all calls
finish. Omit `limit:` when the library can choose concurrency. Use
[Pipes and Filters](#pipes-and-filters) to act on each completion
while the remaining calls run.

## Producer Consumer

Consume a large query without materializing every row.

```finch
for result in transaction.rows() {
    let row = result?
    indexRow(row)
    if enoughRows() { break }
}
```

The check follows processing so the loop never pulls another item
after reaching its limit. A driver may buffer data separately. Early
exit releases the loop's cursor reference. A [saved cursor](iteration.md#keeping-a-database-cursor)
can continue reading on the same task.

## Pipes and Filters

Write each decoded record as soon as it is ready.

```finch
let records = feed.events().parMap(limit: 8) { event in
    decode(event)
}
for record in records {
    writer.write(record)?
}
```

Suppose decoder A stalls and B, D and C publish in that order.
The writer receives B, D and C without waiting for A. A pending
read, an active decoder and a completed record waiting for delivery
each occupy one slot. Taking a record frees its slot. Even a stalled
writer can leave at most eight slots occupied in this stage.

Here decoding is infallible. If it returns a `Result`, the loop can
[handle or propagate each failure](flows.md#what-if-a-later-result-fails-first)
in completion order. A failed write cancels and drains upstream.

## Fan-in

Consume whichever compatible source has an event ready.

```finch
import streams

for event in streams.merge(local.events(), remote.events()) {
    display(event)
}
```

For an array of compatible feeds, use [`streams.merge(feeds)`](merge.md#merging-a-collection).
Open the readers concurrently when iteration starts. Each source has
one outstanding read or pending item. Its next read waits until the
consumer claims that item. Ready sources rejoin the tail of the queue,
so an idle source never delays delivery. Each source keeps its own
order. There is no global order.

If the loop breaks after one event, another feed may already have
produced an unread event. Use [Select](#select) when the losing
source must keep its job.

## Publish Subscribe

Let a dashboard skip stale snapshots while the audit
service records every event.

Run the following consumers in separate supervised tasks with
independent subscriptions. A single loop writing to both destinations
would stall behind the slower one and could fail between writes.
A [worker pool](#worker-pool) divides events among workers, so it
cannot provide broadcast delivery.

```finch
func renderDashboard(_ feed: Feed) {
    for snapshot in feed.snapshots().latest() {
        display(snapshot)
    }
}

func auditEvents(_ feed: Feed, log: AuditLog) -> Result<Void, LogError> {
    for event in feed.events(after: log.checkpoint()) {
        log.appendAndAdvance(event)?
    }
    return .ok(())
}
```

A stalled dashboard keeps only the newest complete snapshot with
[`latest()`](flows.md#buffering-and-slow-consumers). Applying this to
incremental changes could lose updates. The audit subscriber needs
stable log offsets and an atomic write of the event and checkpoint.
If its checkpoint falls behind retention, report the gap so the
application can reconcile missing events.

## Monitor

Reserve a seat only when one remains.

```finch
enum Reservation {
    case reserved
    case soldOut
}

func reserve(_ seats: Mutex<Int>) -> Reservation {
    return seats.withLock { left in
        if left == 0 { return (left, .soldOut) }
        return (left - 1, .reserved)
    }
}
```

Start with one seat and two callers. The winner installs zero and
receives `.reserved`. The other caller sees zero and receives `.soldOut`.
The stored count alone cannot distinguish those outcomes. Only the
[reply](sync.md#snapshot-under-a-lock) leaves the method.

Moving a seat between two independently managed sections needs
[both locks](sync.md#locking-several-mutexes) through the update.
The reservation above answers once it holds the lock. Waiting for
a seat to become available needs an atomic check and waiter registration
with cancellation handled during handoff.

## Actor

Let one supervised task own a mutable cache. Submit the
check and the update as a single operation.

```finch
let profiles = Service<ProfileCache>()
let started: Result<Void, StartupError<Never>> =
    scope.serve(profiles) { .ok(ProfileCache()) }
started.mapError { reason in AppError.startup(reason) }?

let inserted = profiles.call { cache in
    if cache.lookup(for: profile.id) != nil { return false }
    cache.update(profile)
    return true
}.mapError { reason in AppError.service(reason) }?

let saved = profiles.call { cache in cache.lookup(for: profile.id) }
    .mapError { reason in AppError.service(reason) }?
```

Assume `AppError` has cases for [startup](state.md#one-startup-contract)
and ordinary calls. When two clients try to insert the same missing
ID, exactly one gets `true`. Another client may change the cache
before the subsequent lookup. Use [ordinary methods](state.md#one-owner-several-methods)
to restrict what clients may ask the owner to do. A synchronous call
from the owner to itself must fail before it can block.

## Object Pool

Choose whether related reads need the same session.

```finch
let connection = pool.checkout()?
let alias = connection
let header = connection.header(for: id)?
let body = alias.body(for: id)?
```

One checkout serves both reads. A saved alias keeps it checked out.
For independent reads, a [pool method](sync.md#checking-out-a-connection)
can acquire a connection internally and return detached data.

```finch
par let first = pool.previousScore(for: firstID)?
par let second = pool.previousScore(for: secondID)?
return .ok((first, second))
```

Share the pool across tasks. **Reject** sharing one task-local
connection between those children. With capacity one the reads can
serialize. Reuse requires final release and a clean session. Test
[shutdown and saturation](sync.md#a-mailbox-as-an-actor).

## Single Flight

Concurrent callers share one pending read per key.

```finch
let profile = profiles.get(id)?
```

Install the loader once in the service scope. Give callers a typed
`get` method. Include the tenant and all other inputs affecting the
answer in the key. Under a short lock, register a private reply slot
and elect a loader for the first waiter. Release the lock before
fetching or waiting. A service owner that waits inside `call` would
serialize unrelated keys and prevent a second caller from joining.

### When the last waiter leaves

A and B both request profile 42. Start one fetch under the service
scope. A times out while B is waiting. Withdraw only A's reply slot.
If the fetch completes now, B receives its result. The first caller's
deadline never becomes the shared deadline.

**Decision.** When B leaves too, remove the pending entry and request
cancellation immediately. If C arrives during cleanup, start a fresh
fetch as soon as capacity permits. Other callers join that replacement.

Give each fetch its own [operation cancellation handle](tasks.md#cancelling-one-operation).
Install it with the pending entry before scheduling work. On the last
withdrawal take the old handle while removing the entry. Release the
lock, then request cancellation through that handle. Looking up the
key again could cancel C's replacement. The scope supervising the
fetches stays alive for other keys.

Two physical reads of the same key can overlap while cancellation
takes effect. Use this policy for repeatable reads. A service that
forbids overlap must serialize access to the upstream separately.

### Completion and cancellation races

Give each pending entry a distinct identity. Under the same short
lock, either completion claims the current entry for delivery or
the last withdrawal removes it. Compare both key and identity before
removing anything. If a replacement exists, the old completion must
leave its waiters, cache and entry untouched. Deliver replies and
request cancellation outside the lock.

Keep a retiring fetch charged against the service's concurrency
budget until it exits. Check for zero waiters before starting queued
work. On service shutdown close admission, cancel and drain all
fetches, including retired ones. Implement this inside the supervised
library operation. The public handle never stores a `Scope`.

Share the same success or failure with remaining waiters. Remove
completed entries. A later lookup starts fresh unless a separate
cache supplies a hit. Use the full authorization and tenant context
in the key. This mechanism cannot guarantee exactly-once writes.
With [Cache Aside](patterns-reliability.md#cache-aside), invalidation
can separate two groups of live waiters for the same key. Each group
keeps its own fetch identity and cancellation handle.
See [how Go and .NET handle shared work](comparisons.md#sharing-a-fetch).

## Select

One owner chooses exactly one job. If both inputs are
ready, the unchosen job must remain available. A race of `take()`
calls can remove both before cancellation reaches the loser.
[Merge](merge.md#cancellation-and-delivery) also allows read-ahead.

### When both inputs share a lock order

For two one-job slots, use [`sync.withLocks`](sync.md#locking-several-mutexes).
Choose a ready slot and clear it in the same operation. Assume
`Job: Send`. Here urgent work has priority.

```finch
import sync

enum Pick {
    case urgent(Job)
    case regular(Job)
    case empty
}

func tryTake(_ urgent: Mutex<Job?>, _ regular: Mutex<Job?>) -> Pick {
    return sync.withLocks(urgent, regular) { first, second in
        if let job = first { return ((nil, second), .urgent(job)) }
        if let job = second { return ((first, nil), .regular(job)) }
        return ((first, second), .empty)
    }
}
```

Start with A and B. Three calls return `.urgent(A)`, `.regular(B)`
and `.empty`. Two simultaneous callers cannot take A twice. Continuous
urgent work can starve B. Store a turn alongside the queues if fairness
matters. The operation can wait for locks, but never waits for new work.

### Waiting for one item

Keep both queues under one owner. Here the application exposes
`Scheduler.next()` to park a worker until it gets one delivery.

```finch
enum Arrival {
    case urgent(Job)
    case regular(Job)
}

func work(_ jobs: Scheduler) -> Result<Void, WorkError> {
    while let delivery = jobs.next()? {
        match delivery.item {
            case let .urgent(job) => expedite(job)?
            case let .regular(job) => process(job)?
        }
        delivery.acknowledge()?
    }
    return .ok(())
}
```

Assume `next() -> Result<Delivery?, WorkError>`. The call parks the
worker while both queues are empty. One closed queue leaves the other
usable. Return `nil` when both are closed and drained, including
outstanding deliveries that could return. When both are ready,
alternate on successive assignments. A scheduler that promises strict
priority instead must document possible starvation. If arrival order
alone suffices, enqueue both kinds of `Arrival` in one FIFO.

Give the scheduler both queues and
a list of waiting requests. Handle arrival, cancellation and assignment
in short turns. If neither queue is ready, register a [reply slot](sync.md#one-reply-slot-per-service-call)
in the same turn that checks the queues. Wait outside the owner so
producers can still submit jobs. Skip withdrawn requests. For work
that must survive cancellation after assignment, keep a delivery
pending until acknowledged and requeue it on abandonment. Effects
must tolerate redelivery.

### Limits of exclusive choice

Finch has no general `select`. An independent source that only
offers a destructive read cannot guarantee exclusive choice. Revisit
a library reservation API only if applications need independent
sources that can reserve and release items cooperatively.

Use [Fan-in](#fan-in) for continuous consumption. Keep `tasks.parRace`
for operations whose losing results can be discarded. Cancelling a
child after it removed a job cannot restore the queue. Compare
[selection in Go, Kotlin and Rust](comparisons.md#choosing-one-ready-operation).
