# Standard Library Overview

Welcome to Part VI of **The Finch Programming Language**: the API reference for the **Finch Standard Library**. This reference documents every built-in type, trait, prelude function, compiler-provided module, and pure-Finch library module included with Finch. If you are new to the language, start with [Welcome to Finch](../intro.md) in Part I.

## How the Standard Library Is Organized

Finch divides its standard library into three layers so everyday code stays terse while concurrency, I/O, and serialization boundaries remain explicit:

| Layer | Availability | Modules / Contents |
| :--- | :--- | :--- |
| **Prelude** | Always in scope (no `import` needed) | Five functions (`print`, `assert`, `precondition`, `scoped`, `withScope`), core traits (`Equatable`, `Hashable`, `Comparable`, `Display`, `Debug`, `Default`, `Iterable`, `Cursor`, `Drop`, `Send`, `Encode`, `Decode`, `Encoder`, `Decoder`, `RecordDecoder`), primitives, `String`, `Array`, `Dictionary`/`Map`, `Set`, `Optional`, `Result`, `Never`, `Field`, `Ordering`, `NormalizationForm`, `Range`/`ClosedRange`, and runtime handle/error types. |
| **Built-in Standard Modules** | Explicit `import <module>` | [`tasks`](tasks.md), [`sync`](sync.md), [`streams`](streams.md), [`io`](io.md), [`Json`](codecs.md#json-module), and [`Tiny`](codecs.md#tiny-module). |
| **Pure-Finch `stdlib/` Modules** | Pure Finch source modules under `stdlib/` | Higher-level value types, algorithms, containers, time utilities, path/address parsing, and concurrency/stream/codec helpers written directly in safe Finch. |

### Built-in Modules at a Glance

```finch
import tasks
import sync
import streams
import io
import Json
import Tiny
```

- **[`tasks`](tasks.md)** — Structured green-thread concurrency: `Scope`, `par let`, `withScope`, `Cancellation`, `withTimeout`, `withCancellation`, `parRace`, `sleep`, and `yieldNow`.
- **[`sync`](sync.md)** — Cross-task coordination: `Atomic<Int>`, `Mutex<T>`, `sync.withLocks` (2–10 locks), `Semaphore`, and `Service<State>`.
- **[`streams`](streams.md)** — Pull-based lazy iteration and concurrent fan-in/fan-out: `Stream<T>`, `streams.chain`, `streams.zip`, `streams.merge`, `.buffer(capacity:)`, `.latest()`, `.parMap(limit:)`, and `.parEach(limit:)`.
- **[`io`](io.md)** — Non-blocking `kqueue`-backed networking (`Listener`, `Socket`) and task-local files (`File`, `Reader`), all reporting failures via `Result<T, IOError>`.
- **[`Json`](codecs.md#json-module) & [`Tiny`](codecs.md#tiny-module)** — Strict record codecs built on `Encode` / `Decode` synthesis and the `Encoder` / `Decoder` / `RecordDecoder` traits.

### Pure-Finch `stdlib/` Modules

The `stdlib/` package (`stdlib/finch.toml`) organizes reusable pure-Finch libraries across 13 modules:

| Module | Reference Chapter |
| :--- | :--- |
| `stdlib/core/traits.finch` | [Prelude & Core Traits](prelude.md#pure-finch-trait-utilities-stdlibcoretraitsfinch) |
| `stdlib/core/math.finch` | [Primitives & Math](primitives-and-math.md#pure-finch-math-module-stdlibcoremathfinch) |
| `stdlib/core/option_result.finch` | [Optional, Result & Algebraic Helpers](option-and-result.md#pure-finch-algebraic-types--combinators-stdlibcoreoption_resultfinch) |
| `stdlib/core/strings.finch` | [UTF-8 Strings & Text](strings.md#pure-finch-string--parsing-module-stdlibcorestringsfinch) |
| `stdlib/core/collections.finch`, `stdlib/core/queues_and_bags.finch` | [Collections & Containers](collections.md#pure-finch-algorithms--containers-stdlibcorecollectionsfinch--stdlibcorequeues_and_bagsfinch) |
| `stdlib/time/duration.finch` | [Time & Duration](time.md) |
| `stdlib/tasks/tasks.finch` | [Structured Concurrency (`tasks`)](tasks.md#pure-finch-task-utilities-stdlibtaskstasksfinch) |
| `stdlib/sync/sync.finch` | [Synchronization & Services (`sync`)](sync.md#pure-finch-synchronization-primitives-stdlibsyncsyncfinch) |
| `stdlib/streams/streams.finch` | [Streams & Pull Iteration (`streams`)](streams.md#pure-finch-stream-reducers-stdlibstreamsstreamsfinch) |
| `stdlib/io/io.finch`, `stdlib/io/path_and_addr.finch` | [Non-Blocking I/O & Paths (`io`)](io.md#scoped-resource-wrappers-stdlibioiofinch) |
| `stdlib/codec/codecs.finch` | [Codecs (`Json` & `Tiny`)](codecs.md#pure-finch-codec-helpers-stdlibcodeccodecsfinch) |

## Value vs. Reference Semantics

Every type in the Finch Standard Library has clear, predictable ownership and aliasing semantics:

- **Value types (`struct`, `enum`, tuples, primitives, `String`, `Array<T>`, `Dictionary<K, V>`, `Set<T>`)** behave like independent copies on assignment and parameter passing. Receivers on struct and collection methods are immutable: transformations return a replacement value (for example, `items.appending(x)` or `config.copy(retries: 5)`).
- **Copy-on-write (CoW) buffers** back `String`, `Array<T>`, `Dictionary<K, V>`, and `Set<T>`. Copying a collection increments a reference count in O(1); mutation copies the backing buffer only when it is shared (or pinned by a foreign borrow). When a buffer is uniquely owned on the current task, updates mutate in place and lazily demote from atomic to non-atomic reference counts when safe.
- **Reference types (`class` and runtime handles)** have identity and are managed by automatic reference counting (ARC). User-defined `class` types are always **task-local** and never conform to `Send`. Runtime handles fall into two explicit groups:
  - **Task-local handles** (`Scope`, `Hasher`, `File`, `Reader`, and all `Cursor` implementations) cannot cross task boundaries.
  - **Thread-safe `Send` handles** (`Atomic<Int>`, `Mutex<T>` where `T: Send`, `Semaphore`, `Service<State>`, `Cancellation`, `Socket`, `Listener`) are safe to share across green threads.

## `Send` and Isolation Contracts

Finch guarantees memory safety and data-race freedom in safe code through compile-time `Send` derivation (see [Task Isolation and `sending` Transfers](../isolation-and-sending.md) for the tutorial walkthrough):

- `Send` is **compiler-derived** and cannot be implemented manually (`impl Send for T` is rejected).
- Primitives, `String`, tuples of `Send` types, `struct`s and `enum`s whose stored fields are all `Send`, and `Array`/`Dictionary`/`Set`/`Optional`/`Result`/`Stream` of `Send` elements are automatically `Send`.
- `Service<State>` is **always `Send`** even when `State` is a task-local `class`, because `State` lives exclusively on the service's single owner task.
- Unrestricted closures `(A) -> B` are not `Send` at the type level; the compiler verifies task-crossing closures (`scope.spawn`, `par let`, `parMap`, `Service.call`, `parRace`) directly at call sites and through forwarding helpers.
- Exclusive ownership transfer (`sending`) invalidates all sender-side bindings and aliases to the transferred value.

## Exit-Action (`onExit` and `Drop`) Safety Contracts

Cleanup code inside [`scoped { ... } onExit: { ... }`](prelude.md#scoped) and [`Drop.drop()`](prelude.md#drop) is statically checked by the compiler to be **bounded, infallible, and non-suspending** (see [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](../actors-locks-and-cleanup.md) for guided examples):

- **Allowed inside `onExit` / `Drop.drop()`**: local value computation, `assert`, `precondition`, checked/saturating/clamping integer operations, `Atomic` (`read`, `add`, `fetchAdd`), `Cancellation` (`cancel`, `isCancelled`), `Mutex.unlock()`, `Semaphore.release()`, `Socket.close()`, `Listener.close()`, `Listener.localPort()`, `File.close()`, and user functions whose transitive call graph is proven exit-safe.
- **Rejected inside `onExit` / `Drop.drop()`**: operations that park or suspend (`print`, `tasks.sleep`, `tasks.yieldNow`, `tasks.withTimeout`, `Mutex.read`/`update`/`withLock`, `sync.withLocks`, `Semaphore.acquire`/`withPermit`, `Service.call`, socket/file read/write/accept/connect), operations that spawn child tasks (`withScope`, `scope.spawn`, `scope.serve`, `parRace`, `parMap`, `parEach`, `streams.merge`, `.buffer`, `.latest`), and unaudited foreign calls.

Each API section in this reference notes both its **`Send`** status and its **`onExit` safety**.

## Running Tests with `finch test` and `finchc test`

Finch packages and standalone files use `@Test` functions and `#expect(...)` assertions (see [Testing, Formatting, and Editor Setup](../testing-formatting-and-editors.md)):

```finch
@Test
func additionWorks() {
    #expect(19 + 23 == 42)
}
```

- **Package or workspace tests (Cargo-style)**:
  ```sh
  finch test
  finch test --workspace
  finch test -p my_pkg filter_name
  ```
- **Single-file compiler test runner**:
  ```sh
  finchc test stdlib/core/math.finch
  ```
- **Formatting checks**:
  ```sh
  finch fmt --check
  ```

## Reading Signatures in This Reference

Finch uses **ordered argument labels** as part of a callable's name:

- A parameter written `_ value: T` omits its label at the call site: `f(x)`.
- A parameter written `limit: Int = 0` requires the label when supplied (`limit: 8`) and may be omitted when a default is specified.
- The first trailing closure is written unlabeled; subsequent trailing closures carry their parameter label in declaration order (as in `scoped { ... } onExit: { ... }`).
- `Result<T, E>` always spells both success and error types explicitly. Propagation uses postfix `?`, and member access after propagation uses parentheses: `(fetchUser()?).name`.
