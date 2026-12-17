# Concurrent work without manual channels

**Decision.** Channels are internal to the standard library. Applications
use ordinary calls, iteration, and scoped tasks. The operation that creates
a queue owns its capacity, shutdown, and cleanup. There is no public
`Channel<T>`, manual close, or language-level channel selection syntax.

A plain loop pulls one item at a time. Explicit operations control
prefetch and loss. Streams use the same [`Iterable` trait](iteration.md#do-streams-need-another-trait)
as collections. Some concurrent library APIs remain under review.

## Deliver ready results first

**Decision.** Avoid head-of-line blocking across independent work.
When a consumer asks for the next available result, deliver a ready
one immediately. Never wait for an earlier input to finish or for a
preferred producer to become ready. Apply the same rule to errors.
Use IDs to correlate results when input positions matter.

A full stage still stops new pulls. A consumer asking for a pair
with `zip` needs both values. A completed array requires the whole
batch. Use a streaming pipeline when a caller can act on individual
completions. If an external format requires ordered writes, keep
that dependency at the writer and bound any reordering there.

## Pick the operation by the shape of the work

| Need | Operation | Who owns completion? |
| --- | --- | --- |
| A fixed set of independent calls | `par let` | The enclosing block |
| Worker pool with one output per input | `parMap` with an optional `limit:` | The collection or consuming loop |
| Many workers splitting incoming jobs | `parEach(limit:)` | The iteration operation |
| Incremental output from one producer | A pull iterator or scoped stream | The consumer's scope |
| Bounded prefetch | `buffer(capacity:)` | The consuming loop |
| Replace stale snapshots | `latest()` | The consuming loop |
| Finish one source before opening the next | Proposed [`streams.chain`](merge.md#chain-zip-and-merge) | The consuming loop |
| Pair corresponding items | [`streams.zip`](merge.md#chain-zip-and-merge) | The consuming loop |
| Several independent sources feeding one loop | `streams.merge` over compatible streams | The consuming loop |
| First completed call or a deadline | `tasks.parRace` or `tasks.withTimeout` | The operation's child scope |
| A stateful service | An ordinary method on a shareable handle | A supervised owner task |
| Pooled resource | A query method or `pool.checkout()?` | Final strong release of the connection |

The [prelude](prelude.md) supplies
`withScope` and `scoped`. Examples import specialized free functions
through modules and call collection methods on their receivers.

## Choosing a parallelism limit

**Decision.** `parMap` accepts an optional positive `limit:` on
batches and streams. Omit it to let the library schedule independent
work. Supply it to cap outstanding work, for example when a remote
service limits simultaneous requests.

```finch
let reports = ids.parMap { id in loadReport(for: id) }
```

**Default policy to test.** For a finite array, allow every element
to run concurrently. For a potentially endless stream, use a bounded
library window when the caller omits the limit. Otherwise a fast
source can create tasks indefinitely while the consumer is parked.
Measure window sizes with CPU work, parked I/O and slow consumers.
The default size remains open.

## A bounded batch

```finch
let reports = ids.parMap(limit: 8) { id in
    loadReport(for: id)
}
```

Run up to eight calls at once. The limit applies before pulling more
work or creating tasks. Append results in completion order. For an input of
100 IDs, the library need not start 100 waiting tasks. An empty input
returns an empty array. Require a positive limit.

An eager batch returns the array once all calls finish. Carry an ID
in each result when identity matters. To act on the first completion
while other calls are running, use the [streaming form](#fan-in-and-a-bounded-pipeline).

If each call returns `Result<Report, DbError>`, the caller receives
`[Result<Report, DbError>]`. A failed lookup is a value and its siblings
continue. A postfix `?` inside a closure targets that closure. Before
offering a batch that cancels on the first error, specify how the caller
requests that behavior. Never infer it merely from the element type.

## A server with backpressure

```finch
listener.connections().parEach(limit: 128) { socket in
    serveOne(socket)
}
```

Assume the iterator handles listener errors internally for this example.
The operation owns its worker tasks. Acquire a permit before pulling
the next socket. Transfer each accepted socket exactly once to its
handler. A slow handler consumes one permit. At capacity the accept loop
waits. Each child releases its permit and its socket on every exit.

On normal exhaustion wait for admitted work. On cancellation stop pulling,
wake parked operations, and join all children. This distinction matters
because the general scope cancels unused children on exit. The library
must join its required work *inside* the scope before returning. For
per-connection errors, let the handler decide whether to log or respond.

## Where callbacks still pile up

Green threads let a single call wait for an event. Nested closures can
still arise when every API wants to own the rest of the computation.
Consider checkout, transaction start, row iteration, and commit. With
one callback per operation, a query error must cross several closure
boundaries. A `return` in a row callback exits only that callback.

Try direct acquisition for an exclusive resource, a loop for repeated
values, and an explicit fallible operation to finish the work.

```finch
func countRows(pool: Pool) -> Result<Int, DbError> {
    let connection = pool.checkout()?
    let transaction = connection.begin()?
    var count = 0
    for result in transaction.rows() {
        let row = result?
        if row.isEndMarker { break }
        count += 1
    }
    transaction.commit()?
    return .ok(count)
}
```

Assume a single error type and a row source that reports failures as
elements. The loop closes the cursor before commit. Propagation leaves
the function, skipping commit on a read error. The transaction retains
the connection. Track active and finished states in the library.
Reject a second transaction on a busy connection and operations through
a finished transaction alias with typed errors. A retained transaction
can delay reuse. When an unfinished transaction is abandoned, mark the
session dirty and let the [pool manager](sync.md#a-mailbox-as-an-actor)
retire it or complete rollback before reuse.

| Common source of nesting | Preferred shape |
| --- | --- |
| A single completion handler | An ordinary call returning a value or `Result` |
| Optional and error chains | `guard let`, postfix `?`, and `match` for recovery |
| Repeated events or pagination | A [pull loop](iteration.md) with normal `break` and `continue` |
| Nested locks around I/O | Use `read()` for a snapshot or `withLock` to extract a batch. Perform I/O after unlocking. |
| Retries, deadlines, and tracing | Keep the scoped policy at the boundary and put the operation in a named function |

Use [sibling blocks](calls.md#defaults-and-trailing-closures) when
one helper owns related steps, as in `retry { ... } when: { ... }`.
For mandatory cleanup use [`scoped`](scoped.md). Use `withScope` to
supervise child tasks. A helper should return the value needed by the next
operation whenever possible. A foreign callback adapter still needs
[registration and shutdown rules](ffi.md) even with ordinary calls on
the Finch side.

## A sequence that can stop early

```finch
for row in db.rows(for: query) {
    if enoughRows() { break }
    consume(row)
}
```

Start with pull iteration. Each request for the next element can park
the current green thread. Many sources need no extra task or queue.
Use a scoped producer only when prefetch or a push-only source requires
one. Give it bounded storage. At capacity a suspendable producer parks.
A foreign callback that cannot park needs an explicit overflow policy.
End the sequence on exhaustion. For fallible items expose an explicit
`Result` and distinguish failure from exhaustion.

On `break`, stop the producer and drain it before releasing borrowed
resources. Lower the loop with a scope around the producer. A synchronous
RAII drop can request cancellation, but a potentially blocking join
belongs to the scope. Test early exit while the producer is parked on
a full buffer and cancellation while the consumer waits for an item.

## Buffering and slow consumers

**Decision.** Keep ordinary pull iteration free of implicit prefetch.
Use dedicated operations so the call site says when the library can
discard a pending item. Building a pipeline starts no work. Iteration
opens the producer in the loop's scope.

```finch
for event in feed.events().buffer(capacity: 64) {
    archive(event)?
}

for snapshot in feed.snapshots().latest() {
    render(snapshot)
}
```

- `buffer(capacity:)` preserves order. Reserve a slot **before** the
  next upstream read. When all slots are occupied, park the producer
  until the consumer takes an item. Require a positive capacity. A
  pending read counts toward it. The consumer's current item and any
  source-internal buffering are separate.
- `latest()` keeps one pending value. The producer continues reading
  and replaces an unclaimed value when a newer one arrives. An item
  already handed to the consumer stays valid. On normal exhaustion,
  deliver the final pending value before ending the traversal.

Use `latest()` for complete snapshots. Replacing a pending increment
or a job loses work. An explicit `Result` is an ordinary item too, so
an error can be replaced. Use `buffer` when every error must reach the
loop. Early exit discards unread items and drains the producer.
Neither method provides durable delivery. A push source that cannot
park must define how it handles overflow before the adapter.

### Dedicated operations for other loss policies

**Proposal.** If applications need a window of values during a stall,
add separate methods for each policy. Keep the first implementation
to `buffer` and `latest`. Suppose a consumer pauses before taking
anything and a source offers 1, 2, 3 and 4 in order.

| Call | Pending when the consumer resumes | What happened upstream |
| --- | --- | --- |
| `buffer(capacity: 2)` | 1, 2 | The producer waits before pulling 3. Both 3 and 4 can follow. |
| `latest()` | 4 | Each new snapshot replaced the pending one. |
| `droppingOldest(capacity: 2)` | 3, 4 | Each arrival evicted the oldest pending item once full. |
| `droppingNewest(capacity: 2)` | 1, 2 | The producer read and discarded 3 and 4. |

The first and last rows look the same until the consumer asks for
the third item. This is why a full queue must never silently change
from waiting to discarding.

## Fan-in and a bounded pipeline

The [merge contract](merge.md) specifies source isolation, ordering,
fairness, early exit, and how to consume fallible items.

Consider two independent event feeds, a CPU-heavy decoder, and a slow
writer. Assume shareable events and records, infallible decoding,
and a writer that returns `false` when finished.

**Decision.** `parMap` delivers in completion order. A worker finishes
for ordering purposes when it publishes its result. Concurrent
publications can appear in either order. If inputs A, B, C and D
publish B, D, C and A, the writer sees B, D, C and A. It can act on
B while A is still running. This applies even within one feed.
Keep ordering requirements at the consumer that needs them.

```finch
import streams

let events = streams.merge(primary.events(), replica.events())
let records = events.parMap(limit: 8) { event in decode(event) }

for record in records {
    if !writer.write(record) { break }
}
```

Constructing the pipeline starts no tasks. Iteration opens a scope.
Three rules bound the work and keep each stage independent.

1. **Merge ready inputs.** Allow one pending read or buffered item per
   source. An idle primary must never hold up a ready replica. Preserve
   order within each feed and rotate among ready feeds. Cross-feed order
   depends on readiness. Exhaustion of one feed leaves the other active.
2. **Limit outstanding records.** Admit at most eight records to the map
   stage. Reserve a slot before pulling. A pending read, an active
   decoder and a queued result each count toward the same limit.
   Taking any result frees its slot. A slow writer therefore stops
   new pulls, while one slow decoder occupies only one slot.
3. **Stop the whole pipeline.** On exhaustion, finish admitted work.
   On early exit or cancellation, stop admission, wake parked stages,
   drain children, and release undelivered values exactly once. This
   includes inputs read ahead by the merge. Sources that require an
   acknowledgement need a separate delivery contract.

With the writer stalled, the library can hold eight map inputs or results
and two source slots, plus the record already in the loop. This bounds
item count. A byte budget requires limits on payload size as well.

### What if a later result fails first?

Like the [batch operation](#a-bounded-batch), streaming `parMap`
treats a returned `Result` as data. Errors use the same ready queue
as successes.

```finch
let results = feed.events().parMap(limit: 3) { event in
    decode(event)
}

for result in results {
    let record = result?
    writer.write(record)?
}
```

Assume `decode` and `write` use the same error type. Hold input 1,
publish an error for 2, then finish 3. The loop sees the error first.
The consumer's `?` stops admission and cancels and drains outstanding
work. A replacement read may already have started when the consumer
took 2. Cleanup can delay return even though the error arrived promptly.

If the loop handles the error locally, it can write 3 while 1 is
still running. A returned error alone never cancels siblings. Only
the consumer decides to propagate it.

## First completion and timeouts

Use `tasks.parRace` for independent operations where discarding the other
outcomes is safe. The first child to publish wins, including a returned
`.err`. Cancel and drain the rest before returning the winner. Ancestor
cancellation still propagates. A timeout cancels only its own subtree.
[`tasks.withTimeout`](patterns-reliability.md#timeout) wraps the
body's error in `.operation` and reports its own expiry as `.expired`.
A [blocked foreign call](workers.md) can delay the drain past a deadline.

Racing two destructive reads can consume **both** items before either
child observes cancellation. Use `streams.merge` to process both feeds.
To assign exactly one job, let [one owner](patterns-concurrency.md#select)
choose between its queues and track the delivery.

## A stateful service

```finch
let profile = profiles.lookup(for: id)?
```

The [profile wrapper](state.md#one-owner-several-methods) keeps a
`Service<ProfileCache>` private. Its method submits a closure with
`owner.call { cache in cache.lookup(for: id) }`. The owner supplies
the cache. The caller waits for its [typed reply](sync.md#one-reply-slot-per-service-call).
A slow operation delays the next one even while parked.

A scope starts the owner with a [factory](state.md#one-startup-contract)
that returns `.ok(ProfileCache())` and joins it during shutdown.
A saved handle receives a closed error after the scope ends.
The [pool manager](sync.md#a-mailbox-as-an-actor) uses a separate
internal handoff for exclusive resources.

## Where the design still needs work

| Pattern | Missing contract |
| --- | --- |
| Broadcast to every subscriber | A worker pool gives each item to one worker. Decide whether a slow subscriber stalls everyone, loses updates, or disconnects. Broadcast requires shareable payloads or independent copies. |
| Push callbacks that cannot wait | Decide whether the source can pause, coalesce updates, reject input, or report loss. A finite buffer alone cannot guarantee lossless delivery. |
| Producers and consumers with unrelated lifetimes | Identify a longer-lived supervisor and define shutdown, rejection, and retry. Jobs that must survive process exit need durable storage. |
| Atomic choice across operations | Reserve alternatives and commit one without consuming the others. Keep this out of the first library until a concrete application requires it. |

Start with bounded iteration, merging, and scoped races. Exercise these
patterns from application code without privileged access to the internal
queues. Use the service and callback tests to decide which additional
library APIs earn a place.
