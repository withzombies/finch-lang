# Shared application state

**Decision.** Prefer passing dependencies as ordinary arguments or
fields. When a value really belongs to the whole process, declare a
module `let`. Every task sees the same binding, including tasks inside
nested `withScope` calls. A module cannot declare `var`.

Allow immutable constants. For state that can change, allow only
atomics and `Service` handles at module scope. Require [`Send`](markers.md)
throughout. Being shareable alone does not qualify a value for global
storage. Keep the initial rule easy to check by accepting constant
expressions and direct, infallible standard library constructors for
these two kinds of handles. Identify them by declaration identity.

```finch
let limit = 100
let requests = Atomic(0)
let profiles = Service<ProfileCache>()
```

**Reject** a module `let cache = ProfileCache()` because a class is
task-local. **Reject** a module `let seats = Mutex(20)` even though
this mutex is safe to share. Create it at startup and pass it to the
code that needs it. Hiding it in a struct cannot bypass the initializer
rule. A [mutex](sync.md#the-mutex-owns-its-data) remains useful for
explicitly shared state.

Initialize each module binding once before application code runs.
Reject cycles, I/O, fallible setup and task creation in initializers.
Starting a service is an explicit operation. Drain the root task's
children before releasing module storage.

## A singleton for short updates

**Decision.** Use `add(_:)` for the new total and `fetchAdd(_:)`
for the previous value. Each call performs one atomic addition on
a shared `Atomic<Int>` handle and returns an `Int`. Use `read()`
for a snapshot.

```finch
// metrics/counter.finch
let total = Atomic(0)

pub func recordRequest() -> Int {
    total.add(1)
}
```

The first two calls to `add(1)` return 1 and 2 in some order.
Each caller gets the total immediately after its own update, even
if another task changes the counter before the caller resumes.

A worker claiming a batch of four slots uses the previous value
directly as its starting offset.

```finch
let nextSlot = Atomic(0)

func claimFour() -> Int {
    nextSlot.fetchAdd(4)
}
```

The first worker owns slots 0 through 3. The next owns 4 through 7.
A separate `read()` before either addition could give both workers
the same starting slot. A read afterward could observe a later claim.

### What should atomic addition return?

```finch
// Methods on Atomic<Int>
pub func read() -> Int
pub func add(_ delta: Int) -> Int
pub func fetchAdd(_ delta: Int) -> Int
```

Each row starts with a fresh `Atomic(10)`.

| Call | Returned `Int` | Stored value |
| --- | ---: | ---: |
| `count.add(4)` | 14 | 14 |
| `count.fetchAdd(4)` | 10 | 14 |
| `count.read()` | 10 | 10 |

If both values matter, make one call and use the same delta locally.

```finch
let count = Atomic(10)
let delta = 4
let after = count.add(delta)
let before = after - delta
assert(before == 10 && after == 14)
```

Calling `fetchAdd(delta)` after `add(delta)` would add twice. A later
`read()` could observe another task's update. A negative delta
subtracts. Use `_ = count.add(1)` to discard the result. **Reject**
`count.add(4).oldValue`. The result is already an `Int`. See the
[comparison with Go, Rust and Swift](comparisons.md#atomic-counter-results).

All public atomic operations follow the same
[sequentially consistent order](parallel.md#what-other-tasks-can-observe).
Follow [checked arithmetic](everyday.md#integer-arithmetic) in every
build. Trap on overflow before publishing a wrapped value. A runtime
can compute the checked sum and use compare-and-exchange, retrying
with the latest value if another task won. From the successful
attempt, `add` returns the sum and `fetchAdd` returns the value it
replaced. Measure contention. The API makes no lock-free progress
guarantee.

**Reject** `total.update { n in n + 1 }`. A retry could repeat user
effects. Use [`Mutex.update`](sync.md#the-mutex-owns-its-data) for a
closure that must run once. That method returns the old value. For
a decision involving multiple fields, protect them together.

## One root, many independent instances

Separate application roots would let two tests or embedded applications
use the same module name to reach different counters. That would make
the meaning of `metrics.recordRequest()` depend on the caller's root.
Finch starts with one [root task](tasks.md) and ordinary process-wide
module storage. A task switching workers keeps the same counter.

For two servers with independent metrics, construct two instances in
the same scope. Pass each server its own value.

```finch
struct Metrics {
    let requests: Atomic<Int>
}

impl Metrics {
    func recordRequest() -> Int {
        self.requests.add(1)
    }
}

let first = Metrics(requests: Atomic(0))
let second = Metrics(requests: Atomic(0))
let alias = first
let a = first.recordRequest()
let b = alias.recordRequest()
let c = second.recordRequest()
assert(a == 1 && b == 2 && c == 1)
```

Copies share a handle. Each `Atomic(0)` creates a fresh counter.
Tests that require a fresh process-wide binding can run in separate
processes. Resetting a global in one parallel test can disrupt another.

## A service with a private owner

**Decision.** Use one standard library type, `Service<State>`, for
actor-style isolation. Its handle identifies a bounded mailbox.
The supervised green thread that reads the mailbox creates the state
and executes each submitted closure against it.

```finch
let profiles = Service<ProfileCache>()
let ready: Result<Void, StartupError<Never>> =
    app.serve(profiles) { .ok(ProfileCache()) }
ready?
let saved = profiles.call { cache in cache.lookup(for: 42) }
```

Creating the handle starts no task. `serve` starts one child, runs
the factory there and waits for readiness. Assume the cache starts
empty and lookup returns `Profile?`. In a function that propagates
`StartupError<Never>`, `ready?` continues only after startup
succeeds. The first lookup then returns `.ok(nil)`.

### One startup contract

Every factory returns `Result<State, E>`. The standard library exposes
one method on `Scope` and reports both startup failures in one enum.

```finch
pub enum StartupError<E> {
    case service(ServiceError)
    case initialization(E)
}

pub func serve<State, E: Send>(_ service: Service<State>,
                               _ makeState: () -> Result<State, E>)
    -> Result<Void, StartupError<E>>
```

The cache factory returns `.ok(ProfileCache())`. The type of `ready`
sets `E` to [`Never`](values.md#never-has-no-cases), so this factory
cannot report an initialization error. The library returns `.ok(())`
to the caller once the service is ready. A duplicate start still
returns `.err(.service(reason))` without running the factory.

A [database factory](state.md#fallible-startup) can return
`Connection.open(url)` directly. It already produces a result.

The owner keeps `State` on its own task. Only the factory's error
needs to cross back on failure. A single `?` on `serve` propagates
either failure. The library constructs the appropriate enum case
explicitly. This leaves ordinary [service calls](state.md#domain-failures)
free to return any shareable reply.

```finch
pub func call<R: Send>(_ work: (State) -> R) -> Result<R, ServiceError>
```

### A process-wide service

Keep the same API for a module binding. Hide the handle so clients
can only submit work through operations the module exports.

```finch
// profiles/service.finch
let owner = Service<ProfileCache>()

pub func start(in scope: Scope) -> Result<Void, StartupError<Never>> {
    scope.serve(owner) { .ok(ProfileCache()) }
}

pub func lookup(for id: Int) -> Result<Profile?, ServiceError> {
    owner.call { cache in cache.lookup(for: id) }
}
```

```finch
// Application startup
import profiles

func run() -> Result<Void, AppError> {
    return withScope { app in
        profiles.start(in: app).mapError { reason in AppError.startup(reason) }?
        return serveRequests()
    }
}
```

Assume `serveRequests` returns `Result<Void, AppError>` and
`AppError.startup` holds `StartupError<Never>`. Clients can use
`profiles.lookup(for: id)?` wherever they propagate `ServiceError`.
A retained handle cannot keep the owner alive past scope exit.

### Who can call a service?

The handle selects the mailbox. The scope determines how long its
owner can run. Any task with access to the handle can send a request
while it is running. A module function can expose that ability without
exposing the handle. No task needs to search its parent scopes.

| Event | Behavior |
| --- | --- |
| Request before readiness | Return `.err(.unavailable)` immediately. The operation never runs. |
| Start | Claim the handle once. Run the factory on the owner task. Return success once ready. Reject a concurrent second start. |
| Startup fails | Join the failed owner, return the error and allow retry. |
| Caller cancels | Withdraw queued work if possible. After dispatch the owner can finish. Drop a late reply and preserve completed changes. |
| Scope exits | Stop admission, wake waiters, cancel remaining work and join the owner after it cleans up its state. |
| Request after shutdown | Return `.err(.closed)` without running the operation. Retained handles cannot prolong the task. Use a fresh handle for a new lifetime. |

Reject synchronous calls from the owner to itself. Longer dependency
cycles can still deadlock. Shutdown during a blocked foreign call
follows the [worker rules](workers.md).

### Did the service run my request?

**Decision.** Dispatch is the instant the owner claims a request
for execution. Until then, shutdown can guarantee the closure never
runs. Once dispatched, only a delivered reply tells the caller what
the operation reported.

| What wins the [reply slot](sync.md#one-reply-slot-per-service-call)? | Result for a waiting caller |
| --- | --- |
| Shutdown before dispatch, including a wait for capacity | `.err(.closed)`. The operation never runs. |
| Shutdown after dispatch but before reply publication | `.err(.outcomeUnknown)`. The operation may have changed state or may still do so. |
| Reply publication before shutdown | `.ok(reply)`, even if the caller resumes after shutdown. The reply can itself be a domain error. |

Assume `store.createOrder(request)` returns a shareable order ID and
the request carries a stable identifier. The caller lives outside
the service owner's scope.

```finch
let reply = orders.call { store in store.createOrder(request) }
match reply {
    case let .ok(id) => display(id)
    case .err(.outcomeUnknown) => reconcile(request.id)
    case .err(.closed) => reconnect()
    case .err(.unavailable) => retryLater()
}
```

Pause the owner after the order commits. If shutdown wins before
the reply, reconcile the existing request by ID. A blind retry could
create a duplicate. **Reject** deleting the `.outcomeUnknown` arm
without another matching case. The match would be incomplete.

Caller cancellation still propagates as cancellation. If a surrounding
[timeout](patterns-reliability.md#timeout) wins, the caller gets
`.err(.expired)`. Neither outcome proves that a write was skipped.
Use [deduplication](patterns-reliability.md#idempotent-consumer)
when a write might be replayed.

The earlier **service key** proposal looked up a handler through the
caller's enclosing scopes. Two server scopes could bind different
handlers under one module key. That needs inherited registrations,
visibility rules and a failure mode for missing registrations. Passing
distinct handles gives the same servers independent caches and makes
the choice visible at construction.

## One owner, several methods

An actor can expose an ordinary struct as its public API. Here three
types illustrate the [copy rules](values.md).

| Type | What a copy gives you |
| --- | --- |
| `Profile` struct | A snapshot the caller can keep after an update or removal. |
| `ProfileCache` class | Another reference to the same cache, usable only on its owner task. |
| `Profiles` struct | A copy of the service handle. Both handles address the same mailbox. |

The type parameter `State` stays fixed for the life of the service.
Each `call` infers its own `R`. A lookup returns a `Profile?`, an update
returns `Void` and invalidation reports whether an entry existed.

```finch
func makeCache() -> Result<ProfileCache, Never> {
    .ok(ProfileCache())
}

pub struct Profiles {
    let owner: Service<ProfileCache>
}

impl Profiles {
    pub static func start(in scope: Scope)
        -> Result<Profiles, StartupError<Never>> {
        let owner = Service<ProfileCache>()
        scope.serve(owner, makeCache)?
        return .ok(Profiles(owner: owner))
    }

    pub func lookup(for id: Int) -> Result<Profile?, ServiceError> {
        self.owner.call { cache in cache.lookup(for: id) }
    }

    pub func update(_ profile: Profile) -> Result<Void, ServiceError> {
        self.owner.call { cache in cache.update(profile) }
    }

    pub func invalidate(_ id: Int) -> Result<Bool, ServiceError> {
        self.owner.call { cache in cache.invalidate(id) }
    }
}
```

Assume `ProfileCache` is a module-private class, `Profile` is a
shareable public struct and the cache methods have no domain errors.
Here `scope.serve` invokes the factory once on the owner. The scope
keeps responsibility for shutdown after `start` returns.

```finch
func exercise(_ profiles: Profiles, profile: Profile)
    -> Result<Void, ServiceError> {
    let reader = profiles
    profiles.update(profile)?
    let saved = reader.lookup(for: profile.id)?
    let removed = profiles.invalidate(profile.id)?
    assert(removed)
    assert(saved == .some(profile))
    let current = reader.lookup(for: profile.id)?
    assert(current == nil)
    return .ok(())
}
```

Assume an initially empty cache, no other clients and comparable
profiles. The first lookup through `reader` sees the update through
`profiles`. After invalidation, `saved` still holds the profile and
the next lookup returns `nil`. To get an independent cache, call
`Profiles.start(in: scope)` again.

The explicit forwarding methods define which operations
clients can perform. A library that needs a fixed set of messages can
accept an enum in a method and match it inside `call`.

### One call, one decision

```finch
let inserted = owner.call { cache in
    if cache.lookup(for: profile.id) != nil { return false }
    cache.update(profile)
    return true
}?
```

Two callers racing to insert the same missing profile get one `true`
and one `false`. Splitting lookup and update across two calls lets
another operation intervene. Even if a closure parks during I/O, the
owner waits for it to finish before taking the next entry. A slow
operation delays everyone behind it. Serialization provides no rollback
for earlier writes if an operation fails.

A [mutex](sync.md#the-mutex-owns-its-data) runs the closure on the
caller and suits short updates to a shareable value. A service runs
the closure on the owner and can keep a task-local resource open
between calls.

### What crosses the mailbox?

The handle contains a mailbox endpoint. Only the owner holds `State`.
The library must justify sharing the endpoint even when `State` is a
class. Apply the [closure checks](closures.md#compiler-checks) to the
factory and every submitted closure. Their captures must be shareable.
The owner supplies the state argument locally. The return type `R`
is chosen independently at each call.

Ordinary parameter semantics apply. A class argument refers to the
owner's instance, so updates persist. A struct argument is a value
snapshot. Reassigning a local copy cannot replace the owner's state.

```finch
let leaked = owner.call { cache in cache }
```

**Reject** the reply because `ProfileCache` cannot cross tasks. Reject
a returned closure retaining the cache for the same reason. A closure
capturing the caller's task-local database connection also fails,
even when it returns a shareable integer.

**Reject** a captured write to a caller's `var` as well. The owner
can still run the closure after the caller abandons its wait. Check
[forwarding helpers](closures.md#checking-a-forwarding-helper) even
across module boundaries.

The [mailbox implementation](sync.md#one-reply-slot-per-service-call)
keeps the reply type paired with its operation. The caller has no
response enum to unpack and needs no cast.

### Domain failures

**Decision.** Keep `call` generic over its reply. Suppose a database
connection returns `Result<User, DbError>` from `fetchUser(for:)`.
A successful exchange can deliver a failed query, so the complete
reply is `Result<Result<User, DbError>, ServiceError>`. Both `User`
and `DbError` must be shareable. The connection stays on its owner.

Translate the two errors at the application boundary. A database
module can make that decision once for all its operations.

```finch
enum UserError {
    case service(ServiceError)
    case database(DbError)
}

func userResult<T>(_ reply: Result<Result<T, DbError>, ServiceError>)
    -> Result<T, UserError> {
    return match reply {
        case let .ok(.ok(value)) => .ok(value)
        case let .ok(.err(reason)) => .err(.database(reason))
        case let .err(reason) => .err(.service(reason))
    }
}

let database = Service<Connection>()

func fetchUser(for id: Int) -> Result<User, UserError> {
    let reply = database.call { connection in connection.fetchUser(for: id) }
    return userResult(reply)
}
```

A request refused at shutdown yields `.err(.service(.closed))`.
Losing a dispatched reply to shutdown yields `.err(.service(.outcomeUnknown))`. A query failure
yields `.err(.database(reason))` and leaves the service running.
Callers can propagate either failure with `fetchUser(for: id)?` in a
function returning the same error type.

The same policy can use [`mapError`](errors.md#result-methods) in the
body of `userResult`. The first line converts the outer error and
propagates it. The second converts the inner error.

```finch
let query = reply.mapError { reason in UserError.service(reason) }?
return query.mapError { reason in UserError.database(reason) }
```

**Reject** returning the raw reply as `Result<User, UserError>`.
There is no implicit conversion or flattening. In a `par let`
initializer, a single `?` on the raw call observes only service
failure. Use `?` on the wrapper for [immediate sibling cancellation](errors.md#propagation-in-parallel-work)
on either failure.

### Fallible startup

Use the same `serve` method to open the database. Suppose
`Connection.open(url)` returns `Result<Connection, DbError>`. The
factory signature fixes `E` to `DbError`.

```finch
func startDatabase(in scope: Scope, url: String)
    -> Result<Void, StartupError<DbError>> {
    scope.serve(database) { Connection.open(url) }
}
```

| Outcome | Reply | What callers observe |
| --- | --- | --- |
| Handle already claimed | `.err(.service(reason))` | The existing owner is untouched. The new factory never runs. |
| Factory fails | `.err(.initialization(reason))` | No state becomes visible. Clean up and join the failed owner before returning the handle to its initial state for retry. |
| Owner ready | `.ok(())` | Install the state on the owner before admitting calls or acknowledging readiness. |

While opening, a call returns unavailable. Race shutdown against the
transition to ready. If shutdown wins, release any newly opened state
on the owner without accepting work. Cancellation follows the scope's
cleanup path and cannot turn into a database error.

**Reject** `scope.serve(profiles) { ProfileCache() }`. The factory
must explicitly return a result. Also reject a factory error holding
a task-local connection because `E` must satisfy `Send`.

### When the factory cannot fail

The factory and `serve` return different values. The factory gives
the owner its state. The owner keeps that state and acknowledges
readiness to the caller.

| Who returns | Success | Possible failure |
| --- | --- | --- |
| `makeCache() -> Result<ProfileCache, Never>` | `.ok(ProfileCache())` | No error value exists. |
| `scope.serve(owner, makeCache)` | `.ok(())` | `.err(.service(reason))` |
| `scope.serve(database) { Connection.open(url) }` | `.ok(())` | `.err(.service(reason))` or `.err(.initialization(reason))` |

The [named factory](state.md#one-owner-several-methods) supplies its
error type once. Each caller can write `scope.serve(owner, makeCache)?`
when propagating `StartupError<Never>`. A trailing closure can instead
take its error type from the expected result, as in the
[module example](state.md#a-process-wide-service).

### When does startup need an annotation?

Let the [exact error type required by `?`](errors.md#lowering-propagation)
supply the same context as a return type or a binding annotation.

```finch
func startCaches(in scope: Scope, first: Service<ProfileCache>,
                 second: Service<ProfileCache>)
    -> Result<Void, StartupError<Never>> {
    scope.serve(first) { .ok(ProfileCache()) }?
    scope.serve(second) { .ok(ProfileCache()) }?
    return .ok(())
}
```

The first `?` requires `StartupError<E>` to match `StartupError<Never>`,
so `E` is `Never`. The second call works the same way. If both handles
are the same, the second start still returns a service error. Replacing
`Never` with `DbError` in the signature makes both factories return
`Result<ProfileCache, DbError>` even though both bodies only use `.ok`.

Now save the startup result without propagating it.

```finch
let ready = scope.serve(owner) { .ok(ProfileCache()) }
```

The handle fixes `State` to `ProfileCache`. The factory must produce
`Result<ProfileCache, E>`, but `.ok` supplies no value of type `E`.
The bound `E: Send` admits many answers.

**Reject** the unannotated
binding. Point to `.ok` and explain that the factory error type is
unknown. For an infallible factory, suggest either existing spelling
below. Each example is independent.

```finch
let ready: Result<Void, StartupError<Never>> =
    scope.serve(owner) { .ok(ProfileCache()) }
```

```finch
let ready = scope.serve(owner, makeCache)
```
