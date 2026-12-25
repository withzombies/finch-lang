# Prelude & Core Traits

[API reference](../api/index.md) · [`prelude`](../api/prelude.md)

The Finch prelude is automatically available in every module without an `import` statement. It stays intentionally minimal: **five free functions** and the core vocabulary traits that power operators, collections, iteration, serialization, and resource cleanup.

> **Guide:** For tutorial walkthroughs of these features, see [Traits, Generics, and Existentials](../traits-and-generics.md), [Structs, Synthesized `copy`, and Classes](../structs-and-classes.md), and [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](../actors-locks-and-cleanup.md).

---

[`Decimal`](decimal-and-money.md), the exact decimal number, is in scope
without an import too. It is written in Finch in the module `decimal`, and
the compiler loads it for a module that writes its name.

## Prelude Functions

### `print`

```finch,ignore
pub func print<T: Display>(_ value: T)
```

Writes the `Display` representation of `value` followed by a newline to standard output.
See [Using `print` and f-strings](../printing-and-formatting.md)
for examples of combining values, aligning columns and inspecting strings.

- **Suspension**: Can park on output I/O.
- **`onExit` safety**: **Not allowed** inside `onExit` or `Drop.drop()`.

```finch
print("hello, finch")
print(42)
```

### `assert`

```finch,ignore
pub func assert(_ condition: Bool)
```

Checks an internal invariant. Finch evaluates the condition once in
every build. A false condition traps only when debug assertions are
enabled. In a release build, the condition still runs, including any
side effects. Use `precondition` if a failure must always stop the program.

- **`onExit` safety**: **Audited exit-safe** (allowed in `onExit` and `Drop.drop()`).

### `precondition`

```finch,ignore
pub func precondition(_ condition: Bool)
```

Verifies a caller contract (for example, valid capacity or index bounds). Traps in all build modes if `condition` is `false`.

- **`onExit` safety**: **Audited exit-safe** (allowed in `onExit` and `Drop.drop()`).

### `scoped`

Finch provides two overloads of `scoped` for deterministic, cancellation-safe cleanup:

```finch,ignore
pub func scoped<T>(_ body: () -> T, onExit: () -> Void) -> T

pub func scoped<R, T>(
    acquire: () -> R,
    _ body: (R) -> T,
    onExit: (R) -> Void
) -> T
```

- **Two-closure form (`scoped(_:onExit:)`)**: Runs `body()` and guarantees `onExit()` runs once on every exit path—normal return, early `return`, `?` propagation, or task cancellation.
- **Three-closure form (`scoped(acquire:_:onExit:)`)**: Runs `acquire()`. Every normal return from `acquire()`—including `nil` or `.err(...)`—arms `onExit(resource)` with the exact acquired value `R` before checking cancellation or entering `body(resource)`. Even if cancellation skips `body`, `onExit(resource)` runs exactly once.
- **Capture & exit rules**: Neither `body` nor `onExit` escapes the call or crosses tasks. The compiler transitively checks `onExit` so it cannot park, block, spawn children, or call unaudited foreign functions.

For everyday reads, [`io.withFile` and `io.withReader`](io.md#iofile)
already handle cleanup. A specialized opener can delegate to `file.use`.
See [Who closes the resource?](resource-lifetimes.md) for other types.
For a custom cleanup rule, see the [attempt counter](../actors-locks-and-cleanup.md).

```finch
import io

func withReadOnlyFile<T>(_ path: String, body: (File) -> Result<T, IOError>) -> Result<T, IOError> {
    let file = io.File.openReadOnly(path)?
    return file.use(body)
}
```

### `withScope`

```finch,ignore
pub func withScope<T>(_ body: (Scope) -> T) -> T
```

Creates a structured concurrency [`Scope`](tasks.md#scope-and-withscope) for spawning dynamic child tasks (`scope.spawn`) and starting services (`scope.serve`). Every child task and service owner started inside `scope` is drained before `withScope` returns.

- **`Scope` isolation**: `Scope` is task-local and not `Send`. It cannot escape `body`.
- **`onExit` safety**: **Not allowed** inside `onExit` or `Drop.drop()` (spawns child tasks).

```finch
let total = Atomic(0)
withScope { scope in
    for i in 1...4 {
        scope.spawn {
            let _ = total.add(i)
        }
    }
}
// All four child tasks have finished here.
assert(total.read() == 10)
```

---

## Core Traits

Finch traits support required methods, default method bodies, `static` trait methods, and associated types (`associatedtype`). When an `impl Trait for Type` block implements a trait with associated types, the compiler infers each associated type once from the declared method signatures.

### Compiler-Synthesized Traits

Structs and enums can request compiler synthesis directly in their declaration header for five standard traits: **`Equatable`**, **`Hashable`**, **`Debug`**, **`Encode`**, and **`Decode`**.

```finch
pub struct Point: Equatable, Hashable, Debug, Encode, Decode {
    pub let x: Int
    pub let y: Int
}
```

- Synthesis covers **all stored fields** (or all enum cases and payloads).
- To write a custom implementation of one trait, omit it from the header list and write `impl Trait for Type { ... }`.
- Empty `impl` blocks never trigger synthesis.
- Classes do not support trait synthesis.

---

### `Equatable`

```finch
pub trait Equatable {
    func equals(_ other: Self) -> Bool
}
```

Defines value equality (`==` and `!=`).

- **Standard conformances**: `Void`, `Never`, `Bool`, all integer types (`Int`, `Int8`..`Int64`, `UInt`, `UInt8`..`UInt64`), `Float64`, `String` (exact UTF-8 byte equality), plus `Optional<T>`, `[T]`, `Set<T>`, `[K: V]`, `Result<T, E>`, and tuples when their component types conform to `Equatable`.
- **Synthesis**: Supported on `struct` and `enum` (`: Equatable`).
- **Existentials**: Not object-safe for `any Equatable` because `equals(_:)` mentions `Self`; use a generic parameter `<T: Equatable>`.

The operators `==` and `!=` and an array's `contains(_:)` use the same
equality rule. `UnicodeScalar` compares by scalar value. For an enum,
equality checks the case first and then each payload. A class can
implement `Equatable` to choose what equality means for its instances.

```finch
enum Reply: Equatable {
    case accepted(Int)
    case rejected(String)
}

func main() {
    let replies: [Reply] = [.accepted(7), .rejected("closed")]
    assert(replies.contains(.accepted(7)))
    assert(!replies.contains(.accepted(8)))
    assert(replies[1] != .rejected("busy"))
}
```

**Reject** `a == b` for two instances of `class Ticket { let rank: Int }`.
The class declares no equality rule. Comparing `ticket == nil` for a
`Ticket?` only tests whether there is a ticket, so that check is valid
even without `Equatable`.

### `Hashable` and `Hasher`

```finch
pub trait Hashable: Equatable {
    func hash(into hasher: Hasher) -> Void
}
```

Feeds a value's salient components into a `Hasher` so the value can serve as a `Dictionary` key or `Set` element.

- **Supertrait**: `Equatable`. Equal values must feed the same sequence of values into `hasher`.
- **Standard conformances**: `Void`, `Never`, `Bool`, all integer types, `String` (exact UTF-8 bytes), plus `Optional<T>`, `[T]`, and `Set<T>` when their elements conform to `Hashable`. (`Float64` does **not** conform to `Hashable`.)
- **Synthesis**: Supported on `struct` and `enum` (`: Hashable`; requires `Equatable`).

Arrays hash their elements in index order. Sets with the same members
produce the same hash regardless of insertion or iteration order.

#### `Hasher`

Task-local opaque hash accumulator (not `Send`). Construct a fresh accumulator directly with `Hasher()` when computing hashes for custom bucketing or sharding (such as `sync.ConcurrentSet` and `sync.ConcurrentMap`), or feed fields into the `Hasher` passed to `Hashable.hash(into:)`.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `Hasher()` | `Hasher() -> Hasher` | Constructs a fresh task-local `Hasher` accumulator. |
| `combine` | `func combine<T: Hashable>(_ value: T) -> Void` | Mixes `value` into the running hash state. |
| `finish` | `func finish() -> Int` | Finalizes and returns the 64-bit hash digest. |

```finch
struct UserId: Equatable {
    let tenant: String
    let number: Int
}

impl Hashable for UserId {
    func hash(into hasher: Hasher) {
        hasher.combine(self.tenant)
        hasher.combine(self.number)
    }
}

func main() {
    let h1 = Hasher()
    UserId(tenant: "acme", number: 1).hash(into: h1)
    let h2 = Hasher()
    UserId(tenant: "acme", number: 2).hash(into: h2)
    assert(h1.finish() != h2.finish())
}
```

### `Comparable` and `Ordering`

```finch
pub enum Ordering {
    case less
    case equal
    case greater
}

pub trait Comparable: Equatable {
    func compare(to other: Self) -> Ordering
}
```

`compare(to:)` returns `.less`, `.equal`, or `.greater`. The result gives
generic code a total order.

- **Supertrait**: `Equatable`.
- **Standard conformances**: All integer types, `Float64`, and `String` (lexicographic UTF-8 byte order).
- **Existentials**: Not object-safe (`Self` in signature); use `<T: Comparable>`.

For `Float64`, `compare(to:)` places NaNs after all numbers. Two NaNs
compare as `.equal`, as do `-0.0` and `0.0`. The operators still follow
IEEE floating-point rules. A NaN is neither less than, greater than, nor
equal to any value, including itself. The two signed zeros satisfy `==`.

```finch
struct Version: Equatable {
    let major: Int
    let minor: Int
}

impl Comparable for Version {
    func compare(to other: Version) -> Ordering {
        if self.major < other.major {
            return .less
        }
        if self.major > other.major {
            return .greater
        }
        if self.minor < other.minor {
            return .less
        }
        if self.minor > other.minor {
            return .greater
        }
        return .equal
    }
}
```

On a user-defined `Comparable` type, `<`, `<=`, `>`, `>=` and `sorted()`
all use `compare(to:)`. With the `Version` implementation above,
`Version(major: 2, minor: 0) > Version(major: 1, minor: 9)` is true.

### `Additive`, `Signed`, `Multiplicative` and `Divisible`

```finch
pub trait Additive {
    func adding(_ other: Self) -> Self
    func subtracting(_ other: Self) -> Self
}

pub trait Signed: Additive {
    func negated() -> Self
}

pub trait Multiplicative: Additive {
    func multiplied(by other: Self) -> Self
}

pub trait Divisible: Multiplicative {
    func divided(by other: Self) -> Self
    func remainder(dividingBy other: Self) -> Self
}
```

These give a struct the arithmetic operators: `a + b` calls `adding`,
`a - b` `subtracting`, `-a` `negated`, `a * b` `multiplied(by:)`, `a / b`
`divided(by:)` and `a % b` `remainder(dividingBy:)`. See [arithmetic
operators](../traits-and-generics.md#arithmetic-operators) for the rules.

- **Standard conformances**: All integer types implement `Additive`,
  `Multiplicative` and `Divisible`, and the signed ones `Signed`. `Float64`
  implements `Additive`, `Signed` and `Multiplicative`. The methods trap
  where the operators do.
- **Only a struct** can implement them, and the methods cannot wait.
- **Expect** `a + b == b + a`, `(a + b) - b == a` unless it stops, and
  `(a / b) * b + a % b == a`. The compiler does not check these.
- **Existentials**: Not object-safe (`Self` in signature); use `<T: Additive>`.

### `Display`

```finch
pub trait Display {
    func description() -> String
}
```

Formats a value for user-facing output (`print(_:)` and f-string fields such as `f"{value}"`).

- **Standard conformances**: `Never`, `Bool`, all integer types, `Float64`, `String`, and the error enums in the prelude, such as [`IOError`](io.md#ioerror) and `TimeoutError<E>` when `E` conforms.
- **Existentials**: Object-safe (`any Display` and `any Display & Send` are valid).

### `Debug`

```finch
pub trait Debug {
    func debugDescription() -> String
}
```

Formats a value for diagnostics, logs, and test failure output.
A string's debug description adds double quotes and escapes quotes,
backslashes, tabs, newlines and other control characters. The same
rule applies inside collections and synthesized values, in
[formatted fields](../strings-and-collections.md#formatting-with-f-strings)
with `!r` or `{value=}`, and in `collections.formatDebug`. Use
`Display` to keep the original text.

- **Standard conformances**: `Void`, `Never`, `Bool`, all integer types, `Float64`, `String`, `Range<Int>`, `ClosedRange<Int>`, plus the prelude enums, `Optional<T>`, `[T]`, `Set<T>`, `[K: V]`, and `Result<T, E>` when component types conform to `Debug`.
- **Synthesis**: Supported on `struct` and `enum` (`: Debug`).
- **Existentials**: Object-safe (`any Debug`).

### `Default`

```finch
pub trait Default {
    static func defaultValue() -> Self
}
```

Provides a canonical empty or zero value via a static trait method.

- **Standard conformances**:

| Type | `defaultValue()` |
| :--- | :--- |
| All integer types | `0` |
| `Float64` | `0.0` |
| `Bool` | `false` |
| `String` | `""` |
| `Array<T>` (`[T]`) | `[]` |
| `Dictionary<K, V>` (`[K: V]`) | `[:]` |
| `Set<T>` | `Set<T>()` |
| `Optional<T>` (`T?`) | `nil` |

- **Generic invocation**: Call `T.defaultValue()` through a named generic parameter `<T: Default>`. (Static trait methods cannot be invoked through `any Default`.)

### `Iterable` and `Cursor`

The prelude has three related traversal traits. Choose the least
restrictive bound that gives your helper the operations it uses.

| Bound | Operation | What the caller supplies |
| --- | --- | --- |
| `S: Iterable` | `for x in source`, `source.withCursor { it in ... }`, `source.cursor(in: scope)` | A source such as a collection, a cursor or a stream |
| `S: Sequence` | All of the above plus `source.iter()` | A source that can supply a cursor without starting scoped producers |
| `C: Cursor` | All of the above plus `it.next()` | An existing position on this task |

```finch
pub trait Cursor {
    associatedtype Item
    func next() -> Item?
}

pub trait Sequence {
    associatedtype Iter: Cursor
    func iter() -> Iter
}

pub trait Iterable {
    associatedtype Iter: Cursor
    func cursor(in scope: Scope) -> Iter
}
```

Only a class can implement the standard `Cursor` trait. Its `next()`
returns `.some(item)` for one item, then `nil` forever after exhaustion.
An optional item can be `.some(nil)` before exhaustion. A cursor always
stays on its task, even when the class has only immutable fields.

Finch supplies `Sequence` for each cursor. Its `iter()` returns the same
object. Finch supplies `Iterable` for each sequence, delegating
`cursor(in:)` to `iter()` once. **Reject** providing a second
`iter()` for a cursor or a second `cursor(in:)` for a sequence. Define
a separate collection type to open fresh positions.

The standard method `func withCursor<R>(_ body: (Self.Iter) -> R) -> R`
runs the callback once on the calling task. See
[manual reads and cleanup](streams.md#manual-reads-and-cleanup).
For `S: Iterable`, `S.Item` names the item type `S.Iter.Item`.

| Type | Yielded `Item` | Order |
| :--- | :--- | :--- |
| `[T]` (`Array<T>`) | `T` | Index order (`0..<count`) |
| `Set<T>` | `T` | Unordered |
| `[K: V]` (`Dictionary<K, V>`) | `(K, V)` | Unordered |
| `String` | `String` | Extended grapheme clusters |
| `Utf8View` (`s.utf8`) | `UInt8` | Raw UTF-8 bytes |
| `ScalarView` (`s.scalars`) | `UnicodeScalar` | Unicode scalar values |
| `Range<T>` / `ClosedRange<T>` of an integer type `T` | `T` | Ascending |
| `Queue<T>`, `RingBuffer<T>` | `T` | First in, first out |
| `Stack<T>` | `T` | Last in, first out |
| `Stream<T>` | `T` | Stage-defined (see [`streams`](streams.md)) |

### `Drop`

```finch
pub trait Drop {
    func drop() -> Void
}
```

Runs deterministic cleanup when the last strong reference to a class instance is released.

- **Classes only, defining module only**: Only a `class` can implement `Drop`, and the `impl Drop for MyClass` block must live in the class's defining module.
- **Acyclicity requirement**: The compiler rejects `Drop` on any class that can reach a strong reference cycle; break cycles with `weak var` instead.
- **Exit-action checks**: `drop()` is checked with the same rules as `scoped`'s `onExit` closure (bounded, infallible, non-suspending, non-spawning) and cannot resurrect `self`.
- **Runtime-only invocation**: Calling `value.drop()` directly is a compile-time error. The runtime invokes `drop()` exactly once on final strong release, after `weak var` references are invalidated and before stored fields are released.

### `Send`

```finch
pub trait Send {}
```

Marker trait indicating that a value can safely cross task boundaries without introducing data races.

- **Compiler-derived only**: Manual `impl Send for T` is forbidden.
- **Derived automatically** for primitives, `String`, tuples, `struct`s, and `enum`s whose fields are all `Send`, as well as `Array`/`Dictionary`/`Set`/`Optional`/`Result`/`Stream`/`Feeder` of `Send` types, `Mutex<T>` (where `T: Send`), `Atomic<Int>`, `Semaphore`, `Service<State>` (for any `State`), `Pool`, `Cancellation`, `Socket`, and `Listener`.
- Actors and classes whose stored fields are all fixed, strong and shareable can cross tasks. A class that implements `Cursor` stays task-local.
- Unrestricted closure types `(A) -> B`, `Scope`, `Hasher`, `File`, `Reader` and cursors do not conform to `Send`.
- `Send` permits concurrent use. [Mutexes and atomic counters](sync.md#owning-and-borrowing-synchronization-storage) can be borrowed across tasks but still have one owner.

---

## Comparison, Hashing & Trait Utilities (`import collections`)

```finch
import collections

func main() {
    precondition(collections.isSorted([2, 3, 3, 5]))
    precondition(!collections.isSorted([2, 5, 3]))
}
```

In addition to the prelude traits, the `collections` module provides generic trait-based helpers for defaults, formatting, equality, ordering, hashing, and iteration:

| Function | Signature | Description |
| :--- | :--- | :--- |
| `defaultOrValue` | `pub func defaultOrValue<T: Default>(_ optionalValue: T?) -> T` | Returns the wrapped value if present, or `T.defaultValue()` when `nil`. |
| `formatDisplay` | `pub func formatDisplay<T: Display>(_ value: T) -> String` | Formats any `Display` value via `value.description()`. |
| `formatDebug` | `pub func formatDebug<T: Debug>(_ value: T) -> String` | Formats any `Debug` value via `value.debugDescription()`. |
| `areValuesEqual` | `pub func areValuesEqual<T: Equatable>(_ lhs: T, _ rhs: T) -> Bool` | Checks equality via `lhs.equals(rhs)`. |
| `compareValues` | `pub func compareValues<T: Comparable>(_ lhs: T, _ rhs: T) -> Ordering` | Compares two `Comparable` values using `lhs.compare(to: rhs)`. |
| `minByKey` | `pub func minByKey<T, K: Comparable>(_ items: [T], key: (T) -> K) -> T?` | Returns the first element minimizing `key(item)`, or `nil` if `items` is empty. |
| `maxByKey` | `pub func maxByKey<T, K: Comparable>(_ items: [T], key: (T) -> K) -> T?` | Returns the first element maximizing `key(item)`, or `nil` if `items` is empty. |
| `isSorted` | `pub func isSorted<T: Comparable>(_ items: [T]) -> Bool` | Returns `true` if `items` is in non-decreasing order. |
| `hashCombine` | `pub func hashCombine(_ seed: Int, _ value: Int) -> Int` | Combines a running integer hash `seed` with `value` using wrapping arithmetic. |
| `sumIntIterable` | `pub func sumIntIterable<C: Iterable>(_ source: C) -> Int where C.Iter.Item == Int` | Sums all `Int` items yielded by any `Iterable` source. |
