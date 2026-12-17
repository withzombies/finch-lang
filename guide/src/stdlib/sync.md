# Synchronization & Services (`sync`)

```finch
import sync
```

The `sync` module provides `Atomic<Int>`, `Mutex<T>`, deadlock-free multi-lock acquisition via `sync.withLocks`, `Semaphore`, `Service<State>`, and higher-level concurrency utilities including `OnceFlag`, `TokenBucket`, `BoundedQueue`, and `ActorCell`.

> **Guide:** See [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](../actors-locks-and-cleanup.md) and [Task Isolation and `sending` Transfers](../isolation-and-sending.md) for patterns and examples.

> **Module state rule**: Process-wide module-level `let` bindings are permitted only for immutable constants, `Atomic<Int>`, and `Service<State>` handles. Pass `Mutex<T>` and `Semaphore` instances explicitly as dependencies.

---

## `Atomic<Int>`

Lock-free 64-bit atomic integer counter.

- **Construction**: `Atomic(0)` or `sync.Atomic(0)`.
- **`Send`**: Always `Send`.
- **Overflow**: Checked—overflowing an atomic addition traps cleanly rather than silently wrapping.
- **`onExit` safety**: All three methods are **audited exit-safe**.

| Method | Signature | Returns |
| :--- | :--- | :--- |
| `read` | `func read() -> Int` | Atomic snapshot of the current value. |
| `add` | `func add(_ delta: Int) -> Int` | Performs one atomic addition and returns the **new** value (`old + delta`). |
| `fetchAdd` | `func fetchAdd(_ delta: Int) -> Int` | Performs one atomic addition and returns the **previous** value (`old`). |

```finch
let counter = Atomic(0)
let prev = counter.fetchAdd(1)  // 0
let curr = counter.add(4)       // 5
assert(prev == 0 && curr == 5 && counter.read() == 5)
```

---

## `Mutex<T>`

A `Mutex<T>` **owns** its protected value `T` (where `T: Send`). Callers cannot hold raw mutable pointers into the guarded data; they read snapshots or submit replacement values.

- **Construction**: `Mutex(initialValue)` or `sync.Mutex(initialValue)` (compile-time error if `T` is not `Send`).
- **`Send`**: `Send` when `T: Send`.
- **Suspension inside lock bodies**: Permitted without compiler warnings. Lock ownership stays with the green thread while suspended; runtime diagnostics detect long-held or stalled waits.
- **Cancellation & committed grants**: Once a mutex grant is assigned to a waiting task, the grant is committed before checking cancellation and released cleanly via `onExit` even if the body is skipped.

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `read` | `func read() -> T` | No (parks) | Acquires the lock, copies a snapshot of `T`, and releases the lock. |
| `update` | `func update(_ transform: (T) -> T) -> T` | No (parks) | Passes the current value to `transform`, stores the returned replacement, and returns the **previous** value. |
| `withLock` | `func withLock<R>(_ body: (T) -> (T, R)) -> R` | No (parks) | Atomically updates the stored value and returns a separate reply `R` from `(replacement, reply)`. |
| `unlock` | `func unlock() -> Void` | **Yes** | Low-level exit-safe release used by scoped lock helpers. |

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

- **Distinctness**: Passing the same mutex twice is rejected at runtime.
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

- **Construction**: `Semaphore(permits)` or `sync.Semaphore(permits)`.
- **`Send`**: Always `Send`.
- **Committed grants**: Just like `Mutex`, a permit granted while waking is committed and released once via cleanup even if cancellation fires before the body runs.

```finch
pub enum PermitAttempt {
    case granted
    case busy
}
```

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `withPermit` | `func withPermit<T>(_ work: () -> T) -> T` | No (parks) | Waits for a permit, runs `work()`, and releases the permit on every exit path. |
| `tryWithPermit` | `func tryWithPermit<T>(_ work: () -> T) -> T?` | Conditional | Non-blocking attempt: runs `work()` and returns `.some(result)` if a permit was immediately available, or `nil` if busy. |
| `acquire` | `func acquire() -> Void` | No (parks) | Acquires one permit, suspending until available. |
| `tryAcquire` | `func tryAcquire() -> PermitAttempt` | **Yes** | Non-blocking acquisition returning `.granted` or `.busy`. |
| `release` | `func release() -> Void` | **Yes** | Releases one permit back to the semaphore. |

---

## `Service<State>` (Structured Actors)

`Service<State>` is Finch's actor primitive. There is no special `actor` keyword: a `Service<State>` handle routes typed closures to a single owner green thread started via `scope.serve`.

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

### Methods

| Operation | Signature | `onExit` Safe | Description |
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

## One-Time Init, Rate Limiting, Bounded Queues & Actor Cells

Alongside the low-level primitives above, `import sync` also provides reusable concurrency utilities:

- **`OnceFlag`**: Thread-safe (`Send`) one-shot latch backed by `Atomic<Int>`:
  - `OnceFlag.create() -> OnceFlag`, `isSet() -> Bool`, `tryClaim() -> Bool`, `callOnce(_ action: () -> Void) -> Bool`.
- **`TokenBucket`**: Thread-safe (`Send`) token-bucket rate limiter backed by `Mutex`:
  - `TokenBucket.create(capacity: Int, initial: Int) -> TokenBucket`, `capacity() -> Int`, `available() -> Int`, `tryAcquire(_ count: Int) -> Bool`, `refill(_ count: Int) -> Int`.
- **`BoundedQueue<T: Send>`**: Thread-safe (`Send`) bounded FIFO queue backed by `Mutex`:
  - Methods: `capacity() -> Int`, `count() -> Int`, `isEmpty() -> Bool`, `isFull() -> Bool`.
  - Functions: `makeBoundedQueue<T: Send>(capacity: Int) -> BoundedQueue<T>`, `boundedQueueTryPush<T: Send>(_ queue: BoundedQueue<T>, _ item: T) -> Bool`, `boundedQueueTryPop<T: Send>(_ queue: BoundedQueue<T>) -> T?`, `boundedQueueSnapshot<T: Send>(_ queue: BoundedQueue<T>) -> [T]`.
- **`ActorCell<T: Send>`**: Lightweight actor-backed mutable cell wrapping `Service`:
  - `startActorCell<T: Send>(in scope: Scope, initial: T) -> Result<ActorCell<T>, StartupError<Never>>`
  - `actorCellGet<T: Send>(_ cell: ActorCell<T>) -> Result<T, ServiceError>`
  - `actorCellReplace<T: Send>(_ cell: ActorCell<T>, with next: T) -> Result<T, ServiceError>`
