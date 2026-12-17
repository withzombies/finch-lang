# Task Isolation and `sending` Transfers

Finch guarantees memory safety and data-race freedom in safe code without lifetime annotations or a borrow checker on every reference. Instead, the compiler enforces a small set of **task isolation** rules that match how you already model data with `struct` and `class`.

## Value sharing with `Send`

A type is `Send` when it is safe to share or copy across concurrent tasks. You rarely write `Send` manually — the compiler derives it automatically:

- **Primitives and value collections:** `Int`, `UInt`, `Float64`, `Bool`, `String`, `Void`, `Range`, `[T]`, `[K: V]`, `Set<T>`, `T?`, `Result<T, E>`, and tuples are `Send` whenever their element types are `Send`.
- **`struct` and `enum`:** Automatically `Send` when every stored field or payload is `Send`.
- **Concurrent runtime handles:** `Atomic<Int>`, `Mutex<T>` (where `T: Send`), `Semaphore`, `Service<State>`, `Cancellation`, `io.Socket`, and `io.Listener` are `Send`.

Because `Trip` holds a `String` and an `Int`, it is `Send`, so two `par let` tasks can read it simultaneously with zero copying overhead:

```finch
struct Trip {
    let city: String
    let nights: Int
}

# enum CostError { case unavailable }
# func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(320) }
# func hotel(_ trip: Trip) -> Result<Int, CostError> { .ok(180 * trip.nights) }
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

## Why classes stay task-local

A `class` has shared mutable identity: two variables can point to the same instance and mutate its `var` fields. If two green threads held references to the same `class` instance at the same time, they could race on its fields.

Therefore, **ordinary `class` instances are never `Send`**. You can alias and mutate a class freely inside one task, but the compiler rejects sharing it across parallel tasks:

```finch,compile_fail
class Connection {
    var queriesRun: Int = 0
}

# func runQuery(_ conn: Connection, sql: String) -> Int {
#     let _ = sql
#     conn.queriesRun += 1
#     return conn.queriesRun
# }
func badParallelQueries(_ conn: Connection) {
    let alias = conn

    // Compile-time error: `Connection` is not `Send` and cannot be shared across tasks
    par let a = runQuery(conn, sql: "SELECT 1")
    par let b = runQuery(alias, sql: "SELECT 2")
}
```

Notice that creating an alias (`let alias = conn`) does not fool the compiler — both `conn` and `alias` remain confined to the owning task.

When multiple tasks truly need to coordinate around mutable state, choose one of Finch's race-free tools from the next chapter:

- Put the class inside an actor owned by a single task via [`Service<State>`](actors-locks-and-cleanup.md#actors-with-servicestate).
- Wrap an immutable value type inside a [`Mutex<T>`](actors-locks-and-cleanup.md#value-owning-mutexes-and-syncwithlocks).
- Use an [`Atomic<Int>`](actors-locks-and-cleanup.md#atomic-counters-and-module-state) for lock-free counters.
- Hand the object off **exclusively** to another task using `sending`.

## Exclusive ownership transfer with `sending`

Sometimes a task builds a mutable class object — like a byte buffer or parsed batch — and then hands it off permanently to another task. Mark the receiving parameter with `sending`:

```finch
class WorkBuffer {
    var bytes: [Int]
}

func submit(_ buffer: sending WorkBuffer) {
    // This function (or a task it spawns) now exclusively owns `buffer`.
    print("processing \(buffer.bytes.count) bytes")
}

func main() {
    let batch = WorkBuffer(bytes: [10, 20, 30])
    batch.bytes = batch.bytes.appending(40)

    // Transfer exclusive ownership — valid because `batch` is never used again here.
    submit(batch)
}
```

### Sender-side alias invalidation

For an exclusive transfer to be data-race free, **no alias in the sending task may touch the transferred object afterward**. The compiler tracks which bindings can reach the same task-local object (its *region*) and invalidates **every** alias on the sender side at the transfer point.

Reading a second binding after transferring the first is rejected at compile time:

```finch,compile_fail
class Buffer {
    var bytes: [Int]
}

func consume(_ b: sending Buffer) {
    let _ = b
}

func badTransfer() {
    let original = Buffer(bytes: [1, 2, 3])
    let alias = original

    consume(original)

    // Compile-time error:
    // cannot use `alias` after its region was transferred
    print(alias.bytes.count)
}
```

This same check catches aliases hidden inside structs, enums, or closures:

- If a `Buffer` was placed into `let job = Job.pending(buf)` and you transfer `buf`, reading `job` afterward is rejected.
- If a closure captures `buf` and passes it to a `sending` parameter, the compiler treats that closure as single-shot and rejects passing it to a helper (like `twice(work)`) that might invoke it more than once.

## Reading compiler isolation diagnostics

When the compiler flags an isolation error, the diagnostic tells you which boundary was crossed and why:

| Diagnostic situation | What it means | Typical fix |
| --- | --- | --- |
| Value of non-`Send` type captured in `par let` / `scope.spawn` / `Service.call` | A task-local `class` or mutable local `var` was shared across tasks | Convert data to a `struct`, snapshot the value before spawning, wrap state in a `Mutex<T>`, or route access through a `Service<State>` |
| `cannot use '<name>' after its region was transferred` | An alias of a value handed to a `sending` parameter was accessed afterward | Finish all reads/writes before the transfer, or copy the needed value fields out first |
| `closure gives away captured '<name>' via 'sending', but may be invoked more than once` | A closure transfers a captured object via `sending`, but the callee could call it repeatedly | Construct the object inside the closure, or call the closure directly once |

Now that you understand how Finch keeps tasks isolated, let's explore the structured primitives for cleanup, shared state, actors, and streams in [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](actors-locks-and-cleanup.md).
