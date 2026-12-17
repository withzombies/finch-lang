# Standard Library Overview

Welcome to Part VI of **The Finch Programming Language**: the API reference for the **Finch Standard Library**. This reference documents every prelude function, core type, trait, and standard module included with Finch. If you are new to the language, start with [Welcome to Finch](../intro.md) in Part I.

## How the Standard Library Is Organized

Finch organizes its standard library into two parts so everyday code stays concise while concurrency, I/O, math, text utilities, collections, and serialization boundaries remain explicit:

| Part | Availability | Modules / Contents |
| :--- | :--- | :--- |
| **Prelude** | Always in scope (no `import` needed) | Five functions (`print`, `assert`, `precondition`, `scoped`, `withScope`), core traits (`Equatable`, `Hashable`, `Comparable`, `Display`, `Debug`, `Default`, `Iterable`, `Cursor`, `Drop`, `Send`, `Encode`, `Decode`, `Encoder`, `Decoder`, `RecordDecoder`), primitives, `String`, `Array`, `Dictionary`/`Map`, `Set`, `Optional`, `Result`, `Never`, `Field`, `Ordering`, `NormalizationForm`, `Range`/`ClosedRange`, and core handle/error types. |
| **Standard Library Modules** | Explicit `import <module>` | [`tasks`](tasks.md), [`sync`](sync.md), [`streams`](streams.md), [`io`](io.md), [`time`](time.md), [`math`](primitives-and-math.md#checked-math--numeric-utilities-import-math), [`strings`](strings.md#integer-parsing-formatting--text-utilities-import-strings), [`collections`](collections.md#sequence-algorithms--additional-containers-import-collections), [`Json`](codecs.md#json-module), [`Tiny`](codecs.md#tiny-module), and [`codec`](codecs.md#round-trip--patch-helpers-import-codec). |

### Standard Library Modules at a Glance

```finch
import tasks
import sync
import streams
import io
import time
import math
import strings
import collections
import Json
import Tiny
import codec
```

| Module | Key APIs | Reference Chapter |
| :--- | :--- | :--- |
| `import tasks` | `Scope`, `par let`, `withScope`, `Cancellation`, `CancellationError`, `withTimeout`, `TimeoutError`, `withCancellation`, `parRace`, `sleep`, `yieldNow`, `RetryPolicy`, `retry`, `retryWithPolicy`, `parMapFallible`, `parFilter` | [Structured Concurrency (`tasks`)](tasks.md) |
| `import sync` | `Atomic<Int>`, `Mutex<T>`, `sync.withLocks` (2–10 locks), `Semaphore`, `Service<State>`, `StartupError`, `ServiceError`, `OnceFlag`, `TokenBucket`, `BoundedQueue`, `ActorCell` | [Synchronization & Services (`sync`)](sync.md) |
| `import streams` | `Stream<T>`, `streams.chain`, `streams.zip`, `streams.merge`, `.buffer(capacity:)`, `.latest()`, `.parMap(limit:)`, `.parEach(limit:)`, `takeStream`, `dropStream`, `foldStream`, `countStream`, `anyStream`, `allStream`, `collectFallibleStream` | [Streams & Pull Iteration (`streams`)](streams.md) |
| `import io` | Non-blocking `Listener`, `Socket`, task-local `File`, `Reader`, `IOError`, `withFile`, `withListener`, `withConnection`, `sendAndReceiveLine`, `HostPort`, `AddrParseError`, and POSIX path helpers | [Non-Blocking I/O & Paths (`io`)](io.md) |
| `import time` | `Duration` (immutable non-negative elapsed time, timeout, and backoff value type) | [Time & Duration](time.md) |
| `import math` | `MathError`, `abs`, `signum`, `min`, `max`, `clamp`, `checkedClamp`, `gcd`, `lcm`, `checkedPow`, `divEuclid`, `remEuclid`, `isEven`, `isOdd`, `isPowerOfTwo`, `nextPowerOfTwo`, `midpoint`, `sumInts`, `productInts`, and floating-point helpers | [Primitives & Math](primitives-and-math.md#checked-math--numeric-utilities-import-math) |
| `import strings` | `ParseIntError`, `parseInt`, `formatInt`, `padLeft`, `padRight`, `trimPrefix`, `trimSuffix`, `splitOnce`, `lines`, `words`, `repeatString`, `commonPrefix`, `isAscii`, `isAsciiDigits`, `countOccurrences`, `reverseClusters` | [UTF-8 Strings & Text](strings.md#integer-parsing-formatting--text-utilities-import-strings) |
| `import collections` | `Pair`, `Either`, `Queue`, `Stack`, `Counter`, `MultiMap`, `chunked`, `windowed`, `partitioned`, `deduped`, `zipArrays`, `binarySearch`, `groupBy`, `invertMap`, `frequencies`, `zipOptions`, `zipResults`, `collectResults`, `partitionResults`, `flattenOption`, `minByKey`, `maxByKey`, `isSorted`, `hashCombine` | [Collections & Containers](collections.md#sequence-algorithms--additional-containers-import-collections), [Optional, Result & Algebraic Helpers](option-and-result.md#algebraic-types--batch-combinators-import-collections), [Prelude & Core Traits](prelude.md#comparison-hashing--trait-utilities-import-collections) |
| `import Json`, `import Tiny`, `import codec` | Strict record codecs (`Json.encode`/`decode`, `Tiny.encode`/`decode`), `roundTripJson`, `roundTripTiny`, `TinyRoundTripError`, `applyField`, `isMissingKeyError`, `isUnknownKeyError`, `CodecValue` | [Codecs (`Json` & `Tiny`)](codecs.md) |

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
  finchc test my_test.finch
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
