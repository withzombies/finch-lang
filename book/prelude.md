# The Finch prelude

The prelude is the small set of standard library declarations available
in every Finch file without an import. They have ordinary names, argument
labels and documentation. Go to Definition opens the declaration even
when the compiler supplies part of its implementation.

## Functions available without an import

Start with five function names. The two forms of `scoped` have distinct
[external labels](calls.md#a-function-name-includes-its-labels).

| Call | What it does |
| --- | --- |
| `print(value)` | Write one display value followed by a newline. |
| `assert(condition)` | Trap on a false condition in a debug build. |
| `precondition(condition)` | Trap on a false condition in every build. |
| `scoped { ... } onExit: { ... }` | Run bounded cleanup when an operation ends. |
| `scoped(acquire: start) { ... } onExit: { ... }` | Obtain a value once and make it available to the body and cleanup. |
| `withScope { scope in ... }` | Supervise child tasks until the scope has drained. |

```finch
func main() {
    let answer = 6 * 7
    assert(answer == 42)
    precondition(answer > 0)
    print(answer)
}
```

This prints `42` in either build. The first [native executable](compiler.md)
needs only the integer form of `print`. Add the other functions as their
language and runtime support becomes available.

## Printing and checks

The following prelude signatures are implemented on macOS arm64. `Display`
is shared by `print` and string interpolation `\(value)`.

```finch
pub func print<T: Display>(_ value: T)
pub func assert(_ condition: Bool)
pub func precondition(_ condition: Bool)
```

Use one generic `print` for integers, strings and other displayable
values. Print a string without quotes. Use `print(item.debugDescription())`
for explicit [debug output](reflection.md). Neither deriving `Debug`
nor encoding a value makes its fields public display text. Use an
explicit fallible writer when the caller must detect a failed write.
Output can park, so reject `print` in a mandatory exit action.

**Proposed evaluation rule.** Evaluate a Boolean argument once in every
build, just like any other call. In release builds `assert` omits the
trap. An expensive or effectful argument still runs. Test this with a
counter increment. Use a condition without side effects in application
code. A failed check reports the call site and traps without a cleanup
guarantee. Use [typed errors](errors.md) for invalid user input.

## Two kinds of scope

```finch
pub func withScope<T>(_ body: (Scope) -> T) -> T
pub func scoped<T>(_ body: () -> T, onExit: () -> Void) -> T
pub func scoped<R, T>(acquire: () -> R, _ body: (R) -> T,
                      onExit: (R) -> Void) -> T
```

`withScope` creates a [child task scope](tasks.md#dynamic-children-and-long-lived-work).
The caller runs the body once on its current task. The body can start
children with `scope.spawn`. Close admission, cancel unfinished work
and drain children before returning the body's value or propagating
cancellation. Reject an escaping scope or a freestanding `spawn`.

`scoped` owns [one exit action](scoped.md). It starts no tasks. The
`acquire:` label accepts a function to call on entry. Its return type
`R` determines what both blocks receive. The body determines the result
`T`. A [fallible acquisition](scoped.md#fallible-acquisition) passes
the entire `Result` or optional through unchanged. Even a refusal arms
cleanup. See [acquiring a resource](scoped.md#acquiring-a-resource)
for the zero-input blocks used when acquisition returns `Void`.

```finch
return scoped(acquire: trace.startSpan) { span in
    span.record(request.id)
    return withScope { scope in
        scope.spawn { collectMetrics() }
        return handle(request)
    }
} onExit: { span in
    span.finish()
}
```

Here the handler runs on the calling task. Its metrics child drains
before the span ends. The child never captures the task-local span.
Returning the scope or using the span in that child must fail checking.

## Core prelude traits and types

**Decision.** Implemented on macOS arm64. Alongside the five prelude
functions, the prelude exports the core value traits, helper types, and
collection alias available in every file without an import.

```finch
pub trait Display {
    func description() -> String
}

pub trait Equatable {
    func equals(_ other: Self) -> Bool
}

pub trait Hashable: Equatable {
    func hash(into hasher: Hasher)
}

pub enum Ordering {
    case less
    case equal
    case greater
}

pub trait Comparable: Equatable {
    func compare(to other: Self) -> Ordering
}

pub trait Default {
    static func defaultValue() -> Self
}

pub typealias Map<K, V> = Dictionary<K, V>
```

| Declaration | Role |
| --- | --- |
| `Display` | Human-readable formatting via `description() -> String` (used by `print` and `\(value)`). |
| `Debug` | Diagnostic formatting via `debugDescription() -> String` ([synthesizable](reflection.md)). |
| `Equatable` | Structural equality via `equals(_ other: Self) -> Bool` (backs `==` / `!=`; synthesizable). |
| `Hashable: Equatable` | Hashing via `hash(into hasher: Hasher)` (synthesizable; equal values must hash equally). |
| `Hasher` | Task-local (non-`Send`) SipHash-1-3 accumulator with `combine<T: Hashable>(_ value: T)` and `finish() -> Int`. |
| `Comparable: Equatable` | Total ordering via `compare(to other: Self) -> Ordering` (`Ordering`: `.less`, `.equal`, `.greater`). |
| `Default` | Zero/empty value construction via `static func defaultValue() -> Self` (built in for `Int`, `Bool`, `String`, `Array<T>`, `Dictionary<K, V>` / `Map<K, V>`, `Set<T>`, and `Optional<T>`). |
| `Map<K, V>` | Transparent `typealias` for `Dictionary<K, V>` (preserving `Dictionary`'s nominal identity). |

`Hasher` is a task-local reference handle rather than a value struct so
`Hashable.hash(into:)` can keep value `self` immutable under Finch's
[read-only struct receiver rule](construction.md) while feeding each field
into `hasher.combine(...)`. The runtime keys hash tables with SipHash-1-3.

The prelude also provides `Optional<T>`, `Result<T, E>`, `Never`,
`Field<T>`, `Send`, `Drop`, `Cursor`, `Iterable`, `Encode`, `Encoder`,
`Decode`, `Decoder`, `RecordDecoder`, `EncodeError`, and `DecodeError`.

```finch
pub struct CounterTag: Equatable, Hashable {
    pub let name: String
    pub let priority: Int
}

impl Default for CounterTag {
    static func defaultValue() -> CounterTag {
        CounterTag(name: "", priority: 0)
    }
}

impl Display for CounterTag {
    func description() -> String {
        "\(self.name)#\(self.priority)"
    }
}

impl Comparable for CounterTag {
    func compare(to other: CounterTag) -> Ordering {
        if self.priority < other.priority { return .less }
        if self.priority > other.priority { return .greater }
        return self.name.compare(to: other.name)
    }
}

func defaultOrValue<T: Default>(_ optionalValue: T?) -> T {
    guard let value = optionalValue else { return T.defaultValue() }
    return value
}

let tag: CounterTag = defaultOrValue(nil)
let high = CounterTag(name: "beta", priority: 2)
let isLess = match tag.compare(to: high) {
    case .less => true
    case .equal | .greater => false
}
print(tag.description())
print(isLess)
```

Expect `#0` then `true`.

**Reject** implementing `Hashable` or `Comparable` on a type that does not
also implement supertrait `Equatable` (diagnostic: missing supertrait
`Equatable`). **Reject** passing a custom struct without `Default` to
`defaultOrValue` (diagnostic: does not satisfy required bound `Default`).
Also **reject** sending a `Hasher` across tasks because `Hasher` is
task-local and not `Send`.

## Where other names come from

The examples use the following module names provisionally. The package
layout remains open. Assume `fetchProfile` returns `Result<Profile, FetchError>`.
[Timeout](patterns-reliability.md#timeout) keeps upstream failures distinct
from the local deadline.

```finch
import tasks
import streams

let result: Result<Profile, TimeoutError<FetchError>> =
    tasks.withTimeout(milliseconds: 250) { fetchProfile(id) }

for event in streams.merge(local.events(), remote.events()) {
    show(event)
}
```

| Source | Examples |
| --- | --- |
| Explicit library imports | `tasks.parRace`, `tasks.withTimeout`, [`tasks.withCancellation`](tasks.md#cancelling-one-operation), `streams.chain`, [`streams.zip`](merge.md#chain-zip-and-merge), `streams.merge`, [`sync.withLocks`](sync.md#locking-several-mutexes), `Json.encode` |
| Receiver methods | `scope.spawn`, `scope.serve`, `service.call`, [`result.mapError`](errors.md#result-methods), `items.map`, `items.parMap`, `jobs.parEach`, [`mutex.read`, `mutex.update`, `mutex.withLock`](sync.md#the-mutex-owns-its-data) |
| Locally defined helpers | [`retry`](calls.md#defaults-and-trailing-closures), `fetchProfile`, `show` |
| Language forms | `par let`, `guard let`, `match`, postfix `?`, [`struct Point: Encode, Debug`](reflection.md#requesting-synthesis-without-an-attribute) |
| Test and compiler forms | `@Test`, `#expect`, `#if` |

A label such as `acquire:`, `onExit:` or `when:` belongs to its call.
It has no import of its own. An enum case such as `.ok` comes from the
expected type. Domain types and example helpers are assumed in scope where
a snippet omits their definitions.

## Lookup and diagnostics

Load the prelude's public signatures once per compilation. Add those
declarations to unqualified lookup in each module. Preserve their
original identities. This grants no private access and creates no
automatic re-exports. An imported dependency cannot add prelude names.
Go to Definition and completion should identify the supplying module.

Resolve the base name and ordered labels before checking argument types.
Permit `print(report: summary)` from a local `print(report:)`. Reject
an ambiguous `print(42)` if the module also declares `print(_:)`.
Show both declarations and suggest renaming the local function or
changing its label. The same rule prevents accidental replacement of
`scoped(_:onExit:)`. Qualified calls such as `tools.scoped` resolve
only within the named module.

Recognize compiler support by the resolved declaration identity.
A user-defined `tools.scoped` gets no automatic cleanup. A user-defined
`tools.assert` keeps its ordinary body in release builds. Keep names
out of the keyword list. Test `let scoped = true` as an ordinary binding.
Reject an unqualified `merge` in a module with no local definition.
Suggest `import streams` and `streams.merge` when that library is known.
