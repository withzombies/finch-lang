# Reliable services and messaging

A payment service can commit a change and lose the reply. Retrying
may repeat the charge. A [timeout](#timeout) limits how long the
caller wants to wait. An [idempotent consumer](#idempotent-consumer)
decides which deliveries may change stored state. An [outbox](#transactional-outbox)
keeps the record of work to publish alongside the change.

Each example identifies what Finch can enforce locally and what the
database, broker or upstream service must guarantee.

## Cache Aside

Keep the ordinary read path short.

```finch
func profile(_ id: Int) -> Result<Profile, StoreError> {
    if let hit = cache.find(id) { return .ok(hit) }
    let value = store.load(id)?
    cache.insert(value, for: id)
    return .ok(value)
}
```

A cache hit skips storage. A failed load leaves this request with
nothing to insert. Expiry and invalidation belong to the cache.
For overlapping misses, [Single Flight](patterns-concurrency.md#single-flight)
lets readers share a pending lookup without retaining completed values.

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
A write with an unknown outcome needs its own replay policy.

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

### Cancellation and cleanup

The first outcome published wins. The body and timer atomically
claim the same pending slot. The body publishes either success or
an operation error and disarms the timer. If the timer wins, it
immediately requests cancellation of the child scope and the caller
gets `.err(.expired)`. A late callback or body cannot change the winner.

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
