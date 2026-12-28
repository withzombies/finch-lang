# Scoped cleanup, actors, mutexes, and streams

Real concurrent applications need four reliable building blocks: guaranteed prompt cleanup, isolated stateful services, deadlock-free shared locks, and backpressured event streams. Finch provides all four with ordinary syntax and strong static checks.

## Scoped cleanup with `scoped` / `onExit:`

For a local file, the last file or reader reference releases the
descriptor. When you need a particular end point, first look for a
library method. A mutex has `withLock`, a semaphore has `withPermit`,
and [I/O handles](stdlib/io.md#scoped-resource-helpers) have `use`.
The [resource guide](stdlib/resource-lifetimes.md) covers other owners,
including staged writes, transactions and child processes.

```finch
import io

func handleClient(_ connection: Socket) -> Result<String, IOError> {
    connection.use { socket in
        let line = socket.readLine()?
        socket.writeAll("ok\n")?
        return .ok(line.trimmed())
    }
}
```

Reach for `scoped` when you define your own cleanup rule. Suppose a
server counts all attempts, including cancelled requests. Put the
counter update in one helper so each handler can focus on its reply.

```finch
func countAttempt<T>(_ finished: Atomic<Int>, _ body: () -> T) -> T {
    scoped {
        body()
    } onExit: {
        _ = finished.add(1)
    }
}

func main() {
    let finished = Atomic(0)
    let response: Result<Int, String> = countAttempt(finished) { .err("offline") }
    precondition(response == .err("offline"))
    precondition(finished.read() == 1)
}
```

The `onExit:` block runs once on normal return, early `?` return or
cancellation. Finch arms cleanup **before** it checks whether the body
can start. If a task is cancelled in that gap, `onExit:` still runs.
Put work that cleanup depends on in `acquire:`.

When cleanup depends on a value returned by an acquisition step, use the `acquire:` form:

```finch
# func openHandle() -> Int { 1 }
# func useHandle(_ handle: Int) -> Int { handle * 2 }
# func closeHandle(_ handle: Int) { let _ = handle }
# func demo() {
let result = scoped(acquire: { openHandle() }) { handle in
    useHandle(handle)
} onExit: { handle in
    closeHandle(handle)
}
# let _ = result
# }
```

Every normal return from `acquire:` arms `onExit:` with that exact returned value (even if it is `nil` or `.err(...)`, so libraries inspect and handle refusal explicitly).

### Static checks on `onExit:`

To guarantee that cleanup always completes even during cancellation, the compiler checks `onExit:` bodies transitively:

- Exit actions must be **bounded and infallible**.
- Exit actions **cannot suspend, block on I/O or locks, or spawn child tasks**.
- Calls to unknown dynamic targets inside `onExit:` are rejected at compile time.

Reading a whole stream waits for its source, and a push to a
[`Feeder`](stdlib/streams.md#feedert) can wait for `dedupBy:`. An exit action
can close the feeder:

```finch
import streams

func main() {
    let seen = streams.worklist(seeds: [1]) { item, feeder in
        scoped { item * 2 } onExit: { feeder.close() }
    }
    assert(seen.toArray() == [2])
}
```

**Reject** `Stream.toArray`, `Feeder.push` and `Feeder.pushAll` in an exit
action. Do that work in the body of `scoped`:

```finch,compile_fail
func finish(_ numbers: Stream<Int>) {
    scoped { print("working") } onExit: { _ = numbers.toArray() }
}
```

These checks follow the function selected by the argument labels. Passing
`scoped(_:onExit:)` through a helper or assigning it to a local variable
keeps the same restrictions on its second argument.

```finch
func cleanup(done value: Int) { let _ = value }
func cleanup(busy value: Int) { print(value) }

func finish(_ run: (() -> Void, () -> Void) -> Void) {
    let local = run
    local({ print(1) }, { cleanup(done: 2) })
}

let run: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
finish(run)
```

This prints `1`. The selected exit action performs no I/O.

**Reject** replacing `cleanup(done: 2)` with `cleanup(busy: 2)` selects
the overload that prints. Printing can suspend, so it cannot run on exit.

### Releasing a collection during cleanup

Reading an array's count takes the same amount of work for one item or
a million. Replacing the array can release its last owner. If each item
has a [`Drop` hook](structs-and-classes.md#deterministic-final-cleanup-with-drop),
that single assignment might run a million calls.

```finch
class Shelf<T> { var items: [T] }

func inspect<T>(_ shelf: Shelf<T>) {
    scoped { print("checking") } onExit: { _ = shelf.items.count }
}

func clear(_ shelf: Shelf<Int>) {
    scoped { print("clearing") } onExit: { shelf.items = [] }
}

func main() {
    let shelf = Shelf(items: [1, 2])
    inspect(shelf)
    assert(shelf.items.count == 2)
    clear(shelf)
    assert(shelf.items.isEmpty)
}
```

**Reject** changing the declaration of `clear` to
`func clear<T>(_ shelf: Shelf<T>)`. A caller could choose a type that
runs code on release. Do that work in the body of `scoped` and keep the
exit action bounded.

Hiding the array inside another value has the same risk. For example,
a callback can capture an array of reservations. Replacing the last copy
of that callback would release the entire array. Finch can check a local
callback when it can see every assignment to it.

```finch
func zero() -> Int { 0 }

func finish(_ number: Int) -> Int {
    var current: () -> Int = { number }
    scoped { print(current()) } onExit: { current = zero }
    return current()
}

func main() {
    assert(finish(7) == 0)
}
```

The callback captures only an integer. This prints `7` and returns `0`.
**Reject** moving the same assignment into a generic helper that replaces
a field of type `T` in an exit action. The caller could supply an entire
array as `T`. A field of type `() -> Int` or `any Reader` can hide the same
array. Reading the field still works.

## One turn per actor

[Compare a shared class and an actor](choosing-a-type.md#a-shared-class-for-overlapping-requests)
when only a small part of a slow request needs exclusive access.

When several tasks update the same inventory, make the inventory an
`actor`. Give the actor a method that makes a complete decision.

```finch
actor Flight {
    var remaining: Int
}

impl Flight {
    func reserve() -> Flight? {
        if self.remaining == 0 { return nil }
        self.remaining -= 1
        return .some(self)
    }

    func seatsLeft() -> Int { self.remaining }
}

func book(_ flight: Flight) -> Flight? {
    flight.reserve()
}

func main() {
    let flight = Flight(remaining: 1)
    par let first = book(flight)
    par let second = book(flight)

    let soldA = first.isSome
    let soldB = second.isSome
    precondition(soldA != soldB)
    precondition(flight.seatsLeft() == 0)
}
```

`.some(self)` gives the winner a reference to the flight. The other
caller receives `nil`. Reading `.isSome` tells each desk whether it sold
a seat. Either desk can win, and the test and decrement happen in one
turn. Two separate calls to `seatsLeft` and a hypothetical `decrement`
method would leave a gap for another desk to act.

**Reject** direct access to the stored field, even within the same
module. The client must enter through a method.

```finch,compile_fail
actor Flight { var remaining: Int }
func read(_ flight: Flight) -> Int { flight.remaining }
```

An initializer builds the actor before its first turn. It can read
initialized stored fields and write them through `self`. The actor
reference becomes available when the initializer returns. Start work
that needs the reference after construction.

**Reject** starting a child with `self` during initialization. The child
could change the count while the initializer is still writing it.

```finch,compile_fail
actor Flight { var remaining: Int }
impl Flight {
    init() {
        self.remaining = 1
        par let count = self.seatsLeft()
        self.remaining += 1
        print(count)
    }
    func seatsLeft() -> Int { self.remaining }
}
```

A method can call another method on the same actor in the current
turn. A second name for `self` works too. Here `desk` is still the
current actor, so `claim` can borrow its private seat inventory.

```finch
class Seats { var available: Int }
actor Flight { let seats: Seats }

impl Flight {
    func claim(_ state: Seats) -> Bool {
        if state.available == 0 { return false }
        state.available -= 1
        return true
    }

    func reserve() -> Bool {
        let desk = self
        return desk.claim(self.seats)
    }
}

func main() {
    let inventory = Seats(available: 1)
    let flight = Flight(seats: move inventory)
    precondition(flight.reserve())
    precondition(!flight.reserve())
}
```

If `desk` could refer to a different flight, the compiler would reject
passing `self.seats` across the boundary. That other flight would
receive an alias to mutable state that this flight still owns.

A child task, even one that runs on the parent's worker, has to wait for a new turn.
If the parent also needs that child to finish, neither can proceed.

### When tasks wait for each other

Tasks form a cycle when each one waits for the next: for its actor turn,
for a mutex that it holds or for a child to finish. These waits can be
mixed. Such a cycle never ends by itself. It ends only if one of its tasks
is cancelled, gives up its wait and releases what it holds during cleanup.
Finch looks for a cycle whenever a task starts to wait, and then asks
whether anything could still cancel one of its tasks:

- a `withTimeout`, `withCancellation` or race around the task
- a parent, or a parent's parent, that may leave its scope by returning
  early, with `?` or with `break`
- an unfinished `par let result = fetch()?` of one of these parents. If
  `fetch` fails, it cancels its siblings. The order of the declarations
  makes no difference.
- the `close` of a service, for the task that owns it

**If nothing can,** the cycle is a deadlock and the program stops:

```text
finch runtime trap: deadlock (confirmed wait cycle)
  task 7 waiting for mutex 1 at main.finch:14:9 (held at main.finch:21:5) -> task 8
  task 8 waiting for actor 0x1014bdbf0 turn at Desk.ask at main.finch:22:9 (held at Desk.ask at main.finch:13:5) -> task 7
```

For a mutex, `at` names the call that waits and `held at` the call that took it.

A parent that waits for one of the stuck tasks cannot cancel it. The same
is true of a `fetch` that needs something the stuck tasks hold.

An update of a [`tasks.Combinable`](stdlib/tasks.md#low-contention-parallel-accumulators-taskscombinablet)
and the `==` or `hash` of a key run to their end, even if their task is
cancelled. A task that waits inside one of them can only be cancelled from a
scope or a time limit that began in there as well. If all tasks of a cycle wait
like that, a `withTimeout` around them does not help and the program stops.

**If something still can,** Finch prints the same lines once as a warning
and the program goes on:

```text
finch runtime warning: these tasks wait for each other. They continue only if one of them is cancelled.
```

A server with two handlers in a cycle therefore reports them and keeps
answering other requests. A call under `withTimeout` is reported too and
returns when its time is up. Finch looks again when a further task gets
stuck or a fallible child ends, and traps once nothing is left that could
end the cycle.

A process prints at most 16 of these warnings, and the last one says so.
After that, further cycles of this kind stay silent. A server that runs for
weeks should not rely on the warnings to notice a new one. The limit does
not apply to deadlocks. They always stop the program.

Elapsed time plays no part in this. A slow network response is no evidence
of a cycle. Finch does not follow a wait for a semaphore permit, a stream,
a timer or a socket. A cycle through one of these is never reported.

An actor admits up to 64 waiting requests. When the mailbox is full,
additional callers park until space opens. The oldest waiting request
goes first, skipping cancellations. A cancelled request that withdraws
before dispatch makes no changes. Cancellation during a turn runs the
usual cleanup. Earlier writes remain visible to the next turn.

Actor references can form cycles. Finch reclaims unreachable groups
after their last client and outstanding requests are gone. The search for
them uses about one percent of the running time, so a program with many
objects may keep an unreachable group for a while. Use a resource’s
`.use` block when it must close at a particular point. An exit action cannot call an actor
because it might have to wait.

### Keep slow work outside the turn

A parked method frees its worker thread but keeps the actor's turn.
If an archive download takes ten seconds, every lookup queued behind
that download waits too. A class can own an actor and run its other
methods concurrently.

```finch
actor Frontier { var seen: [String: Bool] }

impl Frontier {
    func claim(_ url: String) -> Bool {
        if self.seen.containsKey(url) { return false }
        self.seen[url] = true
        return true
    }
}

class Crawler { let frontier: Frontier }

impl Crawler {
    func fetch(_ url: String) -> Bool {
        guard self.frontier.claim(url) else { return false }
        // The turn is over. Other workers can claim URLs during the download.
        return download(url)
    }
}
# func download(_ url: String) -> Bool { !url.isEmpty }
```

The [web archiver](projects/website-archiver.md) also needs a page
budget and one local path per URL. Workers pass a batch of links to
`Frontier.admit`, then schedule the accepted jobs after it returns.
For a small update to a single value, a class with a fixed `Mutex<T>`
can guard only the read and update. For a slow operation that depends
on state, record a reservation, do the work outside the turn, then
check the reservation again before committing.

## Actors with `Service<State>`

Use `Service<State>` when you need an explicitly scoped owner, a fallible
startup operation, or a typed closure that performs several operations
on task-local state. Use an `actor` with ordinary methods when its
lifetime should follow its clients.

This cache keeps its data on a single owner task.

```finch
pub struct Profile: Equatable, Debug {
    pub let id: Int
    pub let name: String
}

// Private task-local state — never shared directly across tasks.
class ProfileCache {
    var entries: [Int: Profile]
}

impl ProfileCache {
    func lookup(for id: Int) -> Profile? {
        self.entries[id]
    }

    func update(_ profile: Profile) {
        self.entries[profile.id] = profile
    }
}

func makeCache() -> Result<ProfileCache, Never> {
    .ok(ProfileCache(entries: [:]))
}

// Public value handle — cheap to copy and `Send` across tasks.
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
}
```

Notice how clean the lifecycle is:

1. **Scoped ownership:** `scope.serve(owner, makeCache)?` starts the owner green thread inside `scope`. Every factory returns `Result<State, E>`, and `scope.serve` returns `Result<Void, StartupError<E>>`. When `scope` exits, the owner shuts down cleanly.
2. **Serialized mailbox:** Clients copy `Profiles` freely and call `self.owner.call { cache in ... }`. Captures and replies must be `Send`; the owner executes one closure at a time on its private `ProfileCache`.
3. **Service errors.** A call made before startup or from the owner itself
   returns `.err(.unavailable)`. If shutdown prevents dispatch, the caller
   gets `.err(.closed)`. If shutdown starts after dispatch and before the
   owner publishes a reply, the caller gets `.err(.outcomeUnknown)`. The
   work may already have changed state, so retrying it could repeat an effect.
4. **Cancellation.** If the caller is already cancelled, `serve` leaves the
   idle handle available for a later start. Interrupting a caller waiting
   for startup closes that start attempt, even when the owner belongs to
   a different scope. A cancelled caller waiting for a reply returns to
   its cancellation boundary. The owner may finish work already dispatched.
   Finch releases the unclaimed reply. When the mailbox fills, a waiting
   caller that cancels yields its place to the next caller.

## Value-owning mutexes and `sync.withLocks`

Use `Mutex<T>` when several tasks need short turns with a shared value.
The mutex owns the value. Each operation takes the lock before it reads
or changes that value. `Mutex` is in the prelude, so this example needs
no imports. Import `sync` for operations such as `sync.withLocks`.

```finch
let count = Mutex(10)

let snapshot = count.read()                        // 10
let previous = count.update { value in value + 1 } // returns old value (10); now 11
let drained = count.withLock { value in            // returns (replacement, reply)
    (0, value)
}
assert(snapshot == 10 && previous == 10 && drained == 11 && count.read() == 0)
```

Use:
- **`read()`** for a quick snapshot of the current value.
- **`update { current in replacement }`** to replace the value and receive the **previous** value.
- **`withLock { current in (replacement, reply) }`** when you want to compute both a new state and a separate reply value.

A long list or dictionary in a mutex does not have to be copied for each change.
[Update a collection in place](strings-and-collections.md) lists the forms that
avoid it.

### Borrow a mutex or give it an owner

```finch
class Inventory {
    let seats: Mutex<Int>
}

func inspect(_ seats: Mutex<Int>) -> Int { seats.read() }

func keep(_ seats: Mutex<Int>) -> Inventory {
    Inventory(seats: move seats)
}

func main() {
    let seats = Mutex(8)
    assert(inspect(seats) == 8)
    let inventory = keep(move seats)
    print(inspect(inventory.seats))  // 8
}
```

`inspect` borrows the mutex. `keep` transfers it into a fixed field, so the
caller passes `move seats`. Both calls see the same eight seats.

**Reject** `keep(seats)` because the body needs ownership. The caller
can also supply fresh storage with `keep(Mutex(8))`. See
[owning and borrowing synchronization storage](stdlib/sync.md#owning-and-borrowing-synchronization-storage).

### Deadlock-free multi-locking with `sync.withLocks`

Acquiring two or more mutexes manually in inconsistent orders is a classic source of deadlocks. Use `sync.withLocks` — which supports **2 through 10** distinct mutexes with fixed signatures. It acquires them in a stable internal identity order automatically while passing snapshots and expecting replacements in your original argument order:

```finch
import sync

enum Transfer: Equatable, Debug {
    case moved
    case empty
}

func moveOne(_ source: Mutex<Int>, to destination: Mutex<Int>) -> Transfer {
    return sync.withLocks(source, destination) { from, to in
        if from == 0 {
            return ((from, to), .empty)
        }
        return ((from - 1, to + 1), .moved)
    }
}
```

Even if Task A calls `moveOne(acctA, to: acctB)` at the exact same instant Task B calls `moveOne(acctB, to: acctA)`, `sync.withLocks` acquires both locks in the same global order and never deadlocks.

### Sharded sets and maps: `ConcurrentSet` and `ConcurrentMap`

When many green threads read and update a shared deduplication set or lookup cache concurrently, a single `Mutex` or `Service<State>` mailbox can become a contention point. Use **`sync.ConcurrentSet<T>`** and **`sync.ConcurrentMap<K, V>`**, which stripe entries across **32 independent shards** selected by `Hasher`:

- Use **`Mutex<T>`** for small, tightly coupled values or multi-key atomic invariants (with `sync.withLocks`).
- Use **`Service<State>`** when state is a non-`Send` class (such as a database handle or stateful connection) or needs serialized multi-step workflows.
- Use **`sync.ConcurrentSet<T>`** / **`sync.ConcurrentMap<K, V>`** for high-concurrency caches, counters, and deduplication sets (for example, tracking already-created directories across parallel writers).

```finch
import sync

func main() {
    let seen = sync.ConcurrentSet<String>.new()
    assert(seen.insert("/out/css"))
    assert(!seen.insert("/out/css"))

    let hits = sync.ConcurrentMap<String, Int>.new()
    assert(hits.upsert("/index.html", default: { 1 }, update: { (n: Int) in n + 1 }) == 1)
    assert(hits.upsert("/index.html", default: { 1 }, update: { (n: Int) in n + 1 }) == 2)
    assert(hits.get("/index.html") == .some(2))
}
```

## Concurrency limits with `Semaphore`

Use `Semaphore(permits)` to cap concurrent access to a scarce resource (such as outbound connections or disk writers):

```finch
# func runBoundedQuery() -> Int { 42 }
# func runOptionalWork() -> Int { 7 }
# func demo() {
let gate = Semaphore(4)

let reply = gate.withPermit {
    runBoundedQuery()
}

// Non-blocking attempt returns `T?` (`nil` if no permit is immediately available)
let maybeReply = gate.tryWithPermit {
    runOptionalWork()
}
# let _ = (reply, maybeReply)
# }
```

To limit the wait, say how many milliseconds it may take. The result is `nil`
if no permit was free in time. Work that has started can take longer:

```finch
import time

# func loadReport() -> Int { 42 }
# func main() {
let gate = Semaphore(4)
let answer = gate.withPermit(waitingAtMost: time.Duration.milliseconds(500)) { loadReport() }
match answer {
    case let .some(report) => print(report)
    case .none => print("busy, try again later")
}
# }
```

Do not put `tasks.withTimeout` around `gate.acquire()` for this. The time can
run out just after the task got the permit, and nobody would release it.

Permits are acquired and released via `scoped` internally, so a permit is always returned even if the body fails via `?` or is cancelled.

## Atomic counters and module state

`Atomic<Int>` provides lock-free integer counters with two distinct addition methods so you never have to guess whether the return value is before or after the add:

- **`add(_ delta: Int) -> Int`** — adds `delta` and returns the **new** value.
- **`fetchAdd(_ delta: Int) -> Int`** — adds `delta` and returns the **previous** value.
- **`read() -> Int`** — returns a snapshot of the current value.

```finch
let requests = Atomic(10)
let after = requests.add(4)      // 14
let before = requests.fetchAdd(6) // 14 (counter is now 20)
assert(after == 14 && before == 14 && requests.read() == 20)
```

### Module-level state rules

Finch encourages passing dependencies explicitly. At module top level, you may declare only:

- Immutable `let` constants,
- `Atomic` counters, and
- `Service<State>` handles.

One module constant can refer to another declared later. Finch follows
the dependencies before evaluating the expression.

```finch
let pageSize = recordSize * 32
let recordSize = 128

func main() {
    precondition(pageSize == 4096)
}
```

**Reject** a cycle. Finch reports `E0302` at the reference that completes
the cycle and points back to the declaration whose value is still needed.

```finch,compile_fail
let width = height * 2
let height = width / 2

func main() {
    print(width)
}
```

### What a constant can hold

A constant is a value that you can write down completely. These are constants if all their
parts are:

- a literal of a number, Bool or text, `nil`, and a tuple
- [arithmetic](basics.md#checked-vs-wrapping-arithmetic), wrapping and bitwise operators, `!`, `&&` and `||`
- `==` and `!=`, and the comparisons `<`, `<=`, `>` and `>=` of numbers, texts and Bools
- `+` of texts, and `??` of an optional
- conversions between numbers, such as `UInt8(7)` and `Int8(exactly: 300)`, and `Int.max`
- the name of another constant, also `settings.pageSize` from an imported module and `Bird.heaviest`
- a list and a dictionary
- an enum case with its values
- a struct with its generated initializer, including the defaults of omitted fields
- `[]` or `[:]` for [a type with literals](traits-and-generics.md#brackets-and-literals), if `T()` is a constant

The same rule applies to module constants, to
[constants of a type](structs-and-classes.md#constants-of-a-type-with-static-let) and to the defaults of
[struct fields](structs-and-classes.md#defaults-of-struct-fields),
[values of enum cases](enums-and-matching.md#defaults-for-payload-values) and
[parameters](functions-and-closures.md).

```finch
struct Limit { let most: Int = 5; let name: String = "usual" }

let strict = Limit(most: 1)

func open(path: String, limit: Limit = strict, sizes: [Int] = [180, 360]) -> Int {
    limit.most + sizes.count
}

func main() {
    precondition(open(path: "a.txt") == 3)
}
```

The program makes a constant list or dictionary once, at its first use, and keeps it until it
ends. After that, a read copies nothing, however long the table is, and tasks that read the
same one do not slow each other down. An edit works on a copy, as for every list:

```finch
let SIZES = [180, 360, 720]
let PORTS = ["http": 80, "https": 443]

func main() {
    var sizes = SIZES
    sizes[0] = 90
    precondition(sizes == [90, 360, 720])
    precondition(SIZES[0] == 180)
    precondition(PORTS["https"] == .some(443))
}
```

A constant cannot run code. **Reject** a call of a function, a struct with an `init` that you
wrote, a class, an actor and a closure. The message points at that part:

```finch,compile_fail
struct Limit { let most: Int = 5 }
func measured() -> Int { 7 }

let strict = Limit(most: measured())
```

```text
error[E0405]: module-level `let strict` must be a compile-time constant, `Atomic(...)`, or `Service<State>()`
  | `measured` is a function, and a constant cannot run code
```

Only the constant with the cause gets an error. Those that use it, also in defaults and in other
modules, get none of their own.

Texts join with `+`, also with constants of other modules, and `??` replaces a missing value:

```finch
let host = "birds.example"
let port: Int? = nil
let home = "https://" + host + "/"
let usedPort = port ?? 443

func main() {
    precondition(home == "https://birds.example/")
    precondition(usedPort == 443)
}
```

If the left side of `??` has a value, the right side is not computed, as in a function. It still has to
be a constant. A joined text can have at most 1,048,576 bytes (1 MiB). An f-string is no constant,
so join constant texts with `+` instead.

**Reject** `+` between lists, `if`, `match` and a range. Write the whole list, or the value that
the choice would give:

```finch,compile_fail
let small = [180, 360]
let sizes = small + [720]

func main() { print(sizes) }
```

```text
  | a constant cannot join lists; write one list with all items
```

The keys of a dictionary need generated `Equatable` and `Hashable`, because your own `equals`
and `hash` are code too. A constant can have at most 10,000 parts and 64 levels.

### State of the process

A module atomic lives for the process. Borrow it in place, including
from an `onExit` action. Moving it out of the module is an error. Finch
rejects mutable globals and top-level mutexes. Pass a mutex as a borrowed
argument or pass a reference to the class that owns it.

## Pull-based and concurrent streams

Import `streams` to compose lazy iterables and concurrent event feeds without exposing raw channels:

```finch
import streams

enum FeedEvent: Equatable, Debug {
    case metric(Int)
    case tag(String)
}

func demoStreams() {
    // 1. Sequential concatenation: finishes left before opening right
    for item in streams.chain([1, 2, 3], [10, 20]) {
        print(item)
    }

    // 2. Lock-step pairing: stops when the shorter input ends
    for (name, score) in streams.zip(["Ada", "Lin"], [10, 20, 30]) {
        print(f"{name}={score}")
    }

    // 3. Concurrent merge: delivers ready items first without head-of-line blocking
    let metrics = [5, 10].buffer(capacity: 4).map { n in FeedEvent.metric(n) }
    let tags = ["alpha", "beta"].buffer(capacity: 4).map { s in FeedEvent.tag(s) }
    for event in streams.merge(metrics, tags) {
        match event {
            case let .metric(v) => print(f"metric {v}")
            case let .tag(s) => print(f"tag {s}")
        }
    }
}
```

### Explicit buffering and slow consumers

Streams are **pull-based** by default: producers only advance when the consumer pulls the next item. When you want a producer to run ahead concurrently, make the buffering policy explicit:

- **`.buffer(capacity: n)`** — bounded prefetch queue that applies backpressure (waits for room) when full.
- **`.latest()`** — keeps only the newest snapshot, replacing unconsumed older readings for UI or telemetry consumers.
- **`.parMap(limit:maxInFlight:)`**, **`.parMapOrdered(limit:maxInFlight:)`**, **`.parReduce(...)`**, and **`.parEach(limit:)`** — run concurrent workers across stream items (bounded by `limit:` and/or an enclosing `tasks.withPool(limit:)`).
- **`.batched(size:flushAfter:)`** — groups items into chunks for bulk consumers (such as SQLite transactions), flushing early when the timeout elapses.
- **`streams.worklist(seeds:dedupBy:limit:maxInFlight:)`** — turns a dynamically growing, self-feeding frontier into a `Stream`.

Breaking early out of any `for ... in` loop over a stream cancels and drains upstream producers cleanly before leaving the loop.

For full API signatures and higher-level helpers (including `ConcurrentSet`, `ConcurrentMap`, `OnceFlag`, `TokenBucket`, `BoundedQueue`, `ActorCell`, `worklist`, and stream reducers), see [Synchronization & Services (`sync`)](stdlib/sync.md) and [Streams & Pull Iteration (`streams`)](stdlib/streams.md).

Next, put green threads, `scoped`, and `Service` together for real disk and network programming in [Files, TCP and UDP](files-and-networking.md).
