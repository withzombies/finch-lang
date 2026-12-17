# Locks, mailboxes, and resource leases

*Library and runtime design from exchanges 19–21, 28–30, 59, and 61.*
A good first concurrency library needs a way to protect short updates,
a way to transfer exclusive resources, and a way to stop their owners.

## Scoped synchronization

Keep [`scoped(acquire:)`](scoped.md#acquiring-a-resource) inside the
library. Each helper owns its acquisition and exit action. Callers
never manage the underlying lock or permit.

| Call | What the caller gets | What the library owes |
| --- | --- | --- |
| `state.read()` | A snapshot of the current value | Copy under the lock and release it. |
| `state.update { old in ... }` | The previous value | Install the closure's result under the same lock. |
| `state.withLock { old in ... }` | The reply from `(replacement, reply)` | Install the replacement before unlocking. |
| [`sync.withLocks`](sync.md#locking-several-mutexes) | One reply for 2–10 mutexes, such as the `Transfer` enum | Install all replacements before releasing any mutex. |
| `gate.withPermit { ... }` | The body's result after waiting for capacity | Return one permit on exit. |
| `gate.tryWithPermit { ... }` | `nil` if busy, otherwise `.some` of the body's result | Return a permit only if admitted. |

For example, limit concurrent requests, then update a shared counter.

```finch
let page = gate.withPermit {
    fetchPage(id)
}?

_ = completed.update { old in old + 1 }
```

The request may park while holding its permit. The permit is back
before the outer `?` inspects the result. Only successful calls that
reach the counter update can increment it. Keep the lock short.
**Reject** calling a private `gate.release()` or `state.unlock()` from
application code. An alias of a handle gives no right to release a
different operation's grant.

## The mutex owns its data

**Decision.** `Mutex<T>` owns its protected value. Constructing
`Mutex(initial)` installs a value snapshot. Copies of the handle refer
to the same synchronized storage. Start with `T: Send`. For a
task-local class, use a [service owner](state.md#a-service-with-a-private-owner).

```finch
pub func read() -> T
pub func update(_ transform: (T) -> T) -> T
pub func withLock<R>(_ work: (T) -> (T, R)) -> R
```

All three acquire the same mutex. Arm the [unlock action](resources.md#strict-lifetimes-belong-to-operations)
before any user code runs. Invoke a supplied closure once on the calling
task when admitted. Never retry the closure on contention. No operation
exposes the protected slot. Release the lock before returning.

```finch
let count = Mutex(10)
let alias = count
let before = count.read()
let previous = alias.update { value in value + 1 }
let after = count.read()
```

With no other callers, `before` and `previous` are both 10. `after` is
11. Under contention, `previous` is exactly the value that this update
replaced. Either separate read could observe a different value.
Two increments starting at 10 return 10 and 11 in some order and
leave 12. A separate read followed by a write based on that stale
snapshot could lose an increment.

**Reject** `count.update { value in value += 1 }`. The parameter is an
immutable snapshot. Return the replacement as an expression. A caller
that keeps a previous array alive may increase copy-on-write costs.

## Snapshot under a lock

Use `withLock` when the caller needs a different reply. The closure
returns `(replacement, reply)`. The mutex stores the first element and
returns only the second to the caller. Use a domain enum for decisions
like [reserving a seat](patterns-concurrency.md#monitor) or
[admitting a request](patterns-reliability.md#rate-limiter).
Other replies can be a removed item, a batch or a `Result`.

```finch
func flush(state: Mutex<Metrics>, sink: Sink) -> Result<Void, WriteError> {
    let batch = state.withLock { metrics in
        (metrics.copy(recentPaths: []), metrics.recentPaths)
    }
    return sink.write(batch)
}
```

Here `Metrics` is a struct in the same module. The mutex stores the
updated metrics. The caller receives the old paths and writes them to
the sink after unlocking. Returning only the batch can avoid keeping
the entire previous value alive.

The sample removes the batch before transmission. A failed write can
lose metrics. A reliable variant would keep a pending batch until
acknowledged and use an idempotent sink.

For both `update` and `withLock`, observing cancellation before
installation leaves the original value in place. Once installed, the
replacement survives cancellation even if the caller never receives
the reply. For `withLock`, an `.err` or a denial in the reply still
installs the first element. Return the original snapshot to leave the
state unchanged. External effects, including writes to captured
variables, survive either outcome.

## Task-owned mutual exclusion

Use a task identifier for the owner and a queue of registered waiters.
On the uncontended path acquire with a synchronized transition from free
to owned. On contention, under the queue lock recheck ownership before
joining the wait queue. Park through the normal [handshake](scheduler.md).
A release either marks the mutex free or hands ownership directly to
one registered waiter and wakes it. Publish protected writes before
making the next owner runnable. Never park holding the queue lock.

Keep the wait cancellable. Under the queue lock, a cancelled waiter
either withdraws before handoff or becomes responsible for the lock.
On the latter path, deliver the grant even if cancellation is pending.
Use [scoped acquisition](scoped.md#acquiring-a-resource) inside the
mutex. The grant must reach armed cleanup without a cancellation poll
between them. Then a pending cancellation unlocks without entering the
body. Apply the same rule to a timeout racing a direct handoff.

The library can implement `update` with `withLock` by returning
`(transform(old), old)` from its closure. A read needs only the
snapshot. All three use the same acquisition and cleanup sequence.
Here is the body of `withLock`.

```finch
return scoped(acquire: self.acquire) {
    let (replacement, reply) = work(self.snapshot())
    self.install(replacement)
    return reply
} onExit: {
    self.unlock()
}
```

Keep `acquire`, `snapshot`, `install` and `unlock` private.
Install the replacement in one non-parking step in the body.
Use the [audited runtime rule](scoped.md#what-the-runtime-can-do-during-cleanup)
for unlock. It may contend for the internal queue lock. Keep the
handoff work bounded once inside, with no scan of an arbitrary
backlog of cancelled waiters. Unlink withdrawn waiters on cancellation.
The exit action only unlocks. Mask cancellation during the short
handoff and mandatory cleanup. Test cancellation on both sides
of handoff and verify the next waiter can acquire exactly once.

## Locking several mutexes

**Decision.** Import `sync` and pass **2 through 10 distinct mutexes**
to `sync.withLocks`. Each can protect a different shareable type.
For one mutex use `withLock`. Ten is the initial standard library limit.

Provide nine fixed signatures. The [ordered argument labels](calls.md#a-function-name-includes-its-labels)
include each unlabeled position, so the argument count selects a
declaration before the compiler checks the closure. These are the
first two signatures.

```finch
pub func withLocks<A: Send, B: Send, R>(
    _ a: Mutex<A>, _ b: Mutex<B>,
    _ work: (A, B) -> ((A, B), R)
) -> R

pub func withLocks<A: Send, B: Send, C: Send, R>(
    _ a: Mutex<A>, _ b: Mutex<B>, _ c: Mutex<C>,
    _ work: (A, B, C) -> ((A, B, C), R)
) -> R
```

For each additional mutex, add one type parameter bounded by `Send`,
one argument, one snapshot and one replacement in the same position.
Each declaration takes one trailing closure and returns one reply.
For a decision, use a domain enum as `R`. In `moveOne` the closure
returns `((Int, Int), Transfer)` and `sync.withLocks` returns `Transfer`.
**Reject** one or eleven mutexes, a collection argument or a closure
that returns too few replacements. No variadic generics are needed.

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

Starting at 1 and 4, the first move returns `.moved` and leaves 0 and 5.
A second move returns `.empty` and preserves both counts. The closure
receives the snapshots in argument order and returns the replacements
in that same order. **Reject** `return ((from, to), false)` in
`moveOne`. The declared result requires a `Transfer` case. The library
installs the replacements in both branches. The `.empty` branch
preserves the counts by returning their original values.

A third mutex can protect a different type. Here the transfer and its
in-memory log entry become visible together.

```finch
func moveAndRecord(_ source: Mutex<Int>, to destination: Mutex<Int>,
                   log: Mutex<[String]>) -> Transfer {
    return sync.withLocks(source, destination, log) { from, to, entries in
        if from == 0 { return ((from, to, entries), .empty) }
        let updated = entries.appending("Moved one item")
        return ((from - 1, to + 1, updated), .moved)
    }
}
```

Use the two-mutex form to read a consistent snapshot too. Returning
`((a, b), (a, b))` keeps both values and gives the caller the pair.
Separate `read()` calls can straddle a transfer. When two values always
change together, a single `Mutex<Inventory>` is often simpler.

### Acquisition and cancellation

1. Check all underlying mutex identities before acquiring the first
   lock. **Reject** duplicate identities, including copied handles,
   and recursive acquisition of any mutex the task already owns.
   Retain the handles and remember each original argument position.
2. Sort by a stable total order shared across all calls and argument
   counts. This keeps even overlapping sets in the same order.
   Acquire one lock at a time. Arm [cleanup](scoped.md#what-the-compiler-and-runtime-supply)
   for each grant before observing cancellation. Every wait remains
   cancellable. If handoff wins a race with cancellation, include the
   new grant in cleanup. Release exactly the acquired locks in reverse
   order and skip the closure on cancellation during acquisition.
3. Once all locks are held, take the snapshots in argument order and
   invoke the closure once on the caller's task. Prepare every
   replacement before changing any slot. Cancellation observed before
   installation leaves all protected slots unchanged. External effects
   still stand.
4. Install the full set before unlocking any mutex. Keep this step
   short, with no user code, parking or cancellation polls between
   stores. Release all grants in reverse acquisition order. Cancellation
   after installation preserves all changes even if the caller never
   receives the reply.

## Suspension while holding a mutex

**Decision.** The bodies of `update`, `withLock` and `sync.withLocks`
may suspend, directly or through helpers. Use the same rules for I/O,
timers, service calls, joins and nested lock acquisition. A possible
suspension emits no compiler warning. An actual park leaves the locks
with the owning task until it resumes and finishes or runs cleanup.
The runtime never unlocks and retries the closure on resume.

```finch
let message = cache.withLock { current in
    let fresh = readFromSocket()
    return (current.appending(fresh), fresh)
}
```

Assume the cache holds a list of messages and the read waits for one
message. A second task reading the cache waits for the owner to unlock.
Other runnable tasks can use the worker. If cancellation interrupts the
read, cleanup unlocks and the cache keeps its previous value. A socket
read that already consumed bytes cannot be undone.

Keep long waits outside the lock when possible. A [foreign call](workers.md)
that never returns can keep a lock indefinitely even when queued work
moves to another worker. Mandatory [exit actions](scoped.md#what-the-runtime-can-do-during-cleanup)
cannot park. An internal queue lock holder must be able to finish
without waiting for the worker trying to unlock.

### Locks further down the call chain

```finch
func currentLimit(_ limits: Mutex<Int>) -> Int {
    limits.read()
}

func clamp(_ count: Mutex<Int>, limits: Mutex<Int>) {
    _ = count.update { old in
        let limit = currentLimit(limits)
        if old > limit { return limit }
        return old
    }
}
```

For distinct mutexes, accept this code whether the inner read waits
or completes immediately. A concurrent change to `limits` after the
read can make the limit stale. Use `withLocks` when the limit must
remain fixed through installation.

`withLocks` orders only the mutexes passed to a single call. A task
holding `count` and waiting for `limits` can still deadlock with one
holding `limits` and waiting for `count`. An inner update that finishes
before an outer cancellation also keeps its own changes.

### Debugging a stalled task

**Runtime design.** Include held mutexes and current waits in a debug
task dump. Identify the owner by task ID across worker switches. Show
the lock ID, acquisition site, elapsed hold time, waiter count and
oldest wait. Follow the owner to the call where it parked. An example
dump for a slow cache refresh might read as follows.

```text
task 18  waiting 420 ms for mutex 7 at dashboard.finch:52
mutex 7  held 630 ms by task 4 at cache.finch:18, 3 waiters
task 4   parked 510 ms on socket read at client.finch:91
         called from refresh at cache.finch:19
```

Report long holds and contention using configurable thresholds. A slow
socket alone gives no evidence of a cycle. When a task waits for a
mutex, follow the owner and its next wait. For a confirmed cycle, show
each task, lock and source site in order, including the closing edge.
Recheck ownership and [wait generations](scheduler.md#the-dangerous-interval-before-sleep)
before reporting. Retire stale edges on cancellation, handoff or wake.
Report a recursive acquisition immediately with both acquisition sites.

Keep diagnostics observational. Never release a lock, cancel a task
or turn a long wait into a failure based on elapsed time. A cycle
check confined to mutexes can miss dependencies through services or
child joins. Include those wait reasons in the dump even when no
cycle can be established.

## Semaphore handoff

Use the same [handoff rule](scoped.md#cancelled-after-a-grant-but-before-resuming)
as a mutex for a waiting `withPermit`. Withdrawing from the
queue owes nothing. A committed grant must be returned once, even if
cancellation skips the body. A release can grant the permit directly
to a queued waiter or increase available capacity. Never do both.
Count each grant in transit once when checking capacity. Permit
release follows the same [internal synchronization rule](scoped.md#what-the-runtime-can-do-during-cleanup)
as mutex unlock.

[`tryWithPermit`](scoped.md#fallible-acquisition) makes one immediate
attempt. If busy it skips the user's work. The internal exit action
sees `.busy` and releases nothing.
A cancelled wait propagates cancellation. It cannot look like a busy
gate. Neither helper holds the queue lock while running the body.

Keep the work inside the permit's lifetime. Wrapping only a call to
`scope.spawn` releases capacity as soon as that call returns. To bound
work from a listener use [bounded iteration](flows.md#a-server-with-backpressure),
which owns capacity until each admitted child finishes.

## Checking out a connection

**Decision.** Use `pool.checkout()?` to obtain a connection. The
shareable pool manages capacity. The returned `Connection` is a
task-local ARC class representing one checkout. Copies, bound methods,
transactions and saved closures can keep it alive. The final strong
release returns or retires the underlying driver connection exactly once.

For an independent query, a library can keep checkout inside a method
that returns ordinary data. Here is the database adapter for the
[report service](request.md).

```finch
impl Pool {
    pub func previousScore(for id: Int) -> Result<Int?, DbError> {
        let connection = self.checkout()?
        return connection.previousScore(for: id)
    }
}

let previous = pool.previousScore(for: id)?
```

The integer result retains no connection. No other reference survives
this method, so final release starts return or retirement.
Two independent calls can use different connections. If two operations
need the same session, make that dependency visible.

```finch
let connection = pool.checkout()?
let header = connection.header(for: id)?
let body = connection.body(for: id)?
```

A helper that needs the same session takes the connection as a
parameter. An [active transaction](patterns-application.md#unit-of-work)
holds a strong reference of its own. The caller can return the handle
or keep it in a struct without a special lifetime rule. The private
driver connection never leaves the wrapper through the public API.

A callback around checkout would release only the helper's reference.
It could never promise immediate reuse if the callback saved an alias.
Use ordinary calls instead. [Scoped cleanup](scoped.md) still makes
sense for a lock acquisition or permit that must end with an operation.

## One query across three receivers

A database library can put the common query behavior in a
[default trait method](traits.md#default-trait-methods). In this
example `query` materializes decoded rows. Assume the library supplies
`Decode`, `DbValue` and `DbError`. The example needs no automatic
decoder synthesis.

```finch
pub trait Queryable {
    func query<T: Decode>(_ sql: String, parameters: [DbValue])
        -> Result<[T], DbError>

    func queryOne<T: Decode>(_ sql: String, parameters: [DbValue])
        -> Result<T?, DbError> {
        let rows: [T] = self.query(sql, parameters: parameters)?
        if rows.count == 0 { return .ok(nil) }
        if rows.count > 1 { return .err(.tooManyRows) }
        return .ok(.some(rows[0]))
    }
}
```

Each receiver supplies just the execution step.

```finch
impl Queryable for Database {
    func query<T: Decode>(_ sql: String, parameters: [DbValue])
        -> Result<[T], DbError> {
        let connection = self.pool.checkout()?
        return connection.query(sql, parameters: parameters)
    }
}

impl Queryable for Connection {
    func query<T: Decode>(_ sql: String, parameters: [DbValue])
        -> Result<[T], DbError> {
        self.driver.query(sql, parameters: parameters)
    }
}

impl Queryable for Transaction {
    func query<T: Decode>(_ sql: String, parameters: [DbValue])
        -> Result<[T], DbError> {
        self.checkActive()?
        return self.connection.query(sql, parameters: parameters)
    }
}
```

Assume a transaction runs on its retained session and
`checkActive()` returns `Result<Void, DbError>`. A finished transaction
fails before touching the driver. Keep each application query in a
single generic function.

```finch
func findUser<D: Queryable>(_ id: Int, in db: D) -> Result<User?, DbError> {
    db.queryOne("SELECT * FROM users WHERE id = ?", parameters: [.integer(id)])
}

let user = findUser(id, in: db)?
let connection = pool.checkout()?
let sameSession = findUser(id, in: connection)?
let tx = connection.begin()?
let inside = findUser(id, in: tx)?
tx.commit()?
```

The expected result fixes `T` to `User`, which must implement `Decode`.
Only the first lookup requests a fresh checkout. A transaction that
opened another connection here could miss its own uncommitted changes.
Test the last lookup against a change visible only on that session.

The default materializes all rows. A driver can replace `queryOne`
inside its `impl Queryable` block to avoid building the array. Preserve
the same zero, one and many row outcomes, errors and cleanup contract.
Test a decoding failure in the third row. The default propagates that
error before checking the row count, so an early stop at row two
could change the result.

## One reply slot per service call

**Implementation proposal.** A [`Service<State>`](state.md#a-service-with-a-private-owner)
queues closures with different result types. Give each mailbox entry
one internal operation on `State` that returns `Void`. The entry owns
the submitted work and a producer for a typed reply slot. It evaluates
`work(state)` on the owner and completes its own slot with that result.
Only the corresponding caller holds the receiving end. The queue can
use a common entry representation while each producer retains its
concrete `R`.

1. Reserve space in the bounded mailbox. Park cancellably on a full
   queue. On withdrawal before admission, release the pending work.
2. Publish the owned captures using the [handoff rules](handoff.md).
   The caller waits on the reply slot using the usual
   [park handshake](scheduler.md). A fast reply can arrive before
   the caller parks. The slot must outlive both participants' uses.
3. Serialize withdrawal and dispatch. If withdrawal wins, skip the
   work. If dispatch wins, the owner may finish even after the caller
   stops waiting. Never retain a pointer to an abandoned stack frame.
4. Let reply publication, cancellation and shutdown compete for a single
   terminal outcome for that wait. Wake a parked caller once. Release
   an unclaimed reply exactly once. Do not reuse a slot while an old
   producer can still write to it.
5. On scope exit, close admission. Serialize shutdown with dispatch
   and reply publication. For each wait shutdown wins, publish
   [`.closed` before dispatch or `.outcomeUnknown` after it](state.md#did-the-service-run-my-request).
   Preserve an already published reply. Wake capacity and reply
   waiters, retire queued closures and cancel the owner. The owner
   releases its state during cleanup. Join it before leaving the scope.

A synchronous call back into the same service must fail before waiting
for capacity. Only the owner can execute the new call.
No mailbox lock may be held while running user code or parking.

## A mailbox as an actor

The pool below uses an internal mailbox with exclusive transfer.
Public `Service.call` requires `R: Send`, so it cannot return the
task-local driver connection directly.

A pool manager is a single supervised task owning an idle list. Its
clients share a request channel. Each checkout supplies a one-shot
reply slot capable of carrying a `sending DriverConnection`. Only the
manager mutates the list. Give the client a fresh `Connection` wrapper
for each checkout, even when the driver connection is reused. The pool
tracks outstanding grants without retaining the public wrapper itself.

| Event | Ownership decision |
| --- | --- |
| Checkout while empty | Queue the reply endpoint, subject to a bound. |
| Borrower cancels before pairing | Retire its request and skip it during dispatch. |
| Pair commits | The reply slot owns the connection. The manager can no longer use it. |
| Borrower cancels after pairing | Adopt and return or close the connection even if user code never ran. |
| A query ends or is cancelled | Release the operation's references. A surviving alias keeps the checkout. |
| Last strong reference to the wrapper disappears | Detach the driver connection and return or retire it through its reserved slot. |
| Pool shutdown | Close admission, wake waiters, and close idle resources. Route late returns to retirement. |

A general consuming send that destroys a rejected value is awkward
for checkout. Reserve a live reply slot before moving the connection
or use an operation returning a rejected payload. Define an explicit
close fallback if the pool has already stopped. A final release must
not block on a full channel during cancellation. One approach reserves
a return slot for each issued lease and lets the manager process it
later. A connection needing rollback remains unavailable until cleanup
succeeds or the manager discards it. Never make shutdown wait for the
last reference held by the task requesting shutdown. Keep a safe return
path alive for outstanding leases after admission closes.

**Capacity test.** Start with a pool of one. Hold a checked-out
connection in a returned closure, then start a second checkout in a
separate task. The second task must wait. Invoke the closure and verify
it still uses the first session. Drop the last reference and expect
one return, then a fresh wrapper for the waiting task. Cancel a waiter
and repeat with pool shutdown racing the last return.

A task that holds the only connection and waits for another can block
itself. Pass the existing connection down the call chain instead.
Retained aliases and cycles can exhaust the pool. Diagnostics can show
outstanding checkouts and their age. Never reclaim a live connection
to make another caller progress.
