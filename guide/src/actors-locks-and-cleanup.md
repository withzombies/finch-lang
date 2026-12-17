# Scoped Cleanup, Actors (`Service`), Mutexes, and Streams

Real concurrent applications need four reliable building blocks: guaranteed prompt cleanup, isolated stateful services, deadlock-free shared locks, and backpressured event streams. Finch provides all four with ordinary syntax and strong static checks.

## Scoped cleanup with `scoped` / `onExit:`

Do not rely on object deallocation timing when a resource must be closed or released promptly (such as closing a socket, unlocking a resource, or recording a completion metric). Use `scoped` from the prelude:

```finch
func handleClient(_ socket: Socket) -> Result<String, IOError> {
    return scoped {
        let line = socket.readLine()?
        socket.writeAll("ok\n")?
        return .ok(line.trimmed())
    } onExit: {
        socket.close()
    }
}
```

The `onExit:` block runs on **every** exit path from the body — normal return, early `?` error return, or task cancellation.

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

## Actors with `Service<State>`

Finch has no `actor` keyword. Instead, an actor is simply a private task-local `class` owned by one green thread, accessed through a `Send` `Service<State>` handle.

Here is a complete, reusable in-memory cache service:

```finch
import sync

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
3. **Explicit service errors:** `call` returns `Result<Reply, ServiceError>`, where `ServiceError` has three cases: `.unavailable` (not yet serving), `.closed` (owner exited), and `.outcomeUnknown` (caller was cancelled after submitting).

## Value-owning mutexes and `sync.withLocks`

When you want fast, synchronous shared access to a value without a dedicated owner task, use `Mutex<T>` from `import sync`. In Finch, a `Mutex<T>` **owns its data** — you can never read or write the value without holding the lock:

```finch
import sync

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

### Lock-sharded sets and maps: `ConcurrentSet` and `ConcurrentMap`

When many green threads read and update a shared deduplication set or lookup cache concurrently, a single `Mutex` or `Service<State>` mailbox can become a contention point. Use **`sync.ConcurrentSet<T>`** and **`sync.ConcurrentMap<K, V>`**, which stripe entries across **32 independent `Mutex` shards** indexed by `Hasher`:

- Use **`Mutex<T>`** for small, tightly coupled values or multi-key atomic invariants (with `sync.withLocks`).
- Use **`Service<State>`** when state is a non-`Send` class (such as a database handle or stateful connection) or needs serialized multi-step workflows.
- Use **`sync.ConcurrentSet<T>`** / **`sync.ConcurrentMap<K, V>`** for high-concurrency caches, counters, and deduplication sets (for example, tracking already-created directories across parallel writers).

```finch
import sync

func main() {
    let seen: sync.ConcurrentSet<String> = sync.ConcurrentSet.new()
    assert(seen.insert("/out/css"))
    assert(!seen.insert("/out/css"))

    let hits: sync.ConcurrentMap<String, Int> = sync.ConcurrentMap.new()
    assert(hits.upsert("/index.html", default: { 1 }, update: { (n: Int) in n + 1 }) == 1)
    assert(hits.upsert("/index.html", default: { 1 }, update: { (n: Int) in n + 1 }) == 2)
    assert(hits.get("/index.html") == .some(2))
}
```

## Concurrency limits with `Semaphore`

Use `Semaphore(permits)` to cap concurrent access to a scarce resource (such as outbound connections or disk writers):

```finch
import sync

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

Mutable globals and top-level `Mutex` declarations are rejected — pass `Mutex` instances explicitly through function parameters or structs.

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
        print("\(name)=\(score)")
    }

    // 3. Concurrent merge: delivers ready items first without head-of-line blocking
    let metrics = [5, 10].buffer(capacity: 4).map { n in FeedEvent.metric(n) }
    let tags = ["alpha", "beta"].buffer(capacity: 4).map { s in FeedEvent.tag(s) }
    for event in streams.merge(metrics, tags) {
        match event {
            case let .metric(v) => print("metric \(v)")
            case let .tag(s) => print("tag \(s)")
        }
    }
}
```

### Explicit buffering and slow consumers

Streams are **pull-based** by default: producers only advance when the consumer pulls the next item. When you want a producer to run ahead concurrently, make the buffering policy explicit:

- **`.buffer(capacity: n)`** — bounded prefetch queue that applies backpressure (waits for room) when full.
- **`.latest()`** — keeps only the newest snapshot, replacing unconsumed older readings for UI or telemetry consumers.
- **`.parMap(limit:maxInFlight:)`**, **`.parMapOrdered(limit:maxInFlight:)`**, **`.parReduce(...)`**, and **`.parEach(limit:)`** — run concurrent workers across stream items (bounded by `limit:` and/or an enclosing `tasks.withPool(limit:)`).
- **`.batched(size:flushAfterMs:)`** — groups items into chunks for bulk consumers (such as SQLite transactions), flushing early when the timeout elapses.
- **`streams.worklist(seeds:dedupBy:limit:maxInFlight:)`** — turns a dynamically growing, self-feeding frontier into a `Stream`.

Breaking early out of any `for ... in` loop over a stream cancels and drains upstream producers cleanly before leaving the loop.

For full API signatures and higher-level helpers (including `ConcurrentSet`, `ConcurrentMap`, `OnceFlag`, `TokenBucket`, `BoundedQueue`, `ActorCell`, `worklist`, and stream reducers), see [Synchronization & Services (`sync`)](stdlib/sync.md) and [Streams & Pull Iteration (`streams`)](stdlib/streams.md).

Next, put green threads, `scoped`, and `Service` together for real disk and network programming in [Files and Non-Blocking TCP Networking](files-and-networking.md).
