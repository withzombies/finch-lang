# Synchronization & Services (`sync`)

[API reference](../api/index.md) · [`sync`](../api/sync.md) · [`prelude`](../api/prelude.md)

```finch
import sync

func main() {
    let seen: sync.ConcurrentSet<String> = sync.ConcurrentSet.from(["/"])
    precondition(seen.insert("/about"))
    precondition(!seen.insert("/about"))
    precondition(seen.count() == 2)
}
```

The `sync` module provides `Atomic<Int>`, `Mutex<T>`, deadlock-free multi-lock acquisition via `sync.withLocks`, `Semaphore`, `Gate`, `Service<State>`, 32-shard `ConcurrentSet<T>` and `ConcurrentMap<K, V>`, the bounded `Cache<K, V, E>`, and higher-level concurrency utilities including `OnceFlag`, `TokenBucket`, `BoundedQueue`, and `ActorCell`.

> **Guide:** See [Scoped cleanup, actors, mutexes, and streams](../actors-locks-and-cleanup.md) and [Task isolation and `move`](../isolation-and-sending.md) for patterns and examples.

> **Module state rule**: Process-wide module-level `let` bindings are permitted only for immutable constants, `Atomic<Int>`, and `Service<State>` handles. Pass `Mutex<T>` and `Semaphore` instances explicitly as dependencies.

---

For a worked example of a client that processes two requests at once,
see [choosing a struct, class or actor](../choosing-a-type.md#a-shared-class-for-overlapping-requests).
A shared class can hold a lock just long enough to assign an ID, then
release it before making a slow call.

## Owning and borrowing synchronization storage

A mutex or an atomic has one owner. Both implement `Send`, so several
tasks can borrow the same storage at once. An ordinary call borrows it
until the call returns. A child started by `par let` can keep borrowing
until you read its result or leave the block. A child started by
`scope.spawn` can borrow until that scope drains. A helper can take a
`Scope` parameter and start a child for its caller. The borrow ends
when the [scope that received the child](../green-threads.md#which-scope-waits-for-a-child)
finishes, even when another scope closes first.

```finch
class Totals {
    let count: Atomic<Int>
}

func increment(_ count: Atomic<Int>) -> Int { count.add(1) }

func main() {
    let count = Atomic(0)
    par let first = increment(count)
    par let second = increment(count)
    assert(first + second == 3)
    let totals = Totals(count: move count)
    let same = totals
    assert(increment(same.count) == 3)
    print(totals.count.read())  // 3
}
```

The two children receive `1` and `2` in either order. Reading both results
ends their borrows. The initializer takes ownership of that same counter.
Both references to `Totals` now reach it.

`Atomic(0)` infers `Atomic<Int>`. Write the full type in a parameter
or field declaration. **Reject** `Atomic<String>(4)` even though the
initial value is an integer. The runtime implements integer operations
only. To protect other shareable values, use `Mutex`.

```finch,compile_fail
func main() {
    let tag = Atomic<String>(4)
    print(tag.read())
}
```

**Reject** moving `count` before both children finish. A child could still
be using the counter. Reading `count` after the move also fails because
the initializer took ownership.

```finch,compile_fail
func main() {
    let lock = Mutex(1)
    let duplicate = lock
    print(duplicate.read())
}
```

**Reject** the second binding because it would copy noncopyable storage.
The rule also covers a field such as `let duplicate = totals.count`.
Read a snapshot with `read()` or copy the owner reference.

A helper can return fresh storage or a whole local it owns. A parameter
normally borrows storage. If the helper gives it to another owner, callers
must pass a fresh value or write `move` on a whole local. Returning
borrowed storage or extracting an owner's field by value is an error.
An ordinary `var` local may receive fresh storage after its borrows end.

Use `let` fields of classes and actors for long-lived owners.
[Structs](../structs-and-classes.md#copying-a-struct-that-holds-a-class),
enums, optionals, tuples and collections can store the owner reference.
They cannot store the raw mutex or atomic. The same rule applies to
generic arguments, including ones with a `Send` bound. Type aliases
preserve these rules. Concrete borrowed parameters such as
`func snapshot<T: Send>(_ m: Mutex<T>) -> T` remain valid.

Capture a shareable owner reference in a stored closure or a service
request. A raw lock or counter may only be borrowed by a callback whose
lifetime Finch can verify. Return a snapshot or a shareable owner as
an actor or service reply.

### Sending a request that uses a counter

An ordinary helper can borrow an `Atomic<Int>`. A request from outside
an actor must own any raw counter or mutex it carries, even if the
method only reads it. Pass a fresh counter or use `move` if you are
giving up the original. To keep using the same counter in the caller,
give it a shared owner and pass that reference instead.

```finch
class Totals { let hits: Atomic<Int> }
actor Reporter {}

impl Reporter {
    func snapshot(_ totals: Totals) -> Int { totals.hits.read() }
    func lastValue(_ hits: Atomic<Int>) -> Int { hits.read() }
}

func main() {
    let reporter = Reporter()
    let totals = Totals(hits: Atomic(4))
    assert(reporter.snapshot(totals) == 4)
    assert(totals.hits.add(1) == 5)

    let finalCount = Atomic(9)
    assert(reporter.lastValue(move finalCount) == 9)
}
```

**Reject** the call below. It would queue a borrowed counter without
an owner reference. The same rule applies to a raw mutex.

```finch,compile_fail
actor Reporter {}
impl Reporter {
    func lastValue(_ hits: Atomic<Int>) -> Int { hits.read() }
}

func main() {
    let hits = Atomic(4)
    let reporter = Reporter()
    print(reporter.lastValue(hits))
}
```

---

## `Atomic<Int>`

Lock-free 64-bit atomic integer counter.

- **Construction**: `Atomic(0)` or `sync.Atomic(0)`.
- **`Send`**: Always `Send`.
- **Overflow**: Checked—overflowing an atomic addition traps cleanly rather than silently wrapping.
- `read`, `add` and `fetchAdd` can run in `onExit`. A callback passed to
  `withIncrement` can suspend, so call it from ordinary code.

| Method | Signature | Returns |
| :--- | :--- | :--- |
| `read` | `func read() -> Int` | Atomic snapshot of the current value. |
| `add` | `func add(_ delta: Int) -> Int` | Performs one atomic addition and returns the **new** value (`old + delta`). |
| `fetchAdd` | `func fetchAdd(_ delta: Int) -> Int` | Performs one atomic addition and returns the **previous** value (`old`). |
| `withIncrement` | `func withIncrement<T>(_ body: (Int) -> T) -> T` | Count this operation until the block exits. Requires `import sync`. |

```finch
let counter = Atomic(0)
let prev = counter.fetchAdd(1)  // 0
let curr = counter.add(4)       // 5
assert(prev == 0 && curr == 5 && counter.read() == 5)
```

Use `withIncrement` to count operations in flight. The block receives the
count just after this operation joined. Other tasks can change it while
the block runs. The method subtracts one on return, error or cancellation.

```finch
import sync

func main() {
    let active = Atomic(0)
    let status: Result<Int, String> = active.withIncrement { count in
        precondition(count == 1)
        return .err("server offline")
    }
    precondition(status == .err("server offline"))
    precondition(active.read() == 0)
}
```

---

## `Mutex<T>`

A `Mutex<T>` **owns** its protected value `T` (where `T: Send`). Callers cannot hold raw mutable pointers into the guarded data; they read snapshots or submit replacement values.

- **Construction**: `Mutex(initialValue)` or `sync.Mutex(initialValue)` (compile-time error if `T` is not `Send`).
- **`Send`**: `Send` when `T: Send`.
- **Suspension inside lock bodies**: Permitted without compiler warnings. Lock ownership stays with the green thread while suspended; runtime diagnostics detect long-held or stalled waits.
- **Who goes next**: A task that is already running may take a free mutex ahead of one that has yet to wake up. This keeps a busy mutex fast, because waking a task takes much longer than a short lock body. A task that has waited for one millisecond gets the mutex at the next unlock. The oldest wait goes first.
- **Tasks that wait for each other**: Two tasks that take the same two mutexes in opposite order can block each other. Finch stops the program if nothing can end this, and otherwise prints a warning. See [When tasks wait for each other](../actors-locks-and-cleanup.md#when-tasks-wait-for-each-other). `sync.withLocks` avoids the problem. Waits for a `Semaphore` are not part of this check, because a permit can come from any holder.
- **Cancellation & committed grants**: Once a mutex grant is assigned to a waiting task, the grant is committed before checking cancellation and released cleanly via `onExit` even if the body is skipped.

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `read` | `func read() -> T` | No (parks) | Acquires the lock, copies a snapshot of `T`, and releases the lock. |
| `update` | `func update(_ transform: (T) -> T) -> T` | No (parks) | Passes the current value to `transform`, stores the returned replacement, and returns the **previous** value. Ignore the result to let a collection [change in place](../strings-and-collections.md). |
| `withLock` | `func withLock<R>(_ body: (T) -> (T, R)) -> R` | No (parks) | Atomically updates the stored value and returns a separate reply `R` from `(replacement, reply)`. |

```finch
enum WithdrawDecision {
    case approved(Int)
    case insufficientFunds
}

func withdraw(_ balance: Mutex<Int>, amount: Int) -> WithdrawDecision {
    balance.withLock { current in
        if current >= amount {
            let next = current - amount
            return (next, .approved(next))
        }
        return (current, .insufficientFunds)
    }
}
```

A mutex can hold objects that refer back to its owner. Finch frees such a
[group of shared objects](../structs-and-classes.md#breaking-reference-cycles-with-weak-var)
when no task can reach it.

---

## `sync.withLocks` (Multi-Mutex Acquisition)

Acquires **2 to 10** distinct `Mutex`es simultaneously in a **stable identity order** to prevent AB-BA deadlocks, while presenting snapshots and accepting replacements in the **caller's argument order**.

```finch,ignore
// 2-mutex signature (fixed overloads exist for 2, 3, 4, 5, 6, 7, 8, 9, and 10 mutexes):
pub func withLocks<A: Send, B: Send, R>(
    _ a: Mutex<A>,
    _ b: Mutex<B>,
    _ work: (A, B) -> ((A, B), R)
) -> R
```

- **Distinctness**: Passing the same mutex twice stops the program with a message and the line of the call.
- **Order preservation**: Even if `b` has a lower internal identity than `a`, `work` receives `(aVal, bVal)` and returns `((nextA, nextB), reply)`.
- **`onExit` safety**: **Not allowed** (parks acquiring locks).

```finch
import sync

enum Transfer {
    case moved
    case insufficientFunds
}

func transfer(_ from: Mutex<Int>, _ to: Mutex<Int>, amount: Int) -> Transfer {
    sync.withLocks(from, to) { src, dst in
        if src >= amount {
            return ((src - amount, dst + amount), .moved)
        }
        return ((src, dst), .insufficientFunds)
    }
}
```

---

## `Semaphore` and `PermitAttempt`

Counting semaphore for bounding concurrent access to pools, rate-limited backends, or external resources.
A permit does not belong to a task. A block that asks the same semaphore again needs a second permit, and with none free it waits for itself.

- **Construction**: `Semaphore(permits)` or `sync.Semaphore(permits)`, with at least one permit. Zero permits, or releasing more than were acquired, traps. A semaphore is not a signal. To tell other tasks that something has happened, open a [`Gate`](#gate).
- **`Send`**: Always `Send`.
- **Committed grants**: Just like `Mutex`, a permit granted while waking is committed and released once via cleanup even if cancellation fires before the body runs.

```finch
pub enum PermitAttempt {
    case granted
    case busy
}
```

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `withPermit` | `func withPermit<T>(_ work: () -> T) -> T` | No (parks) | Waits for a permit, runs `work()`, and releases the permit on every exit path. |
| `withPermit(waitingAtMost:)` | `func withPermit<T>(waitingAtMost: time.Duration, _ work: () -> T) -> T?` | No (parks) | Waits at most this long for a permit. Zero does not wait. Returns `nil` if none was free in time, and then never starts `work()`. The limit does not apply to the work. |
| `tryWithPermit` | `func tryWithPermit<T>(_ work: () -> T) -> T?` | Conditional | Non-blocking attempt: runs `work()` and returns `.some(result)` if a permit was immediately available, or `nil` if busy. |
| `acquire` | `func acquire() -> Void` | No (parks) | Acquires one permit, suspending until available. |
| `tryAcquire` | `func tryAcquire() -> PermitAttempt` | **Yes** | Non-blocking acquisition returning `.granted` or `.busy`. |
| `release` | `func release() -> Void` | **Yes** | Releases one permit back to the semaphore. |

---

## `Gate`

Tasks wait at a gate until another task opens it. It opens once and stays open.

```finch
import sync

func main() {
    let settingsAreRead = sync.Gate()
    withScope { scope in
        for n in 1...3 {
            scope.spawn {
                settingsAreRead.wait()
                print(f"worker {n} starts")
            }
        }
        print("reading the settings")
        settingsAreRead.open()
    }
}
```

- **Construction**: `sync.Gate()` is closed.
- **`Send`**: Always `Send`. It is a class, so pass it to as many tasks as you like.
- **Waiting**: A waiting task gives its thread to others, and `open` wakes it. What a task did before `open` is visible to every task that has passed.

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `open` | `func open() -> Void` | **Yes** | Lets everyone pass, now and later. Opening it again changes nothing. |
| `wait` | `func wait() -> Void` | No (parks) | Waits until the gate is open, or until the task is cancelled. |
| `wait(within:)` | `func wait(within: time.Duration) -> Bool` | No (parks) | Waits at most this long. Returns whether the gate is open. Zero does not wait. |

A gate cannot be closed again. For a limited number of tasks at once use a
[`Semaphore`](#semaphore-and-permitattempt), and to *stop* work use a
[`tasks.Cancellation`](tasks.md#taskswithcancellation).

---

## `Service<State>` (Structured Actors)

[Actors](../actors-locks-and-cleanup.md#one-turn-per-actor) expose ordinary methods. A `Service<State>` gives a scoped owner task a separate lifecycle. It accepts typed closures from clients after `scope.serve` starts it.

- **Construction**: `let handle = Service<MyState>()` (or `sync.Service<MyState>()`).
- **`Send`**: `Service<State>` is **always `Send`**, even when `State` is a non-`Send` task-local `class`! `State` is created on the owner task and never leaves it.
- **Lifecycle**: Start the owner with `scope.serve(handle) { ... }`. When the enclosing `withScope` exits, the owner task shuts down cleanly and drains pending work; subsequent `.call` invocations fail with `.err(.closed)`.

### Error Types

```finch
pub enum ServiceError {
    case unavailable
    case closed
    case outcomeUnknown
}

pub enum StartupError<E> {
    case service(ServiceError)
    case initialization(E)
}
```

A failed factory returns `.err(.initialization(error))` with its original
error value. The same handle can be started again after a failed factory.
Starting an already running handle gives `.err(.service(.unavailable))`.
A handle whose owner has shut down gives `.err(.service(.closed))`.

See [service shutdown and cancellation](../actors-locks-and-cleanup.md#actors-with-servicestate)
for the distinction between an interrupted caller and a lost reply.

### Methods

| Operation | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `scope.serve` | `func serve<State, E: Send>(_ service: Service<State>, _ makeState: () -> Result<State, E>) -> Result<Void, StartupError<E>>` | No | Spawns the owner task, runs `makeState()`, and waits until ready. Even infallible factories (`Result<State, Never>`) return `.ok(state)`. |
| `service.call` | `func call<R: Send>(_ work: (State) -> R) -> Result<R, ServiceError>` | No (parks) | Submits `work` to the owner task's bounded mailbox and waits for its `Send` reply `R`. Captures of `work` must be `Send`. |

```finch
class CounterStore {
    var total: Int
}

func runServiceExample() -> Result<Int, ServiceError> {
    let svc = Service<CounterStore>()
    return withScope { scope in
        let started = scope.serve(svc) {
            let result: Result<CounterStore, Never> = .ok(CounterStore(total: 0))
            return result
        }
        guard case .ok(_) = started else {
            return .err(.unavailable)
        }
        let value = svc.call { store in
            store.total += 42
            return store.total
        }?
        return .ok(value)
    }
}
```

---

## Sharded Concurrent Collections (`ConcurrentSet<T>` & `ConcurrentMap<K, V>`)

`ConcurrentSet` and `ConcurrentMap` divide their entries among **32 shards**.
Each shard has a lock of its own, which an operation holds for a moment. A key's hash selects its shard with
`hasher.finish() & 31`. Copies of the collection share the same shards.
Tasks working on different shards can make progress independently.

A callback of `getOrInsert` or `upsert` holds only its own key. Every other key
of the map stays free, also in the same shard. Readers do not wait and still see
the old value. [Working inside a map callback](#working-inside-a-map-callback)
has the details.

Operations such as `count`, `snapshot` and `clear` visit one shard at a time.
A snapshot can therefore include changes made while it was being collected.
For a consistent snapshot, wait for writers to finish or keep the whole
dictionary in one `Mutex`.

The `==` and `hash` of an element or a key run while a shard is locked.
They must not use the same collection. If they need the same shard, the program
stops with a message. A slow `==` holds up the shard, and it also
[delays a time limit](tasks.md#taskswithtimeout) of its caller.

### `ConcurrentSet<T: Hashable & Send>`

- **`Send`**: Always `Send` (requires `T: Hashable & Send`).
- **`onExit` safety**: Methods wait for a shard and are **not allowed** inside `onExit` or `Drop.drop()`.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `new` / `makeConcurrentSet` | `static func new() -> ConcurrentSet<T>` | Creates an empty 32-shard set. |
| `from` / `concurrentSetFrom` | `static func from(_ items: [T]) -> ConcurrentSet<T>` | Creates a 32-shard set populated with `items`. |
| `insert` | `func insert(_ value: T) -> Bool` | Atomically inserts `value`, returning `true` if it was not already present. |
| `insertAll` | `func insertAll(_ items: [T]) -> Int` | Inserts all elements of `items`, returning the count newly inserted. |
| `remove` | `func remove(_ value: T) -> Bool` | Atomically removes `value`, returning `true` if it was present. |
| `contains` | `func contains(_ value: T) -> Bool` | Returns `true` if `value` is present in its shard. |
| `count` | `func count() -> Int` | Total element count summed across all 32 shards. |
| `isEmpty` | `func isEmpty() -> Bool` | Returns `true` only if the whole collection was empty at one moment of the call. |
| `clear` | `func clear()` | Removes all elements from every shard. |
| `toArray` | `func toArray() -> [T]` | Collects all elements into an array (unordered). |
| `toSet` | `func toSet() -> Set<T>` | Collects all elements into a `Set<T>`. |

### `ConcurrentMap<K: Hashable & Send, V: Send>`

- **`Send`**: Always `Send` (requires `K: Hashable & Send`, `V: Send`).
- **`onExit` safety**: Methods wait for a shard and are **not allowed** inside `onExit` or `Drop.drop()`.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `new` / `makeConcurrentMap` | `static func new() -> ConcurrentMap<K, V>` | Creates an empty 32-shard map. |
| `from` / `concurrentMapFrom` | `static func from(_ entries: [(K, V)]) -> ConcurrentMap<K, V>` | Creates a 32-shard map from `(key, value)` pairs. |
| `get` | `func get(_ key: K) -> V?` | Returns the value for `key`, or `nil` if absent. |
| `containsKey` | `func containsKey(_ key: K) -> Bool` | Returns `true` if `key` is present in its shard. |
| `set` | `func set(_ key: K, _ value: V) -> V?` | Inserts or replaces `key`, returning its previous value if any. |
| `insertIfAbsent` | `func insertIfAbsent(_ key: K, _ value: V) -> Bool` | Inserts only when `key` is absent; returns `true` if inserted. |
| `getOrInsert` | `func getOrInsert(_ key: K, default make: () -> V) -> V` | Returns the existing value, or inserts and returns `make()` when absent. One task runs `make` while others wait for its value. |
| `upsert` | `func upsert(_ key: K, default make: () -> V, update: (V) -> V) -> V` | Updates the existing value with `update` or inserts `make()` when absent, returning the stored value. |
| `remove` | `func remove(_ key: K) -> V?` | Removes `key`, returning its previous value if present. |
| `count` | `func count() -> Int` | Total entry count summed across all 32 shards. |
| `isEmpty` | `func isEmpty() -> Bool` | Returns `true` only if the whole collection was empty at one moment of the call. |
| `clear` | `func clear()` | Removes all entries from every shard. |
| `keys` / `values` | `func keys() -> [K]` / `func values() -> [V]` | Collects all keys or values across shards (unordered). |
| `snapshot` | `func snapshot() -> [K: V]` | Collects all entries across shards into a dictionary. |

```finch
import sync

func main() {
    let seen: sync.ConcurrentSet<String> = sync.ConcurrentSet.from(["/out", "/out/css"])
    assert(seen.insert("/out/js"))
    assert(!seen.insert("/out/css"))
    assert(seen.contains("/out/js") && seen.count() == 3)
    assert(seen.remove("/out"))
    assert(seen.count() == 2)

    let counts: sync.ConcurrentMap<String, Int> = sync.ConcurrentMap.from([("ok", 1)])
    let next = counts.upsert("ok", default: { 1 }, update: { (v: Int) in v + 1 })
    let added = counts.insertIfAbsent("miss", 1)
    let fetched = counts.getOrInsert("hit", default: { 5 })
    assert(next == 2 && added && fetched == 5)
    assert(counts.get("ok") == .some(2) && counts.count() == 3)
}
```

### Working inside a map callback

If several tasks ask `getOrInsert` for the same missing key, one of them runs
`make`. The others wait and get its value. If that task is cancelled, the next
one runs its own `make`. A task that waits can be cancelled too. A cancelled
callback releases its key at once. The map may remember the key itself a
little longer, until a later callback takes its place.

`upsert` lets one task at a time work on a key. Its callback sees the value
that the previous change left, and runs once.

A callback can use the map, but not change its own key. Here the total needs
another entry:

```finch
import sync

func main() {
    let sizes = sync.ConcurrentMap<String, Int>.new()
    let total = sizes.getOrInsert("total") { 1 + sizes.getOrInsert("part") { 2 } }
    precondition(total == 3)
    precondition(sizes.get("part") == .some(2))
}
```

What other operations on the key do while its callback runs:

| Operation | What happens |
| :--- | :--- |
| `get`, `containsKey`, `snapshot` | See the old value, or no value. They do not wait. |
| `set`, `remove`, `insertIfAbsent`, `upsert` | Wait for the callback, then see its result. |
| `getOrInsert` | Returns a value that is present. Otherwise it waits. |
| `clear` | Does not wait. The caller of the callback still gets its result, but the map does not keep it. If another task asks for the key after `clear`, it starts its own callback. |

**A callback must not change its own key.** It would wait for itself. The
program stops, also when other keys lie between, as in `a` asks for `b` and `b`
asks for `a`:

```text
finch runtime trap: this closure needs the key that it is working on at report.finch:4:44
```

Two *tasks* can also wait for each other, if one computes `a` and asks for `b`
while the other computes `b` and asks for `a`. Neither would ever finish. Let
keys depend on each other in one direction only.

If two keys must change together, use a single `Mutex` around the dictionary
and update both entries in one `withLock` call. For slow work whose result may be used
for a while, use a [`Cache`](#cachek-v-e).

---

## `Cache<K, V, E>`

A `Cache` keeps the answers of slow work for a while. However many tasks ask for one
key at once, one of them loads it and the others wait for the same answer. Loading one
key never holds up another.

```finch
import sync
import tasks
import time

struct Weather { let degrees: Int }
enum WeatherError { case offline }

func fetchWeather(_ city: String, _ calls: Atomic<Int>) -> Result<Weather, WeatherError> {
    _ = calls.add(1)
    tasks.sleep(time.Duration.milliseconds(20))   // a slow service
    return .ok(Weather(degrees: city.utf8.count))
}

func main() {
    let weather = sync.Cache<String, Weather, WeatherError>.new(
        atMost: 10_000, lasting: time.Duration.minutes(5))
    let calls = Atomic(0)
    withScope { scope in
        for _ in 0..<100 {
            scope.spawn {
                let today = weather.get("oslo") { fetchWeather("oslo", calls) }
                precondition(today.map { w in w.degrees }.unwrapOr(0) == 4)
            }
        }
    }
    precondition(calls.read() == 1)
}
```

The first caller runs its closure on its own task. The closure can use everything around
it, also what cannot be sent to another task. An error goes to everyone who is waiting
and is not kept, so the next caller tries again.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `new` | `static func new(atMost: Int) -> Cache<K, V, E>` | Creates an empty cache whose values never end by time. |
| | `static func new(atMost: Int, lasting: time.Duration) -> Cache<K, V, E>` | Creates one whose values end `lasting` after their load began. |
| | `staleFor: time.Duration` | May follow `lasting`. Shows an old value for this long while a new one loads. |
| | `clock: (() -> time.Duration) & Send` | May come last. Replaces [`time.elapsed`](time.md#measuring-elapsed-time) in a test. |
| `get` | `func get(_ key: K, _ load: () -> Result<V, E>) -> Result<V, E>` | Returns the value, or loads it. |
| `forget` | `func forget(_ key: K)` | Forgets one value, also one that is loading. |
| `forgetAll` | `func forgetAll()` | The same for all keys, one part of the cache after the other. |
| `count` | `func count() -> Int` | Counts the entries, with running loads and with ended values that nobody asked for since. |

- **`Send`**: Always `Send` (requires `K: Hashable & Send`, `V: Send` and `E: Send`).
- **`onExit` safety**: All methods can wait and are **not allowed** inside `onExit` or `Drop.drop()`.
- **`atMost`** is a strict bound and counts running loads. It must be at least 2, or the
  program stops. Recently used keys are preferred. A full cache holds between half of
  `atMost` and all of it. The *size* of a value is not bounded.
- **Without `lasting`** a value stays until it is forgotten or pushed out. Zero keeps
  nothing, but callers at the same moment still share one load.
- **`E`** is part of the type because those who wait get the same error. Use `Never` for
  a load that cannot fail.

Create a cache in `main` and pass it on. A module cannot hold one, as it cannot hold a mutex.

### Changing a value that is cached

Save the change first and then call `forget`. In the other order another task could load
the old row again in between. There is no `set`: two tasks that save and then set could do
so in different orders, and the cache would keep the older value.

```finch
import sync
import time

typealias Names = sync.Cache<Int, String, Never>

// One row of a table. A real program would ask its database.
class Row { let name: Mutex<String> }

func rename(_ names: Names, _ row: Row, _ id: Int, _ name: String) {
    _ = row.name.update { _ in name }
    names.forget(id)
}

func main() {
    let names = Names.new(atMost: 1_000, lasting: time.Duration.minutes(1))
    let row = Row(name: Mutex("wren"))
    precondition(names.get(7) { .ok(row.name.read()) } == .ok("wren"))
    rename(names, row, 7, "owl")
    precondition(names.get(7) { .ok(row.name.read()) } == .ok("owl"))
}
```

### Four things to know

**The key must contain everything that the answer depends on.** If two people see
different documents, the person is part of the key. Otherwise one of them sees what was
meant for the other. Any `Hashable` struct can be a key, such as
`struct Seen: Hashable, Equatable { let person: Int; let document: String }`.

**Do not load inside a transaction that has changed something.** The closure would see
your unsaved rows, and the cache would show them to everyone, even after a rollback.

**Each server has its own cache.** `forget` reaches one of them. The others keep the old
value until its time is over, so choose a time that you can live with.

**A cache is for work that takes long.** A call to another service or a sum over many
rows is worth keeping. A row that is read by its key usually is not. The cache does not
bound the number of *different* loads. A `Semaphore` in the closure does.

### An old value while a new one loads

With `staleFor`, one caller loads a new value after the old one has ended, and everybody
else gets the old one at once. Nobody else waits for the slow service.

```finch
import sync
import time

class Hand { let at: Atomic<Int> = Atomic(0) }

func main() {
    let hand = Hand()
    let prices = sync.Cache<String, Int, String>.new(
        atMost: 100, lasting: time.Duration.minutes(5), staleFor: time.Duration.minutes(1),
        clock: { time.Duration.milliseconds(hand.at.read()) })
    precondition(prices.get("tea") { .ok(3) } == .ok(3))
    _ = hand.at.add(300_000)

    // The caller that loads gets the error. The old value stays for the others.
    precondition(prices.get("tea") { .err("offline") } == .err("offline"))
    let next = prices.get("tea") {
        par let other = prices.get("tea") { .ok(100) }
        precondition(other == .ok(3))
        return .ok(4)
    }
    precondition(next == .ok(4))
}
```

The time of a value starts when its load *starts*. So `get` never returns data that was
read longer ago than `lasting` plus `staleFor`. The one exception is a caller who waited
for the load itself.

| The load took | What the cache keeps |
| --- | --- |
| Less than `lasting` | A fresh value |
| `lasting` or more, but less than `lasting` plus `staleFor` | A value that has already ended. The next caller loads, and the others get this one meanwhile. |
| `lasting` plus `staleFor`, or more | Nothing. Those who waited get the value. |

### What happens when something goes wrong

A loaded value is kept only if its load still has its place in the cache.

| Event | What happens |
| --- | --- |
| The load fails | Those who wait get the error. An old value that may still be shown stays, with its old end. |
| `forget` or `forgetAll` during a load | Those who already wait get the value, but it is not kept. Whoever asks after `forget` returned starts a new load. |
| The loader is cancelled | The next one who waits runs *its own* closure. If the key was forgotten meanwhile, it joins the newer load. |
| The loader is cancelled and nobody waits | The next caller loads. |
| A waiting task is cancelled | It leaves. The load goes on. |
| The closure traps | The program ends, as with every trap. |
| New keys push out a running load | Those who wait get the value, but it is not kept. |

Someone who waits for a loader with a limit of 50 ms may have to start again after 50 ms.
Finch cannot pass the work on, because the closure may use values of the cancelled task.

**A load must not ask for its own key.** It would wait for itself. The program stops and
names your line, also if other keys lie in between:

```text
finch runtime trap: this closure needs the key that it is working on at report.finch:4:21
```

Asking for a different key is fine. Let keys depend on each other in one direction only,
because two loads that ask for each other's keys can never finish.

### A test that does not wait

Pass a clock that the test moves, and no test has to sleep for five minutes.

```finch
import sync
import time

class Hand { let at: Atomic<Int> = Atomic(0) }

func main() {
    let hand = Hand()
    let cache = sync.Cache<String, Int, Never>.new(
        atMost: 10, lasting: time.Duration.minutes(5),
        clock: { time.Duration.milliseconds(hand.at.read()) })
    precondition(cache.get("oslo") { .ok(1) } == .ok(1))
    _ = hand.at.add(299_999)
    precondition(cache.get("oslo") { .ok(2) } == .ok(1))
    _ = hand.at.add(1)
    precondition(cache.get("oslo") { .ok(2) } == .ok(2))
}
```

**Reject** `staleFor` or `clock` without `lasting`. A value that never ends by time has
no old age to show, and nothing reads the clock (`E0236`).

```finch,compile_fail
import sync
import time

let cache = sync.Cache<String, Int, Never>.new(atMost: 10, staleFor: time.Duration.minutes(1))
```

---

## One-Time Init, Rate Limiting, Bounded Queues & Actor Cells

Alongside the low-level primitives above, `import sync` also provides reusable concurrency utilities:

- **`OnceFlag`**: Thread-safe (`Send`) one-shot latch backed by `Atomic<Int>`:
  - `OnceFlag.create() -> OnceFlag`, `isSet() -> Bool`, `tryClaim() -> Bool`, `callOnce(_ action: () -> Void) -> Bool`.
  - `callOnce` does not make the other callers wait. The action may still run when they get `false`, and a cancelled action does not run again.
- **`TokenBucket`**: Thread-safe (`Send`) token-bucket rate limiter backed by `Mutex`:
  - `TokenBucket.create(capacity: Int, initial: Int) -> TokenBucket`, `capacity() -> Int`, `available() -> Int`, `tryAcquire(_ count: Int) -> Bool`, `refill(_ count: Int) -> Int`.
- **`BoundedQueue<T: Send>`**: Thread-safe (`Send`) bounded FIFO queue backed by `Mutex`:
  - Methods: `capacity() -> Int`, `count() -> Int`, `isEmpty() -> Bool`, `isFull() -> Bool`.
  - Functions: `makeBoundedQueue<T: Send>(capacity: Int) -> BoundedQueue<T>`, `boundedQueueTryPush<T: Send>(_ queue: BoundedQueue<T>, _ item: T) -> Bool`, `boundedQueueTryPop<T: Send>(_ queue: BoundedQueue<T>) -> T?`, `boundedQueueSnapshot<T: Send>(_ queue: BoundedQueue<T>) -> [T]`.
- **`ActorCell<T: Send>`**: Lightweight actor-backed mutable cell wrapping `Service`:
  - `startActorCell<T: Send>(in scope: Scope, initial: T) -> Result<ActorCell<T>, StartupError<Never>>`
  - `actorCellGet<T: Send>(_ cell: ActorCell<T>) -> Result<T, ServiceError>`
  - `actorCellReplace<T: Send>(_ cell: ActorCell<T>, with next: T) -> Result<T, ServiceError>`

### Refilling a token bucket

`tryAcquire` takes the requested tokens only when enough are available.
Your program decides when to call `refill`. It returns the new total,
clamped to capacity even if the requested increase is `Int.max`.

```finch
import sync

func main() {
    let bucket = sync.TokenBucket.create(capacity: 10, initial: 3)
    precondition(bucket.tryAcquire(2))
    precondition(!bucket.tryAcquire(2))
    precondition(bucket.available() == 1)
    precondition(bucket.refill(Int.max) == 10)
}
```
