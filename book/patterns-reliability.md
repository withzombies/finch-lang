# Reliable services and messaging

A payment service can commit a change and lose the reply. Retrying
may repeat the charge. A [timeout](#timeout) limits how long the
caller wants to wait. An [idempotent consumer](#idempotent-consumer)
decides which deliveries may change stored state. An [outbox](#transactional-outbox)
keeps the record of work to publish alongside the change.

Each example identifies what Finch can enforce locally and what the
database, broker or upstream service must guarantee.

## Cache Aside

This proposed library combines a cache with
[Single Flight](patterns-concurrency.md#single-flight). Assume a
service-scoped cache, a shareable store handle and a single tenant.

```finch
func profile(_ id: Int) -> Result<Profile, StoreError> {
    return cache.getOrLoad(id) {
        store.load(id)
    }
}
```

A hit skips the closure. On a miss, the first caller supplies the
loader for that generation of the key. Other callers join its read.
Include every input affecting the answer in the key. **Reject** a
loader capturing a task-local transaction because the service can
run it on another task.

Suppose A reads “Ryan” for profile 42 and pauses before publishing.
After committing “Bob” to storage, the writer calls `cache.invalidate(42)`.
B now starts a fresh read and caches “Bob”. A can still receive “Ryan”,
but the next hit must return “Bob”.

Under one short lock, check for a hit, join a pending read or install
a fresh one. Invalidation under that lock removes both the cached value
and the link to the current read. Each new read has a unique identity,
even after eviction and reinsertion. Check that identity and install a
successful value together under the lock. Never cache a failure.
Perform I/O and deliver replies outside the lock.

An invalidated read keeps its own waiters. Its completion can answer
only those waiters. Apply [last-waiter cancellation](patterns-concurrency.md#when-the-last-waiter-leaves)
to each read independently. Keep charging each read against capacity
until it exits. Writers outside this cache need a way to signal changes
or an expiry policy that tolerates stale hits.

## Retry

Retry only transient failures of a read.

```finch
func read(_ id: Int) -> Result<Page, ReadError> {
    return retry(attempts: 3) {
        fetch(id)
    } when: { error in
        match error {
            case .busy => true
            case _ => false
        }
    }
}
```

The [local helper](calls.md#defaults-and-trailing-closures)
calls the first closure at most three times. Only a busy error with
budget remaining leads to a pause. Success and permanent errors return
immediately. Cancel during backoff and check that no new attempt starts.
A write with an [unknown outcome](state.md#did-the-service-run-my-request)
may already have committed. Check the original request ID or use
an [idempotent operation](#idempotent-consumer) before retrying.

## Timeout

Give one upstream call a time budget and preserve the
cause of failure. The `tasks` library uses one error enum, following
[service startup](state.md#one-startup-contract).

```finch
pub enum TimeoutError<E> {
    case expired
    case operation(E)
}
```

The body returns `Result<T, E>`. The wrapper returns
`Result<T, TimeoutError<E>>`. Here `fetchProfile` returns
`Result<Profile, FetchError>`.

```finch
import tasks

func load(_ id: Int) -> Result<Profile, TimeoutError<FetchError>> {
    tasks.withTimeout(milliseconds: 250) {
        fetchProfile(id)
    }
}
```

Expect `.ok(profile)`, `.err(.operation(reason))` or `.err(.expired)`.
One `?` propagates either failure when the surrounding error type
matches. A plain computation needs an explicit success.

```finch
func waitForCount() -> Result<Int, TimeoutError<Never>> {
    tasks.withTimeout(milliseconds: 250) { .ok(nextCount()) }
}
```

**Reject** a body returning a bare `Int`. No overload chooses
a different error shape by inspecting the return type.

### A timeout stays on the calling task

**Decision.** Run the body on the caller's task inside a nested
cancellation scope. The timer can interrupt that scope. The body
can use task-local resources and update captured variables just like
an ordinary call. The timeout adds no `Send` requirement to captures,
results or errors.

```finch
import tasks

func timedLookup(_ id: Int, in tx: Transaction)
    -> Result<User?, TimeoutError<DbError>> {
    var attempts = 0
    let result = tasks.withTimeout(milliseconds: 250) {
        attempts += 1
        return findUser(id, in: tx)
    }
    print(attempts)
    return result
}
```

Let [the query](sync.md#one-query-across-three-receivers) start and
park, then fire the timer. After cleanup the caller prints 1 and
returns `.err(.expired)`. The transaction stays on its original task.
Whether the driver can continue that transaction depends on what the
cancelled operation did. Expiry cannot undo a completed write.

**Reject** replacing the query with `par let user = findUser(id, in: tx)`
and `return user`. The explicit child would share the caller's
task-local transaction. The timeout leaves ordinary isolation checks
in force.

### Cancellation and cleanup

The first outcome published wins. The body and timer atomically
claim the same pending slot. The body publishes either success or
an operation error and disarms the timer. If the timer wins, it
immediately requests cancellation of the timed body and its children.
Interrupt the body at its next cooperative check, including a parked
wait. Unwind to this timeout, drain its children and resume the caller
with `.err(.expired)`. A late callback or body cannot change the winner.

Each nested timeout handles only its own expiry. An inner expiry
returns to the outer body, which can handle it and continue. If the
outer timer wins while the inner body is waiting, clean up inside
out and deliver expiry at the outer boundary. The inner timeout
cannot turn an outer interruption into a local result.

For a 250 ms timeout, suppose the body publishes at 253 ms and the
timer callback runs at 258 ms. Keep the body's result. There is no
clock check on completion. An upstream timeout published first still
counts as `.err(.operation(reason))`.

Drain the scope before returning either outcome. Cleanup can run past
the deadline without changing the winner. Ancestor cancellation
still propagates during the drain. A [blocked foreign call](workers.md)
can delay return indefinitely.

## Circuit Breaker

Avoid repeatedly calling a failing service.

```finch
let result = breaker.withAdmission {
    fetchProfile(id)
}
```

After a failure threshold, refuse new work during a cooldown.
Once it ends, admit one recovery probe. The breaker library uses a
single semaphore permit for that branch of `withAdmission`.

```finch
let attempt = recovery.tryWithPermit {
    probeIfStillDue(work)
}
guard let attempt else { return .err(.open) }
return attempt
```

The [permit helper](sync.md#semaphore-handoff) owns cleanup. A busy
gate yields `nil`. An admitted failure yields `.some(.err(...))`.
Keep outcome classification in the body. A cancelled request
frees its slot without counting as a remote failure. Rejecting a second
probe must leave the first permit alone. Test the
[generation check](scoped.md#a-circuit-breaker-in-pure-finch) against
a late success. The breaker library owns the admission policy.

## Bulkhead

Keep slow exports from taking every database connection.

```finch
let interactive = Pool(capacity: 12)
let exports = Pool(capacity: 2)
let api = Reports(pool: interactive)
let worker = Exporter(pool: exports)
```

Assume lazy connection setup. When both export checkouts are
held, a third export waits. The interactive pool still has its own
capacity. The database must also have enough capacity to honor
those separate budgets. Retained [checkout aliases](patterns-concurrency.md#object-pool)
can exhaust either pool independently.

## Rate Limiter

Check a request against a token bucket using a monotonic clock.

```finch
enum Admission {
    case allowed
    case rateLimited
}

func admit(_ state: Mutex<Bucket>, now: Int) -> Admission {
    return state.withLock { old in
        let bucket = old.refilled(at: now)
        if bucket.tokens == 0 { return (bucket, .rateLimited) }
        let next = bucket.copy(tokens: bucket.tokens - 1)
        return (next, .allowed)
    }
}
```

Sample the clock before entering the lock. Clamp stale samples to the
last refill time and cap the burst size. With one token and the same
timestamp, two callers receive one `.allowed` and one `.rateLimited`.
Both branches store the [replacement](sync.md#snapshot-under-a-lock)
so the bucket keeps any refill accounting even on denial.

## Idempotent Consumer

Handle an event delivered twice after a lost acknowledgement.

```finch
func applyOnce(_ event: Event, db: Database) -> Result<Void, DbError> {
    let tx = db.begin()?
    if tx.insertIfAbsent(event.id)? {
        tx.apply(event)?
    }
    return tx.commit()
}
```

Require a unique event ID enforced by storage. Acknowledge delivery
only after commit. Crash before commit and replay, then repeat after
commit. Only the first committed delivery changes the database.
External effects need their own deduplication policy.

## Transactional Outbox

Persist an order and the event a relay should send.

```finch
let tx = db.begin()?
tx.save(order)?
tx.enqueue(order.placedEvent())?
tx.commit()?
```

Both writes must use the same durable transaction. A supervised relay
publishes committed events and records delivery. Crash after publish
but before recording success. Consumers must tolerate another delivery.
See the [outbox pattern](https://microservices.io/patterns/data/transactional-outbox.html).

## Saga

Record the next step of a workflow as data.

```finch
let tx = db.begin()?
tx.setStage(order.id, stage: .compensating)?
tx.enqueue(ReleaseStock(orderID: order.id, stepID: reservation.id))?
tx.commit()?
```

Assume a payment failed after reservation. Commit the transition and
the release request together. Reuse the same reservation ID on every
retry so inventory can deduplicate the release. A cancelled task can
skip ordinary error handling and a destructor cannot perform remote
rollback. Test recovery on both sides of each commit.

## Dead Letter Queue

Save an invalid message and its failure reason before
acknowledging delivery.

```finch
match decode(message.body) {
    case let .ok(event) => applyOnce(event, db: db)?
    case let .err(reason) => quarantine(message, reason: reason)?
}
message.ack()?
```

Assume error types have been mapped to one handler error. Only permanent
decoding errors belong here. If quarantine fails, leave the delivery
unacknowledged. Deduplicate quarantine by message ID on redelivery.

## Request Reply

Ask an inventory service for a typed reply.

```finch
let response = inventory.call { stock in stock.available(sku) }
match response {
    case let .ok(count) => showCount(count)
    case let .err(reason) => showUnavailable(reason)
}
```

Assume `inventory` is a running `Service<Inventory>` and `sku` is
shareable. Each call gets a [private reply slot](sync.md#one-reply-slot-per-service-call).
Cancel one waiter and complete its request late. Its reply must never
wake a newer caller or be mistaken for the newer response.

## Competing Consumers

Scale job handling while retaining redelivery on failure.

```finch
subscription.deliveries().parEach(limit: 8) { delivery in
    match process(delivery.job) {
        case .ok(_) => delivery.acknowledge()
        case let .err(reason) => delivery.retry(reason)
    }
}
```

Assume these completion methods handle transport errors internally
and each worker receives exclusive access to its delivery. A crash
before acknowledgement can cause redelivery. Keep job effects idempotent.
The durable broker supplies persistence beyond the task scope.
