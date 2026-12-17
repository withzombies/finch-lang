# Structured Concurrency (`tasks`)

```finch
import tasks
```

Finch schedules green threads across an M:N pool of OS threads. Ordinary functions can suspend transparently on I/O, timers, locks, and service calls—there is no `async` or `await` syntax, and no detached background tasks. Every concurrent child belongs to a structured scope and is drained before that scope exits.

> **Guide:** See [Green Threads, `par let`, and Scoped Tasks](../green-threads.md) and [Task Isolation and `sending` Transfers](../isolation-and-sending.md) for guided concurrency walkthroughs.

---

## `par let` — Fixed Parallel Bindings

Use `par let` when a fixed set of independent operations should run concurrently:

```finch
# struct Profile { let id: Int }
# struct Metrics { let count: Int }
# struct Dashboard { let profile: Profile; let metrics: Metrics }
# enum AppError { case offline }
# func fetchProfile(_ id: Int) -> Result<Profile, AppError> { .ok(Profile(id: id)) }
# func fetchMetrics(_ id: Int) -> Result<Metrics, AppError> { .ok(Metrics(count: id)) }
func loadDashboard(_ id: Int) -> Result<Dashboard, AppError> {
    par let profile = fetchProfile(id)?
    par let metrics = fetchMetrics(id)?
    return .ok(Dashboard(profile: profile, metrics: metrics))
}
```

- **With postfix `?`**: If either branch returns `.err(e)`, the runtime immediately requests cancellation of its sibling tasks and wakes the parent, even if the binding is never read. Siblings are drained before returning `.err(e)`.
- **Without `?`**: The `Result<T, E>` stays ordinary data; both tasks run to completion and you inspect each result explicitly.
- **Isolation**: Captures and returned values crossing into or out of a `par let` child must be `Send` (or transferred via `sending`).

---

## `Scope` and `withScope`

`Scope` is the task-local handle passed to the closure of [`withScope`](prelude.md#withscope). It cannot conform to `Send` and cannot escape its `withScope` block.

### Methods on `Scope`

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `spawn` | `func spawn(_ work: () -> Void)` | No (spawns) | Starts a dynamic child green thread owned by `scope`. Captures must be `Send`. |
| `serve` | `func serve<State, E: Send>(_ service: Service<State>, _ makeState: () -> Result<State, E>) -> Result<Void, StartupError<E>>` | No (spawns/parks) | Starts a [`Service<State>`](sync.md#servicestate-structured-actors) owner task inside `scope`, runs `makeState` on the owner task, and waits for startup readiness. |

### Draining Guarantees

When a `withScope` block finishes normally, it waits for every spawned child to complete before returning (while signalling service owner shutdown hooks on scope exit). If the enclosing task or scope is cancelled, unfinished children are cancelled and drained before `withScope` unwinds.

```finch
let hits = Atomic(0)
withScope { scope in
    for _ in 0..<8 {
        scope.spawn {
            let _ = hits.add(1)
        }
    }
}
assert(hits.read() == 8)
```

---

## `Cancellation` and `CancellationError<E>`

`Cancellation` is a `Send`, monotonically latching cancellation token for cancelling a group of operations together. Once cancelled, it **cannot be reset** (there is intentionally no `reset()` method).

```finch
# import tasks
let stop = tasks.Cancellation() // or Cancellation()
```

### Methods on `Cancellation`

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `cancel` | `func cancel() -> Void` | **Yes** | Latches the token into the cancelled state and wakes waiting boundaries. |
| `isCancelled` | `func isCancelled() -> Bool` | **Yes** | Returns `true` if `cancel()` has been called. |

### `CancellationError<E>`

```finch
pub enum CancellationError<E> {
    case cancelled
    case operation(E)
}
```

Distinguishes cancellation of the boundary (`.cancelled`) from a domain failure returned by the inner operation (`.operation(e)`). Derived `Send` when `E: Send`.

### `tasks.withCancellation`

```finch,ignore
pub func withCancellation<T, E>(
    _ stop: Cancellation,
    _ body: () -> Result<T, E>
) -> Result<T, CancellationError<E>>
```

Runs `body` inside a cancellation boundary linked to `stop`.

- If `stop` is cancelled before or during `body`, child tasks in the boundary are cancelled and drained, and `withCancellation` returns `.err(.cancelled)`.
- If `body` returns `.err(e)` without cancellation, returns `.err(.operation(e))`.
- If `body` returns `.ok(v)`, returns `.ok(v)`.

---

## Timeouts (`tasks.withTimeout` & `TimeoutError<E>`)

### `TimeoutError<E>`

```finch
pub enum TimeoutError<E> {
    case expired
    case operation(E)
}
```

Derived `Send` when `E: Send`.

### `tasks.withTimeout`

```finch,ignore
pub func withTimeout<T, E>(
    milliseconds: Int,
    _ work: () -> Result<T, E>
) -> Result<T, TimeoutError<E>>
```

- **Suspension / `onExit`**: Parks on a timer and creates a bounded child scope; **not allowed** in `onExit` or `Drop.drop()`.
- **Behavior**: Cancels and drains `work` if `milliseconds` elapses first, returning `.err(.expired)`. Otherwise maps `.ok(v)` to `.ok(v)` and `.err(e)` to `.err(.operation(e))`.

```finch,no_run
import tasks

# enum ConfigError { case missing }
# func fetchRemoteConfig() -> Result<String, ConfigError> { .ok("ok") }
# func useConfig(_ cfg: String) { let _ = cfg }
# func handleError(_ err: ConfigError) { let _ = err }
let result = tasks.withTimeout(milliseconds: 500) {
    fetchRemoteConfig()
}
match result {
    case let .ok(cfg) => useConfig(cfg)
    case .err(.expired) => print("timed out")
    case let .err(.operation(err)) => handleError(err)
}
```

---

## Racing, Sleeping & Yielding

### `tasks.parRace`

```finch,ignore
pub func parRace<T: Send>(_ first: () -> T, _ second: () -> T) -> T
```

Runs `first` and `second` concurrently as sibling child tasks. As soon as either finishes, requests cancellation of the loser, drains it cleanly, and returns the winner's value.

- **`onExit` safety**: **Not allowed** (spawns and parks).

### `tasks.sleep`

```finch,ignore
pub func sleep(milliseconds: Int) -> Void
```

Suspends the current green thread for at least `milliseconds` without blocking its OS worker thread. Responds promptly to task cancellation.

- **`onExit` safety**: **Not allowed** (parks).

### `tasks.yieldNow`

```finch,ignore
pub func yieldNow() -> Void
```

Yields the current green thread back to the scheduler run queue so other ready green threads can make progress.

- **`onExit` safety**: **Not allowed** (parks).

---

## Retries & Fallible Parallel Combinators

The `tasks` module also includes bounded retry policies and fallible parallel collection helpers:

### `RetryPolicy`

```finch
pub struct RetryPolicy: Equatable, Debug, Encode, Decode {
    pub let maxAttempts: Int
    pub let delayMs: Int
}
```

Value `struct` (`Send`) describing bounded retry behavior:

| Member | Signature | Description |
| :--- | :--- | :--- |
| `immediate` | `pub static func immediate(attempts: Int) -> RetryPolicy` | Creates a policy with `delayMs: 0`. |
| `fixed` | `pub static func fixed(attempts: Int, delayMs: Int) -> RetryPolicy` | Creates a policy with a fixed delay between retries. |
| `isValid` | `pub func isValid() -> Bool` | `true` when `maxAttempts > 0` and `delayMs >= 0`. |

### Helper Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `retry` | `pub func retry<T, E>(attempts: Int, delayMs: Int, operation: () -> Result<T, E>) -> Result<T, E>` | Runs `operation` up to `attempts` times, sleeping `delayMs` between failed attempts; returns the first `.ok` or the final `.err`. |
| `retryWithPolicy` | `pub func retryWithPolicy<T, E>(_ policy: RetryPolicy, operation: () -> Result<T, E>) -> Result<T, E>` | Executes `operation` using `policy.maxAttempts` and `policy.delayMs`. |
| `parMapFallible` | `pub func parMapFallible<T: Send, U: Send, E: Send>(_ items: [T], limit: Int, transform: (T) -> Result<U, E>) -> Result<[U], E>` | Applies a fallible `transform` concurrently with concurrency `limit`, returning `.err` on the first failure. |
| `parFilter` | `pub func parFilter<T: Send>(_ items: [T], limit: Int, predicate: (T) -> Bool) -> [T]` | Evaluates `predicate` concurrently across `items` (bounded by `limit`) and collects matching elements. |
